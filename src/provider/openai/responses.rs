//! OpenAI's Responses API. It keeps the model's reasoning between tool calls, which Chat
//! Completions does not.

use std::collections::BTreeMap;

use serde_json::{Map, Value, json};

use super::{Assemble, Features, body_error, data_url, input_text, parse_input};
use crate::{
    provider::{
        Delta, Endpoint, ProviderError, Request, Sink, anthropic::reminder, catalog::Thinking,
    },
    types::{Api, AssistantMessage, Block, Message, ResultContent, StopReason, ToolResult, Usage},
};

/// Where a block keeps the item that it came from.
const ITEM: &str = "item";

pub(super) fn render(request: &Request, endpoint: &Endpoint, features: Features) -> Value {
    let model = &*request.model;
    let developer = endpoint.quirks.developer_role;
    let role = if developer { "developer" } else { "system" };
    let mut input = vec![json!({"role": role, "content": request.prefix.system})];
    for message in &request.messages {
        match message {
            Message::User { content, .. } => {
                let parts: Vec<Value> =
                    content.iter().filter_map(|block| user_part(block, model.images)).collect();
                if !parts.is_empty() {
                    input.push(json!({"role": "user", "content": parts}));
                }
            }
            Message::Assistant(message) => assistant(message, request, features, &mut input),
            Message::ToolResults { results } => {
                input.extend(results.iter().map(|result| tool_output(result, model.images)));
            }
            Message::Note { text } if developer => {
                input.push(json!({"role": "developer", "content": text}))
            }
            Message::Note { text } => {
                input.push(json!({"role": "user", "content": reminder(text)}))
            }
            Message::Effort { .. } => {}
        }
    }
    let mut body = json!({
        "model": model.id,
        "input": input,
        "stream": true,
        // Nothing is kept on the server; the reasoning comes back encrypted instead.
        "store": false,
        "prompt_cache_key": request.conversation,
    });
    if !request.prefix.tools.is_empty() {
        body["tools"] = request
            .prefix
            .tools
            .iter()
            .map(|tool| {
                json!({
                    "type": "function",
                    "name": tool.name,
                    "description": tool.description,
                    "parameters": tool.input_schema,
                    "strict": false,
                })
            })
            .collect();
    }
    if features.encrypted && model.thinking != Thinking::None {
        body["include"] = json!(["reasoning.encrypted_content"]);
    }
    if features.reasoning && model.thinking == Thinking::Reasoning {
        let effort = request.effort.or(model.default_effort);
        let effort = effort.and_then(|effort| model.effort_name(effort));
        if features.summaries {
            body["reasoning"]["summary"] = "auto".into();
        }
        if let Some(effort) = effort {
            body["reasoning"]["effort"] = effort.into();
        }
    }
    body
}

fn user_part(block: &Block, images: bool) -> Option<Value> {
    match block {
        Block::Text { text, .. } if text.trim().is_empty() => None,
        Block::Text { text, .. } => Some(json!({"type": "input_text", "text": text})),
        Block::Image { source } if images => {
            Some(json!({"type": "input_image", "detail": "auto", "image_url": data_url(source)}))
        }
        Block::Image { .. } => {
            Some(json!({"type": "input_text", "text": "[An image, which this model cannot see.]"}))
        }
        _ => None,
    }
}

/// The item of the API that a block came from.
fn item(block: &Block) -> Option<&Value> {
    let (Block::Text { extra, .. } | Block::Thinking { extra, .. } | Block::ToolUse { extra, .. }) =
        block
    else {
        return None;
    };
    extra.get(ITEM)
}

fn assistant(
    message: &AssistantMessage,
    request: &Request,
    features: Features,
    input: &mut Vec<Value>,
) {
    // Items carry ids and encrypted reasoning that only the model they came from can use.
    let same_model = message.api == Api::Responses
        && message.provider == request.model.provider
        && message.model == request.model.id;
    // Nothing is kept there, so reasoning has to bring all that it is.
    let is_readable = |item: &Value| {
        item["type"] != "reasoning"
            || (features.encrypted && item["encrypted_content"].is_string())
            || item["content"].as_array().is_some_and(|content| !content.is_empty())
    };
    // Without its reasoning, an item with an id is refused as well.
    let as_it_was = same_model && message.content.iter().filter_map(item).all(is_readable);
    for block in &message.content {
        if as_it_was && let Some(item) = item(block) {
            input.push(item.clone());
            continue;
        }
        match block {
            Block::Text { text, .. } if !text.trim().is_empty() => {
                input.push(json!({"role": "assistant", "content": text}));
            }
            Block::ToolUse { id, name, input: arguments, .. } => input.push(json!({
                "type": "function_call",
                "call_id": id,
                "name": name,
                "arguments": input_text(arguments),
            })),
            _ => {}
        }
    }
}

fn tool_output(result: &ToolResult, images: bool) -> Value {
    let output = if images && result.has_images() {
        result
            .content
            .iter()
            .map(|part| match part {
                ResultContent::Text { text } => json!({"type": "input_text", "text": text}),
                ResultContent::Image { source } => {
                    json!({"type": "input_image", "detail": "auto", "image_url": data_url(source)})
                }
            })
            .collect()
    } else {
        let mut text = result.text();
        if result.has_images() {
            text.push_str("\n[An image, which this model cannot see.]");
        }
        Value::String(text)
    };
    json!({"type": "function_call_output", "call_id": result.tool_use_id, "output": output})
}

#[derive(Default)]
pub(super) struct Reply {
    id: Option<String>,
    /// Finished items by their place in the output.
    items: BTreeMap<u64, Value>,
    /// The call ids of items that are still streaming.
    calls: BTreeMap<u64, String>,
    usage: Value,
    status: Option<String>,
    incomplete: Option<String>,
    in_thinking: bool,
}

impl Assemble for Reply {
    fn event(&mut self, data: &str, sink: Sink<'_>) -> Result<(), ProviderError> {
        let Ok(event) = serde_json::from_str::<Value>(data) else {
            return Ok(());
        };
        let index = event["output_index"].as_u64().unwrap_or(0);
        let text = || event["delta"].as_str().unwrap_or("").to_owned();
        match event["type"].as_str().unwrap_or("") {
            "response.created" => self.id = event["response"]["id"].as_str().map(str::to_owned),
            "response.output_item.added" => {
                let item = &event["item"];
                match item["type"].as_str() {
                    Some("reasoning") => sink(Delta::ThinkingStarted),
                    Some("function_call") => {
                        let id = item["call_id"].as_str().unwrap_or("").to_owned();
                        self.calls.insert(index, id.clone());
                        let name = item["name"].as_str().unwrap_or("").to_owned();
                        sink(Delta::ToolStarted { id, name });
                    }
                    _ => {}
                }
            }
            "response.reasoning_summary_part.added" if self.in_thinking => {
                sink(Delta::Thinking("\n\n".into()));
            }
            "response.reasoning_summary_text.delta" | "response.reasoning_text.delta" => {
                self.in_thinking = true;
                sink(Delta::Thinking(text()));
            }
            "response.output_text.delta" | "response.refusal.delta" => {
                self.in_thinking = false;
                sink(Delta::Text(text()));
            }
            "response.function_call_arguments.delta" => {
                self.in_thinking = false;
                if let Some(id) = self.calls.get(&index) {
                    sink(Delta::ToolInput { id: id.clone(), json: text() });
                }
            }
            "response.output_item.done" => {
                self.items.insert(index, event["item"].clone());
            }
            "response.completed" | "response.incomplete" => {
                let response = &event["response"];
                self.usage = response["usage"].clone();
                self.status = Some(response["status"].as_str().unwrap_or("completed").to_owned());
                self.incomplete =
                    response["incomplete_details"]["reason"].as_str().map(str::to_owned);
            }
            "response.failed" => {
                let error = json!({"error": event["response"]["error"]});
                return Err(body_error(0, &error.to_string()));
            }
            "error" => return Err(body_error(0, data)),
            _ => {}
        }
        Ok(())
    }

    fn is_complete(&self) -> bool {
        self.status.is_some()
    }
}

impl Reply {
    pub(super) fn finish(self, request: &Request) -> AssistantMessage {
        let content: Vec<Block> = self.items.into_values().filter_map(block).collect();
        let has_calls = content.iter().any(|block| matches!(block, Block::ToolUse { .. }));
        let stop_reason = match (self.status.as_deref(), self.incomplete.as_deref()) {
            (Some("incomplete"), Some("content_filter")) => StopReason::Refusal,
            (Some("incomplete"), _) => StopReason::MaxTokens,
            _ if has_calls => StopReason::ToolUse,
            _ => StopReason::EndTurn,
        };
        AssistantMessage {
            content,
            api: Api::Responses,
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

fn block(item: Value) -> Option<Block> {
    let texts = |list: &Value, separator: &str| {
        let parts: Vec<&str> = list
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|part| part["text"].as_str().or_else(|| part["refusal"].as_str()))
            .collect();
        parts.join(separator)
    };
    let extra = Map::from_iter([(ITEM.to_owned(), item.clone())]);
    match item["type"].as_str()? {
        "reasoning" => {
            let mut thinking = texts(&item["summary"], "\n\n");
            if thinking.is_empty() {
                thinking = texts(&item["content"], "\n\n");
            }
            Some(Block::Thinking { thinking, signature: String::new(), extra })
        }
        "message" => Some(Block::Text { text: texts(&item["content"], ""), extra }),
        "function_call" => Some(Block::ToolUse {
            id: item["call_id"].as_str()?.to_owned(),
            name: item["name"].as_str()?.to_owned(),
            input: parse_input(item["arguments"].as_str().unwrap_or("")),
            extra,
        }),
        _ => None,
    }
}

fn read_usage(usage: &Value, request: &Request) -> Usage {
    let count = |pointer: &str| usage.pointer(pointer).and_then(Value::as_u64).unwrap_or(0);
    let cache_read = count("/input_tokens_details/cached_tokens");
    let cache_write = count("/input_tokens_details/cache_write_tokens");
    let mut out = Usage {
        input: count("/input_tokens").saturating_sub(cache_read + cache_write),
        output: count("/output_tokens"),
        cache_read,
        cache_write,
        thinking: count("/output_tokens_details/reasoning_tokens"),
        cost: 0.0,
    };
    out.cost = request.model.cost(&out, 0);
    out
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;
    use crate::{
        config::Settings,
        provider::{ErrorKind, Registry},
        session::Prefix,
        types::Effort,
    };

    const ON: Features = Features::ALL;

    fn request(model: &str, messages: Vec<Message>) -> (Request, Endpoint) {
        let registry = Registry::new(&Settings::default());
        let model = registry.resolve(model).unwrap().0;
        let endpoint =
            registry.endpoints().find(|endpoint| endpoint.name == model.provider).unwrap().clone();
        let request = Request {
            model,
            prefix: Arc::new(Prefix { system: "sys".into(), ..Prefix::default() }),
            messages,
            effort: Some(Effort::High),
            conversation: "conv".into(),
        };
        (request, endpoint)
    }

    fn sample() -> (AssistantMessage, Vec<Delta>) {
        let reasoning = json!({"type": "reasoning", "id": "rs_1", "summary": [{"type": "summary_text", "text": "Plan."}], "encrypted_content": "enc"});
        let message = json!({"type": "message", "id": "msg_1", "role": "assistant", "content": [{"type": "output_text", "text": "Hi", "annotations": []}]});
        let call = json!({"type": "function_call", "id": "fc_1", "call_id": "call_1", "name": "read", "arguments": "{\"path\":\"a\"}"});
        let mut reply = Reply::default();
        let mut deltas = Vec::new();
        for event in [
            json!({"type": "response.created", "response": {"id": "resp_1"}}),
            json!({"type": "response.output_item.added", "output_index": 0, "item": {"type": "reasoning"}}),
            json!({"type": "response.reasoning_summary_text.delta", "output_index": 0, "delta": "Plan."}),
            json!({"type": "response.output_item.done", "output_index": 0, "item": reasoning}),
            json!({"type": "response.output_text.delta", "output_index": 1, "delta": "Hi"}),
            json!({"type": "response.output_item.done", "output_index": 1, "item": message}),
            json!({"type": "response.output_item.added", "output_index": 2, "item": {"type": "function_call", "call_id": "call_1", "name": "read"}}),
            json!({"type": "response.function_call_arguments.delta", "output_index": 2, "delta": "{\"path\":\"a\"}"}),
            json!({"type": "response.output_item.done", "output_index": 2, "item": call}),
            json!({"type": "response.completed", "response": {"status": "completed", "usage": {
                "input_tokens": 100, "output_tokens": 10,
                "input_tokens_details": {"cached_tokens": 80}, "output_tokens_details": {"reasoning_tokens": 4}}}}),
        ] {
            reply.event(&event.to_string(), &mut |delta| deltas.push(delta)).unwrap();
        }
        assert!(reply.is_complete());
        (reply.finish(&request("openai/gpt-5.6-sol", Vec::new()).0), deltas)
    }

    #[test]
    fn a_reply_is_assembled_and_sent_back_unchanged() {
        let (message, deltas) = sample();
        assert_eq!(message.stop_reason, StopReason::ToolUse);
        assert_eq!(message.text(), "Hi");
        assert_eq!(message.tool_calls()[0].id, "call_1");
        assert_eq!(
            (message.usage.input, message.usage.cache_read, message.usage.thinking),
            (20, 80, 4)
        );
        assert_eq!(deltas[1], Delta::Thinking("Plan.".into()));

        let history = vec![Message::user("q"), Message::Assistant(message)];
        let (same, endpoint) = request("openai/gpt-5.6-sol", history.clone());
        let body = render(&same, &endpoint, ON);
        assert_eq!(body["input"][0]["role"], "developer");
        assert_eq!(body["input"][2]["encrypted_content"], "enc");
        assert_eq!(body["input"][4]["id"], "fc_1");
        assert_eq!(body["reasoning"], json!({"summary": "auto", "effort": "high"}));
        assert_eq!(body["store"], false);

        // Another model cannot read the reasoning or the ids.
        let (other, endpoint) = request("openai/gpt-5.5", history);
        let input = render(&other, &endpoint, ON)["input"].clone();
        assert_eq!(input[2], json!({"role": "assistant", "content": "Hi"}));
        assert!(input[3].get("id").is_none() && input[3]["call_id"] == "call_1");
        let off = Features { encrypted: false, summaries: false, ..ON };
        let body = render(&same, &endpoint, off);
        assert_eq!(body["input"].as_array().unwrap()[2..], input.as_array().unwrap()[2..]);
        assert!(body.get("include").is_none());
        assert_eq!(body["reasoning"], json!({"effort": "high"}));
    }

    #[test]
    fn reasoning_goes_back_if_it_can_be_read_there() {
        let sent = |model: &str, reasoning: Value| {
            let mut reply = Reply::default();
            for (index, item) in
                [reasoning, json!({"type": "message", "id": "msg_1", "content": [{"text": "Hi"}]})]
                    .into_iter()
                    .enumerate()
            {
                let event = json!({"type": "response.output_item.done", "output_index": index, "item": item});
                reply.event(&event.to_string(), &mut |_| {}).unwrap();
            }
            let message = reply.finish(&request(model, Vec::new()).0);
            let (request, endpoint) = request(model, vec![Message::Assistant(message)]);
            let body = render(&request, &endpoint, ON);
            let input = body["input"].as_array().unwrap()[1..].to_vec();
            (body["include"].is_array(), input.len(), input.last().unwrap()["id"] == "msg_1")
        };
        let bare = json!({"type": "reasoning", "id": "rs_1", "summary": []});
        assert_eq!(sent("openai/gpt-9", bare.clone()), (true, 1, false));
        let mut encrypted = bare.clone();
        encrypted["encrypted_content"] = "enc".into();
        assert_eq!(sent("openai/gpt-9", encrypted), (true, 2, true));
        let mut open = bare.clone();
        open["content"] = json!([{"type": "reasoning_text", "text": "Plan."}]);
        assert_eq!(sent("openai/gpt-9", open), (true, 2, true));
        // This one is known not to think.
        assert_eq!(sent("openai/gpt-4.1", bare), (false, 1, false));
    }

    #[test]
    fn failures_and_cut_off_replies_are_reported() {
        let mut reply = Reply::default();
        let failed = json!({"type": "response.failed", "response": {"error": {"code": "rate_limit_exceeded", "message": "slow"}}});
        let error = reply.event(&failed.to_string(), &mut |_| {}).unwrap_err();
        assert_eq!(error.kind, ErrorKind::RateLimit);
        assert!(!reply.is_complete());
        let incomplete = json!({"type": "response.incomplete", "response": {"status": "incomplete", "incomplete_details": {"reason": "max_output_tokens"}}});
        reply.event(&incomplete.to_string(), &mut |_| {}).unwrap();
        let (request, _) = request("openai/gpt-5.5", Vec::new());
        assert_eq!(reply.finish(&request).stop_reason, StopReason::MaxTokens);
    }
}
