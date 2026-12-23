//! One extension: its process, what it offers, and what it may ask for.

use std::{
    collections::HashMap,
    fs::File,
    io::Write as _,
    pin::pin,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::Duration,
};

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::time::timeout;

use super::{Place, Source};
use crate::{
    agent::{Level, Question, UserInput, When},
    jsonrpc::{self, Answered, Handler, Process, RpcError},
    proc,
    util::lock,
};

const PROTOCOL: u32 = 1;
const CANCEL: &str = "$/cancel";
/// How long an extension may take to start.
const START: Duration = Duration::from_secs(10);
/// How long the agent waits for a hook, unless the hook asks the user something.
const HOOK: Duration = Duration::from_secs(60);
/// How long an extension may take to clean up.
const GOODBYE: Duration = Duration::from_secs(3);
/// How often one that ended is started again.
const MAX_RESTARTS: usize = 3;
const MAX_LOG: u64 = 1024 * 1024;

pub(super) type Progress = Arc<dyn Fn(String) + Send + Sync>;

/// What an extension says about itself.
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Manifest {
    pub(super) tools: Vec<ToolInfo>,
    pub commands: Vec<CommandInfo>,
    /// `tool_call`, `tool_result` or `prompt`.
    hooks: Vec<String>,
    /// The types of events that it wants, or `*`.
    events: Vec<String>,
    /// Text for the model at the start of a conversation.
    pub(super) context: Option<String>,
    /// For the user.
    #[serde(skip_serializing)]
    warnings: Vec<String>,
}

/// What an extension offers at the moment. It can change that at any time.
type Offer = Mutex<Option<Arc<Manifest>>>;

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct ToolInfo {
    pub name: String,
    #[serde(default)]
    pub description: String,
    #[serde(default, alias = "parameters")]
    pub input_schema: Value,
    /// It changes nothing, so it needs no approval.
    #[serde(default)]
    pub read_only: bool,
}

#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
pub struct CommandInfo {
    pub name: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub hint: String,
}

impl Manifest {
    /// Drops tools that the model's API would reject, because it would reject everything else in
    /// the same request as well. Returns the problems, too.
    fn check(mut self) -> (Self, Vec<String>) {
        let mut problems = std::mem::take(&mut self.warnings);
        self.tools.retain_mut(|tool| {
            let fits = |c: char| c.is_ascii_alphanumeric() || c == '_' || c == '-';
            if tool.input_schema.is_null() {
                tool.input_schema = json!({"type": "object", "properties": {}});
            }
            let problem = if !(1..=64).contains(&tool.name.len()) || !tool.name.chars().all(fits) {
                "a name has up to 64 letters, digits, \"_\" and \"-\""
            } else if tool.input_schema["type"] != "object" {
                "its parameters have to be a JSON Schema of the type \"object\""
            } else {
                return true;
            };
            problems.push(format!("the tool \"{}\" was left out: {problem}", tool.name));
            false
        });
        self.commands.retain_mut(|command| {
            command.name = command.name.trim_start_matches('/').to_owned();
            let good = !command.name.is_empty() && !command.name.contains(char::is_whitespace);
            if !good {
                problems.push(format!(
                    "the command \"{}\" was left out: a name is one word",
                    command.name
                ));
            }
            good
        });
        for hook in &self.hooks {
            if !matches!(hook.as_str(), "tool_call" | "tool_result" | "prompt") {
                problems.push(format!("there is no hook \"{hook}\""));
            }
        }
        self.context.take_if(|text| text.trim().is_empty());
        (self, problems)
    }

    pub(super) fn has_hook(&self, hook: &str) -> bool {
        self.hooks.iter().any(|other| other == hook)
    }

    pub(super) fn wants(&self, event: &str) -> bool {
        self.events.iter().any(|other| other == event || other == "*")
    }

    /// Whether it wants any events at all.
    pub(super) fn watches(&self) -> bool {
        !self.events.is_empty()
    }

    /// What the extension adds, for people.
    pub fn describe(&self) -> String {
        let Self { tools, commands, hooks, events, context, .. } = self;
        let mut parts = Vec::new();
        let mut add = |what: &str, names: Vec<String>| {
            if !names.is_empty() {
                let end = if names.len() == 1 { "" } else { "s" };
                parts.push(format!("{what}{end}: {}", names.join(", ")));
            }
        };
        add("tool", tools.iter().map(|tool| tool.name.clone()).collect());
        add("command", commands.iter().map(|command| format!("/{}", command.name)).collect());
        add("hook", hooks.clone());
        if context.is_some() {
            parts.push("text for the model".into());
        }
        match (parts.is_empty(), events.is_empty()) {
            (false, _) => parts.join("; "),
            (true, false) => "watches events".into(),
            (true, true) => "nothing".into(),
        }
    }
}

/// Answers what an extension asks for.
struct Requests {
    name: String,
    place: Arc<Place>,
    log: Mutex<Option<File>>,
    /// Set once it has said what it offers.
    ready: AtomicBool,
    /// Tool calls that can show progress.
    watchers: Mutex<HashMap<String, Progress>>,
    /// How many of its questions the user has not answered yet.
    asking: AtomicUsize,
    offer: Arc<Offer>,
}

struct Asking<'a>(&'a AtomicUsize);

impl Drop for Asking<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Relaxed);
    }
}

/// The changes that an extension can make to a session.
#[derive(Deserialize)]
struct Changes {
    model: Option<String>,
    effort: Option<String>,
    mode: Option<String>,
    name: Option<String>,
}

impl Requests {
    async fn ask(&self, params: Value) -> Result<Value, RpcError> {
        let mut question: Question = jsonrpc::params(params)?;
        if !self.place.frontend.can_ask() {
            return Ok(json!({"answer": null}));
        }
        question.question = format!("{}: {}", self.name, question.question);
        self.asking.fetch_add(1, Ordering::Relaxed);
        let _asking = Asking(&self.asking);
        Ok(json!({"answer": self.place.frontend.ask(question).await}))
    }

    /// Takes in that the extension offers something else now.
    fn update(&self, offer: Value) {
        let problems = match serde_json::from_value::<Manifest>(offer) {
            Ok(manifest) => {
                let (manifest, problems) = manifest.check();
                *lock(&self.offer) = Some(Arc::new(manifest));
                problems
            }
            Err(error) => vec![format!("its `extension/update` is not valid: {error}")],
        };
        for problem in problems {
            self.place.notice(Level::Warning, format!("{}: {problem}", self.name));
        }
        if let Some(agent) = self.place.agent_now() {
            agent.extensions_changed();
        }
    }
}

#[async_trait]
impl Handler for Requests {
    async fn request(
        self: Arc<Self>,
        method: String,
        params: Value,
        _: Answered,
    ) -> Result<Value, RpcError> {
        if !self.ready.load(Ordering::Relaxed) {
            return Err(RpcError::internal("answer `initialize` first"));
        }
        if method == "ui/ask" {
            return self.ask(params).await;
        }
        let agent = self.place.agent().await?;
        let state = match params["key"].as_str() {
            Some(key) => format!("extension:{}:{key}", self.name),
            None => format!("extension:{}", self.name),
        };
        match method.as_str() {
            "session/state" => return Ok(json!(agent.status())),
            "session/messages" => {
                let messages = agent.session().context().messages;
                return Ok(json!({"messages": messages}));
            }
            "session/send" => {
                let content = super::message(&params["content"]).map_err(RpcError::invalid)?;
                let input = UserInput { content, ..UserInput::default() };
                match params["when"].as_str() {
                    Some("steer") => agent.send(input, When::Steer),
                    None | Some("later") => agent.send(input, When::Later),
                    Some("next") => agent.add_context(input.text()),
                    Some(_) => return Err(RpcError::invalid("\"when\" is steer, later or next")),
                }
            }
            "session/set" => {
                let changes: Changes = jsonrpc::params(params)?;
                if let Some(model) = changes.model {
                    agent.set_model(&model).map_err(RpcError::invalid)?;
                }
                if let Some(effort) = changes.effort {
                    let effort = effort.parse().map_err(RpcError::invalid)?;
                    agent.set_effort(effort).map_err(RpcError::invalid)?;
                }
                if let Some(mode) = changes.mode {
                    agent.set_mode(mode.parse().map_err(RpcError::invalid)?);
                }
                if let Some(name) = changes.name {
                    agent.rename(&name);
                }
                return Ok(json!(agent.status()));
            }
            "session/abort" => agent.abort(),
            "session/compact" => {
                let instructions = params["instructions"].as_str();
                agent.compact(instructions).await.map_err(RpcError::internal)?;
            }
            "state/get" => return Ok(json!({"value": agent.saved(&state)})),
            "state/set" => agent.save(&state, params["value"].clone()),
            _ => return Err(RpcError::unknown_method(&method)),
        }
        Ok(json!({}))
    }

    fn notification(&self, method: &str, params: Value) {
        let text = params["text"].as_str().unwrap_or_default().to_owned();
        match method {
            "extension/update" => self.update(params),
            "tool/progress" => {
                let id = params["callId"].as_str().unwrap_or_default();
                let watcher = lock(&self.watchers).get(id).cloned();
                if let Some(watcher) = watcher {
                    watcher(text);
                }
            }
            "ui/notify" => {
                let level = match params["level"].as_str() {
                    Some("warning") => Level::Warning,
                    Some("error") => Level::Error,
                    _ => Level::Info,
                };
                self.place.notice(level, format!("{}: {text}", self.name));
            }
            "ui/status" => {
                let source = match params["key"].as_str() {
                    Some(key) if key != self.name => format!("{}:{key}", self.name),
                    _ => self.name.clone(),
                };
                if let Some(agent) = self.place.agent_now() {
                    agent.show_status(&source, Some(text).filter(|text| !text.is_empty()));
                }
            }
            _ => {}
        }
    }

    fn unreadable(&self, line: &str) {
        if let Some(log) = &mut *lock(&self.log) {
            let _ = writeln!(log, "{line}");
        }
    }
}

/// A running process.
struct Connection {
    process: Process,
    requests: Arc<Requests>,
}

/// How a request ended that got no result.
#[derive(Debug)]
pub(super) enum Reached {
    /// The extension refused it.
    Refused(String),
    /// It is unknown whether the extension did something.
    Lost(String),
    /// The extension is not there.
    Not(String),
}

impl std::fmt::Display for Reached {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let (Self::Refused(why) | Self::Lost(why) | Self::Not(why)) = self;
        f.write_str(why)
    }
}

impl Connection {
    async fn open(
        source: &Source,
        place: &Arc<Place>,
        offer: &Arc<Offer>,
    ) -> Result<(Self, Manifest), String> {
        let safe = |c: char| if c.is_alphanumeric() || "-_.".contains(c) { c } else { '_' };
        let file = source.name.chars().map(safe).collect::<String>();
        let path = place.logs().join(format!("{file}.log"));
        let _ = std::fs::create_dir_all(place.logs());
        if std::fs::metadata(&path).is_ok_and(|data| data.len() > MAX_LOG) {
            let _ = std::fs::remove_file(&path);
        }
        let log = File::options().create(true).append(true).open(&path).ok();
        let requests = Arc::new(Requests {
            name: source.name.clone(),
            place: place.clone(),
            log: Mutex::new(log.as_ref().and_then(|log| log.try_clone().ok())),
            ready: AtomicBool::new(false),
            watchers: Mutex::default(),
            asking: AtomicUsize::new(0),
            offer: offer.clone(),
        });
        let mut command = proc::program(&source.program);
        command
            .args(&source.args)
            .env("VH_PROJECT_DIR", &place.root)
            .envs(&source.env)
            .current_dir(&place.cwd);
        let handler = requests.clone();
        let process = Process::spawn(command, CANCEL, log, move |_| handler)
            .map_err(|error| format!("cannot start {}: {error}", source.program))?;
        let connection = Self { process, requests };
        let shell = cfg!(windows).then(|| proc::Shell::find(None));
        let bash = shell.filter(proc::Shell::is_posix).map(|shell| shell.program);
        let hello = json!({
            "protocol": PROTOCOL,
            "version": env!("CARGO_PKG_VERSION"),
            "name": source.name,
            "home": place.home.0,
            "cwd": place.cwd,
            "projectRoot": place.root,
            "trusted": place.trusted,
            "interactive": place.frontend.can_ask(),
            // Windows cannot start a shell script by itself.
            "bash": bash,
        });
        let answer = timeout(START, connection.request("initialize", hello)).await;
        let answer = answer
            .map_err(|_| format!("it did not start within {} seconds", START.as_secs()))?
            .map_err(|problem| problem.to_string())?;
        let manifest = serde_json::from_value(answer)
            .map_err(|error| format!("its answer to `initialize` is not valid: {error}"))?;
        connection.requests.ready.store(true, Ordering::Relaxed);
        Ok((connection, manifest))
    }

    async fn request(&self, method: &str, params: Value) -> Result<Value, Reached> {
        match self.process.peer.call(method, params).await {
            Ok(answer) => Ok(answer),
            Err(error) if error.is_closed() => Err(Reached::Lost(self.why_it_ended().await)),
            Err(error) => Err(Reached::Refused(error.message)),
        }
    }

    async fn why_it_ended(&self) -> String {
        match self.process.last_words().await {
            Some(line) => format!("it ended: {line}"),
            None => "it ended".into(),
        }
    }
}

/// Shows the progress of a tool call until it is dropped.
struct Watching {
    requests: Arc<Requests>,
    call: String,
}

impl Drop for Watching {
    fn drop(&mut self) {
        lock(&self.requests.watchers).remove(&self.call);
    }
}

/// A program of the user that takes part in a session.
pub struct Extension {
    source: Source,
    offer: Arc<Offer>,
    place: Arc<Place>,
    current: Mutex<Arc<Connection>>,
    /// Held while it is started again.
    starting: tokio::sync::Mutex<()>,
    restarts: AtomicUsize,
    closed: Arc<AtomicBool>,
}

impl Extension {
    pub(super) async fn start(
        source: Source,
        place: Arc<Place>,
    ) -> (Option<Arc<Self>>, Vec<String>) {
        let offer = Arc::default();
        let (connection, manifest) = match Connection::open(&source, &place, &offer).await {
            Ok(connected) => connected,
            Err(problem) => {
                let problem = format!("The extension {} is off: {problem}", source.name);
                return (None, vec![problem]);
            }
        };
        let (manifest, problems) = manifest.check();
        // Unless it has already sent an update.
        lock(&offer).get_or_insert(Arc::new(manifest));
        let problems =
            problems.iter().map(|problem| format!("The extension {}: {problem}", source.name));
        let problems = problems.collect();
        let connection = Arc::new(connection);
        let extension = Arc::new(Self {
            source,
            offer,
            place,
            current: Mutex::new(connection.clone()),
            starting: tokio::sync::Mutex::new(()),
            restarts: AtomicUsize::new(0),
            closed: Arc::new(AtomicBool::new(false)),
        });
        extension.watch(&connection);
        (Some(extension), problems)
    }

    /// Tells the user if the process ends on its own.
    fn watch(&self, connection: &Arc<Connection>) {
        let (name, place, closed) =
            (self.source.name.clone(), self.place.clone(), self.closed.clone());
        let (peer, connection) = (connection.process.peer.clone(), Arc::downgrade(connection));
        tokio::spawn(async move {
            peer.closed().await;
            let Some(connection) = connection.upgrade() else { return };
            let why = connection.why_it_ended().await;
            if !closed.load(Ordering::Relaxed) {
                let why = why.trim_start_matches("it ");
                let text = format!("The extension {name} {why}. It starts again when needed.");
                place.notice(Level::Warning, text);
            }
        });
    }

    /// The process, started again if it has ended.
    async fn connection(&self) -> Result<Arc<Connection>, String> {
        let running = || {
            let current = lock(&self.current).clone();
            (!current.process.peer.is_closed()).then_some(current)
        };
        if let Some(connection) = running() {
            return Ok(connection);
        }
        let _starting = self.starting.lock().await;
        if let Some(connection) = running() {
            return Ok(connection);
        }
        if self.closed.load(Ordering::Relaxed) {
            return Err("it was stopped".into());
        }
        if self.restarts.fetch_add(1, Ordering::Relaxed) >= MAX_RESTARTS {
            return Err("it ended too often. /reload starts it again".into());
        }
        let (connection, _) = Connection::open(&self.source, &self.place, &self.offer).await?;
        let connection = Arc::new(connection);
        *lock(&self.current) = connection.clone();
        self.watch(&connection);
        self.tell_session();
        Ok(connection)
    }

    pub(super) async fn request(&self, method: &str, params: Value) -> Result<Value, Reached> {
        let connection = self.connection().await.map_err(Reached::Not)?;
        connection.request(method, params).await
    }

    /// Asks for its opinion on something that waits for it.
    pub(super) async fn hook(&self, method: &str, params: Value) -> Result<Value, Reached> {
        self.request_within(HOOK, method, params).await
    }

    /// Waits until it has dealt with everything that it was told so far.
    pub(super) async fn sync(&self) {
        // Any answer will do, so an extension does not have to know this request.
        if let Err(Reached::Lost(problem)) = self.request_within(START, "sync", json!({})).await {
            let name = self.name();
            let text = format!("The extension {name} is not ready for the session yet: {problem}");
            self.place.notice(Level::Warning, text);
        }
    }

    /// Sends a request that has to be answered soon, unless it asks the user something.
    async fn request_within(
        &self,
        limit: Duration,
        method: &str,
        params: Value,
    ) -> Result<Value, Reached> {
        let connection = self.connection().await.map_err(Reached::Not)?;
        let mut answer = pin!(connection.request(method, params));
        loop {
            match timeout(limit, &mut answer).await {
                Ok(answer) => return answer,
                Err(_) if connection.requests.asking.load(Ordering::Relaxed) > 0 => {}
                Err(_) => {
                    let limit = limit.as_secs();
                    return Err(Reached::Lost(format!("no answer within {limit} seconds")));
                }
            }
        }
    }

    pub(super) async fn call_tool(
        &self,
        name: &str,
        input: Value,
        call: &str,
        progress: Progress,
    ) -> Result<Value, Reached> {
        let connection = self.connection().await.map_err(Reached::Not)?;
        let requests = connection.requests.clone();
        lock(&requests.watchers).insert(call.to_owned(), progress);
        let _watching = Watching { requests, call: call.to_owned() };
        let params = json!({"callId": call, "name": name, "input": input});
        connection.request("tool/call", params).await
    }

    /// Sends an event. One that has ended is not started again for that.
    pub(super) fn tell(&self, event: Value) {
        let connection = lock(&self.current).clone();
        connection.process.peer.notify("event", event);
    }

    /// Tells it which session it belongs to, if it wants to know.
    pub(super) fn tell_session(&self) -> bool {
        let Some(agent) = self.place.agent_now().filter(|_| self.manifest().wants("session"))
        else {
            return false;
        };
        let tools = agent.tool_names();
        self.tell(json!({"type": "session", "state": agent.status(), "tools": tools}));
        true
    }

    pub(super) async fn close(&self) {
        self.closed.store(true, Ordering::Relaxed);
        let connection = lock(&self.current).clone();
        if !connection.process.peer.is_closed() {
            let _ = timeout(GOODBYE, connection.request("shutdown", json!({}))).await;
        }
        connection.process.close(GOODBYE).await;
    }

    pub fn name(&self) -> &str {
        &self.source.name
    }

    /// The file or program behind it.
    pub fn origin(&self) -> &str {
        &self.source.origin
    }

    pub fn manifest(&self) -> Arc<Manifest> {
        lock(&self.offer).clone().unwrap_or_default()
    }

    pub fn has_command(&self, name: &str) -> bool {
        self.manifest().commands.iter().any(|command| command.name == name)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_the_api_would_reject_is_left_out() {
        let manifest: Manifest = serde_json::from_value(json!({
            "tools": [
                {"name": "good", "description": "x", "parameters": {"type": "object"}},
                {"name": "bare"},
                {"name": "bad name"},
                {"name": "list", "inputSchema": {"type": "array"}},
            ],
            "commands": [{"name": "/hello"}, {"name": "two words"}],
            "hooks": ["tool_call", "nonsense"],
        }))
        .unwrap();
        let (manifest, problems) = manifest.check();
        let tools: Vec<&str> = manifest.tools.iter().map(|tool| tool.name.as_str()).collect();
        assert_eq!(tools, ["good", "bare"]);
        assert_eq!(manifest.tools[1].input_schema["type"], "object");
        assert_eq!(manifest.commands[0].name, "hello");
        assert_eq!((manifest.commands.len(), problems.len()), (1, 4));
    }
}
