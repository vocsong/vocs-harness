//! The past of a session as events, for a front end that begins to show it.

use std::{
    collections::HashMap,
    path::Path,
    sync::{Arc, Weak},
};

use serde_json::json;

use super::{
    AgentEvent, Inner, UserInput, calls,
    tools::{AgentTool, AskUser, ExitPlan},
};
use crate::{
    proc::Shell,
    provider::anthropic::search_in,
    session::{EntryKind, Session},
    tools::{ToolBox, ToolOutput},
    types::{AssistantMessage, Block, Message, Origin, ToolCall},
    util::lock,
};

const SHELL: &str = "I ran this command myself:\n$ ";

/// What the model hears about a command of the user.
pub(super) fn shell_message(command: &str, output: &str) -> UserInput {
    let text = format!("{SHELL}{command}\n\n{output}");
    UserInput { content: vec![Block::text(text)], origin: Origin::Shell, terms: None }
}

/// The events of such a command.
fn replay_shell(entry: &str, message: &str, events: &mut Vec<AgentEvent>) {
    let message = message.strip_prefix(SHELL).unwrap_or(message);
    let (command, output) = message.split_once("\n\n").unwrap_or((message, ""));
    events.push(AgentEvent::ToolStart {
        id: entry.to_owned(),
        name: "shell".into(),
        title: command.to_owned(),
        input: json!({"command": command}),
    });
    let result = calls::result(entry, "shell", ToolOutput::text(output));
    events.push(AgentEvent::ToolEnd { id: entry.to_owned(), result });
}

impl Inner {
    pub(super) fn history(&self) -> Vec<AgentEvent> {
        events(&lock(&self.session), &self.tools(), &self.cwd)
    }
}

/// The past of a saved session, without an agent for it.
pub fn past(session: &Session) -> Vec<AgentEvent> {
    // These only describe calls. Tools of servers and extensions are described by their arguments.
    let mut tools = ToolBox::builtin(&Shell::find(None));
    tools.add(Arc::new(AgentTool::new(Weak::new())));
    tools.add(Arc::new(AskUser::new(Weak::new())));
    tools.add(Arc::new(ExitPlan::new(Weak::new())));
    events(session, &tools, &session.header.cwd)
}

/// What a user saw on the way to this point of the session: messages, replies, tool calls and
/// summaries. What the harness told the model is left out.
fn events(session: &Session, tools: &ToolBox, cwd: &Path) -> Vec<AgentEvent> {
    let mut events = Vec::new();
    let mut calls: HashMap<String, ToolCall> = HashMap::new();
    for entry in session.current_path() {
        match &entry.kind {
            EntryKind::Message {
                message: message @ Message::User { origin: Origin::Shell, .. },
            } => {
                replay_shell(&entry.id, &message.text(), &mut events);
            }
            EntryKind::Message { message: Message::User { content, origin } }
                if origin.is_human() =>
            {
                events.push(AgentEvent::UserMessage {
                    entry: entry.id.clone(),
                    origin: *origin,
                    content: content.clone(),
                });
            }
            EntryKind::Message { message: Message::Assistant(reply) } => {
                calls.extend(reply.tool_calls().into_iter().map(|call| (call.id.clone(), call)));
                replay(&entry.id, reply, &mut events);
            }
            EntryKind::Message { message: Message::ToolResults { results } } => {
                for result in results {
                    let id = result.tool_use_id.clone();
                    if let Some(call) = calls.remove(&id) {
                        events.push(calls::describe(tools, cwd, &call));
                        events.push(AgentEvent::ToolEnd { id, result: result.clone() });
                    }
                }
            }
            EntryKind::Compaction { trigger, tokens_before, .. } => {
                events.push(AgentEvent::CompactionStart { trigger: trigger.clone() });
                events
                    .push(AgentEvent::CompactionEnd { tokens_before: *tokens_before, error: None });
            }
            _ => {}
        }
    }
    events
}

/// The events of a reply as if it arrived again.
fn replay(entry: &str, reply: &AssistantMessage, events: &mut Vec<AgentEvent>) {
    events.push(AgentEvent::ReplyStart { model: format!("{}/{}", reply.provider, reply.model) });
    for block in &reply.content {
        match block {
            Block::Thinking { thinking, .. } if !thinking.is_empty() => {
                let goes_on = matches!(events.last(), Some(AgentEvent::ThinkingDelta { .. }));
                let gap = if goes_on { "\n\n" } else { "" };
                events.push(AgentEvent::ThinkingStart);
                events.push(AgentEvent::ThinkingDelta { text: format!("{gap}{thinking}") });
            }
            Block::Text { text, .. } if !text.is_empty() => {
                events.push(AgentEvent::TextDelta { text: text.clone() });
            }
            Block::Other(block) => {
                events.extend(search_in(block).map(|query| AgentEvent::WebSearch { query }));
            }
            _ => {}
        }
    }
    events.push(AgentEvent::ReplyEnd { entry: entry.to_owned(), message: reply.clone() });
}
