//! A session that a client has open.

use std::{
    collections::HashMap,
    path::PathBuf,
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicU64, Ordering},
    },
};

use async_trait::async_trait;
use serde_json::{Value, json};
use tokio::sync::{mpsc, oneshot};
use tokio_util::sync::CancellationToken;

use super::{
    convert::{self, Client},
    view::{View, first_title},
};
use crate::{
    agent::{
        Agent, AgentEvent, Approval, ApprovalRequest, Expanded, Frontend, Interceptor, Level,
        Outcome, PlanReview, Question, Scope, UserInput, WeakAgent, When,
    },
    jsonrpc::{Answered, Call, Peer, RpcError},
    permissions::Mode,
    types::Block,
    util::{lock, random_id},
};

/// What the client gets, in the order in which it came up.
enum Item {
    Event(AgentEvent),
    /// A message from the user that the client did not send, for example from an extension.
    Echo(AgentEvent),
    /// The session has no name yet, so it gets this one.
    Title(String),
    Say(String),
    Ask(Ask),
    PromptBegins,
    /// The sender hears when everything before it was sent.
    PromptEnds(oneshot::Sender<()>),
}

struct Ask {
    method: &'static str,
    params: Value,
    /// The tool call that it is about.
    call: Option<String>,
    /// Gets the request once it is on its way. Whoever waits for the answer owns it, so that it is
    /// taken back before anything else goes on.
    asked: oneshot::Sender<Call>,
}

/// A prompt of the client on its way into the conversation.
struct Sent {
    prompt: u64,
    text: String,
    /// Its place in the session, once it is there.
    entry: Option<String>,
}

/// The client, as the agent sees it.
pub struct Front {
    session: String,
    client: Client,
    cwd: PathBuf,
    items: mpsc::UnboundedSender<Item>,
    agent: OnceLock<WeakAgent>,
    sent: Mutex<Vec<Sent>>,
    /// The call that asks the user something right now.
    asking: Mutex<Option<String>>,
    /// Whether the session is new and has no title.
    untitled: Mutex<bool>,
}

impl Front {
    fn send(&self, item: Item) {
        let _ = self.items.send(item);
    }

    /// Asks the client. When nobody waits for the answer any more, the question is taken back.
    async fn call(
        &self,
        method: &'static str,
        mut params: Value,
        call: Option<String>,
    ) -> Result<Value, RpcError> {
        params["sessionId"] = self.session.as_str().into();
        let (asked, answer) = oneshot::channel();
        self.send(Item::Ask(Ask { method, params, call, asked }));
        match answer.await {
            Ok(answer) => answer.await,
            Err(_) => Err(RpcError::internal("the session was closed")),
        }
    }

    /// Asks the user to choose. Returns the id of the option, or `None` if the client did not ask
    /// or the turn was cancelled in the meantime.
    async fn choose(&self, params: Value) -> Option<String> {
        let call = params["toolCall"]["toolCallId"].as_str().map(str::to_owned);
        match self.call("session/request_permission", params, call).await {
            Ok(answer) => {
                let outcome = &answer["outcome"];
                if outcome["outcome"] == "selected" {
                    return outcome["optionId"].as_str().map(str::to_owned);
                }
                // This means that the whole turn was cancelled, and that can arrive first.
                if let Some(agent) = self.agent.get().and_then(WeakAgent::upgrade) {
                    agent.abort();
                }
                None
            }
            Err(error) => {
                self.complain(&error);
                None
            }
        }
    }

    fn complain(&self, error: &RpcError) {
        let text = format!("The client could not ask you something: {error}");
        self.send(Item::Event(AgentEvent::Notice { level: Level::Error, text }));
    }

    /// The call that a question belongs to. Questions of extensions belong to none, but clients
    /// need an id for some of them.
    fn asking(&self) -> Option<String> {
        lock(&self.asking).clone()
    }
}

impl Interceptor for Front {
    fn observe(&self, event: &AgentEvent) {
        match event {
            AgentEvent::ToolStart { id, name, .. }
                if matches!(name.as_str(), "ask_user" | "exit_plan") =>
            {
                *lock(&self.asking) = Some(id.clone());
            }
            AgentEvent::ToolEnd { id, .. } => {
                let mut asking = lock(&self.asking);
                if asking.as_ref() == Some(id) {
                    *asking = None;
                }
            }
            AgentEvent::UserMessage { entry, origin, content } if origin.is_human() => {
                let input = UserInput { content: content.clone(), ..UserInput::default() };
                if std::mem::take(&mut *lock(&self.untitled)) {
                    self.send(Item::Title(first_title(&input)));
                }
                let text = input.text();
                let mut sent = lock(&self.sent);
                let own = sent.iter_mut().find(|sent| sent.entry.is_none() && sent.text == text);
                match own {
                    Some(own) => own.entry = Some(entry.clone()),
                    // A hook or an extension can also have changed it.
                    None => self.send(Item::Echo(event.clone())),
                }
                return;
            }
            AgentEvent::Renamed { .. } => *lock(&self.untitled) = false,
            _ => {}
        }
        self.send(Item::Event(event.clone()));
    }
}

#[async_trait]
impl Frontend for Front {
    fn can_ask(&self) -> bool {
        true
    }

    /// A client expects work only while it waits for the answer to a prompt.
    fn wakes_up(&self) -> bool {
        false
    }

    fn note(&self) -> Option<&'static str> {
        Some(
            "The user talks to you through another program. Background jobs go on after your answer, but you only hear about their end with the user's next message, so wait for those whose result you need.",
        )
    }

    async fn approve(&self, request: ApprovalRequest) -> Approval {
        match self.choose(convert::approval(&request, &self.cwd)).await.as_deref() {
            Some("once") => Approval::Once,
            Some("session") => {
                Approval::Always { rules: request.suggestions, scope: Scope::Session }
            }
            Some("project") => {
                Approval::Always { rules: request.suggestions, scope: Scope::Project }
            }
            // Clients also decline on their own, by a policy. So the work goes on.
            Some(_) => Approval::Decline { feedback: None, stop: false },
            None => Approval::Decline { feedback: None, stop: true },
        }
    }

    async fn ask(&self, question: Question) -> Option<String> {
        let call = self.asking();
        if self.client.forms {
            let mut params = convert::form(&question);
            if let Some(call) = &call {
                params["toolCallId"] = call.as_str().into();
            }
            return match self.call("elicitation/create", params, call).await {
                Ok(answer) if answer["action"] == "accept" => {
                    convert::form_answer(&answer["content"], question.multiple)
                }
                Ok(_) => None,
                Err(error) => {
                    self.complain(&error);
                    None
                }
            };
        }
        if question.options.is_empty() {
            // The user can answer with the next prompt.
            self.send(Item::Say(question.question));
            return None;
        }
        let id = call.unwrap_or_else(|| random_id(16));
        let chosen = self.choose(convert::choice(&id, &question)).await?;
        let index: usize = chosen.parse().ok()?;
        question.options.get(index).map(|choice| choice.label.clone())
    }

    async fn review_plan(&self, plan: String) -> PlanReview {
        let id = self.asking().unwrap_or_else(|| random_id(16));
        let chosen = self.choose(convert::plan_review(&id, &plan)).await;
        match chosen.and_then(|id| id.parse::<Mode>().ok()) {
            Some(mode) => PlanReview::Approve(mode),
            None => PlanReview::Decline { feedback: None },
        }
    }
}

/// The other end of a [`Front`]. It sends everything to the client.
pub struct Pump {
    items: mpsc::UnboundedReceiver<Item>,
    front: Arc<Front>,
}

/// Connects a session with the client.
pub fn connect(session: &str, client: Client, cwd: PathBuf, untitled: bool) -> (Arc<Front>, Pump) {
    let (sender, items) = mpsc::unbounded_channel();
    let front = Arc::new(Front {
        session: session.to_owned(),
        client,
        cwd,
        items: sender,
        agent: OnceLock::new(),
        sent: Mutex::default(),
        asking: Mutex::default(),
        untitled: Mutex::new(untitled),
    });
    (front.clone(), Pump { items, front })
}

/// A session that the client works with.
pub struct Open {
    pub agent: Agent,
    front: Arc<Front>,
    /// The prompts that the client waits for.
    prompts: Mutex<HashMap<u64, CancellationToken>>,
    next: AtomicU64,
}

/// Ends a prompt, also when the client takes its request back.
struct Prompt<'a> {
    open: &'a Open,
    id: u64,
    cancel: CancellationToken,
    done: bool,
}

impl Drop for Prompt<'_> {
    fn drop(&mut self) {
        lock(&self.open.prompts).remove(&self.id);
        lock(&self.open.front.sent).retain(|sent| sent.prompt != self.id);
        if !self.done {
            self.open.agent.abort();
            self.open.front.send(Item::PromptEnds(oneshot::channel().0));
        }
    }
}

impl Open {
    /// Nothing is sent before the client has the answer to the request that opened the session.
    pub fn new(agent: Agent, pump: Pump, peer: Arc<Peer>, answered: Answered) -> Arc<Self> {
        let Pump { items, front } = pump;
        let _ = front.agent.set(agent.downgrade());
        let view = View::new(front.client, front.cwd.clone());
        let session = front.session.clone();
        tokio::spawn(deliver(items, peer, session, view, agent.downgrade(), answered));
        Arc::new(Self { agent, front, prompts: Mutex::default(), next: AtomicU64::new(1) })
    }

    /// Tells the client what it needs to know from the start.
    pub fn introduce(&self, goes_on: bool) {
        self.front.send(Item::Event(AgentEvent::CommandsChanged));
        if goes_on {
            let status = self.agent.status();
            self.front.send(Item::Event(AgentEvent::Usage {
                context_tokens: status.context_tokens,
                context_limit: status.context_limit,
                total: status.usage,
            }));
        }
    }

    /// The updates that show the conversation so far.
    pub fn history(&self) -> Vec<Value> {
        let mut view = View::new(self.front.client, self.front.cwd.clone());
        self.agent.history().iter().flat_map(|event| view.event(event)).collect()
    }

    /// Stops everything that the client waits for.
    pub fn cancel(&self) {
        for cancel in lock(&self.prompts).values() {
            cancel.cancel();
        }
        self.agent.abort();
    }

    /// Gives the agent a prompt and waits until it is done with it. A prompt that arrives while the
    /// agent works waits for its turn.
    pub async fn prompt(&self, input: UserInput) -> Result<Value, RpcError> {
        let id = self.next.fetch_add(1, Ordering::Relaxed);
        let cancel = CancellationToken::new();
        // A cancellation can come right after the prompt, so it has to be known from the start.
        lock(&self.prompts).insert(id, cancel.clone());
        let mut prompt = Prompt { open: self, id, cancel, done: false };
        self.front.send(Item::PromptBegins);
        let before = self.agent.session().total_usage();

        let outcome = self.run(&prompt, input).await;
        let stop = match &outcome {
            Outcome::Done | Outcome::Declined | Outcome::Failed { .. } => "end_turn",
            Outcome::Aborted => "cancelled",
            Outcome::Limit { .. } => "max_turn_requests",
            Outcome::Stopped { reason } => {
                self.front.send(Item::Say(format!("Stopped: {reason}.")));
                "end_turn"
            }
            Outcome::Refused { reason } => self.take_back(id, reason),
        };
        let (sent, everything) = oneshot::channel();
        self.front.send(Item::PromptEnds(sent));
        prompt.done = true;
        let _ = everything.await;

        let usage = convert::usage(&self.agent.session().total_usage().since(&before));
        match outcome {
            Outcome::Failed { error } => {
                let mut error = RpcError::internal(error);
                error.data = Some(json!({"usage": usage}));
                Err(error)
            }
            _ => Ok(json!({"stopReason": stop, "usage": usage})),
        }
    }

    async fn run(&self, prompt: &Prompt<'_>, mut input: UserInput) -> Outcome {
        // The text comes last. In front of it there are only files and images.
        let command = input.content.last().and_then(Block::as_text).unwrap_or_default().to_owned();
        if let Some(instructions) = built_in(&command, "/compact") {
            if let Err(error) = self.agent.compact(Some(instructions)).await
                && !prompt.cancel.is_cancelled()
            {
                self.front.send(Item::Say(format!("Not summarized: {error}.")));
            }
        } else {
            let expanded = tokio::select! {
                expanded = self.agent.expand(&command) => expanded,
                () = prompt.cancel.cancelled() => return Outcome::Aborted,
            };
            let mut sends = true;
            match expanded {
                None => {}
                Some(Ok(Expanded { message, prompt, terms })) => {
                    if let Some(message) = message {
                        self.front.send(Item::Say(message));
                    }
                    sends = prompt.is_some();
                    input.terms = terms;
                    if let Some(prompt) = prompt {
                        input.content.pop();
                        input.content.push(Block::text(prompt));
                    }
                }
                Some(Err(error)) => {
                    self.front.send(Item::Say(error));
                    sends = false;
                }
            }
            if sends && !prompt.cancel.is_cancelled() {
                let sent = Sent { prompt: prompt.id, text: input.text(), entry: None };
                lock(&self.front.sent).push(sent);
                self.agent.send(input, When::Later);
            }
        }
        // Another prompt can come after a cancellation and before the end of this one.
        let ended = self.agent.end_of_run();
        if prompt.cancel.is_cancelled() {
            self.agent.abort();
        }
        let cancelled = async {
            prompt.cancel.cancelled().await;
            ended.await;
        };
        tokio::select! {
            biased;
            () = cancelled => Outcome::Aborted,
            // An extension can also have started something.
            outcome = self.agent.wait() => outcome,
        }
    }

    /// After a refusal, clients take the prompt out of the conversation. So the agent does, too:
    /// with the prompt still there, the model would only decline again.
    fn take_back(&self, id: u64, reason: &str) -> &'static str {
        let entry = lock(&self.front.sent)
            .iter()
            .find(|sent| sent.prompt == id)
            .and_then(|sent| sent.entry.clone());
        // It waited behind the one that was refused.
        let Some(entry) = entry else { return "cancelled" };
        let mut text = format!("The model declined to answer: {reason}");
        if self.agent.move_to(&entry, false).is_ok() {
            text.push_str("\nYour message was taken out of the conversation, so that you can ask in another way.");
        }
        self.front.send(Item::Say(text));
        "refusal"
    }
}

/// What follows after the name of a command, if the text is one.
fn built_in<'a>(text: &'a str, name: &str) -> Option<&'a str> {
    let rest = text.trim().strip_prefix(name)?;
    (rest.is_empty() || rest.starts_with(char::is_whitespace)).then(|| rest.trim())
}

async fn deliver(
    mut items: mpsc::UnboundedReceiver<Item>,
    peer: Arc<Peer>,
    session: String,
    mut view: View,
    agent: WeakAgent,
    answered: Answered,
) {
    let _ = answered.await;
    let send = |updates: Vec<Value>| {
        for update in updates {
            peer.notify("session/update", json!({"sessionId": session, "update": update}));
        }
    };
    while let Some(item) = items.recv().await {
        match item {
            Item::Event(event) => {
                send(view.event(&event));
                if let Some(agent) = agent.upgrade() {
                    send(settings(&agent, &event));
                }
            }
            Item::Echo(event) => send(view.event(&event)),
            Item::Title(title) => {
                send(vec![json!({"sessionUpdate": "session_info_update", "title": title})]);
            }
            Item::Say(text) => send(view.say(&text)),
            Item::PromptBegins => send(view.prompt(true)),
            Item::PromptEnds(sent) => {
                send(view.prompt(false));
                let _ = sent.send(());
            }
            // Nobody waits for the answer any more.
            Item::Ask(Ask { asked, .. }) if asked.is_closed() => {}
            Item::Ask(Ask { method, params, call, asked }) => {
                if let Some(call) = call {
                    view.asked(&call);
                }
                let _ = asked.send(peer.call(method, params));
            }
        }
    }
}

/// Updates about the settings of a session, for which the agent has to be asked.
fn settings(agent: &Agent, event: &AgentEvent) -> Vec<Value> {
    let options = || {
        json!({
            "sessionUpdate": "config_option_update",
            "configOptions": convert::config_options(agent),
        })
    };
    match event {
        AgentEvent::ModeChanged { mode } => {
            vec![json!({"sessionUpdate": "current_mode_update", "currentModeId": mode}), options()]
        }
        AgentEvent::ModelChanged { .. } => vec![options()],
        AgentEvent::CommandsChanged => vec![json!({
            "sessionUpdate": "available_commands_update",
            "availableCommands": convert::commands(agent),
        })],
        AgentEvent::Renamed { name } => {
            vec![json!({"sessionUpdate": "session_info_update", "title": name})]
        }
        _ => Vec::new(),
    }
}
