//! The two ways to reach a server: a child process, or HTTP.

use std::{
    path::Path,
    process::Stdio as Pipe,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

use base64::{Engine as _, engine::general_purpose::STANDARD};
use futures_util::StreamExt;
use reqwest::{
    Client, Response, Url,
    header::{ACCEPT, CONTENT_TYPE, HeaderMap, HeaderName, HeaderValue},
};
use serde_json::{Value, json};
use tokio::io::AsyncReadExt;

use super::{
    ServerConfig,
    client::{Failure, MODERN},
};
use crate::{
    jsonrpc::{Handler, Peer, RpcError},
    proc::{self, Tree},
    provider::sse::Decoder,
    util::{first_line, lock},
};

pub(super) const CANCELLED: &str = "notifications/cancelled";
const SESSION: &str = "mcp-session-id";
const VERSION: &str = "mcp-protocol-version";
/// How long a server gets to end by itself once its input is closed.
const GOODBYE: Duration = Duration::from_secs(2);
/// How often a broken stream is continued, for servers that can do that.
const MAX_RESUMES: usize = 20;

pub(super) enum Link {
    Stdio(Stdio),
    Http(Arc<Http>),
}

impl Link {
    /// `headers` are only for HTTP.
    pub async fn request(
        &self,
        method: &str,
        params: Value,
        headers: &[(String, String)],
    ) -> Result<Value, Failure> {
        match self {
            Self::Stdio(stdio) => stdio.request(method, params).await,
            Self::Http(http) => http.request(method, params, headers).await,
        }
    }

    pub async fn notify(&self, method: &str) {
        match self {
            Self::Stdio(stdio) => stdio.peer.notify(method, Value::Null),
            Self::Http(http) => {
                let _ = http.post(&json!({"jsonrpc": "2.0", "method": method}), &[]).await;
            }
        }
    }

    pub fn is_closed(&self) -> bool {
        match self {
            Self::Stdio(stdio) => stdio.peer.is_closed(),
            Self::Http(_) => false,
        }
    }

    pub fn is_http(&self) -> bool {
        matches!(self, Self::Http(_))
    }

    /// Switches to one of the older versions of the protocol. HTTP servers get it as a header.
    pub fn use_old_version(&self, version: &str) {
        if let Self::Http(http) = self {
            lock(&http.state).old_version = Some(version.to_owned());
        }
    }

    pub async fn close(&self) {
        match self {
            Self::Stdio(stdio) => stdio.close().await,
            Self::Http(http) => http.close().await,
        }
    }
}

// Child process ----------------------------------------------------------------------------------

pub(super) struct Stdio {
    peer: Arc<Peer>,
    /// Dropping it stops the server.
    tree: Mutex<Option<Tree>>,
    /// The end of what the server wrote to stderr.
    stderr: Arc<Mutex<Vec<u8>>>,
}

impl Stdio {
    pub fn spawn(
        config: &ServerConfig,
        cwd: &Path,
        handler: Arc<dyn Handler>,
    ) -> Result<Self, String> {
        let program = config.command.as_deref().unwrap_or_default();
        let mut command = proc::program(program);
        command
            .args(&config.args)
            .env("CLAUDE_PROJECT_DIR", cwd)
            .envs(&config.env)
            .current_dir(cwd)
            .stdin(Pipe::piped())
            .stdout(Pipe::piped())
            .stderr(Pipe::piped());
        let mut tree =
            Tree::spawn(command).map_err(|error| format!("cannot start {program}: {error}"))?;
        let stdin = tree.child().stdin().take().expect("piped");
        let stdout = tree.child().stdout().take().expect("piped");
        let mut errors = tree.child().stderr().take().expect("piped");
        let stderr = Arc::new(Mutex::new(Vec::new()));
        let kept = stderr.clone();
        tokio::spawn(async move {
            let mut chunk = [0; 4096];
            while let Ok(read @ 1..) = errors.read(&mut chunk).await {
                let mut kept = lock(&kept);
                kept.extend_from_slice(&chunk[..read]);
                let extra = kept.len().saturating_sub(4096);
                kept.drain(..extra);
            }
        });
        let peer = Peer::start(stdout, stdin, CANCELLED, |_| handler);
        Ok(Self { peer, tree: Mutex::new(Some(tree)), stderr })
    }

    async fn request(&self, method: &str, params: Value) -> Result<Value, Failure> {
        match self.peer.call(method, params).await {
            Err(error) if error.is_closed() => {
                // What it had to say about its end can arrive a moment later.
                tokio::time::sleep(Duration::from_millis(50)).await;
                let stderr = String::from_utf8_lossy(&lock(&self.stderr)).into_owned();
                let last = stderr.lines().rfind(|line| !line.trim().is_empty());
                let why = last.map(|line| format!(": {}", first_line(line, 300)));
                Err(Failure::Lost(format!("the server ended{}", why.unwrap_or_default())))
            }
            result => result.map_err(Failure::Rpc),
        }
    }

    async fn close(&self) {
        self.peer.close();
        let tree = lock(&self.tree).take();
        if let Some(mut tree) = tree {
            let _ = tokio::time::timeout(GOODBYE, tree.wait()).await;
        }
    }
}

// HTTP -------------------------------------------------------------------------------------------

pub(super) struct Http {
    client: Client,
    url: Url,
    headers: HeaderMap,
    handler: Arc<dyn Handler>,
    next: AtomicU64,
    state: Mutex<HttpState>,
}

#[derive(Default)]
struct HttpState {
    /// Older servers keep state between requests under this id.
    session: Option<String>,
    /// Set once the server turned out to speak an older version.
    old_version: Option<String>,
}

/// Tells an older server that nobody waits for a request any more. Newer ones notice the closed
/// connection.
struct Waiting {
    http: Arc<Http>,
    id: u64,
    done: bool,
}

impl Drop for Waiting {
    fn drop(&mut self) {
        if self.done || lock(&self.http.state).old_version.is_none() {
            return;
        }
        let (http, id) = (self.http.clone(), self.id);
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            runtime.spawn(async move {
                let message =
                    json!({"jsonrpc": "2.0", "method": CANCELLED, "params": {"requestId": id}});
                let _ = http.post(&message, &[]).await;
            });
        }
    }
}

impl Http {
    pub fn new(config: &ServerConfig, handler: Arc<dyn Handler>) -> Result<Arc<Self>, String> {
        let address = config.url.as_deref().unwrap_or_default();
        let url = Url::parse(address).map_err(|error| format!("\"{address}\": {error}"))?;
        if !matches!(url.scheme(), "http" | "https") {
            return Err(format!("\"{address}\" is not an http or https address"));
        }
        let mut headers = HeaderMap::new();
        for (name, value) in &config.headers {
            let name: HeaderName =
                name.parse().map_err(|_| format!("\"{name}\" is not a header name"))?;
            let mut value: HeaderValue =
                value.parse().map_err(|_| format!("the value of {name} is not valid"))?;
            value.set_sensitive(true);
            headers.insert(name, value);
        }
        let client = Client::builder()
            .user_agent(concat!("vh/", env!("CARGO_PKG_VERSION")))
            .connect_timeout(Duration::from_secs(20))
            // The headers can hold a key, which must not go to another host.
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|error| error.to_string())?;
        Ok(Arc::new(Self {
            client,
            url,
            headers,
            handler,
            next: AtomicU64::new(1),
            state: Mutex::default(),
        }))
    }

    async fn request(
        self: &Arc<Self>,
        method: &str,
        params: Value,
        headers: &[(String, String)],
    ) -> Result<Value, Failure> {
        let id = self.next.fetch_add(1, Ordering::Relaxed);
        let mut waiting = Waiting { http: self.clone(), id, done: false };
        let had_session = lock(&self.state).session.is_some() && method != "initialize";
        if method == "initialize" {
            lock(&self.state).session = None;
        }
        let message = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
        let result = async {
            let response = self.post(&message, headers).await?;
            if had_session && response.status().as_u16() == 404 {
                return Err(Failure::SessionGone);
            }
            if let Some(session) = response.headers().get(SESSION).and_then(|id| id.to_str().ok()) {
                lock(&self.state).session = Some(session.to_owned());
            }
            self.read(response, id).await
        };
        let result = result.await;
        waiting.done = true;
        result
    }

    async fn post(
        &self,
        message: &Value,
        headers: &[(String, String)],
    ) -> Result<Response, Failure> {
        let mut request = self
            .client
            .post(self.url.clone())
            .header(CONTENT_TYPE, "application/json")
            .header(ACCEPT, "application/json, text/event-stream");
        let (session, old_version) = {
            let state = lock(&self.state);
            (state.session.clone(), state.old_version.clone())
        };
        let method = message["method"].as_str().unwrap_or_default();
        match old_version {
            Some(version) => {
                request = request.header(VERSION, version);
                if let Some(session) = session {
                    request = request.header(SESSION, session);
                }
            }
            // The handshake of the older versions has no such headers.
            None if method == "initialize" => {}
            None => {
                request = request.header(VERSION, MODERN).header("mcp-method", method);
                if let Some(name) = message["params"]["name"].as_str() {
                    request = request.header("mcp-name", header_value(name));
                }
                for (name, value) in headers {
                    request = request.header(name, header_value(value));
                }
            }
        }
        request
            .headers(self.headers.clone())
            .body(message.to_string())
            .send()
            .await
            .map_err(|error| Failure::Lost(explain(&error)))
    }

    async fn read(self: &Arc<Self>, response: Response, id: u64) -> Result<Value, Failure> {
        let status = response.status();
        if !status.is_success() {
            let text = response.text().await.unwrap_or_default();
            let body: Value = serde_json::from_str(&text).unwrap_or_default();
            if body["error"]["code"].is_i64() {
                return Err(Failure::Rpc(RpcError::read(body["error"].clone())));
            }
            return Err(Failure::Http { status: status.as_u16(), text: first_line(&text, 200) });
        }
        let kind = response.headers().get(CONTENT_TYPE).and_then(|kind| kind.to_str().ok());
        if kind.is_some_and(|kind| kind.starts_with("text/event-stream")) {
            return self.read_events(response, id).await;
        }
        let text = response.text().await.map_err(|error| Failure::Lost(explain(&error)))?;
        self.take(&text, id).unwrap_or_else(|| {
            let text = first_line(&text, 100);
            Err(Failure::Lost(format!("the answer is not a JSON-RPC response: \"{text}\"")))
        })
    }

    async fn read_events(
        self: &Arc<Self>,
        mut response: Response,
        id: u64,
    ) -> Result<Value, Failure> {
        for _ in 0..MAX_RESUMES {
            let mut decoder = Decoder::default();
            let mut chunks = response.bytes_stream();
            while let Some(Ok(chunk)) = chunks.next().await {
                for data in decoder.push(&chunk) {
                    if let Some(result) = self.take(&data, id) {
                        return result;
                    }
                }
            }
            let (last_id, retry) = (decoder.last_id.clone(), decoder.retry);
            if let Some(result) = decoder.finish().and_then(|data| self.take(&data, id)) {
                return result;
            }
            // Servers of the older versions may close the connection and expect us to come back.
            let state = {
                let state = lock(&self.state);
                state.old_version.clone().zip(Some(state.session.clone()))
            };
            let (Some(last_id), Some((version, session))) = (last_id, state) else { break };
            tokio::time::sleep(Duration::from_millis(retry.unwrap_or(1000).min(60_000))).await;
            let mut request = self
                .client
                .get(self.url.clone())
                .header(ACCEPT, "text/event-stream")
                .header(VERSION, version)
                .header("last-event-id", last_id);
            if let Some(session) = session {
                request = request.header(SESSION, session);
            }
            response = match request.headers(self.headers.clone()).send().await {
                Ok(response) if response.status().is_success() => response,
                _ => break,
            };
        }
        Err(Failure::Lost("the connection broke before the answer arrived".into()))
    }

    /// Reads one or more messages. Returns the answer to request `id` if it is among them.
    fn take(self: &Arc<Self>, text: &str, id: u64) -> Option<Result<Value, Failure>> {
        let messages = match serde_json::from_str(text).ok()? {
            Value::Array(messages) => messages,
            message => vec![message],
        };
        let mut answer = None;
        for mut message in messages {
            if !message.is_object() {
                continue;
            }
            let theirs = message["id"].take();
            let params = message["params"].take();
            match message["method"].as_str().map(str::to_owned).as_deref() {
                Some(method) if theirs.is_null() => self.handler.notification(method, params),
                Some(method) => {
                    // Only servers of the older versions ask this way.
                    let work = self.handler.clone().request(method.to_owned(), params);
                    let http = self.clone();
                    tokio::spawn(async move {
                        let mut reply = json!({"jsonrpc": "2.0", "id": theirs});
                        match work.await {
                            Ok(result) => reply["result"] = result,
                            Err(error) => reply["error"] = json!(error),
                        }
                        let _ = http.post(&reply, &[]).await;
                    });
                }
                None if theirs == id || theirs.as_str() == Some(&id.to_string()) => {
                    answer = Some(match message.get("error") {
                        Some(error) if !error.is_null() => {
                            Err(Failure::Rpc(RpcError::read(error.clone())))
                        }
                        _ => Ok(message["result"].take()),
                    });
                }
                None => {}
            }
        }
        answer
    }

    /// Ends the session of an older server.
    async fn close(&self) {
        let session = lock(&self.state).session.take();
        if let Some(session) = session {
            let request = self.client.delete(self.url.clone()).header(SESSION, session);
            let request = request.headers(self.headers.clone()).timeout(GOODBYE);
            let _ = request.send().await;
        }
    }
}

/// The innermost cause, which is the part that helps.
fn explain(error: &reqwest::Error) -> String {
    let mut cause: &dyn std::error::Error = error;
    while let Some(next) = cause.source() {
        cause = next;
    }
    cause.to_string()
}

/// Encodes a value that a header cannot hold as it is.
fn header_value(text: &str) -> String {
    let plain = text.bytes().all(|byte| byte == b'\t' || (b' '..=b'~').contains(&byte))
        && text.trim() == text
        && !(text.starts_with("=?base64?") && text.ends_with("?="));
    if plain { text.to_owned() } else { format!("=?base64?{}?=", STANDARD.encode(text)) }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn header_values_follow_the_examples_of_the_specification() {
        for (value, expected) in [
            ("us-west1", "us-west1"),
            ("Hello, 世界", "=?base64?SGVsbG8sIOS4lueVjA==?="),
            (" padded ", "=?base64?IHBhZGRlZCA=?="),
            ("line1\nline2", "=?base64?bGluZTEKbGluZTI=?="),
            ("=?base64?literal?=", "=?base64?PT9iYXNlNjQ/bGl0ZXJhbD89?="),
        ] {
            assert_eq!(header_value(value), expected);
        }
    }
}
