//! `vh acp`: editors and other programs work with the agent over the Agent Client Protocol. See
//! docs/acp.md and <https://agentclientprotocol.com>.

mod convert;
mod session;
mod view;

use std::{
    collections::HashMap,
    io::IsTerminal,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::Duration,
};

use anyhow::bail;
use async_trait::async_trait;
use futures_util::future::join_all;
use serde::Deserialize;
use serde_json::{Value, json};

use self::{
    convert::{Client, McpServer},
    session::Open,
};
use super::{
    RunArgs,
    setup::{NOT_TRUSTED, Setup, working_dir},
    signals::Signals,
};
use crate::{
    agent::Level,
    jsonrpc::{self, Answered, Handler, PARSE_ERROR, Peer, RpcError},
    paths::{self, Home},
    permissions::Mode,
    session::{Session, list},
    types::Effort,
    util::{first_line, format_timestamp, lock},
};

const PROTOCOL: u32 = 1;
const CANCEL: &str = "$/cancel_request";
const NOT_FOUND: i64 = -32002;
/// How many sessions a list has per page.
const PAGE: usize = 100;

pub async fn run(args: &RunArgs) -> anyhow::Result<u8> {
    let wrong = [
        ("--cwd", args.cwd.is_some()),
        ("--continue", args.go_on),
        ("--resume", args.resume.is_some()),
        ("--fork", args.fork.is_some()),
        ("--name", args.name.is_some()),
    ];
    if let Some((option, _)) = wrong.iter().find(|(_, given)| *given) {
        bail!("{option} does not fit here: the program at the other end chooses the session");
    }
    if std::io::stdin().is_terminal() {
        eprintln!(
            "vh: This is for editors and other programs. It waits for the Agent Client Protocol on stdin."
        );
    }
    let mut signals = Signals::listen();
    let mut server = None;
    let base = working_dir(args)?;
    let peer = Peer::start(tokio::io::stdin(), tokio::io::stdout(), CANCEL, |peer| {
        let new = Arc::new(Server {
            peer: peer.clone(),
            args: args.clone(),
            home: Home::from_env(),
            base,
            client: Mutex::default(),
            sessions: Mutex::default(),
            opening: tokio::sync::Mutex::default(),
        });
        server = Some(new.clone());
        new
    });
    tokio::select! {
        () = peer.closed() => {}
        () = signals.next() => peer.close(),
    }
    server.expect("the peer has started").close().await;
    let _ = tokio::time::timeout(Duration::from_secs(1), peer.written()).await;
    Ok(0)
}

struct Server {
    peer: Arc<Peer>,
    /// The options on the command line, for every session.
    args: RunArgs,
    home: Home,
    base: PathBuf,
    client: Mutex<Client>,
    sessions: Mutex<HashMap<String, Arc<Open>>>,
    /// Held while a saved session is opened, closed or deleted, so that this does not happen twice
    /// at the same time.
    opening: tokio::sync::Mutex<()>,
}

/// Where a session works, and with what.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Place {
    #[serde(default)]
    session_id: String,
    cwd: PathBuf,
    #[serde(default)]
    additional_directories: Option<Vec<PathBuf>>,
    #[serde(default)]
    mcp_servers: Option<Vec<McpServer>>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Target {
    session_id: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Prompt {
    session_id: String,
    prompt: Vec<Value>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SetMode {
    session_id: String,
    mode_id: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SetOption {
    session_id: String,
    config_id: String,
    value: String,
}

#[derive(Deserialize)]
struct List {
    #[serde(default)]
    cwd: Option<PathBuf>,
    #[serde(default)]
    cursor: Option<String>,
}

fn failed(error: anyhow::Error) -> RpcError {
    RpcError::internal(format!("{error:#}"))
}

fn no_session(id: &str) -> RpcError {
    RpcError::new(NOT_FOUND, format!("there is no session \"{id}\""))
}

#[async_trait]
impl Handler for Server {
    /// The agent stops working for somebody who has gone.
    fn finishes(&self, method: &str) -> bool {
        method != "session/prompt"
    }

    async fn request(
        self: Arc<Self>,
        method: String,
        params: Value,
        answered: Answered,
    ) -> Result<Value, RpcError> {
        match method.as_str() {
            "initialize" => Ok(self.initialize(&params)),
            "session/new" => {
                let place: Place = jsonrpc::params(params)?;
                let cwd = folder(&place.cwd)?;
                let sessions = self.home.sessions_for(&cwd);
                let saved = (!self.args.no_session).then_some(sessions.as_path());
                let session = Session::create(saved, &cwd, None);
                let open = self.open(session, cwd, place, answered).await?;
                Ok(state(&open, true))
            }
            "session/load" | "session/resume" => {
                let place: Place = jsonrpc::params(params)?;
                let _opening = self.opening.lock().await;
                let open = match self.find(&place.session_id) {
                    Ok(open) => open,
                    Err(_) => self.open_saved(place, answered).await?,
                };
                if method == "session/load" {
                    for update in open.history() {
                        self.update(&open, &update);
                    }
                }
                Ok(state(&open, false))
            }
            "session/fork" => {
                let place: Place = jsonrpc::params(params)?;
                let cwd = folder(&place.cwd)?;
                let fork = {
                    let sessions = self.home.sessions_for(&cwd);
                    let saved = (!self.args.no_session).then_some(sessions.as_path());
                    let copy = |session: &Session| {
                        let own = paths::real_path(&session.header.cwd);
                        if own != cwd {
                            bail!("that session belongs to {}", own.display());
                        }
                        Ok(session.fork(saved, session.leaf()))
                    };
                    match self.find(&place.session_id) {
                        Ok(open) => copy(&open.agent.session()),
                        Err(_) => {
                            let path = self.saved(&place.session_id)?;
                            Session::read(&path).and_then(|session| copy(&session))
                        }
                    }
                };
                let open = self.open(fork.map_err(failed)?, cwd, place, answered).await?;
                Ok(state(&open, true))
            }
            "session/list" => self.list(jsonrpc::params(params)?).await,
            "session/close" => {
                let Target { session_id } = jsonrpc::params(params)?;
                let _opening = self.opening.lock().await;
                self.end(&session_id).await.ok_or_else(|| no_session(&session_id))?;
                Ok(json!({}))
            }
            "session/delete" => {
                let Target { session_id } = jsonrpc::params(params)?;
                let _opening = self.opening.lock().await;
                let was_open = self.end(&session_id).await.is_some();
                match self.saved(&session_id) {
                    Ok(path) => patiently(|| list::delete(&path)).await.map_err(failed)?,
                    // Without a message, there was nothing to save.
                    Err(_) if was_open => {}
                    Err(error) => return Err(error),
                }
                Ok(json!({}))
            }
            "session/prompt" => {
                let Prompt { session_id, prompt } = jsonrpc::params(params)?;
                let open = self.find(&session_id)?;
                let input = convert::prompt(&prompt, open.agent.cwd());
                open.prompt(input.map_err(RpcError::invalid)?).await
            }
            "session/set_mode" => {
                let SetMode { session_id, mode_id } = jsonrpc::params(params)?;
                let mode: Mode = mode_id.parse().map_err(RpcError::invalid)?;
                self.find(&session_id)?.agent.set_mode(mode);
                Ok(json!({}))
            }
            "session/set_config_option" => {
                let SetOption { session_id, config_id, value } = jsonrpc::params(params)?;
                let agent = &self.find(&session_id)?.agent;
                match config_id.as_str() {
                    "mode" => agent.set_mode(value.parse().map_err(RpcError::invalid)?),
                    "model" => {
                        agent.set_model(&value).map_err(RpcError::invalid)?;
                    }
                    "effort" => {
                        let effort: Effort = value.parse().map_err(RpcError::invalid)?;
                        agent.set_effort(effort).map_err(RpcError::invalid)?;
                    }
                    _ => return Err(RpcError::invalid(format!("there is no option {config_id}"))),
                }
                Ok(json!({"configOptions": convert::config_options(agent)}))
            }
            _ => Err(RpcError::unknown_method(&method)),
        }
    }

    fn notification(&self, method: &str, params: Value) {
        if method == "session/cancel"
            && let Some(open) = params["sessionId"].as_str().and_then(|id| self.find(id).ok())
        {
            open.cancel();
        }
    }

    fn unreadable(&self, line: &str) {
        let text = format!("this is not JSON: {}", first_line(line, 100));
        self.peer.complain(&RpcError::new(PARSE_ERROR, text));
    }
}

/// The folder of a session. It has to be there.
fn folder(cwd: &Path) -> Result<PathBuf, RpcError> {
    if cwd.is_absolute() && cwd.is_dir() {
        return Ok(paths::real_path(cwd));
    }
    Err(RpcError::invalid(format!("cwd has to be the full path of a folder: {}", cwd.display())))
}

/// What a client needs to know about a session that it has opened.
fn state(open: &Open, with_id: bool) -> Value {
    let agent = &open.agent;
    let mut state = json!({
        "modes": convert::modes(agent.mode()),
        "configOptions": convert::config_options(agent),
    });
    if with_id {
        state["sessionId"] = agent.session().id().into();
    }
    state
}

/// Tries again for a moment. The file of a session that was just closed can still be locked.
async fn patiently<T>(mut work: impl FnMut() -> anyhow::Result<T>) -> anyhow::Result<T> {
    for _ in 0..20 {
        if let Ok(result) = work() {
            return Ok(result);
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    work()
}

impl Server {
    fn initialize(&self, params: &Value) -> Value {
        *lock(&self.client) = Client::new(&params["clientCapabilities"]);
        json!({
            "protocolVersion": PROTOCOL,
            "agentCapabilities": {
                "loadSession": true,
                "promptCapabilities": {"image": true, "audio": false, "embeddedContext": true},
                "mcpCapabilities": {"http": true, "sse": false},
                "sessionCapabilities": {
                    "list": {},
                    "delete": {},
                    "additionalDirectories": {},
                    "fork": {},
                    "resume": {},
                    "close": {},
                },
            },
            "agentInfo": {
                "name": env!("CARGO_PKG_NAME"),
                "title": "Vocs Harness",
                "version": env!("CARGO_PKG_VERSION"),
            },
            "authMethods": [],
        })
    }

    fn find(&self, id: &str) -> Result<Arc<Open>, RpcError> {
        lock(&self.sessions).get(id).cloned().ok_or_else(|| no_session(id))
    }

    fn saved(&self, id: &str) -> Result<PathBuf, RpcError> {
        list::by_id(&self.home, id).ok_or_else(|| no_session(id))
    }

    fn update(&self, open: &Open, update: &Value) {
        let id = open.agent.session().id().to_owned();
        self.peer.notify("session/update", json!({"sessionId": id, "update": update}));
    }

    async fn open_saved(&self, place: Place, answered: Answered) -> Result<Arc<Open>, RpcError> {
        let cwd = folder(&place.cwd)?;
        let path = self.saved(&place.session_id)?;
        let session = patiently(|| Session::open(&path)).await.map_err(failed)?;
        self.open(session, cwd, place, answered).await
    }

    /// Starts an agent for a session.
    async fn open(
        &self,
        session: Session,
        cwd: PathBuf,
        place: Place,
        answered: Answered,
    ) -> Result<Arc<Open>, RpcError> {
        let id = session.id().to_owned();
        let context = session.context();
        let is_new = context.messages.is_empty();
        let mut args = self.args.clone();
        args.add_dir.extend(place.additional_directories.unwrap_or_default());
        // A conversation goes on with what the user chose in it.
        if context.model.is_some() {
            args.model = None;
            args.effort = None;
        }
        if matches!(context.mode, Some(Mode::Default | Mode::AcceptEdits | Mode::Plan)) {
            args.yolo = false;
            args.permission_mode = None;
        }

        let client = *lock(&self.client);
        let mut setup =
            Setup::with_session(&args, self.home.clone(), self.base.clone(), session, Some(&cwd))
                .map_err(failed)?;
        let servers = place.mcp_servers.unwrap_or_default().into_iter().map(McpServer::into_config);
        setup.loaded.settings.mcp_servers.extend(servers);
        let needs_trust = setup.loaded.needs_trust;
        let (front, pump) = session::connect(&id, client, cwd, is_new);
        let agent = setup.start(&args, front.clone(), vec![front]).await.map_err(failed)?;
        if needs_trust {
            agent.notice(Level::Warning, NOT_TRUSTED);
        }
        let open = Open::new(agent, pump, self.peer.clone(), answered);
        open.introduce(!is_new);
        lock(&self.sessions).insert(id, open.clone());
        Ok(open)
    }

    /// Ends a session of this client. Its file stays.
    async fn end(&self, id: &str) -> Option<()> {
        let open = lock(&self.sessions).remove(id)?;
        open.cancel();
        open.agent.close().await;
        Some(())
    }

    async fn list(&self, wanted: List) -> Result<Value, RpcError> {
        let home = self.home.clone();
        let find = move || match wanted.cwd {
            Some(cwd) => list::in_dir(&home.sessions_for(&paths::real_path(&cwd))),
            None => list::all(&home),
        };
        let mut found =
            tokio::task::spawn_blocking(find).await.map_err(|error| failed(error.into()))?;
        found.retain(|session| !session.title().is_empty());
        let start: usize = match &wanted.cursor {
            Some(cursor) => {
                cursor.parse().map_err(|_| RpcError::invalid("that cursor is not from here"))?
            }
            None => 0,
        };
        let page: Vec<Value> = found
            .iter()
            .skip(start)
            .take(PAGE)
            .map(|session| {
                let mut shown = json!({
                    "sessionId": session.id,
                    "cwd": session.cwd,
                    "title": session.title(),
                });
                if let Ok(time) = jiff::Timestamp::try_from(session.modified) {
                    shown["updatedAt"] = format_timestamp(time).into();
                }
                shown
            })
            .collect();
        let mut answer = json!({"sessions": page});
        if found.len() > start + PAGE {
            answer["nextCursor"] = (start + PAGE).to_string().into();
        }
        Ok(answer)
    }

    async fn close(&self) {
        let open: Vec<Arc<Open>> = lock(&self.sessions).drain().map(|(_, open)| open).collect();
        join_all(open.iter().map(|open| open.agent.close())).await;
    }
}
