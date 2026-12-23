//! What an agent tells the program around it, and what it asks of it.

use std::{path::PathBuf, sync::Arc};

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::sync::mpsc;

use crate::{
    hooks,
    permissions::Mode,
    tools::{ToolContext, ToolOutput},
    types::{AssistantMessage, Block, Effort, Origin, ToolCall, ToolResult, Usage},
};

/// Something that happened. Every front end gets the same events, in the same order.
#[derive(Debug, Clone, Serialize)]
#[serde(tag = "type", rename_all = "snake_case", rename_all_fields = "camelCase")]
pub enum AgentEvent {
    /// The agent begins to work.
    RunStart,
    /// The agent is idle again.
    RunEnd {
        outcome: Outcome,
        /// Messages that were waiting and did not get sent.
        unsent: Vec<UserInput>,
    },
    /// A message became part of the conversation.
    UserMessage {
        entry: String,
        origin: Origin,
        content: Vec<Block>,
    },
    /// A request goes out to the model.
    ReplyStart {
        model: String,
    },
    /// The model thinks. It can take a while until the first text arrives.
    ThinkingStart,
    ThinkingDelta {
        text: String,
    },
    TextDelta {
        text: String,
    },
    /// The model writes a tool call.
    CallStart {
        id: String,
        name: String,
    },
    CallDelta {
        id: String,
        json: String,
    },
    /// The model searched the web with its provider's own search.
    WebSearch {
        query: String,
    },
    /// The complete reply. It replaces the deltas.
    ReplyEnd {
        entry: String,
        message: AssistantMessage,
    },
    /// The deltas since `reply_start` are void, and nothing of them was kept.
    ReplyDiscarded {
        reason: String,
    },
    /// A request failed and is sent again. The deltas since `reply_start` are void.
    Retry {
        attempt: u32,
        max: u32,
        delay_ms: u64,
        error: String,
    },
    /// A tool call was accepted and runs, or was refused and ends at once.
    ToolStart {
        id: String,
        name: String,
        title: String,
        input: Value,
    },
    /// The latest output of a tool that still runs.
    ToolProgress {
        id: String,
        text: String,
    },
    ToolEnd {
        id: String,
        result: ToolResult,
    },
    /// The messages that wait to be sent.
    Queue {
        steering: Vec<UserInput>,
        follow_ups: Vec<UserInput>,
    },
    CompactionStart {
        trigger: String,
    },
    CompactionEnd {
        tokens_before: u64,
        #[serde(skip_serializing_if = "Option::is_none")]
        error: Option<String>,
    },
    /// How full the context is and what the session has cost, after every reply.
    Usage {
        context_tokens: u64,
        context_limit: u64,
        total: Usage,
    },
    ModeChanged {
        mode: Mode,
    },
    ModelChanged {
        model: String,
        effort: Option<Effort>,
    },
    /// A background job started or ended.
    Job {
        id: String,
        title: String,
        running: bool,
        text: String,
    },
    /// A subagent did something.
    Subagent {
        /// The tool call that it works for.
        call: String,
        id: String,
        kind: String,
        description: String,
        event: Box<AgentEvent>,
    },
    /// The conversation moved to another point of the session. What was shown before is out of date.
    Moved {
        restored: Vec<PathBuf>,
        skipped: Vec<(PathBuf, String)>,
    },
    Notice {
        level: Level,
        text: String,
    },
    /// An extension has something to show for a while, for example in a status line. `None` takes
    /// it away again.
    Status {
        source: String,
        text: Option<String>,
    },
    /// There are other slash commands than before.
    CommandsChanged,
    /// The session has another name.
    Renamed {
        name: String,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Level {
    Info,
    Warning,
    Error,
}

/// How a run ended.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Outcome {
    /// The agent finished.
    Done,
    /// The user stopped it.
    Aborted,
    /// The user declined a tool call and wants to say something first.
    Declined,
    /// The model would not answer.
    Refused {
        reason: String,
    },
    /// A hook or an extension ended the run.
    Stopped {
        reason: String,
    },
    /// The run reached the limit on requests to the model.
    Limit {
        turns: u32,
    },
    Failed {
        error: String,
    },
}

/// A message from the user.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct UserInput {
    pub content: Vec<Block>,
    #[serde(default)]
    pub origin: Origin,
    /// What applies while the agent works on it, if it comes from a command.
    #[serde(skip)]
    pub terms: Option<Arc<Terms>>,
}

/// What the file of a command or a skill sets for as long as the agent works on it.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Terms {
    /// The command, for messages about it.
    pub from: String,
    /// Permission rules.
    pub allow: Vec<String>,
    pub deny: Vec<String>,
    pub model: Option<String>,
    pub effort: Option<Effort>,
}

impl UserInput {
    pub fn text(&self) -> String {
        let texts: Vec<&str> = self.content.iter().filter_map(Block::as_text).collect();
        texts.join("\n")
    }
}

impl<T: Into<String>> From<T> for UserInput {
    fn from(text: T) -> Self {
        Self { content: vec![Block::text(text)], ..Self::default() }
    }
}

/// A tool call that needs approval.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ApprovalRequest {
    pub call: ToolCall,
    /// The call in a few words.
    pub title: String,
    /// Why it needs approval.
    pub reason: String,
    /// Rules that would allow this and similar calls from now on.
    pub suggestions: Vec<String>,
    /// The subagent that wants it, if it is not the main agent.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub agent: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Approval {
    Once,
    /// Also allow these rules from now on.
    Always {
        rules: Vec<String>,
        scope: Scope,
    },
    Decline {
        /// What the user wants instead, for the model.
        feedback: Option<String>,
        /// End the run, so that the user can say something.
        stop: bool,
    },
}

/// How long an approval lasts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Scope {
    Session,
    /// Saved in the project's settings for this machine.
    Project,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Question {
    pub question: String,
    #[serde(default)]
    pub options: Vec<Choice>,
    /// Several options can be chosen.
    #[serde(default)]
    pub multiple: bool,
    /// Only the options are answers. Otherwise the user can answer in their own words, too.
    #[serde(default)]
    pub closed: bool,
}

impl Question {
    /// Whether this can be the answer.
    pub fn accepts(&self, answer: &str) -> bool {
        let is_option = |answer: &str| self.options.iter().any(|option| option.label == answer);
        !self.is_closed()
            || is_option(answer)
            || (self.multiple && answer.split(", ").all(is_option))
    }

    pub fn is_closed(&self) -> bool {
        self.closed && !self.options.is_empty()
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Choice {
    pub label: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum PlanReview {
    /// Go ahead, in this mode.
    Approve(Mode),
    Decline {
        feedback: Option<String>,
    },
}

/// The program around an agent, as far as the agent has questions for it.
#[async_trait]
pub trait Frontend: Send + Sync {
    /// Whether someone is there to answer. If not, whatever needs approval is refused.
    fn can_ask(&self) -> bool;

    /// Whether the agent may start to work on its own when a background job ends.
    fn wakes_up(&self) -> bool {
        self.can_ask()
    }

    /// What the model has to know about this front end, for example that nobody can answer.
    fn note(&self) -> Option<&'static str> {
        None
    }

    async fn approve(&self, request: ApprovalRequest) -> Approval;

    /// Returns `None` if the user does not want to answer.
    async fn ask(&self, question: Question) -> Option<String>;

    async fn review_plan(&self, plan: String) -> PlanReview;
}

/// For runs without anyone to ask.
pub struct Unattended;

#[async_trait]
impl Frontend for Unattended {
    fn can_ask(&self) -> bool {
        false
    }

    fn note(&self) -> Option<&'static str> {
        Some(
            "Nobody is there to answer questions in this run. The program ends with your final answer, which also stops background jobs, so wait for those whose result you need.",
        )
    }

    async fn approve(&self, _: ApprovalRequest) -> Approval {
        Approval::Decline { feedback: None, stop: false }
    }

    async fn ask(&self, _: Question) -> Option<String> {
        None
    }

    async fn review_plan(&self, _: String) -> PlanReview {
        PlanReview::Decline { feedback: None }
    }
}

/// Sends all events to a channel, from the first one on.
pub struct Forward(pub mpsc::UnboundedSender<AgentEvent>);

impl Interceptor for Forward {
    fn observe(&self, event: &AgentEvent) {
        let _ = self.0.send(event.clone());
    }
}

/// Takes part in what an agent does. Extensions use this.
#[async_trait]
pub trait Interceptor: Send + Sync {
    /// Can block or change a tool call, like a `PreToolUse` hook.
    async fn before_tool(&self, _call: &ToolCall) -> hooks::Outcome {
        hooks::Outcome::default()
    }

    /// Can change the result of a tool call.
    async fn after_tool(&self, _call: &ToolCall, _output: &mut ToolOutput, _cx: &ToolContext) {}

    /// Can block or change a prompt, or add context to it.
    async fn before_prompt(&self, _text: &str) -> hooks::Outcome {
        hooks::Outcome::default()
    }

    /// Gets every event of the main agent, in order. It must return at once and not call the
    /// agent, which can be locked at this point.
    fn observe(&self, _event: &AgentEvent) {}
}
