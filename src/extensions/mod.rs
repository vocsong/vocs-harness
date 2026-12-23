//! Extensions: programs of the user that add tools and commands, and can watch and steer the
//! agent.
//!
//! Each one is a process of its own that speaks JSON-RPC on stdin and stdout. It can be written in
//! any language, and it cannot take the agent down with it. JavaScript and TypeScript files run in
//! a small host with an API like that of pi's extensions. See docs/extensions.md.

mod find;
mod process;
mod tool;

use std::{
    collections::HashMap,
    path::PathBuf,
    sync::{Arc, Mutex},
    time::Duration,
};

use async_trait::async_trait;
use futures_util::future::join_all;
use serde_json::{Value, json};
use tokio::{sync::watch, time::timeout};

pub use self::{
    find::{Search, Source},
    process::{CommandInfo, Extension, Manifest},
};
use self::{process::Reached, tool::ExtensionTool};
use crate::{
    agent::{Agent, AgentEvent, Expanded, Frontend, Interceptor, Level, WeakAgent},
    hooks::{Outcome, Permission},
    jsonrpc::RpcError,
    paths::{self, Home},
    tools::{Tool, ToolBox, ToolContext, ToolOutput, foreign},
    types::{Block, ResultContent, ToolCall},
    util::{ellipsize, lock},
};

const MAX_CONTEXT: usize = 8000;

/// Where the extensions of a session run.
pub struct Place {
    home: Home,
    cwd: PathBuf,
    root: PathBuf,
    trusted: bool,
    frontend: Arc<dyn Frontend>,
    /// Set once the session has begun.
    agent: watch::Sender<Option<WeakAgent>>,
}

impl Place {
    pub fn new(home: Home, cwd: PathBuf, trusted: bool, frontend: Arc<dyn Frontend>) -> Self {
        let root = paths::project_root(&cwd);
        Self { home, cwd, root, trusted, frontend, agent: watch::Sender::new(None) }
    }

    /// What extensions print ends up here.
    pub fn logs(&self) -> PathBuf {
        self.home.join("logs/extensions")
    }

    fn agent_now(&self) -> Option<Agent> {
        self.agent.borrow().as_ref()?.upgrade()
    }

    fn notice(&self, level: Level, text: String) {
        if let Some(agent) = self.agent_now() {
            agent.notice(level, text);
        }
    }

    /// The agent, as soon as there is one.
    async fn agent(&self) -> Result<Agent, RpcError> {
        let mut agent = self.agent.subscribe();
        let agent = timeout(Duration::from_secs(30), agent.wait_for(Option::is_some)).await;
        let agent = agent.ok().and_then(Result::ok).and_then(|agent| agent.as_ref()?.upgrade());
        agent.ok_or_else(|| RpcError::internal("there is no session"))
    }
}

/// The extensions of a session.
pub struct Extensions {
    search: Search,
    place: Arc<Place>,
    list: Mutex<Vec<Arc<Extension>>>,
    /// Those that were told about a session since the last `settle`.
    unsettled: Mutex<Vec<Arc<Extension>>>,
    /// Held while others take their place. Subagents in the background go on meanwhile, and a call
    /// must not slip past an extension that guards them.
    changing: tokio::sync::RwLock<()>,
}

impl Extensions {
    /// Starts all extensions at the same time. Returns the problems as well.
    pub async fn start(search: Search, place: Place) -> (Self, Vec<String>) {
        let place = Arc::new(place);
        let (list, problems) = start_all(&search, &place).await;
        let extensions = Self {
            search,
            place,
            list: Mutex::new(list),
            unsettled: Mutex::default(),
            changing: tokio::sync::RwLock::default(),
        };
        (extensions, problems)
    }

    pub fn logs(&self) -> PathBuf {
        self.place.logs()
    }

    /// Stops all extensions and starts those that are there now.
    pub async fn reload(&self) -> Vec<String> {
        let _changing = self.changing.write().await;
        self.close().await;
        let (list, problems) = start_all(&self.search, &self.place).await;
        *lock(&self.list) = list;
        self.tell_session();
        self.settle().await;
        problems
    }

    pub async fn close(&self) {
        let list = std::mem::take(&mut *lock(&self.list));
        join_all(list.iter().map(|extension| extension.close())).await;
    }

    /// Gives the extensions access to the session.
    pub fn attach(&self, agent: WeakAgent) {
        self.place.agent.send_replace(Some(agent));
        self.tell_session();
    }

    fn tell_session(&self) {
        let mut told = self.list();
        told.retain(|extension| extension.tell_session());
        *lock(&self.unsettled) = told;
    }

    /// Waits until the extensions are ready for the session. Until then they can still add tools.
    pub(crate) async fn settle(&self) {
        let waiting = lock(&self.unsettled).clone();
        join_all(waiting.iter().map(|extension| extension.sync())).await;
        // Not earlier: if this was stopped, the next one has to wait for them as well.
        let is_done = |one: &Arc<Extension>| waiting.iter().any(|other| Arc::ptr_eq(one, other));
        lock(&self.unsettled).retain(|extension| !is_done(extension));
    }

    pub fn list(&self) -> Vec<Arc<Extension>> {
        lock(&self.list).clone()
    }

    /// Adds the tools of all extensions. One with the name of another tool replaces it.
    pub(crate) fn add_tools(&self, tools: &mut ToolBox) {
        let builtin = tools.clone();
        for extension in self.list() {
            for info in &extension.manifest().tools {
                let replaced = builtin.get(&info.name).cloned();
                let tool = ExtensionTool::new(extension.clone(), info.clone(), replaced);
                tools.add(Arc::new(tool) as Arc<dyn Tool>);
            }
        }
    }

    /// What the extensions want the model to know at the start.
    pub(crate) fn context(&self) -> Vec<String> {
        let list = self.list();
        let texts = list.iter().filter_map(|extension| {
            let text = ellipsize(extension.manifest().context.as_deref()?.trim(), MAX_CONTEXT);
            Some(format!("<extension name=\"{}\">\n{text}\n</extension>", extension.name()))
        });
        texts.collect()
    }

    /// Runs a command. Returns `None` if no extension has it.
    pub async fn run_command(&self, name: &str, args: &str) -> Option<Result<Expanded, String>> {
        let list = self.list();
        let extension = list.iter().find(|extension| extension.has_command(name))?;
        let result = extension.request("command/run", json!({"name": name, "args": args})).await;
        let text = |answer: &Value, key: &str| {
            answer[key].as_str().filter(|text| !text.trim().is_empty()).map(str::to_owned)
        };
        Some(match result {
            Ok(answer) => Ok(Expanded {
                message: text(&answer, "message"),
                prompt: text(&answer, "prompt"),
                terms: None,
            }),
            Err(problem) => Err(format!("/{name} failed: {problem}")),
        })
    }

    fn with_hook(&self, hook: &str) -> Vec<Arc<Extension>> {
        self.list().into_iter().filter(|extension| extension.manifest().has_hook(hook)).collect()
    }
}

async fn start_all(search: &Search, place: &Arc<Place>) -> (Vec<Arc<Extension>>, Vec<String>) {
    let (sources, mut problems) = search.run();
    let starting = sources.into_iter().map(|source| Extension::start(source, place.clone()));
    let mut list: Vec<Arc<Extension>> = Vec::new();
    for (extension, more) in join_all(starting).await {
        list.extend(extension);
        problems.extend(more);
    }
    let mut owners: HashMap<String, &str> = HashMap::new();
    for extension in &list {
        for tool in &extension.manifest().tools {
            if let Some(other) = owners.insert(tool.name.clone(), extension.name()) {
                problems.push(format!(
                    "The extensions {other} and {} both have a tool \"{}\". The second one is used.",
                    extension.name(),
                    tool.name
                ));
            }
        }
    }
    (list, problems)
}

/// Writes a tool's result in the shape that extensions return their own in.
fn parts(content: &[ResultContent]) -> Value {
    let part = |content: &ResultContent| match content {
        ResultContent::Text { text } => json!({"type": "text", "text": text}),
        ResultContent::Image { source } => {
            json!({"type": "image", "mimeType": source.media_type, "data": source.data})
        }
    };
    content.iter().map(part).collect()
}

/// Reads whether something is blocked: `"block": true`, usually with a `reason`.
fn read_block(answer: &Value, extension: &Extension) -> Option<String> {
    let reason = answer["reason"].as_str().filter(|reason| !reason.trim().is_empty());
    (answer["block"] == true).then(|| match reason {
        Some(reason) => reason.to_owned(),
        None => format!("the extension {} does not allow it", extension.name()),
    })
}

#[async_trait]
impl Interceptor for Extensions {
    async fn before_tool(&self, call: &ToolCall) -> Outcome {
        let mut outcome = Outcome::default();
        let mut input = call.input.clone();
        // Those that stop in the meantime do not answer, and that blocks the call as well.
        let guards = {
            let _steady = self.changing.read().await;
            self.with_hook("tool_call")
        };
        for extension in guards {
            let params = json!({"callId": call.id, "tool": call.name, "input": input});
            let answer = match extension.hook("hook/tool_call", params).await {
                Ok(answer) => answer,
                // It could be a guard, so the call must not slip through.
                Err(problem) => {
                    let name = extension.name();
                    outcome.block = Some(format!(
                        "the extension {name} has to check it, but failed: {problem}"
                    ));
                    return outcome;
                }
            };
            if let Some(changed) = answer.get("input").filter(|input| input.is_object()) {
                input = changed.clone();
                outcome.updated_input = Some(input.clone());
            }
            let permission = match answer["permission"].as_str() {
                Some("allow") => Some(Permission::Allow),
                Some("ask") => Some(Permission::Ask),
                _ => None,
            };
            outcome.permission = outcome.permission.max(permission);
            outcome.block = read_block(&answer, &extension);
            if outcome.block.is_some() {
                return outcome;
            }
        }
        outcome
    }

    async fn after_tool(&self, call: &ToolCall, output: &mut ToolOutput, cx: &ToolContext) {
        for extension in self.with_hook("tool_result") {
            let params = json!({
                "callId": call.id,
                "tool": call.name,
                "input": call.input,
                "content": parts(&output.content),
                "isError": output.is_error,
                "details": output.details,
            });
            let mut answer = match extension.hook("hook/tool_result", params).await {
                Ok(answer) => answer,
                Err(problem) => {
                    let name = extension.name();
                    let text =
                        format!("The extension {name} could not look at a result: {problem}");
                    self.place.notice(Level::Warning, text);
                    continue;
                }
            };
            if answer.get("content").is_some_and(|content| !content.is_null()) {
                output.content = foreign::read(&answer, cx).content;
            }
            if let Some(is_error) = answer["isError"].as_bool() {
                output.is_error = is_error;
            }
            if let Some(details) = answer.get_mut("details").filter(|details| !details.is_null()) {
                output.details = Some(details.take());
            }
        }
    }

    async fn before_prompt(&self, text: &str) -> Outcome {
        let mut outcome = Outcome::default();
        let mut text = text.to_owned();
        for extension in self.with_hook("prompt") {
            let answer = match extension.hook("hook/prompt", json!({"text": text})).await {
                Ok(answer) => answer,
                Err(problem) => {
                    let name = extension.name();
                    outcome
                        .messages
                        .push(format!("The extension {name} could not look at it: {problem}"));
                    continue;
                }
            };
            if let Some(changed) = answer["text"].as_str().filter(|text| !text.trim().is_empty()) {
                text = changed.to_owned();
                outcome.text = Some(text.clone());
            }
            outcome.context.extend(answer["context"].as_str().map(str::to_owned));
            outcome.block = read_block(&answer, &extension);
            outcome.handled = answer["handled"] == true;
            if outcome.block.is_some() || outcome.handled {
                return outcome;
            }
        }
        outcome
    }

    fn observe(&self, event: &AgentEvent) {
        let mut list = self.list();
        list.retain(|extension| extension.manifest().watches());
        if list.is_empty() {
            return;
        }
        let message = json!(event);
        let name = message["type"].as_str().unwrap_or_default();
        for extension in list.iter().filter(|extension| extension.manifest().wants(name)) {
            extension.tell(message.clone());
        }
        // Many events come while the agent is locked, but not this one, so it can say where it is.
        if matches!(event, AgentEvent::Moved { .. }) {
            self.tell_session();
        }
    }
}

/// Reads a message from an extension: text, or parts with text and images.
fn message(content: &Value) -> Result<Vec<Block>, String> {
    if let Some(text) = content.as_str() {
        return Ok(vec![Block::text(text)]);
    }
    let read = |part: &Value| match (part["type"].as_str(), part["text"].as_str()) {
        (Some("text"), Some(text)) => Ok(Block::text(text)),
        (Some("image"), _) => {
            let data = part["data"].as_str().unwrap_or_default();
            crate::tools::files::decode_image(data).map(|source| Block::Image { source })
        }
        _ => Err("each part has to be a text or an image".to_owned()),
    };
    let parts = content.as_array().ok_or("the message has to be text or a list of parts")?;
    parts.iter().map(read).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn messages_can_be_text_or_parts() {
        assert_eq!(message(&json!("hi")), Ok(vec![Block::text("hi")]));
        // The smallest thing that passes for a GIF.
        let gif = json!([
            {"type": "text", "text": "a"},
            {"type": "image", "data": "R0lGODlhAQABAAAAADs=", "mimeType": "image/gif"},
        ]);
        assert_eq!(message(&gif).unwrap().len(), 2);
        assert!(message(&json!([{"type": "image", "data": "eA=="}])).is_err());
        assert!(message(&json!([{"type": "video"}])).is_err());
        assert!(message(&json!(7)).is_err());
        let content = [ResultContent::text("a")];
        assert_eq!(parts(&content), json!([{"type": "text", "text": "a"}]));
    }
}
