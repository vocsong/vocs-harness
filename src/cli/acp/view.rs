//! Turns what the agent does into updates for the client.

use std::{
    collections::{HashMap, VecDeque},
    path::PathBuf,
};

use serde_json::{Value, json};

use super::convert::{self, Client, text, text_block};
use crate::{
    agent::{AgentEvent, Level, UserInput},
    cli::input::attached,
    types::{Block, Message},
    util::{first_line, format_tokens, random_id},
};

const MESSAGE: &str = "agent_message_chunk";
const THOUGHT: &str = "agent_thought_chunk";

/// How many of a subagent's latest steps its call shows.
const STEPS: usize = 6;

/// A tool call that has not ended.
#[derive(Default)]
struct Call {
    /// Whether the model is still writing it.
    arrives: bool,
    input: Value,
    /// What the subagent behind it did last.
    steps: VecDeque<String>,
}

/// What the client has seen, because that decides how the next event is put.
pub struct View {
    client: Client,
    cwd: PathBuf,
    out: Vec<Value>,
    calls: HashMap<String, Call>,
    /// The reply that arrives now, as a message.
    message: String,
    /// Whether the client saw text of it.
    spoke: bool,
    /// The kind and message of the last chunk, unless a tool call came after it.
    last: Option<(&'static str, String)>,
    /// The compaction that is going on, and what caused it.
    compaction: (String, String),
    running: bool,
    /// The prompts that the client waits for.
    prompts: usize,
    /// Messages of the harness for the user. They wait for the next turn, because some clients
    /// show nothing between turns.
    waiting: Vec<String>,
}

impl View {
    pub fn new(client: Client, cwd: PathBuf) -> Self {
        Self {
            client,
            cwd,
            out: Vec::new(),
            calls: HashMap::new(),
            message: random_id(16),
            spoke: false,
            last: None,
            compaction: Default::default(),
            running: false,
            prompts: 0,
            waiting: Vec::new(),
        }
    }

    /// The client begins or ends to wait for the answer to a prompt.
    pub fn prompt(&mut self, begins: bool) -> Vec<Value> {
        if begins {
            self.prompts += 1;
            // The client shows the prompt here.
            self.last = None;
        } else {
            self.prompts = self.prompts.saturating_sub(1);
        }
        self.flush_waiting();
        std::mem::take(&mut self.out)
    }

    /// A message to the user that is not from the model.
    pub fn say(&mut self, text: &str) -> Vec<Value> {
        self.chunk(MESSAGE, &random_id(16), text);
        std::mem::take(&mut self.out)
    }

    /// The client gets a question about a call. It can be one of a subagent, which it does not know
    /// yet.
    pub fn asked(&mut self, id: &str) {
        self.calls.entry(id.to_owned()).or_default();
        self.last = None;
    }

    pub fn event(&mut self, event: &AgentEvent) -> Vec<Value> {
        self.take(event);
        std::mem::take(&mut self.out)
    }

    fn take(&mut self, event: &AgentEvent) {
        match event {
            AgentEvent::RunStart => {
                self.running = true;
                self.flush_waiting();
            }
            AgentEvent::RunEnd { .. } => self.running = false,
            AgentEvent::UserMessage { content, .. } => self.user_message(content),
            AgentEvent::ReplyStart { .. } => self.new_reply(),
            AgentEvent::ThinkingDelta { text } => {
                let message = self.message.clone();
                self.chunk(THOUGHT, &message, text);
            }
            AgentEvent::TextDelta { text } => {
                self.spoke = true;
                let message = self.message.clone();
                self.chunk(MESSAGE, &message, text);
            }
            AgentEvent::WebSearch { query } => {
                self.last = None;
                self.out.push(json!({
                    "sessionUpdate": "tool_call",
                    "toolCallId": random_id(16),
                    "title": format!("Search the web for {query}"),
                    "kind": "fetch",
                    "status": "completed",
                    "rawInput": {"query": query},
                }));
            }
            AgentEvent::CallStart { id, name } => {
                let mut call = convert::call(id, name, "", &json!({}), &self.cwd);
                call["status"] = "pending".into();
                self.show_call(id, call).arrives = true;
            }
            AgentEvent::ReplyDiscarded { .. } => {
                self.void_reply("[This part of the reply was taken back.]");
            }
            AgentEvent::Retry { attempt, max, error, .. } => {
                self.void_reply("[The reply broke off here and starts again.]");
                self.new_reply();
                let problem = format!("{error} Trying again ({attempt} of {max}).");
                if self.client.notices {
                    self.notice(Level::Warning, &problem);
                } else {
                    self.think(&problem);
                }
            }
            AgentEvent::ToolStart { id, name, title, input } => {
                let mut call = convert::call(id, name, title, input, &self.cwd);
                call["status"] = "in_progress".into();
                let known = self.show_call(id, call);
                (known.arrives, known.input) = (false, input.clone());
            }
            AgentEvent::ToolProgress { id, text } => self.show_output(id, text),
            AgentEvent::ToolEnd { id, result } => {
                let call = self.calls.remove(id).unwrap_or_default();
                let mut end = convert::call_end(id, &call.input, result);
                end["sessionUpdate"] = "tool_call_update".into();
                self.out.push(end);
            }
            AgentEvent::Subagent { call, event, .. } => self.subagent(call, event),
            AgentEvent::CompactionStart { trigger } => {
                self.compaction = (random_id(16), trigger.clone());
                if self.client.compaction {
                    self.compaction_update("in_progress", None);
                } else {
                    self.think("Summarizing the conversation to make room …");
                }
            }
            AgentEvent::CompactionEnd { tokens_before, error } => {
                self.compaction_end(*tokens_before, error.as_deref());
            }
            AgentEvent::Usage { context_tokens, context_limit, total } => {
                let mut update = json!({
                    "sessionUpdate": "usage_update",
                    "used": context_tokens,
                    "size": context_limit,
                });
                // Zero means that the price is not known.
                if total.cost > 0.0 {
                    update["cost"] = json!({"amount": total.cost, "currency": "USD"});
                }
                self.out.push(update);
            }
            AgentEvent::Job { running: false, text, .. } => self.notice(Level::Info, text),
            AgentEvent::Notice { level, text } => self.notice(*level, text),
            _ => {}
        }
    }

    fn chunk(&mut self, kind: &'static str, message: &str, text: &str) {
        // Clients that do not tell messages apart would run them together.
        let gap = match &self.last {
            Some((last, other)) if *last == kind && other != message => "\n\n",
            _ => "",
        };
        self.last = Some((kind, message.to_owned()));
        self.out.push(json!({
            "sessionUpdate": kind,
            "messageId": message,
            "content": text_block(&format!("{gap}{text}")),
        }));
    }

    /// Something about the work itself that belongs in the background.
    fn think(&mut self, text: &str) {
        self.chunk(THOUGHT, &random_id(16), text);
    }

    fn user_message(&mut self, content: &[Block]) {
        let message = random_id(16);
        self.last = None;
        for block in convert::user_blocks(content, &self.cwd) {
            self.out.push(json!({
                "sessionUpdate": "user_message_chunk",
                "messageId": message,
                "content": block,
            }));
        }
    }

    fn new_reply(&mut self) {
        self.message = random_id(16);
        self.spoke = false;
    }

    /// The client cannot take text back, so it is told that it no longer counts.
    fn void_reply(&mut self, remark: &str) {
        if std::mem::take(&mut self.spoke) {
            let message = self.message.clone();
            self.chunk(MESSAGE, &message, &format!("\n\n{remark}"));
        }
        let void: Vec<String> =
            self.calls.iter().filter(|(_, call)| call.arrives).map(|(id, _)| id.clone()).collect();
        for id in void {
            self.calls.remove(&id);
            self.out.push(json!({
                "sessionUpdate": "tool_call_update",
                "toolCallId": id,
                "status": "failed",
                "content": [text("The reply broke off before this call was complete.")],
            }));
        }
    }

    fn show_call(&mut self, id: &str, mut call: Value) -> &mut Call {
        let known = self.calls.contains_key(id);
        call["sessionUpdate"] = if known { "tool_call_update" } else { "tool_call" }.into();
        if !known {
            self.last = None;
        }
        self.out.push(call);
        self.calls.entry(id.to_owned()).or_default()
    }

    fn show_output(&mut self, id: &str, output: &str) {
        if self.calls.contains_key(id) {
            self.out.push(json!({
                "sessionUpdate": "tool_call_update",
                "toolCallId": id,
                "content": [text(output)],
            }));
        }
    }

    /// The call that started a subagent shows what it does. Its own calls only appear if the user
    /// was asked about them.
    fn subagent(&mut self, parent: &str, event: &AgentEvent) {
        match event {
            AgentEvent::ToolStart { id, .. }
            | AgentEvent::ToolProgress { id, .. }
            | AgentEvent::ToolEnd { id, .. }
                if self.calls.contains_key(id) =>
            {
                self.take(event);
            }
            AgentEvent::Notice { level, text } => self.notice(*level, text),
            _ => {}
        }
        if let AgentEvent::ToolStart { name, title, .. } = event
            && let Some(call) = self.calls.get_mut(parent)
        {
            call.steps.push_back(first_line(&convert::title(name, title), 150));
            if call.steps.len() > STEPS {
                call.steps.pop_front();
            }
            let steps: Vec<String> = call.steps.iter().cloned().collect();
            self.show_output(parent, &steps.join("\n"));
        }
    }

    fn compaction_update(&mut self, status: &str, error: Option<&str>) {
        let mut update = json!({
            "sessionUpdate": "compaction_update",
            "compactionId": self.compaction.0,
            "status": status,
        });
        if let Some(error) = error {
            update["error"] = error.into();
        }
        self.out.push(update);
    }

    fn compaction_end(&mut self, tokens_before: u64, error: Option<&str>) {
        if self.client.compaction {
            self.compaction_update(if error.is_some() { "failed" } else { "completed" }, error);
        }
        let manual = self.compaction.1 == "manual";
        let result = match error {
            None => format!(
                "The conversation was summarized, because it had grown to {} tokens. The model goes on with the summary.",
                format_tokens(tokens_before)
            ),
            // Whoever asked for it gets this as the answer.
            Some(_) if manual => return,
            Some(error) => format!("The conversation could not be summarized: {error}"),
        };
        if manual {
            let result = format!("Summarized {} tokens.", format_tokens(tokens_before));
            self.chunk(MESSAGE, &random_id(16), &result);
        } else if !self.client.compaction {
            self.think(&result);
        }
    }

    fn notice(&mut self, level: Level, text: &str) {
        if self.client.notices {
            let mut update = json!({
                "sessionUpdate": "notice",
                "severity": level,
                "title": first_line(text, 120),
            });
            if first_line(text, 120) != text {
                update["description"] = text.into();
            }
            self.out.push(update);
        } else if level != Level::Info {
            self.waiting.push(text.to_owned());
            self.flush_waiting();
        }
    }

    fn flush_waiting(&mut self) {
        if self.running || self.prompts > 0 {
            for text in std::mem::take(&mut self.waiting) {
                self.chunk(MESSAGE, &random_id(16), &text);
            }
        }
    }
}

/// The name that a session has until the user gives it one.
pub fn first_title(message: &UserInput) -> String {
    let written = message.content.iter().filter(|block| attached(block).is_none());
    let content = written.cloned().collect();
    first_line(&Message::User { content, origin: message.origin }.text(), 100)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        tools::ToolOutput,
        types::{ToolResult, Usage},
    };

    fn view(client: Client) -> View {
        View::new(client, PathBuf::from(if cfg!(windows) { r"C:\w" } else { "/w" }))
    }

    /// The kinds of the updates and their texts.
    fn short(updates: &[Value]) -> Vec<String> {
        let line = |update: &Value| {
            let text = match &update["content"] {
                Value::Array(parts) => parts[0]["content"]["text"].clone(),
                content => content["text"].clone(),
            };
            let status = update["status"].as_str().unwrap_or_default();
            let kind = update["sessionUpdate"].as_str().unwrap();
            format!("{kind} {status} {}", text.as_str().unwrap_or_default()).trim_end().to_owned()
        };
        updates.iter().map(line).collect()
    }

    fn text_delta(text: &str) -> AgentEvent {
        AgentEvent::TextDelta { text: text.into() }
    }

    fn reply_start() -> AgentEvent {
        AgentEvent::ReplyStart { model: "m".into() }
    }

    fn tool_start(id: &str) -> AgentEvent {
        AgentEvent::ToolStart {
            id: id.into(),
            name: "bash".into(),
            title: format!("run {id}"),
            input: json!({"command": id}),
        }
    }

    fn tool_end(id: &str) -> AgentEvent {
        let output = ToolOutput::text("out");
        let result = ToolResult {
            tool_use_id: id.into(),
            tool_name: "bash".into(),
            content: output.content,
            is_error: false,
            details: None,
        };
        AgentEvent::ToolEnd { id: id.into(), result }
    }

    #[test]
    fn replies_are_messages_of_their_own() {
        let mut view = view(Client::default());
        view.event(&reply_start());
        let first = view.event(&text_delta("One"));
        let more = view.event(&text_delta(" two"));
        assert_eq!(first[0]["messageId"], more[0]["messageId"]);
        view.event(&reply_start());
        let second = view.event(&text_delta("Three"));
        assert_ne!(first[0]["messageId"], second[0]["messageId"]);
        assert_eq!(second[0]["content"]["text"], "\n\nThree");
        // A tool call in between separates them already.
        view.event(&tool_start("1"));
        view.event(&reply_start());
        assert_eq!(view.event(&text_delta("Four"))[0]["content"]["text"], "Four");
        // So does the next prompt.
        view.prompt(true);
        view.event(&reply_start());
        assert_eq!(view.event(&text_delta("Five"))[0]["content"]["text"], "Five");
    }

    #[test]
    fn a_call_goes_through_its_states() {
        let mut view = view(Client::default());
        let start = AgentEvent::CallStart { id: "1".into(), name: "bash".into() };
        assert_eq!(short(&view.event(&start)), ["tool_call pending"]);
        let begun = view.event(&tool_start("1"));
        assert_eq!(short(&begun), ["tool_call_update in_progress"]);
        assert_eq!((&begun[0]["title"], &begun[0]["kind"]), (&json!("run 1"), &json!("execute")));
        let progress = AgentEvent::ToolProgress { id: "1".into(), text: "half".into() };
        assert_eq!(short(&view.event(&progress)), ["tool_call_update  half"]);
        assert_eq!(short(&view.event(&tool_end("1"))), ["tool_call_update completed out"]);
        assert!(view.event(&progress).is_empty(), "it has ended");
        // One that was not announced.
        assert_eq!(short(&view.event(&tool_start("2"))), ["tool_call in_progress"]);
    }

    #[test]
    fn a_broken_reply_leaves_nothing_open() {
        let mut view = view(Client::default());
        view.event(&tool_start("runs"));
        view.asked("open");
        view.event(&reply_start());
        view.event(&text_delta("Hal"));
        view.event(&AgentEvent::CallStart { id: "1".into(), name: "read".into() });
        let retry =
            AgentEvent::Retry { attempt: 1, max: 5, delay_ms: 1, error: "Overloaded.".into() };
        let shown = short(&view.event(&retry));
        assert_eq!(shown.len(), 3, "{shown:?}");
        assert!(shown[0].contains("broke off here and starts again"));
        assert!(shown[1].starts_with("tool_call_update failed"));
        assert_eq!(shown[2], "agent_thought_chunk  Overloaded. Trying again (1 of 5).");
        assert_eq!(view.calls.len(), 2);

        view.event(&text_delta("Half"));
        let discarded = AgentEvent::ReplyDiscarded { reason: "refused".into() };
        assert!(short(&view.event(&discarded))[0].contains("taken back"));
        assert!(view.event(&discarded).is_empty());
    }

    #[test]
    fn messages_of_the_harness_wait_for_a_turn() {
        let mut view = view(Client::default());
        let notice = |level, text: &str| AgentEvent::Notice { level, text: text.into() };
        assert!(view.event(&notice(Level::Warning, "early")).is_empty());
        assert!(view.event(&notice(Level::Info, "detail")).is_empty());
        assert_eq!(short(&view.prompt(true)), ["agent_message_chunk  early"]);
        assert_eq!(view.event(&notice(Level::Error, "now"))[0]["content"]["text"], "\n\nnow");
        view.prompt(false);
        assert!(view.event(&notice(Level::Warning, "late")).is_empty());
        assert_eq!(view.event(&AgentEvent::RunStart).len(), 1);

        let mut view = self::view(Client { notices: true, ..Client::default() });
        let shown = view.event(&notice(Level::Info, "one\ntwo"));
        assert_eq!(
            shown,
            [
                json!({"sessionUpdate": "notice", "severity": "info", "title": "one", "description": "one\ntwo"})
            ]
        );
    }

    #[test]
    fn a_subagent_shows_in_the_call_that_started_it() {
        let mut view = view(Client::default());
        view.event(&tool_start("parent"));
        let inner = |event| AgentEvent::Subagent {
            call: "parent".into(),
            id: "agent_1".into(),
            kind: "general".into(),
            description: "look".into(),
            event: Box::new(event),
        };
        for step in ["a", "b", "c", "d", "e", "f"] {
            view.event(&inner(tool_start(step)));
        }
        let shown = view.event(&inner(tool_start("g")));
        assert_eq!(shown.len(), 1);
        assert_eq!(shown[0]["toolCallId"], "parent");
        assert_eq!(
            shown[0]["content"][0]["content"]["text"],
            "run b\nrun c\nrun d\nrun e\nrun f\nrun g"
        );
        assert!(view.event(&inner(tool_end("g"))).is_empty());
        assert!(view.event(&inner(text_delta("thinking aloud"))).is_empty());
        // The user was asked about this one, so it is shown until its end.
        view.asked("h");
        assert_eq!(view.event(&inner(tool_start("h"))).len(), 2);
        assert_eq!(short(&view.event(&inner(tool_end("h")))), ["tool_call_update completed out"]);
    }

    #[test]
    fn compaction_and_usage_are_reported() {
        let start = |trigger: &str| AgentEvent::CompactionStart { trigger: trigger.into() };
        let end = AgentEvent::CompactionEnd { tokens_before: 50_000, error: None };
        let mut view = view(Client::default());
        assert_eq!(view.event(&start("auto"))[0]["sessionUpdate"], THOUGHT);
        assert!(short(&view.event(&end))[0].contains("50k tokens"));
        view.event(&start("manual"));
        assert_eq!(short(&view.event(&end)), ["agent_message_chunk  Summarized 50k tokens."]);
        let mut view = self::view(Client { compaction: true, ..Client::default() });
        let begins = view.event(&start("auto"));
        let ends = view.event(&end);
        assert_eq!((begins.len(), ends.len()), (1, 1));
        assert_eq!(begins[0]["compactionId"], ends[0]["compactionId"]);
        assert_eq!(ends[0]["status"], "completed");

        let mut total = Usage::default();
        let usage = |total| AgentEvent::Usage { context_tokens: 5, context_limit: 10, total };
        assert_eq!(
            view.event(&usage(total)),
            [json!({"sessionUpdate": "usage_update", "used": 5, "size": 10})]
        );
        total.cost = 0.5;
        assert_eq!(view.event(&usage(total))[0]["cost"], json!({"amount": 0.5, "currency": "USD"}));
    }

    #[test]
    fn a_session_is_named_after_what_the_user_wrote() {
        let content =
            vec![crate::cli::input::file("text", "a.txt"), Block::text("\nFix @a.txt\nplease")];
        let input = UserInput { content, ..UserInput::default() };
        assert_eq!(first_title(&input), "Fix @a.txt");
    }
}
