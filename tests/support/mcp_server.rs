//! An MCP server for the tests. It speaks the modern version of the protocol or an old one, over
//! stdio or HTTP, and is as strict as the specification allows.

use std::{
    collections::HashMap,
    io::{BufRead, Write},
    sync::{Arc, Mutex},
    time::Duration,
};

use serde_json::{Value, json};
use tokio::{
    io::AsyncWriteExt,
    net::{TcpListener, TcpStream},
    sync::oneshot,
};

use super::mock_api::read_request;

const MODERN: &str = "2026-07-28";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Era {
    Modern,
    Old,
    /// Old, and says nothing when it does not know a method.
    Silent,
    /// Old, and ends when something comes before the handshake.
    Touchy,
    /// Speaks both versions, but only the old one after a handshake. It starts so slowly that a
    /// client has time to try everything first.
    SlowBoth,
}

impl Era {
    pub fn name(self) -> &'static str {
        match self {
            Self::Modern => "modern",
            Self::Old => "old",
            Self::Silent => "silent",
            Self::Touchy => "touchy",
            Self::SlowBoth => "slow-both",
        }
    }
}

fn tools(page: usize) -> Value {
    let one = json!([
        {
            "name": "add",
            "title": "Calculator",
            "description": "Adds two numbers",
            "inputSchema": {
                "type": "object",
                "properties": {"a": {"type": "integer"}, "b": {"type": "integer"}},
                "required": ["a", "b"],
            },
            "annotations": {"readOnlyHint": true},
        },
        {
            "name": "store_note",
            "description": "Keeps a note for later",
            "inputSchema": {"type": "object", "properties": {"text": {"type": "string"}}},
        },
        {"name": "ask_name", "description": "Asks who is there", "inputSchema": {"type": "object"}},
        {"name": "slow", "description": "Takes a while", "inputSchema": {"type": "object"}},
    ]);
    let two = json!([
        {"name": "forever", "description": "Never ends", "inputSchema": {"type": "object"}},
        {"name": "crash", "description": "Ends the server", "inputSchema": {"type": "object"}},
        {"name": "picture", "description": "Shows a dot", "inputSchema": {"type": "object"}},
        {"name": "fail", "description": "Does not work", "inputSchema": {"type": "object"}},
        {"name": "fail_with_picture", "description": "Shows why", "inputSchema": {"type": "object"}},
        {
            "name": "where",
            "description": "Says which region it got",
            "inputSchema": {
                "type": "object",
                "properties": {"region": {"type": "string", "x-mcp-header": "Region"}},
            },
        },
        {
            "name": "broken",
            "description": "Its header is not allowed",
            "inputSchema": {
                "type": "object",
                "properties": {"x": {"type": "number", "x-mcp-header": "X"}},
            },
        },
    ]);
    if page == 0 { one } else { two }
}

/// A red dot.
const PNG: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8DwHwAFBQIAX8jx0gAAAABJRU5ErkJggg==";

const NAME_FORM: &str = "What is your name?";

fn name_form() -> Value {
    json!({
        "mode": "form",
        "message": NAME_FORM,
        "requestedSchema": {
            "type": "object",
            "properties": {"name": {"type": "string"}},
            "required": ["name"],
        },
    })
}

fn say(text: impl Into<String>) -> Value {
    json!({"content": [{"type": "text", "text": text.into()}]})
}

fn greet(answer: &Value) -> Value {
    match answer["action"].as_str() {
        Some("accept") => say(format!("Hello {}", answer["content"]["name"].as_str().unwrap())),
        other => say(format!("Nobody there: {other:?}")),
    }
}

/// What has to happen for a request.
enum Step {
    Result(Value),
    Error(i64, String),
    /// Progress first, then this.
    Slowly(Value),
    /// An old server asks the client in between.
    Ask,
    Never,
    Nothing,
    Crash,
}

fn handle(era: Era, greeted: &mut bool, message: &Value) -> Step {
    let (method, params) = (message["method"].as_str().unwrap_or(""), &message["params"]);
    let modern = era == Era::Modern || era == Era::SlowBoth && !*greeted && method != "initialize";
    let meta = &params["_meta"];
    let is_marked = meta["io.modelcontextprotocol/protocolVersion"] == MODERN
        && meta["io.modelcontextprotocol/clientCapabilities"].is_object();
    if modern {
        if message.get("id").is_some() && !is_marked {
            return Step::Error(-32602, "the request has no metadata".into());
        }
    } else if *greeted && is_marked {
        return Step::Error(-32602, "this connection speaks an older version".into());
    } else if !*greeted && method != "initialize" {
        return match era {
            Era::Silent => Step::Nothing,
            Era::Touchy => Step::Crash,
            _ => Step::Error(-32600, "Server not initialized".into()),
        };
    }
    let text = |name: &str| params["arguments"][name].as_str().unwrap_or("").to_owned();
    match method {
        "server/discover" if modern => Step::Result(json!({
            "resultType": "complete",
            "supportedVersions": [MODERN],
            "capabilities": {"tools": {}},
            "instructions": "Use add for sums.",
            "_meta": {"io.modelcontextprotocol/serverInfo": {"name": "fake", "version": "1.2"}},
        })),
        "initialize" if !modern => {
            *greeted = true;
            Step::Result(json!({
                "protocolVersion": "2025-06-18",
                "capabilities": {"tools": {}},
                "serverInfo": {"name": "fake", "version": "0.9"},
                "instructions": "Use add for sums.",
            }))
        }
        "tools/list" => {
            let second = params["cursor"] == "two";
            let mut page = json!({"resultType": "complete", "tools": tools(usize::from(second))});
            if !second {
                page["nextCursor"] = "two".into();
            }
            Step::Result(page)
        }
        "tools/call" => match params["name"].as_str().unwrap_or("") {
            "add" => match (params["arguments"]["a"].as_i64(), params["arguments"]["b"].as_i64()) {
                (Some(a), Some(b)) => Step::Result(say((a + b).to_string())),
                _ => Step::Error(-32602, "a and b have to be numbers".into()),
            },
            "store_note" => Step::Result(say(format!("Noted: {}", text("text")))),
            "slow" => Step::Slowly(say("finally")),
            "ask_name" if modern => match &params["inputResponses"]["who"] {
                Value::Null if params.get("requestState").is_none() => Step::Result(json!({
                    "resultType": "input_required",
                    "inputRequests": {"who": {"method": "elicitation/create", "params": name_form()}},
                    "requestState": "opaque",
                })),
                answer if params["requestState"] == "opaque" => Step::Result(greet(answer)),
                _ => Step::Error(-32602, "the state was lost".into()),
            },
            "ask_name" => Step::Ask,
            "forever" => Step::Never,
            "crash" => Step::Crash,
            "picture" => Step::Result(json!({"content": [
                {"type": "text", "text": "a dot"},
                {"type": "image", "data": PNG, "mimeType": "image/png"},
            ]})),
            "fail" => Step::Result(json!({
                "content": [{"type": "text", "text": "The disk is full"}], "isError": true,
            })),
            "fail_with_picture" => Step::Result(json!({
                "content": [{"type": "image", "data": PNG, "mimeType": "image/png"}],
                "isError": true,
            })),
            "where" => Step::Result(say(text("region"))),
            other => Step::Error(-32602, format!("Unknown tool: {other}")),
        },
        _ if message.get("id").is_none() => Step::Nothing,
        other => Step::Error(-32601, format!("Method not found: {other}")),
    }
}

fn result(id: &Value, result: Value) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "result": result})
}

fn error(id: &Value, code: i64, message: &str) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message}})
}

fn progress(message: &Value, step: u32) -> Value {
    let token = &message["params"]["_meta"]["progressToken"];
    json!({
        "jsonrpc": "2.0",
        "method": "notifications/progress",
        "params": {"progressToken": token, "progress": step, "total": 2, "message": "Working"},
    })
}

/// Settings that start this test program again as a server. The test file needs a test called
/// `fake_mcp_server` that calls [`run_if_asked`].
pub fn stdio_settings(era: Era) -> Value {
    json!({
        "command": std::env::current_exe().unwrap(),
        "args": ["--exact", "fake_mcp_server", "--nocapture"],
        "env": {"VH_TEST_MCP": era.name()},
    })
}

/// Becomes a server on stdin and stdout if the environment says so.
pub fn run_if_asked() {
    let Ok(era) = std::env::var("VH_TEST_MCP") else { return };
    let eras = [Era::Modern, Era::Old, Era::Silent, Era::Touchy, Era::SlowBoth];
    let era = eras.into_iter().find(|other| other.name() == era).unwrap();
    if era == Era::SlowBoth {
        std::thread::sleep(Duration::from_millis(3500));
    }
    let send = |message: Value| {
        let mut out = std::io::stdout().lock();
        writeln!(out, "{message}").unwrap();
        out.flush().unwrap();
    };
    // The test runner already printed something, as real servers sometimes do.
    println!();
    let mut greeted = false;
    let mut lines = std::io::stdin().lock().lines();
    while let Some(Ok(line)) = lines.next() {
        let message: Value = serde_json::from_str(&line).unwrap();
        if let Ok(log) = std::env::var("VH_TEST_MCP_LOG") {
            let mut log = std::fs::File::options().create(true).append(true).open(log).unwrap();
            writeln!(log, "{message}").unwrap();
        }
        let id = &message["id"];
        match handle(era, &mut greeted, &message) {
            Step::Result(value) => send(result(id, value)),
            Step::Error(code, text) => send(error(id, code, &text)),
            Step::Slowly(value) => {
                for step in 1..=2 {
                    send(progress(&message, step));
                    std::thread::sleep(Duration::from_millis(20));
                }
                send(result(id, value));
            }
            Step::Ask => {
                send(json!({
                    "jsonrpc": "2.0", "id": "question", "method": "elicitation/create",
                    "params": name_form(),
                }));
                let answer: Value = serde_json::from_str(&lines.next().unwrap().unwrap()).unwrap();
                assert_eq!(answer["id"], "question");
                send(result(id, greet(&answer["result"])));
            }
            Step::Never | Step::Nothing => {}
            Step::Crash => {
                eprintln!("fatal: out of cheese");
                std::process::exit(3);
            }
        }
    }
    std::process::exit(0);
}

// HTTP -------------------------------------------------------------------------------------------

#[derive(Default)]
struct HttpState {
    greeted: bool,
    sessions: usize,
    /// The session that is valid now.
    session: Option<String>,
    questions: HashMap<String, oneshot::Sender<Value>>,
    requests: Vec<(Vec<(String, String)>, Value)>,
}

pub struct HttpServer {
    pub url: String,
    state: Arc<Mutex<HttpState>>,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for HttpServer {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl HttpServer {
    pub async fn start(era: Era) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/mcp", listener.local_addr().unwrap());
        let state = Arc::new(Mutex::new(HttpState::default()));
        let shared = state.clone();
        let task = tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let shared = shared.clone();
                tokio::spawn(async move {
                    let _ = serve(era, stream, &shared).await;
                });
            }
        });
        Self { url, state, task }
    }

    /// An old server can forget a session at any time.
    pub fn forget_session(&self) {
        self.state.lock().unwrap().session = None;
    }

    pub fn sessions(&self) -> usize {
        self.state.lock().unwrap().sessions
    }

    /// The methods that were called, in order.
    pub fn methods(&self) -> Vec<String> {
        let state = self.state.lock().unwrap();
        let methods = state.requests.iter().filter_map(|(_, body)| body["method"].as_str());
        methods.map(str::to_owned).collect()
    }
}

async fn reply(
    stream: &mut TcpStream,
    status: &str,
    more: &str,
    body: &str,
) -> std::io::Result<()> {
    let head = format!(
        "HTTP/1.1 {status}\r\n{more}content-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
        body.len()
    );
    stream.write_all(head.as_bytes()).await?;
    stream.write_all(body.as_bytes()).await
}

async fn begin_events(stream: &mut TcpStream) -> std::io::Result<()> {
    let head = "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\nconnection: close\r\n\r\n";
    stream.write_all(head.as_bytes()).await
}

async fn event(stream: &mut TcpStream, message: &Value) -> std::io::Result<()> {
    stream.write_all(format!("event: message\ndata: {message}\n\n").as_bytes()).await
}

/// Checks the headers that the modern version wants.
fn check_headers(headers: &HashMap<String, String>, message: &Value) -> Result<(), String> {
    let header = |name: &str| headers.get(name).map_or("", String::as_str);
    let params = &message["params"];
    if header("mcp-protocol-version") != MODERN {
        return Err("MCP-Protocol-Version does not match".into());
    }
    if message["method"] != header("mcp-method") {
        return Err("Mcp-Method does not match".into());
    }
    if message["method"] == "tools/call" && params["name"] != header("mcp-name") {
        return Err("Mcp-Name does not match".into());
    }
    if let Some(region) = params["arguments"]["region"].as_str() {
        let expected = if region.is_ascii() { region } else { "=?base64?TcO8bmNoZW4=?=" };
        if header("mcp-param-region") != expected {
            return Err(format!("Mcp-Param-Region does not match: {}", header("mcp-param-region")));
        }
    }
    Ok(())
}

async fn serve(era: Era, mut stream: TcpStream, shared: &Mutex<HttpState>) -> std::io::Result<()> {
    let Some((head, body)) = read_request(&mut stream).await? else { return Ok(()) };
    let headers: Vec<(String, String)> = head
        .lines()
        .skip(1)
        .filter_map(|line| line.split_once(':'))
        .map(|(name, value)| (name.to_ascii_lowercase(), value.trim().to_owned()))
        .collect();
    let message: Value = serde_json::from_slice(&body).unwrap_or_default();
    shared.lock().unwrap().requests.push((headers.clone(), message.clone()));
    let headers: HashMap<String, String> = headers.into_iter().collect();
    if headers.get("authorization").is_none_or(|value| value != "Bearer sesame") {
        return reply(&mut stream, "401 Unauthorized", "", "").await;
    }
    if !head.starts_with("POST /mcp ") {
        return reply(&mut stream, "405 Method Not Allowed", "", "").await;
    }
    let id = &message["id"];
    if era == Era::Modern {
        if let Err(problem) = check_headers(&headers, &message) {
            let body = error(id, -32020, &problem).to_string();
            return reply(&mut stream, "400 Bad Request", "", &body).await;
        }
    } else if message["method"] != "initialize" {
        let valid = {
            let state = shared.lock().unwrap();
            let sent = headers.get("mcp-session-id");
            (sent.is_some(), sent.is_some() && sent == state.session.as_ref())
        };
        if valid != (true, true) {
            let status = if valid.0 { "404 Not Found" } else { "400 Bad Request" };
            let body = error(&Value::Null, -32000, "Bad Request: no valid session").to_string();
            return reply(&mut stream, status, "", &body).await;
        }
        assert_eq!(headers["mcp-protocol-version"], "2025-06-18");
        if message.get("method").is_none() {
            let waiting = shared.lock().unwrap().questions.remove(id.as_str().unwrap());
            waiting.unwrap().send(message["result"].clone()).unwrap();
            return reply(&mut stream, "202 Accepted", "", "").await;
        }
    }
    let step = {
        let mut state = shared.lock().unwrap();
        let mut greeted = state.greeted;
        let step = handle(era, &mut greeted, &message);
        state.greeted = greeted;
        step
    };
    let mut more = String::new();
    if message["method"] == "initialize" {
        let mut state = shared.lock().unwrap();
        state.sessions += 1;
        let session = format!("session-{}", state.sessions);
        more = format!("Mcp-Session-Id: {session}\r\n");
        state.session = Some(session);
    }
    match step {
        Step::Result(value) => {
            reply(&mut stream, "200 OK", &more, &result(id, value).to_string()).await
        }
        Step::Error(code, text) => {
            let status = if code == -32601 { "404 Not Found" } else { "200 OK" };
            reply(&mut stream, status, "", &error(id, code, &text).to_string()).await
        }
        Step::Slowly(value) => {
            begin_events(&mut stream).await?;
            for step in 1..=2 {
                event(&mut stream, &progress(&message, step)).await?;
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            event(&mut stream, &result(id, value)).await
        }
        Step::Ask => {
            begin_events(&mut stream).await?;
            let (sender, answer) = oneshot::channel();
            shared.lock().unwrap().questions.insert("question".into(), sender);
            let question = json!({
                "jsonrpc": "2.0", "id": "question", "method": "elicitation/create",
                "params": name_form(),
            });
            event(&mut stream, &question).await?;
            event(&mut stream, &result(id, greet(&answer.await.unwrap()))).await
        }
        Step::Never => {
            begin_events(&mut stream).await?;
            std::future::pending().await
        }
        Step::Nothing => reply(&mut stream, "202 Accepted", "", "").await,
        Step::Crash => {
            begin_events(&mut stream).await?;
            stream.shutdown().await
        }
    }
}
