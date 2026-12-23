//! Claude through the official SDK.
//!
//! The SDK handles credentials, transport and errors. The request body is built here, because
//! history must be sent back exactly as it was: current Claude models reject a conversation whose
//! earlier turns changed, and the prompt cache depends on it as well.

use std::{
    collections::{HashMap, HashSet},
    sync::{Mutex, atomic::AtomicBool, atomic::Ordering},
    time::Duration,
};

use anthropic::{
    CallError, Client, ClientBuilder, StreamError,
    credentials::profiles::ConfigDir,
    error::{ApiErrorKind, RequestError},
    streaming::EventStream,
};
use async_trait::async_trait;
use jiff::Timestamp;
use serde::Deserialize as _;
use serde_json::{Map, Value, json};

use super::{
    Delta, Endpoint, ErrorKind, Provider, ProviderError, Request, Sink,
    catalog::{self, Model, Thinking},
    says_too_long,
};
use crate::{
    types::{
        Api, AssistantMessage, Block, Container, Effort, ImageSource, Message, ResultContent,
        StopReason, ToolResult, Usage,
    },
    util::{lock, sha256_hex},
};

/// The key under which a tool call keeps input that was not valid JSON.
pub const INVALID_JSON: &str = "INVALID_JSON";

const BINDING_BETA: &str = "thinking-binding-controls-2026-08-01";
const EFFORT_BETA: &str = "mid-conversation-output-config-2026-07-01";
const FALLBACK_BETA: &str = "server-side-fallback-2026-07-01";
/// The API takes no smaller budget for thinking.
const MIN_BUDGET: u64 = 1024;

pub const LOGIN_HELP: &str = "Run `ant auth login` or set ANTHROPIC_API_KEY. The ant CLI: https://platform.claude.com/docs/en/cli-sdks-libraries/cli/quickstart";

#[derive(Debug, Clone, Copy)]
pub struct Options {
    /// Keep the prompt cache for an hour instead of five minutes.
    pub long_cache: bool,
    /// Let the API answer with another model when the first one declines.
    pub fallbacks: bool,
}

/// Parts of a request that an older gateway or an account without access may reject. Each one is
/// switched off for the rest of the run when that happens.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Features {
    eager_input: bool,
    block_binding: bool,
    inline_effort: bool,
    notes: bool,
    fallbacks: bool,
    long_cache: bool,
    web_search: bool,
}

impl Features {
    /// Switches off the feature that an error message names, and returns what the user loses.
    fn reject(&mut self, message: &str) -> Option<&'static str> {
        let text = message.to_lowercase();
        let says = |words: &[&str]| words.iter().any(|word| text.contains(word));
        let off = |feature: &mut bool, loss| std::mem::take(feature).then_some(loss);
        if says(&["eager_input_streaming"]) {
            return off(
                &mut self.eager_input,
                "tool input arrives in one piece instead of streaming",
            );
        }
        if says(&["block_binding", BINDING_BETA]) {
            return off(
                &mut self.block_binding,
                "a changed history is an error instead of a warning",
            );
        }
        if says(&["per-turn effort", ".output_config", EFFORT_BETA]) {
            return off(&mut self.inline_effort, "changing the effort restarts the prompt cache");
        }
        if says(&["role 'system'", "role: system", "role \"system\""]) {
            return off(&mut self.notes, "notes from the harness are sent as user text");
        }
        if says(&["fallback"]) {
            return off(&mut self.fallbacks, "no other model answers when this one declines");
        }
        if says(&["ttl"]) {
            return off(&mut self.long_cache, "the prompt cache lasts five minutes");
        }
        if says(&["web_search", "web search"]) {
            return off(&mut self.web_search, "web search is not available");
        }
        None
    }
}

pub struct Anthropic {
    endpoint: Endpoint,
    client: Mutex<Option<Client>>,
    features: Mutex<Features>,
    /// For conversations whose history no longer matches its thinking blocks: how many messages to
    /// send without them.
    without_thinking: Mutex<HashMap<String, usize>>,
    /// Containers that the API does not know any more.
    lost_containers: Mutex<HashSet<String>>,
    warned_about_history: AtomicBool,
}

impl Anthropic {
    pub fn new(endpoint: Endpoint, options: Options) -> Self {
        // Gateways often reject fields that they do not know, and input streaming is only a
        // convenience.
        let official =
            endpoint.base_url.is_empty() && std::env::var_os("ANTHROPIC_BASE_URL").is_none();
        Self {
            endpoint,
            client: Mutex::default(),
            features: Mutex::new(Features {
                eager_input: official,
                block_binding: true,
                inline_effort: true,
                notes: true,
                fallbacks: options.fallbacks,
                long_cache: options.long_cache,
                web_search: true,
            }),
            without_thinking: Mutex::default(),
            lost_containers: Mutex::default(),
            warned_about_history: AtomicBool::new(false),
        }
    }

    /// The container that has the files of the code that ran last, if it still exists.
    fn container(&self, request: &Request) -> Option<String> {
        let last = request.messages.iter().rev().find_map(|message| match message {
            Message::Assistant(reply) if reply.provider == request.model.provider => {
                reply.container.as_deref()
            }
            _ => None,
        })?;
        let end = last.expires_at.as_deref().and_then(|end| end.parse::<Timestamp>().ok());
        let is_over = end.is_some_and(|end| end <= Timestamp::now());
        (!is_over && !lock(&self.lost_containers).contains(&last.id)).then(|| last.id.clone())
    }

    fn client(&self) -> Result<Client, ProviderError> {
        let mut client = lock(&self.client);
        if let Some(client) = &*client {
            return Ok(client.clone());
        }
        let endpoint = &self.endpoint;
        // Only the provider called `anthropic` uses the user's Claude login. Another host must not
        // receive it.
        let mut builder = if endpoint.name == "anthropic" {
            ClientBuilder::from_env()
        } else {
            Client::builder()
        };
        if !endpoint.base_url.is_empty() {
            // The SDK adds `/v1/messages` itself.
            builder = builder.base_url(endpoint.base_url.trim_end_matches("/v1"));
        }
        match &endpoint.key {
            Some(key) => builder = builder.api_key(key),
            None if endpoint.name != "anthropic" => builder = builder.without_auth(),
            None => {}
        }
        for (name, value) in &endpoint.headers {
            builder = builder.default_header(name.as_str(), value.as_str());
        }
        let built = builder
            .max_retries(0)
            .connect_timeout(Duration::from_secs(15))
            // Pings count as activity, so this much silence means that the connection is dead.
            .read_timeout(Duration::from_secs(180))
            .build()
            .map_err(|error| {
                ProviderError::new(ErrorKind::Auth, format!("{error}. {LOGIN_HELP}"))
            })?;
        *client = Some(built.clone());
        Ok(built)
    }

    async fn send(
        &self,
        body: &Value,
        betas: &[&str],
        sink: Sink<'_>,
    ) -> Result<Assembler, ProviderError> {
        let client = self.client()?;
        let mut call = client.post("/v1/messages").json_body(body);
        if !betas.is_empty() {
            call = call.header("anthropic-beta", betas.join(","));
        }
        let mut events: EventStream<Value> = call.await.map_err(call_error)?;
        let mut assembler = Assembler::default();
        while let Some(event) = events.try_next().await.map_err(stream_error)? {
            assembler.event(event, sink);
        }
        if !assembler.stopped {
            return Err(ProviderError::new(
                ErrorKind::Network,
                "the connection closed in the middle of the reply",
            ));
        }
        Ok(assembler)
    }
}

#[async_trait]
impl Provider for Anthropic {
    async fn stream(
        &self,
        request: &Request,
        sink: Sink<'_>,
    ) -> Result<AssistantMessage, ProviderError> {
        // Each round switches one feature off, so this ends.
        loop {
            let features = *lock(&self.features);
            let stripped =
                lock(&self.without_thinking).get(&request.conversation).copied().unwrap_or(0);
            let (mut body, betas) = render(request, features, stripped);
            if let Some(id) = self.container(request) {
                body["container"] = id.into();
            }
            let error = match self.send(&body, &betas, sink).await {
                Ok(assembler) => {
                    if assembler.history_mismatch
                        && !self.warned_about_history.swap(true, Ordering::Relaxed)
                    {
                        sink(Delta::Notice(
                            "The API dropped earlier reasoning because the conversation no longer matches it. The answer is still valid, but this should not happen; please report it."
                                .into(),
                        ));
                    }
                    return Ok(assembler.finish(request, sink));
                }
                Err(error) => error,
            };
            if error.kind == ErrorKind::Auth {
                // The user may log in again in another terminal.
                *lock(&self.client) = None;
            }
            if let Some(id) = body["container"].as_str()
                && matches!(error.kind, ErrorKind::Invalid | ErrorKind::NotFound)
                && error.message.to_lowercase().contains("container")
            {
                lock(&self.lost_containers).insert(id.to_owned());
                continue;
            }
            if error.kind != ErrorKind::Invalid {
                return Err(error);
            }
            if error.message.contains("bound to a different conversation")
                && stripped < request.messages.len()
            {
                lock(&self.without_thinking)
                    .insert(request.conversation.clone(), request.messages.len());
                sink(Delta::Notice(
                    "The API rejected earlier reasoning in this conversation, so it is sent without it.".into(),
                ));
                continue;
            }
            // Check against what was sent: another request may have switched it off already.
            let mut sent = features;
            let Some(loss) = sent.reject(&error.message) else {
                return Err(error);
            };
            lock(&self.features).reject(&error.message);
            sink(Delta::Notice(format!(
                "The API does not accept part of the request, so {loss}. ({})",
                error.message
            )));
        }
    }
}

/// Whether there is a key or a login, as far as can be told without a request.
pub fn has_credentials() -> bool {
    describe_credentials().is_some()
}

/// Where the credentials come from, for `vh doctor`.
pub fn describe_credentials() -> Option<String> {
    let set = |name: &str| std::env::var(name).is_ok_and(|value| !value.trim().is_empty());
    for name in [
        "ANTHROPIC_API_KEY",
        "ANTHROPIC_AUTH_TOKEN",
        "ANTHROPIC_PROFILE",
        "ANTHROPIC_FEDERATION_RULE_ID",
    ] {
        if set(name) {
            return Some(name.into());
        }
    }
    let dir = ConfigDir::from_env().ok()?;
    let profile = dir.active_profile().ok()?;
    dir.load(&profile).ok()?;
    Some(format!("the ant profile \"{profile}\""))
}

// Rendering --------------------------------------------------------------------------------------

/// Builds the request body and the list of beta features that it needs.
///
/// The result for a message depends only on that message and its neighbours, so later requests send
/// the same bytes for everything that was there before.
fn render(request: &Request, features: Features, stripped: usize) -> (Value, Vec<&'static str>) {
    let model = &*request.model;
    let prefix = &*request.prefix;
    let mut betas = Vec::new();
    let mut cache = json!({"type": "ephemeral"});
    if features.long_cache {
        cache["ttl"] = "1h".into();
    }

    let mut tools: Vec<Value> = prefix
        .tools
        .iter()
        .map(|tool| {
            let mut value = json!({
                "name": tool.name,
                "description": tool.description,
                "input_schema": tool.input_schema,
            });
            if features.eager_input {
                value["eager_input_streaming"] = true.into();
            }
            value
        })
        .collect();
    if prefix.web_search && features.web_search {
        let version = if model.thinking == Thinking::Budget {
            "web_search_20250305"
        } else {
            "web_search_20260318"
        };
        tools.push(json!({"type": version, "name": "web_search"}));
    }

    let inline_effort = features.inline_effort && model.inline_effort;
    let mut renderer = Renderer {
        notes: features.notes && model.notes,
        inline_effort,
        model,
        wire: Vec::new(),
        used_effort: false,
    };
    renderer.messages(&request.messages, stripped);
    if renderer.used_effort {
        betas.push(EFFORT_BETA);
    }

    let mut body = json!({
        "model": model.id,
        "max_tokens": model.max_output,
        "stream": true,
        "cache_control": cache,
        "system": [{"type": "text", "text": prefix.system, "cache_control": cache}],
        "messages": renderer.wire,
    });
    if !tools.is_empty() {
        body["tools"] = tools.into();
    }
    match model.thinking {
        Thinking::Adaptive => {
            let mut thinking = json!({"type": "adaptive", "display": "summarized"});
            if features.block_binding {
                thinking["block_binding"] = json!({"prefix_mismatch_behavior": "drop_block"});
                betas.push(BINDING_BETA);
            }
            body["thinking"] = thinking;
        }
        Thinking::Budget => {
            let wanted = match request.effort.unwrap_or(Effort::Medium) {
                Effort::Low => 4_000,
                Effort::Medium => 10_000,
                Effort::High => 20_000,
                Effort::Xhigh | Effort::Max => 32_000,
            };
            // It is a part of the whole output, and the answer needs room, too.
            let budget = wanted.min(model.max_output / 4 * 3);
            if budget >= MIN_BUDGET {
                body["thinking"] = json!({"type": "enabled", "budget_tokens": budget});
            }
        }
        Thinking::None | Thinking::Unknown | Thinking::Reasoning => {}
    }
    // Where changes are messages, the field at the top keeps its first value.
    let effort = if inline_effort {
        prefix.effort.or(model.default_effort)
    } else {
        request.effort.or(model.default_effort)
    };
    if let Some(name) = effort.and_then(|effort| model.effort_name(effort)) {
        body["output_config"] = json!({"effort": name});
    }
    if features.fallbacks && model.fallbacks {
        body["fallbacks"] = "default".into();
        betas.push(FALLBACK_BETA);
    }
    (body, betas)
}

struct Renderer<'a> {
    model: &'a Model,
    notes: bool,
    inline_effort: bool,
    wire: Vec<Value>,
    used_effort: bool,
}

impl Renderer<'_> {
    fn messages(&mut self, messages: &[Message], stripped: usize) {
        let content = |(at, message): (usize, &Message)| match message {
            Message::User { content, .. } => content.iter().filter_map(user_block).collect(),
            Message::Assistant(message) => {
                assistant_blocks(message, &messages[at + 1..], at < stripped)
            }
            Message::ToolResults { results } => results.iter().map(tool_result).collect(),
            Message::Note { .. } | Message::Effort { .. } => Vec::new(),
        };
        let mut contents: Vec<Vec<Value>> = messages.iter().enumerate().map(content).collect();
        let is_sent = |at: usize| is_aside(&messages[at]) || !contents[at].is_empty();
        let sent: Vec<bool> = (0..messages.len()).map(is_sent).collect();
        let mut at = 0;
        while at < messages.len() {
            if is_aside(&messages[at]) {
                let len = messages[at..].iter().take_while(|message| is_aside(message)).count();
                let next = (at + len..messages.len()).find(|at| sent[*at]);
                let before_reply =
                    next.is_none_or(|at| matches!(messages[at], Message::Assistant(_)));
                let previous = (0..at).rfind(|at| sent[*at]).map(|at| &messages[at]);
                self.asides(&messages[at..at + len], previous, before_reply);
                at += len;
                continue;
            }
            if sent[at] {
                let is_reply = matches!(messages[at], Message::Assistant(_));
                let role = if is_reply { "assistant" } else { "user" };
                let content = std::mem::take(&mut contents[at]);
                self.wire.push(json!({"role": role, "content": content}));
            }
            at += 1;
        }
    }

    /// Renders neighbouring notes and effort changes.
    fn asides(&mut self, group: &[Message], previous: Option<&Message>, before_reply: bool) {
        let mut texts = Vec::new();
        let mut effort = None;
        for message in group {
            match message {
                Message::Note { text } => texts.push(text.as_str()),
                Message::Effort { level } => effort = Some(*level),
                _ => {}
            }
        }
        let effort =
            effort.filter(|_| self.inline_effort).and_then(|effort| self.model.effort_name(effort));
        if !texts.is_empty() {
            let text = texts.join("\n\n");
            let after_user =
                matches!(previous, Some(Message::User { .. } | Message::ToolResults { .. }));
            // The API takes a system message only between user input and a reply.
            if self.notes && after_user && before_reply && effort.is_none() {
                let content = if matches!(previous, Some(Message::ToolResults { .. })) {
                    // Without a named source, the model may take it for tool output and ignore it.
                    format!(
                        "The app you run in reports the following, which happened while you were working.\n\n{text}"
                    )
                } else {
                    text
                };
                self.wire.push(json!({"role": "system", "content": content}));
            } else {
                let content = json!([{"type": "text", "text": reminder(&text)}]);
                self.wire.push(json!({"role": "user", "content": content}));
            }
        }
        if let Some(effort) = effort {
            self.used_effort = true;
            self.wire.push(
                json!({"role": "system", "content": [], "output_config": {"effort": effort}}),
            );
        }
    }
}

fn is_aside(message: &Message) -> bool {
    matches!(message, Message::Note { .. } | Message::Effort { .. })
}

/// Marks text in a user message as coming from the harness.
pub(super) fn reminder(text: &str) -> String {
    format!("<system-reminder>\n{text}\n</system-reminder>")
}

fn user_block(block: &Block) -> Option<Value> {
    match block {
        Block::Text { text, .. } if text.trim().is_empty() => None,
        Block::Text { text, .. } => Some(json!({"type": "text", "text": text})),
        Block::Image { source } => Some(image(source)),
        _ => None,
    }
}

fn image(source: &ImageSource) -> Value {
    json!({"type": "image", "source": source})
}

/// The blocks of a reply as they go back to the API. `later` is what follows it.
fn assistant_blocks(
    message: &AssistantMessage,
    later: &[Message],
    without_thinking: bool,
) -> Vec<Value> {
    let own = message.api == Api::Anthropic;
    let lost = lost_calls(message, later);
    let is_lost = |id: Option<&str>| id.is_some_and(|id| lost.contains(&id));
    let mut blocks: Vec<Value> = message
        .content
        .iter()
        .filter(|block| !is_lost(block.server_call()) && !is_lost(block.answered_call()))
        .filter_map(|block| match block {
            // The API rejects blank text.
            Block::Text { text, .. } if text.trim().is_empty() => None,
            Block::Text { text, .. } if !own => Some(json!({"type": "text", "text": text})),
            Block::ToolUse { id, name, input, .. } if !own => {
                Some(json!({"type": "tool_use", "id": wire_id(id), "name": name, "input": input}))
            }
            block if block.is_thinking() && (!own || without_thinking) => None,
            // Interrupted before its signature arrived, so the API could not read it.
            Block::Thinking { signature, .. } if signature.is_empty() => None,
            block if own => serde_json::to_value(block).ok(),
            _ => None,
        })
        .collect();
    // The API rejects a reply that ends with thinking.
    let is_thinking =
        |block: &mut Value| block["type"].as_str().is_some_and(|kind| kind.ends_with("thinking"));
    while blocks.pop_if(is_thinking).is_some() {}
    blocks
}

/// The API's own calls in a reply that will never have a result, because the reply was cut off or
/// the user stopped it, and what came from them. The API accepts a call without a result only at
/// the end of the conversation, where it runs it.
fn lost_calls<'a>(message: &'a AssistantMessage, later: &[Message]) -> Vec<&'a str> {
    let open: Vec<&str> = message.open_server_calls().collect();
    let mut follow = later.iter();
    let is_last = follow.all(|message| matches!(message, Message::ToolResults { .. }));
    if open.is_empty() || (is_last && message.goes_on()) {
        return Vec::new();
    }
    let has_result = |id: &str| {
        later.iter().any(|message| match message {
            Message::Assistant(reply) => {
                reply.content.iter().any(|block| block.answered_call() == Some(id))
            }
            _ => false,
        })
    };
    let mut lost = Vec::new();
    for block in &message.content {
        let Some(id) = block.server_call() else { continue };
        // Code comes before the calls that it makes.
        let is_part = block.caller().is_some_and(|code| lost.contains(&code));
        if is_part || (open.contains(&id) && !has_result(id)) {
            lost.push(id);
        }
    }
    lost
}

fn tool_result(result: &ToolResult) -> Value {
    let text = |text: &str| json!({"type": "text", "text": text});
    let mut content: Vec<Value> = result
        .content
        .iter()
        .filter_map(|part| match part {
            ResultContent::Text { text } if text.is_empty() => None,
            ResultContent::Text { text: content } => Some(text(content)),
            ResultContent::Image { .. } if result.is_error => {
                Some(text("[An image, which cannot be shown for a call that failed.]"))
            }
            ResultContent::Image { source } => Some(image(source)),
        })
        .collect();
    // The API wants to hear something about an error.
    if result.is_error && content.is_empty() {
        content.push(text("The call failed without a message."));
    }
    let mut value = json!({
        "type": "tool_result",
        "tool_use_id": wire_id(&result.tool_use_id),
        "content": content,
    });
    if result.is_error {
        value["is_error"] = true.into();
    }
    value
}

/// Ids from other providers can hold characters that this API rejects.
fn wire_id(id: &str) -> String {
    let valid = |c: char| c.is_ascii_alphanumeric() || matches!(c, '_' | '-');
    if !id.is_empty() && id.len() <= 128 && id.chars().all(valid) {
        id.to_owned()
    } else {
        format!("call_{}", &sha256_hex(id.as_bytes())[..24])
    }
}

// Reading ----------------------------------------------------------------------------------------

/// The words that a block looked for on the web, if it is a search of Anthropic's own tool.
fn searched(block: &Value, input: &Value) -> Option<String> {
    let is_search = block["type"] == "server_tool_use" && block["name"] == "web_search";
    is_search.then(|| input["query"].as_str().map(str::to_owned))?
}

/// The web search in a block of a finished reply.
pub fn search_in(block: &Value) -> Option<String> {
    searched(block, &block["input"])
}

/// Puts a reply together from its events.
#[derive(Default)]
struct Assembler {
    id: Option<String>,
    model: Option<String>,
    blocks: Vec<Value>,
    /// The input of tool calls, which arrives as pieces of JSON text.
    inputs: HashMap<usize, String>,
    usage: Map<String, Value>,
    container: Option<Box<Container>>,
    stop_reason: Option<String>,
    stop_details: Option<Value>,
    /// The message was complete.
    stopped: bool,
    history_mismatch: bool,
    /// The last thing shown was thinking, so more of it starts a new paragraph.
    in_thinking: bool,
}

impl Assembler {
    fn event(&mut self, event: Value, sink: Sink<'_>) {
        match event["type"].as_str().unwrap_or("") {
            "message_start" => {
                let message = &event["message"];
                self.id = message["id"].as_str().map(str::to_owned);
                self.model = message["model"].as_str().map(str::to_owned);
                self.set_container(&message["container"]);
                self.add_usage(&message["usage"]);
                self.check_history(&message["input_transformations"]);
            }
            "content_block_start" => {
                let block = event["content_block"].clone();
                match block["type"].as_str() {
                    Some("thinking" | "redacted_thinking") => sink(Delta::ThinkingStarted),
                    Some("tool_use") => sink(Delta::ToolStarted {
                        id: text_of(&block["id"]),
                        name: text_of(&block["name"]),
                    }),
                    Some("text") => {
                        let text = text_of(&block["text"]);
                        if !text.is_empty() {
                            sink(Delta::Text(text));
                        }
                    }
                    _ => {}
                }
                let index =
                    event["index"].as_u64().map_or(self.blocks.len(), |index| index as usize);
                if self.blocks.len() <= index {
                    self.blocks.resize(index + 1, Value::Null);
                }
                self.blocks[index] = block;
            }
            "content_block_delta" => self.delta(&event, sink),
            "content_block_stop" => {
                let index = event["index"].as_u64().unwrap_or(0) as usize;
                let input = self.inputs.get(&index);
                let input: Option<Value> = input.and_then(|json| serde_json::from_str(json).ok());
                let block = self.blocks.get(index).unwrap_or(&Value::Null);
                if let Some(query) = searched(block, input.as_ref().unwrap_or(&block["input"])) {
                    self.in_thinking = false;
                    sink(Delta::Searched(query));
                }
            }
            "message_delta" => {
                if let Some(reason) = event["delta"]["stop_reason"].as_str() {
                    self.stop_reason = Some(reason.to_owned());
                }
                self.set_container(&event["delta"]["container"]);
                let details = &event["delta"]["stop_details"];
                if !details.is_null() {
                    self.stop_details = Some(details.clone());
                }
                self.add_usage(&event["usage"]);
                self.check_history(&event["input_transformations"]);
                self.check_history(&event["delta"]["input_transformations"]);
            }
            "message_stop" => self.stopped = true,
            _ => {}
        }
    }

    fn delta(&mut self, event: &Value, sink: Sink<'_>) {
        let index = event["index"].as_u64().unwrap_or(0) as usize;
        let delta = &event["delta"];
        let Some(block) = self.blocks.get_mut(index) else {
            return;
        };
        match delta["type"].as_str().unwrap_or("") {
            "text_delta" => {
                let text = delta["text"].as_str().unwrap_or("");
                append(block, "text", text);
                self.in_thinking = false;
                sink(Delta::Text(text.to_owned()));
            }
            "thinking_delta" => {
                let text = delta["thinking"].as_str().unwrap_or("");
                let new_block = block["thinking"].as_str().is_none_or(str::is_empty);
                append(block, "thinking", text);
                if text.is_empty() {
                    return;
                }
                let gap = if self.in_thinking && new_block { "\n\n" } else { "" };
                self.in_thinking = true;
                sink(Delta::Thinking(format!("{gap}{text}")));
            }
            "signature_delta" => {
                append(block, "signature", delta["signature"].as_str().unwrap_or(""))
            }
            "input_json_delta" => {
                let json = delta["partial_json"].as_str().unwrap_or("");
                self.inputs.entry(index).or_default().push_str(json);
                self.in_thinking = false;
                if block["type"] == "tool_use" && !json.is_empty() {
                    sink(Delta::ToolInput { id: text_of(&block["id"]), json: json.to_owned() });
                }
            }
            "citations_delta" => match &mut block["citations"] {
                Value::Array(citations) => citations.push(delta["citation"].clone()),
                citations => *citations = json!([delta["citation"]]),
            },
            _ => {}
        }
    }

    fn set_container(&mut self, container: &Value) {
        if let Ok(container) = Container::deserialize(container) {
            self.container = Some(Box::new(container));
        }
    }

    fn add_usage(&mut self, usage: &Value) {
        // Later values are totals, not increments.
        for (key, value) in usage.as_object().into_iter().flatten() {
            if !value.is_null() {
                self.usage.insert(key.clone(), value.clone());
            }
        }
    }

    fn check_history(&mut self, transformations: &Value) {
        self.history_mismatch |= transformations
            .as_array()
            .into_iter()
            .flatten()
            .any(|entry| entry["reason"] == "prefix_binding_mismatch");
    }

    fn finish(mut self, request: &Request, sink: Sink<'_>) -> AssistantMessage {
        for (index, text) in std::mem::take(&mut self.inputs) {
            if text.trim().is_empty() {
                continue;
            }
            let input = match serde_json::from_str::<Value>(&text) {
                Ok(input) if input.is_object() => input,
                _ => json!({ INVALID_JSON: text }),
            };
            self.blocks[index]["input"] = input;
        }
        let (blocks, fell_back) = after_fallback(self.blocks);
        let usage = Value::Object(self.usage);
        let requested = &request.model;
        let mut model = requested.id.clone();
        let fell_back =
            fell_back || attempts(&usage).any(|attempt| attempt["type"] == "fallback_message");
        if fell_back && let Some(served) = self.model {
            sink(Delta::Notice(format!("{} declined, so {served} answered.", requested.id)));
            model = served;
        }
        let stop_reason = StopReason::parse(self.stop_reason.as_deref().unwrap_or("end_turn"));
        AssistantMessage {
            content: blocks
                .into_iter()
                .filter_map(|block| serde_json::from_value(block).ok())
                .collect(),
            api: Api::Anthropic,
            provider: requested.provider.clone(),
            model,
            detail: (stop_reason == StopReason::Refusal)
                .then(|| refusal_reason(self.stop_details.as_ref())),
            stop_reason,
            usage: read_usage(&usage, requested),
            response_id: self.id,
            container: self.container,
        }
    }
}

fn text_of(value: &Value) -> String {
    value.as_str().unwrap_or("").to_owned()
}

/// Adds text to a string field of a block.
fn append(block: &mut Value, key: &str, text: &str) {
    match &mut block[key] {
        Value::String(value) => value.push_str(text),
        value => *value = text.into(),
    }
}

/// Removes what the API does not take back after another model took over in the middle of a reply:
/// thinking, tool calls and open server calls before the last switch. The switch itself stays.
fn after_fallback(blocks: Vec<Value>) -> (Vec<Value>, bool) {
    let blocks: Vec<Value> = blocks.into_iter().filter(|block| !block.is_null()).collect();
    let Some(switch) = blocks.iter().rposition(|block| block["type"] == "fallback") else {
        return (blocks, false);
    };
    let answered: Vec<Value> =
        blocks.iter().filter_map(|block| block.get("tool_use_id").cloned()).collect();
    let kept = blocks
        .into_iter()
        .enumerate()
        .filter(|(index, block)| {
            *index >= switch
                || match block["type"].as_str().unwrap_or("") {
                    "text" | "fallback" => true,
                    "server_tool_use" => answered.contains(&block["id"]),
                    kind => kind.ends_with("_tool_result"),
                }
        })
        .map(|(_, block)| block)
        .collect();
    (kept, true)
}

fn refusal_reason(details: Option<&Value>) -> String {
    let part = |key: &str| {
        details.and_then(|details| details[key].as_str()).filter(|text| !text.is_empty())
    };
    match (part("category"), part("explanation")) {
        (Some(category), Some(explanation)) => {
            format!("{} (category: {category})", explanation.trim_end_matches('.'))
        }
        (Some(category), None) => format!("category: {category}"),
        (None, Some(explanation)) => explanation.to_owned(),
        (None, None) => "no reason given".into(),
    }
}

/// The separate attempts of a request. When another model took over, each is billed on its own.
fn attempts(usage: &Value) -> impl Iterator<Item = &Value> {
    usage["iterations"].as_array().into_iter().flatten()
}

fn read_usage(usage: &Value, model: &Model) -> Usage {
    fn tokens(usage: &Value) -> (Usage, u64) {
        let count = |key: &str| usage[key].as_u64().unwrap_or(0);
        let tokens = Usage {
            input: count("input_tokens"),
            output: count("output_tokens"),
            cache_read: count("cache_read_input_tokens"),
            cache_write: count("cache_creation_input_tokens"),
            thinking: usage["output_tokens_details"]["thinking_tokens"].as_u64().unwrap_or(0),
            cost: 0.0,
        };
        let long = usage["cache_creation"]["ephemeral_1h_input_tokens"].as_u64().unwrap_or(0);
        (tokens, long)
    }
    let (mut total, long_writes) = tokens(usage);
    let mut billed: f64 = attempts(usage)
        .map(|attempt| {
            let (tokens, long_writes) = tokens(attempt);
            let other = attempt["model"].as_str().and_then(catalog::claude);
            other.as_ref().unwrap_or(model).cost(&tokens, long_writes)
        })
        .sum();
    if billed == 0.0 {
        billed = model.cost(&total, long_writes);
    }
    total.cost = billed;
    total
}

// Errors -----------------------------------------------------------------------------------------

fn call_error(error: CallError) -> ProviderError {
    let kind = match &error {
        CallError::Api(api) => {
            return api_error(
                api.kind(),
                api.message().unwrap_or_default(),
                api.raw_body(),
                api.retry_after(),
                api.request_id(),
                &error,
            );
        }
        CallError::Request(RequestError::MissingCredentials { .. }) => {
            return ProviderError::new(
                ErrorKind::Auth,
                format!("There is no Claude login. {LOGIN_HELP}"),
            );
        }
        CallError::Request(RequestError::Credentials(credentials))
            if credentials.is_retryable() =>
        {
            ErrorKind::Network
        }
        CallError::Request(RequestError::Credentials(_)) => ErrorKind::Auth,
        CallError::Request(_) => ErrorKind::Invalid,
        CallError::Timeout(_) => ErrorKind::Timeout,
        CallError::Connection(_) => ErrorKind::Network,
        _ => ErrorKind::Server,
    };
    ProviderError::new(kind, explain(&error))
}

fn stream_error(error: StreamError) -> ProviderError {
    let kind = match &error {
        StreamError::Event(event) => {
            return api_error(
                event.kind(),
                event.message().unwrap_or_default(),
                event.raw_body(),
                event.retry_after(),
                event.request_id(),
                &error,
            );
        }
        StreamError::Timeout(_) => ErrorKind::Timeout,
        StreamError::Connection(_) => ErrorKind::Network,
        _ => ErrorKind::Server,
    };
    ProviderError::new(kind, explain(&error))
}

/// An error with its causes, because the outer one often only says that a request failed.
fn explain(error: &dyn std::error::Error) -> String {
    let mut text = error.to_string();
    let mut cause = error.source();
    while let Some(error) = cause {
        let part = error.to_string();
        if !text.contains(&part) {
            text = format!("{text}: {part}");
        }
        cause = error.source();
    }
    text
}

fn api_error(
    kind: ApiErrorKind,
    message: &str,
    body: &str,
    retry_after: Option<Duration>,
    request_id: Option<&str>,
    error: &dyn std::error::Error,
) -> ProviderError {
    let billing = body.contains("enforced_spend_limit_reached")
        || body.contains("billing_error")
        || message.contains("credit balance");
    let kind = match kind {
        _ if billing => ErrorKind::Billing,
        _ if says_too_long(message) => ErrorKind::ContextTooLong,
        ApiErrorKind::Authentication | ApiErrorKind::PermissionDenied => ErrorKind::Auth,
        ApiErrorKind::PaymentRequired => ErrorKind::Billing,
        ApiErrorKind::RateLimit => ErrorKind::RateLimit,
        ApiErrorKind::Overloaded | ApiErrorKind::ServiceUnavailable => ErrorKind::Overloaded,
        ApiErrorKind::RequestTimeout | ApiErrorKind::GatewayTimeout => ErrorKind::Timeout,
        ApiErrorKind::ContentTooLarge => ErrorKind::ContextTooLong,
        ApiErrorKind::NotFound => ErrorKind::NotFound,
        ApiErrorKind::BadRequest | ApiErrorKind::UnprocessableEntity => ErrorKind::Invalid,
        ApiErrorKind::InternalServerError | ApiErrorKind::Conflict => ErrorKind::Server,
        // 502 and the like have no variant of their own.
        _ if message.is_empty() => ErrorKind::Server,
        _ => ErrorKind::Invalid,
    };
    let mut text = if message.is_empty() { explain(error) } else { message.to_owned() };
    if kind == ErrorKind::Auth {
        text = format!("{text}. {LOGIN_HELP}");
    }
    ProviderError { kind, message: text, retry_after, request_id: request_id.map(str::to_owned) }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;
    use crate::{
        config::Settings,
        provider::catalog::Catalog,
        session::Prefix,
        types::{Origin, ToolSpec},
    };

    const ON: Features = Features {
        eager_input: true,
        block_binding: true,
        inline_effort: true,
        notes: true,
        fallbacks: true,
        long_cache: false,
        web_search: true,
    };

    fn request(model: &str, messages: Vec<Message>) -> Request {
        Request {
            model: Catalog::new(&Settings::default()).get("anthropic", model),
            prefix: Arc::new(Prefix {
                system: "be good".into(),
                tools: vec![ToolSpec {
                    name: "read".into(),
                    description: "reads".into(),
                    input_schema: json!({"type": "object"}),
                }],
                effort: Some(Effort::Medium),
                web_search: false,
            }),
            messages,
            effort: Some(Effort::High),
            conversation: "c".into(),
        }
    }

    fn wire(model: &str, messages: Vec<Message>) -> Vec<Value> {
        let (body, _) = render(&request(model, messages), ON, 0);
        body["messages"].as_array().unwrap().clone()
    }

    fn reply(blocks: Value) -> Message {
        Message::Assistant(AssistantMessage {
            content: serde_json::from_value(blocks).unwrap(),
            ..Default::default()
        })
    }

    fn results() -> Message {
        Message::ToolResults {
            results: vec![ToolResult {
                tool_use_id: "t1".into(),
                tool_name: "read".into(),
                content: vec![ResultContent::text("data")],
                is_error: false,
                details: Some(json!({"for": "the ui"})),
            }],
        }
    }

    fn effort(level: Effort) -> Message {
        Message::Effort { level }
    }

    #[test]
    fn builds_a_request_for_a_current_model() {
        let (body, betas) = render(&request("claude-opus-5-6", vec![Message::user("hi")]), ON, 0);
        assert_eq!(body["max_tokens"], 128_000);
        assert_eq!(body["thinking"]["type"], "adaptive");
        assert_eq!(body["thinking"]["block_binding"]["prefix_mismatch_behavior"], "drop_block");
        // The current effort is a message; the top keeps the first one.
        assert_eq!(body["output_config"]["effort"], "medium");
        assert_eq!(body["fallbacks"], "default");
        assert_eq!(body["system"][0]["cache_control"]["type"], "ephemeral");
        assert_eq!(body["tools"][0]["eager_input_streaming"], true);
        assert_eq!(betas, [BINDING_BETA, FALLBACK_BETA]);
        for key in ["temperature", "top_p", "top_k", "tool_choice"] {
            assert!(body.get(key).is_none(), "{key}");
        }
    }

    #[test]
    fn older_models_get_older_requests() {
        let messages = vec![effort(Effort::High), Message::user("hi")];
        let (body, betas) = render(&request("claude-haiku-4-5", messages.clone()), ON, 0);
        assert_eq!(body["thinking"], json!({"type": "enabled", "budget_tokens": 20_000}));
        assert!(body.get("output_config").is_none() && body.get("fallbacks").is_none());
        assert_eq!(body["messages"].as_array().unwrap().len(), 1);
        assert!(betas.is_empty());
        // The settings can limit the output.
        let thinking = |max_output| {
            let mut request = request("claude-haiku-4-5", messages.clone());
            Arc::make_mut(&mut request.model).max_output = max_output;
            render(&request, ON, 0).0["thinking"].clone()
        };
        assert_eq!(thinking(8_000), json!({"type": "enabled", "budget_tokens": 6_000}));
        assert_eq!(thinking(1_200), Value::Null);
        // No inline effort: the field at the top follows the current value.
        let (body, _) = render(&request("claude-sonnet-5", messages), ON, 0);
        assert_eq!(body["output_config"]["effort"], "high");
    }

    #[test]
    fn effort_changes_are_messages_where_possible() {
        let messages = vec![
            Message::user("a"),
            reply(json!([{"type": "text", "text": "b"}])),
            effort(Effort::Low),
            Message::user("c"),
        ];
        let (body, betas) = render(&request("claude-opus-5-6", messages), ON, 0);
        assert_eq!(
            body["messages"][2],
            json!({"role": "system", "content": [], "output_config": {"effort": "low"}})
        );
        assert!(betas.contains(&EFFORT_BETA));
    }

    #[test]
    fn notes_are_system_messages_only_where_the_api_takes_them() {
        let call = reply(json!([{"type": "tool_use", "id": "t1", "name": "read", "input": {}}]));
        let start = [Message::user("a"), call, results()];
        let with = |tail: Vec<Message>| {
            let messages = start.iter().cloned().chain(tail).collect();
            wire("claude-opus-5-6", messages)
        };
        // Last, or followed by a reply.
        let last = with(vec![Message::note("n1"), Message::note("n2")]);
        assert_eq!(last.len(), 4);
        assert_eq!(last[3]["role"], "system");
        let text = last[3]["content"].as_str().unwrap();
        assert!(text.starts_with("The app you run in") && text.ends_with("n1\n\nn2"), "{text}");
        let answered = with(vec![
            Message::note("n1"),
            Message::note("n2"),
            reply(json!([{"type": "text", "text": "x"}])),
        ]);
        assert_eq!(answered[..4], last[..], "a reply must not change what was sent before it");
        // Followed by user input.
        let steered = with(vec![Message::note("n"), Message::user_from(Origin::Steer, "s")]);
        assert_eq!(steered[3]["role"], "user");
        assert!(
            steered[3]["content"][0]["text"].as_str().unwrap().starts_with("<system-reminder>")
        );
        // First in the conversation, or on a model without support.
        assert_eq!(wire("claude-opus-5-6", vec![Message::note("n")])[0]["role"], "user");
        let old = wire("claude-sonnet-5", vec![Message::user("a"), Message::note("n")]);
        assert_eq!(old[1]["role"], "user");
    }

    #[test]
    fn replies_go_back_exactly_as_they_came() {
        let blocks = json!([
            {"type": "thinking", "thinking": "", "signature": "sig"},
            {"type": "redacted_thinking", "data": "x"},
            {"type": "text", "text": "hi", "citations": null},
            {"type": "tool_use", "id": "t1", "name": "read", "input": {"z": 1, "a": 2}, "caller": {"type": "direct"}},
        ]);
        let messages = vec![Message::user("a"), reply(blocks.clone()), results()];
        let sent = wire("claude-opus-5-6", messages.clone());
        assert_eq!(sent[1]["content"].to_string(), blocks.to_string());
        // The model never sees data that is meant for the UI.
        assert!(!sent[2].to_string().contains("the ui"));
        // Another Claude model gets the same history.
        assert_eq!(wire("claude-sonnet-5-6", messages), sent);
    }

    #[test]
    fn replies_from_other_providers_lose_what_is_private_to_them() {
        let message = Message::Assistant(AssistantMessage {
            api: Api::Responses,
            content: serde_json::from_value(json!([
                {"type": "thinking", "thinking": "hm", "signature": "s", "item": {}},
                {"type": "text", "text": "hi", "item": {"id": "msg_1"}},
                {"type": "tool_use", "id": "call|fc_1", "name": "read", "input": {}, "item": {}},
            ]))
            .unwrap(),
            ..Default::default()
        });
        let mut answer = results();
        if let Message::ToolResults { results } = &mut answer {
            results[0].tool_use_id = "call|fc_1".into();
        }
        let sent = wire("claude-opus-5-6", vec![Message::user("a"), message, answer]);
        let content = sent[1]["content"].as_array().unwrap();
        assert_eq!(content.len(), 2);
        assert_eq!(content[0], json!({"type": "text", "text": "hi"}));
        let id = content[1]["id"].as_str().unwrap();
        assert!(id.starts_with("call_") && !id.contains('|'));
        assert_eq!(sent[2]["content"][0]["tool_use_id"], id);
    }

    fn assemble(events: &[Value]) -> (AssistantMessage, Vec<Delta>) {
        let mut assembler = Assembler::default();
        let mut deltas = Vec::new();
        for event in events {
            assembler.event(event.clone(), &mut |delta| deltas.push(delta));
        }
        let request = request("claude-opus-5-6", Vec::new());
        let message = assembler.finish(&request, &mut |delta| deltas.push(delta));
        (message, deltas)
    }

    fn start(index: u64, block: Value) -> Value {
        json!({"type": "content_block_start", "index": index, "content_block": block})
    }

    fn delta(index: u64, delta: Value) -> Value {
        json!({"type": "content_block_delta", "index": index, "delta": delta})
    }

    fn stop(reason: &str, usage: Value) -> Value {
        json!({"type": "message_delta", "delta": {"stop_reason": reason}, "usage": usage})
    }

    #[test]
    fn assembles_a_reply() {
        let (message, deltas) = assemble(&[
            json!({"type": "message_start", "message": {"id": "msg_1", "model": "claude-opus-5-6",
                "usage": {"input_tokens": 10, "cache_read_input_tokens": 1000, "output_tokens": 1}}}),
            start(0, json!({"type": "thinking", "thinking": "", "signature": ""})),
            delta(0, json!({"type": "thinking_delta", "thinking": "First."})),
            delta(0, json!({"type": "signature_delta", "signature": "s1"})),
            start(1, json!({"type": "thinking", "thinking": "", "signature": ""})),
            delta(1, json!({"type": "thinking_delta", "thinking": "Second."})),
            delta(1, json!({"type": "signature_delta", "signature": "s2"})),
            start(2, json!({"type": "text", "text": ""})),
            delta(2, json!({"type": "text_delta", "text": "Let me "})),
            delta(2, json!({"type": "text_delta", "text": "look."})),
            start(3, json!({"type": "tool_use", "id": "t1", "name": "read", "input": {}})),
            delta(3, json!({"type": "input_json_delta", "partial_json": "{\"path\":"})),
            delta(3, json!({"type": "input_json_delta", "partial_json": "\"a\"}"})),
            start(4, json!({"type": "tool_use", "id": "t2", "name": "read", "input": {}})),
            delta(4, json!({"type": "input_json_delta", "partial_json": "{\"path\": \"b"})),
            start(5, json!({"type": "tool_use", "id": "t3", "name": "jobs", "input": {}})),
            stop("tool_use", json!({"output_tokens": 50})),
            json!({"type": "message_stop"}),
        ]);
        assert_eq!(message.stop_reason, StopReason::ToolUse);
        assert_eq!(message.text(), "Let me look.");
        let calls = message.tool_calls();
        assert_eq!(calls[0].input, json!({"path": "a"}));
        assert_eq!(calls[1].input, json!({"INVALID_JSON": "{\"path\": \"b"}));
        assert_eq!(calls[2].input, json!({}));
        assert_eq!(
            (message.usage.input, message.usage.output, message.usage.cache_read),
            (10, 50, 1000)
        );
        assert!(message.usage.cost > 0.0);
        let thinking: String = deltas
            .iter()
            .filter_map(|delta| match delta {
                Delta::Thinking(text) => Some(text.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(thinking, "First.\n\nSecond.");
        assert!(
            matches!(&message.content[1], Block::Thinking { signature, .. } if signature == "s2")
        );
    }

    #[test]
    fn a_web_search_is_reported_once_its_words_are_known() {
        let (message, deltas) = assemble(&[
            start(
                0,
                json!({"type": "server_tool_use", "id": "srvtoolu_1", "name": "web_search", "input": {}}),
            ),
            delta(0, json!({"type": "input_json_delta", "partial_json": "{\"query\": \"rust"})),
            delta(0, json!({"type": "input_json_delta", "partial_json": " 2027\"}"})),
            json!({"type": "content_block_stop", "index": 0}),
            start(
                1,
                json!({"type": "web_search_tool_result", "tool_use_id": "srvtoolu_1", "content": []}),
            ),
            json!({"type": "content_block_stop", "index": 1}),
            stop("end_turn", json!({"output_tokens": 5})),
        ]);
        let searches: Vec<&Delta> =
            deltas.iter().filter(|delta| matches!(delta, Delta::Searched(_))).collect();
        assert!(matches!(searches[..], [Delta::Searched(query)] if query == "rust 2027"));
        // The finished reply says the same.
        let Block::Other(block) = &message.content[0] else { panic!("{message:?}") };
        assert_eq!(search_in(block).as_deref(), Some("rust 2027"));
    }

    #[test]
    fn a_fallback_keeps_only_what_the_api_takes_back() {
        let (message, deltas) = assemble(&[
            json!({"type": "message_start", "message": {"id": "m", "model": "claude-opus-4-8", "usage": {}}}),
            start(0, json!({"type": "thinking", "thinking": "", "signature": "s"})),
            start(1, json!({"type": "text", "text": "Partial"})),
            start(2, json!({"type": "tool_use", "id": "old", "name": "read", "input": {}})),
            start(
                3,
                json!({"type": "fallback", "from": {"model": "claude-opus-5-6"}, "to": {"model": "claude-opus-4-8"}}),
            ),
            start(4, json!({"type": "thinking", "thinking": "", "signature": "s2"})),
            start(5, json!({"type": "tool_use", "id": "new", "name": "read", "input": {}})),
            stop(
                "tool_use",
                json!({"iterations": [
                    {"type": "message", "model": "claude-opus-5-6", "input_tokens": 1_000_000, "output_tokens": 0},
                    {"type": "fallback_message", "model": "claude-opus-4-8", "input_tokens": 1_000_000, "output_tokens": 0},
                ]}),
            ),
            json!({"type": "message_stop"}),
        ]);
        let kinds: Vec<&str> = message.content.iter().map(Block::kind).collect();
        assert_eq!(kinds, ["text", "fallback", "thinking", "tool_use"]);
        assert_eq!(message.tool_calls()[0].id, "new");
        assert_eq!(message.model, "claude-opus-4-8");
        // Each attempt at its own price: 4 + 5 dollars.
        assert!((message.usage.cost - 9.0).abs() < 1e-9);
        assert!(
            deltas
                .iter()
                .any(|delta| matches!(delta, Delta::Notice(text) if text.contains("declined")))
        );
    }

    #[test]
    fn a_refusal_says_why() {
        let (message, _) = assemble(&[
            json!({"type": "message_delta", "delta": {"stop_reason": "refusal",
                "stop_details": {"type": "refusal", "category": "cyber", "explanation": "No."}}}),
            json!({"type": "message_stop"}),
        ]);
        assert_eq!(message.stop_reason, StopReason::Refusal);
        assert_eq!(message.detail.as_deref(), Some("No (category: cyber)"));
    }

    #[test]
    fn a_rejected_feature_is_recognized_once() {
        let mut features = ON;
        for (message, field) in [
            ("tools.0.eager_input_streaming: Extra inputs are not permitted", "eager"),
            ("thinking.adaptive.block_binding: Extra inputs are not permitted", "binding"),
            ("messages.3.output_config: Extra inputs are not permitted", "effort"),
            ("role 'system' is not supported on this model", "notes"),
            ("fallbacks: Extra inputs are not permitted", "fallbacks"),
        ] {
            assert!(features.reject(message).is_some(), "{field}");
            assert!(features.reject(message).is_none(), "{field} was already off");
        }
        assert_eq!(features.reject("max_tokens: too large"), None);
    }
}
