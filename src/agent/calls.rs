//! Runs the tool calls of one reply: checks each, asks for approval, and runs what does not
//! interfere at the same time.

use std::{
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant},
};

use serde_json::{Map, Value, json};
use tokio::{sync::watch, task::JoinSet};
use tokio_util::sync::CancellationToken;

use super::{AgentEvent, Approval, ApprovalRequest, Inner, Level, Outcome, Scope};
use crate::{
    checkpoints::Change,
    hooks::{self, Event, Permission},
    mcp, paths,
    permissions::{Access, Ask, Decision, RuleSet, rules::claude_tool},
    provider::anthropic::INVALID_JSON,
    session::EntryKind,
    tools::{Tool, ToolBox, ToolContext, ToolOutput, in_brief, schema},
    types::{ResultContent, ToolCall, ToolResult, join_text},
    util::{ellipsize, first_line, random_id},
};

/// How long tools get to finish after the user stopped the run.
const GRACE: Duration = Duration::from_secs(4);

const STOPPED: &str = "Not run, because the user stopped you.";
const STOPPED_HALFWAY: &str = "The user stopped this call before it finished. It may have run in full, in part or not at all.";

/// The results of all calls, in their order.
#[derive(Default)]
pub(super) struct Batch {
    pub results: Vec<ToolResult>,
    /// Set if the run must end.
    pub outcome: Option<Outcome>,
    /// The files and folders that the calls were about.
    pub visited: Vec<PathBuf>,
}

/// A call that can run, and may once it has been checked.
struct Ready {
    call: ToolCall,
    tool: Arc<dyn Tool>,
    /// What permission rules and hooks know the tool as.
    name: String,
    access: Access,
    title: String,
    /// What hooks want the model to know along with the result.
    context: Vec<String>,
    /// If it may run without a question, the rules that count besides the usual ones. Before it
    /// runs, it is checked once more, because the calls before it can change what it does.
    unasked: Option<RuleSet>,
}

impl Ready {
    /// Whether it can change files that it does not name.
    fn is_command(&self) -> bool {
        match &self.access {
            Access::Shell { .. } => !self.access.is_read_only(),
            Access::External { read_only, .. } => !read_only,
            _ => false,
        }
    }

    fn new(tool: Arc<dyn Tool>, call: ToolCall, cwd: &Path) -> Result<Self, String> {
        Ok(Self {
            name: tool.permission_name(&call.input),
            access: tool.access(&call.input, cwd)?,
            title: tool.title(&call.input, cwd),
            context: Vec::new(),
            unasked: None,
            tool,
            call,
        })
    }

    /// The same call with the input that a hook wants it to have.
    fn with_input(self, input: Value, cwd: &Path) -> Result<Self, String> {
        let input = checked_input(&*self.tool, input).map_err(|error| {
            format!("A hook changed the input, and now it is not valid. {error}")
        })?;
        Self::new(self.tool, ToolCall { input, ..self.call }, cwd)
    }
}

/// Why a call does not run.
#[derive(Default)]
struct Refused {
    reason: String,
    /// What the model should do now.
    advice: &'static str,
    /// What hooks want the model to know.
    context: Vec<String>,
    /// The user said no.
    is_declined: bool,
    /// Set if the run ends as well.
    outcome: Option<Outcome>,
}

impl Refused {
    fn new(reason: impl Into<String>, advice: &'static str) -> Self {
        Self { reason: reason.into(), advice, ..Self::default() }
    }

    /// What a hook or an extension does not let through.
    fn by_hook(verdict: &hooks::Outcome) -> Option<Self> {
        if let Some(reason) = &verdict.stop {
            let outcome = Some(Outcome::Stopped { reason: reason.clone() });
            return Some(Self {
                outcome,
                ..Self::new("Not run, because a hook ended the run.", "")
            });
        }
        let reason = verdict.block.as_ref()?;
        Some(Self::new(format!("A hook blocked this call: {reason}"), ""))
    }

    /// The model gets this as the result.
    fn answer(&self) -> String {
        let mut answer = self.reason.clone();
        if !self.advice.is_empty() {
            answer = format!("{answer} {}", self.advice);
        }
        for text in &self.context {
            answer.push_str(&format!("\n\n{}", added(text)));
        }
        answer
    }
}

impl From<String> for Refused {
    fn from(reason: String) -> Self {
        Self::new(reason, "")
    }
}

/// What a call can interfere with.
enum Footprint {
    Nothing,
    Read(Vec<PathBuf>),
    Edit(Vec<PathBuf>),
    /// A command that only reads, wherever that is.
    Look,
    /// A command that could change anything.
    Command,
    /// Something behind an MCP server or extension.
    Remote,
    /// It needs the user's attention, or changes what the other calls may do.
    Everything,
}

impl Footprint {
    fn of(tool: &dyn Tool, access: &Access) -> Self {
        if tool.runs_alone() {
            return Self::Everything;
        }
        let real = |paths: &[PathBuf]| paths.iter().map(|path| paths::real_path(path)).collect();
        match access {
            Access::Read(targets) => Self::Read(real(targets)),
            Access::Edit(targets) => Self::Edit(real(targets)),
            Access::Shell { .. } if access.is_read_only() => Self::Look,
            Access::Shell { .. } => Self::Command,
            Access::External { read_only: false, .. } => Self::Remote,
            _ => Self::Nothing,
        }
    }

    fn conflicts_with(&self, other: &Self) -> bool {
        use Footprint::{Command, Edit, Everything, Look, Nothing, Read, Remote};
        match (self, other) {
            (Everything, _) | (_, Everything) => true,
            (Nothing, _) | (_, Nothing) | (Read(_) | Look, Read(_) | Look) => false,
            (Remote, Remote) => true,
            (Remote, _) | (_, Remote) => false,
            (Command | Look, _) | (_, Command | Look) => true,
            (Edit(a), Edit(b)) => a.iter().any(|path| b.contains(path)),
            (Edit(edited), Read(read)) | (Read(read), Edit(edited)) => {
                edited.iter().any(|file| read.iter().any(|root| paths::is_inside(file, root)))
            }
        }
    }
}

pub(super) fn result(id: &str, name: &str, output: ToolOutput) -> ToolResult {
    ToolResult {
        tool_use_id: id.to_owned(),
        tool_name: name.to_owned(),
        content: output.content,
        is_error: output.is_error,
        details: output.details,
    }
}

impl Inner {
    pub(super) fn answer_all(&self, calls: &[ToolCall], reason: &str) -> Batch {
        let results =
            calls.iter().map(|call| self.answer(call, ToolOutput::error(reason))).collect();
        Batch { results, ..Batch::default() }
    }

    pub(super) fn describe_call(&self, call: &ToolCall) -> AgentEvent {
        describe(&self.tools(), &self.cwd, call)
    }

    /// Gives a call its result without running it.
    fn answer(&self, call: &ToolCall, output: ToolOutput) -> ToolResult {
        self.emit(self.describe_call(call));
        let result = result(&call.id, &call.name, output);
        self.emit(AgentEvent::ToolEnd { id: call.id.clone(), result: result.clone() });
        result
    }

    pub(super) async fn run_calls(
        self: &Arc<Self>,
        calls: &[ToolCall],
        cancel: &CancellationToken,
    ) -> Batch {
        let mut batch = Batch::default();
        let mut results: Vec<Option<ToolResult>> = vec![None; calls.len()];
        let mut end = None;
        let mut running = JoinSet::new();
        let mut started: Vec<(Footprint, watch::Receiver<()>)> = Vec::new();
        for (index, call) in calls.iter().enumerate() {
            if cancel.is_cancelled() || batch.outcome.is_some() {
                let reason = match batch.outcome {
                    Some(_) => {
                        "Not run, because the user declined another call and wants to say something first."
                    }
                    None => STOPPED,
                };
                results[index] = Some(self.answer(call, ToolOutput::error(reason)));
                continue;
            }
            match self.check(call, &RuleSet::default(), cancel).await {
                Ok(mut ready) => {
                    if started.is_empty() {
                        ready.unasked = None;
                    }
                    if let Access::Read(targets) | Access::Edit(targets) = &ready.access {
                        batch.visited.extend(targets.iter().cloned());
                    }
                    let footprint = Footprint::of(&*ready.tool, &ready.access);
                    let before = started
                        .iter()
                        .filter(|(other, _)| footprint.conflicts_with(other))
                        .map(|(_, done)| done.clone())
                        .collect();
                    let (done, waiting) = watch::channel(());
                    started.push((footprint, waiting));
                    let (inner, cancel) = (self.clone(), cancel.clone());
                    running.spawn(async move {
                        let result = inner.run_one(ready, before, &cancel).await;
                        // Dropping it lets the calls run that waited for this one.
                        drop(done);
                        (index, result)
                    });
                }
                Err(refused) => {
                    let output = ToolOutput::error(refused.answer());
                    results[index] = Some(self.answer(call, output));
                    batch.outcome = refused.outcome;
                }
            }
        }

        let mut collect = async |running: &mut JoinSet<(usize, (ToolResult, Option<Outcome>))>| {
            while let Some(finished) = running.join_next().await {
                if let Ok((index, (result, outcome))) = finished {
                    results[index] = Some(result);
                    end = end.take().or(outcome);
                }
            }
        };
        let stopped = tokio::select! {
            () = collect(&mut running) => false,
            () = cancel.cancelled() => true,
        };
        if stopped {
            // Tools notice it themselves and can report what they have so far.
            let _ = tokio::time::timeout(GRACE, collect(&mut running)).await;
            running.shutdown().await;
        }
        if cancel.is_cancelled() {
            batch.outcome = Some(Outcome::Aborted);
        } else {
            batch.outcome = batch.outcome.or(end);
        }
        self.record_changes();
        batch.results = results
            .into_iter()
            .zip(calls)
            .map(|(result, call)| {
                result.unwrap_or_else(|| {
                    let reason = if stopped { STOPPED_HALFWAY } else { "The tool crashed." };
                    let result = self::result(&call.id, &call.name, ToolOutput::error(reason));
                    self.emit(AgentEvent::ToolEnd { id: call.id.clone(), result: result.clone() });
                    result
                })
            })
            .collect();
        batch
    }

    /// Adds what happened to files to the session.
    pub(super) fn record_changes(&self) {
        for change in self.files.take_changes() {
            self.record_change(change);
        }
    }

    fn record_change(&self, change: Change) {
        // The user rewinds the main conversation, so it has to know what its subagents changed.
        if let Some(parent) = self.parent.upgrade() {
            parent.files.track([&change]);
            parent.record_change(change.clone());
        }
        self.record(EntryKind::FileChange {
            path: change.path,
            before: change.before,
            after: change.after,
            cause: change.cause,
        });
    }

    /// Runs the commands in a prompt of the user and returns what they printed. They are checked
    /// like those of the agent, and `rules` count as well. The error says why the prompt cannot be
    /// sent.
    pub(super) async fn run_for_prompt(
        self: &Arc<Self>,
        commands: &[String],
        rules: &RuleSet,
        cancel: &CancellationToken,
    ) -> Result<Vec<String>, String> {
        if self.tools().get("bash").is_none() {
            return Err("it runs commands, and the tool bash is switched off".into());
        }
        // All questions come before the first command.
        let mut ready = Vec::new();
        for command in commands {
            let id = format!("prompt_{}", random_id(6));
            let call = ToolCall { id, name: "bash".into(), input: json!({"command": command}) };
            match self.check(&call, rules, cancel).await {
                Ok(checked) => ready.push(checked),
                Err(_) if cancel.is_cancelled() => return Err("you stopped it".into()),
                Err(refused) => {
                    let shown = first_line(command, 200);
                    if refused.is_declined {
                        return Err(format!("you declined its command `{shown}`"));
                    }
                    let mut why = format!("of its command `{shown}`. {}", refused.reason);
                    let posix = self.shared.shell.is_posix();
                    let access = Access::Shell { command: command.clone(), posix };
                    if let Decision::Ask(ask) = self.engine.check_with("bash", &access, rules)
                        && !ask.suggestions.is_empty()
                        && !self.frontend.can_ask()
                    {
                        let quote = |rule: &str| if rule.contains('"') { '\'' } else { '"' };
                        let options = ask.suggestions.iter().map(|rule| {
                            let quote = quote(rule);
                            format!("--allow {quote}{rule}{quote}")
                        });
                        let options = options.collect::<Vec<_>>().join(" ");
                        why.push_str(&format!(" You can give it in advance with {options}."));
                    }
                    return Err(why);
                }
            }
        }
        let mut printed = Vec::new();
        for (mut ready, command) in ready.into_iter().zip(commands) {
            if printed.is_empty() {
                ready.unasked = None;
            }
            let (result, _) = self.run_one(ready, Vec::new(), cancel).await;
            if cancel.is_cancelled() {
                return Err("you stopped it".into());
            }
            let text = result.text();
            if result.is_error {
                let shown = first_line(command, 200);
                return Err(format!("its command `{shown}` failed:\n{}", ellipsize(&text, 2_000)));
            }
            printed.push(text);
        }
        Ok(printed)
    }

    /// Finds out whether a call can and may run. `rules` apply besides the usual ones.
    async fn check(
        self: &Arc<Self>,
        call: &ToolCall,
        rules: &RuleSet,
        cancel: &CancellationToken,
    ) -> Result<Ready, Refused> {
        let tools = self.tools();
        let mut call = own_call(&tools, call.clone());
        let Some(tool) = tools.get(&call.name) else {
            let names = tools.names().join(", ");
            return Err(
                format!("There is no tool \"{}\". The tools are: {names}.", call.name).into()
            );
        };
        if call.input.get(INVALID_JSON).is_some() {
            // The input was not JSON. The model gets back what it wrote, marked as invalid.
            return Err(call.input.to_string().into());
        }
        call.name = tool.spec().name;
        call.input = checked_input(&**tool, call.input)?;
        let ready = Ready::new(tool.clone(), call, &self.cwd)?;

        let mut verdict = tokio::select! {
            verdict = self.before_tool(&ready) => verdict,
            () = cancel.cancelled() => return Err(STOPPED.to_owned().into()),
        };
        let context = std::mem::take(&mut verdict.context);
        match self.permit(ready, verdict, rules, cancel).await {
            Ok(ready) => Ok(Ready { context, ..ready }),
            Err(refused) => Err(Refused { context, ..refused }),
        }
    }

    /// Asks the user's hooks and then the interceptors. Each sees what the one before it changed.
    async fn before_tool(self: &Arc<Self>, ready: &Ready) -> hooks::Outcome {
        let mut call = ready.call.clone();
        let mut payload = self.tool_payload(ready);
        payload.insert("tool_use_id".into(), call.id.clone().into());
        let mut verdict = self.tool_hook(Event::PreToolUse, ready, payload).await;
        if let Some(input) = &mut verdict.updated_input {
            *input = hooks::own_input(&call.name, &call.input, input.take());
            call.input = input.clone();
        }
        for interceptor in &self.shared.interceptors {
            if verdict.block.is_some() || verdict.stop.is_some() {
                break;
            }
            let mut other = interceptor.before_tool(&call).await;
            for message in other.messages.drain(..) {
                self.notice(Level::Info, message);
            }
            if let Some(input) = &other.updated_input {
                call.input = input.clone();
            }
            verdict.add(other);
        }
        verdict
    }

    /// Applies what the hooks said and the user's rules, and asks for approval if that takes it.
    async fn permit(
        self: &Arc<Self>,
        mut ready: Ready,
        verdict: hooks::Outcome,
        rules: &RuleSet,
        cancel: &CancellationToken,
    ) -> Result<Ready, Refused> {
        if let Some(refused) = Refused::by_hook(&verdict) {
            return Err(refused);
        }
        if let Some(input) = verdict.updated_input {
            ready = ready.with_input(input, &self.cwd)?;
        }
        let decision = self.engine.check_with(&ready.name, &ready.access, rules);
        match (decision, verdict.permission) {
            (Decision::Deny { reason, advice }, _) => Err(Refused::new(reason, advice)),
            // A hook can answer for the user, unless a rule says that the user wants to be asked.
            (Decision::Ask(ask), Some(Permission::Allow)) if !ask.by_rule => Ok(ready),
            (Decision::Ask(ask), _) => self.approve(ready, ask, rules, cancel).await,
            (Decision::Allow, Some(Permission::Ask)) => {
                let mut reason = "was held back by a hook".to_owned();
                if let Some(why) = verdict.reason {
                    reason.push_str(&format!(" ({why})"));
                }
                self.approve(ready, Ask::new(reason, None), rules, cancel).await
            }
            (Decision::Allow, _) => Ok(Ready { unasked: Some(rules.clone()), ..ready }),
        }
    }

    /// What hooks for tools get to know about a call.
    fn tool_payload(&self, ready: &Ready) -> Map<String, Value> {
        let Ready { call, name, .. } = ready;
        Map::from_iter([
            ("tool_name".to_owned(), claude_tool(name).into()),
            ("tool_input".to_owned(), hooks::claude_input(&call.name, &call.input, &self.cwd)),
        ])
    }

    async fn tool_hook(
        self: &Arc<Self>,
        event: Event,
        ready: &Ready,
        payload: Map<String, Value>,
    ) -> hooks::Outcome {
        let Ready { name, access, .. } = ready;
        self.run_hooks(event, name, payload, &|rule| self.engine.is_about(rule, name, access)).await
    }

    /// Lets hooks answer for the user, or asks.
    async fn approve(
        self: &Arc<Self>,
        mut ready: Ready,
        mut ask: Ask,
        rules: &RuleSet,
        cancel: &CancellationToken,
    ) -> Result<Ready, Refused> {
        let mut payload = self.tool_payload(&ready);
        payload.insert("permission_suggestions".into(), hooks::suggestions(&ask.suggestions));
        let verdict = tokio::select! {
            verdict = self.tool_hook(Event::PermissionRequest, &ready, payload) => verdict,
            () = cancel.cancelled() => return Err(STOPPED.to_owned().into()),
        };
        if let Some(refused) = Refused::by_hook(&verdict) {
            return Err(refused);
        }
        if verdict.permission == Some(Permission::Allow) && !ask.by_rule {
            let Some(input) = verdict.updated_input else { return Ok(ready) };
            let input = hooks::own_input(&ready.call.name, &ready.call.input, input);
            ready = ready.with_input(input, &self.cwd)?;
            match self.engine.check_with(&ready.name, &ready.access, rules) {
                Decision::Deny { reason, advice } => return Err(Refused::new(reason, advice)),
                Decision::Ask(other) if other.by_rule => ask = other,
                _ => return Ok(ready),
            }
        }

        if !self.frontend.can_ask() {
            let reason = format!(
                "Not allowed: this {}, which needs approval, and nobody is there to give it.",
                ask.reason
            );
            return Err(Refused::new(reason, "Find another way, or say what you could not do."));
        }
        let Ready { call, title, .. } = &ready;
        self.notify(
            "permission_prompt",
            format!("Approval needed: {} {}", call.name, first_line(title, 100)),
        );
        let request = ApprovalRequest {
            call: call.clone(),
            title: title.clone(),
            reason: ask.reason,
            suggestions: ask.suggestions,
            agent: self.kind.as_ref().map(|kind| kind.name.clone()),
        };
        let approval = tokio::select! {
            approval = self.frontend.approve(request) => approval,
            () = cancel.cancelled() => return Err(STOPPED.to_owned().into()),
        };
        match approval {
            Approval::Once => Ok(ready),
            Approval::Always { rules, scope } => {
                for rule in rules {
                    let saved = self.engine.allow(&rule).and_then(|()| match scope {
                        Scope::Session => Ok(()),
                        Scope::Project => {
                            self.shared.save_rule(&rule).map_err(|error| format!("{error:#}"))
                        }
                    });
                    if let Err(error) = saved {
                        self.notice(
                            Level::Warning,
                            format!("The rule {rule} was not saved: {error}"),
                        );
                    }
                }
                Ok(ready)
            }
            Approval::Decline { feedback, stop } => {
                let answer = match feedback {
                    Some(feedback) => format!("The user declined this call and said: {feedback}"),
                    None => "The user declined this call.".into(),
                };
                let outcome = stop.then_some(Outcome::Declined);
                Err(Refused { is_declined: true, outcome, ..Refused::new(answer, "") })
            }
        }
    }

    /// Also returns how the run ends, if it has to.
    async fn run_one(
        self: &Arc<Self>,
        ready: Ready,
        before: Vec<watch::Receiver<()>>,
        cancel: &CancellationToken,
    ) -> (ToolResult, Option<Outcome>) {
        for mut other in before {
            // Ends with an error once the other call is done, which is what we wait for.
            while other.changed().await.is_ok() {}
        }
        let call = &ready.call;
        if cancel.is_cancelled() {
            return (self.answer(call, ToolOutput::error(STOPPED)), None);
        }
        if let Some(rules) = &ready.unasked
            && self.engine.check_with(&ready.name, &ready.access, rules) != Decision::Allow
        {
            let text = "Not run, because something has changed since it was checked, and now it needs approval. Send it again if you still need it.";
            return (self.answer(call, ToolOutput::error(text)), None);
        }
        self.emit(AgentEvent::ToolStart {
            id: call.id.clone(),
            name: call.name.clone(),
            title: ready.title.clone(),
            input: call.input.clone(),
        });
        let cx = self.tool_context(&call.id, cancel);
        let started = Instant::now();
        let watch = ready.is_command().then(|| self.files.watch());
        let mut output = ready.tool.run(call.input.clone(), &cx).await;
        drop(watch);
        let took = started.elapsed();
        self.record_changes();
        let mut end = output.ends_run.then_some(Outcome::Declined);
        if let Some(reason) = self.after_tool(&ready, &mut output, &cx, took).await {
            end.get_or_insert(Outcome::Stopped { reason });
        }
        let result = result(&call.id, &call.name, output);
        self.emit(AgentEvent::ToolEnd { id: call.id.clone(), result: result.clone() });
        (result, end)
    }

    /// Lets interceptors and hooks see a result and change it. Returns why the run has to end, if
    /// one of them wants that.
    async fn after_tool(
        self: &Arc<Self>,
        ready: &Ready,
        output: &mut ToolOutput,
        cx: &ToolContext,
        took: Duration,
    ) -> Option<String> {
        // An extension could format what the agent wrote, just as a hook.
        let watch = (!self.shared.extensions.list().is_empty()).then(|| self.files.watch());
        for interceptor in &self.shared.interceptors {
            interceptor.after_tool(&ready.call, output, cx).await;
        }
        drop(watch);
        self.record_changes();
        let event = if output.is_error { Event::PostToolUseFailure } else { Event::PostToolUse };
        let mut outcome = hooks::Outcome::default();
        if self.shared.hooks.has(event) {
            let mut payload = self.tool_payload(ready);
            let text = join_text(&output.content);
            if output.is_error {
                payload.insert("error".into(), text.into());
                payload.insert("is_interrupt".into(), cx.cancel.is_cancelled().into());
            } else {
                let response =
                    hooks::claude_response(&ready.call.name, &payload["tool_input"], &text);
                payload.insert("tool_response".into(), response);
            }
            payload.insert("tool_use_id".into(), ready.call.id.clone().into());
            payload.insert("duration_ms".into(), json!(took.as_millis() as u64));
            outcome = self.tool_hook(event, ready, payload).await;
        }
        if let Some(text) = outcome.output {
            output.content.retain(|part| !matches!(part, ResultContent::Text { .. }));
            output.content.insert(0, ResultContent::text(text));
        }
        let more = ready.context.iter().chain(&outcome.block).chain(&outcome.context);
        output.content.extend(more.map(|text| ResultContent::text(added(text))));
        outcome.stop
    }
}

/// What a hook adds to a result.
fn added(text: &str) -> String {
    format!("[A hook of the user adds]\n{text}")
}

/// How a call is shown that was not checked, for example because it did not run.
pub(super) fn describe(tools: &ToolBox, cwd: &Path, call: &ToolCall) -> AgentEvent {
    let mut call = own_call(tools, call.clone());
    let title = match tools.get(&call.name) {
        Some(tool) => {
            call.name = tool.spec().name;
            call.input = tool.prepare(call.input);
            tool.title(&call.input, cwd)
        }
        None if call.name == "mcp" => mcp::title(&call.input),
        None => in_brief(&call.input),
    };
    AgentEvent::ToolStart { id: call.id, name: call.name, title, input: call.input }
}

/// Models know another way to name MCP tools from Claude Code: `mcp__server__tool`.
fn own_call(tools: &ToolBox, mut call: ToolCall) -> ToolCall {
    if call.name.starts_with("mcp__") && tools.get(&call.name).is_none() {
        call.input = json!({"tool": call.name, "arguments": call.input});
        call.name = "mcp".into();
    }
    call
}

/// Repairs the input and checks it against the tool's schema.
fn checked_input(tool: &dyn Tool, input: Value) -> Result<Value, String> {
    let schema = tool.spec().input_schema;
    let input = schema::coerce(&schema, tool.prepare(input));
    match schema::check(&schema, &input) {
        Ok(()) => Ok(input),
        Err(problem) => {
            Err(format!("The call was not run, because its input is not valid: {problem}."))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn calls_that_could_interfere_wait_for_each_other() {
        let read = |path: &str| Footprint::Read(vec![path.into()]);
        let edit = |path: &str| Footprint::Edit(vec![path.into()]);
        let conflict = |a: Footprint, b: Footprint| {
            assert_eq!(a.conflicts_with(&b), b.conflicts_with(&a));
            a.conflicts_with(&b)
        };
        assert!(!conflict(read("/w/a"), read("/w/a")));
        assert!(!conflict(edit("/w/a"), edit("/w/b")));
        assert!(conflict(edit("/w/a"), edit("/w/a")));
        assert!(conflict(edit("/w/a"), read("/w")));
        assert!(!conflict(edit("/w/a"), read("/w/b")));
        assert!(!conflict(Footprint::Look, read("/w/a")));
        assert!(!conflict(Footprint::Look, Footprint::Look));
        assert!(conflict(Footprint::Look, edit("/elsewhere/a")));
        assert!(conflict(Footprint::Look, Footprint::Command));
        assert!(conflict(Footprint::Command, read("/w/a")));
        assert!(conflict(Footprint::Command, Footprint::Command));
        assert!(!conflict(Footprint::Command, Footprint::Nothing));
        assert!(conflict(Footprint::Everything, Footprint::Nothing));
        assert!(!conflict(Footprint::Remote, edit("/w/a")));
    }
}
