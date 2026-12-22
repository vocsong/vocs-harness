//! Runs the tool calls of one reply: checks each, asks for approval, and runs what does not
//! interfere at the same time.

use std::{
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use serde_json::{Map, Value, json};
use tokio::{sync::watch, task::JoinSet};
use tokio_util::sync::CancellationToken;

use super::{AgentEvent, Approval, ApprovalRequest, Inner, Level, Outcome, Scope};
use crate::{
    checkpoints::Change,
    hooks::{self, Event, Permission},
    mcp, paths,
    permissions::{Access, Ask, Decision, rules::claude_tool},
    provider::anthropic::INVALID_JSON,
    session::EntryKind,
    tools::{Tool, ToolBox, ToolContext, ToolOutput, in_brief, schema},
    types::{ResultContent, ToolCall, ToolResult},
    util::first_line,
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

/// A call that may run.
struct Ready {
    call: ToolCall,
    tool: Arc<dyn Tool>,
    access: Access,
    title: String,
}

/// Why a call does not run.
struct Refused {
    /// The model gets this as the result.
    answer: String,
    /// Set if the run ends as well.
    outcome: Option<Outcome>,
}

impl From<String> for Refused {
    fn from(answer: String) -> Self {
        Self { answer, outcome: None }
    }
}

/// What a call can interfere with.
enum Footprint {
    Nothing,
    Read(Vec<PathBuf>),
    Edit(Vec<PathBuf>),
    /// A command that could change anything.
    Command,
    /// Something behind an MCP server or extension.
    Remote,
    /// It needs the user's attention, or changes what the other calls may do.
    Everything,
}

impl Footprint {
    fn of(tool: &dyn Tool, access: &Access, cwd: &std::path::Path) -> Self {
        if tool.runs_alone() {
            return Self::Everything;
        }
        let real = |paths: &[PathBuf]| paths.iter().map(|path| paths::real_path(path)).collect();
        match access {
            Access::Read(targets) => Self::Read(real(targets)),
            Access::Edit(targets) => Self::Edit(real(targets)),
            Access::Shell { .. } if access.is_read_only() => Self::Read(vec![cwd.to_owned()]),
            Access::Shell { .. } => Self::Command,
            Access::External { read_only: false, .. } => Self::Remote,
            _ => Self::Nothing,
        }
    }

    fn conflicts_with(&self, other: &Self) -> bool {
        use Footprint::{Command, Edit, Everything, Nothing, Read, Remote};
        match (self, other) {
            (Everything, _) | (_, Everything) => true,
            (Nothing, _) | (_, Nothing) | (Read(_), Read(_)) => false,
            (Remote, Remote) => true,
            (Remote, _) | (_, Remote) => false,
            (Command, _) | (_, Command) => true,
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
        let mut ends_run = false;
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
            match self.check(call, cancel).await {
                Ok(ready) => {
                    if let Access::Read(targets) | Access::Edit(targets) = &ready.access {
                        batch.visited.extend(targets.iter().cloned());
                    }
                    let footprint = Footprint::of(&*ready.tool, &ready.access, &self.cwd);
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
                    let output = ToolOutput::error(refused.answer);
                    results[index] = Some(self.answer(call, output));
                    batch.outcome = refused.outcome;
                }
            }
        }

        let mut collect = async |running: &mut JoinSet<(usize, (ToolResult, bool))>| {
            while let Some(finished) = running.join_next().await {
                if let Ok((index, (result, ends))) = finished {
                    results[index] = Some(result);
                    ends_run |= ends;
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
        } else if ends_run {
            batch.outcome.get_or_insert(Outcome::Declined);
        }
        for change in self.files.take_changes() {
            self.record_change(change);
        }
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
        });
    }

    /// Finds out whether a call can and may run.
    async fn check(
        self: &Arc<Self>,
        call: &ToolCall,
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
        let mut access = tool.access(&call.input, &self.cwd)?;

        let mut verdict = tokio::select! {
            verdict = self.before_tool(&**tool, &call) => verdict,
            () = cancel.cancelled() => return Err(STOPPED.to_owned().into()),
        };
        if let Some(input) = verdict.updated_input.take() {
            call.input = checked_input(&**tool, input).map_err(|error| {
                format!("A hook changed the input, and now it is not valid. {error}")
            })?;
            access = tool.access(&call.input, &self.cwd)?;
        }
        if let Some(reason) = verdict.stop {
            return Err(Refused {
                answer: "Not run, because a hook ended the run.".into(),
                outcome: Some(Outcome::Stopped { reason }),
            });
        }
        if let Some(reason) = verdict.block {
            return Err(format!("A hook blocked this call: {reason}").into());
        }

        let name = tool.permission_name(&call.input);
        let title = tool.title(&call.input, &self.cwd);
        let ask = match (self.engine.check(&name, &access), verdict.permission) {
            (Decision::Deny(reason), _) => return Err(reason.into()),
            // A hook can answer for the user, unless a rule says that the user wants to be asked.
            (Decision::Ask(ask), Some(Permission::Allow)) if !ask.by_rule => None,
            (Decision::Ask(ask), _) => Some(ask),
            (Decision::Allow, Some(Permission::Ask)) => {
                Some(Ask::new("was held back by a hook", None))
            }
            (Decision::Allow, _) => None,
        };
        if let Some(ask) = ask {
            self.approve(&call, &title, ask, cancel).await?;
        }
        Ok(Ready { call, tool: tool.clone(), access, title })
    }

    /// Asks the user's hooks and then the interceptors. Each sees what the one before it changed.
    async fn before_tool(&self, tool: &dyn Tool, call: &ToolCall) -> hooks::Outcome {
        let name = tool.permission_name(&call.input);
        let mut verdict = self.hook(Event::PreToolUse, &name, self.tool_payload(&name, call)).await;
        let mut call = call.clone();
        if let Some(input) = verdict.updated_input.take() {
            call.input = hooks::own_input(&call.name, &call.input, input);
            verdict.updated_input = Some(call.input.clone());
        }
        for interceptor in &self.shared.interceptors {
            if verdict.block.is_some() || verdict.stop.is_some() {
                break;
            }
            let other = interceptor.before_tool(&call).await;
            for message in other.messages {
                self.notice(Level::Info, message);
            }
            if let Some(input) = other.updated_input {
                call.input = input.clone();
                verdict.updated_input = Some(input);
            }
            verdict.permission = verdict.permission.max(other.permission);
            verdict.block = other.block;
            verdict.stop = other.stop;
        }
        verdict
    }

    fn tool_payload(&self, name: &str, call: &ToolCall) -> Map<String, Value> {
        Map::from_iter([
            ("tool_name".to_owned(), claude_tool(name).into()),
            ("tool_input".to_owned(), hooks::claude_input(&call.name, &call.input, &self.cwd)),
            ("tool_use_id".to_owned(), call.id.clone().into()),
        ])
    }

    async fn approve(
        self: &Arc<Self>,
        call: &ToolCall,
        title: &str,
        ask: Ask,
        cancel: &CancellationToken,
    ) -> Result<(), Refused> {
        if !self.frontend.can_ask() {
            return Err(format!(
                "Not allowed: this {}, which needs approval, and nobody is there to give it. Find another way, or say what you could not do.",
                ask.reason
            )
            .into());
        }
        self.notify(
            "permission_prompt",
            format!("Approval needed: {} {}", call.name, first_line(title, 100)),
        );
        let request = ApprovalRequest {
            call: call.clone(),
            title: title.to_owned(),
            reason: ask.reason,
            suggestions: ask.suggestions,
            agent: self.kind.as_ref().map(|kind| kind.name.clone()),
        };
        let approval = tokio::select! {
            approval = self.frontend.approve(request) => approval,
            () = cancel.cancelled() => return Err(STOPPED.to_owned().into()),
        };
        match approval {
            Approval::Once => Ok(()),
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
                Ok(())
            }
            Approval::Decline { feedback, stop } => {
                let answer = match feedback {
                    Some(feedback) => format!("The user declined this call and said: {feedback}"),
                    None => "The user declined this call.".into(),
                };
                Err(Refused { answer, outcome: stop.then_some(Outcome::Declined) })
            }
        }
    }

    async fn run_one(
        self: &Arc<Self>,
        ready: Ready,
        before: Vec<watch::Receiver<()>>,
        cancel: &CancellationToken,
    ) -> (ToolResult, bool) {
        for mut other in before {
            // Ends with an error once the other call is done, which is what we wait for.
            while other.changed().await.is_ok() {}
        }
        let Ready { call, tool, title, .. } = ready;
        if cancel.is_cancelled() {
            return (self.answer(&call, ToolOutput::error(STOPPED)), false);
        }
        self.emit(AgentEvent::ToolStart {
            id: call.id.clone(),
            name: call.name.clone(),
            title,
            input: call.input.clone(),
        });
        let cx = self.tool_context(&call.id, cancel);
        let mut output = tool.run(call.input.clone(), &cx).await;
        for change in self.files.take_changes() {
            self.record_change(change);
        }
        self.after_tool(&*tool, &call, &mut output, &cx).await;
        let ends_run = output.ends_run;
        let result = result(&call.id, &call.name, output);
        self.emit(AgentEvent::ToolEnd { id: call.id.clone(), result: result.clone() });
        (result, ends_run)
    }

    async fn after_tool(
        &self,
        tool: &dyn Tool,
        call: &ToolCall,
        output: &mut ToolOutput,
        cx: &ToolContext,
    ) {
        for interceptor in &self.shared.interceptors {
            interceptor.after_tool(call, output, cx).await;
        }
        if !self.shared.hooks.has(Event::PostToolUse) {
            return;
        }
        let name = tool.permission_name(&call.input);
        let mut payload = self.tool_payload(&name, call);
        let text = crate::types::join_text(&output.content);
        payload
            .insert("tool_response".into(), json!({"content": text, "is_error": output.is_error}));
        let outcome = self.hook(Event::PostToolUse, &name, payload).await;
        for text in outcome.block.into_iter().chain(outcome.context) {
            output.content.push(ResultContent::text(format!("[A hook of the user adds]\n{text}")));
        }
    }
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
        assert!(conflict(Footprint::Command, read("/w/a")));
        assert!(conflict(Footprint::Command, Footprint::Command));
        assert!(!conflict(Footprint::Command, Footprint::Nothing));
        assert!(conflict(Footprint::Everything, Footprint::Nothing));
        assert!(!conflict(Footprint::Remote, edit("/w/a")));
    }
}
