//! Runs the user's hook commands, with the same JSON contract as Claude Code.
//!
//! A hook gets a JSON object on stdin. Exit code 0 means success, with optional JSON on stdout.
//! Exit code 2 blocks the action, and stderr says why. Everything else is a failure: the user hears
//! about it, and the action goes ahead, unless the hook is set to block it then.

use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use futures_util::future::join_all;
use regex::Regex;
use serde::Deserialize;
use serde_json::{Map, Value, json};

use crate::{
    paths,
    permissions::rules::{Base, Rule, claude_agent, claude_tool},
    proc::{self, Shell},
    util::first_line,
};

/// What a hook adds to the conversation is cut after this many characters.
const MAX_TEXT: usize = 10_000;

#[derive(Debug, Clone, PartialEq, Default, Deserialize)]
#[serde(default)]
pub struct HookConfig {
    /// Which tools, or what else the event is about: names or a regular expression. Empty means
    /// all.
    pub matcher: Option<String>,
    pub hooks: Vec<HookCommand>,
}

#[derive(Debug, Clone, PartialEq, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct HookCommand {
    #[serde(rename = "type")]
    pub kind: String,
    pub command: String,
    /// With arguments, `command` is a program that runs without a shell.
    pub args: Option<Vec<String>>,
    /// A permission rule. The hook only runs for tool calls that it is about.
    #[serde(rename = "if")]
    pub condition: Option<String>,
    /// In seconds.
    pub timeout: Option<f64>,
    /// `bash` or `powershell`.
    pub shell: Option<String>,
    /// `block`: what the hook was asked about does not happen if the hook fails.
    pub on_failure: Option<String>,
    /// Runs beside the agent, which hears of the result with its next request.
    #[serde(rename = "async")]
    pub background: bool,
    pub async_rewake: bool,
}

impl HookCommand {
    fn is_command(&self) -> bool {
        matches!(self.kind.as_str(), "" | "command")
    }

    /// Whether the agent goes on without waiting for it.
    fn in_background(&self) -> bool {
        self.background || self.async_rewake
    }

    fn blocks_on_failure(&self) -> bool {
        self.on_failure.as_deref() == Some("block")
    }

    fn name(&self) -> String {
        first_line(&self.command, 60)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Event {
    PreToolUse,
    PermissionRequest,
    PostToolUse,
    PostToolUseFailure,
    UserPromptSubmit,
    Stop,
    SubagentStart,
    SubagentStop,
    SessionStart,
    SessionEnd,
    PreCompact,
    Notification,
}

impl Event {
    pub const ALL: [Self; 12] = [
        Self::PreToolUse,
        Self::PermissionRequest,
        Self::PostToolUse,
        Self::PostToolUseFailure,
        Self::UserPromptSubmit,
        Self::Stop,
        Self::SubagentStart,
        Self::SubagentStop,
        Self::SessionStart,
        Self::SessionEnd,
        Self::PreCompact,
        Self::Notification,
    ];

    pub fn name(self) -> String {
        format!("{self:?}")
    }

    /// Whether the caller does something with a block. For other events, the user hears about it.
    fn can_block(self) -> bool {
        !matches!(
            self,
            Self::SubagentStart | Self::SessionStart | Self::SessionEnd | Self::Notification
        )
    }

    fn timeout(self) -> Duration {
        match self {
            // Nobody wants to wait for these.
            Self::SessionEnd => Duration::from_millis(1500),
            Self::UserPromptSubmit => Duration::from_secs(30),
            _ => Duration::from_secs(600),
        }
    }

    /// What a matcher can call the subject of the event: by its name here, or as in Claude Code.
    /// `None` if matchers have no meaning.
    fn names(self, subject: &str) -> Option<Vec<&str>> {
        let other = match self {
            Self::UserPromptSubmit | Self::Stop => return None,
            Self::SubagentStart | Self::SubagentStop => vec![claude_agent(subject)],
            _ if subject == "agent" => vec!["Agent", "Task"],
            _ => vec![claude_tool(subject)],
        };
        Some([vec![subject], other].concat())
    }
}

/// What a hook may say about a permission.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Permission {
    Allow,
    Ask,
    Deny,
}

/// The combined answer of all hooks for one event.
#[derive(Debug, Default, PartialEq)]
pub struct Outcome {
    /// Why the action must not go ahead.
    pub block: Option<String>,
    /// The user's message has been dealt with already, so the model need not see it.
    pub handled: bool,
    pub permission: Option<Permission>,
    /// Why the user has to decide.
    pub reason: Option<String>,
    pub updated_input: Option<Value>,
    /// Replaces the text of the user's message.
    pub text: Option<String>,
    /// Replaces what the model sees of a result.
    pub output: Option<String>,
    /// Text for the model.
    pub context: Vec<String>,
    /// Ends the whole run, with a reason for the user.
    pub stop: Option<String>,
    /// A name for the session.
    pub title: Option<String>,
    /// Text for the user.
    pub messages: Vec<String>,
}

impl Outcome {
    /// Adds what another hook said. The strictest answer wins.
    pub fn add(&mut self, other: Self) {
        if let Some(reason) = other.block {
            self.block = Some(match self.block.take() {
                Some(block) => format!("{block}\n{reason}"),
                None => reason,
            });
        }
        if other.permission > self.permission {
            self.permission = other.permission;
            self.reason = other.reason;
        }
        self.updated_input = other.updated_input.or(self.updated_input.take());
        self.output = other.output.or(self.output.take());
        self.stop = self.stop.take().or(other.stop);
        self.title = other.title.or(self.title.take());
        self.context.extend(other.context);
        self.messages.extend(other.messages);
    }
}

/// Something that hooks can be set for.
pub struct Occasion<'a> {
    pub event: Event,
    /// What matchers look at: the tool, the type of a subagent, how a session starts.
    pub subject: &'a str,
    pub payload: Map<String, Value>,
    /// Whether a permission rule is about this. Always `false` without a tool call.
    pub is_meant: &'a (dyn Fn(&str) -> bool + Send + Sync),
    /// Takes what hooks have to say that run in the background. A block means that the model
    /// needs to hear of it now.
    pub later: Later,
}

pub type Later = Arc<dyn Fn(Outcome) + Send + Sync>;

#[derive(Debug)]
pub struct Hooks {
    config: BTreeMap<String, Vec<HookConfig>>,
    shell: Shell,
    cwd: PathBuf,
    /// The project's settings are there, so its scripts are as well.
    root: PathBuf,
}

impl Hooks {
    pub fn new(config: BTreeMap<String, Vec<HookConfig>>, shell: Shell, cwd: PathBuf) -> Self {
        let root = paths::project_root(&cwd);
        Self { config, shell, cwd, root }
    }

    pub fn has(&self, event: Event) -> bool {
        self.config.get(&event.name()).is_some_and(|hooks| !hooks.is_empty())
    }

    /// Runs every hook that matches, at the same time.
    pub async fn run(&self, occasion: Occasion<'_>) -> Outcome {
        let Occasion { event, subject, mut payload, is_meant, later } = occasion;
        let mut outcome = Outcome::default();
        let Some(configs) = self.config.get(&event.name()) else {
            return outcome;
        };
        let names = event.names(subject);
        let mut hooks: Vec<&HookCommand> = Vec::new();
        for config in configs {
            // A matcher that cannot be read matches, because the hook could be a guard.
            let matches = names
                .as_ref()
                .is_none_or(|names| matches(config.matcher.as_deref(), names).unwrap_or(true));
            for hook in config.hooks.iter().filter(|_| matches) {
                if hooks.contains(&hook)
                    || !(hook.is_command() || hook.blocks_on_failure())
                    || hook.condition.as_deref().is_some_and(|rule| !is_meant(rule))
                {
                    continue;
                }
                hooks.push(hook);
            }
        }
        if hooks.is_empty() {
            return outcome;
        }
        payload.insert("hook_event_name".into(), event.name().into());
        payload.insert("cwd".into(), self.cwd.to_string_lossy().into());
        let input: Arc<str> = Value::Object(payload).to_string().into();
        let work = |hook: &HookCommand| {
            let (hook, input) = (hook.clone(), input.clone());
            let place = (self.cwd.clone(), self.root.clone());
            answer(self.shell.clone(), place, event, hook, input)
        };
        for hook in hooks.iter().filter(|hook| hook.in_background()) {
            let (work, later) = (work(hook), later.clone());
            tokio::spawn(async move { later(work.await) });
        }
        let now = hooks.into_iter().filter(|hook| !hook.in_background());
        for answer in join_all(now.map(work)).await {
            outcome.add(answer);
        }
        outcome
    }
}

/// What will not work as written. Hooks can be guards, so that should not go unnoticed. `own` is
/// whether they were written for this harness: Claude Code has more events.
pub fn problems(config: &BTreeMap<String, Vec<HookConfig>>, own: bool) -> Vec<String> {
    let mut problems = Vec::new();
    for (event, configs) in config {
        if !Event::ALL.iter().any(|known| known.name() == *event) {
            if own {
                problems.push(format!("there is no hook event \"{event}\""));
            }
            continue;
        }
        for config in configs {
            problems.extend(matches(config.matcher.as_deref(), &[]).err());
            for hook in &config.hooks {
                if !hook.is_command() {
                    problems.push(format!(
                        "a {event} hook has the type \"{}\", but only the type \"command\" runs here",
                        hook.kind
                    ));
                } else if hook.command.trim().is_empty() {
                    problems.push(format!("a {event} hook has no command, so it does nothing"));
                }
                let is_known = |word: &&str| matches!(*word, "block" | "continue");
                if let Some(other) = hook.on_failure.as_deref().filter(|word| !is_known(word)) {
                    problems.push(format!(
                        "a {event} hook lets everything go on when it fails, because `onFailure` is \"{other}\" and not \"block\""
                    ));
                }
                let base = Base { cwd: PathBuf::new(), root: PathBuf::new() };
                let rule = hook.condition.as_deref().map(|rule| Rule::parse(rule, &base));
                if let Some(Err(problem)) = rule {
                    problems.push(format!("a {event} hook runs for every call, because {problem}"));
                }
            }
        }
    }
    problems
}

/// Whether a matcher is about something with one of these names. It is a list of names if it can
/// be one, and otherwise a regular expression that has to find something in a name.
fn matches(matcher: Option<&str>, names: &[&str]) -> Result<bool, String> {
    let Some(matcher) = matcher.map(str::trim).filter(|matcher| !matches!(*matcher, "" | "*"))
    else {
        return Ok(true);
    };
    if matcher.chars().all(|c| c.is_ascii_alphanumeric() || "_- ,|".contains(c)) {
        return Ok(matcher.split(['|', ',']).any(|name| names.contains(&name.trim())));
    }
    let regex = Regex::new(matcher).map_err(|_| {
        format!(
            "the hook matcher \"{matcher}\" is not a valid regular expression here, so it matches everything"
        )
    })?;
    Ok(names.iter().any(|name| regex.is_match(name)))
}

/// Runs one hook and reads its answer.
async fn answer(
    shell: Shell,
    (cwd, root): (PathBuf, PathBuf),
    event: Event,
    hook: HookCommand,
    input: Arc<str>,
) -> Outcome {
    let result = run(shell, &cwd, &root, event, &hook, &input).await;
    let problem = match result.and_then(|result| read(event, &hook, &result)) {
        Ok(outcome) => return outcome,
        Err(problem) => format!("The {event:?} hook `{}` failed: {problem}", hook.name()),
    };
    let mut outcome = Outcome::default();
    // An agent that has to go on because of a broken hook could not do anything about it.
    let is_end = matches!(event, Event::Stop | Event::SubagentStop);
    if hook.blocks_on_failure() && !hook.in_background() && event.can_block() && !is_end {
        outcome.block = Some(problem);
    } else {
        outcome.messages.push(problem);
    }
    outcome
}

async fn run(
    shell: Shell,
    cwd: &Path,
    root: &Path,
    event: Event,
    hook: &HookCommand,
    input: &str,
) -> Result<proc::Captured, String> {
    if !hook.is_command() {
        return Err(format!("hooks of the type \"{}\" do not run here", hook.kind));
    }
    let dir = root.to_string_lossy();
    let fill =
        |text: &str| text.replace("${CLAUDE_PROJECT_DIR}", &dir).replace("${VH_PROJECT_DIR}", &dir);
    let mut command = match &hook.args {
        Some(args) => {
            let program = fill(&hook.command);
            // Windows cannot start a shell script by itself.
            let mut command = if cfg!(windows) && program.ends_with(".sh") && shell.is_posix() {
                let mut command = proc::program(&shell.program.to_string_lossy());
                command.arg(program);
                command
            } else {
                proc::program(&program)
            };
            command.args(args.iter().map(|arg| fill(arg)));
            command
        }
        None => {
            let shell = match hook.shell.as_deref() {
                Some("powershell") => Shell::powershell(),
                _ => shell,
            };
            // bash finds the folder in its environment.
            let text = if shell.is_posix() { hook.command.clone() } else { fill(&hook.command) };
            shell.command(&text).map_err(|error| error.to_string())?
        }
    };
    command.current_dir(cwd).env("CLAUDE_PROJECT_DIR", &*dir).env("VH_PROJECT_DIR", &*dir);
    let own = hook.timeout.filter(|seconds| *seconds > 0.0 && seconds.is_finite());
    let own = own.map(|seconds| Duration::from_secs_f64(seconds.min(86_400.0)));
    let timeout = match own.unwrap_or(event.timeout()) {
        _ if hook.background && !hook.async_rewake => Duration::from_secs(86_400),
        timeout if event == Event::SessionEnd => timeout.min(Duration::from_secs(60)),
        timeout => timeout,
    };
    // A hook may start something and leave it running.
    let result = proc::capture(command, Some(input), timeout, proc::Rest::Keep).await;
    result.map_err(|error| error.to_string())
}

/// Reads the answer of a hook that has ended. An error says why it failed.
fn read(event: Event, hook: &HookCommand, result: &proc::Captured) -> Result<Outcome, String> {
    let (stdout, stderr) = (result.stdout.trim(), result.stderr.trim());
    let is_json = |text: &str| text.starts_with('{') && text.ends_with('}');
    // What runs for long may also print how it is getting on.
    let line = || stdout.lines().rev().map(str::trim).find(|line| is_json(line));
    let answer = is_json(stdout).then_some(stdout);
    let answer = answer.or_else(|| hook.in_background().then(line).flatten());
    let json = answer.map(|answer| {
        serde_json::from_str::<Value>(answer)
            .map_err(|error| format!("it printed JSON that cannot be read: {error}"))
    });
    let has_json = matches!(json, Some(Ok(_)));
    let blocks = result.code == Some(2);
    if !blocks && result.code != Some(0) && (!has_json || hook.blocks_on_failure()) {
        let code = result.code.map_or("a signal".into(), |code| format!("exit code {code}"));
        return Err(format!("{code}. {}", first_line(stderr, 200)).trim_end().to_owned());
    }
    let mut outcome = match json {
        Some(Ok(json)) => read_json(&json, &hook.name()),
        // Without JSON, a block is still a block.
        Some(Err(problem)) if !blocks => return Err(problem),
        _ => Outcome::default(),
    };
    if blocks {
        outcome.permission = None;
        let reason = [stderr, if hook.async_rewake { stdout } else { "" }];
        let reason = reason.into_iter().find(|reason| !reason.is_empty());
        let reason = reason.map_or_else(|| blocked_by(&hook.name()), cut);
        outcome.block.get_or_insert(reason);
    } else if !has_json
        && !stdout.is_empty()
        && matches!(event, Event::UserPromptSubmit | Event::SessionStart | Event::PreCompact)
    {
        // Plain text is for the model, but only where Claude Code treats it so.
        outcome.context.push(cut(stdout));
    }
    if hook.in_background() {
        // It comes too late to decide anything, and what it says is for the model.
        outcome.context.append(&mut outcome.messages);
        let block = outcome.block.filter(|_| hook.async_rewake);
        return Ok(Outcome { block, context: outcome.context, ..Outcome::default() });
    }
    let is_answer = event.can_block() && !(blocks && event == Event::PermissionRequest);
    let reasons = [&mut outcome.block, &mut outcome.stop];
    for reason in reasons.into_iter().filter(|_| !is_answer).filter_map(Option::take) {
        outcome.messages.push(format!("The {event:?} hook `{}` says: {reason}", hook.name()));
    }
    Ok(outcome)
}

fn read_json(json: &Value, name: &str) -> Outcome {
    let text = |value: &Value, key: &str| value.get(key).and_then(Value::as_str).map(str::to_owned);
    let mut outcome = Outcome::default();
    let reason = text(json, "reason");
    outcome.messages.extend(text(json, "systemMessage"));
    if json.get("continue") == Some(&Value::Bool(false)) {
        let reason = text(json, "stopReason");
        outcome.stop = Some(reason.unwrap_or_else(|| format!("stopped by the hook `{name}`")));
    }
    match json.get("decision").and_then(Value::as_str) {
        Some("block") => outcome.block = Some(reason.clone().unwrap_or_else(|| blocked_by(name))),
        Some("approve") => outcome.permission = Some(Permission::Allow),
        _ => {}
    }
    let Some(specific) = json.get("hookSpecificOutput") else {
        return outcome;
    };
    let input =
        |value: &Value| value.get("updatedInput").filter(|input| input.is_object()).cloned();
    outcome.context.extend(text(specific, "additionalContext").map(|text| cut(&text)));
    outcome.title = text(specific, "sessionTitle");
    outcome.updated_input = input(specific);
    let output = ["updatedToolOutput", "updatedMCPToolOutput"];
    outcome.output = output.iter().find_map(|key| specific.get(*key)).map(output_text);
    outcome.reason = text(specific, "permissionDecisionReason").or(reason);
    match specific.get("permissionDecision").and_then(Value::as_str) {
        Some("allow") => outcome.permission = Some(Permission::Allow),
        Some("ask" | "defer") => outcome.permission = Some(Permission::Ask),
        Some("deny") => {
            outcome.permission = Some(Permission::Deny);
            outcome.block = Some(outcome.reason.clone().unwrap_or_else(|| blocked_by(name)));
        }
        _ => {}
    }
    // The answer to a PermissionRequest.
    let Some(decision) = specific.get("decision") else {
        return outcome;
    };
    match decision.get("behavior").and_then(Value::as_str) {
        Some("allow") => {
            outcome.permission = Some(Permission::Allow);
            outcome.updated_input = input(decision);
        }
        Some("deny") => {
            let reason = text(decision, "message").unwrap_or_else(|| blocked_by(name));
            outcome.permission = Some(Permission::Deny);
            outcome.stop =
                (decision.get("interrupt") == Some(&Value::Bool(true))).then(|| reason.clone());
            outcome.block = Some(reason);
        }
        _ => {}
    }
    outcome
}

fn blocked_by(name: &str) -> String {
    format!("blocked by the hook `{name}`")
}

fn cut(text: &str) -> String {
    match text.char_indices().nth(MAX_TEXT) {
        Some((end, _)) => format!("{}\n[Cut after {MAX_TEXT} characters]", &text[..end]),
        None => text.to_owned(),
    }
}

/// The text of a result as a hook wants the model to see it: plain, as parts, or in the shape in
/// which the hook got it.
fn output_text(value: &Value) -> String {
    let texts = |keys: &[&str]| {
        let texts = keys.iter().filter_map(|key| value.get(*key)?.as_str());
        texts.filter(|text| !text.is_empty()).collect::<Vec<_>>().join("\n")
    };
    match value {
        Value::String(text) => text.clone(),
        Value::Array(parts) => {
            let texts = parts.iter().filter_map(|part| part.get("text")?.as_str());
            texts.collect::<Vec<_>>().join("\n")
        }
        Value::Object(object) if object.contains_key("stdout") => texts(&["stdout", "stderr"]),
        Value::Object(object) if object.contains_key("content") => output_text(&object["content"]),
        other => other.to_string(),
    }
}

/// What a hook gets as the response of a tool. The shape is Claude Code's where scripts rely on it.
pub fn claude_response(tool: &str, input: &Value, text: &str) -> Value {
    match tool {
        "bash" => json!({"stdout": text, "stderr": "", "interrupted": false, "isImage": false}),
        "read" | "write" | "edit" => json!({"filePath": input["file_path"], "content": text}),
        _ => json!({"content": text}),
    }
}

/// Rules that would allow a call, as Claude Code offers them.
pub fn suggestions(rules: &[String]) -> Value {
    if rules.is_empty() {
        return json!([]);
    }
    let rules = rules.iter().map(|rule| match rule.trim_end_matches(')').split_once('(') {
        Some((tool, content)) => json!({"toolName": tool, "ruleContent": content}),
        None => json!({"toolName": rule}),
    });
    json!([{
        "type": "addRules",
        "rules": rules.collect::<Vec<_>>(),
        "behavior": "allow",
        "destination": "localSettings",
    }])
}

/// The input of a tool call as Claude Code's tools would have it, for hook scripts written for it.
pub fn claude_input(tool: &str, input: &Value, cwd: &Path) -> Value {
    // Hooks see an MCP tool under its own name, so they get its own arguments as well.
    if tool == "mcp" && input.get("tool").is_some() {
        return input.get("arguments").cloned().unwrap_or_else(|| json!({}));
    }
    let mut input = input.clone();
    let Some(object) = input.as_object_mut() else {
        return input;
    };
    match tool {
        "read" | "write" | "edit" => {
            if let Some(path) = object.get("path").and_then(Value::as_str) {
                let path = paths::resolve(cwd, path).to_string_lossy().into_owned();
                object.insert("file_path".into(), path.into());
            }
            let edits = object.get("edits").and_then(Value::as_array).cloned();
            if let Some([edit]) = edits.as_deref() {
                object.insert("old_string".into(), edit["oldText"].clone());
                object.insert("new_string".into(), edit["newText"].clone());
            }
        }
        "bash" => {
            if let Some(background) = object.shift_remove("background") {
                object.insert("run_in_background".into(), background);
            }
            if let Some(seconds) = object.get("timeout").and_then(Value::as_u64) {
                object.insert("timeout".into(), seconds.saturating_mul(1000).into());
            }
        }
        "agent" => {
            let kind = object.shift_remove("type");
            let kind = kind.as_ref().and_then(Value::as_str).unwrap_or("general");
            object.insert("subagent_type".into(), claude_agent(kind).into());
        }
        _ => {}
    }
    input
}

/// Turns the input that a hook returned back into this harness's own shape.
pub fn own_input(tool: &str, before: &Value, mut input: Value) -> Value {
    if tool == "mcp"
        && let Some(name) = before.get("tool")
    {
        return json!({"tool": name, "arguments": input});
    }
    let Some(object) = input.as_object_mut() else {
        return input;
    };
    match tool {
        "read" | "write" | "edit" => {
            if let Some(path) = object.shift_remove("file_path") {
                object.insert("path".into(), path);
            }
            let old = object.shift_remove("old_string");
            let new = object.shift_remove("new_string");
            if let (Some(old), Some(new)) = (old, new) {
                object.insert("edits".into(), json!([{"oldText": old, "newText": new}]));
            }
        }
        "bash" => {
            if let Some(background) = object.shift_remove("run_in_background") {
                object.insert("background".into(), background);
            }
            if let Some(ms) = object.get("timeout").and_then(Value::as_u64) {
                object.insert("timeout".into(), ms.div_ceil(1000).max(1).into());
            }
        }
        "agent" => {
            if let Some(kind) = object.shift_remove("subagent_type") {
                object.insert("type".into(), kind);
            }
        }
        _ => {}
    }
    input
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hooks(event: &str, matcher: &str, hooks: Vec<HookCommand>) -> Hooks {
        let config = HookConfig { matcher: Some(matcher.into()), hooks };
        let config = BTreeMap::from([(event.to_owned(), vec![config])]);
        Hooks::new(config, Shell::find(None), std::env::temp_dir())
    }

    fn command(command: &str) -> HookCommand {
        HookCommand { command: command.into(), timeout: Some(20.0), ..HookCommand::default() }
    }

    async fn run(hooks: Hooks, event: Event, subject: &str) -> Outcome {
        run_with(hooks, event, subject, &|_| true, Arc::new(|_| {})).await
    }

    async fn run_with(
        hooks: Hooks,
        event: Event,
        subject: &str,
        is_meant: &(dyn Fn(&str) -> bool + Send + Sync),
        later: Later,
    ) -> Outcome {
        let payload = Map::from_iter([("tool_name".to_owned(), json!(claude_tool(subject)))]);
        hooks.run(Occasion { event, subject, payload, is_meant, later }).await
    }

    async fn pre(matcher: &str, tool: &str, commands: &[&str]) -> Outcome {
        let commands = commands.iter().map(|text| command(text)).collect();
        run(hooks("PreToolUse", matcher, commands), Event::PreToolUse, tool).await
    }

    /// Reads the answer of a hook without running one.
    fn say(event: Event, code: i32, stdout: &str, stderr: &str) -> Result<Outcome, String> {
        let result =
            proc::Captured { code: Some(code), stdout: stdout.into(), stderr: stderr.into() };
        read(event, &command("check"), &result)
    }

    fn specific(event: Event, value: Value) -> Outcome {
        say(event, 0, &json!({"hookSpecificOutput": value}).to_string(), "").unwrap()
    }

    #[tokio::test]
    async fn hooks_get_the_event_on_stdin() {
        let outcome = pre("", "bash", &["cat >&2; exit 2"]).await;
        let seen: Value = serde_json::from_str(&outcome.block.unwrap()).unwrap();
        assert_eq!(seen["hook_event_name"], "PreToolUse");
        assert_eq!(seen["tool_name"], "Bash");
        assert!(seen["cwd"].is_string());
    }

    #[test]
    fn exit_code_2_blocks_with_stderr() {
        let block = |stdout: &str, stderr: &str| {
            let outcome = say(Event::PreToolUse, 2, stdout, stderr).unwrap();
            assert_eq!(outcome.permission, None);
            outcome.block.unwrap()
        };
        assert_eq!(block("", "use pnpm\n"), "use pnpm");
        assert_eq!(block("", ""), "blocked by the hook `check`");
        assert_eq!(block("{ no json }", "use pnpm"), "use pnpm");
        assert_eq!(block(r#"{"decision":"block","reason":"json"}"#, "stderr"), "json");
        let allow = r#"{"hookSpecificOutput":{"permissionDecision":"allow"}}"#;
        assert_eq!(block(allow, "no"), "no");
        // Nothing can be blocked here, so the user hears about it.
        let outcome = say(Event::SessionStart, 2, "", "old node").unwrap();
        assert_eq!(outcome.block, None);
        assert_eq!(outcome.messages, ["The SessionStart hook `check` says: old node"]);
        assert_eq!(say(Event::PermissionRequest, 2, "", "x").unwrap().block, None);
    }

    #[test]
    fn json_output_is_understood() {
        let json = json!({"systemMessage": "hi", "hookSpecificOutput": {
            "permissionDecision": "allow",
            "updatedInput": {"command": "ls"},
            "additionalContext": "note",
        }});
        // The exit code does not matter then.
        for code in [0, 1] {
            let outcome = say(Event::PreToolUse, code, &json.to_string(), "").unwrap();
            assert_eq!(outcome.permission, Some(Permission::Allow));
            assert_eq!(outcome.updated_input, Some(json!({"command": "ls"})));
            assert_eq!(outcome.context, ["note"]);
            assert_eq!(outcome.messages, ["hi"]);
            assert_eq!(outcome.block, None);
        }
        let ask = json!({"permissionDecision": "ask", "permissionDecisionReason": "why"});
        let outcome = specific(Event::PreToolUse, ask);
        assert_eq!(outcome.permission, Some(Permission::Ask));
        assert_eq!(outcome.reason.as_deref(), Some("why"));
        let outcome =
            say(Event::Stop, 0, r#"{"continue": false, "stopReason": "enough"}"#, "").unwrap();
        assert_eq!(outcome.stop.as_deref(), Some("enough"));
        let title = json!({"sessionTitle": "Login"});
        assert_eq!(specific(Event::SessionStart, title).title.as_deref(), Some("Login"));
    }

    #[test]
    fn a_permission_request_has_its_own_answer() {
        let allow = json!({"decision": {"behavior": "allow", "updatedInput": {"a": 1}}});
        let outcome = specific(Event::PermissionRequest, allow);
        assert_eq!(outcome.permission, Some(Permission::Allow));
        assert_eq!(outcome.updated_input, Some(json!({"a": 1})));
        let deny = json!({"decision": {"behavior": "deny", "message": "no", "interrupt": true}});
        let outcome = specific(Event::PermissionRequest, deny);
        assert_eq!((outcome.block.as_deref(), outcome.stop.as_deref()), (Some("no"), Some("no")));
    }

    #[test]
    fn a_result_can_be_replaced_in_several_shapes() {
        for (output, text) in [
            (json!("plain"), "plain"),
            (json!([{"type": "text", "text": "a"}, {"type": "text", "text": "b"}]), "a\nb"),
            (json!({"stdout": "out", "stderr": "err", "interrupted": false}), "out\nerr"),
            (json!({"stdout": "out", "stderr": ""}), "out"),
            (json!({"content": [{"type": "text", "text": "a"}]}), "a"),
        ] {
            let outcome = specific(Event::PostToolUse, json!({"updatedToolOutput": output}));
            assert_eq!(outcome.output.as_deref(), Some(text));
        }
    }

    #[tokio::test]
    async fn the_strictest_answer_wins() {
        let say = |decision: &str| {
            format!(
                r#"echo '{{"hookSpecificOutput":{{"permissionDecision":"{decision}","permissionDecisionReason":"{decision}!"}}}}'"#
            )
        };
        let outcome = pre("", "bash", &[&say("allow"), &say("ask")]).await;
        assert_eq!(outcome.permission, Some(Permission::Ask));
        assert_eq!(outcome.reason.as_deref(), Some("ask!"));
        let outcome = pre("", "bash", &[&say("deny"), &say("allow")]).await;
        assert_eq!(outcome.permission, Some(Permission::Deny));
        assert_eq!(outcome.block.as_deref(), Some("deny!"));
    }

    #[tokio::test]
    async fn failures_block_only_where_they_should() {
        let outcome = pre("", "bash", &["echo oops >&2; exit 1", "exit 0"]).await;
        assert_eq!(outcome.block, None);
        assert_eq!(
            outcome.messages,
            ["The PreToolUse hook `echo oops >&2; exit 1` failed: exit code 1. oops"]
        );
        assert!(say(Event::PreToolUse, 0, "{ no json }", "").is_err());

        let guard = |text: &str| HookCommand {
            on_failure: Some("block".into()),
            timeout: Some(1.0),
            ..command(text)
        };
        let json = r#"echo '{"systemMessage":"x"}'; exit 1"#;
        for text in ["exit 1", json, "echo '{ no }'", "sleep 9", "no-such-program-here"] {
            let hooks = hooks("PreToolUse", "", vec![guard(text)]);
            let outcome = run(hooks, Event::PreToolUse, "bash").await;
            assert!(outcome.block.is_some_and(|reason| reason.contains("failed")), "{text}");
        }
        // Another kind of hook cannot do its duty.
        let other = HookCommand { kind: "http".into(), ..guard("") };
        let outcome = run(hooks("PreToolUse", "", vec![other]), Event::PreToolUse, "bash").await;
        assert!(outcome.block.unwrap().contains("\"http\" do not run here"));
        let outcome = run(hooks("Stop", "", vec![guard("exit 1")]), Event::Stop, "").await;
        assert!(outcome.block.is_none() && outcome.messages.len() == 1);
    }

    #[test]
    fn matchers_are_lists_or_expressions() {
        let is_about = |event: Event, matcher: &str, subject: &str| {
            matches(Some(matcher), &event.names(subject).unwrap()).unwrap()
        };
        let tool = |matcher: &str, tool: &str| is_about(Event::PreToolUse, matcher, tool);
        for matcher in ["", "*", "Edit|Write", "Write, Edit", "edit", "^(Edit|Write)$", "E.*"] {
            assert!(tool(matcher, "edit"), "{matcher}");
        }
        // Only an expression finds a part of a name.
        assert!(!tool("Ed", "edit") && !tool("Bash", "edit") && !tool("Edit|Write", "read"));
        assert!(tool("mcp__git.*", "mcp__github__x") && tool(".*__x", "mcp__github__x"));
        assert!(!tool("mcp__github", "mcp__github__x") && tool("mcp__github__x", "mcp__github__x"));
        assert!(tool("Task", "agent") && tool("Agent", "agent"));
        assert!(is_about(Event::SubagentStop, "Explore", "explore"));
        assert!(is_about(Event::SubagentStart, "general-purpose", "general"));
        assert!(matches(Some("(?=x)"), &["edit"]).is_err());
        assert_eq!(Event::Stop.names(""), None);
    }

    #[tokio::test]
    async fn a_matcher_or_condition_decides_whether_a_hook_runs() {
        assert_eq!(pre("Edit", "bash", &["exit 2"]).await, Outcome::default());
        assert!(pre("(?=Edit)", "bash", &["exit 2"]).await.block.is_some());
        let guard = HookCommand { condition: Some("Bash(rm *)".into()), ..command("exit 2") };
        for (is_meant, blocks) in [(true, true), (false, false)] {
            let hooks = hooks("PreToolUse", "", vec![guard.clone()]);
            let is_meant = |rule: &str| rule == "Bash(rm *)" && is_meant;
            let later: Later = Arc::new(|_| {});
            let outcome = run_with(hooks, Event::PreToolUse, "bash", &is_meant, later).await;
            assert_eq!(outcome.block.is_some(), blocks);
        }
    }

    #[test]
    fn plain_output_is_context_only_in_some_places() {
        let context = |event: Event| say(event, 0, "remember\n", "").unwrap().context;
        for event in [Event::UserPromptSubmit, Event::SessionStart, Event::PreCompact] {
            assert_eq!(context(event), ["remember"]);
        }
        assert!(context(Event::PreToolUse).is_empty() && context(Event::Stop).is_empty());
        let long = "x".repeat(MAX_TEXT + 5);
        let context = say(Event::SessionStart, 0, &long, "").unwrap().context;
        assert!(context[0].ends_with("[Cut after 10000 characters]"));
    }

    #[tokio::test]
    async fn arguments_need_no_shell() {
        let args = ["-c", "echo \"$1|$CLAUDE_PROJECT_DIR\" >&2; exit 2", "x", "a b $HOME '\""];
        let hook = HookCommand {
            command: Shell::find(None).program.to_string_lossy().into_owned(),
            args: Some(args.map(str::to_owned).to_vec()),
            timeout: Some(20.0),
            ..HookCommand::default()
        };
        let outcome = run(hooks("PreToolUse", "", vec![hook]), Event::PreToolUse, "bash").await;
        let root = paths::project_root(&std::env::temp_dir());
        assert_eq!(outcome.block.unwrap(), format!("a b $HOME '\"|{}", root.display()));
    }

    #[tokio::test]
    async fn hooks_in_the_background_answer_later() {
        let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();
        let later: Later = Arc::new(move |outcome| drop(sender.send(outcome)));
        let json = r#"echo running; echo '{"systemMessage":"a","hookSpecificOutput":{"additionalContext":"b","permissionDecision":"deny"}}'"#;
        let slow = HookCommand { background: true, ..command(json) };
        let hook = hooks("PostToolUse", "", vec![slow]);
        let now = run_with(hook, Event::PostToolUse, "bash", &|_| true, later.clone()).await;
        assert_eq!(now, Outcome::default());
        let then = receiver.recv().await.unwrap();
        let context = vec!["b".to_owned(), "a".to_owned()];
        assert_eq!(then, Outcome { context, ..Outcome::default() });

        let rewake = HookCommand { async_rewake: true, ..command("echo broken; exit 2") };
        let hook = hooks("SessionStart", "", vec![rewake]);
        run_with(hook, Event::SessionStart, "startup", &|_| true, later).await;
        assert_eq!(receiver.recv().await.unwrap().block.as_deref(), Some("broken"));
    }

    #[test]
    fn problems_are_found_before_they_matter() {
        let config = json!({
            "PreToolUse": [
                {"matcher": "(?=x)", "hooks": [{"type": "http", "url": "http://x"}]},
                {"matcher": "Bash", "hooks": [{"type": "command", "command": "x", "if": "Bash(ls"}]},
                {"hooks": [{"type": "command", "command": "x", "onFailure": "deny"}]},
            ],
            "PreToolUsed": [],
        });
        let config: BTreeMap<String, Vec<HookConfig>> = serde_json::from_value(config).unwrap();
        let found = problems(&config, true);
        assert_eq!(found.len(), 5, "{found:?}");
        assert!(found[0].contains("(?=x)") && found[1].contains("\"http\""));
        assert!(found[2].contains("runs for every call") && found[3].contains("\"deny\""));
        assert!(found[4].contains("PreToolUsed"));
        assert_eq!(problems(&config, false).len(), 4);
    }

    #[test]
    fn input_converts_both_ways() {
        let cwd = std::env::temp_dir();
        for (tool, ours, theirs) in [
            (
                "bash",
                json!({"command": "x", "timeout": 90, "background": true}),
                json!({"command": "x", "timeout": 90_000, "run_in_background": true}),
            ),
            (
                "agent",
                json!({"prompt": "x", "type": "explore"}),
                json!({"prompt": "x", "subagent_type": "Explore"}),
            ),
            ("mcp", json!({"tool": "db/drop", "arguments": {"tool": "a"}}), json!({"tool": "a"})),
            ("grep", json!({"pattern": "x"}), json!({"pattern": "x"})),
        ] {
            assert_eq!(claude_input(tool, &ours, &cwd), theirs);
            let mut back = own_input(tool, &ours, theirs);
            if tool == "agent" {
                assert_eq!(back["type"].take(), "Explore");
                back["type"] = "explore".into();
            }
            assert_eq!(back, ours);
        }

        let input = json!({"path": "a.rs", "edits": [{"oldText": "x", "newText": "y"}]});
        let shown = claude_input("edit", &input, &cwd);
        assert_eq!(shown["old_string"], "x");
        assert!(shown["file_path"].as_str().unwrap().ends_with("a.rs"));
        let changed = json!({"file_path": "b.rs", "old_string": "1", "new_string": "2"});
        let back = own_input("edit", &input, changed);
        assert_eq!(back, json!({"path": "b.rs", "edits": [{"oldText": "1", "newText": "2"}]}));
    }

    #[test]
    fn suggestions_have_the_usual_shape() {
        assert_eq!(suggestions(&[]), json!([]));
        let rules = ["Bash(npm test:*)".to_owned(), "mcp__db".to_owned()];
        let rules = suggestions(&rules);
        assert_eq!(rules[0]["type"], "addRules");
        let expected =
            json!([{"toolName": "Bash", "ruleContent": "npm test:*"}, {"toolName": "mcp__db"}]);
        assert_eq!(rules[0]["rules"], expected);
    }
}
