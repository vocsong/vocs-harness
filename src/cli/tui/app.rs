//! The interface while it runs. Everything that happens comes in here, one thing after the other.

use std::{
    collections::{BTreeMap, VecDeque},
    io,
    path::PathBuf,
    sync::Arc,
    time::{Duration, Instant},
};

use async_trait::async_trait;
use crossterm::event::KeyEvent;
use tokio::{
    sync::{mpsc, oneshot},
    task::AbortHandle,
};

use super::{
    Stage,
    blocks::Transcript,
    clipboard, commands,
    complete::{self, Files, Popup},
    dialogs::{Ask, Dialog},
    editor::{Editor, Written},
    focus::{Focus, Owner, Press},
    keys::{Action, typed},
    menu::Menu,
    pickers::Picker,
    prompts,
    status::{Activity, PULSE, State, pulse},
    terminal::{self, Input},
    text::{ACCENT, Color, DIM, Line, PLAIN, tidy},
    tree::draft,
};
use crate::{
    agent::{
        Agent, AgentEvent, Approval, ApprovalRequest, CommandKind, Expanded, Frontend, Interceptor,
        Level, Outcome, PlanReview, Question, Terms, UserInput, When,
    },
    cli::{RunArgs, input::attach, setup::Setup},
    config::KeyList,
    git,
    paths::{self, Home},
    permissions::Mode,
    types::{Block, ImageSource},
    util::{first_line, plural},
};

/// How soon one picture can follow another when the agent is the reason for it.
const FRAME: Duration = Duration::from_millis(15);
/// A window that is being resized is drawn again once it stays as it is for this long.
const SETTLED: Duration = Duration::from_millis(100);
/// How long the first of two presses of a key counts.
const TWICE: Duration = Duration::from_secs(2);
/// How long the list of files is good for.
const FILES: Duration = Duration::from_secs(10);

pub enum Event {
    Agent(AgentEvent),
    Ask(Ask),
    /// The agent does not wait for some answer any more.
    Withdrawn,
    Task(Task),
}

/// What is left to do when something in the background is ready.
pub type Task = Box<dyn FnOnce(&mut App) + Send>;

/// The user, as the agent sees them.
pub struct Front(pub mpsc::UnboundedSender<Event>);

/// Takes a question back when the agent stops waiting for the answer.
struct Waiting<'a>(&'a Front);

impl Drop for Waiting<'_> {
    fn drop(&mut self) {
        let _ = self.0.0.send(Event::Withdrawn);
    }
}

impl Front {
    async fn ask<T>(&self, ask: impl FnOnce(oneshot::Sender<T>) -> Ask) -> Option<T> {
        let (sender, answer) = oneshot::channel();
        let _waiting = Waiting(self);
        self.0.send(Event::Ask(ask(sender))).ok()?;
        answer.await.ok()
    }
}

impl Interceptor for Front {
    fn observe(&self, event: &AgentEvent) {
        let _ = self.0.send(Event::Agent(event.clone()));
    }
}

#[async_trait]
impl Frontend for Front {
    fn can_ask(&self) -> bool {
        true
    }

    async fn approve(&self, request: ApprovalRequest) -> Approval {
        let answer = self.ask(|sender| Ask::Approval(request, sender)).await;
        answer.unwrap_or(Approval::Decline { feedback: None, stop: true })
    }

    async fn ask(&self, question: Question) -> Option<String> {
        self.ask(|sender| Ask::Question(question, sender)).await.flatten()
    }

    async fn review_plan(&self, _: String) -> PlanReview {
        let answer = self.ask(Ask::Plan).await;
        answer.unwrap_or(PlanReview::Decline { feedback: None })
    }
}

/// Something that needs the terminal for itself.
#[derive(Clone, Copy)]
enum Wish {
    Edit,
    Suspend,
}

/// Something that runs beside the conversation, because the user asked for it.
struct Work {
    id: u64,
    text: String,
    began: Instant,
    task: AbortHandle,
    on_stop: OnStop,
}

/// What ends something in the background when the user stops everything.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum OnStop {
    /// The agent does it.
    Agent,
    /// Its task is dropped.
    Task,
    /// Nothing does. It takes only a moment.
    Nothing,
}

/// What the interface has to know from the start.
pub struct Begin {
    pub home: Home,
    pub cwd: PathBuf,
    pub keys: BTreeMap<String, KeyList>,
    pub bell: bool,
    /// The user has switched the questions off, so the mode for that can be chosen again.
    pub bypass: bool,
    /// Keeps what the user writes for the next time.
    pub saves: bool,
    pub first: Option<UserInput>,
    /// What to say below the header.
    pub notes: Vec<(Level, String)>,
}

pub struct App {
    pub stage: Stage,
    events: mpsc::UnboundedReceiver<Event>,
    pub sender: mpsc::UnboundedSender<Event>,
    /// Missing while it is still starting.
    pub agent: Option<Agent>,
    pub begin: Begin,
    pub transcript: Transcript,
    pub editor: Editor,
    pub state: State,
    pub menu: Option<(Menu, Picker)>,
    popup: Option<Popup>,
    commands: Vec<complete::Command>,
    files: Arc<Files>,
    /// When the files were last looked for.
    looked: Option<Instant>,
    dialogs: VecDeque<Dialog>,
    /// Whether the first of them gets the keys.
    focus: Focus,
    activity: Option<Activity>,
    work: Vec<Work>,
    count: u64,
    queue: (Vec<UserInput>, Vec<UserInput>),
    /// What happened before the agent was ready.
    early: Vec<AgentEvent>,
    held: Vec<(Written, When)>,
    /// The key that does something when it is pressed again, and what that is.
    armed: Option<(Action, Instant, String)>,
    /// `None` if the terminal says nothing about it.
    focused: Option<bool>,
    resized: Option<Instant>,
    wish: Option<Wish>,
    /// The last message of the user.
    pub prompt: Option<String>,
    title: String,
    /// When to draw next, and when that was done last.
    due: Option<Instant>,
    drawn: Instant,
    done: bool,
    failed: Option<anyhow::Error>,
}

impl App {
    pub fn new(stage: Stage, begin: Begin) -> Self {
        let (sender, events) = mpsc::unbounded_channel();
        let transcript = Transcript::new(stage.keys.name(Action::Details));
        let history = prompts::load(&begin.home, &begin.cwd);
        let state = State {
            folder: begin.cwd.clone(),
            branch: git::branch(&begin.cwd),
            model: "starting…".into(),
            ..State::default()
        };
        let mut app = Self {
            stage,
            events,
            sender,
            agent: None,
            begin,
            transcript,
            editor: Editor::new(history),
            state,
            menu: None,
            popup: None,
            commands: Vec::new(),
            files: Arc::default(),
            looked: None,
            dialogs: VecDeque::new(),
            focus: Focus::default(),
            activity: None,
            work: Vec::new(),
            count: 0,
            queue: (Vec::new(), Vec::new()),
            early: Vec::new(),
            held: Vec::new(),
            armed: None,
            focused: None,
            resized: None,
            wish: None,
            prompt: None,
            title: String::new(),
            due: Some(Instant::now()),
            drawn: Instant::now(),
            done: false,
            failed: None,
        };
        app.read_commands();
        app
    }

    /// Starts the agent. Until it is ready, what the user writes waits.
    pub fn start(&mut self, setup: Setup, args: RunArgs) {
        let front = Arc::new(Front(self.sender.clone()));
        let work = async move { setup.start(&args, front.clone(), vec![front]).await };
        self.spawn("Starting", OnStop::Task, work, Self::started);
    }

    /// Runs until the user leaves. Returns the agent, which still has to be closed, also after an
    /// error.
    pub async fn run(mut self) -> (Option<Agent>, anyhow::Result<()>) {
        let result = self.work().await;
        let (agent, failed) = (self.agent.take(), self.failed.take());
        for work in &self.work {
            work.task.abort();
        }
        // This gives the terminal back, so that errors can be read.
        drop(self);
        (agent, result.map_err(anyhow::Error::from).and(failed.map_or(Ok(()), Err)))
    }

    async fn work(&mut self) -> io::Result<()> {
        while !self.done {
            if let Some(wish) = self.wish.take() {
                self.grant(wish).await?;
            }
            if self.due.is_some_and(|due| due <= Instant::now()) {
                self.draw()?;
            }
            let due = self.due;
            tokio::select! {
                biased;
                () = self.stage.signals.next() => self.done = true,
                input = self.stage.inputs.recv() => {
                    self.input(input.unwrap_or(Input::Closed));
                    self.due = Some(Instant::now());
                }
                Some(event) = self.events.recv() => {
                    self.event(event);
                    // What is there already belongs into the same picture.
                    while let Ok(event) = self.events.try_recv() {
                        self.event(event);
                        if self.done || self.drawn.elapsed() > 10 * FRAME {
                            break;
                        }
                    }
                    let soon = self.drawn + FRAME;
                    self.due = Some(self.due.map_or(soon, |due| due.min(soon)));
                }
                () = tokio::time::sleep_until(due.unwrap_or(self.drawn).into()), if due.is_some() => {}
            }
        }
        Ok(())
    }

    pub fn quit(&mut self) {
        self.done = true;
    }

    // From the agent -----------------------------------------------------------------------------

    fn event(&mut self, event: Event) {
        match event {
            Event::Agent(event) if self.agent.is_none() => self.early.push(event),
            Event::Agent(event) => self.agent_event(&event),
            Event::Ask(ask) => {
                self.dialogs.push_back(Dialog::new(ask, &self.begin.cwd, self.begin.bypass));
                if self.dialogs.len() == 1 {
                    self.next_dialog();
                }
            }
            Event::Withdrawn => {
                let first_is_void = self.dialogs.front().is_some_and(Dialog::is_void);
                self.dialogs.retain(|dialog| !dialog.is_void());
                if first_is_void {
                    self.next_dialog();
                }
            }
            Event::Task(task) => task(self),
        }
    }

    /// Begins to show the first question, if there is one.
    fn next_dialog(&mut self) {
        self.focus.next();
        if !self.dialogs.is_empty() {
            self.ring();
        }
    }

    fn agent_event(&mut self, event: &AgentEvent) {
        if let Some(activity) = &mut self.activity {
            activity.event(event);
        }
        self.note_prompt(event);
        match event {
            AgentEvent::RunStart => self.activity = Some(Activity::new()),
            AgentEvent::Queue { steering, follow_ups } => {
                self.queue = (steering.clone(), follow_ups.clone());
            }
            AgentEvent::Usage { context_tokens, context_limit, total } => {
                self.state.context = (*context_tokens, *context_limit);
                self.state.cost = total.cost;
            }
            AgentEvent::ModeChanged { mode } => self.state.mode = *mode,
            AgentEvent::ModelChanged { .. } => self.refresh(),
            AgentEvent::Job { .. } => {
                self.state.jobs = self.agent.as_ref().map_or(0, |agent| agent.jobs().running());
            }
            AgentEvent::Moved { restored, skipped } => return self.moved(restored, skipped),
            AgentEvent::Status { source, text } => {
                match text {
                    Some(text) => self.state.notes.insert(source.clone(), text.clone()),
                    None => self.state.notes.remove(source),
                };
            }
            AgentEvent::CommandsChanged => self.read_commands(),
            AgentEvent::Renamed { name } => self.state.name = Some(name.clone()),
            _ => {}
        }
        self.transcript.event(event);
        if let AgentEvent::RunEnd { outcome, unsent } = event {
            self.run_ended(outcome, unsent);
        }
    }

    fn note_prompt(&mut self, event: &AgentEvent) {
        if let AgentEvent::UserMessage { entry, origin, .. } = event
            && origin.is_human()
        {
            self.prompt = Some(entry.clone());
        }
    }

    fn run_ended(&mut self, outcome: &Outcome, unsent: &[UserInput]) {
        self.activity = None;
        self.queue = (Vec::new(), Vec::new());
        self.put_back(unsent);
        self.state.branch = git::branch(&self.begin.cwd);
        if let Outcome::Refused { reason } = outcome {
            self.take_back(reason);
        }
        if *outcome != Outcome::Aborted {
            self.ring();
        }
    }

    /// After a refusal the prompt goes back into the field: as long as it is in the conversation,
    /// the model would decline again.
    fn take_back(&mut self, reason: &str) {
        let (Some(agent), Some(entry)) = (self.agent.clone(), self.prompt.take()) else { return };
        let written = self.written_at(&entry);
        if agent.move_to(&entry, false).is_err() {
            return;
        }
        let reason = Some(reason).filter(|reason| !reason.is_empty());
        let why = reason.map(|reason| format!(": {}", reason.trim_end_matches('.')));
        let text = format!(
            "The model declined to answer{}. Your message was taken out of the conversation and is in the field again, so that you can change it.",
            why.unwrap_or_default()
        );
        // The conversation is shown again first, and that would wipe this away.
        self.later(move |app| {
            app.note(Level::Warning, text);
            if let Some((text, images)) = written {
                app.editor.put_back(&text, images);
            }
        });
    }

    /// What the user wrote in an earlier message.
    pub fn written_at(&self, entry: &str) -> Option<(String, Vec<ImageSource>)> {
        let session = self.agent.as_ref()?.session();
        match &session.entry(entry)?.kind {
            crate::session::EntryKind::Message {
                message: crate::types::Message::User { content, .. },
            } => Some(self.written(content)),
            _ => None,
        }
    }

    /// The same for the content of a message. A command comes back as one, so that all that its
    /// file says applies again.
    fn written(&self, content: &[Block]) -> (String, Vec<ImageSource>) {
        let (text, images) = draft(content);
        (self.transcript.short(content).map_or(text, str::to_owned), images)
    }

    fn moved(&mut self, restored: &[PathBuf], skipped: &[(PathBuf, String)]) {
        let Some(agent) = self.agent.clone() else { return };
        self.show_history(&agent);
        self.tell_files(restored, skipped);
        let _ = self.stage.screen.clear();
    }

    /// Tells which files are as they were.
    pub fn tell_files(&mut self, restored: &[PathBuf], skipped: &[(PathBuf, String)]) {
        let name = |path: &PathBuf| paths::display(path, &self.begin.cwd);
        if !restored.is_empty() {
            let names: Vec<String> = restored.iter().map(name).collect();
            let text = format!("Files are as they were then: {}", names.join(", "));
            self.transcript.note(Level::Info, text);
        }
        for (path, reason) in skipped {
            let text = format!("{} was left as it is: {reason}", name(path));
            self.transcript.note(Level::Warning, text);
        }
    }

    /// Shows the conversation from its beginning.
    fn show_history(&mut self, agent: &Agent) {
        self.transcript.clear();
        self.prompt = None;
        for event in agent.history() {
            self.note_prompt(&event);
            self.transcript.event(&event);
        }
        self.refresh();
    }

    /// Takes over what is shown below the field.
    pub fn refresh(&mut self) {
        let Some(agent) = &self.agent else { return };
        let status = agent.status();
        self.state.mode = status.mode;
        self.state.model = agent.model().name.clone();
        self.state.effort = status.effort;
        self.state.context = (status.context_tokens, status.context_limit);
        self.state.cost = status.usage.cost;
        self.state.jobs = status.running_jobs;
        self.state.name = status.session_name;
    }

    /// The agent is ready.
    fn started(&mut self, agent: anyhow::Result<Agent>) {
        let agent = match agent {
            Ok(agent) => agent,
            Err(error) => {
                self.failed = Some(error);
                self.done = true;
                return;
            }
        };
        self.agent = Some(agent.clone());
        self.read_commands();
        self.header(&agent);
        self.show_history(&agent);
        for (level, text) in std::mem::take(&mut self.begin.notes) {
            self.transcript.note(level, text);
        }
        for event in std::mem::take(&mut self.early) {
            self.agent_event(&event);
        }
        if let Some(first) = self.begin.first.take() {
            match &first.content[..] {
                [Block::Text { text, .. }] => {
                    let text = text.clone();
                    self.remember(&text);
                    self.submit(Written { text, images: Vec::new() }, When::Later);
                }
                _ => agent.send(first, When::Later),
            }
        }
        for (written, when) in std::mem::take(&mut self.held) {
            self.submit(written, when);
        }
    }

    /// What is good to know at the start.
    fn header(&mut self, agent: &Agent) {
        let (model, resources) = (agent.model(), agent.resources());
        let effort = agent.effort().map(|effort| format!(" {effort}")).unwrap_or_default();
        let mut first = Line::new("vh", ACCENT.bold());
        first.push(format!(" {}", env!("CARGO_PKG_VERSION")), DIM);
        first.push(format!(" · {}{effort}", model.name), PLAIN);
        let mut folder = paths::tilde(&self.begin.cwd);
        if let Some(branch) = &self.state.branch {
            folder.push_str(&format!(" ({branch})"));
        }

        let mut parts: Vec<String> = Vec::new();
        for file in &resources.instructions {
            parts.push(match file.path.strip_prefix(&self.begin.cwd) {
                Ok(path) => path.display().to_string(),
                Err(_) => paths::tilde(&file.path),
            });
        }
        let servers = agent.mcp().map_or(0, |servers| servers.list.len());
        let extensions = agent.extensions().list().len();
        for (count, name) in [
            (resources.skills.len(), "skill"),
            (resources.commands.len(), "command"),
            (extensions, "extension"),
            (servers, "MCP server"),
        ] {
            if count > 0 {
                parts.push(plural(count, name));
            }
        }
        let mut lines = vec![first, Line::new(tidy(&folder), DIM)];
        if !parts.is_empty() {
            lines.push(Line::new(tidy(&parts.join(" · ")), DIM));
        }
        self.transcript.lines(lines);
        if let Some(missing) = agent.registry().missing(&model.provider) {
            self.begin.notes.push((Level::Warning, missing));
        }
    }

    // Small things -------------------------------------------------------------------------------

    pub fn note(&mut self, level: Level, text: impl Into<String>) {
        self.transcript.note(level, text);
    }

    /// Does something after everything that is waiting already.
    fn later(&self, task: impl FnOnce(&mut Self) + Send + 'static) {
        let _ = self.sender.send(Event::Task(Box::new(task)));
    }

    /// Runs something in the background and goes on with its result.
    pub fn spawn<T: Send + 'static>(
        &mut self,
        what: &str,
        on_stop: OnStop,
        work: impl Future<Output = T> + Send + 'static,
        then: impl FnOnce(&mut Self, T) + Send + 'static,
    ) {
        /// Reports the end, also when the task was stopped.
        struct End(mpsc::UnboundedSender<Event>, u64);
        impl Drop for End {
            fn drop(&mut self) {
                let id = self.1;
                let task = move |app: &mut App| app.work.retain(|work| work.id != id);
                let _ = self.0.send(Event::Task(Box::new(task)));
            }
        }
        self.count += 1;
        let end = End(self.sender.clone(), self.count);
        let task = tokio::spawn(async move {
            let result = work.await;
            let _ = end.0.send(Event::Task(Box::new(move |app| then(app, result))));
        });
        self.work.push(Work {
            id: self.count,
            text: what.to_owned(),
            began: Instant::now(),
            task: task.abort_handle(),
            on_stop,
        });
    }

    fn is_busy(&self) -> bool {
        self.activity.is_some() || !self.work.is_empty()
    }

    /// Calls the user, if the terminal is not in front.
    fn ring(&mut self) {
        if self.begin.bell && self.focused == Some(false) {
            let _ = self.stage.screen.write("\x07");
        }
    }

    pub fn key_name(&self, action: Action) -> &str {
        self.stage.keys.name(action)
    }

    /// Whether this is the second press of a key. Otherwise says what a second one would do.
    fn twice(&mut self, action: Action, does: &str) -> bool {
        let before = self.armed.take();
        if before.is_some_and(|(armed, since, _)| armed == action && since.elapsed() < TWICE) {
            return true;
        }
        let hint = format!("{} again {does}", self.key_name(action));
        self.armed = Some((action, Instant::now(), hint));
        false
    }

    fn remember(&mut self, text: &str) {
        self.editor.add_to_history(text);
        if self.begin.saves {
            prompts::save(&self.begin.home, &self.begin.cwd, text);
        }
    }

    fn read_commands(&mut self) {
        let own = self.agent.as_ref().map_or_else(Vec::new, Agent::commands);
        let own: Vec<_> = own.into_iter().filter(commands::is_in_reach).collect();
        let is_replaced = |name: &str| own.iter().any(|command| command.name == name);
        let built_in = commands::BUILT_IN.iter().filter(|command| !is_replaced(command.name));
        let built_in = built_in.map(|command| complete::Command {
            name: command.name.into(),
            aliases: command.aliases.iter().copied().filter(|name| !is_replaced(name)).collect(),
            hint: command.hint.into(),
            about: command.about.into(),
        });
        self.commands = built_in.collect();
        self.commands.extend(own.into_iter().map(|command| complete::Command {
            name: command.name,
            aliases: Vec::new(),
            hint: command.hint,
            about: command.description,
        }));
    }

    /// Prints everything again.
    pub fn print_again(&mut self) {
        self.transcript.start_over();
        let _ = self.stage.screen.clear();
    }

    // From the user ------------------------------------------------------------------------------

    fn input(&mut self, input: Input) {
        match input {
            Input::Key(key) => self.key(&key),
            Input::Paste(text) => self.paste(&text),
            Input::Resize => self.resized = Some(Instant::now()),
            Input::Focus(focused) => self.focused = Some(focused),
            Input::Closed => self.done = true,
        }
    }

    /// Whether the keys belong to a question of the agent.
    fn answers(&mut self) -> bool {
        !self.dialogs.is_empty()
            && self.menu.is_none()
            && self.focus.is_asked(!self.editor.is_empty(), Instant::now())
    }

    /// What somebody has begun to type for the question was meant for the field.
    fn give_back(&mut self) {
        let text = self.focus.take_early();
        if let Some(dialog) = self.dialogs.front_mut().filter(|_| !text.is_empty()) {
            dialog.menu.restart();
            self.editor.insert(&text);
        }
    }

    fn key(&mut self, key: &KeyEvent) {
        let action = self.stage.keys.action(key);
        match action {
            Some(Action::Redraw) => return self.print_again(),
            Some(Action::Details) => {
                self.transcript.toggle_details();
                let _ = self.stage.screen.clear();
                return;
            }
            Some(Action::Suspend) => {
                self.wish = cfg!(unix).then_some(Wish::Suspend);
                return;
            }
            _ => {}
        }
        if self.menu.is_some() {
            return self.menu_key(key, action);
        }
        if let Some(dialog) = self.dialogs.pop_front() {
            let press = Press::of(key, action, &dialog.menu, self.focus.early());
            let owner = self.focus.owner(press, !self.editor.is_empty(), Instant::now());
            if owner == Owner::Question {
                match dialog.key(key, action) {
                    Some(dialog) => self.dialogs.push_front(dialog),
                    None => {
                        self.focus.answered(Instant::now());
                        self.next_dialog();
                    }
                }
                return;
            }
            self.dialogs.push_front(dialog);
            if owner == Owner::Nobody {
                return self.dialogs[0].menu.forget();
            }
            self.give_back();
        }
        if self.popup.is_some() && self.popup_key(action) {
            return;
        }
        if !matches!(&self.armed, Some((armed, ..)) if Some(*armed) == action) {
            self.armed = None;
        }
        self.field_key(key, action);
    }

    fn popup_key(&mut self, action: Option<Action>) -> bool {
        let Some(popup) = &mut self.popup else { return false };
        match action {
            Some(Action::Up) => popup.move_by(-1),
            Some(Action::Down) => popup.move_by(1),
            Some(Action::Stop) => self.popup = None,
            Some(Action::Complete) => self.accept(false),
            Some(Action::Send) => self.accept(true),
            _ => return false,
        }
        true
    }

    /// Takes over what the list offers. A command can run at once.
    fn accept(&mut self, runs: bool) {
        let Some(popup) = self.popup.take() else { return };
        let mut text = popup.current().text.clone();
        let is_file = popup.kind == complete::Kind::File;
        // Then there is nothing to complete.
        let is_whole = self.editor.text()[popup.range.clone()] == *text.trim_end();
        if popup.kind == complete::Kind::Command && !runs {
            text.push(' ');
        }
        self.editor.replace(popup.range, &text);
        if runs && (is_whole || !is_file) {
            self.enter(When::Steer);
        } else {
            self.complete();
        }
    }

    /// The width of the text in the field.
    fn field_width(&self) -> usize {
        self.stage.screen.width().saturating_sub(2)
    }

    fn field_key(&mut self, key: &KeyEvent, action: Option<Action>) {
        let is_empty = self.editor.is_empty();
        match action {
            Some(Action::Send) => self.enter(When::Steer),
            Some(Action::Queue) => self.enter(When::Later),
            Some(Action::Unqueue) => self.unqueue(),
            Some(Action::Up)
                if is_empty && !(self.queue.0.is_empty() && self.queue.1.is_empty()) =>
            {
                self.unqueue();
            }
            Some(Action::Stop) => self.stop(),
            Some(Action::Cancel) => self.cancel(),
            Some(Action::Quit) if is_empty => self.want_to_quit(Action::Quit),
            Some(Action::Quit) => self.editor.delete_forward(),
            Some(Action::Mode) => self.next_mode(),
            Some(Action::Model) => self.pick_model(),
            Some(Action::OpenEditor) => self.wish = Some(Wish::Edit),
            Some(Action::PasteImage) => self.paste_from_clipboard(),
            Some(Action::CopyReply) => self.copy_reply(),
            Some(Action::History) => self.pick_history(),
            Some(Action::Complete) => self.complete(),
            Some(action) => {
                let before = self.editor.text().len();
                if self.editor.act(action, self.field_width()) {
                    self.focus.wrote(Instant::now());
                    // Moving around, also in the history, is not a reason to offer something.
                    let moves = matches!(action, Action::Up | Action::Down);
                    if moves || self.editor.text().len() == before {
                        self.popup = None;
                    } else {
                        self.complete();
                    }
                }
            }
            None => {
                if let Some(c) = typed(key) {
                    self.focus.wrote(Instant::now());
                    self.editor.insert(c.encode_utf8(&mut [0; 4]));
                    self.complete();
                }
            }
        }
    }

    fn paste(&mut self, text: &str) {
        if let Some((menu, _)) = &mut self.menu {
            return menu.insert(text);
        }
        if !self.dialogs.is_empty() {
            let has_text = !self.editor.is_empty();
            match self.focus.owner(Press::Write, has_text, Instant::now()) {
                Owner::Question => return self.dialogs[0].menu.insert(text),
                Owner::Field | Owner::Nobody => self.give_back(),
            }
        }
        self.focus.wrote(Instant::now());
        // Files that are dropped on a terminal arrive like this.
        match image_path(text) {
            Some(path) if paths::resolve(&self.begin.cwd, &path).is_file() => {
                self.editor.insert(&format!("{} ", complete::mentioned(&path)));
            }
            _ => self.editor.paste(text),
        }
        self.complete();
    }

    /// Offers what could be meant at the cursor.
    fn complete(&mut self) {
        let (text, cursor) = (self.editor.text(), self.editor.cursor());
        self.popup = complete::command(text, cursor, &self.commands).or_else(|| {
            let (name, _) = commands::split(text)?;
            let own = self.agent.as_ref().and_then(|agent| agent.command(name));
            let own = own.filter(commands::is_in_reach);
            let values = self.values(commands::find(name).filter(|_| own.is_none())?.name);
            let popup = complete::argument(text, cursor, values)?;
            // Everything is written already.
            let written = text[popup.range.clone()].trim() == popup.current().text;
            (!written).then_some(popup)
        });
        if self.popup.is_none() && complete::mention(text, cursor).is_some() {
            self.popup = complete::file(text, cursor, &self.files, &self.begin.cwd);
            self.look_for_files();
        }
    }

    fn look_for_files(&mut self) {
        if self.looked.is_some_and(|looked| looked.elapsed() < FILES) {
            return;
        }
        self.looked = Some(Instant::now());
        let (cwd, sender) = (self.begin.cwd.clone(), self.sender.clone());
        tokio::task::spawn_blocking(move || {
            let files = Arc::new(Files::read(&cwd));
            let task = move |app: &mut Self| {
                app.files = files;
                app.looked = Some(Instant::now());
                let offers_files =
                    app.popup.as_ref().is_none_or(|popup| popup.kind == complete::Kind::File);
                let cursor = app.editor.cursor();
                if offers_files && complete::mention(app.editor.text(), cursor).is_some() {
                    let place = app.popup.as_ref().map(|popup| popup.current().text.clone());
                    app.complete();
                    // The choice stays where it was.
                    if let (Some(popup), Some(place)) = (&mut app.popup, place)
                        && let Some(at) = popup.items.iter().position(|item| item.text == place)
                    {
                        popup.at = at;
                    }
                }
            };
            let _ = sender.send(Event::Task(Box::new(task)));
        });
    }

    fn enter(&mut self, when: When) {
        let cursor = self.editor.cursor();
        if self.editor.text()[..cursor].ends_with('\\') && when == When::Steer {
            self.editor.delete_back();
            self.editor.insert("\n");
            return;
        }
        let written = self.editor.written();
        if written.text.trim().is_empty() && written.images.is_empty() {
            return;
        }
        let written = self.editor.take();
        self.popup = None;
        self.remember(&written.text);
        self.submit(written, when);
    }

    /// Does what the user wrote, or sends it to the agent.
    pub fn submit(&mut self, written: Written, when: When) {
        let Some(agent) = self.agent.clone() else {
            self.held.push((written, when));
            return;
        };
        let text = written.text.trim();
        if let Some(command) = text.strip_prefix('!') {
            let private = command.starts_with('!');
            return self.shell(&agent, command.trim_start_matches('!').trim(), private);
        }
        if let Some((name, arguments)) = commands::split(text) {
            let own = agent.command(name);
            if let Some(command) = own.as_ref().filter(|command| commands::is_in_reach(command)) {
                return self.expand(&agent, command.kind, written, when);
            }
            if let Some(command) = commands::find(name) {
                if own.is_some() {
                    let text = format!(
                        "This project has a /{name} of its own. It takes the place of this one once you trust the project: /trust"
                    );
                    self.note(Level::Info, text);
                }
                return self.command(&agent, command, arguments);
            }
            self.note(Level::Warning, format!("There is no command /{name}. /help shows them."));
            self.editor.put_back(&written.text, written.images);
            return;
        }
        self.send(&agent, text, written.images, None, when);
    }

    /// Runs a command of the user, which the model sees with the next message unless it is private.
    fn shell(&mut self, agent: &Agent, command: &str, private: bool) {
        if command.is_empty() {
            return;
        }
        let (agent, command) = (agent.clone(), command.to_owned());
        let work = async move { agent.shell(&command, private).await };
        self.spawn("Running your command", OnStop::Agent, work, |_, _| {});
    }

    /// Runs a command that a file, a skill or an extension offers.
    fn expand(&mut self, agent: &Agent, kind: CommandKind, written: Written, when: When) {
        let text = written.text.trim().to_owned();
        let work = {
            let (agent, text) = (agent.clone(), text.clone());
            async move { agent.expand(&text).await }
        };
        let name = text.split_whitespace().next().unwrap_or_default().to_owned();
        let on_stop = if kind == CommandKind::Extension { OnStop::Task } else { OnStop::Agent };
        self.spawn(&format!("Running {name}"), on_stop, work, move |app, result| {
            let Some(agent) = app.agent.clone() else { return };
            match result {
                Some(Ok(Expanded { message, prompt, terms })) => {
                    if let Some(message) = message {
                        app.transcript.page(message);
                    }
                    if let Some(prompt) = prompt {
                        app.transcript.abbreviate(&prompt, &text);
                        app.send(&agent, &prompt, written.images, terms, when);
                    }
                }
                Some(Err(error)) => {
                    app.note(Level::Error, error);
                    app.editor.put_back(&text, written.images);
                }
                None => app.note(Level::Error, format!("{name} is gone.")),
            }
        });
    }

    pub fn send(
        &mut self,
        agent: &Agent,
        text: &str,
        images: Vec<ImageSource>,
        terms: Option<Arc<Terms>>,
        when: When,
    ) {
        let mut content: Vec<Block> =
            images.into_iter().map(|source| Block::Image { source }).collect();
        for path in complete::mentions(text) {
            let place = paths::resolve(&self.begin.cwd, &path);
            if image_path(&path).is_none() || !place.is_file() {
                continue;
            }
            match attach(&place, &path) {
                Ok(block) => content.push(block),
                Err(error) => self.note(Level::Warning, format!("{error:#}")),
            }
        }
        if !content.is_empty() && !agent.model().images {
            let text = format!("{} cannot see images.", agent.model().name);
            self.note(Level::Warning, text);
        }
        if !text.is_empty() {
            content.push(Block::text(text));
        }
        agent.send(UserInput { content, terms, ..UserInput::default() }, when);
    }

    /// Puts messages that were not sent back into the field.
    fn put_back(&mut self, messages: &[UserInput]) {
        for message in messages.iter().rev() {
            let (text, images) = self.written(&message.content);
            self.editor.put_back(&text, images);
        }
    }

    fn unqueue(&mut self) {
        if let Some(agent) = self.agent.clone() {
            self.put_back(&agent.take_queue());
        }
    }

    /// Stops everything that the user waits for.
    fn interrupt(&mut self) {
        let Some(agent) = &self.agent else { return };
        agent.abort();
        for work in self.work.iter().filter(|work| work.on_stop == OnStop::Task) {
            work.task.abort();
        }
    }

    fn stop(&mut self) {
        if self.is_busy() {
            return self.interrupt();
        }
        if !self.editor.is_empty() {
            if self.twice(Action::Stop, "to empty the field") {
                self.editor.clear();
            }
        } else if self.prompt.is_some()
            && self.twice(Action::Stop, "to go back to an earlier prompt")
        {
            self.pick_prompt();
        }
    }

    fn cancel(&mut self) {
        if self.agent.is_none() {
            self.quit();
        } else if self.is_busy() {
            self.interrupt();
        } else if self.editor.is_empty() {
            self.want_to_quit(Action::Cancel);
        } else {
            self.editor.clear();
            self.popup = None;
        }
    }

    fn want_to_quit(&mut self, action: Action) {
        let jobs = self.state.jobs;
        let does = if self.activity.is_some() {
            "to stop the agent and quit".to_owned()
        } else if jobs > 0 {
            format!("to quit and stop {}", plural(jobs, "background job"))
        } else if action == Action::Quit {
            // This key means nothing else.
            return self.quit();
        } else {
            "to quit".to_owned()
        };
        if self.twice(action, &does) {
            self.quit();
        }
    }

    fn next_mode(&mut self) {
        let Some(agent) = &self.agent else { return };
        let modes = self.modes();
        let at = modes.iter().position(|mode| *mode == agent.mode()).unwrap_or(0);
        agent.set_mode(modes[(at + 1) % modes.len()]);
    }

    /// The modes that can be chosen. The one without questions has to be asked for at the start.
    pub fn modes(&self) -> Vec<Mode> {
        let mut modes = vec![Mode::Default, Mode::AcceptEdits, Mode::Plan];
        modes.extend(self.begin.bypass.then_some(Mode::BypassPermissions));
        if !modes.contains(&self.state.mode) {
            modes.push(self.state.mode);
        }
        modes
    }

    fn paste_from_clipboard(&mut self) {
        self.spawn("Reading the clipboard", OnStop::Task, clipboard::paste(), |app, content| {
            match content {
                Ok(Some(clipboard::Content::Image(image))) => app.editor.insert_image(image),
                Ok(Some(clipboard::Content::Text(text))) => app.paste(&text),
                Ok(Some(clipboard::Content::Files(files))) => {
                    for file in files {
                        app.editor.insert(&format!("{} ", complete::mentioned(&file)));
                    }
                }
                Ok(None) => app.note(Level::Info, "The clipboard is empty."),
                Err(error) => app.note(Level::Warning, error),
            }
        });
    }

    pub fn copy(&mut self, text: String) {
        let work = async move { (clipboard::copy(&text).await, text) };
        self.spawn("Copying", OnStop::Task, work, |app, (copied, text)| {
            if !copied {
                let _ = app.stage.screen.write(&clipboard::sequence(&text));
            }
            app.note(Level::Info, format!("Copied {}.", plural(text.lines().count(), "line")));
        });
    }

    // The terminal for others --------------------------------------------------------------------

    async fn grant(&mut self, wish: Wish) -> io::Result<()> {
        self.stage.screen.leave()?;
        let pause = self.stage.terminal.pause();
        let edited = match wish {
            Wish::Edit => {
                let written = self.editor.written();
                Some((terminal::edit(&written.text).await, written.images))
            }
            Wish::Suspend => {
                #[cfg(unix)]
                terminal::suspend();
                None
            }
        };
        drop(pause);
        match edited {
            Some((Ok(text), images)) => {
                // The old text can still be brought back.
                self.editor.set("");
                self.editor.put_back(text.trim_end(), images);
            }
            Some((Err(error), _)) => self.note(Level::Error, format!("{error:#}")),
            None => {}
        }
        // The window can have another size now.
        self.resized = Some(Instant::now() - SETTLED);
        self.due = Some(Instant::now());
        Ok(())
    }

    // Drawing ------------------------------------------------------------------------------------

    fn draw(&mut self) -> io::Result<()> {
        if let Some(since) = self.resized {
            if since.elapsed() < SETTLED {
                self.due = Some(since + SETTLED);
                return Ok(());
            }
            self.resized = None;
            if self.stage.screen.resize(terminal::size()) {
                self.print_again();
            }
        }
        let width = self.stage.screen.width();
        let finished = self.transcript.print(width);
        let (live, cursor) = self.live(width);
        self.stage.screen.draw(&finished, &live, cursor)?;
        self.update_title()?;
        self.drawn = Instant::now();
        self.due = self.next_picture();
        Ok(())
    }

    /// When something changes by itself.
    fn next_picture(&self) -> Option<Instant> {
        let times = [
            self.is_busy().then(|| self.drawn + PULSE),
            self.armed.as_ref().map(|(_, since, _)| *since + TWICE),
            self.focus.due().filter(|_| !self.dialogs.is_empty()),
        ];
        times.into_iter().flatten().filter(|time| *time > self.drawn).min()
    }

    fn update_title(&mut self) -> io::Result<()> {
        let mark = if !self.dialogs.is_empty() {
            "? "
        } else if self.is_busy() {
            "● "
        } else {
            ""
        };
        let folder = self.begin.cwd.file_name().unwrap_or(self.begin.cwd.as_os_str());
        let name = self.state.name.clone().unwrap_or_else(|| folder.display().to_string());
        let title = format!("{mark}vh: {}", first_line(&tidy(&name), 60));
        if title != self.title {
            self.stage.screen.write(&format!("\x1b]2;{title}\x07"))?;
            self.title = title;
        }
        Ok(())
    }

    /// Everything below the finished part of the conversation.
    fn live(&mut self, width: usize) -> (Vec<Line>, Option<(usize, usize)>) {
        let height = self.stage.screen.height();
        let mut lines = self.transcript.live(width);
        let answers = self.answers();
        let asks = !self.dialogs.is_empty();
        lines.push(Line::default());
        if let Some(line) = self.activity().filter(|_| !asks) {
            lines.push(line.cut(width));
            lines.extend(self.waiting(width));
            lines.push(Line::default());
        }
        let mut cursor = None;
        let mut show = |menu: &mut Menu, lines: &mut Vec<Line>, room: usize| {
            lines.push(Line::new("─".repeat(width), ACCENT));
            let (rows, at) = menu.view(width, room);
            cursor = at.map(|(row, column)| (row + lines.len(), column));
            lines.extend(rows);
        };
        if let Some((menu, _)) = &mut self.menu {
            show(menu, &mut lines, height.saturating_sub(4));
            return (lines, cursor);
        }
        if let Some(dialog) = self.dialogs.front_mut() {
            let room = if answers { 3 } else { 8 };
            show(&mut dialog.menu, &mut lines, height.saturating_sub(room));
            if answers {
                return (lines, cursor);
            }
        }
        let (field, (row, column)) = self.field(width, height);
        cursor = Some((row + lines.len(), column));
        lines.extend(field);
        lines.extend(self.below(width));
        (lines, cursor)
    }

    fn activity(&self) -> Option<Line> {
        let key = self.key_name(Action::Stop);
        if let Some(activity) = &self.activity {
            return Some(activity.line(&self.begin.cwd, key));
        }
        let work = self.work.last()?;
        let key = if work.on_stop == OnStop::Nothing { "" } else { key };
        Some(pulse(work.began, &work.text, PLAIN, key))
    }

    /// The messages that wait to be sent.
    fn waiting(&self, width: usize) -> Vec<Line> {
        const SHOWN: usize = 3;
        let (steering, later) = &self.queue;
        let own = |messages: &'_ [UserInput], when: &str| -> Vec<Line> {
            let own = messages.iter().filter(|message| message.origin.is_human());
            own.map(|message| {
                let text = first_line(&tidy(&draft(&message.content).0), 200);
                let mut line = Line::new(format!("  {when} "), DIM);
                line.push(text, DIM.italic());
                line.cut(width)
            })
            .collect()
        };
        let mut lines = own(steering, "next:");
        lines.extend(own(later, "then:"));
        if lines.is_empty() {
            return lines;
        }
        if lines.len() > SHOWN {
            let more = lines.split_off(SHOWN).len();
            lines.push(Line::new(format!("  … and {more} more"), DIM));
        }
        let key = self.key_name(Action::Unqueue);
        if !key.is_empty() {
            lines.push(Line::new(format!("  {key} to take them back"), DIM));
        }
        lines
    }

    /// The field, between two lines.
    fn field(&self, width: usize, height: usize) -> (Vec<Line>, (usize, usize)) {
        let text = self.editor.text();
        let is_shell = text.trim_start().starts_with('!');
        let style = if is_shell {
            PLAIN.color(Color::Magenta)
        } else if self.state.mode == Mode::Plan {
            ACCENT
        } else {
            DIM
        };
        // The name of a command that exists stands out.
        let marked = match commands::split(text) {
            Some((name, _)) if self.is_command(name) => name.len() + 1,
            _ => 0,
        };
        let room = (height * 2 / 5).max(3);
        let (rows, (row, column)) = self.editor.view(self.field_width(), room, marked);
        let rule = Line::new("─".repeat(width), style);
        let mut lines = vec![rule.clone()];
        for (index, row) in rows.into_iter().enumerate() {
            let start = if index > 0 { "  " } else { "> " };
            let mut line = Line::new(start, if is_shell { style } else { ACCENT.bold() });
            line.append(row);
            if text.is_empty() && self.prompt.is_none() && self.activity.is_none() {
                line.push("What should be done? /help shows what else is possible.", DIM);
            }
            lines.push(line.cut(width));
        }
        lines.push(rule);
        (lines, (row + 1, column + 2))
    }

    fn is_command(&self, name: &str) -> bool {
        commands::find(name).is_some() || self.commands.iter().any(|command| command.name == name)
    }

    /// What is below the field: a list of completions, a hint, or the state of the session.
    fn below(&self, width: usize) -> Vec<Line> {
        if let Some(popup) = &self.popup {
            return popup.view(width);
        }
        let mut lines = self.state.lines(width, self.key_name(Action::Mode));
        let hint = self.armed.as_ref().filter(|(_, since, _)| since.elapsed() < TWICE);
        if let Some((_, _, hint)) = hint {
            lines[0] = Line::new(format!("  {hint}"), PLAIN).cut(width);
        } else if self.editor.text().trim_start().starts_with('!') {
            let text = "  runs in your shell · the agent sees it with your next message, unless you write !!";
            lines[0] = Line::new(text, PLAIN.color(Color::Magenta)).cut(width);
        }
        lines
    }
}

/// The path of an image, if the whole text is one.
fn image_path(text: &str) -> Option<String> {
    let text = text.trim();
    let quoted = |quote| text.strip_prefix(quote).and_then(|text| text.strip_suffix(quote));
    let mut path = quoted('"').or_else(|| quoted('\'')).unwrap_or(text).to_owned();
    if !cfg!(windows) {
        path = path.replace("\\ ", " ");
    }
    if path.is_empty() || path.contains('\n') || path.len() > 1000 {
        return None;
    }
    let end = path.rsplit_once('.')?.1.to_lowercase();
    matches!(end.as_str(), "png" | "jpg" | "jpeg" | "gif" | "webp").then_some(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dropped_images_are_recognized() {
        assert_eq!(
            image_path(" \"C:\\my pictures\\a.PNG\" ").as_deref(),
            Some("C:\\my pictures\\a.PNG")
        );
        assert_eq!(image_path("'/a b.jpg'").as_deref(), Some("/a b.jpg"));
        assert_eq!(image_path("a.txt"), None);
        assert_eq!(image_path("two\nlines.png"), None);
        if !cfg!(windows) {
            assert_eq!(image_path("/a\\ b.png").as_deref(), Some("/a b.png"));
        }
    }
}
