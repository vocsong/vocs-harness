//! Conversation types shared by every part of the harness.
//!
//! [`Block`] uses the Anthropic wire shape and keeps fields and block types it does not know, so a
//! reply can be sent back exactly as it arrived. Current Claude models reject a conversation whose
//! earlier turns were changed.

use std::fmt;

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

/// One block of message content.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Block {
    Text {
        text: String,
        #[serde(flatten)]
        extra: Map<String, Value>,
    },
    Thinking {
        thinking: String,
        #[serde(default)]
        signature: String,
        #[serde(flatten)]
        extra: Map<String, Value>,
    },
    ToolUse {
        id: String,
        name: String,
        input: Value,
        #[serde(flatten)]
        extra: Map<String, Value>,
    },
    Image {
        source: ImageSource,
    },
    /// Any other block, kept as received: redacted thinking, fallback markers, server tools.
    #[serde(untagged)]
    Other(Value),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImageSource {
    #[serde(rename = "type")]
    pub kind: String,
    pub media_type: String,
    pub data: String,
}

impl ImageSource {
    pub fn base64(media_type: impl Into<String>, data: impl Into<String>) -> Self {
        Self { kind: "base64".into(), media_type: media_type.into(), data: data.into() }
    }
}

impl Block {
    pub fn text(text: impl Into<String>) -> Self {
        Self::Text { text: text.into(), extra: Map::new() }
    }

    pub fn tool_use(id: impl Into<String>, name: impl Into<String>, input: Value) -> Self {
        Self::ToolUse { id: id.into(), name: name.into(), input, extra: Map::new() }
    }

    /// The wire name of the block type.
    pub fn kind(&self) -> &str {
        match self {
            Self::Text { .. } => "text",
            Self::Thinking { .. } => "thinking",
            Self::ToolUse { .. } => "tool_use",
            Self::Image { .. } => "image",
            Self::Other(value) => value.get("type").and_then(Value::as_str).unwrap_or(""),
        }
    }

    fn field(&self, name: &str) -> Option<&str> {
        let Self::Other(value) = self else { return None };
        value.get(name)?.as_str()
    }

    /// The id of a call that the provider runs itself, such as a web search.
    pub fn server_call(&self) -> Option<&str> {
        self.field("id").filter(|_| matches!(self.kind(), "server_tool_use" | "mcp_tool_use"))
    }

    /// The call that this part of a reply has the result of.
    pub fn answered_call(&self) -> Option<&str> {
        self.field("tool_use_id")
    }

    /// The code that this call came from, if the model did not make it directly.
    pub fn caller(&self) -> Option<&str> {
        let Self::Other(value) = self else { return None };
        value.get("caller")?.get("tool_id")?.as_str()
    }

    pub fn is_thinking(&self) -> bool {
        matches!(self.kind(), "thinking" | "redacted_thinking")
    }

    pub fn as_text(&self) -> Option<&str> {
        match self {
            Self::Text { text, .. } => Some(text),
            _ => None,
        }
    }
}

/// A tool call requested by the model.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolCall {
    pub id: String,
    pub name: String,
    pub input: Value,
}

/// What a tool sends back: text or an image.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ResultContent {
    Text { text: String },
    Image { source: ImageSource },
}

impl ResultContent {
    pub fn text(text: impl Into<String>) -> Self {
        Self::Text { text: text.into() }
    }
}

/// The result of one tool call, as stored and as sent to the model.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolResult {
    pub tool_use_id: String,
    pub tool_name: String,
    pub content: Vec<ResultContent>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub is_error: bool,
    /// Extra data for front ends, such as a diff. The model never sees it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub details: Option<Value>,
}

impl ToolResult {
    /// The text parts, joined with newlines.
    pub fn text(&self) -> String {
        join_text(&self.content)
    }

    pub fn has_images(&self) -> bool {
        self.content.iter().any(|part| matches!(part, ResultContent::Image { .. }))
    }
}

pub fn join_text(content: &[ResultContent]) -> String {
    let parts: Vec<&str> = content
        .iter()
        .filter_map(|part| match part {
            ResultContent::Text { text } => Some(text.as_str()),
            ResultContent::Image { .. } => None,
        })
        .collect();
    parts.join("\n")
}

/// Where a user-role message came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Origin {
    /// Typed by the user, or passed on the command line.
    #[default]
    Prompt,
    /// Sent while the agent was working.
    Steer,
    /// Queued until the agent would otherwise stop.
    FollowUp,
    /// Per-session facts and project instructions, added by the harness.
    Context,
    /// The summary that starts a compacted context.
    Summary,
    /// A shell command that the user ran with `!`.
    Shell,
    /// Added by a hook, an extension or the harness itself.
    System,
}

impl Origin {
    /// Whether a person wrote this message.
    pub fn is_human(self) -> bool {
        matches!(self, Self::Prompt | Self::Steer | Self::FollowUp)
    }
}

/// One turn of the conversation.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "role", rename_all = "snake_case")]
pub enum Message {
    User {
        content: Vec<Block>,
        #[serde(default)]
        origin: Origin,
    },
    Assistant(AssistantMessage),
    ToolResults {
        results: Vec<ToolResult>,
    },
    /// Text from the harness itself, sent with operator authority where the model supports it.
    /// It must never hold tool output or other text that someone else could have written.
    Note {
        text: String,
    },
    /// An effort change that applies from the next user message on.
    Effort {
        level: Effort,
    },
}

impl Message {
    pub fn user(text: impl Into<String>) -> Self {
        Self::User { content: vec![Block::text(text)], origin: Origin::Prompt }
    }

    pub fn user_from(origin: Origin, text: impl Into<String>) -> Self {
        Self::User { content: vec![Block::text(text)], origin }
    }

    pub fn note(text: impl Into<String>) -> Self {
        Self::Note { text: text.into() }
    }

    /// The visible text of the message.
    pub fn text(&self) -> String {
        match self {
            Self::User { content, .. } => blocks_text(content),
            Self::Assistant(message) => message.text(),
            Self::ToolResults { results } => {
                let texts: Vec<String> = results.iter().map(ToolResult::text).collect();
                texts.join("\n")
            }
            Self::Note { text } => text.clone(),
            Self::Effort { .. } => String::new(),
        }
    }

    /// How many images there are in it.
    pub fn images(&self) -> usize {
        match self {
            Self::User { content, .. } => {
                content.iter().filter(|block| matches!(block, Block::Image { .. })).count()
            }
            Self::ToolResults { results } => {
                let parts = results.iter().flat_map(|result| &result.content);
                parts.filter(|part| matches!(part, ResultContent::Image { .. })).count()
            }
            _ => 0,
        }
    }

    pub fn has_images(&self) -> bool {
        self.images() > 0
    }

    /// Puts a text in the place of every image.
    pub fn leave_out_images(&mut self, reason: &str) {
        let text = format!("[An image was here, but it could not be sent: {reason}]");
        match self {
            Self::User { content, .. } => {
                for block in content.iter_mut().filter(|block| matches!(block, Block::Image { .. }))
                {
                    *block = Block::text(&text);
                }
            }
            Self::ToolResults { results } => {
                for part in results.iter_mut().flat_map(|result| &mut result.content) {
                    if matches!(part, ResultContent::Image { .. }) {
                        *part = ResultContent::text(&text);
                    }
                }
            }
            _ => {}
        }
    }
}

fn blocks_text(content: &[Block]) -> String {
    let parts: Vec<&str> = content.iter().filter_map(Block::as_text).collect();
    parts.join("\n")
}

/// The wire format that a reply came in. Its thinking and extra fields only make sense there.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Api {
    /// The Claude Messages API.
    #[default]
    Anthropic,
    /// OpenAI's Chat Completions, which many providers copy.
    Chat,
    /// OpenAI's Responses API.
    Responses,
}

/// A complete or interrupted reply from a model.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct AssistantMessage {
    pub content: Vec<Block>,
    #[serde(default)]
    pub api: Api,
    pub provider: String,
    pub model: String,
    pub stop_reason: StopReason,
    #[serde(default)]
    pub usage: Usage,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub response_id: Option<String>,
    /// Why the reply ended early, for a refusal or an error.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    /// Where the provider ran code for the reply.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub container: Option<Box<Container>>,
}

/// A place at the provider that keeps the files of code that the model ran there.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Container {
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<String>,
}

impl AssistantMessage {
    /// The visible text. Neighbouring text blocks are one passage, split only to carry citations;
    /// anything between two text blocks starts a new paragraph.
    pub fn text(&self) -> String {
        let mut out = String::new();
        let mut follows_text = true;
        for block in &self.content {
            match block.as_text() {
                Some(text) => {
                    if !follows_text && !out.is_empty() && !text.is_empty() {
                        out.push_str("\n\n");
                    }
                    out.push_str(text);
                    follows_text = true;
                }
                None => follows_text = false,
            }
        }
        out
    }

    pub fn tool_calls(&self) -> Vec<ToolCall> {
        self.content
            .iter()
            .filter_map(|block| match block {
                Block::ToolUse { id, name, input, .. } => {
                    Some(ToolCall { id: id.clone(), name: name.clone(), input: input.clone() })
                }
                _ => None,
            })
            .collect()
    }

    /// Calls that the provider runs itself and that have no result in this reply.
    pub fn open_server_calls(&self) -> impl Iterator<Item = &str> {
        let has_result = |id: &str| {
            let mut results = self.content.iter().filter_map(Block::answered_call);
            results.any(|answered| answered == id)
        };
        self.content.iter().filter_map(Block::server_call).filter(move |id| !has_result(id))
    }

    /// Whether the provider goes on with this reply when it gets the next request. Nothing but
    /// tool results may come before that.
    pub fn goes_on(&self) -> bool {
        match self.stop_reason {
            StopReason::PauseTurn => true,
            StopReason::ToolUse => self.open_server_calls().next().is_some(),
            _ => false,
        }
    }

    /// Whether the reply holds nothing worth keeping: no text, tool call or other visible block.
    pub fn is_empty(&self) -> bool {
        self.content.iter().all(|block| match block {
            Block::Text { text, .. } => text.trim().is_empty(),
            block => block.is_thinking() || block.kind() == "fallback",
        })
    }
}

/// The answer at the end of a conversation. If the last reply went on where another one was cut
/// off or paused, they belong together.
pub fn last_answer<'a, I>(messages: I) -> String
where
    I: IntoIterator<Item = &'a Message, IntoIter: DoubleEndedIterator>,
{
    let mut answer: Option<String> = None;
    for message in messages.into_iter().rev() {
        let reply = match message {
            Message::Assistant(reply) => reply,
            // What the harness says in between only asks for the rest.
            Message::Note { .. } | Message::Effort { .. } => continue,
            _ if answer.is_none() => continue,
            _ => break,
        };
        let text = reply.text();
        answer = Some(match (answer, &reply.stop_reason) {
            (None, _) => text,
            (Some(rest), StopReason::MaxTokens | StopReason::ContextExceeded) => text + &rest,
            (Some(rest), StopReason::PauseTurn) if text.is_empty() || rest.is_empty() => {
                text + &rest
            }
            (Some(rest), StopReason::PauseTurn) => format!("{text}\n\n{rest}"),
            (Some(rest), _) => return rest,
        });
    }
    answer.unwrap_or_default()
}

/// Why a reply ended.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StopReason {
    #[default]
    EndTurn,
    ToolUse,
    MaxTokens,
    PauseTurn,
    Refusal,
    SchemaEnforcementFailed,
    /// The prompt and the reply together filled the context window.
    #[serde(rename = "model_context_window_exceeded")]
    ContextExceeded,
    /// The user stopped it.
    Aborted,
    #[serde(untagged)]
    Other(String),
}

impl StopReason {
    pub fn parse(value: &str) -> Self {
        serde_json::from_value(Value::String(value.to_owned())).unwrap_or(Self::EndTurn)
    }
}

/// How hard the model should work.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Effort {
    Low,
    Medium,
    High,
    Xhigh,
    Max,
}

impl Effort {
    pub const ALL: [Self; 5] = [Self::Low, Self::Medium, Self::High, Self::Xhigh, Self::Max];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Low => "low",
            Self::Medium => "medium",
            Self::High => "high",
            Self::Xhigh => "xhigh",
            Self::Max => "max",
        }
    }
}

impl fmt::Display for Effort {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl std::str::FromStr for Effort {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, String> {
        Self::ALL
            .into_iter()
            .find(|effort| effort.as_str() == value.to_ascii_lowercase())
            .ok_or_else(|| {
                format!("unknown effort \"{value}\" (use low, medium, high, xhigh or max)")
            })
    }
}

/// Tokens and cost of one or more requests.
#[derive(Debug, Clone, Copy, PartialEq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Usage {
    /// Input tokens that were neither read from nor written to the cache.
    pub input: u64,
    pub output: u64,
    pub cache_read: u64,
    pub cache_write: u64,
    /// The part of `output` that was thinking, where the provider reports it.
    #[serde(skip_serializing_if = "is_zero")]
    pub thinking: u64,
    /// In US dollars, from the model catalog. Zero when the price is unknown.
    pub cost: f64,
}

fn is_zero(value: &u64) -> bool {
    *value == 0
}

impl Usage {
    /// The size of the prompt.
    pub fn prompt_tokens(&self) -> u64 {
        self.input + self.cache_read + self.cache_write
    }

    /// The size of the conversation after this reply.
    pub fn context_tokens(&self) -> u64 {
        self.prompt_tokens() + self.output
    }

    /// What was added since an earlier total.
    pub fn since(&self, earlier: &Self) -> Self {
        Self {
            input: self.input.saturating_sub(earlier.input),
            output: self.output.saturating_sub(earlier.output),
            cache_read: self.cache_read.saturating_sub(earlier.cache_read),
            cache_write: self.cache_write.saturating_sub(earlier.cache_write),
            thinking: self.thinking.saturating_sub(earlier.thinking),
            cost: (self.cost - earlier.cost).max(0.0),
        }
    }

    pub fn add(&mut self, other: &Self) {
        self.input += other.input;
        self.output += other.output;
        self.cache_read += other.cache_read;
        self.cache_write += other.cache_write;
        self.thinking += other.thinking;
        self.cost += other.cost;
    }
}

/// A tool as the model sees it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolSpec {
    pub name: String,
    pub description: String,
    pub input_schema: Value,
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn round_trip(value: Value) -> Value {
        let block: Block = serde_json::from_value(value).unwrap();
        serde_json::to_value(block).unwrap()
    }

    #[test]
    fn blocks_keep_unknown_fields_and_types() {
        for value in [
            json!({"type": "text", "text": "hi", "citations": null}),
            json!({"type": "thinking", "thinking": "", "signature": "abc", "future": 1}),
            json!({"type": "redacted_thinking", "data": "xyz"}),
            json!({"type": "tool_use", "id": "t1", "name": "read", "input": {"b": 1, "a": 2.50}, "caller": {"type": "direct"}}),
            json!({"type": "fallback", "from": {"model": "a"}, "to": {"model": "b"}}),
        ] {
            assert_eq!(round_trip(value.clone()), value);
        }
    }

    #[test]
    fn tool_input_keeps_its_key_order() {
        let text = r#"{"type":"tool_use","id":"t","name":"n","input":{"z":1,"a":2}}"#;
        let block: Block = serde_json::from_str(text).unwrap();
        assert!(serde_json::to_string(&block).unwrap().contains(r#"{"z":1,"a":2}"#));
    }

    #[test]
    fn unknown_stop_reasons_survive() {
        assert_eq!(StopReason::parse("end_turn"), StopReason::EndTurn);
        assert_eq!(StopReason::parse("model_context_window_exceeded"), StopReason::ContextExceeded);
        assert_eq!(StopReason::parse("something_new"), StopReason::Other("something_new".into()));
    }

    #[test]
    fn text_blocks_join_unless_something_is_between_them() {
        let thinking = json!({"type": "thinking", "thinking": "", "signature": "s"});
        let message = AssistantMessage {
            content: vec![
                Block::text("One, "),
                Block::text("two."),
                serde_json::from_value(thinking).unwrap(),
                Block::text("Three."),
            ],
            ..Default::default()
        };
        assert_eq!(message.text(), "One, two.\n\nThree.");
    }

    #[test]
    fn a_reply_with_only_thinking_is_empty() {
        let mut message = AssistantMessage {
            content: vec![
                serde_json::from_value(json!({"type": "redacted_thinking", "data": "x"})).unwrap(),
                Block::text("  "),
            ],
            ..Default::default()
        };
        assert!(message.is_empty());
        message.content.push(Block::tool_use("1", "read", json!({})));
        assert!(!message.is_empty());
    }
}
