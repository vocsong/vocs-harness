//! A stand-in for the Claude Messages API, for tests and for trying the harness without a key.
//!
//! It follows the documented behaviour: the event stream, the rules for where messages may stand,
//! and above all the check that ties a thinking block to the system prompt, the tools and the
//! messages that it was produced with. It cannot prove that the live API accepts a request.

use std::{
    collections::VecDeque,
    sync::{
        Arc, Mutex, MutexGuard,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
};

/// What the API answers to one request.
#[derive(Debug, Clone)]
pub enum Reply {
    Message {
        blocks: Vec<Value>,
        stop_reason: &'static str,
        stop_details: Value,
        /// Before each event.
        delay: Duration,
        /// Reports this many input tokens instead of an estimate.
        input_tokens: Option<u64>,
        /// Where the API ran code for this reply.
        container: Value,
    },
    Error {
        status: u16,
        kind: &'static str,
        message: String,
        retry_after: Option<u64>,
    },
    /// Sends the blocks and then drops the connection.
    CutOff(Vec<Value>),
    /// Sends the blocks and then nothing more.
    Hang(Vec<Value>),
}

pub fn text(text: &str) -> Value {
    json!({"type": "text", "text": text})
}

pub fn call(name: &str, input: Value) -> Value {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    let id = NEXT.fetch_add(1, Ordering::Relaxed);
    json!({"type": "tool_use", "id": format!("toolu_{id:04}"), "name": name, "input": input})
}

/// A web search that the API runs itself, and its result.
pub fn web_search(query: &str) -> [Value; 2] {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    let id = format!("srvtoolu_{:04}", NEXT.fetch_add(1, Ordering::Relaxed));
    let input = json!({"query": query});
    let page = json!({
        "type": "web_search_result",
        "url": "https://example.com",
        "title": query,
        "encrypted_content": "abc",
    });
    [
        json!({"type": "server_tool_use", "id": id, "name": "web_search", "input": input}),
        json!({"type": "web_search_tool_result", "tool_use_id": id, "content": [page]}),
    ]
}

impl Reply {
    /// A complete reply. It stops for tools if it calls any.
    pub fn new(blocks: impl IntoIterator<Item = Value>) -> Self {
        let blocks: Vec<Value> = blocks.into_iter().collect();
        let calls = blocks.iter().any(|block| block["type"] == "tool_use");
        Self::ending(blocks, if calls { "tool_use" } else { "end_turn" })
    }

    pub fn text(message: &str) -> Self {
        Self::new([text(message)])
    }

    pub fn call(name: &str, input: Value) -> Self {
        Self::new([call(name, input)])
    }

    pub fn ending(blocks: Vec<Value>, stop_reason: &'static str) -> Self {
        Self::Message {
            blocks,
            stop_reason,
            stop_details: Value::Null,
            delay: Duration::ZERO,
            input_tokens: None,
            container: Value::Null,
        }
    }

    pub fn refusal(blocks: Vec<Value>) -> Self {
        let mut reply = Self::ending(blocks, "refusal");
        if let Self::Message { stop_details, .. } = &mut reply {
            *stop_details =
                json!({"type": "refusal", "category": "cyber", "explanation": "This looks risky."});
        }
        reply
    }

    pub fn slowly(mut self, pause: Duration) -> Self {
        if let Self::Message { delay, .. } = &mut self {
            *delay = pause;
        }
        self
    }

    pub fn with_input_tokens(mut self, tokens: u64) -> Self {
        if let Self::Message { input_tokens, .. } = &mut self {
            *input_tokens = Some(tokens);
        }
        self
    }

    /// The API ran code in this container, which lasts for some hours.
    pub fn in_container(mut self, id: &str, hours: i64) -> Self {
        if let Self::Message { container, .. } = &mut self {
            let end = jiff::Timestamp::now() + jiff::SignedDuration::from_hours(hours);
            *container = json!({"id": id, "expires_at": end.to_string()});
        }
        self
    }

    pub fn error(status: u16, kind: &'static str, message: &str) -> Self {
        Self::Error { status, kind, message: message.to_owned(), retry_after: None }
    }

    pub fn overloaded() -> Self {
        Self::error(529, "overloaded_error", "Overloaded")
    }

    pub fn too_long() -> Self {
        Self::error(
            400,
            "invalid_request_error",
            "prompt is too long: 1000001 tokens > 1000000 maximum",
        )
    }
}

/// A request as the API received it.
#[derive(Debug, Clone)]
pub struct Call {
    pub body: Value,
    pub headers: Vec<(String, String)>,
}

impl Call {
    pub fn header(&self, name: &str) -> Option<&str> {
        let mut headers = self.headers.iter();
        headers.find(|(key, _)| key.eq_ignore_ascii_case(name)).map(|(_, value)| value.as_str())
    }

    pub fn messages(&self) -> &[Value] {
        self.body["messages"].as_array().map_or(&[], Vec::as_slice)
    }

    /// All text of the last user message, tool results included.
    pub fn last_input(&self) -> String {
        let last = self.messages().iter().rfind(|message| message["role"] == "user");
        last.map(message_text).unwrap_or_default()
    }

    /// All text of the conversation, one line per block, with the role in front.
    pub fn transcript(&self) -> String {
        let lines = self.messages().iter().map(|message| {
            format!("{}: {}", message["role"].as_str().unwrap_or("?"), message_text(message))
        });
        lines.collect::<Vec<_>>().join("\n")
    }

    pub fn images(&self) -> usize {
        self.body["messages"].to_string().matches(r#""type":"image""#).count()
    }

    pub fn has_tool(&self, name: &str) -> bool {
        self.body["tools"]
            .as_array()
            .is_some_and(|tools| tools.iter().any(|tool| tool["name"] == name))
    }
}

/// The text of a message or block, including the text inside tool results.
pub fn message_text(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        Value::Array(blocks) => {
            let texts: Vec<String> =
                blocks.iter().map(message_text).filter(|text| !text.is_empty()).collect();
            texts.join("\n")
        }
        Value::Object(map) => match map.get("text") {
            Some(text) => message_text(text),
            None => map.get("content").map(message_text).unwrap_or_default(),
        },
        _ => String::new(),
    }
}

type Brain = Box<dyn FnMut(&Call) -> Reply + Send>;

struct State {
    brain: Brain,
    calls: Vec<Call>,
    /// Histories that were changed, and requests that the real API would reject.
    problems: Vec<String>,
    cache: Vec<Vec<String>>,
    disconnects: usize,
}

pub struct MockApi {
    pub url: String,
    state: Arc<Mutex<State>>,
    server: tokio::task::JoinHandle<()>,
}

impl Drop for MockApi {
    fn drop(&mut self) {
        self.server.abort();
    }
}

impl MockApi {
    /// Answers each request with what `brain` returns for it.
    pub async fn start(brain: impl FnMut(&Call) -> Reply + Send + 'static) -> Self {
        Self::start_on("127.0.0.1:0", brain).await
    }

    pub async fn start_on(
        address: &str,
        brain: impl FnMut(&Call) -> Reply + Send + 'static,
    ) -> Self {
        let listener = TcpListener::bind(address).await.expect("the address is free");
        let url = format!("http://{}", listener.local_addr().unwrap());
        let state = Arc::new(Mutex::new(State {
            brain: Box::new(brain),
            calls: Vec::new(),
            problems: Vec::new(),
            cache: Vec::new(),
            disconnects: 0,
        }));
        let shared = state.clone();
        let server = tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let shared = shared.clone();
                tokio::spawn(async move {
                    let _ = serve(stream, &shared).await;
                });
            }
        });
        Self { url, state, server }
    }

    /// Answers with these replies in order. Another request is a test failure.
    pub async fn scripted(replies: impl IntoIterator<Item = Reply>) -> Self {
        let mut replies: VecDeque<Reply> = replies.into_iter().collect();
        Self::start(move |call| {
            replies.pop_front().unwrap_or_else(|| {
                Reply::error(
                    400,
                    "invalid_request_error",
                    &format!("the script has no reply for: {}", call.last_input()),
                )
            })
        })
        .await
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|error| error.into_inner())
    }

    pub fn calls(&self) -> Vec<Call> {
        self.state().calls.clone()
    }

    pub fn problems(&self) -> Vec<String> {
        self.state().problems.clone()
    }

    /// How many clients went away from a reply that hangs.
    pub fn disconnects(&self) -> usize {
        self.state().disconnects
    }

    /// Settings that send Claude requests here.
    pub fn settings(&self) -> Value {
        json!({"providers": {"anthropic": {"baseUrl": self.url, "apiKey": "test-key"}}})
    }
}

pub async fn read_request(stream: &mut TcpStream) -> std::io::Result<Option<(String, Vec<u8>)>> {
    let mut buffer = Vec::new();
    let mut chunk = [0; 16 * 1024];
    let mut head_end = None;
    loop {
        if head_end.is_none() {
            head_end = buffer.windows(4).position(|window| window == b"\r\n\r\n").map(|at| at + 4);
        }
        if let Some(end) = head_end {
            let head = String::from_utf8_lossy(&buffer[..end]).into_owned();
            let length = head
                .lines()
                .filter_map(|line| line.split_once(':'))
                .find(|(name, _)| name.eq_ignore_ascii_case("content-length"))
                .and_then(|(_, value)| value.trim().parse::<usize>().ok())
                .unwrap_or(0);
            if buffer.len() >= end + length {
                return Ok(Some((head, buffer[end..end + length].to_vec())));
            }
        }
        let read = stream.read(&mut chunk).await?;
        if read == 0 {
            return Ok(None);
        }
        buffer.extend_from_slice(&chunk[..read]);
    }
}

async fn serve(mut stream: TcpStream, shared: &Mutex<State>) -> std::io::Result<()> {
    stream.set_nodelay(true)?;
    let Some((head, body)) = read_request(&mut stream).await? else {
        return Ok(());
    };
    let mut lines = head.lines();
    let request_line = lines.next().unwrap_or("").to_owned();
    let headers = lines
        .filter_map(|line| line.split_once(':'))
        .map(|(name, value)| (name.to_owned(), value.trim().to_owned()))
        .collect();
    let body: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
    let call = Call { body, headers };

    let (reply, number, cached, history) = {
        let mut state = shared.lock().unwrap();
        let checked = if request_line.starts_with("POST /v1/messages ") {
            check(&call)
        } else {
            Err(format!("no such endpoint: {request_line}"))
        };
        state.calls.push(call.clone());
        let number = state.calls.len();
        match checked {
            Ok(history) => {
                if history.iter().any(|entry| entry["reason"] == "prefix_binding_mismatch") {
                    state.problems.push(format!("request {number} changed its history"));
                }
                let cached = state.cached(&call);
                ((state.brain)(&call), number, cached, history)
            }
            Err(problem) => {
                state.problems.push(format!("request {number}: {problem}"));
                (Reply::error(400, "invalid_request_error", &problem), number, 0, Vec::new())
            }
        }
    };

    if let Reply::Error { status, kind, message, retry_after } = &reply {
        let body = json!({
            "type": "error",
            "error": {"type": kind, "message": message},
            "request_id": format!("req_mock_{number}"),
        })
        .to_string();
        let wait =
            retry_after.map(|seconds| format!("retry-after: {seconds}\r\n")).unwrap_or_default();
        let head = format!(
            "HTTP/1.1 {status} Error\r\ncontent-type: application/json\r\nrequest-id: req_mock_{number}\r\n{wait}content-length: {}\r\nconnection: close\r\n\r\n",
            body.len()
        );
        stream.write_all(head.as_bytes()).await?;
        return stream.write_all(body.as_bytes()).await;
    }

    let head = format!(
        "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream; charset=utf-8\r\nrequest-id: req_mock_{number}\r\ntransfer-encoding: chunked\r\nconnection: close\r\n\r\n"
    );
    stream.write_all(head.as_bytes()).await?;
    let (whole, complete) = match &reply {
        Reply::CutOff(blocks) | Reply::Hang(blocks) => {
            (Reply::ending(blocks.clone(), "end_turn"), false)
        }
        reply => (reply.clone(), true),
    };
    let Reply::Message { blocks, stop_reason, stop_details, delay, input_tokens, container } =
        whole
    else {
        unreachable!("answered above");
    };
    let blocks = sign(&call, blocks);
    let total = input_tokens.unwrap_or_else(|| tokens(&call.body));
    let cached = cached.min(total);
    let message = json!({
        "id": format!("msg_mock_{number}"),
        "type": "message",
        "role": "assistant",
        "model": call.body["model"],
        "content": [],
        "stop_reason": null,
        "stop_sequence": null,
        "input_transformations": history,
        "usage": {
            "input_tokens": 0,
            "cache_read_input_tokens": cached,
            "cache_creation_input_tokens": total - cached,
            "output_tokens": 1,
        },
    });
    let mut events =
        vec![json!({"type": "message_start", "message": message}), json!({"type": "ping"})];
    for (index, block) in blocks.iter().enumerate() {
        events.extend(block_events(index, block));
    }
    if complete {
        let output: u64 = blocks.iter().map(tokens).sum();
        events.push(json!({
            "type": "message_delta",
            "delta": {
                "stop_reason": stop_reason,
                "stop_sequence": null,
                "stop_details": stop_details,
                "container": container,
            },
            "usage": {"output_tokens": output.max(1)},
        }));
        events.push(json!({"type": "message_stop"}));
    } else {
        // Leave the last block open.
        events.pop();
    }
    for event in events {
        if !delay.is_zero() {
            tokio::time::sleep(delay).await;
        }
        let data = format!("event: {}\ndata: {event}\n\n", event["type"].as_str().unwrap());
        let sent = stream.write_all(format!("{:x}\r\n{data}\r\n", data.len()).as_bytes()).await;
        if sent.is_err() {
            // Went away in the middle.
            break;
        }
    }
    match reply {
        Reply::Hang(_) => {
            // Ends when the client gives up.
            let _ = stream.read(&mut [0; 16]).await;
            shared.lock().unwrap().disconnects += 1;
            Ok(())
        }
        Reply::CutOff(_) => Ok(()),
        _ => stream.write_all(b"0\r\n\r\n").await,
    }
}

fn block_events(index: usize, block: &Value) -> Vec<Value> {
    let delta =
        |delta: Value| json!({"type": "content_block_delta", "index": index, "delta": delta});
    let mut start = block.clone();
    let mut events = Vec::new();
    match block["type"].as_str().unwrap_or("") {
        "text" => {
            start["text"] = "".into();
            for piece in pieces(block["text"].as_str().unwrap()) {
                events.push(delta(json!({"type": "text_delta", "text": piece})));
            }
        }
        "thinking" => {
            start["thinking"] = "".into();
            start["signature"] = "".into();
            for piece in pieces(block["thinking"].as_str().unwrap()) {
                events.push(delta(json!({"type": "thinking_delta", "thinking": piece})));
            }
            events.push(delta(json!({"type": "signature_delta", "signature": block["signature"]})));
        }
        "tool_use" => {
            start["input"] = json!({});
            // A script can give text instead, for input that is not valid JSON.
            let input = match &block["input"] {
                Value::String(text) => text.clone(),
                input => input.to_string(),
            };
            events.push(delta(json!({"type": "input_json_delta", "partial_json": ""})));
            for piece in pieces(&input) {
                events.push(delta(json!({"type": "input_json_delta", "partial_json": piece})));
            }
        }
        _ => {}
    }
    events
        .insert(0, json!({"type": "content_block_start", "index": index, "content_block": start}));
    events.push(json!({"type": "content_block_stop", "index": index}));
    events
}

/// Splits text into a few parts at character boundaries.
fn pieces(text: &str) -> Vec<String> {
    let chars: Vec<char> = text.chars().collect();
    let size = (chars.len() / 6).max(7);
    chars.chunks(size).map(|chunk| chunk.iter().collect()).collect()
}

fn tokens(value: &Value) -> u64 {
    value.to_string().len() as u64 / 4
}

/// Makes sure that the reply starts with thinking, and signs all thinking in it.
fn sign(call: &Call, mut blocks: Vec<Value>) -> Vec<Value> {
    if call.body["thinking"]["type"] != "adaptive" {
        return blocks;
    }
    if blocks.first().is_none_or(|block| block["type"] != "thinking") {
        blocks.insert(0, json!({"type": "thinking", "thinking": "Working out the next step."}));
    }
    let model = call.body["model"].as_str().unwrap_or("");
    for index in 0..blocks.len() {
        if blocks[index]["type"] == "thinking" {
            let signature = signature(call, model, call.messages(), &blocks[..index]);
            blocks[index]["signature"] = signature.into();
        }
    }
    blocks
}

/// Ties a thinking block to its model and to everything in front of it.
fn signature(call: &Call, model: &str, messages: &[Value], before: &[Value]) -> String {
    let mut tools: Vec<Value> = call.body["tools"].as_array().cloned().unwrap_or_default();
    tools.sort_by_key(|tool| tool["name"].as_str().map(str::to_owned));
    // An effort change is not a change of the history.
    let messages: Vec<&Value> =
        messages.iter().filter(|message| message.get("output_config").is_none()).collect();
    let bound = canonical(&json!([call.body["system"], tools, messages, before]));
    let hash = Sha256::digest(bound.to_string().as_bytes());
    let hash: String = hash.iter().map(|byte| format!("{byte:02x}")).collect();
    format!("{model}:{hash}")
}

/// Key order and cache markers do not count as changes.
fn canonical(value: &Value) -> Value {
    match value {
        Value::Object(map) => {
            let mut keys: Vec<&String> = map.keys().filter(|key| *key != "cache_control").collect();
            keys.sort();
            keys.into_iter().map(|key| (key.clone(), canonical(&map[key]))).collect()
        }
        Value::Array(items) => items.iter().map(canonical).collect(),
        value => value.clone(),
    }
}

impl State {
    /// How many tokens of the request an earlier one already put into the cache.
    fn cached(&mut self, call: &Call) -> u64 {
        fn plain(value: &Value) -> String {
            let mut value = value.clone();
            if let Some(blocks) = value.get_mut("content").and_then(Value::as_array_mut) {
                for block in blocks.iter_mut().filter_map(Value::as_object_mut) {
                    block.remove("cache_control");
                }
            }
            value.to_string()
        }
        let body = &call.body;
        let start = json!([
            body["model"],
            body["thinking"],
            body["output_config"],
            body["tools"],
            body["system"]
        ]);
        let mut parts = vec![start.to_string()];
        parts.extend(call.messages().iter().map(plain));
        let common = |old: &Vec<String>| old.iter().zip(&parts).take_while(|(a, b)| a == b).count();
        let hits = self.cache.iter().map(common).max().unwrap_or(0);
        let cached = parts[..hits].iter().map(|part| part.len() as u64 / 4).sum();
        self.cache.push(parts);
        cached
    }
}

/// Checks what the real API checks. Returns what it did to the history.
fn check(call: &Call) -> Result<Vec<Value>, String> {
    const FIELDS: &[&str] = &[
        "model",
        "max_tokens",
        "stream",
        "cache_control",
        "system",
        "messages",
        "tools",
        "thinking",
        "output_config",
        "fallbacks",
        "container",
    ];
    let body = &call.body;
    let betas = call.header("anthropic-beta").unwrap_or("");
    let object = body.as_object().ok_or("the body is not a JSON object")?;
    if let Some(field) = object.keys().find(|field| !FIELDS.contains(&field.as_str())) {
        return Err(format!("{field}: Extra inputs are not permitted"));
    }
    if call.header("authorization").is_none() && call.header("x-api-key").is_none() {
        return Err("no credentials".into());
    }
    if body.get("fallbacks").is_some() && !betas.contains("server-side-fallback-2026-07-01") {
        return Err("fallbacks: Extra inputs are not permitted".into());
    }
    if body["cache_control"]["type"] != "ephemeral" && object.contains_key("cache_control") {
        return Err("cache_control: invalid".into());
    }
    let binding = &body["thinking"]["block_binding"];
    if !binding.is_null() && !betas.contains("thinking-binding-controls-2026-08-01") {
        return Err("thinking.block_binding: Extra inputs are not permitted".into());
    }
    if let Some(budget) = body["thinking"]["budget_tokens"].as_u64() {
        if budget < 1024 {
            let rule = "Input should be greater than or equal to 1024";
            return Err(format!("thinking.enabled.budget_tokens: {rule}"));
        }
        if body["max_tokens"].as_u64().is_none_or(|limit| limit <= budget) {
            return Err("`max_tokens` must be greater than `thinking.budget_tokens`.".into());
        }
    }
    if !matches!(body["container"], Value::Null | Value::String(_)) {
        return Err("container: Input should be a valid string".into());
    }
    let messages = call.messages();
    let mut history = Vec::new();
    let mut open_calls: Vec<&str> = Vec::new();
    // Calls that the API runs itself.
    let mut open_searches: Vec<String> = Vec::new();
    for (index, message) in messages.iter().enumerate() {
        let role = message["role"].as_str().unwrap_or("");
        let previous = index.checked_sub(1).map(|at| messages[at]["role"].as_str().unwrap_or(""));
        if message.get("output_config").is_some() {
            if !betas.contains("mid-conversation-output-config-2026-07-01") {
                return Err(format!(
                    "messages.{index}.output_config: Extra inputs are not permitted"
                ));
            }
            continue;
        }
        let blocks = message["content"].as_array().cloned().unwrap_or_default();
        if message_text(message).trim().is_empty() && blocks.is_empty() {
            return Err(format!("messages.{index}: content must not be empty"));
        }
        for (at, block) in blocks.iter().enumerate() {
            if block["type"] == "text"
                && block["text"].as_str().is_none_or(|text| text.trim().is_empty())
            {
                return Err(format!(
                    "messages.{index}.content.{at}: text content blocks must contain non-whitespace text"
                ));
            }
        }
        if role == "assistant" {
            open_searches = check_own_calls(&blocks, &open_searches)
                .map_err(|problem| format!("messages.{index}: {problem}"))?;
        } else if !open_searches.is_empty()
            && (role != "user" || blocks.iter().any(|block| block["type"] != "tool_result"))
        {
            return Err(format!(
                "messages.{index}: while {open_searches:?} is unfinished, only `tool_result` blocks may follow"
            ));
        }
        match role {
            "system" => {
                let next = messages.get(index + 1).map(|next| next["role"].as_str().unwrap_or(""));
                if previous != Some("user") || !matches!(next, None | Some("assistant")) {
                    return Err(format!("messages.{index}: role 'system' is not allowed here"));
                }
            }
            "user" => {
                for block in blocks.iter().filter(|block| block["is_error"] == true) {
                    let parts = block["content"].as_array().map_or(&[][..], Vec::as_slice);
                    if parts.is_empty() || parts.iter().any(|part| part["type"] != "text") {
                        return Err(format!(
                            "messages.{index}: the content of a `tool_result` with `is_error` must be text and cannot be empty"
                        ));
                    }
                }
                let results: Vec<&str> = blocks
                    .iter()
                    .filter_map(|block| block["tool_use_id"].as_str())
                    .map(|id| {
                        // Borrow from the request instead of the copy.
                        message["content"]
                            .as_array()
                            .unwrap()
                            .iter()
                            .filter_map(|block| block["tool_use_id"].as_str())
                            .find(|own| *own == id)
                            .unwrap()
                    })
                    .collect();
                if !open_calls.is_empty() || !results.is_empty() {
                    let mut expected = std::mem::take(&mut open_calls);
                    let mut given = results.clone();
                    expected.sort_unstable();
                    given.sort_unstable();
                    if expected != given {
                        return Err(format!(
                            "messages.{index}: `tool_use` ids without matching `tool_result` blocks: expected {expected:?}, got {given:?}"
                        ));
                    }
                    if blocks.iter().any(|block| block["type"] != "tool_result") {
                        return Err(format!(
                            "messages.{index}: only `tool_result` blocks may follow a tool call"
                        ));
                    }
                }
            }
            "assistant" => {
                if !open_calls.is_empty() {
                    return Err(format!("messages.{index}: `tool_use` without `tool_result`"));
                }
                let own = message["content"].as_array().map_or(&[][..], Vec::as_slice);
                open_calls = own
                    .iter()
                    .filter(|block| block["type"] == "tool_use")
                    .filter_map(|block| block["id"].as_str())
                    .collect();
                for (at, block) in
                    own.iter().enumerate().filter(|(_, block)| block["type"] == "thinking")
                {
                    let sent = block["signature"].as_str().unwrap_or("");
                    let (model, _) = sent.split_once(':').ok_or(format!(
                        "messages.{index}.content.{at}: Invalid `signature` in `thinking` block"
                    ))?;
                    let reason = if body["model"] != model {
                        "model_binding_mismatch"
                    } else if signature(call, model, &messages[..index], &own[..at]) != sent {
                        "prefix_binding_mismatch"
                    } else {
                        continue;
                    };
                    if reason == "prefix_binding_mismatch"
                        && binding["prefix_mismatch_behavior"] != "drop_block"
                    {
                        return Err(format!(
                            "messages.{index}.content.{at}: Invalid `signature` in `thinking` block. The block is bound to a different conversation. Remove the block, or set `thinking.block_binding.prefix_mismatch_behavior` to \"drop_block\". That setting requires the `thinking-binding-controls-2026-08-01` value in the `anthropic-beta` header."
                        ));
                    }
                    history.push(json!({"type": "thinking_dropped", "reason": reason}));
                }
            }
            role => return Err(format!("messages.{index}.role: unknown role {role:?}")),
        }
    }
    if !open_calls.is_empty() {
        return Err("the last `tool_use` has no `tool_result`".into());
    }
    let last = messages.iter().rfind(|message| message["role"] != "system");
    // The API goes on with a reply that stopped in the middle of its own work.
    let goes_on =
        last.and_then(|message| message["content"].as_array()?.last()).is_some_and(|block| {
            let kind = block["type"].as_str().unwrap_or("");
            kind.ends_with("_tool_use") || kind.ends_with("_tool_result")
        });
    if !goes_on && last.is_none_or(|message| message["role"] != "user") {
        return Err("This model does not support assistant message prefill. The conversation must end with a user message.".into());
    }
    Ok(history)
}

/// Checks the calls in a reply that the API ran itself. `open` are those of the reply before that
/// had no result yet. Returns those that have none now.
fn check_own_calls(blocks: &[Value], open: &[String]) -> Result<Vec<String>, String> {
    let text = |value: &Value| value.as_str().unwrap_or("").to_owned();
    if blocks.last().is_some_and(|block| block["type"] == "thinking") {
        return Err("The final block in an assistant message cannot be `thinking`.".into());
    }
    let mut open = open.to_vec();
    let mut known = Vec::new();
    let mut had_result = open.is_empty();
    for block in blocks {
        let caller = text(&block["caller"]["tool_id"]);
        if !caller.is_empty() && !known.contains(&caller) && !open.contains(&caller) {
            return Err(format!("`caller` names {caller}, which is not there"));
        }
        let kind = text(&block["type"]);
        if kind == "server_tool_use" {
            let id = text(&block["id"]);
            known.push(id.clone());
            open.push(id);
        } else if kind.ends_with("_tool_result") {
            let id = text(&block["tool_use_id"]);
            let count = open.len();
            open.retain(|call| *call != id);
            if open.len() == count {
                return Err(format!("the result of {id} has no call"));
            }
            had_result = true;
        }
    }
    if !had_result {
        return Err(format!("{open:?} was found without a result"));
    }
    Ok(open)
}
