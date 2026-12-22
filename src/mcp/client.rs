//! One connection to a server, whichever version of the protocol it speaks.

use std::{
    collections::HashMap,
    future::Future,
    pin::pin,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};

use async_trait::async_trait;
use serde_json::{Map, Value, json};
use tokio::time::timeout;

use super::{
    Host, ServerConfig, Transport, forms,
    link::{Http, Link, Stdio},
};
use crate::{
    jsonrpc::{Answered, Handler, METHOD_NOT_FOUND, RpcError},
    paths,
    util::{ellipsize, format_duration, lock},
};

/// In this version every request stands on its own.
pub const MODERN: &str = "2026-07-28";
/// These begin with a handshake. The newest comes first.
const OLD: [&str; 4] = ["2025-11-25", "2025-06-18", "2025-03-26", "2024-11-05"];

/// Error codes that only servers of the modern version use.
const HEADER_MISMATCH: i64 = -32020;
const MISSING_CAPABILITY: i64 = -32021;
const UNSUPPORTED_VERSION: i64 = -32022;

/// How long a server may be silent before it is also greeted in the old way. Some old servers
/// ignore a request that they do not know.
const PROBE: Duration = Duration::from_secs(3);
/// How long a server may take to start and list its tools. `npx` may have to download it first.
const START: Duration = Duration::from_secs(60);
/// How long a tool may work without a sign of life.
const IDLE_PROCESS: Duration = Duration::from_secs(30 * 60);
const IDLE_HTTP: Duration = Duration::from_secs(5 * 60);
const MAX_PAGES: usize = 50;
/// How often a server may ask for more before it answers a call.
const MAX_ROUNDS: usize = 10;
const MAX_INSTRUCTIONS: usize = 4000;

/// Shows how far a tool has come.
pub type Progress = Arc<dyn Fn(String) + Send + Sync>;

/// Why a request got no result.
#[derive(Debug, Clone, PartialEq, thiserror::Error)]
pub enum Failure {
    #[error("{0}")]
    Rpc(RpcError),
    #[error("it answered HTTP {status}: {text}")]
    Http { status: u16, text: String },
    #[error("{0}")]
    Lost(String),
    #[error("the server has forgotten this session")]
    SessionGone,
    #[error("no answer within {}", format_duration(*.0))]
    Timeout(Duration),
}

#[derive(Debug, Clone, PartialEq)]
pub struct ToolInfo {
    pub name: String,
    pub description: String,
    pub schema: Value,
    /// The server says that the tool changes nothing. That is only a claim.
    pub read_only: bool,
    /// Arguments that an HTTP server wants to see as headers as well: name and path.
    headers: Vec<(String, Vec<String>)>,
}

impl ToolInfo {
    fn read(tool: &Value) -> Option<Self> {
        let text = |value: &Value| value.as_str().unwrap_or_default().trim().to_owned();
        let title = match text(&tool["title"]) {
            title if title.is_empty() => text(&tool["annotations"]["title"]),
            title => title,
        };
        let description = match (title.is_empty(), text(&tool["description"])) {
            (true, description) => description,
            (false, description) if description.is_empty() => title,
            (false, description) => format!("{title}: {description}"),
        };
        Some(Self {
            name: tool["name"].as_str().filter(|name| !name.is_empty())?.to_owned(),
            description,
            schema: match &tool["inputSchema"] {
                Value::Object(schema) => Value::Object(schema.clone()),
                _ => json!({"type": "object"}),
            },
            read_only: tool["annotations"]["readOnlyHint"] == true,
            headers: Vec::new(),
        })
    }
}

/// What a server said about itself.
struct Hello {
    version: String,
    is_old: bool,
    software: String,
    instructions: String,
}

struct ToolList {
    tools: Arc<Vec<ToolInfo>>,
    /// Ask again after this time.
    fresh_until: Option<Instant>,
    /// Tools that were left out because their definition is not valid.
    rejected: Vec<String>,
}

pub struct Client {
    link: Link,
    incoming: Arc<Incoming>,
    hello: Hello,
    list: Mutex<ToolList>,
    limit: Option<Duration>,
}

impl Client {
    pub async fn connect(
        name: &str,
        config: &ServerConfig,
        host: Arc<Host>,
    ) -> Result<Self, String> {
        let config = config.expanded()?;
        let transport = config.transport()?;
        let incoming = Arc::new(Incoming::new(name, host));
        let connecting = async {
            let (link, hello) = match transport {
                Transport::Http => {
                    let link = Link::Http(Http::new(&config, incoming.clone())?);
                    let hello = negotiate(&link, &incoming).await;
                    (link, hello)
                }
                Transport::Stdio => {
                    let spawn = || Stdio::spawn(&config, &incoming.host.cwd, incoming.clone());
                    let link = Link::Stdio(spawn()?);
                    match negotiate(&link, &incoming).await {
                        // Some old servers end when they get a request before the handshake.
                        Err(Failure::Lost(_)) => {
                            let link = Link::Stdio(spawn()?);
                            let hello = initialize(&link, &incoming).await;
                            (link, hello)
                        }
                        hello => (link, hello),
                    }
                }
            };
            let client = Self {
                link,
                hello: hello.map_err(|failure| explain(&failure))?,
                incoming: incoming.clone(),
                list: Mutex::new(ToolList {
                    tools: Arc::default(),
                    fresh_until: None,
                    rejected: Vec::new(),
                }),
                limit: config.timeout.map(Duration::from_millis),
            };
            client.refresh().await.map_err(|failure| explain(&failure))?;
            Ok(client)
        };
        timeout(START, connecting).await.unwrap_or_else(|_| Err(explain(&Failure::Timeout(START))))
    }

    /// The tools, without waiting for the server.
    pub fn known_tools(&self) -> Arc<Vec<ToolInfo>> {
        lock(&self.list).tools.clone()
    }

    /// The tools as they are now.
    pub async fn tools(&self) -> Arc<Vec<ToolInfo>> {
        let changed = self.incoming.changed.swap(false, Ordering::Relaxed);
        let old = lock(&self.list).fresh_until.is_some_and(|until| until < Instant::now());
        if changed || old {
            // If it fails, the list from before still helps.
            let _ = timeout(START, self.refresh()).await;
        }
        self.known_tools()
    }

    pub async fn find(&self, name: &str) -> Option<ToolInfo> {
        let find = || self.known_tools().iter().find(|tool| tool.name == name).cloned();
        if let Some(tool) = find() {
            return Some(tool);
        }
        let _ = timeout(START, self.refresh()).await;
        find()
    }

    pub fn rejected_tools(&self) -> Vec<String> {
        lock(&self.list).rejected.clone()
    }

    pub fn instructions(&self) -> &str {
        &self.hello.instructions
    }

    /// The server's software and the version of the protocol.
    pub fn about(&self) -> String {
        let version = &self.hello.version;
        if self.hello.software.is_empty() {
            format!("MCP {version}")
        } else {
            format!("{}, MCP {version}", self.hello.software)
        }
    }

    pub fn is_closed(&self) -> bool {
        self.link.is_closed()
    }

    pub async fn close(&self) {
        self.link.close().await;
    }

    async fn refresh(&self) -> Result<(), Failure> {
        let mut tools: Vec<ToolInfo> = Vec::new();
        let mut rejected = Vec::new();
        let mut cursor = Value::Null;
        let mut fresh_for = None;
        for _ in 0..MAX_PAGES {
            let params = if cursor.is_null() { json!({}) } else { json!({"cursor": cursor}) };
            let mut page = match self.request("tools/list", params, &[], None).await {
                // It offers something else, such as prompts.
                Err(Failure::Rpc(error)) if error.code == METHOD_NOT_FOUND => break,
                page => page?,
            };
            for tool in page["tools"].as_array().into_iter().flatten() {
                let Some(mut info) = ToolInfo::read(tool) else { continue };
                if tools.iter().any(|other| other.name == info.name) {
                    continue;
                }
                if self.link.is_http() && !self.hello.is_old {
                    match header_params(&info.schema) {
                        Ok(headers) => info.headers = headers,
                        Err(problem) => {
                            rejected.push(format!("{}: {problem}", info.name));
                            continue;
                        }
                    }
                }
                tools.push(info);
            }
            fresh_for = fresh_for.or(page["ttlMs"].as_u64());
            cursor = page["nextCursor"].take();
            if !cursor.is_string() {
                break;
            }
        }
        // An old server says when its tools change. A modern one gives the list a lifetime.
        let fresh_until = (!self.hello.is_old).then(|| {
            Instant::now()
                + Duration::from_millis(fresh_for.unwrap_or(300_000).clamp(30_000, 86_400_000))
        });
        *lock(&self.list) = ToolList { tools: Arc::new(tools), fresh_until, rejected };
        Ok(())
    }

    /// Calls a tool. If the server needs to know more first, the user is asked.
    pub async fn call(
        &self,
        tool: &ToolInfo,
        arguments: &Value,
        progress: Progress,
    ) -> Result<Value, Failure> {
        let headers: Vec<(String, String)> = tool
            .headers
            .iter()
            .filter_map(|(name, path)| {
                let value = path.iter().try_fold(arguments, |value, key| value.get(key))?;
                let value = match value {
                    Value::String(text) => text.clone(),
                    Value::Number(_) | Value::Bool(_) => value.to_string(),
                    _ => return None,
                };
                Some((format!("mcp-param-{name}"), value))
            })
            .collect();
        let started = Instant::now();
        let mut rounds = 0;
        let mut more = Map::new();
        loop {
            let mut params = json!({"name": tool.name, "arguments": arguments});
            for (key, value) in std::mem::take(&mut more) {
                params[key] = value;
            }
            let work = self.request("tools/call", params, &headers, Some(progress.clone()));
            let mut result = self.patiently(work).await?;
            if result["resultType"] != "input_required" {
                return Ok(result);
            }
            if let Some(state) = result.get("requestState").filter(|state| !state.is_null()) {
                more.insert("requestState".into(), state.clone());
            }
            let Value::Object(requests) = result["inputRequests"].take() else {
                // It only wants us to come back.
                let limit = self.idle_limit();
                if more.is_empty() || started.elapsed() > limit {
                    return Err(Failure::Timeout(limit));
                }
                tokio::time::sleep(Duration::from_secs(1)).await;
                continue;
            };
            rounds += 1;
            if rounds > MAX_ROUNDS {
                return Err(Failure::Lost("the server keeps asking for more input".into()));
            }
            let mut answers = Map::new();
            for (key, mut request) in requests {
                let method = request["method"].as_str().unwrap_or_default().to_owned();
                let answer = self.incoming.answer(&method, request["params"].take()).await;
                answers.insert(key, answer.map_err(Failure::Rpc)?);
            }
            more.insert("inputResponses".into(), Value::Object(answers));
        }
    }

    fn idle_limit(&self) -> Duration {
        self.limit.unwrap_or(if self.link.is_http() { IDLE_HTTP } else { IDLE_PROCESS })
    }

    /// Waits as long as the server shows signs of life. A limit from the settings holds in any
    /// case, except while the user is being asked something.
    async fn patiently(
        &self,
        work: impl Future<Output = Result<Value, Failure>>,
    ) -> Result<Value, Failure> {
        let mut work = pin!(work);
        let limit = self.idle_limit();
        let mut signs = self.incoming.signs.load(Ordering::Relaxed);
        loop {
            if let Ok(result) = timeout(limit, &mut work).await {
                return result;
            }
            let before = std::mem::replace(&mut signs, self.incoming.signs.load(Ordering::Relaxed));
            let asking = self.incoming.asking.load(Ordering::Relaxed) > 0;
            if !asking && (self.limit.is_some() || signs == before) {
                return Err(Failure::Timeout(limit));
            }
        }
    }

    async fn request(
        &self,
        method: &str,
        mut params: Value,
        headers: &[(String, String)],
        progress: Option<Progress>,
    ) -> Result<Value, Failure> {
        let _watching = progress.map(|progress| {
            let token = format!("vh-{}", self.incoming.next_token.fetch_add(1, Ordering::Relaxed));
            params["_meta"]["progressToken"] = token.clone().into();
            lock(&self.incoming.watchers).insert(token.clone(), progress);
            Watching { incoming: self.incoming.clone(), token }
        });
        if !self.hello.is_old {
            add_metadata(&mut params, &self.incoming.host);
        }
        match self.link.request(method, params.clone(), headers).await {
            Err(Failure::SessionGone) => {
                initialize(&self.link, &self.incoming).await?;
                self.link.request(method, params, headers).await
            }
            result => result,
        }
    }
}

/// What someone who set up the server has to know.
fn explain(failure: &Failure) -> String {
    match failure {
        Failure::Http { status: status @ (401 | 403), .. } => format!(
            "it wants a sign-in (HTTP {status}). Put a token into the headers of this server, for example \"Authorization\": \"Bearer ${{MY_TOKEN}}\""
        ),
        Failure::Http { status: 404 | 405, .. } => {
            format!("{failure}. Is the address right? It often ends in /mcp")
        }
        _ => failure.to_string(),
    }
}

fn can_ask(host: &Host) -> Value {
    if host.frontend.can_ask() {
        json!({"elicitation": {"form": {}, "url": {}}})
    } else {
        json!({})
    }
}

fn software() -> Value {
    json!({"name": "vocs-harness", "title": "vh", "version": env!("CARGO_PKG_VERSION")})
}

/// Adds what the modern version wants to know with every request.
fn add_metadata(params: &mut Value, host: &Host) {
    let meta = &mut params["_meta"];
    meta["io.modelcontextprotocol/protocolVersion"] = MODERN.into();
    meta["io.modelcontextprotocol/clientInfo"] = software();
    meta["io.modelcontextprotocol/clientCapabilities"] = can_ask(host);
}

fn software_name(info: &Value) -> String {
    let name = info["title"].as_str().or(info["name"].as_str()).unwrap_or_default();
    let version = info["version"].as_str().unwrap_or_default();
    ellipsize(format!("{name} {version}").trim(), 100)
}

/// Finds out which version the server speaks.
async fn negotiate(link: &Link, incoming: &Arc<Incoming>) -> Result<Hello, Failure> {
    let mut params = json!({});
    add_metadata(&mut params, &incoming.host);
    let mut probe = pin!(link.request("server/discover", params, &[]));
    if let Ok(answer) = timeout(PROBE, &mut probe).await {
        return match read_discovery(answer) {
            Some(hello) => hello,
            None => initialize(link, incoming).await,
        };
    }
    // It starts slowly, or it is old and ignores the question. Now it gets both greetings.
    let mut handshake = pin!(initialize(link, incoming));
    let discovered = tokio::select! {
        answer = &mut probe => read_discovery(answer),
        hello = &mut handshake => {
            let Err(failure) = hello else { return hello };
            // Perhaps it only speaks the modern version, and is about to say so.
            let answer = timeout(PROBE, &mut probe).await.ok();
            return answer.and_then(read_discovery).unwrap_or(Err(failure));
        }
    };
    match discovered {
        // A process that accepts the handshake speaks the old version from then on, whatever it
        // said before.
        Some(Ok(modern)) if !link.is_http() => match timeout(PROBE, handshake).await {
            Ok(Ok(old)) => Ok(old),
            _ => Ok(modern),
        },
        Some(hello) => hello,
        None => handshake.await,
    }
}

/// Reads the answer to `server/discover`. Returns `None` if the server is an old one.
fn read_discovery(answer: Result<Value, Failure>) -> Option<Result<Hello, Failure>> {
    let choose = |versions: &Value| -> Option<Result<(), Failure>> {
        let versions: Vec<&str> =
            versions.as_array().into_iter().flatten().filter_map(Value::as_str).collect();
        if versions.contains(&MODERN) {
            return Some(Ok(()));
        }
        // It may be able to speak an old version instead.
        if versions.iter().any(|version| OLD.contains(version)) {
            return None;
        }
        Some(Err(Failure::Lost(format!(
            "it speaks other versions of the protocol: {}",
            versions.join(", ")
        ))))
    };
    match answer {
        Ok(result) if result["supportedVersions"].is_array() => {
            choose(&result["supportedVersions"]).map(|chosen| {
                chosen.map(|()| Hello {
                    version: MODERN.into(),
                    is_old: false,
                    software: software_name(&result["_meta"]["io.modelcontextprotocol/serverInfo"]),
                    instructions: read_instructions(&result),
                })
            })
        }
        Err(Failure::Rpc(error)) if error.code == UNSUPPORTED_VERSION => {
            let versions = error.data.as_ref().map(|data| data["supported"].clone());
            match choose(&versions.unwrap_or_default()) {
                // It just refused that version.
                Some(Ok(())) => Some(Err(Failure::Rpc(error))),
                Some(Err(failure)) => Some(Err(failure)),
                None => None,
            }
        }
        Err(Failure::Rpc(error)) if matches!(error.code, HEADER_MISMATCH | MISSING_CAPABILITY) => {
            Some(Err(Failure::Rpc(error)))
        }
        Err(failure @ (Failure::Lost(_) | Failure::Http { status: 401 | 403, .. })) => {
            Some(Err(failure))
        }
        _ => None,
    }
}

fn read_instructions(result: &Value) -> String {
    ellipsize(result["instructions"].as_str().unwrap_or_default().trim(), MAX_INSTRUCTIONS)
}

/// Greets a server in the way of the older versions.
async fn initialize(link: &Link, incoming: &Arc<Incoming>) -> Result<Hello, Failure> {
    let mut capabilities = can_ask(&incoming.host);
    capabilities["roots"] = json!({});
    let params = json!({
        "protocolVersion": OLD[0],
        "capabilities": capabilities,
        "clientInfo": software(),
    });
    let result = link.request("initialize", params, &[]).await?;
    let version = result["protocolVersion"].as_str().unwrap_or_default();
    if !OLD.contains(&version) {
        return Err(Failure::Lost(format!(
            "it speaks another version of the protocol: \"{version}\""
        )));
    }
    link.use_old_version(version);
    link.notify("notifications/initialized").await;
    Ok(Hello {
        version: version.to_owned(),
        is_old: true,
        software: software_name(&result["serverInfo"]),
        instructions: read_instructions(&result),
    })
}

/// Finds the arguments that are also sent as headers. A definition that breaks the rules for them
/// must not be used.
fn header_params(schema: &Value) -> Result<Vec<(String, Vec<String>)>, String> {
    const KEY: &str = "x-mcp-header";

    fn walk(
        schema: &Value,
        path: &mut Vec<String>,
        found: &mut Vec<(String, Vec<String>)>,
    ) -> Result<(), String> {
        for (name, property) in schema["properties"].as_object().into_iter().flatten() {
            path.push(name.clone());
            if let Some(header) = property.get(KEY) {
                let is_token = |text: &&str| {
                    let token =
                        |c: char| c.is_ascii_alphanumeric() || "!#$%&'*+-.^_`|~".contains(c);
                    !text.is_empty() && text.chars().all(token)
                };
                let header = header.as_str().filter(is_token);
                let header = header.ok_or(format!("{name} has a header name that is not valid"))?;
                if !matches!(property["type"].as_str(), Some("string" | "integer" | "boolean")) {
                    return Err(format!("{name} cannot be a header, because of its type"));
                }
                if found.iter().any(|(other, _)| other.eq_ignore_ascii_case(header)) {
                    return Err(format!("two arguments use the header {header}"));
                }
                found.push((header.to_owned(), path.clone()));
            }
            walk(property, path, found)?;
            path.pop();
        }
        Ok(())
    }

    fn count(value: &Value) -> usize {
        match value {
            Value::Object(object) => {
                usize::from(object.get(KEY).is_some_and(|header| !header.is_object()))
                    + object.values().map(count).sum::<usize>()
            }
            Value::Array(items) => items.iter().map(count).sum(),
            _ => 0,
        }
    }

    let mut found = Vec::new();
    walk(schema, &mut Vec::new(), &mut found)?;
    if count(schema) > found.len() {
        return Err("a header is set where it is not allowed".into());
    }
    Ok(found)
}

/// Receives what a server sends on its own.
pub(super) struct Incoming {
    server: String,
    host: Arc<Host>,
    watchers: Mutex<HashMap<String, Progress>>,
    next_token: AtomicU64,
    /// The server said that its tools are no longer the same.
    changed: AtomicBool,
    /// Grows with everything that arrives.
    signs: AtomicU64,
    /// How many questions the user has not answered yet.
    asking: AtomicUsize,
}

/// Shows progress until it is dropped.
struct Watching {
    incoming: Arc<Incoming>,
    token: String,
}

impl Drop for Watching {
    fn drop(&mut self) {
        lock(&self.incoming.watchers).remove(&self.token);
    }
}

struct Asking<'a>(&'a AtomicUsize);

impl Drop for Asking<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Relaxed);
    }
}

impl Incoming {
    fn new(server: &str, host: Arc<Host>) -> Self {
        Self {
            server: server.to_owned(),
            host,
            watchers: Mutex::default(),
            next_token: AtomicU64::new(1),
            changed: AtomicBool::new(false),
            signs: AtomicU64::new(0),
            asking: AtomicUsize::new(0),
        }
    }

    /// Answers what a server wants to know.
    async fn answer(&self, method: &str, params: Value) -> Result<Value, RpcError> {
        self.signs.fetch_add(1, Ordering::Relaxed);
        match method {
            "ping" => Ok(json!({})),
            "roots/list" => {
                let cwd = &self.host.cwd;
                let name = cwd.file_name().map(|name| name.to_string_lossy());
                Ok(json!({"roots": [{"uri": paths::to_uri(cwd), "name": name}]}))
            }
            "elicitation/create" if self.host.frontend.can_ask() => {
                self.asking.fetch_add(1, Ordering::Relaxed);
                let _asking = Asking(&self.asking);
                Ok(forms::ask(&self.server, &params, &*self.host.frontend).await)
            }
            _ => Err(RpcError::unknown_method(method)),
        }
    }
}

#[async_trait]
impl Handler for Incoming {
    async fn request(
        self: Arc<Self>,
        method: String,
        params: Value,
        _: Answered,
    ) -> Result<Value, RpcError> {
        self.answer(&method, params).await
    }

    fn notification(&self, method: &str, params: Value) {
        self.signs.fetch_add(1, Ordering::Relaxed);
        match method {
            "notifications/progress" => {
                let token = params["progressToken"].as_str().unwrap_or_default();
                let watcher = lock(&self.watchers).get(token).cloned();
                if let Some(watcher) = watcher {
                    watcher(describe_progress(&params));
                }
            }
            "notifications/tools/list_changed" => self.changed.store(true, Ordering::Relaxed),
            _ => {}
        }
    }
}

fn describe_progress(params: &Value) -> String {
    let message = params["message"].as_str().unwrap_or_default();
    let count = match (params["progress"].as_f64(), params["total"].as_f64()) {
        (Some(done), Some(total)) => format!("{done}/{total}"),
        (Some(done), None) => done.to_string(),
        _ => String::new(),
    };
    match (message.is_empty(), count.is_empty()) {
        (true, _) => count,
        (false, true) => message.to_owned(),
        (false, false) => format!("{message} ({count})"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn header_arguments_have_to_follow_the_rules() {
        let schema = json!({"properties": {
            "region": {"type": "string", "x-mcp-header": "Region"},
            "at": {"properties": {"zone": {"type": "integer", "x-mcp-header": "Zone"}}},
        }});
        let found = header_params(&schema).unwrap();
        assert_eq!(found[0], ("Region".into(), vec!["region".into()]));
        assert_eq!(found[1], ("Zone".into(), vec!["at".into(), "zone".into()]));
        for bad in [
            json!({"properties": {"a": {"type": "string", "x-mcp-header": "A b"}}}),
            json!({"properties": {"a": {"type": "string", "x-mcp-header": ""}}}),
            json!({"properties": {"a": {"type": "number", "x-mcp-header": "A"}}}),
            json!({"properties": {
                "a": {"type": "string", "x-mcp-header": "A"},
                "b": {"type": "string", "x-mcp-header": "a"},
            }}),
            json!({"properties": {"a": {"type": "array", "items": {"type": "string", "x-mcp-header": "A"}}}}),
        ] {
            assert!(header_params(&bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn the_first_answer_tells_old_servers_from_modern_ones() {
        let rpc = |code: i64, data: Value| {
            Err(Failure::Rpc(RpcError { code, message: "x".into(), data: Some(data) }))
        };
        let modern = read_discovery(Ok(json!({"supportedVersions": [MODERN, "2025-11-25"]})));
        assert!(!modern.unwrap().unwrap().is_old);
        // It says itself that only the old way works.
        assert!(read_discovery(Ok(json!({"supportedVersions": ["2025-11-25"]}))).is_none());
        let old = json!({"supported": ["2025-06-18"]});
        assert!(read_discovery(rpc(UNSUPPORTED_VERSION, old)).is_none());
        let newer = json!({"supported": ["2030-01-01"]});
        let failure = read_discovery(rpc(UNSUPPORTED_VERSION, newer)).unwrap().err().unwrap();
        assert!(failure.to_string().contains("2030-01-01"));
        for old in [
            rpc(METHOD_NOT_FOUND, Value::Null),
            rpc(-32602, Value::Null),
            Ok(json!({})),
            Err(Failure::Http { status: 400, text: String::new() }),
        ] {
            assert!(read_discovery(old).is_none());
        }
        let denied = Err(Failure::Http { status: 401, text: String::new() });
        assert!(read_discovery(denied).unwrap().is_err());
    }

    #[test]
    fn progress_is_described_in_one_line() {
        let show = |params| describe_progress(&params);
        assert_eq!(
            show(json!({"progress": 3, "total": 10, "message": "Copying"})),
            "Copying (3/10)"
        );
        assert_eq!(show(json!({"progress": 0.5})), "0.5");
        assert_eq!(show(json!({"message": "Working"})), "Working");
    }
}
