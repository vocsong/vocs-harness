//! The loop: ask the model, run its tools, and repeat until it is done.

use std::{panic::AssertUnwindSafe, sync::Arc, time::Duration};

use futures_util::FutureExt;
use serde_json::{Map, json};
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

use super::{
    AgentEvent, Inner, Level, Outcome, RunHandle, State, Terms, UserInput,
    prompt::{self, Facts},
    resources::Instructions,
};
use crate::{
    docs,
    hooks::Event,
    permissions::Mode,
    provider::{
        Delta, ErrorKind, ProviderError, Request, StreamEvent, catalog::Model, stream_with_retries,
    },
    session::{EntryKind, Prefix},
    types::{self, AssistantMessage, Block, Effort, Message, Origin, StopReason, ToolCall},
    util::{ellipsize, first_line, lock},
};

const PLAN_ON: &str = "Plan mode is on. Look around and think, but change nothing: edits, and commands that could change something, are refused. Work out what to do and how you will check it.";
const PLAN_ON_ASK: &str = "When the plan is ready, present it with exit_plan. Use ask_user if a choice is open that only the user can make.";
const PLAN_ON_PRINT: &str = "Give the plan as your answer.";
const PLAN_OFF: &str = "Plan mode is off. You can make changes again.";
const STOPPED: &str =
    "The user stopped you before you were finished. What you were doing may be incomplete.";
const ATTENDED: &str = "The user is at the keyboard again and can answer questions.";
/// The name under which the session remembers what the model was told about the front end.
const FRONT_END: &str = "front_end";
/// How long the first message waits for MCP servers that are still starting.
const MCP_WAIT: Duration = Duration::from_secs(5);
const CUT_OFF: &str = "Your reply was cut off because it reached the output limit. Go on exactly where it stopped, without repeating anything.";

/// How often in a row hooks can keep the agent from stopping, before it calls another tool.
const MAX_STOP_BLOCKS: u32 = 8;

/// How often in a row a reply goes on after a pause that the provider made in its own work, and
/// after it reached the output limit.
const MAX_PAUSES: u32 = 10;
const MAX_CUT_OFFS: u32 = 3;

/// What became of a message from the user. For several messages, the highest one counts.
#[derive(PartialEq, Eq, PartialOrd, Ord)]
enum Admitted {
    Handled,
    Blocked,
    Sent,
}

/// Why a request gave no reply.
enum NoReply {
    Aborted,
    Failed(ProviderError),
}

impl Inner {
    /// Starts to work in the background. The caller holds the state, so nothing can come between.
    pub(super) fn start_run(self: &Arc<Self>, state: &mut State, first: Vec<UserInput>) {
        let cancel = CancellationToken::new();
        let (sender, outcome) = watch::channel(None);
        state.has_reply = false;
        state.unsent = None;
        state.run = Some(RunHandle { cancel: cancel.clone(), outcome });
        let inner = self.clone();
        tokio::spawn(async move {
            inner.emit(AgentEvent::RunStart);
            inner.files.before_prompt();
            let mut incoming = first;
            let outcome = loop {
                let work = AssertUnwindSafe(inner.work(incoming, &cancel)).catch_unwind();
                let mut outcome = work.await.unwrap_or_else(|_| Outcome::Failed {
                    error: "internal error; the session is saved and can be resumed".into(),
                });
                if outcome == Outcome::Done && cancel.is_cancelled() {
                    // It was done just then. Messages that wait must not be sent any more.
                    outcome = Outcome::Aborted;
                }
                inner.end_terms();
                if outcome == Outcome::Aborted {
                    lock(&inner.state).notes.push(STOPPED.into());
                }
                if let Some(next) = inner.finish(&outcome, &sender) {
                    incoming = next;
                } else {
                    break outcome;
                }
            };
            if inner.kind.is_none() && outcome != Outcome::Aborted {
                inner.notify("idle_prompt", "The agent is waiting for you.".into());
            }
        });
    }

    /// Ends the run, or returns what to go on with. `sender` tells those who wait for the end.
    pub(super) fn finish(
        self: &Arc<Self>,
        outcome: &Outcome,
        sender: &watch::Sender<Option<Outcome>>,
    ) -> Option<Vec<UserInput>> {
        let mut state = lock(&self.state);
        self.add_outputs(&mut state);
        if *outcome == Outcome::Done
            && let Some(next) = self.next(&mut state)
        {
            return Some(next);
        }
        let unsent = state.take_unsent(outcome);
        state.run = None;
        // Still under the lock, so that the end comes before the start of the next run.
        self.emit(AgentEvent::RunEnd { outcome: outcome.clone(), unsent });
        sender.send_replace(Some(outcome.clone()));
        // The user has sent something since they stopped this one.
        if !(state.steering.is_empty() && state.follow_ups.is_empty())
            && let Some(next) = self.next(&mut state)
        {
            self.start_run(&mut state, next);
        }
        None
    }

    /// What there is to go on with: messages that waited, or news that cannot wait. For these, the
    /// list is empty.
    pub(super) fn next(&self, state: &mut State) -> Option<Vec<UserInput>> {
        let steering: Vec<UserInput> = state.steering.drain(..).collect();
        let next = if steering.is_empty() {
            state.follow_ups.pop_front().into_iter().collect()
        } else {
            steering
        };
        let wakes = self.kind.is_none() && self.frontend.wakes_up();
        let has_news = state.is_urgent || state.ended_jobs.iter().any(|job| !job.end_seen());
        if next.is_empty() && !(has_news && wakes) {
            return None;
        }
        self.emit_queue(state);
        Some(next)
    }

    async fn work(
        self: &Arc<Self>,
        incoming: Vec<UserInput>,
        cancel: &CancellationToken,
    ) -> Outcome {
        // Extensions, hooks and servers can take long here, or wait for the user.
        let is_stopped = tokio::select! {
            () = self.open_context() => false,
            () = cancel.cancelled() => true,
        };
        if is_stopped {
            self.give_back(incoming);
            return Outcome::Aborted;
        }
        self.add_outputs(&mut lock(&self.state));
        if !incoming.is_empty() {
            match self.admit_all(incoming, cancel).await {
                Some(Admitted::Sent) => {}
                Some(Admitted::Handled) => return Outcome::Done,
                Some(Admitted::Blocked) => {
                    return Outcome::Stopped { reason: "a hook blocked the message".into() };
                }
                None => return Outcome::Aborted,
            }
        }
        let mut turns = 0;
        let mut cut_offs = 0;
        let mut pauses = 0;
        let mut failed_schemas = 0;
        // How often in a row hooks did not let the agent stop, and whether they ever did not.
        let mut stop_blocks = 0;
        let mut stop_active = false;
        let mut compacted = false;
        // The provider still works on a call of its own, and only results may come before the
        // end of that. Everything else that there is to say waits.
        let mut goes_on = false;
        let mut visited = Vec::new();
        loop {
            if cancel.is_cancelled() {
                return Outcome::Aborted;
            }
            if self.max_turns.is_some_and(|max| turns >= max) {
                return Outcome::Limit { turns };
            }
            if !goes_on {
                if !compacted && self.is_full() {
                    // If it fails, the request below may still fit.
                    compacted = self.compact("auto", None, cancel).await.is_ok();
                    if cancel.is_cancelled() {
                        return Outcome::Aborted;
                    }
                }
                self.flush_notes();
            }
            let reply = match self.request(cancel).await {
                Ok(reply) => reply,
                Err(NoReply::Aborted) => return Outcome::Aborted,
                Err(NoReply::Failed(error)) => {
                    let is_too_long = error.kind == ErrorKind::ContextTooLong;
                    let about_images = is_about_images(&error);
                    // One image too many is fine again in a new context.
                    let too_many = about_images && error.message.to_lowercase().contains("many");
                    if about_images && (compacted || !too_many) && self.leave_out_images(&error) {
                        continue;
                    }
                    if compacted || !(is_too_long || (about_images && self.has_images())) {
                        return Outcome::Failed { error: error.to_string() };
                    }
                    match self.compact("overflow", None, cancel).await {
                        Ok(()) => {
                            compacted = true;
                            continue;
                        }
                        Err(_) if cancel.is_cancelled() => return Outcome::Aborted,
                        // There is nothing to summarize yet, so these are too many by themselves.
                        Err(_) if about_images && self.leave_out_images(&error) => continue,
                        Err(reason) => {
                            let error = if is_too_long {
                                "The conversation is too long".to_owned()
                            } else {
                                error.to_string()
                            };
                            return Outcome::Failed {
                                error: format!("{error}, and it could not be summarized: {reason}"),
                            };
                        }
                    }
                }
            };
            turns += 1;
            compacted = false;

            match reply.stop_reason {
                StopReason::Refusal => {
                    let reason = reply.detail.clone().unwrap_or_default();
                    self.discard(&reply, &format!("The model declined to answer: {reason}"));
                    return Outcome::Refused { reason };
                }
                StopReason::SchemaEnforcementFailed => {
                    self.discard(&reply, "The model could not write a valid tool call.");
                    failed_schemas += 1;
                    if failed_schemas > 2 {
                        return Outcome::Failed {
                            error: "the model repeatedly failed to write a valid tool call".into(),
                        };
                    }
                    continue;
                }
                _ => {}
            }
            let stop = reply.stop_reason.clone();
            let calls = reply.tool_calls();
            goes_on = reply.goes_on();
            if calls.is_empty() && reply.is_empty() {
                self.discard(&reply, "The model sent an empty reply.");
                self.notice(Level::Warning, "The model sent an empty reply.");
                goes_on = false;
            } else {
                self.keep(reply);
            }
            let in_a_row = |count: u32, is_one: bool| if is_one { count + 1 } else { 0 };
            pauses = in_a_row(pauses, stop == StopReason::PauseTurn);
            let is_cut_off = matches!(stop, StopReason::MaxTokens | StopReason::ContextExceeded);
            cut_offs = in_a_row(cut_offs, is_cut_off);

            let mut outcome = None;
            if !calls.is_empty() {
                let batch = if stop == StopReason::ToolUse {
                    self.run_calls(&calls, cancel).await
                } else {
                    self.refuse_calls(&calls, &stop)
                };
                self.record_message(Message::ToolResults { results: batch.results });
                visited.extend(batch.visited);
                outcome = batch.outcome;
                stop_blocks = 0;
            }
            if !goes_on || outcome.is_some() {
                self.attach_instructions(&std::mem::take(&mut visited));
            }
            if let Some(outcome) = outcome {
                return outcome;
            }
            if pauses > MAX_PAUSES {
                let reason = "the model was still searching the web after a long time";
                return Outcome::Stopped { reason: reason.into() };
            }
            if cut_offs > MAX_CUT_OFFS {
                let reason =
                    format!("the reply reached the output limit {cut_offs} times in a row");
                return Outcome::Stopped { reason };
            }
            if goes_on {
                continue;
            }
            if !calls.is_empty() {
                self.steer(cancel).await;
                continue;
            }
            if stop == StopReason::PauseTurn {
                continue;
            }
            if is_cut_off {
                lock(&self.state).notes.push(CUT_OFF.into());
                continue;
            }
            if self.steer(cancel).await {
                continue;
            }
            let answer = tokio::select! {
                answer = self.stop_hook(stop_active) => answer,
                () = cancel.cancelled() => return Outcome::Aborted,
            };
            let reasons = match answer {
                Ok(reasons) => reasons,
                Err(reason) => return Outcome::Stopped { reason },
            };
            if reasons.is_empty() {
                return Outcome::Done;
            }
            if stop_blocks >= MAX_STOP_BLOCKS {
                let text = format!(
                    "A hook did not let the agent stop {MAX_STOP_BLOCKS} times in a row, so it was ignored."
                );
                self.notice(Level::Warning, text);
                return Outcome::Done;
            }
            stop_blocks += 1;
            stop_active = true;
            let reasons = reasons.join("\n");
            let shown = first_line(&reasons, 300);
            self.notice(Level::Info, format!("A hook wants the agent to go on: {shown}"));
            let text = format!("A hook wants you to go on: {reasons}");
            self.record_message(Message::user_from(Origin::System, text));
        }
    }

    /// Makes sure that the context has its system prompt, tools and facts.
    async fn open_context(self: &Arc<Self>) {
        if self.kind.is_none() {
            self.shared.extensions.settle().await;
        }
        let context = lock(&self.session).context();
        let start = if context.prefix.is_none() { self.context_start().await } else { Vec::new() };
        self.record_all(start.into_iter().chain(self.hook_context(&context.messages)));
    }

    /// What a new context begins with.
    pub(super) async fn context_start(&self) -> Vec<EntryKind> {
        let tools = self.tools();
        let has = |tool: &str| tools.get(tool).is_some();
        let resources = lock(&self.shared.resources).clone();
        let mut more = self.shared.extensions.context();
        if let Some(mcp) = self.shared.mcp.as_ref().filter(|_| has("mcp")) {
            mcp.settle(MCP_WAIT).await;
            more.extend(mcp.describe());
        }
        let can_look = has("read") || has("bash");
        let facts = Facts {
            cwd: &self.cwd,
            extra_dirs: &self.extra_dirs,
            shell: &self.shared.shell,
            resources: &resources,
            instructions: self.kind.as_ref().is_none_or(|kind| !kind.no_instructions),
            agents: has("agent"),
            skills: can_look,
            manual: (self.kind.is_none() && can_look).then(|| docs::folder(&self.shared.home)),
            git_risk: self.engine.git_risks(&self.cwd).into_iter().next().map(|risk| risk.what),
            more,
        };
        let text = prompt::context_message(&facts).await;

        let mut start = self.new_model();
        let effort = lock(&self.state).effort;
        start.push(EntryKind::Prefix(Prefix {
            system: self.system.clone(),
            tools: tools.specs(),
            web_search: self.may_search(),
            effort,
        }));
        start.push(EntryKind::Message { message: Message::user_from(Origin::Context, text) });
        start
    }

    /// What hooks said at the start of the session, unless the model has heard it before.
    pub(super) fn hook_context(&self, known: &[Message]) -> Vec<EntryKind> {
        let mut texts = std::mem::take(&mut lock(&self.state).start_context);
        texts.retain(|text| {
            !known.iter().any(|message| {
                matches!(message, Message::User { origin: Origin::System, .. })
                    && message.text() == *text
            })
        });
        let messages = texts
            .into_iter()
            .map(|text| EntryKind::Message { message: Message::user_from(Origin::System, text) });
        messages.collect()
    }

    /// Adds messages from the user. `None` if that was stopped, and then those that are left come back
    /// to the user.
    async fn admit_all(
        self: &Arc<Self>,
        messages: Vec<UserInput>,
        cancel: &CancellationToken,
    ) -> Option<Admitted> {
        let mut result = Admitted::Handled;
        let mut messages = messages.into_iter();
        while let Some(message) = messages.next() {
            let admitted = tokio::select! {
                admitted = self.admit(message.clone()) => admitted,
                () = cancel.cancelled() => {
                    self.give_back(std::iter::once(message).chain(messages));
                    return None;
                }
            };
            result = result.max(admitted);
        }
        Some(result)
    }

    /// Keeps messages for the end of a run that was stopped before it could send them.
    fn give_back(&self, messages: impl IntoIterator<Item = UserInput>) {
        lock(&self.state).unsent.get_or_insert_default().splice(0..0, messages);
    }

    async fn admit(self: &Arc<Self>, input: UserInput) -> Admitted {
        let mut context = Vec::new();
        let mut content = input.content;
        if self.kind.is_none() && input.origin.is_human() {
            let texts: Vec<&str> = content.iter().filter_map(Block::as_text).collect();
            let mut text = texts.join("\n");
            let payload = Map::from_iter([("prompt".to_owned(), text.clone().into())]);
            let mut outcome = self.hook(Event::UserPromptSubmit, "", payload).await;
            self.set_title(outcome.title.take());
            let mut interceptors = self.shared.interceptors.iter();
            loop {
                for message in outcome.messages {
                    self.notice(Level::Info, message);
                }
                if let Some(reason) = outcome.block.or(outcome.stop) {
                    self.notice(Level::Warning, format!("The message was not sent: {reason}"));
                    return Admitted::Blocked;
                }
                if outcome.handled {
                    return Admitted::Handled;
                }
                context.extend(outcome.context);
                if let Some(changed) = outcome.text {
                    content.retain(|block| block.as_text().is_none());
                    content.push(Block::text(changed.as_str()));
                    text = changed;
                }
                let Some(interceptor) = interceptors.next() else { break };
                outcome = interceptor.before_prompt(&text).await;
            }
        }
        if let Some(terms) = &input.terms {
            self.begin_terms(terms);
        }
        if !self.model().images && content.iter().any(|block| matches!(block, Block::Image { .. }))
        {
            content.retain(|block| !matches!(block, Block::Image { .. }));
            self.notice(Level::Warning, "This model cannot see images, so they were left out.");
        }
        self.announce_model();
        let origin = input.origin;
        let entry = self.record_message(Message::User { content: content.clone(), origin });
        self.emit(AgentEvent::UserMessage { entry, origin, content });
        for text in context {
            self.record_message(Message::user_from(Origin::System, text));
        }
        Admitted::Sent
    }

    /// Lets what a command of the user sets apply until the agent is done with it.
    fn begin_terms(&self, terms: &Terms) {
        // The user has heard about rules that make no sense.
        self.engine.lend(self.engine.read_rules(&terms.allow, &terms.deny).0);
        if terms.model.is_none() && terms.effort.is_none() {
            return;
        }
        let (own, own_effort) = (self.model(), lock(&self.state).effort);
        let (mut model, mut effort) = (own.clone(), None);
        if let Some(query) = &terms.model {
            match self.find_model(query) {
                Ok(found) => (model, effort) = found,
                Err(problem) => {
                    let text = format!(
                        "{} works with {} and not with the model {query}. {problem}",
                        terms.from, own.name
                    );
                    self.notice_once(Level::Warning, text);
                }
            }
        }
        let effort = terms.effort.or(effort).or(own_effort).or(model.default_effort);
        let effort = effort.and_then(|effort| model.clamp_effort(effort));
        if model.full_name() == own.full_name() && effort == own_effort {
            return;
        }
        {
            let mut state = lock(&self.state);
            state.own_model.get_or_insert((own, own_effort));
            (state.model, state.effort) = (Some(model), effort);
        }
        self.model_changed();
    }

    /// A model that this conversation can go on with.
    fn find_model(&self, query: &str) -> Result<(Arc<Model>, Option<Effort>), String> {
        let registry = &self.shared.registry;
        let (model, effort) = registry.resolve(query).map_err(|error| format!("{error}."))?;
        if let Some(missing) = registry.missing(&model.provider) {
            return Err(missing);
        }
        if self.context_tokens() >= self.compaction_limit(&model) {
            return Err(format!("The conversation is too long for {}.", model.name));
        }
        Ok((model, effort))
    }

    /// Takes back what a command of the user set, unless the user chose something else since.
    fn end_terms(&self) {
        // A subagent works with what was lent to the main agent, which may go on.
        if self.kind.is_none() {
            self.engine.end_loan();
        }
        {
            let mut state = lock(&self.state);
            let Some((model, effort)) = state.own_model.take() else { return };
            (state.model, state.effort) = (Some(model), effort);
        }
        // Whoever opens the session later goes on with the user's own choice.
        self.record_model();
        self.model_changed();
    }

    /// What to record about the model and the effort, if they are new.
    fn new_model(&self) -> Vec<EntryKind> {
        let context = lock(&self.session).context();
        let model = self.model();
        let (effort, lent) = {
            let state = lock(&self.state);
            (state.effort, state.own_model.is_some())
        };
        let (provider, model) = (model.provider.clone(), model.id.clone());
        let mut new = Vec::new();
        if context.last_model != Some((provider.clone(), model.clone())) {
            new.push(EntryKind::Model { provider, model, lent });
        }
        if let Some(level) = effort.filter(|_| effort != context.last_effort) {
            new.push(EntryKind::Effort { level, lent });
        }
        new
    }

    fn record_model(&self) {
        self.record_all(self.new_model());
    }

    /// Records a new model or effort. The effort also becomes part of the conversation, because
    /// changing it at the top of the request would throw away the prompt cache.
    fn announce_model(&self) {
        self.record_model();
        let effort = lock(&self.state).effort;
        let context = lock(&self.session).context();
        let told = context.messages.iter().rev().find_map(|message| match message {
            Message::Effort { level } => Some(*level),
            _ => None,
        });
        let told = told.or(context.prefix.and_then(|prefix| prefix.effort));
        if let Some(level) = effort.filter(|_| effort != told) {
            self.record_message(Message::Effort { level });
        }
    }

    /// Sends the messages that arrived while the agent worked. Returns whether there were any.
    async fn steer(self: &Arc<Self>, cancel: &CancellationToken) -> bool {
        let messages: Vec<UserInput> = {
            let mut state = lock(&self.state);
            self.add_outputs(&mut state);
            let messages = state.steering.drain(..).collect();
            self.emit_queue(&state);
            messages
        };
        !messages.is_empty() && self.admit_all(messages, cancel).await == Some(Admitted::Sent)
    }

    /// Adds what the harness has to say to the conversation.
    pub(super) fn flush_notes(&self) {
        let mut notes = Vec::new();
        let told = lock(&self.session).context().mode.unwrap_or_default();
        let mode = self.engine.mode();
        if self.kind.is_none() && mode != told {
            self.record(EntryKind::Mode { mode });
            if mode == Mode::Plan {
                notes.push(self.plan_note());
            } else if told == Mode::Plan {
                notes.push(PLAN_OFF.into());
            }
        }
        if self.kind.is_none() {
            notes.extend(self.front_end_note());
        }
        let (jobs, more, context) = {
            let mut state = lock(&self.state);
            state.is_urgent = false;
            (
                std::mem::take(&mut state.ended_jobs),
                std::mem::take(&mut state.notes),
                std::mem::take(&mut state.more_context),
            )
        };
        for text in context {
            self.record_message(Message::user_from(Origin::System, text));
        }
        for job in jobs.into_iter().filter(|job| !job.end_seen()) {
            job.mark_end_seen();
            notes.push(format!("{}. The jobs tool shows its output.", job.describe()));
        }
        notes.extend(more);
        if !notes.is_empty() {
            self.record_message(Message::note(notes.join("\n\n")));
        }
    }

    /// What changed about the front end since the model last heard of it.
    fn front_end_note(&self) -> Option<String> {
        let told = {
            let session = lock(&self.session);
            let path = session.current_path();
            let since = path.iter().rev();
            let mut since =
                since.take_while(|entry| !matches!(entry.kind, EntryKind::Compaction { .. }));
            since.find_map(|entry| match &entry.kind {
                EntryKind::Custom { name, data } if name == FRONT_END => {
                    Some(data.as_str().map(str::to_owned))
                }
                _ => None,
            })
        };
        let told = told.flatten();
        let note = self.frontend.note();
        if told.as_deref() == note {
            return None;
        }
        self.record(EntryKind::Custom { name: FRONT_END.into(), data: note.into() });
        Some(note.unwrap_or(ATTENDED).to_owned())
    }

    /// What plan mode means for the model.
    pub(super) fn plan_note(&self) -> String {
        let how = if self.frontend.can_ask() { PLAN_ON_ASK } else { PLAN_ON_PRINT };
        format!("{PLAN_ON} {how}")
    }

    async fn request(&self, cancel: &CancellationToken) -> Result<AssistantMessage, NoReply> {
        lock(&self.state).has_reply = false;
        let request = self.build_request();
        let model = request.model.clone();
        self.emit(AgentEvent::ReplyStart { model: model.full_name() });
        let provider = match self.shared.registry.provider(&model.provider) {
            Ok(provider) => provider,
            Err(error) => {
                self.emit(AgentEvent::ReplyDiscarded { reason: error.to_string() });
                return Err(NoReply::Failed(error));
            }
        };
        let mut partial = String::new();
        let mut on_event = |event| match event {
            StreamEvent::Delta(delta) => {
                if let Delta::Text(text) = &delta {
                    partial.push_str(text);
                }
                self.emit(match delta {
                    Delta::ThinkingStarted => AgentEvent::ThinkingStart,
                    Delta::Thinking(text) => AgentEvent::ThinkingDelta { text },
                    Delta::Text(text) => AgentEvent::TextDelta { text },
                    Delta::ToolStarted { id, name } => AgentEvent::CallStart { id, name },
                    Delta::ToolInput { id, json } => AgentEvent::CallDelta { id, json },
                    Delta::Searched(query) => AgentEvent::WebSearch { query },
                    Delta::Notice(text) => AgentEvent::Notice { level: Level::Warning, text },
                });
            }
            StreamEvent::Retry { attempt, max, delay, error } => {
                partial.clear();
                let delay_ms = delay.as_millis() as u64;
                self.emit(AgentEvent::Retry { attempt, max, delay_ms, error });
            }
        };
        let policy = &self.shared.policy;
        let result = tokio::select! {
            result = stream_with_retries(&*provider, &request, policy, &mut on_event) => Some(result),
            () = cancel.cancelled() => None,
        };
        match result {
            Some(Ok(reply)) => Ok(reply),
            Some(Err(error)) => {
                self.emit(AgentEvent::ReplyDiscarded { reason: error.to_string() });
                Err(NoReply::Failed(error))
            }
            None => {
                if partial.trim().is_empty() {
                    self.emit(AgentEvent::ReplyDiscarded { reason: "stopped".into() });
                } else {
                    // Thinking and tool calls that were cut off could not be sent back.
                    self.keep(AssistantMessage {
                        content: vec![Block::text(partial.trim_end())],
                        provider: model.provider.clone(),
                        model: model.id.clone(),
                        stop_reason: StopReason::Aborted,
                        ..AssistantMessage::default()
                    });
                }
                Err(NoReply::Aborted)
            }
        }
    }

    pub(super) fn build_request(&self) -> Request {
        let effort = lock(&self.state).effort;
        let session = lock(&self.session);
        let context = session.context();
        // A context has its own cache and its own bound thinking.
        let start = session
            .current_path()
            .iter()
            .rev()
            .find(|entry| matches!(entry.kind, EntryKind::Prefix(_)))
            .map(|entry| entry.id.clone())
            .unwrap_or_default();
        Request {
            conversation: format!("{}-{start}", session.id()),
            model: self.model(),
            prefix: Arc::new(context.prefix.unwrap_or_default()),
            messages: context.messages,
            effort,
        }
    }

    /// Adds a reply to the conversation.
    fn keep(&self, reply: AssistantMessage) {
        let entry = self.record_message(Message::Assistant(reply.clone()));
        lock(&self.state).has_reply = true;
        self.emit(AgentEvent::ReplyEnd { entry, message: reply });
        self.emit_usage();
    }

    /// Leaves a reply out of the conversation. It still has to be paid for.
    fn discard(&self, reply: &AssistantMessage, reason: &str) {
        self.record(EntryKind::Spend { source: "discarded reply".into(), usage: reply.usage });
        self.emit(AgentEvent::ReplyDiscarded { reason: reason.into() });
        self.emit_usage();
    }

    /// What the last run ended with.
    pub(super) fn last_answer(&self) -> String {
        if !lock(&self.state).has_reply {
            return String::new();
        }
        types::last_answer(&lock(&self.session).context().messages)
    }

    pub(super) fn emit_usage(&self) {
        let context_tokens = self.context_tokens();
        let total = lock(&self.session).total_usage();
        let context_limit = self.model().context;
        self.emit(AgentEvent::Usage { context_tokens, context_limit, total });
    }

    /// Asks the `Stop` hooks. Returns why the agent has to go on, or an error if the whole run has
    /// to end here.
    async fn stop_hook(self: &Arc<Self>, is_active: bool) -> Result<Vec<String>, String> {
        let event = if self.kind.is_some() { Event::SubagentStop } else { Event::Stop };
        if !self.shared.hooks.has(event) {
            return Ok(Vec::new());
        }
        let answer = self.last_answer();
        let mut payload = Map::from_iter([("stop_hook_active".to_owned(), is_active.into())]);
        {
            let session = lock(&self.session);
            payload.insert("last_assistant_message".into(), answer.into());
            if self.kind.is_some() {
                payload.insert("agent_transcript_path".into(), json!(session.path()));
            }
        }
        let jobs = self.jobs.list().into_iter().filter(|job| job.is_running());
        let jobs = jobs.map(|job| {
            let kind = if job.title.starts_with("agent_") { "subagent" } else { "shell" };
            json!({"id": job.id, "type": kind, "status": "running", "description": job.title})
        });
        payload.insert("background_tasks".into(), jobs.collect());
        let kind = self.kind.as_ref().map_or("", |kind| kind.name.as_str());
        let outcome = self.hook(event, kind, payload).await;
        match outcome.stop {
            Some(reason) => Err(reason),
            None => Ok(outcome.block.into_iter().chain(outcome.context).collect()),
        }
    }

    fn has_images(&self) -> bool {
        lock(&self.session).context().messages.iter().any(Message::has_images)
    }

    /// Leaves out the images that came since the last reply, because the provider refused one of
    /// them. All later requests would fail, too. Returns whether there were any.
    fn leave_out_images(&self, error: &ProviderError) -> bool {
        let (targets, count) = {
            let session = lock(&self.session);
            let targets = session.new_images();
            let images = targets.iter().filter_map(|id| match &session.entry(id)?.kind {
                EntryKind::Message { message } => Some(message.images()),
                _ => None,
            });
            let count: usize = images.sum();
            (targets, count)
        };
        if targets.is_empty() {
            return false;
        }
        let reason = ellipsize(&error.message, 300);
        let what = if count == 1 { "An image was".into() } else { format!("{count} images were") };
        self.notice(Level::Warning, format!("{what} left out: {reason}"));
        let kinds = targets
            .into_iter()
            .map(|target| EntryKind::NoImages { target, reason: reason.clone() });
        self.record_all(kinds);
        true
    }

    /// Answers calls that must not run because the reply was not complete.
    fn refuse_calls(&self, calls: &[ToolCall], stop: &StopReason) -> super::calls::Batch {
        let reason = match stop {
            StopReason::MaxTokens | StopReason::ContextExceeded => {
                "The reply reached the output limit before this call was complete, so it was not run. Send it again, and split it into smaller parts if it is long."
            }
            _ => {
                "The reply ended before this call was complete, so it was not run. Send it again if it is still needed."
            }
        };
        self.answer_all(calls, reason)
    }

    /// Adds the instruction files of folders that the agent went into for the first time, and those
    /// about files like the ones that it works on.
    fn attach_instructions(&self, visited: &[std::path::PathBuf]) {
        if !self.shared.sources.instructions {
            return;
        }
        let resources = lock(&self.shared.resources).clone();
        for path in visited {
            let start = if path.is_dir() { path.as_path() } else { path.parent().unwrap_or(path) };
            // The working directory and its parents were part of the first message.
            let mut dirs: Vec<_> = start
                .ancestors()
                .take_while(|dir| start.starts_with(&self.cwd) && *dir != self.cwd)
                .map(ToOwned::to_owned)
                .collect();
            dirs.reverse();
            for dir in dirs {
                if !lock(&self.state).visited.insert(dir.clone()) {
                    continue;
                }
                let found = resources.instructions_in(&dir);
                for warning in found.warnings {
                    self.notice(Level::Warning, warning);
                }
                for file in &found.files {
                    self.attach(file, &format!("the files in {}", dir.display()));
                }
                lock(&self.state).scoped.extend(found.scoped);
            }
            let inner = lock(&self.state).scoped.clone();
            for rule in resources.scoped.iter().chain(&inner).filter(|rule| rule.covers(path)) {
                if lock(&self.state).visited.insert(rule.file.path.clone()) {
                    self.attach(&rule.file, &format!("files that match {}", rule.paths));
                }
            }
        }
    }

    /// Adds instructions to the conversation, unless they are part of it already.
    fn attach(&self, file: &Instructions, about: &str) {
        let text = prompt::instructions(file);
        let head = text.lines().next().unwrap_or_default();
        let known = lock(&self.session).context().messages.iter().any(|message| {
            matches!(message, Message::User { origin: Origin::Context, .. })
                && message.text().contains(head)
        });
        if !known {
            let text = format!("These instructions apply to {about}.\n\n{text}");
            self.record_message(Message::user_from(Origin::Context, text));
        }
    }
}

/// Whether the provider refused a request because of its images.
fn is_about_images(error: &ProviderError) -> bool {
    error.kind == ErrorKind::Invalid && error.message.to_lowercase().contains("image")
}
