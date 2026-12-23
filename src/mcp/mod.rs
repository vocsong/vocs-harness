//! A client for Model Context Protocol servers.
//!
//! It speaks the version in which every request stands on its own, and the older ones that begin
//! with a handshake. The model gets a single tool for all servers, so that they cost little until
//! it needs them.

mod client;
mod forms;
mod link;
mod tool;

use std::{
    collections::{BTreeMap, BTreeSet},
    path::PathBuf,
    sync::{Arc, LazyLock},
    time::Duration,
};

use futures_util::future::join_all;
use regex::Regex;
use serde::Deserialize;
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

pub use self::{
    client::{Client, Failure, ToolInfo},
    tool::{McpTool, title},
};
use crate::agent::Frontend;

/// How to reach a server. The shape is the same as in Claude Code's `.mcp.json`.
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(default)]
pub struct ServerConfig {
    /// `stdio` or `http`. By default it follows from `command` and `url`.
    #[serde(rename = "type")]
    pub kind: Option<String>,
    pub command: Option<String>,
    pub args: Vec<String>,
    pub env: BTreeMap<String, String>,
    pub url: Option<String>,
    pub headers: BTreeMap<String, String>,
    pub disabled: bool,
    /// How many milliseconds a tool call may take.
    pub timeout: Option<u64>,
    /// `${NAME}` means just that. Set for servers that another program hands over.
    #[serde(skip)]
    pub literal: bool,
}

enum Transport {
    Stdio,
    Http,
}

impl ServerConfig {
    /// Why a server with these settings could never start.
    pub fn problem(&self) -> Option<String> {
        self.transport().err()
    }

    fn transport(&self) -> Result<Transport, String> {
        let kind =
            self.kind.as_deref().unwrap_or(if self.url.is_some() { "http" } else { "stdio" });
        match kind {
            "stdio" if self.command.is_some() => Ok(Transport::Stdio),
            "http" | "streamable-http" if self.url.is_some() => Ok(Transport::Http),
            "stdio" => Err("its settings have no command".into()),
            "http" | "streamable-http" => Err("its settings have no url".into()),
            "sse" => Err("the old SSE transport is not supported. Most of these servers offer HTTP as well: set the type to \"http\" and use that address, which often ends in /mcp".into()),
            other => Err(format!("the type \"{other}\" is not supported; use stdio or http")),
        }
    }

    /// The environment variables whose values go to the address of the server.
    pub fn sends(&self) -> BTreeSet<&str> {
        let texts = self.url.iter().chain(self.headers.values());
        let found = texts.flat_map(|text| VARIABLE.captures_iter(text));
        found.filter_map(|found| Some(found.get(1)?.as_str())).collect()
    }

    /// Replaces `${NAME}` and `${NAME:-default}` with environment variables.
    fn expanded(&self) -> Result<Self, String> {
        if self.literal {
            return Ok(self.clone());
        }
        let all = |map: &BTreeMap<String, String>| -> Result<BTreeMap<String, String>, String> {
            map.iter().map(|(key, value)| Ok((key.clone(), expand(value)?))).collect()
        };
        Ok(Self {
            command: self.command.as_deref().map(expand).transpose()?,
            args: self.args.iter().map(|arg| expand(arg)).collect::<Result<_, String>>()?,
            env: all(&self.env)?,
            url: self.url.as_deref().map(expand).transpose()?,
            headers: all(&self.headers)?,
            ..self.clone()
        })
    }
}

static VARIABLE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\$\{([A-Za-z_][A-Za-z0-9_]*)(?::-([^}]*))?\}").expect("valid"));

fn expand(text: &str) -> Result<String, String> {
    let mut missing = None;
    let expanded = VARIABLE.replace_all(text, |found: &regex::Captures<'_>| {
        std::env::var(&found[1])
            .ok()
            .or_else(|| found.get(2).map(|text| text.as_str().to_owned()))
            .unwrap_or_else(|| {
                missing.get_or_insert_with(|| found[1].to_owned());
                String::new()
            })
    });
    match missing {
        Some(name) => Err(format!("the environment variable {name} is not set")),
        None => Ok(expanded.into_owned()),
    }
}

/// What a server can use of the program that connects to it.
pub struct Host {
    pub cwd: PathBuf,
    pub frontend: Arc<dyn Frontend>,
}

#[derive(Clone)]
pub enum State {
    Waiting,
    Connecting,
    Ready(Arc<Client>),
    Failed(String),
}

impl State {
    fn is_settled(&self) -> bool {
        matches!(self, Self::Ready(_) | Self::Failed(_))
    }
}

/// Is told the name of a server and why it does not work.
pub type OnProblem = Arc<dyn Fn(&str, &str) + Send + Sync>;

pub struct Server {
    pub name: String,
    config: ServerConfig,
    host: Arc<Host>,
    state: watch::Sender<State>,
    closing: CancellationToken,
}

impl Server {
    pub fn state(&self) -> State {
        self.state.borrow().clone()
    }

    /// The name in permission rules, where not every character can stand.
    pub fn rule_name(&self) -> String {
        let plain = |c: char| if c.is_ascii_alphanumeric() || c == '-' { c } else { '_' };
        self.name.chars().map(plain).collect()
    }

    /// The tools that are known now.
    fn known_tools(&self) -> Arc<Vec<ToolInfo>> {
        match &*self.state.borrow() {
            State::Ready(client) => client.known_tools(),
            _ => Arc::default(),
        }
    }

    fn connect(self: &Arc<Self>, on_problem: Option<OnProblem>) {
        let begins = self.state.send_if_modified(|state| {
            let begins = !matches!(state, State::Connecting);
            if begins {
                *state = State::Connecting;
            }
            begins
        });
        if !begins {
            return;
        }
        let server = self.clone();
        tokio::spawn(async move {
            let result = tokio::select! {
                result = Client::connect(&server.name, &server.config, server.host.clone()) => result,
                () = server.closing.cancelled() => Err("it was stopped".into()),
            };
            let state = match result {
                Ok(client) => State::Ready(Arc::new(client)),
                Err(problem) => {
                    if let Some(on_problem) = on_problem {
                        on_problem(&server.name, &problem);
                    }
                    State::Failed(problem)
                }
            };
            server.state.send_replace(state);
        });
    }

    /// Waits while the server is starting.
    async fn settled(&self) -> State {
        let mut state = self.state.subscribe();
        let settled = state.wait_for(State::is_settled).await.map(|state| state.clone());
        settled.unwrap_or_else(|_| State::Failed("it was stopped".into()))
    }

    /// A working connection. Starts the server again if it is gone.
    pub async fn client(self: &Arc<Self>) -> Result<Arc<Client>, String> {
        match self.state() {
            State::Ready(client) if !client.is_closed() => return Ok(client),
            State::Connecting => {}
            _ => self.connect(None),
        }
        match self.settled().await {
            State::Ready(client) => Ok(client),
            State::Failed(problem) => Err(problem),
            State::Waiting | State::Connecting => unreachable!("it is settled"),
        }
    }
}

/// The servers of a session.
pub struct Servers {
    pub list: Vec<Arc<Server>>,
}

impl Servers {
    pub fn new(configs: &BTreeMap<String, ServerConfig>, host: Host) -> Self {
        let host = Arc::new(host);
        let closing = CancellationToken::new();
        let list = configs
            .iter()
            .filter(|(_, config)| !config.disabled)
            .map(|(name, config)| {
                Arc::new(Server {
                    name: name.clone(),
                    config: config.clone(),
                    host: host.clone(),
                    state: watch::Sender::new(State::Waiting),
                    closing: closing.clone(),
                })
            })
            .collect();
        Self { list }
    }

    /// Connects to all servers in the background.
    pub fn start(&self, on_problem: &OnProblem) {
        for server in &self.list {
            server.connect(Some(on_problem.clone()));
        }
    }

    /// Waits until all servers are ready or have failed, but not longer than `limit`.
    pub async fn settle(&self, limit: Duration) {
        let all = join_all(self.list.iter().map(|server| server.settled()));
        let _ = tokio::time::timeout(limit, all).await;
    }

    pub async fn close(&self) {
        let closing = self.list.iter().map(|server| async {
            server.closing.cancel();
            if let State::Ready(client) = server.state() {
                client.close().await;
            }
        });
        join_all(closing).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn settings_say_how_to_reach_a_server() {
        let kind = |json: serde_json::Value| {
            let config: ServerConfig = serde_json::from_value(json).unwrap();
            config.transport().map(|transport| matches!(transport, Transport::Http))
        };
        use serde_json::json;
        assert_eq!(kind(json!({"command": "npx"})), Ok(false));
        assert_eq!(kind(json!({"url": "https://x/mcp"})), Ok(true));
        assert_eq!(kind(json!({"type": "http", "url": "https://x/mcp"})), Ok(true));
        assert!(kind(json!({"type": "http", "command": "x"})).unwrap_err().contains("no url"));
        assert!(kind(json!({"type": "sse", "url": "https://x/sse"})).unwrap_err().contains("SSE"));
        assert!(kind(json!({})).unwrap_err().contains("no command"));
    }

    #[test]
    fn variables_are_filled_in() {
        let path = std::env::var("PATH").unwrap();
        assert_eq!(expand("a ${PATH} $PATH").unwrap(), format!("a {path} $PATH"));
        assert_eq!(expand("${VH_NO_SUCH_VAR:-b c}!").unwrap(), "b c!");
        assert!(expand("Bearer ${VH_NO_SUCH_VAR}").unwrap_err().contains("VH_NO_SUCH_VAR"));
        let config = ServerConfig {
            args: vec!["${VH_NO_SUCH_VAR}".into()],
            literal: true,
            ..ServerConfig::default()
        };
        assert_eq!(config.expanded().unwrap(), config);
    }
}
