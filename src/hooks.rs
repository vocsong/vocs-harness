//! Runs the user's hook commands, with the same JSON contract as Claude Code.
//!
//! A hook gets a JSON object on stdin. Exit code 0 means success, with optional JSON on stdout.
//! Exit code 2 blocks the action, and stderr says why. Any other code is reported to the user and
//! otherwise ignored.

use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    time::Duration,
};

use futures_util::future::join_all;
use regex::Regex;
use serde::Deserialize;
use serde_json::{Map, Value, json};

use crate::{
    paths,
    permissions::rules::{canonical_tool, claude_tool},
    proc::{self, Shell},
    util::first_line,
};

const DEFAULT_TIMEOUT: Duration = Duration::from_secs(60);

#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct HookConfig {
    /// A regular expression for the tool name, or for the event's source. Empty matches all.
    #[serde(default)]
    pub matcher: Option<String>,
    #[serde(default)]
    pub hooks: Vec<HookCommand>,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct HookCommand {
    #[serde(rename = "type")]
    pub kind: String,
    #[serde(default)]
    pub command: String,
    /// In seconds.
    #[serde(default)]
    pub timeout: Option<f64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Event {
    PreToolUse,
    PostToolUse,
    UserPromptSubmit,
    Stop,
    SubagentStop,
    SessionStart,
    SessionEnd,
    PreCompact,
    Notification,
}

impl Event {
    pub fn name(self) -> &'static str {
        match self {
            Self::PreToolUse => "PreToolUse",
            Self::PostToolUse => "PostToolUse",
            Self::UserPromptSubmit => "UserPromptSubmit",
            Self::Stop => "Stop",
            Self::SubagentStop => "SubagentStop",
            Self::SessionStart => "SessionStart",
            Self::SessionEnd => "SessionEnd",
            Self::PreCompact => "PreCompact",
            Self::Notification => "Notification",
        }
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
    pub updated_input: Option<Value>,
    /// Replaces the text of the user's message.
    pub text: Option<String>,
    /// Text for the model.
    pub context: Vec<String>,
    /// Ends the whole run, with a reason for the user.
    pub stop: Option<String>,
    /// Text for the user.
    pub messages: Vec<String>,
}

#[derive(Debug)]
pub struct Hooks {
    config: BTreeMap<String, Vec<HookConfig>>,
    shell: Shell,
    cwd: PathBuf,
}

impl Hooks {
    pub fn new(config: BTreeMap<String, Vec<HookConfig>>, shell: Shell, cwd: PathBuf) -> Self {
        Self { config, shell, cwd }
    }

    pub fn has(&self, event: Event) -> bool {
        self.config.get(event.name()).is_some_and(|hooks| !hooks.is_empty())
    }

    /// Runs every hook that matches, at the same time.
    pub async fn run(
        &self,
        event: Event,
        subject: &str,
        mut payload: Map<String, Value>,
    ) -> Outcome {
        let mut outcome = Outcome::default();
        let Some(configs) = self.config.get(event.name()) else {
            return outcome;
        };
        let mut commands: Vec<&HookCommand> = Vec::new();
        for config in configs {
            match matches(config.matcher.as_deref(), subject) {
                Ok(false) => continue,
                Ok(true) => {}
                Err(error) => {
                    outcome.messages.push(format!("{} hook: {error}", event.name()));
                    continue;
                }
            }
            for hook in config.hooks.iter().filter(|hook| hook.kind == "command") {
                if !commands.contains(&hook) {
                    commands.push(hook);
                }
            }
        }
        if commands.is_empty() {
            return outcome;
        }
        payload.insert("hook_event_name".into(), event.name().into());
        payload.insert("cwd".into(), self.cwd.to_string_lossy().into());
        let input = Value::Object(payload).to_string();
        let results = join_all(commands.iter().map(|hook| self.run_one(hook, &input))).await;
        for (hook, result) in commands.iter().zip(results) {
            let name = first_line(&hook.command, 60);
            match result {
                Ok(result) => read_result(event, &name, &result, &mut outcome),
                Err(error) => {
                    outcome.messages.push(format!("{} hook `{name}` failed: {error}", event.name()))
                }
            }
        }
        outcome
    }

    async fn run_one(&self, hook: &HookCommand, input: &str) -> std::io::Result<proc::Captured> {
        let mut command = self.shell.command(&hook.command)?;
        let dir = self.cwd.to_string_lossy().into_owned();
        command.current_dir(&self.cwd).env("CLAUDE_PROJECT_DIR", &dir).env("VH_PROJECT_DIR", &dir);
        let timeout = hook
            .timeout
            .filter(|seconds| *seconds > 0.0 && seconds.is_finite())
            .map_or(DEFAULT_TIMEOUT, |seconds| Duration::from_secs_f64(seconds.min(86_400.0)));
        proc::capture(command, Some(input), timeout).await
    }
}

fn matches(matcher: Option<&str>, subject: &str) -> Result<bool, String> {
    let Some(matcher) = matcher.filter(|matcher| !matches!(*matcher, "" | "*")) else {
        return Ok(true);
    };
    let regex = Regex::new(&format!("^(?:{matcher})$"))
        .map_err(|_| format!("the matcher \"{matcher}\" is not a valid regular expression"))?;
    Ok(regex.is_match(subject) || regex.is_match(claude_tool(subject)))
}

fn read_result(event: Event, name: &str, result: &proc::Captured, outcome: &mut Outcome) {
    let stdout = result.stdout.trim();
    let stderr = result.stderr.trim();
    match result.code {
        Some(0) => {}
        Some(2) => {
            let reason = if stderr.is_empty() {
                format!("blocked by the hook `{name}`")
            } else {
                stderr.to_owned()
            };
            add_block(outcome, reason);
            return;
        }
        code => {
            let code = code.map_or("a signal".into(), |code| format!("code {code}"));
            outcome.messages.push(format!(
                "{} hook `{name}` ended with {code}: {}",
                event.name(),
                first_line(stderr, 200)
            ));
            return;
        }
    }
    let json =
        stdout.starts_with('{').then(|| serde_json::from_str::<Value>(stdout).ok()).flatten();
    let Some(json) = json else {
        // Plain text is context for the model, but only where Claude Code treats it so.
        if !stdout.is_empty() && matches!(event, Event::UserPromptSubmit | Event::SessionStart) {
            outcome.context.push(stdout.to_owned());
        }
        return;
    };
    let text = |value: &Value, key: &str| value.get(key).and_then(Value::as_str).map(str::to_owned);
    let reason = text(&json, "reason");
    if let Some(message) = text(&json, "systemMessage") {
        outcome.messages.push(message);
    }
    if json.get("continue") == Some(&Value::Bool(false)) {
        let reason =
            text(&json, "stopReason").unwrap_or_else(|| format!("stopped by the hook `{name}`"));
        outcome.stop.get_or_insert(reason);
    }
    match json.get("decision").and_then(Value::as_str) {
        Some("block") => add_block(
            outcome,
            reason.clone().unwrap_or_else(|| format!("blocked by the hook `{name}`")),
        ),
        Some("approve") => {
            outcome.permission = outcome.permission.max(Some(Permission::Allow));
        }
        _ => {}
    }
    let Some(specific) = json.get("hookSpecificOutput") else {
        return;
    };
    if let Some(context) = text(specific, "additionalContext") {
        outcome.context.push(context);
    }
    if let Some(input) = specific.get("updatedInput").filter(|input| input.is_object()) {
        outcome.updated_input = Some(input.clone());
    }
    let permission = match specific.get("permissionDecision").and_then(Value::as_str) {
        Some("allow") => Permission::Allow,
        Some("ask") => Permission::Ask,
        Some("deny") => {
            let reason = text(specific, "permissionDecisionReason").or(reason);
            add_block(outcome, reason.unwrap_or_else(|| format!("blocked by the hook `{name}`")));
            Permission::Deny
        }
        _ => return,
    };
    outcome.permission = outcome.permission.max(Some(permission));
}

fn add_block(outcome: &mut Outcome, reason: String) {
    match &mut outcome.block {
        Some(block) => {
            block.push('\n');
            block.push_str(&reason);
        }
        None => outcome.block = Some(reason),
    }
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
    if matches!(tool, "read" | "write" | "edit")
        && let Some(path) = object.get("path").and_then(Value::as_str)
    {
        let path = paths::resolve(cwd, path).to_string_lossy().into_owned();
        object.insert("file_path".into(), path.into());
    }
    if tool == "edit"
        && let Some(edits) = object.get("edits").and_then(Value::as_array).cloned()
        && let [edit] = edits.as_slice()
    {
        object.insert("old_string".into(), edit["oldText"].clone());
        object.insert("new_string".into(), edit["newText"].clone());
    }
    input
}

/// Turns the input that a hook returned back into this harness's own shape.
pub fn own_input(tool: &str, before: &Value, mut input: Value) -> Value {
    if tool == "mcp"
        && let Some(name) = before.get("tool")
        && input.get("tool").is_none()
    {
        return json!({"tool": name, "arguments": input});
    }
    if matches!(canonical_tool(tool).as_str(), "read" | "write" | "edit")
        && let Some(object) = input.as_object_mut()
    {
        if let Some(path) = object.shift_remove("file_path") {
            object.insert("path".into(), path);
        }
        let old = object.shift_remove("old_string");
        let new = object.shift_remove("new_string");
        if let (Some(old), Some(new)) = (old, new) {
            object.insert("edits".into(), json!([{"oldText": old, "newText": new}]));
        }
    }
    input
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hooks(event: &str, matcher: &str, commands: &[&str]) -> Hooks {
        let config = HookConfig {
            matcher: Some(matcher.into()),
            hooks: commands
                .iter()
                .map(|command| HookCommand {
                    kind: "command".into(),
                    command: (*command).into(),
                    timeout: Some(20.0),
                })
                .collect(),
        };
        Hooks::new(
            BTreeMap::from([(event.to_owned(), vec![config])]),
            Shell::find(None),
            std::env::temp_dir(),
        )
    }

    async fn pre(matcher: &str, tool: &str, commands: &[&str]) -> Outcome {
        let payload = Map::from_iter([("tool_name".to_owned(), json!(claude_tool(tool)))]);
        hooks("PreToolUse", matcher, commands).run(Event::PreToolUse, tool, payload).await
    }

    #[tokio::test]
    async fn exit_code_2_blocks_with_stderr() {
        let outcome = pre("Bash", "bash", &["echo 'use pnpm' >&2; exit 2"]).await;
        assert_eq!(outcome.block.as_deref(), Some("use pnpm"));
    }

    #[tokio::test]
    async fn hooks_get_the_event_on_stdin() {
        let outcome = pre("", "bash", &["cat >&2; exit 2"]).await;
        let seen: Value = serde_json::from_str(&outcome.block.unwrap()).unwrap();
        assert_eq!(seen["hook_event_name"], "PreToolUse");
        assert_eq!(seen["tool_name"], "Bash");
        assert!(seen["cwd"].is_string());
    }

    #[tokio::test]
    async fn json_output_is_understood() {
        let json = r#"{"systemMessage":"hi","hookSpecificOutput":{"permissionDecision":"allow","updatedInput":{"command":"ls"},"additionalContext":"note"}}"#;
        let outcome = pre("Bash|Edit", "bash", &[&format!("echo '{json}'")]).await;
        assert_eq!(outcome.permission, Some(Permission::Allow));
        assert_eq!(outcome.updated_input, Some(json!({"command": "ls"})));
        assert_eq!(outcome.context, ["note"]);
        assert_eq!(outcome.messages, ["hi"]);
        assert_eq!(outcome.block, None);
    }

    #[tokio::test]
    async fn the_strictest_answer_wins() {
        let say = |decision: &str| {
            format!(
                r#"echo '{{"hookSpecificOutput":{{"permissionDecision":"{decision}","permissionDecisionReason":"r"}}}}'"#
            )
        };
        let outcome = pre("", "bash", &[&say("allow"), &say("ask")]).await;
        assert_eq!(outcome.permission, Some(Permission::Ask));
        let outcome = pre("", "bash", &[&say("deny"), &say("allow")]).await;
        assert_eq!(outcome.permission, Some(Permission::Deny));
        assert_eq!(outcome.block.as_deref(), Some("r"));
    }

    #[tokio::test]
    async fn other_failures_do_not_block() {
        let outcome = pre("", "bash", &["echo oops >&2; exit 1", "exit 0"]).await;
        assert_eq!(outcome.block, None);
        assert!(outcome.messages[0].contains("code 1: oops"), "{:?}", outcome.messages);
    }

    #[tokio::test]
    async fn matchers_accept_both_names() {
        assert!(matches(Some("Edit|Write"), "edit").unwrap());
        assert!(matches(Some("edit"), "edit").unwrap());
        assert!(matches(Some("mcp__git.*"), "mcp__github__x").unwrap());
        assert!(!matches(Some("Bash"), "edit").unwrap());
        assert!(!matches(Some("Ed"), "edit").unwrap());
        assert!(matches(Some("("), "edit").is_err());
        assert_eq!(pre("Edit", "bash", &["exit 2"]).await, Outcome::default());
    }

    #[tokio::test]
    async fn plain_output_is_context_only_for_prompts() {
        let hooks = hooks("UserPromptSubmit", "", &["echo remember"]);
        let outcome = hooks.run(Event::UserPromptSubmit, "", Map::new()).await;
        assert_eq!(outcome.context, ["remember"]);
        assert!(pre("", "bash", &["echo hi"]).await.context.is_empty());
    }

    #[test]
    fn input_converts_both_ways() {
        let cwd = std::env::temp_dir();
        let input = json!({"path": "a.rs", "edits": [{"oldText": "x", "newText": "y"}]});
        let shown = claude_input("edit", &input, &cwd);
        assert_eq!(shown["old_string"], "x");
        assert!(shown["file_path"].as_str().unwrap().ends_with("a.rs"));
        let back = own_input(
            "Edit",
            &input,
            json!({"file_path": "b.rs", "old_string": "1", "new_string": "2"}),
        );
        assert_eq!(back, json!({"path": "b.rs", "edits": [{"oldText": "1", "newText": "2"}]}));

        let input = json!({"tool": "db/drop", "arguments": {"table": "a"}});
        assert_eq!(claude_input("mcp", &input, &cwd), json!({"table": "a"}));
        let back = own_input("mcp", &input, json!({"table": "b"}));
        assert_eq!(back, json!({"tool": "db/drop", "arguments": {"table": "b"}}));
    }
}
