//! `vh rpc`: other programs drive the agent with JSON lines. See docs/rpc.md.
//!
//! Commands come in on stdin. Answers to them, events, and questions for the user go out on
//! stdout. The shape follows pi's RPC mode.

use std::{
    collections::HashMap,
    path::Path,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::{
    io::{AsyncBufReadExt, BufReader},
    sync::{mpsc, oneshot},
};

use super::{
    INTERRUPTED, RunArgs, export,
    setup::{NOT_TRUSTED, Setup},
    signals::Signals,
    tell,
};
use crate::{
    agent::{
        Agent, AgentEvent, Approval, ApprovalRequest, Frontend, Interceptor, PlanReview, Question,
        Scope, UserInput, When,
    },
    permissions::Mode,
    session::{Session, list},
    tools::files::decode_image,
    types::{Block, Effort},
    util::lock,
};

const PROTOCOL: u32 = 1;
/// How long commands may take that were sent before the end.
const FINISH: Duration = Duration::from_secs(2);

/// The client. It gets events and questions in the order in which they come up.
struct Remote {
    out: mpsc::UnboundedSender<String>,
    next: AtomicU64,
    open: Mutex<HashMap<String, Open>>,
}

/// A question that waits for its answer.
struct Open {
    kind: &'static str,
    request: Value,
    answer: oneshot::Sender<Value>,
}

/// Takes a question back when the agent no longer waits for the answer.
struct Asked<'a> {
    remote: &'a Remote,
    id: String,
}

impl Drop for Asked<'_> {
    fn drop(&mut self) {
        if lock(&self.remote.open).remove(&self.id).is_some() {
            self.remote.send(&json!({"type": "request_withdrawn", "requestId": self.id}));
        }
    }
}

impl Remote {
    fn send(&self, message: &impl Serialize) {
        if let Ok(line) = serde_json::to_string(message) {
            let _ = self.out.send(line);
        }
    }

    async fn request(&self, kind: &'static str, request: Value) -> Option<Value> {
        let id = format!("request_{}", self.next.fetch_add(1, Ordering::Relaxed));
        let (sender, answer) = oneshot::channel();
        let open = Open { kind, request: request.clone(), answer: sender };
        lock(&self.open).insert(id.clone(), open);
        let _asked = Asked { remote: self, id: id.clone() };
        self.send(&json!({"type": "request", "requestId": id, "kind": kind, "request": request}));
        answer.await.ok()
    }

    fn respond(&self, body: &Value, command: &str, result: Result<Value, String>) {
        let mut response =
            json!({"type": "response", "command": command, "success": result.is_ok()});
        if let Some(id) = body.get("id") {
            response["id"] = id.clone();
        }
        match result {
            Ok(Value::Null) => {}
            Ok(data) => response["data"] = data,
            Err(error) => response["error"] = error.into(),
        }
        self.send(&response);
    }

    /// Passes an answer on. One that makes no sense leaves the question open.
    fn answer(&self, id: &str, answer: Value) -> Result<(), String> {
        let mut open = lock(&self.open);
        let Some(Open { kind, request, .. }) = open.get(id) else {
            return Err(format!("nothing waits for an answer to \"{id}\""));
        };
        let problem = match *kind {
            "approval" => {
                let decision = answer["decision"].as_str().unwrap_or_default();
                (!matches!(decision, "once" | "session" | "project" | "decline"))
                    .then_some("\"decision\" has to be once, session, project or decline")
            }
            "plan" => {
                (!answer["approve"].is_boolean()).then_some("\"approve\" has to be true or false")
            }
            _ => match answer.get("text") {
                Some(Value::Null) => None,
                Some(Value::String(text)) => {
                    let question = serde_json::from_value::<Question>(request.clone());
                    question
                        .is_ok_and(|question| !question.accepts(text))
                        .then_some("\"text\" has to be one of the options, or null to give none")
                }
                _ => Some("\"text\" has to be the answer, or null to give none"),
            },
        };
        if let Some(problem) = problem {
            return Err(problem.into());
        }
        let waiting = open.remove(id).expect("it was just there");
        waiting.answer.send(answer).map_err(|_| "the agent no longer waits for it".to_owned())
    }
}

impl Interceptor for Remote {
    fn observe(&self, event: &AgentEvent) {
        self.send(event);
    }
}

#[async_trait]
impl Frontend for Remote {
    fn can_ask(&self) -> bool {
        true
    }

    async fn approve(&self, request: ApprovalRequest) -> Approval {
        let suggestions = request.suggestions.clone();
        let answer = self.request("approval", json!(request)).await.unwrap_or_default();
        let rules = || match answer["rules"].as_array() {
            Some(rules) => rules.iter().filter_map(Value::as_str).map(str::to_owned).collect(),
            None => suggestions,
        };
        match answer["decision"].as_str() {
            Some("once") => Approval::Once,
            Some("session") => Approval::Always { rules: rules(), scope: Scope::Session },
            Some("project") => Approval::Always { rules: rules(), scope: Scope::Project },
            _ => Approval::Decline {
                feedback: answer["feedback"].as_str().map(str::to_owned),
                stop: answer["stop"].as_bool().unwrap_or(false),
            },
        }
    }

    async fn ask(&self, question: Question) -> Option<String> {
        let answer = self.request("question", json!(question)).await?;
        answer["text"].as_str().map(str::to_owned)
    }

    async fn review_plan(&self, plan: String) -> PlanReview {
        let answer = self.request("plan", json!({"plan": plan})).await.unwrap_or_default();
        if answer["approve"] == true {
            let mode = answer["mode"].as_str().and_then(|mode| mode.parse().ok());
            return PlanReview::Approve(mode.unwrap_or(Mode::Default));
        }
        PlanReview::Decline { feedback: answer["feedback"].as_str().map(str::to_owned) }
    }
}

pub async fn run(args: &RunArgs) -> anyhow::Result<u8> {
    let setup = Setup::new(args)?;
    if setup.loaded.needs_trust {
        eprintln!("vh: {NOT_TRUSTED}");
    }
    let mut signals = Signals::listen();
    let (out, mut lines) = mpsc::unbounded_channel::<String>();
    let mut writer = tokio::spawn(async move {
        while let Some(line) = lines.recv().await {
            if !tell(line) {
                return;
            }
        }
    });
    let remote = Arc::new(Remote { out, next: AtomicU64::new(1), open: Mutex::default() });
    let agent = tokio::select! {
        agent = setup.start(args, remote.clone(), vec![remote.clone()]) => agent?,
        () = signals.next() => return Ok(INTERRUPTED),
    };
    remote.send(&json!({
        "type": "ready",
        "protocol": PROTOCOL,
        "version": env!("CARGO_PKG_VERSION"),
        "state": agent.status(),
    }));

    // This only reads. What a command waits for can be an answer that comes after it, and the client
    // can stop it at any time.
    let (queue, commands) = mpsc::unbounded_channel();
    let mut worker = tokio::spawn(carry_out(agent.clone(), remote.clone(), commands));
    let mut input = BufReader::new(tokio::io::stdin());
    let mut shutdown = None;
    let mut is_stopped = false;
    loop {
        // Only a line feed ends a command. JSON strings can hold other Unicode line separators.
        let mut line = Vec::new();
        let read = tokio::select! {
            read = input.read_until(b'\n', &mut line) => read?,
            () = signals.next() => {
                is_stopped = true;
                0
            }
            // Nobody reads what is written.
            _ = &mut writer => {
                worker.abort();
                agent.close().await;
                return Ok(0);
            }
        };
        if read == 0 {
            break;
        }
        if line.trim_ascii().is_empty() {
            continue;
        }
        let body: Value = match serde_json::from_slice(&line) {
            Ok(body) => body,
            Err(error) => {
                remote.respond(&Value::Null, "", Err(format!("this is not JSON: {error}")));
                continue;
            }
        };
        match body["type"].as_str() {
            Some("shutdown") => {
                shutdown = Some(body);
                break;
            }
            Some("answer") => {
                let answer =
                    text(&body, "requestId").and_then(|id| remote.answer(id, body.clone()));
                remote.respond(&body, "answer", answer.map(|()| Value::Null));
                continue;
            }
            // A command before it may be what it is about, and then its turn would never come.
            Some("abort") => agent.abort(),
            _ => {}
        }
        let _ = queue.send(body);
    }
    drop(queue);
    if !is_stopped {
        tokio::select! {
            _ = tokio::time::timeout(FINISH, &mut worker) => {}
            () = signals.next() => {}
        }
    }
    worker.abort();
    if let Some(body) = shutdown {
        remote.respond(&body, "shutdown", Ok(Value::Null));
    }
    agent.close().await;
    // Print what is left. The channel closes once nobody can send any more.
    drop((agent, remote));
    let _ = tokio::time::timeout(Duration::from_secs(1), writer).await;
    Ok(0)
}

/// Carries out commands in the order in which they came.
async fn carry_out(
    agent: Agent,
    remote: Arc<Remote>,
    mut commands: mpsc::UnboundedReceiver<Value>,
) {
    while let Some(body) = commands.recv().await {
        let command = body["type"].as_str().unwrap_or_default().to_owned();
        // These can take long or ask the user something, so other commands have to get through.
        let is_long = matches!(command.as_str(), "compact" | "bash" | "reload")
            || body["message"].as_str().is_some_and(|text| agent.runs_something(text));
        let (agent, remote) = (agent.clone(), remote.clone());
        let work = async move {
            let result = handle(&agent, &command, &body).await;
            remote.respond(&body, &command, result);
        };
        if is_long {
            tokio::spawn(work);
        } else {
            work.await;
        }
    }
}

/// Its type is clear from the data.
#[derive(Deserialize)]
struct Image {
    data: String,
}

fn text<'a>(body: &'a Value, name: &str) -> Result<&'a str, String> {
    body[name].as_str().ok_or_else(|| format!("\"{name}\" is missing"))
}

/// Sends a message with optional images. A `/command` is expanded first, and what it has to say to
/// the user goes into the response. Not every message makes the agent work, so that is in there
/// as well.
async fn send(agent: &Agent, body: &Value, when: When) -> Result<Value, String> {
    let mut text = text(body, "message")?.to_owned();
    let mut content = Vec::new();
    if let Some(images) = body.get("images") {
        for image in Vec::<Image>::deserialize(images).map_err(|error| error.to_string())? {
            content.push(Block::Image { source: decode_image(&image.data)? });
        }
    }
    let (mut message, mut terms) = (None, None);
    if let Some(expanded) = agent.expand(&text).await {
        let expanded = expanded?;
        (message, terms) = (expanded.message, expanded.terms);
        let Some(prompt) = expanded.prompt else {
            return Ok(json!({"running": agent.is_running(), "message": message}));
        };
        text = prompt;
    }
    if !text.trim().is_empty() {
        content.push(Block::text(text));
    }
    if content.is_empty() {
        return Err("the message is empty".into());
    }
    agent.send(UserInput { content, terms, ..UserInput::default() }, when);
    Ok(json!({"running": true, "message": message}))
}

async fn handle(agent: &Agent, command: &str, body: &Value) -> Result<Value, String> {
    let moved = |result: anyhow::Result<crate::agent::Moved>| match result {
        Ok(moved) => Ok(json!({
            "prompt": moved.prompt,
            "restored": moved.restored,
            "skipped": moved.skipped,
        })),
        Err(error) => Err(format!("{error:#}")),
    };
    let done = |result: anyhow::Result<()>| match result {
        Ok(()) => Ok(json!(agent.status())),
        Err(error) => Err(format!("{error:#}")),
    };
    match command {
        "prompt" => {
            let when = match body["streamingBehavior"].as_str() {
                Some("steer") => When::Steer,
                Some("followUp") => When::Later,
                Some(other) => return Err(format!("unknown streamingBehavior \"{other}\"")),
                None if agent.is_running() => {
                    return Err(
                        "the agent is working; set streamingBehavior to \"steer\" or \"followUp\""
                            .into(),
                    );
                }
                None => When::Later,
            };
            return send(agent, body, when).await;
        }
        "steer" => return send(agent, body, When::Steer).await,
        "follow_up" => return send(agent, body, When::Later).await,
        "abort" => agent.stop().await,
        "compact" => agent.compact(body["instructions"].as_str()).await?,
        "bash" => {
            let private = body["private"].as_bool().unwrap_or(false);
            let output = agent.shell(text(body, "command")?, private).await;
            let text = crate::types::join_text(&output.content);
            return Ok(
                json!({"output": text, "isError": output.is_error, "details": output.details}),
            );
        }
        "clear_queue" => return Ok(json!(agent.take_queue())),

        "get_state" => return Ok(json!(agent.status())),
        "get_messages" => return Ok(json!(agent.session().context().messages)),
        "get_entries" => {
            let session = agent.session();
            return Ok(json!({"leaf": session.leaf(), "entries": session.entries()}));
        }
        "get_commands" => return Ok(json!(agent.commands())),
        "get_models" => {
            let registry = agent.registry();
            let models = registry.catalog.models().iter();
            let ready = models.filter(|model| registry.is_ready(&model.provider));
            return Ok(ready.map(|model| super::admin::model_json(model, true)).collect());
        }

        "set_model" => {
            let model = agent.set_model(text(body, "model")?)?;
            return Ok(json!({"model": model.full_name(), "effort": agent.effort()}));
        }
        "set_effort" => {
            let effort: Effort = text(body, "effort")?.parse()?;
            return Ok(json!({"effort": agent.set_effort(effort)?}));
        }
        "set_mode" => agent.set_mode(text(body, "mode")?.parse()?),
        "set_name" => agent.rename(text(body, "name")?),
        "allow" => agent.allow(text(body, "rule")?)?,
        "reload" => agent.reload().await?,

        "new_session" => return done(agent.new_session().await),
        "switch_session" => {
            let query = text(body, "session")?;
            let session = list::find(agent.home(), agent.cwd(), query)
                .and_then(|path| Session::open(&path))
                .map_err(|error| format!("{error:#}"))?;
            return done(agent.switch_session(session).await);
        }
        "fork" => return done(agent.fork(body["entry"].as_str()).await),
        "move_to" => {
            let files = body["files"].as_bool().unwrap_or(false);
            return moved(agent.move_to(text(body, "entry")?, files));
        }
        "restore_files" => return moved(agent.restore_files(text(body, "entry")?)),
        "export_html" => {
            let events = agent.history();
            let to = body["outputPath"].as_str().map(Path::new);
            let path = export::write(&agent.session(), &events, to, agent.cwd());
            return Ok(json!({"path": path.map_err(|error| format!("{error:#}"))?}));
        }
        "" => return Err("\"type\" is missing".into()),
        _ => return Err(format!("unknown command \"{command}\"")),
    }
    Ok(Value::Null)
}
