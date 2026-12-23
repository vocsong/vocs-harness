//! The Chat Completions format.

use serde_json::{Map, Value, json};

use super::{Assemble, Features, body_error, data_url, input_text, parse_input};
use crate::{
    provider::{
        Delta, Endpoint, ProviderError, ReasoningStyle, Request, Sink, anthropic::reminder,
        catalog::Thinking,
    },
    types::{Api, AssistantMessage, Block, Message, ResultContent, StopReason, Usage},
    util::random_id,
};

/// The fields in which providers send reasoning.
const REASONING_FIELDS: [&str; 3] = ["reasoning_content", "reasoning", "reasoning_text"];

pub(super) fn render(request: &Request, endpoint: &Endpoint, features: Features) -> Value {
    let model = &*request.model;
    let quirks = endpoint.quirks;
    let mut messages = vec![json!({"role": "system", "content": request.prefix.system})];
    for message in &request.messages {
        match message {
            Message::User { content, .. } => {
                let parts: Vec<Value> =
                    content.iter().filter_map(|block| user_part(block, model.images)).collect();
                if !parts.is_empty() {
                    messages.push(json!({"role": "user", "content": simplify(parts)}));
                }
            }
            Message::Assistant(message) => messages.extend(assistant(message, request, endpoint)),
            Message::ToolResults { results } => {
                let mut images = Vec::new();
                for result in results {
                    let mut text = result.text();
                    for part in &result.content {
                        if let ResultContent::Image { source } = part {
                            if model.images {
                                images.push(json!({"type": "image_url", "image_url": {"url": data_url(source)}}));
                                text.push_str("\n[The image is in the next message.]");
                            } else {
                                text.push_str("\n[An image, which this model cannot see.]");
                            }
                        }
                    }
                    let text = if text.is_empty() { "(empty)" } else { text.trim_start() };
                    messages.push(json!({"role": "tool", "tool_call_id": result.tool_use_id, "content": text}));
                }
                if !images.is_empty() {
                    // Tool messages can only hold text.
                    messages.push(json!({"role": "user", "content": images}));
                }
            }
            Message::Note { text } => {
                messages.push(json!({"role": "user", "content": reminder(text)}));
            }
            // The current effort is a field of the request.
            Message::Effort { .. } => {}
        }
    }
    let mut body = json!({"model": model.id, "messages": messages, "stream": true});
    if features.usage_in_stream {
        body["stream_options"] = json!({"include_usage": true});
    }
    if !request.prefix.tools.is_empty() {
        body["tools"] = request
            .prefix
            .tools
            .iter()
            .map(|tool| {
                json!({"type": "function", "function": {
                    "name": tool.name,
                    "description": tool.description,
                    "parameters": tool.input_schema,
                }})
            })
            .collect();
    }
    if let Some(field) = quirks.max_tokens_field {
        body[field] = model.max_output.into();
    }
    if features.reasoning && model.thinking == Thinking::Reasoning {
        let effort =
            request.effort.or(model.default_effort).and_then(|effort| model.effort_name(effort));
        match quirks.reasoning {
            ReasoningStyle::Effort => {
                if let Some(effort) = effort {
                    body["reasoning_effort"] = effort.into();
                }
            }
            ReasoningStyle::Thinking => {
                body["thinking"] = json!({"type": "enabled"});
                if let Some(effort) = effort {
                    body["reasoning_effort"] = effort.into();
                }
            }
            ReasoningStyle::Nested => {
                body["reasoning"] = effort
                    .map_or_else(|| json!({"enabled": true}), |effort| json!({"effort": effort}));
            }
        }
    }
    body
}

/// Text alone goes as a string, which every provider accepts.
fn simplify(parts: Vec<Value>) -> Value {
    if parts.iter().all(|part| part["type"] == "text") {
        let texts: Vec<&str> = parts.iter().filter_map(|part| part["text"].as_str()).collect();
        texts.join("\n").into()
    } else {
        parts.into()
    }
}

fn user_part(block: &Block, images: bool) -> Option<Value> {
    match block {
        Block::Text { text, .. } if text.trim().is_empty() => None,
        Block::Text { text, .. } => Some(json!({"type": "text", "text": text})),
        Block::Image { source } if images => {
            Some(json!({"type": "image_url", "image_url": {"url": data_url(source)}}))
        }
        Block::Image { .. } => {
            Some(json!({"type": "text", "text": "[An image, which this model cannot see.]"}))
        }
        _ => None,
    }
}

fn assistant(message: &AssistantMessage, request: &Request, endpoint: &Endpoint) -> Option<Value> {
    let same_model =
        message.provider == request.model.provider && message.model == request.model.id;
    let mut out = json!({"role": "assistant", "content": message.text()});
    let mut calls = Vec::new();
    for block in &message.content {
        match block {
            Block::ToolUse { id, name, input, extra } => {
                let mut call = json!({
                    "id": id,
                    "type": "function",
                    "function": {"name": name, "arguments": input_text(input)},
                });
                // Google's signature for a call has to come back with it.
                if message.api == Api::Chat && message.provider == request.model.provider {
                    for (key, value) in extra {
                        call[key] = value.clone();
                    }
                }
                calls.push(call);
            }
            Block::Thinking { thinking, extra, .. } if same_model && message.api == Api::Chat => {
                if let Some(details) = extra.get("reasoning_details") {
                    out["reasoning_details"] = details.clone();
                } else if let Some(field) = extra.get("field").and_then(Value::as_str) {
                    out[field] = thinking.clone().into();
                }
            }
            _ => {}
        }
    }
    let needs_reasoning = endpoint.quirks.reasoning == ReasoningStyle::Thinking
        && request.model.thinking == Thinking::Reasoning;
    if needs_reasoning && out.get("reasoning_content").is_none() {
        out["reasoning_content"] = "".into();
    }
    if calls.is_empty() {
        return (!message.text().trim().is_empty()).then_some(out);
    }
    if message.text().is_empty() {
        out["content"] = Value::Null;
    }
    out["tool_calls"] = calls.into();
    Some(out)
}

/// A part of the reply under construction.
enum Part {
    Thinking { text: String, field: &'static str, details: Vec<Value> },
    Text(String),
    Call(Call),
}

#[derive(Default)]
struct Call {
    index: u64,
    id: String,
    name: String,
    arguments: String,
    extra: Map<String, Value>,
}

#[derive(Default)]
pub(super) struct Reply {
    id: Option<String>,
    parts: Vec<Part>,
    usage: Value,
    finish: Option<String>,
    done: bool,
}

impl Assemble for Reply {
    fn event(&mut self, data: &str, sink: Sink<'_>) -> Result<(), ProviderError> {
        if data.trim() == "[DONE]" {
            self.done = true;
            return Ok(());
        }
        let Ok(chunk) = serde_json::from_str::<Value>(data) else {
            return Ok(());
        };
        if chunk.get("error").is_some_and(|error| !error.is_null()) {
            let status = chunk.pointer("/error/code").and_then(Value::as_u64).unwrap_or(0);
            return Err(body_error(u16::try_from(status).unwrap_or(0), data));
        }
        if self.id.is_none() {
            self.id = chunk["id"].as_str().filter(|id| !id.is_empty()).map(str::to_owned);
        }
        if chunk["usage"].is_object() {
            self.usage = chunk["usage"].clone();
        }
        let choice = &chunk["choices"][0];
        // Moonshot reports usage here.
        if choice["usage"].is_object() {
            self.usage = choice["usage"].clone();
        }
        self.delta(&choice["delta"], sink);
        if let Some(finish) = choice["finish_reason"].as_str() {
            self.finish = Some(finish.to_owned());
        }
        Ok(())
    }

    fn is_complete(&self) -> bool {
        self.done || self.finish.is_some()
    }
}

impl Reply {
    fn delta(&mut self, delta: &Value, sink: Sink<'_>) {
        if let Some(details) = delta["reasoning_details"].as_array() {
            let (_, known) = self.thinking("reasoning", sink);
            details.iter().for_each(|detail| add_detail(known, detail));
        }
        for field in REASONING_FIELDS {
            if let Some(text) = delta[field].as_str().filter(|text| !text.is_empty()) {
                self.add_thinking(field, text, sink);
                break;
            }
        }
        match &delta["content"] {
            Value::String(text) => self.add_text(text, sink),
            // Mistral sends a list of typed parts.
            Value::Array(parts) => {
                for part in parts {
                    if let Some(text) = part["text"].as_str() {
                        self.add_text(text, sink);
                    }
                    for thought in part["thinking"].as_array().into_iter().flatten() {
                        self.add_thinking("thinking", thought["text"].as_str().unwrap_or(""), sink);
                    }
                }
            }
            _ => {}
        }
        for call in delta["tool_calls"].as_array().into_iter().flatten() {
            self.add_call(call, sink);
        }
    }

    fn thinking(&mut self, name: &'static str, sink: Sink<'_>) -> (&mut String, &mut Vec<Value>) {
        if !matches!(self.parts.last(), Some(Part::Thinking { .. })) {
            sink(Delta::ThinkingStarted);
            self.parts.push(Part::Thinking {
                text: String::new(),
                field: name,
                details: Vec::new(),
            });
        }
        match self.parts.last_mut() {
            Some(Part::Thinking { text, details, field }) => {
                *field = name;
                (text, details)
            }
            _ => unreachable!("it was added above"),
        }
    }

    fn add_thinking(&mut self, field: &'static str, text: &str, sink: Sink<'_>) {
        if text.is_empty() {
            return;
        }
        self.thinking(field, sink).0.push_str(text);
        sink(Delta::Thinking(text.to_owned()));
    }

    fn add_text(&mut self, text: &str, sink: Sink<'_>) {
        if text.is_empty() {
            return;
        }
        match self.parts.last_mut() {
            Some(Part::Text(existing)) => existing.push_str(text),
            _ => self.parts.push(Part::Text(text.to_owned())),
        }
        sink(Delta::Text(text.to_owned()));
    }

    fn add_call(&mut self, delta: &Value, sink: Sink<'_>) {
        let id = delta["id"].as_str().unwrap_or("");
        let name = delta["function"]["name"].as_str().unwrap_or("");
        let index = delta["index"].as_u64();
        let calls = self.parts.iter_mut().filter_map(|part| match part {
            Part::Call(call) => Some(call),
            _ => None,
        });
        // Some providers give every call the index 0, or none at all, but never the same id twice.
        let known = calls
            .filter(|call| index.is_none_or(|index| call.index == index))
            .last()
            .filter(|call| id.is_empty() || call.id == id);
        let call = match known {
            Some(call) => call,
            None => {
                let id =
                    if id.is_empty() { format!("call_{}", random_id(16)) } else { id.to_owned() };
                sink(Delta::ToolStarted { id: id.clone(), name: name.to_owned() });
                self.parts.push(Part::Call(Call {
                    index: index.unwrap_or(0),
                    id,
                    ..Call::default()
                }));
                match self.parts.last_mut() {
                    Some(Part::Call(call)) => call,
                    _ => unreachable!("it was added above"),
                }
            }
        };
        if call.name.is_empty() {
            call.name = name.to_owned();
        }
        if let Some(object) = delta.as_object() {
            for (key, value) in object {
                if !matches!(key.as_str(), "id" | "type" | "function" | "index") && !value.is_null()
                {
                    call.extra.insert(key.clone(), value.clone());
                }
            }
        }
        let piece = match &delta["function"]["arguments"] {
            Value::String(text) => text.clone(),
            // A few local servers send the object itself.
            value @ Value::Object(_) => value.to_string(),
            _ => String::new(),
        };
        if !piece.is_empty() {
            call.arguments.push_str(&piece);
            sink(Delta::ToolInput { id: call.id.clone(), json: piece });
        }
    }

    pub(super) fn finish(self, request: &Request) -> AssistantMessage {
        let has_calls = self.parts.iter().any(|part| matches!(part, Part::Call(_)));
        let stop_reason = match self.finish.as_deref() {
            Some("length") => StopReason::MaxTokens,
            Some("content_filter") => StopReason::Refusal,
            // Several providers say `stop` even after a tool call.
            _ if has_calls => StopReason::ToolUse,
            None | Some("stop" | "end" | "eos" | "tool_calls" | "function_call") => {
                StopReason::EndTurn
            }
            Some(other) => StopReason::Other(other.to_owned()),
        };
        let content = self
            .parts
            .into_iter()
            .map(|part| match part {
                Part::Text(text) => Block::text(text),
                Part::Thinking { text, field, details } => {
                    let mut extra = Map::new();
                    if details.is_empty() {
                        extra.insert("field".into(), field.into());
                    } else {
                        extra.insert("reasoning_details".into(), details.into());
                    }
                    Block::Thinking { thinking: text, signature: String::new(), extra }
                }
                Part::Call(call) => Block::ToolUse {
                    input: parse_input(&call.arguments),
                    id: call.id,
                    name: call.name,
                    extra: call.extra,
                },
            })
            .collect();
        AssistantMessage {
            content,
            api: Api::Chat,
            provider: request.model.provider.clone(),
            model: request.model.id.clone(),
            detail: (stop_reason == StopReason::Refusal)
                .then(|| "stopped by the provider's content filter".into()),
            stop_reason,
            usage: read_usage(&self.usage, request),
            response_id: self.id,
            container: None,
        }
    }
}

/// Adds a piece of OpenRouter's structured reasoning, which has to be sent back whole.
fn add_detail(details: &mut Vec<Value>, piece: &Value) {
    let same = |known: &&mut Value| {
        known["type"] == piece["type"]
            && piece["index"].is_number()
            && known["index"] == piece["index"]
    };
    let Some(known) = details.iter_mut().rev().find(same) else {
        details.push(piece.clone());
        return;
    };
    for (key, value) in piece.as_object().into_iter().flatten() {
        match (&mut known[key], value) {
            (Value::String(known), Value::String(more))
                if matches!(key.as_str(), "text" | "summary" | "data") =>
            {
                known.push_str(more);
            }
            (known @ Value::Null, value) => *known = value.clone(),
            _ => {}
        }
    }
}

fn read_usage(usage: &Value, request: &Request) -> Usage {
    let count = |pointer: &str| usage.pointer(pointer).and_then(Value::as_u64);
    let cache_read = count("/prompt_tokens_details/cached_tokens")
        .or_else(|| count("/prompt_cache_hit_tokens"))
        .or_else(|| count("/cached_tokens"))
        .unwrap_or(0);
    let cache_write = count("/prompt_tokens_details/cache_write_tokens").unwrap_or(0);
    let mut out = Usage {
        input: count("/prompt_tokens").unwrap_or(0).saturating_sub(cache_read + cache_write),
        output: count("/completion_tokens").unwrap_or(0),
        cache_read,
        cache_write,
        thinking: count("/completion_tokens_details/reasoning_tokens").unwrap_or(0),
        cost: 0.0,
    };
    // OpenRouter knows what it charges.
    out.cost = usage["cost"].as_f64().unwrap_or_else(|| request.model.cost(&out, 0));
    out
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;
    use crate::{
        config::Settings,
        provider::Registry,
        session::Prefix,
        types::{Effort, ToolResult, ToolSpec},
    };

    const ON: Features = Features { reasoning: true, usage_in_stream: true };

    fn request(model: &str, messages: Vec<Message>) -> (Request, Endpoint) {
        let registry = Registry::new(&Settings::default());
        let model = registry.resolve(model).unwrap().0;
        let endpoint =
            registry.endpoints().find(|endpoint| endpoint.name == model.provider).unwrap().clone();
        let request = Request {
            model,
            prefix: Arc::new(Prefix {
                system: "sys".into(),
                tools: vec![ToolSpec {
                    name: "read".into(),
                    description: "d".into(),
                    input_schema: json!({"type": "object"}),
                }],
                ..Prefix::default()
            }),
            messages,
            effort: Some(Effort::High),
            conversation: "c".into(),
        };
        (request, endpoint)
    }

    fn read(chunks: &[Value]) -> (Reply, Vec<Delta>) {
        let mut reply = Reply::default();
        let mut deltas = Vec::new();
        for chunk in chunks {
            reply.event(&chunk.to_string(), &mut |delta| deltas.push(delta)).unwrap();
        }
        (reply, deltas)
    }

    fn chunk(delta: Value) -> Value {
        json!({"id": "x", "choices": [{"index": 0, "delta": delta}]})
    }

    fn finish(reason: &str) -> Value {
        json!({"choices": [{"index": 0, "delta": {}, "finish_reason": reason}]})
    }

    #[test]
    fn reasoning_settings_follow_the_provider() {
        let body = |model| {
            let (request, endpoint) = request(model, vec![Message::user("hi")]);
            render(&request, &endpoint, ON)
        };
        assert_eq!(body("groq/openai/gpt-oss-120b")["reasoning_effort"], "high");
        assert_eq!(body("openrouter/openai/gpt-5.5")["reasoning"], json!({"effort": "high"}));
        let deepseek = body("deepseek/deepseek-v4-pro");
        assert_eq!(deepseek["thinking"], json!({"type": "enabled"}));
        assert_eq!(deepseek["max_tokens"], 384_000);
        assert!(body("ollama/llama3")["reasoning_effort"].is_null());
        assert_eq!(body("ollama/llama3")["messages"][1]["content"], "hi");
    }

    #[test]
    fn a_tool_exchange_round_trips() {
        let (reply, deltas) = read(&[
            chunk(json!({"reasoning_content": "Look"})),
            chunk(json!({"reasoning_content": " first."})),
            chunk(json!({"content": "Reading."})),
            chunk(
                json!({"tool_calls": [{"index": 0, "id": "c1", "function": {"name": "read", "arguments": "{\"pa"}}]}),
            ),
            chunk(json!({"tool_calls": [{"index": 0, "function": {"arguments": "th\":\"a\"}"}}]})),
            chunk(
                json!({"tool_calls": [{"index": 1, "id": "c2", "function": {"name": "read", "arguments": ""}}]}),
            ),
            finish("tool_calls"),
            json!({"choices": [], "usage": {"prompt_tokens": 100, "completion_tokens": 20, "prompt_cache_hit_tokens": 60}}),
        ]);
        assert!(reply.is_complete());
        assert_eq!(deltas[0], Delta::ThinkingStarted);
        let (first, _) = request("deepseek/deepseek-v4-pro", Vec::new());
        let message = reply.finish(&first);
        assert_eq!(message.stop_reason, StopReason::ToolUse);
        assert_eq!(message.tool_calls()[0].input, json!({"path": "a"}));
        assert_eq!(message.tool_calls()[1].input, json!({}));
        assert_eq!((message.usage.input, message.usage.cache_read), (40, 60));

        let results = ["c1", "c2"]
            .map(|id| ToolResult {
                tool_use_id: id.into(),
                tool_name: "read".into(),
                content: vec![ResultContent::text("data")],
                is_error: false,
                details: None,
            })
            .to_vec();
        let history =
            vec![Message::user("q"), Message::Assistant(message), Message::ToolResults { results }];
        let (same, endpoint) = request("deepseek/deepseek-v4-pro", history.clone());
        let body = render(&same, &endpoint, ON);
        let sent = body["messages"].as_array().unwrap();
        assert_eq!(sent[2]["reasoning_content"], "Look first.");
        assert_eq!(sent[2]["tool_calls"][0]["function"]["arguments"], r#"{"path":"a"}"#);
        assert_eq!(sent[3], json!({"role": "tool", "tool_call_id": "c1", "content": "data"}));
        assert_eq!(sent.len(), 5);
        // Another model gets the calls without the reasoning.
        let (other, endpoint) = request("groq/openai/gpt-oss-120b", history);
        let body = render(&other, &endpoint, ON);
        assert!(body["messages"][2].get("reasoning_content").is_none());
    }

    #[test]
    fn calls_that_share_an_index_stay_apart() {
        let signature = json!({"google": {"thought_signature": "s"}});
        let (reply, _) = read(&[
            chunk(
                json!({"tool_calls": [{"index": 0, "id": "a", "function": {"name": "read", "arguments": "{}"}, "extra_content": signature}]}),
            ),
            chunk(
                json!({"tool_calls": [{"index": 0, "id": "b", "function": {"name": "read", "arguments": "{\"x\":1}"}}]}),
            ),
            finish("stop"),
        ]);
        let (request_, endpoint) = request("google/gemini-3.8-flash", Vec::new());
        let message = reply.finish(&request_);
        assert_eq!(message.stop_reason, StopReason::ToolUse);
        assert_eq!(message.tool_calls().len(), 2);
        let (again, _) = request("google/gemini-3.8-flash", vec![Message::Assistant(message)]);
        let body = render(&again, &endpoint, ON);
        assert_eq!(body["messages"][1]["tool_calls"][0]["extra_content"], signature);
    }

    #[test]
    fn structured_reasoning_is_merged_and_sent_back() {
        let detail =
            |text: &str| json!({"type": "reasoning.text", "index": 0, "text": text, "format": "f"});
        let (reply, _) = read(&[
            chunk(json!({"reasoning": "a", "reasoning_details": [detail("a")]})),
            chunk(json!({"reasoning": "b", "reasoning_details": [detail("b")]})),
            chunk(
                json!({"reasoning_details": [{"type": "reasoning.text", "index": 0, "signature": "sig"}]}),
            ),
            chunk(json!({"content": "done"})),
            finish("stop"),
        ]);
        let (first, endpoint) = request("openrouter/openai/gpt-5.5", Vec::new());
        let message = reply.finish(&first);
        let (again, _) = request("openrouter/openai/gpt-5.5", vec![Message::Assistant(message)]);
        let body = render(&again, &endpoint, ON);
        assert_eq!(
            body["messages"][1]["reasoning_details"],
            json!([{"type": "reasoning.text", "index": 0, "text": "ab", "format": "f", "signature": "sig"}])
        );
    }

    #[test]
    fn an_error_inside_the_stream_is_an_error() {
        let mut reply = Reply::default();
        let data = r#"{"error":{"code":503,"message":"busy"}}"#;
        let error = reply.event(data, &mut |_| {}).unwrap_err();
        assert!(error.is_retryable());
        assert!(!reply.is_complete());
    }

    #[test]
    fn a_cut_off_reply_is_reported() {
        let (reply, _) = read(&[chunk(json!({"content": "half"})), finish("length")]);
        let (request, _) = request("ollama/x", Vec::new());
        assert_eq!(reply.finish(&request).stop_reason, StopReason::MaxTokens);
    }
}
