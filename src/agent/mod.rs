//! The agent: a conversation with a model that can use tools.
//!
//! An [`Agent`] is a cheap handle. It works in the background, and everything that happens arrives
//! as an [`AgentEvent`]. Front ends differ only in how they show events and answer questions.

mod calls;
mod compact;
pub mod events;
mod history;
mod prompt;
pub mod resources;
mod run;
mod templates;
mod tools;

use std::{
    collections::{BTreeMap, HashMap, HashSet, VecDeque},
    panic::AssertUnwindSafe,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, MutexGuard, Weak,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::Duration,
};

use anyhow::{Context as _, bail};
use futures_util::FutureExt;
use serde::Serialize;
use serde_json::{Map, Value, json};
use tokio::sync::{Semaphore, mpsc, watch};
use tokio_util::sync::CancellationToken;

pub use self::events::{
    AgentEvent, Approval, ApprovalRequest, Choice, Forward, Frontend, Interceptor, Level, Outcome,
    PlanReview, Question, Scope, Terms, Unattended, UserInput,
};
pub use self::history::past;
use self::{
    resources::{AgentKind, Draft, Resources, Scoped, Sources},
    templates::Part,
};
use crate::{
    checkpoints::{self, Cause, Change, Files},
    config::{self, Loaded, Settings},
    docs,
    extensions::{self, Extensions, Place},
    hooks::{self, Event, Hooks, Occasion},
    mcp::{Host, McpTool, OnProblem, Servers},
    paths::{self, Home, PROJECT_DIR},
    permissions::{
        Engine, Mode, RuleSet,
        rules::{Base, Rule, canonical_tool, claude_agent},
    },
    proc::Shell,
    provider::{
        Registry, RetryPolicy,
        catalog::{DEFAULT_MODEL, Model},
    },
    session::{Entry, EntryKind, Session, is_prompt, short_id},
    tools::{
        Tool, ToolBox, ToolContext,
        jobs::{Job, Jobs},
    },
    types::{self, Effort, Message, Origin, Usage},
    util::{first_line, lock, random_id},
};

/// pi's four tools.
const MINIMAL_TOOLS: &[&str] = &["read", "write", "edit", "bash"];

/// How to start an agent.
pub struct Options {
    pub home: Home,
    pub cwd: PathBuf,
    pub loaded: Loaded,
    pub session: Session,
    pub frontend: Arc<dyn Frontend>,
    /// These override the settings and what the session was using.
    pub model: Option<String>,
    pub effort: Option<Effort>,
    pub mode: Option<Mode>,
    /// The tools to offer: names, `minimal` or `default`.
    pub tools: Option<Vec<String>>,
    pub exclude_tools: Vec<String>,
    /// Replaces the built-in system prompt.
    pub system_prompt: Option<String>,
    pub append_system_prompt: Option<String>,
    /// Leaves out AGENTS.md and similar files.
    pub no_instructions: bool,
    pub extra_dirs: Vec<PathBuf>,
    pub allow: Vec<String>,
    pub deny: Vec<String>,
    pub max_turns: Option<u32>,
    /// Extensions besides those in the usual places.
    pub extensions: Vec<PathBuf>,
    /// Leaves out the extensions in the usual places.
    pub no_extensions: bool,
    pub extra_tools: Vec<Arc<dyn Tool>>,
    pub interceptors: Vec<Arc<dyn Interceptor>>,
    /// Uses these providers instead of the ones in the settings.
    pub registry: Option<Arc<Registry>>,
    pub retry_policy: Option<RetryPolicy>,
}

impl Options {
    pub fn new(home: Home, cwd: PathBuf, loaded: Loaded, session: Session) -> Self {
        Self {
            home,
            cwd,
            loaded,
            session,
            frontend: Arc::new(Unattended),
            model: None,
            effort: None,
            mode: None,
            tools: None,
            exclude_tools: Vec::new(),
            system_prompt: None,
            append_system_prompt: None,
            no_instructions: false,
            extra_dirs: Vec::new(),
            allow: Vec::new(),
            deny: Vec::new(),
            max_turns: None,
            extensions: Vec::new(),
            no_extensions: false,
            extra_tools: Vec::new(),
            interceptors: Vec::new(),
            registry: None,
            retry_policy: None,
        }
    }
}

/// What an agent and its subagents have in common.
pub(crate) struct Shared {
    home: Home,
    settings: Settings,
    registry: Arc<Registry>,
    shell: Arc<Shell>,
    env: Arc<BTreeMap<String, String>>,
    hooks: Hooks,
    resources: Mutex<Arc<Resources>>,
    interceptors: Vec<Arc<dyn Interceptor>>,
    extra_tools: Vec<Arc<dyn Tool>>,
    mcp: Option<Arc<Servers>>,
    extensions: Arc<Extensions>,
    policy: RetryPolicy,
    sources: Sources,
    /// Limits how many subagents run at once, and how many there can be.
    slots: Arc<Semaphore>,
    subagents: AtomicUsize,
    max_subagents: usize,
    /// Where approvals for this project are saved.
    project_settings: PathBuf,
}

#[derive(Default)]
struct State {
    model: Option<Arc<Model>>,
    effort: Option<Effort>,
    /// The user's own choice, while a command has the agent work with another model or effort.
    own_model: Option<(Arc<Model>, Option<Effort>)>,
    /// What the user has read once and does not need to read again.
    told: HashSet<String>,
    steering: VecDeque<UserInput>,
    follow_ups: VecDeque<UserInput>,
    /// What the user's own commands printed. It joins the conversation as soon as that has begun
    /// and nothing else is being added.
    outputs: Vec<UserInput>,
    /// Texts from the harness for the model, sent with the next request.
    notes: Vec<String>,
    /// What hooks want the model to know at the start.
    start_context: Vec<String>,
    /// What extensions and hooks want it to know with the next request.
    more_context: Vec<String>,
    /// Some of that cannot wait until the user says something.
    is_urgent: bool,
    ended_jobs: Vec<Arc<Job>>,
    run: Option<RunHandle>,
    /// What waited when the user stopped the run. It goes back to them when the run has ended. What
    /// they send after that is for the next run.
    unsent: Option<Vec<UserInput>>,
    /// Folders whose instruction files were looked for already, and files that came in from there.
    visited: HashSet<PathBuf>,
    /// Instructions from these folders that are only about some files.
    scoped: Vec<Scoped>,
    failed_compactions: u32,
    /// Whether the last request gave a reply that is part of the conversation.
    has_reply: bool,
    /// Stops the commands that the user runs.
    user_commands: CancellationToken,
}

struct RunHandle {
    cancel: CancellationToken,
    outcome: watch::Receiver<Option<Outcome>>,
}

/// Takes the place of a run while the session changes, so that nobody adds to it. Messages that
/// arrive in the meantime are sent afterwards.
struct Busy {
    agent: Arc<Inner>,
    cancel: CancellationToken,
    outcome: watch::Sender<Option<Outcome>>,
}

impl Drop for Busy {
    fn drop(&mut self) {
        let mut state = lock(&self.agent.state);
        self.agent.add_outputs(&mut state);
        state.run = None;
        let outcome = if self.cancel.is_cancelled() { Outcome::Aborted } else { Outcome::Done };
        let unsent = state.take_unsent(&outcome);
        if !unsent.is_empty() {
            self.agent.emit_queue(&state);
            self.agent.emit(AgentEvent::RunEnd { outcome: outcome.clone(), unsent });
        }
        self.outcome.send_replace(Some(outcome));
        if let Some(next) = self.agent.next(&mut state) {
            self.agent.start_run(&mut state, next);
        }
    }
}

pub(crate) struct Inner {
    shared: Arc<Shared>,
    cwd: PathBuf,
    extra_dirs: Vec<PathBuf>,
    frontend: Arc<dyn Frontend>,
    engine: Engine,
    /// Which tools to offer, and what that comes to.
    wanted_tools: Option<Vec<String>>,
    excluded_tools: Vec<String>,
    tools: Mutex<Arc<ToolBox>>,
    files: Arc<Files>,
    jobs: Arc<Jobs>,
    /// Where long output goes. Every session has a folder of its own.
    logs: Mutex<PathBuf>,
    session: Mutex<Session>,
    /// The user knows that the session cannot be saved right now.
    save_failed: AtomicBool,
    state: Mutex<State>,
    listeners: Mutex<Vec<mpsc::UnboundedSender<AgentEvent>>>,
    system: String,
    max_turns: Option<u32>,
    /// Set for a subagent.
    kind: Option<AgentKind>,
    /// What its parent calls a subagent, for example `agent_1`.
    name: String,
    parent: Weak<Inner>,
    /// Subagents of this session that can go on.
    children: Mutex<HashMap<String, Agent>>,
    next_child: AtomicUsize,
}

#[derive(Clone)]
pub struct Agent {
    inner: Arc<Inner>,
}

/// A handle that does not keep the agent alive.
#[derive(Clone)]
pub struct WeakAgent {
    inner: Weak<Inner>,
}

impl WeakAgent {
    pub fn upgrade(&self) -> Option<Agent> {
        self.inner.upgrade().map(|inner| Agent { inner })
    }
}

/// The current state, for status lines and machine interfaces.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Status {
    pub session_id: String,
    pub session_name: Option<String>,
    pub session_file: Option<PathBuf>,
    pub cwd: PathBuf,
    pub model: String,
    pub effort: Option<Effort>,
    pub mode: Mode,
    pub running: bool,
    pub context_tokens: u64,
    pub context_limit: u64,
    pub usage: Usage,
    pub running_jobs: usize,
}

/// Something that the user can start with `/name`.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct CommandInfo {
    pub name: String,
    pub description: String,
    /// What to write after the name.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub hint: String,
    pub kind: CommandKind,
    /// It is the user's own, or from a project that they trust.
    #[serde(skip)]
    pub trusted: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CommandKind {
    /// A file with a prompt.
    Command,
    Skill,
    Extension,
}

/// What `/name arguments` stands for.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Expanded {
    /// For the user.
    pub message: Option<String>,
    /// For the model. Without it there is nothing to send.
    pub prompt: Option<String>,
    /// What belongs into the message with the prompt.
    pub terms: Option<Arc<Terms>>,
}

/// The result of moving to another point of the session.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Moved {
    /// The prompt that was there, to edit and send again.
    pub prompt: Option<String>,
    pub restored: Vec<PathBuf>,
    pub skipped: Vec<(PathBuf, String)>,
}

/// When to send a message while the agent works.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum When {
    /// After the tools that run right now.
    Steer,
    /// When the agent would otherwise stop.
    Later,
}

impl Agent {
    pub async fn start(options: Options) -> anyhow::Result<Self> {
        let cwd = paths::real_path(&options.cwd);
        let root = paths::project_root(&cwd);
        let Loaded { settings, warnings, rule_roots, trusted, .. } = options.loaded;
        let mut warnings = warnings;

        let user_base = Base { cwd: cwd.clone(), root: options.home.0.clone() };
        let base = Base { cwd: cwd.clone(), root: root.clone() };
        let mut parse = |rules: &[String], from_user: usize| -> Vec<Rule> {
            let parsed = rules.iter().enumerate().filter_map(|(index, rule)| {
                let base = if index < from_user { &user_base } else { &base };
                Rule::parse(rule, base)
                    .map_err(|error| warnings.push(format!("Permission rule ignored: {error}")))
                    .ok()
            });
            parsed.collect()
        };
        let permissions = &settings.permissions;
        let mut rules = RuleSet {
            allow: parse(&permissions.allow, rule_roots.allow),
            ask: parse(&permissions.ask, rule_roots.ask),
            deny: parse(&permissions.deny, rule_roots.deny),
        };
        rules.allow.extend(parse(&options.allow, 0));
        rules.deny.extend(parse(&options.deny, 0));

        let mut extra_dirs: Vec<PathBuf> = permissions
            .additional_directories
            .iter()
            .map(|dir| paths::resolve(&cwd, dir))
            .chain(options.extra_dirs)
            .collect();
        extra_dirs.dedup();

        let registry = options.registry.unwrap_or_else(|| Arc::new(Registry::new(&settings)));
        let before = options.session.context();
        let is_new = before.messages.is_empty();
        let (model, model_effort) = match (&options.model, &before.model) {
            (Some(query), _) => registry.resolve(query).map_err(anyhow::Error::msg)?,
            (None, Some((provider, id))) => (registry.catalog.get(provider, id), None),
            (None, None) => {
                let query = settings.model.as_deref().unwrap_or(DEFAULT_MODEL);
                registry.resolve(query).map_err(anyhow::Error::msg)?
            }
        };
        let effort = options.effort.or(model_effort).or(before.effort).or(settings.effort);
        let effort = effort.or(model.default_effort).and_then(|effort| model.clamp_effort(effort));
        // A session does not bring back a mode that switches off questions.
        let old_mode = before
            .mode
            .filter(|mode| matches!(mode, Mode::Default | Mode::AcceptEdits | Mode::Plan));
        let mode = options.mode.or(old_mode).or(settings.permission_mode).unwrap_or_default();

        let engine = Engine::new(base, &extra_dirs, rules, mode, trusted);
        let sources = Sources {
            claude: settings.compat.claude != Some(false),
            instructions: !options.no_instructions,
            trusted,
        };
        let resources = Resources::load(&options.home, &cwd, sources);
        warnings.extend(resources.warnings.iter().cloned());
        let logs = open_logs(&options.home, &options.session, &engine);
        engine.add_readable(&docs::folder(&options.home));
        for skill in &resources.skills {
            engine.add_readable(skill.path.parent().unwrap_or(&skill.path));
        }

        let shell = Arc::new(Shell::find(settings.shell.as_deref()));
        let host = Host { cwd: cwd.clone(), frontend: options.frontend.clone() };
        let servers = Servers::new(&settings.mcp_servers, host);
        let search = extensions::Search {
            extra: options.extensions,
            only_extra: options.no_extensions,
            ..extensions::Search::new(&options.home, &root, trusted, &settings)
        };
        let place =
            Place::new(options.home.clone(), cwd.clone(), trusted, options.frontend.clone());
        let (extensions, problems) = Extensions::start(search, place).await;
        warnings.extend(problems);
        let extensions = Arc::new(extensions);
        let mut interceptors = options.interceptors;
        interceptors.push(extensions.clone());
        let limits = &settings.subagents;
        let shared = Arc::new(Shared {
            hooks: Hooks::new(settings.hooks.clone(), (*shell).clone(), cwd.clone()),
            env: Arc::new(settings.env.clone()),
            policy: options.retry_policy.unwrap_or_else(|| RetryPolicy {
                max: settings.max_retries.unwrap_or(RetryPolicy::default().max),
                ..RetryPolicy::default()
            }),
            slots: Arc::new(Semaphore::new(limits.max_concurrent.unwrap_or(6).max(1))),
            subagents: AtomicUsize::new(0),
            max_subagents: limits.max_total.unwrap_or(100),
            project_settings: root.join(PROJECT_DIR).join("settings.local.json"),
            resources: Mutex::new(Arc::new(resources)),
            interceptors,
            extensions,
            extra_tools: options.extra_tools,
            mcp: (!servers.list.is_empty()).then(|| Arc::new(servers)),
            sources,
            home: options.home,
            registry,
            shell,
            settings,
        });

        let mut system = options.system_prompt.unwrap_or_else(|| prompt::SYSTEM.trim().to_owned());
        if let Some(more) = &options.append_system_prompt {
            system.push_str(&format!("\n\n{more}"));
        }
        let wanted = options.tools.or_else(|| shared.settings.tools.clone());
        let inner = Inner::new(Parts {
            shared,
            cwd,
            extra_dirs,
            frontend: options.frontend,
            engine,
            logs,
            session: options.session,
            system,
            max_turns: options.max_turns,
            kind: None,
            name: String::new(),
            parent: Weak::new(),
            wanted_tools: wanted,
            excluded_tools: options.exclude_tools,
            model,
            effort,
        });
        for warning in warnings {
            inner.notice(Level::Warning, warning);
        }
        if let Some(mcp) = &inner.shared.mcp {
            let agent = Arc::downgrade(&inner);
            let on_problem: OnProblem = Arc::new(move |name, problem| {
                if let Some(agent) = agent.upgrade() {
                    let text = format!("The MCP server {name} is not available: {problem}");
                    agent.notice(Level::Warning, text);
                }
            });
            mcp.start(&on_problem);
        }
        let agent = Self { inner };
        let source = if is_new { "startup" } else { "resume" };
        agent.inner.open_session(source, &CancellationToken::new()).await;
        agent.inner.shared.extensions.attach(agent.downgrade());
        tokio::task::spawn_blocking({
            let home = agent.inner.shared.home.clone();
            move || {
                // Without the manual, the agent only knows less about the harness.
                let _ = docs::install(&home);
                clean_up(&home);
            }
        });
        Ok(agent)
    }

    pub fn downgrade(&self) -> WeakAgent {
        WeakAgent { inner: Arc::downgrade(&self.inner) }
    }

    /// Everything that happens from now on.
    pub fn subscribe(&self) -> mpsc::UnboundedReceiver<AgentEvent> {
        let (sender, receiver) = mpsc::unbounded_channel();
        lock(&self.inner.listeners).push(sender);
        receiver
    }

    /// Sends a message. Starts to work if the agent is idle; otherwise the message waits.
    pub fn send(&self, input: impl Into<UserInput>, when: When) {
        let mut input = input.into();
        let mut state = lock(&self.inner.state);
        if state.run.is_none() {
            self.inner.start_run(&mut state, vec![input]);
            return;
        }
        let queue = match when {
            When::Steer => {
                input.origin = Origin::Steer;
                &mut state.steering
            }
            When::Later => {
                input.origin = Origin::FollowUp;
                &mut state.follow_ups
            }
        };
        queue.push_back(input);
        self.inner.emit_queue(&state);
    }

    /// Sends a message and waits until the agent is idle again.
    pub async fn prompt(&self, input: impl Into<UserInput>) -> Outcome {
        self.send(input, When::Later);
        self.wait().await
    }

    /// Waits until the agent is idle. Returns how the last run ended.
    pub async fn wait(&self) -> Outcome {
        let mut last = Outcome::Done;
        loop {
            let run = lock(&self.inner.state).run.as_ref().map(|run| run.outcome.clone());
            let Some(mut run) = run else { return last };
            let outcome = run.wait_for(Option::is_some).await.map(|outcome| outcome.clone());
            last = match outcome {
                Ok(Some(outcome)) => outcome,
                _ => return Outcome::Failed { error: "the run ended unexpectedly".into() },
            };
        }
    }

    pub fn is_running(&self) -> bool {
        lock(&self.inner.state).run.is_some()
    }

    /// Keeps the agent from starting to work until the result is dropped.
    fn occupy(&self) -> Result<Busy, String> {
        let mut state = lock(&self.inner.state);
        if state.run.is_some() {
            return Err("the agent is working".into());
        }
        let cancel = CancellationToken::new();
        let (sender, outcome) = watch::channel(None);
        state.run = Some(RunHandle { cancel: cancel.clone(), outcome });
        Ok(Busy { agent: self.inner.clone(), cancel, outcome: sender })
    }

    /// Stops the current run and the user's own commands. Messages that were waiting come back with
    /// the `run_end` event.
    pub fn abort(&self) {
        let mut state = lock(&self.inner.state);
        std::mem::take(&mut state.user_commands).cancel();
        if let Some(run) = &state.run {
            run.cancel.cancel();
            let waiting = state.take_queue();
            state.unsent.get_or_insert_default().extend(waiting);
        }
    }

    /// Stops the current run, and waits until it has ended.
    pub async fn stop(&self) {
        let ended = self.end_of_run();
        self.abort();
        ended.await;
    }

    /// Waits until the run that is going on now has ended, whatever comes after it.
    pub fn end_of_run(&self) -> impl Future<Output = ()> + use<> {
        let run = lock(&self.inner.state).run.as_ref().map(|run| run.outcome.clone());
        async move {
            if let Some(mut run) = run {
                let _ = run.wait_for(Option::is_some).await;
            }
        }
    }

    /// Takes back all messages that wait, oldest first.
    pub fn take_queue(&self) -> Vec<UserInput> {
        let mut state = lock(&self.inner.state);
        let messages = state.take_queue();
        self.inner.emit_queue(&state);
        messages
    }

    pub fn mode(&self) -> Mode {
        self.inner.engine.mode()
    }

    /// The model learns about it with the next request, if it matters to it.
    pub fn set_mode(&self, mode: Mode) {
        self.inner.set_mode(mode);
    }

    pub fn model(&self) -> Arc<Model> {
        self.inner.model()
    }

    pub fn effort(&self) -> Option<Effort> {
        lock(&self.inner.state).effort
    }

    /// Switches to another model, given as `provider/model:effort` or a part of it.
    pub fn set_model(&self, query: &str) -> Result<Arc<Model>, String> {
        let registry = &self.inner.shared.registry;
        let (model, effort) = registry.resolve(query)?;
        if let Some(missing) = registry.missing(&model.provider) {
            return Err(format!("{} cannot answer. {missing}", model.name));
        }
        {
            let mut state = lock(&self.inner.state);
            let effort = effort.or(state.effort).or(model.default_effort);
            state.effort = effort.and_then(|effort| model.clamp_effort(effort));
            state.model = Some(model.clone());
            state.own_model = None;
        }
        self.inner.model_changed();
        Ok(model)
    }

    pub fn set_effort(&self, effort: Effort) -> Result<Effort, String> {
        let model = self.model();
        let effort = model
            .clamp_effort(effort)
            .ok_or_else(|| format!("{} has no adjustable effort", model.name))?;
        {
            let mut state = lock(&self.inner.state);
            state.effort = Some(effort);
            if let Some((model, own)) = &mut state.own_model {
                *own = model.clamp_effort(effort);
            }
        }
        self.inner.model_changed();
        Ok(effort)
    }

    pub fn status(&self) -> Status {
        let model = self.model();
        let (running, effort) = {
            let state = lock(&self.inner.state);
            (state.run.is_some(), state.effort)
        };
        let context_tokens = self.inner.context_tokens();
        let session = self.session();
        Status {
            session_id: session.id().to_owned(),
            session_name: session.name().map(str::to_owned),
            session_file: session.path().map(Path::to_owned),
            cwd: self.inner.cwd.clone(),
            model: model.full_name(),
            effort,
            mode: self.mode(),
            running,
            context_tokens,
            context_limit: model.context,
            usage: session.total_usage(),
            running_jobs: self.inner.jobs.running(),
        }
    }

    /// The session. Do not hold on to it: the agent waits for it.
    pub fn session(&self) -> MutexGuard<'_, Session> {
        lock(&self.inner.session)
    }

    /// What happened in the session so far, for a front end that begins to show it.
    pub fn history(&self) -> Vec<AgentEvent> {
        self.inner.history()
    }

    pub fn cwd(&self) -> &Path {
        &self.inner.cwd
    }

    pub fn home(&self) -> &Home {
        &self.inner.shared.home
    }

    pub fn settings(&self) -> &Settings {
        &self.inner.shared.settings
    }

    pub fn registry(&self) -> &Registry {
        &self.inner.shared.registry
    }

    pub fn resources(&self) -> Arc<Resources> {
        lock(&self.inner.shared.resources).clone()
    }

    pub fn jobs(&self) -> &Jobs {
        &self.inner.jobs
    }

    /// The MCP servers, if there are any.
    pub fn mcp(&self) -> Option<&Arc<Servers>> {
        self.inner.shared.mcp.as_ref()
    }

    pub fn extensions(&self) -> &Extensions {
        &self.inner.shared.extensions
    }

    pub fn tool_names(&self) -> Vec<String> {
        self.inner.tools().names()
    }

    /// Everything that [`expand`](Self::expand) knows, for menus and completion.
    pub fn commands(&self) -> Vec<CommandInfo> {
        let mut commands = Vec::new();
        for extension in self.extensions().list() {
            commands.extend(extension.manifest().commands.iter().map(|command| CommandInfo {
                name: command.name.clone(),
                description: command.description.clone(),
                hint: command.hint.clone(),
                kind: CommandKind::Extension,
                trusted: true,
            }));
        }
        let resources = self.resources();
        let skills = resources.skills.iter().filter(|skill| !skill.automatic);
        commands.extend(skills.map(|skill| CommandInfo {
            name: skill.name.clone(),
            description: skill.description.clone(),
            hint: skill.hint.clone(),
            kind: CommandKind::Skill,
            trusted: skill.origin.trusted,
        }));
        commands.extend(resources.commands.iter().map(|command| CommandInfo {
            name: command.name.clone(),
            description: command.description.clone(),
            hint: command.hint.clone(),
            kind: CommandKind::Command,
            trusted: command.origin.trusted,
        }));
        // The first one with a name is the one that runs.
        let mut names = HashSet::new();
        commands.retain(|command| names.insert(command.name.clone()));
        commands
    }

    /// What `/name` stands for. A skill also has the name `/skill:name`, which is always free.
    pub fn command(&self, name: &str) -> Option<CommandInfo> {
        let commands = self.commands();
        if let Some(command) = commands.into_iter().find(|command| command.name == name) {
            return Some(command);
        }
        let resources = self.resources();
        let skill = resources.skill(name.strip_prefix("skill:")?)?;
        Some(CommandInfo {
            name: name.to_owned(),
            description: skill.description.clone(),
            hint: skill.hint.clone(),
            kind: CommandKind::Skill,
            trusted: skill.origin.trusted,
        })
    }

    /// Whether `/name arguments` runs something: an extension, or commands in a file. That can take
    /// a while, and it can ask the user something.
    pub fn runs_something(&self, text: &str) -> bool {
        let Some((name, _)) = slash_command(text) else { return false };
        self.extensions().list().iter().any(|extension| extension.has_command(name))
            || self.resources().runs_commands(name)
    }

    /// Turns `/name arguments` into what it stands for, which can mean to run something. `None` if
    /// there is nothing with that name.
    pub async fn expand(&self, text: &str) -> Option<Result<Expanded, String>> {
        let (name, arguments) = slash_command(text)?;
        if let Some(result) = self.extensions().run_command(name, arguments).await {
            return Some(result);
        }
        let facts = resources::Facts {
            project: paths::project_root(&self.inner.cwd),
            session: self.session().id().to_owned(),
            effort: self.effort(),
        };
        match self.resources().draft(name, arguments, &facts)? {
            Ok(draft) => Some(self.complete(draft).await),
            Err(error) => Some(Err(error)),
        }
    }

    /// Runs the commands in a draft, and puts what they print into their places.
    async fn complete(&self, draft: Draft) -> Result<Expanded, String> {
        let Draft { parts, terms, shell, caveat } = draft;
        let inner = &self.inner;
        let (rules, problems) = inner.engine.read_rules(&terms.allow, &terms.deny);
        let problems = problems.iter().map(|problem| format!("In {}: {problem}.", terms.from));
        // The provider does that itself, and the conversation says from its beginning whether it may.
        let searches = rules.deny.iter().any(|rule| rule.covers(WEB_SEARCH)) && inner.may_search();
        let searches =
            searches.then(|| format!("{} cannot switch off the model's web search.", terms.from));
        for text in caveat.into_iter().chain(problems).chain(searches) {
            inner.notice_once(Level::Warning, text);
        }
        let commands = parts.iter().filter_map(|part| match part {
            Part::Command(command) => Some(command.clone()),
            Part::Text(_) => None,
        });
        let commands: Vec<String> = commands.collect();
        let mut printed = Vec::new();
        if !commands.is_empty() {
            let refuse = |why: String| format!("{} was not sent, because {why}", terms.from);
            let own = &inner.shared.shell;
            match shell.as_deref() {
                Some(wanted @ ("bash" | "powershell")) if own.is_posix() != (wanted == "bash") => {
                    let own = own.name();
                    return Err(refuse(format!("its commands are for {wanted}, not for {own}")));
                }
                _ => {}
            }
            // They get to end in an orderly way, also if nobody waits for the result any more.
            let cancel = lock(&inner.state).user_commands.child_token();
            let _stop = cancel.clone().drop_guard();
            let inner = inner.clone();
            let work = async move { inner.run_for_prompt(&commands, &rules, &cancel).await };
            printed = match tokio::spawn(work).await {
                Ok(printed) => printed.map_err(refuse)?,
                Err(_) => return Err(refuse("of an internal error".into())),
            };
        }
        let mut printed = printed.into_iter();
        let prompt = parts.into_iter().map(|part| match part {
            Part::Text(text) => text,
            Part::Command(_) => printed.next().unwrap_or_default(),
        });
        let prompt = Some(prompt.collect());
        Ok(Expanded { message: None, prompt, terms: Some(Arc::new(terms)) })
    }

    /// Tells the model something with the next request, without starting to work.
    pub fn add_context(&self, text: impl Into<String>) {
        lock(&self.inner.state).more_context.push(text.into());
    }

    /// Shows something to the user.
    pub fn notice(&self, level: Level, text: impl Into<String>) {
        self.inner.notice(level, text);
    }

    /// Shows something for a while, in the name of `source`.
    pub fn show_status(&self, source: &str, text: Option<String>) {
        self.inner.emit(AgentEvent::Status { source: source.to_owned(), text });
    }

    /// Keeps data in the session. When the user goes back in the conversation, so does the data.
    pub fn save(&self, name: &str, data: Value) {
        self.inner.record(EntryKind::Custom { name: name.to_owned(), data });
    }

    /// The data that was saved last on the current branch.
    pub fn saved(&self, name: &str) -> Option<Value> {
        let session = self.session();
        session.current_path().iter().rev().find_map(|entry| match &entry.kind {
            EntryKind::Custom { name: other, data } if other == name => Some(data.clone()),
            _ => None,
        })
    }

    /// Adds a rule for the rest of the session.
    pub fn allow(&self, rule: &str) -> Result<(), String> {
        self.inner.engine.allow(rule)
    }

    /// The rules that apply now.
    pub fn rules(&self) -> crate::permissions::RuleSet {
        self.inner.engine.rules()
    }

    /// What the last run ended with. This is empty if its last reply was refused, broken or empty.
    pub fn answer(&self) -> String {
        self.inner.last_answer()
    }

    /// The last answer that has any text.
    pub fn last_answer(&self) -> Option<String> {
        let session = self.session();
        let messages: Vec<&Message> = session
            .current_path()
            .into_iter()
            .filter_map(|entry| match &entry.kind {
                EntryKind::Message { message: Message::Assistant(reply) }
                    if reply.text().trim().is_empty() =>
                {
                    None
                }
                EntryKind::Message { message } => Some(message),
                _ => None,
            })
            .collect();
        let answer = types::last_answer(messages);
        Some(answer.trim().to_owned()).filter(|text| !text.is_empty())
    }

    /// Names the session.
    pub fn rename(&self, name: &str) {
        self.inner.rename(name);
    }

    /// Summarizes the conversation and goes on with the summary. If nobody waits for that any more,
    /// it stops.
    pub async fn compact(&self, instructions: Option<&str>) -> Result<(), String> {
        let cancel = CancellationToken::new();
        let (sender, outcome) = watch::channel(None);
        {
            let mut state = lock(&self.inner.state);
            if state.run.is_some() {
                return Err("the agent is working".into());
            }
            state.run = Some(RunHandle { cancel: cancel.clone(), outcome });
        }
        let guard = cancel.clone().drop_guard();
        let (inner, instructions) = (self.inner.clone(), instructions.map(str::to_owned));
        // A task of its own comes to its end in any case, so that the agent is free again.
        let work = tokio::spawn(async move {
            inner.emit(AgentEvent::RunStart);
            let summary = inner.compact("manual", instructions.as_deref(), &cancel);
            let summary = AssertUnwindSafe(summary).catch_unwind().await;
            let outcome = if cancel.is_cancelled() { Outcome::Aborted } else { Outcome::Done };
            if let Some(next) = inner.finish(&outcome, &sender) {
                // A message arrived in the meantime.
                inner.start_run(&mut lock(&inner.state), next);
                sender.send_replace(Some(outcome));
            }
            summary.unwrap_or_else(|_| Err("internal error; nothing was summarized".into()))
        });
        let result = work.await.unwrap_or_else(|error| Err(error.to_string()));
        guard.disarm();
        result
    }

    /// Runs a command for the user. The model sees it with the next message, unless it is private.
    pub async fn shell(&self, command: &str, private: bool) -> crate::tools::ToolOutput {
        let bash = crate::tools::bash::Bash::new(&self.inner.shared.shell);
        let id = format!("shell_{}", random_id(6));
        let cancel = lock(&self.inner.state).user_commands.child_token();
        let cx = self.inner.tool_context(&id, &cancel);
        self.inner.emit(AgentEvent::ToolStart {
            id: id.clone(),
            name: "shell".into(),
            title: command.to_owned(),
            input: json!({"command": command}),
        });
        let output = bash.run(json!({"command": command, "timeout": 86_400}), &cx).await;
        let result = calls::result(&id, "shell", output.clone());
        if !private {
            let mut state = lock(&self.inner.state);
            state.outputs.push(history::shell_message(command, &result.text()));
            if state.run.is_none() {
                self.inner.add_outputs(&mut state);
            }
        }
        self.inner.emit(AgentEvent::ToolEnd { id, result });
        output
    }

    /// Goes to another entry of the session. If a person wrote it, the conversation continues from
    /// just before it. With `files`, the agent's changes to files are undone or redone to match.
    pub fn move_to(&self, entry: &str, files: bool) -> anyhow::Result<Moved> {
        let _busy = self.occupy().map_err(anyhow::Error::msg)?;
        let mut moved = Moved::default();
        let mut copies = Vec::new();
        {
            let mut session = self.session();
            let target = session.entry(entry).context("there is no such entry")?;
            let leaf = if is_prompt(&target.kind) {
                if let EntryKind::Message { message } = &target.kind {
                    moved.prompt = Some(message.text());
                }
                target.parent_id.clone()
            } else {
                Some(target.id.clone())
            };
            if files {
                let old = session.current_path();
                let new = session.path_to(leaf.as_deref());
                let shared = old.iter().zip(&new).take_while(|(a, b)| a.id == b.id).count();
                let mut undo = changes(old[shared..].iter().copied());
                undo.reverse();
                let redo = changes(new[shared..].iter().copied());
                let result = self.inner.files.switch(&undo, &redo, &changes(session.entries()));
                moved.restored = result.restored;
                moved.skipped = result.skipped;
                copies = result.copies;
            }
            session.checkout(leaf.as_deref())?;
            session.close_open_calls();
        }
        self.inner.report_saving();
        self.inner.new_context_state();
        // What there was to say was about the place that the conversation was at.
        lock(&self.inner.state).notes.clear();
        self.inner.emit(AgentEvent::Moved {
            restored: moved.restored.clone(),
            skipped: moved.skipped.clone(),
        });
        self.inner.tell_copies(&copies);
        Ok(moved)
    }

    /// Undoes the changes to files since an entry, and keeps the conversation.
    pub fn restore_files(&self, entry: &str) -> anyhow::Result<Moved> {
        let _busy = self.occupy().map_err(anyhow::Error::msg)?;
        let (undo, all) = {
            let session = self.session();
            let path = session.current_path();
            let at = path.iter().position(|other| other.id == entry);
            let at = at.context("that entry is on another branch")?;
            let mut undo = changes(path[at..].iter().copied());
            undo.reverse();
            (undo, changes(session.entries()))
        };
        let result = self.inner.files.switch(&undo, &[], &all);
        let is_undone = |change: &&Change| !result.skipped.iter().any(|(at, _)| *at == change.path);
        self.inner.record_all(undo.iter().filter(is_undone).map(|change| EntryKind::FileChange {
            path: change.path.clone(),
            before: change.after.clone(),
            after: change.before.clone(),
            cause: Cause::Undo,
        }));
        self.inner.tell_copies(&result.copies);
        if !result.restored.is_empty() {
            let names: Vec<String> =
                result.restored.iter().map(|path| paths::display(path, &self.inner.cwd)).collect();
            lock(&self.inner.state).notes.push(format!(
                "The user undid your changes to these files, so they are as they were before: {}",
                names.join(", ")
            ));
        }
        Ok(Moved { prompt: None, restored: result.restored, skipped: result.skipped })
    }

    /// Starts an empty session in the same folder.
    pub async fn new_session(&self) -> anyhow::Result<()> {
        let session = Session::create(self.session_dir().as_deref(), self.cwd(), None);
        self.replace_session(session, "clear").await
    }

    /// Goes on with a copy of the conversation up to an entry, or of all of it. If a person wrote
    /// that entry, the copy ends just before it.
    pub async fn fork(&self, entry: Option<&str>) -> anyhow::Result<()> {
        if self.is_running() {
            bail!("the agent is working");
        }
        let dir = self.session_dir();
        let fork = {
            let session = self.session();
            let at = match entry {
                Some(id) => {
                    let entry = session.entry(id).context("there is no such entry")?;
                    if is_prompt(&entry.kind) { entry.parent_id.clone() } else { Some(id.into()) }
                }
                None => session.leaf().map(str::to_owned),
            };
            session.fork(dir.as_deref(), at.as_deref())
        };
        self.replace_session(fork, "fork").await
    }

    fn session_dir(&self) -> Option<PathBuf> {
        let saved = self.session().path().is_some();
        saved.then(|| self.home().sessions_for(self.cwd()))
    }

    /// Replaces the conversation with another session of the same folder.
    pub async fn switch_session(&self, session: Session) -> anyhow::Result<()> {
        self.replace_session(session, "resume").await
    }

    /// `source` is what hooks get to know about it.
    async fn replace_session(&self, session: Session, source: &'static str) -> anyhow::Result<()> {
        let busy = self.occupy().map_err(anyhow::Error::msg)?;
        if paths::real_path(&session.header.cwd) != self.inner.cwd {
            bail!("that session belongs to {}", session.header.cwd.display());
        }
        // This goes through even if nobody waits for it any more. Otherwise somebody could see one
        // conversation and go on with the other.
        let work = async move { busy.agent.replace_session(session, source, &busy.cancel).await };
        tokio::spawn(work).await?;
        Ok(())
    }

    /// Looks for instructions, skills, commands, agent types and extensions again. Problems arrive
    /// as notices.
    pub async fn reload(&self) -> Result<(), String> {
        let busy = self.occupy()?;
        let agent = self.clone();
        let work = async move {
            agent.read_again().await;
            drop(busy);
        };
        tokio::spawn(work).await.map_err(|error| error.to_string())
    }

    async fn read_again(&self) {
        let shared = &self.inner.shared;
        let resources = Resources::load(&shared.home, &self.inner.cwd, shared.sources);
        for skill in &resources.skills {
            self.inner.engine.add_readable(skill.path.parent().unwrap_or(&skill.path));
        }
        let mut warnings = resources.warnings.clone();
        *lock(&shared.resources) = Arc::new(resources);
        warnings.extend(shared.extensions.reload().await);
        for warning in warnings {
            self.notice(Level::Warning, warning);
        }
        // They come back from their sessions when they are needed, with the new tools.
        lock(&self.inner.children).clear();
        self.extensions_changed();
    }

    /// Takes in what the extensions offer now.
    pub(crate) fn extensions_changed(&self) {
        self.inner.build_tools();
        self.inner.report_missing_tools();
        self.inner.emit(AgentEvent::CommandsChanged);
    }

    /// Stops everything. Call this before the program ends.
    pub async fn close(&self) {
        self.abort();
        let _ = tokio::time::timeout(Duration::from_secs(5), self.wait()).await;
        self.inner.end_session("other", &CancellationToken::new()).await;
        let mcp = async {
            if let Some(mcp) = self.mcp() {
                mcp.close().await;
            }
        };
        tokio::join!(mcp, self.extensions().close());
    }
}

/// How rules and lists of tools call the web search of the provider.
const WEB_SEARCH: &str = "web_search";

/// The tool that an entry in a list of tools is about. `Bash(git push:*)` is about all of `bash`.
fn tool_name(entry: &str) -> String {
    canonical_tool(entry.split('(').next().unwrap_or(entry).trim())
}

/// Splits `/name arguments`.
fn slash_command(text: &str) -> Option<(&str, &str)> {
    let line = text.trim().strip_prefix('/')?;
    let (name, arguments) = line.split_once(char::is_whitespace).unwrap_or((line, ""));
    Some((name, arguments.trim()))
}

/// The file changes among some entries, in order.
fn changes<'a>(entries: impl IntoIterator<Item = &'a Entry>) -> Vec<Change> {
    let changes = entries.into_iter().filter_map(|entry| match &entry.kind {
        EntryKind::FileChange { path, before, after, cause } => Some(Change {
            path: path.clone(),
            before: before.clone(),
            after: after.clone(),
            cause: *cause,
        }),
        _ => None,
    });
    changes.collect()
}

/// What the model saw of files, with their hashes, oldest first.
fn seen_files<'a>(entries: impl IntoIterator<Item = &'a Entry>) -> Vec<(PathBuf, String)> {
    let results = entries.into_iter().flat_map(|entry| match &entry.kind {
        EntryKind::Message { message: Message::ToolResults { results } } => results.as_slice(),
        _ => &[],
    });
    let seen = results.filter_map(|result| {
        let seen = &result.details.as_ref()?["seen"];
        Some((seen["path"].as_str()?.into(), seen["sha256"].as_str()?.to_owned()))
    });
    seen.collect()
}

/// The folder for the long output of a session. The agent may read what is there, and also what the
/// session refers to if it is a copy of another one.
fn open_logs(home: &Home, session: &Session, engine: &Engine) -> PathBuf {
    let folder = |id: &str| home.join("logs").join(short_id(id));
    if let Some(original) = &session.header.parent {
        engine.add_readable(&folder(original));
    }
    let own = folder(session.id());
    engine.add_readable(&own);
    own
}

/// Deletes logs and old file versions that are no longer useful.
fn clean_up(home: &Home) {
    const DAY: Duration = Duration::from_secs(24 * 60 * 60);
    checkpoints::prune(&home.join("logs"), 14 * DAY);
    checkpoints::prune(&home.join("checkpoints"), 60 * DAY);
}

/// What an agent is made of.
struct Parts {
    shared: Arc<Shared>,
    cwd: PathBuf,
    extra_dirs: Vec<PathBuf>,
    frontend: Arc<dyn Frontend>,
    engine: Engine,
    logs: PathBuf,
    session: Session,
    system: String,
    max_turns: Option<u32>,
    kind: Option<AgentKind>,
    name: String,
    parent: Weak<Inner>,
    wanted_tools: Option<Vec<String>>,
    excluded_tools: Vec<String>,
    model: Arc<Model>,
    effort: Option<Effort>,
}

impl State {
    fn take_queue(&mut self) -> Vec<UserInput> {
        self.steering.drain(..).chain(self.follow_ups.drain(..)).collect()
    }

    /// What goes back to the user at the end of a run. After a stop, that is what waited then.
    fn take_unsent(&mut self, outcome: &Outcome) -> Vec<UserInput> {
        let mut unsent = self.unsent.take();
        let is_stopped = unsent.is_some() && *outcome == Outcome::Aborted;
        if *outcome != Outcome::Done && !is_stopped {
            unsent.get_or_insert_default().extend(self.take_queue());
        }
        unsent.unwrap_or_default()
    }
}

impl Inner {
    fn new(parts: Parts) -> Arc<Self> {
        let store = parts.session.path().map(|_| parts.shared.home.join("checkpoints"));
        let inner = Arc::new_cyclic(|weak: &Weak<Self>| {
            let agent = weak.clone();
            let jobs = Jobs::new(Box::new(move |job| {
                if let Some(agent) = agent.upgrade() {
                    agent.job_changed(job);
                }
            }));
            Self {
                files: Arc::new(Files::new(store)),
                jobs: Arc::new(jobs),
                state: Mutex::new(State {
                    model: Some(parts.model),
                    effort: parts.effort,
                    ..State::default()
                }),
                session: Mutex::new(parts.session),
                save_failed: AtomicBool::new(false),
                listeners: Mutex::default(),
                children: Mutex::default(),
                next_child: AtomicUsize::new(1),
                shared: parts.shared,
                cwd: parts.cwd,
                extra_dirs: parts.extra_dirs,
                frontend: parts.frontend,
                engine: parts.engine,
                wanted_tools: parts.wanted_tools,
                excluded_tools: parts.excluded_tools,
                tools: Mutex::default(),
                logs: Mutex::new(parts.logs),
                system: parts.system,
                max_turns: parts.max_turns,
                kind: parts.kind,
                name: parts.name,
                parent: parts.parent,
            }
        });
        inner.build_tools();
        inner
    }

    fn tools(&self) -> Arc<ToolBox> {
        lock(&self.tools).clone()
    }

    /// Puts the tools together that this agent offers to the model.
    fn build_tools(self: &Arc<Self>) {
        let shared = &self.shared;
        let mut tools = ToolBox::builtin(&shared.shell);
        if self.kind.is_none() {
            let agent = Arc::downgrade(self);
            if shared.max_subagents > 0 {
                tools.add(Arc::new(tools::AgentTool::new(agent.clone())));
            }
            if self.frontend.can_ask() {
                tools.add(Arc::new(tools::AskUser::new(agent.clone())));
                tools.add(Arc::new(tools::ExitPlan::new(agent)));
            }
        }
        for tool in &shared.extra_tools {
            tools.add(tool.clone());
        }
        shared.extensions.add_tools(&mut tools);

        let names = |names: &[String]| -> Vec<String> {
            names.iter().map(|name| tool_name(name)).collect()
        };
        let wanted = self.wanted_tools.as_ref().map(|wanted| names(wanted));
        let excluded = names(&self.excluded_tools);
        let has = |name: &str| {
            wanted.as_ref().is_none_or(|wanted| wanted.iter().any(|other| other == name))
        };
        if let Some(mcp) = &shared.mcp {
            // `mcp__github` offers only the tools of that server.
            let named = wanted.iter().flatten().filter(|name| name.starts_with("mcp__"));
            let named: Vec<String> = named.cloned().collect();
            let all = named.is_empty() || has("mcp") || has("default");
            let without = excluded.iter().filter(|name| name.starts_with("mcp__"));
            let without = without.cloned().collect();
            tools.add(Arc::new(McpTool::new(mcp.clone(), (!all).then_some(named), without)));
        }
        if !has("default") {
            tools.retain(|name| {
                let named = name == "mcp"
                    && wanted.iter().flatten().any(|other| other.starts_with("mcp__"));
                named || has(name) || (has("minimal") && MINIMAL_TOOLS.contains(&name))
            });
        }
        tools.retain(|name| {
            let is_left_out =
                |excluded: &String| excluded == name || (name == "mcp" && excluded == "mcp__*");
            !excluded.iter().any(is_left_out)
        });
        *lock(&self.tools) = Arc::new(tools);
    }

    /// Whether the model may search the web. The provider does that, so there is no call that
    /// could be checked or asked about.
    fn may_search(&self) -> bool {
        let names = |names: &[String]| names.iter().any(|name| tool_name(name) == WEB_SEARCH);
        self.shared.settings.web_search != Some(false)
            && (self.tools().get("web_fetch").is_some()
                || self.wanted_tools.as_ref().is_some_and(|wanted| names(wanted)))
            && !names(&self.excluded_tools)
            && !self.engine.is_off(WEB_SEARCH)
    }

    fn emit(&self, event: AgentEvent) {
        // The events of a subagent come from its parent, marked as such.
        if self.kind.is_none() {
            for interceptor in &self.shared.interceptors {
                interceptor.observe(&event);
            }
        }
        lock(&self.listeners).retain(|listener| listener.send(event.clone()).is_ok());
    }

    fn emit_queue(&self, state: &State) {
        self.emit(AgentEvent::Queue {
            steering: state.steering.iter().cloned().collect(),
            follow_ups: state.follow_ups.iter().cloned().collect(),
        });
    }

    fn notice(&self, level: Level, text: impl Into<String>) {
        self.emit(AgentEvent::Notice { level, text: text.into() });
    }

    /// Says something that is not worth repeating.
    fn notice_once(&self, level: Level, text: String) {
        if lock(&self.state).told.insert(text.clone()) {
            self.notice(level, text);
        }
    }

    fn model(&self) -> Arc<Model> {
        lock(&self.state).model.clone().expect("set when the agent is created")
    }

    fn model_changed(&self) {
        let (model, effort) = (self.model().full_name(), lock(&self.state).effort);
        self.emit(AgentEvent::ModelChanged { model, effort });
    }

    fn set_mode(&self, mode: Mode) {
        if self.engine.mode() != mode {
            self.engine.set_mode(mode);
            self.emit(AgentEvent::ModeChanged { mode });
        }
    }

    /// Adds an entry to the session and returns its id.
    fn record(&self, kind: EntryKind) -> String {
        let id = lock(&self.session).append(kind);
        self.report_saving();
        id
    }

    /// Adds entries that only make sense together.
    fn record_all(&self, kinds: impl IntoIterator<Item = EntryKind>) {
        lock(&self.session).append_all(kinds);
        self.report_saving();
    }

    fn record_message(&self, message: Message) -> String {
        self.record(EntryKind::Message { message })
    }

    /// A full disk must not end the conversation, so the user only hears that saving fails, and
    /// later that it works again.
    fn report_saving(&self) {
        let problem = lock(&self.session).problem().map(str::to_owned);
        let was_known = self.save_failed.swap(problem.is_some(), Ordering::Relaxed);
        match problem {
            Some(problem) if !was_known => self.notice(
                Level::Error,
                format!("The session cannot be saved: {problem}. The next step tries it again."),
            ),
            None if was_known => {
                self.notice(Level::Info, "The session is saved again, and nothing is missing.");
            }
            _ => {}
        }
    }

    /// Adds what the user's own commands printed to the conversation, once that has begun.
    fn add_outputs(&self, state: &mut State) {
        if state.outputs.is_empty() || lock(&self.session).context().prefix.is_none() {
            return;
        }
        let messages = state.outputs.drain(..).map(|output| EntryKind::Message {
            message: Message::User { content: output.content, origin: output.origin },
        });
        self.record_all(messages);
    }

    /// Forgets what only made sense in the previous context.
    fn new_context_state(&self) {
        let mut state = lock(&self.state);
        state.visited.clear();
        state.scoped.clear();
    }

    /// Goes on with another session. `cancel` only makes the hooks shorter.
    async fn replace_session(
        self: &Arc<Self>,
        session: Session,
        source: &str,
        cancel: &CancellationToken,
    ) {
        self.end_session(if source == "clear" { "clear" } else { "resume" }, cancel).await;
        *lock(&self.logs) = open_logs(&self.shared.home, &session, &self.engine);
        let context = session.context();
        *lock(&self.session) = session;
        {
            let mut state = lock(&self.state);
            if let Some((provider, id)) = &context.model {
                let model = self.shared.registry.catalog.get(provider, id);
                let effort = context.effort.or(state.effort).or(model.default_effort);
                state.effort = effort.and_then(|effort| model.clamp_effort(effort));
                state.model = Some(model);
            }
            state.outputs.clear();
            state.notes.clear();
            state.more_context.clear();
            state.is_urgent = false;
            state.ended_jobs.clear();
        }
        self.open_session(source, cancel).await;
        self.emit(AgentEvent::Moved { restored: Vec::new(), skipped: Vec::new() });
        self.model_changed();
    }

    /// Prepares a session that was just created or opened.
    async fn open_session(self: &Arc<Self>, source: &str, cancel: &CancellationToken) {
        let damaged = {
            let mut session = lock(&self.session);
            session.close_open_calls();
            self.files.start_over(seen_files(session.current_path()));
            self.files.track(&changes(session.current_path()));
            let agents = session.entries().iter();
            let agents =
                agents.filter(|entry| matches!(entry.kind, EntryKind::Agent { .. })).count();
            self.next_child.store(agents + 1, Ordering::Relaxed);
            session.damaged_lines
        };
        self.report_saving();
        if damaged > 0 {
            self.notice(
                Level::Warning,
                format!("{damaged} lines of the session file could not be read and were skipped."),
            );
        }
        self.new_context_state();
        if self.kind.is_none() {
            self.report_missing_tools();
            lock(&self.state).start_context.clear();
            tokio::select! {
                () = self.session_started(source) => {}
                () = cancel.cancelled() => {}
            }
        }
    }

    /// Tells `SessionStart` hooks how a context begins, and keeps what they have to say about it.
    async fn session_started(self: &Arc<Self>, source: &str) {
        let title = lock(&self.session).name().map(str::to_owned);
        let mut payload = Map::from_iter([("source".to_owned(), source.into())]);
        payload.extend(title.map(|title| ("session_title".to_owned(), title.into())));
        let outcome = self.hook(Event::SessionStart, source, payload).await;
        self.set_title(outcome.title);
        lock(&self.state).start_context = outcome.context;
    }

    fn rename(&self, name: &str) {
        self.record(EntryKind::Name { name: name.to_owned() });
        self.emit(AgentEvent::Renamed { name: name.to_owned() });
    }

    /// Takes a name for the session from a hook.
    fn set_title(&self, title: Option<String>) {
        let Some(title) = title.map(|title| first_line(&title, 100)) else { return };
        let is_new = lock(&self.session).name() != Some(&title);
        if is_new && !title.is_empty() {
            self.rename(&title);
        }
    }

    /// A conversation keeps the tools that it began with, because changing them would invalidate
    /// the model's earlier thinking and the prompt cache.
    fn report_missing_tools(&self) {
        let Some(prefix) = lock(&self.session).context().prefix else { return };
        let known = |name: &String| prefix.tools.iter().any(|tool| tool.name == *name);
        let missing: Vec<String> =
            self.tools().names().into_iter().filter(|name| !known(name)).collect();
        if !missing.is_empty() {
            let text = format!(
                "This conversation began without these tools: {}. They come in after a compaction or in a new session.",
                missing.join(", ")
            );
            self.notice(Level::Info, text);
        }
    }

    async fn end_session(self: &Arc<Self>, reason: &str, cancel: &CancellationToken) {
        self.jobs.stop_all().await;
        lock(&self.children).clear();
        let payload = Map::from_iter([("reason".to_owned(), reason.into())]);
        tokio::select! {
            _ = self.hook(Event::SessionEnd, reason, payload) => {}
            () = cancel.cancelled() => {}
        }
        // The last chance for what could not be saved before.
        lock(&self.session).save();
        self.report_saving();
    }

    /// The agent that the user talks to.
    fn main(self: &Arc<Self>) -> Arc<Self> {
        let mut agent = self.clone();
        while let Some(parent) = agent.parent.upgrade() {
            agent = parent;
        }
        agent
    }

    /// Runs the hooks for an event that is not about a tool call.
    async fn hook(
        self: &Arc<Self>,
        event: Event,
        subject: &str,
        payload: Map<String, Value>,
    ) -> hooks::Outcome {
        self.run_hooks(event, subject, payload, &|_| false).await
    }

    /// Runs the hooks for an event and shows what they have to say to the user. `is_meant` tells
    /// whether a permission rule is about the event.
    async fn run_hooks(
        self: &Arc<Self>,
        event: Event,
        subject: &str,
        mut payload: Map<String, Value>,
        is_meant: &(dyn Fn(&str) -> bool + Send + Sync),
    ) -> hooks::Outcome {
        if !self.shared.hooks.has(event) {
            return hooks::Outcome::default();
        }
        {
            // Scripts know the main session, whichever agent works for it.
            let main = self.main();
            let session = lock(&main.session);
            payload.insert("session_id".into(), session.id().into());
            payload.insert("transcript_path".into(), json!(session.path()));
        }
        if let Some(kind) = &self.kind {
            payload.insert("agent_id".into(), self.name.clone().into());
            payload.insert("agent_type".into(), claude_agent(&kind.name).into());
        }
        payload.insert("permission_mode".into(), self.engine.mode().as_str().into());
        payload.insert("model".into(), self.model().id.clone().into());
        let effort = lock(&self.state).effort;
        payload.extend(effort.map(|level| ("effort".to_owned(), json!({"level": level}))));
        let occasion = Occasion { event, subject, payload, is_meant, later: self.hear_later() };
        // These come after the work of the agent, so they can be about its files.
        let formats = matches!(
            event,
            Event::PostToolUse | Event::PostToolUseFailure | Event::Stop | Event::SubagentStop
        );
        let watch = formats.then(|| self.files.watch());
        let mut outcome = self.shared.hooks.run(occasion).await;
        drop(watch);
        self.record_changes();
        for message in outcome.messages.drain(..) {
            self.notice(Level::Warning, message);
        }
        outcome
    }

    /// Says where to find versions that a rewind has replaced and that could be the user's.
    fn tell_copies(&self, copies: &[(PathBuf, PathBuf)]) {
        for (path, copy) in copies {
            let path = paths::display(path, &self.cwd);
            let text = format!(
                "{path} had also changed while a command or a hook was running. If that was you, your version is in {}.",
                paths::tilde(copy)
            );
            self.notice(Level::Warning, text);
        }
    }

    /// Takes in what hooks have to say that ran beside the agent.
    fn hear_later(self: &Arc<Self>) -> hooks::Later {
        let agent = Arc::downgrade(self);
        let session = lock(&self.session).id().to_owned();
        Arc::new(move |outcome| {
            let Some(agent) = agent.upgrade() else { return };
            if lock(&agent.session).id() != session {
                return;
            }
            for message in outcome.messages {
                agent.notice(Level::Warning, message);
            }
            if let Some(reason) = &outcome.block {
                let shown = first_line(reason, 300);
                agent.notice(Level::Info, format!("A hook has news for the agent: {shown}"));
            }
            let mut state = lock(&agent.state);
            state.more_context.extend(outcome.context);
            if let Some(reason) = outcome.block {
                state.more_context.push(reason);
                state.is_urgent = true;
                if state.run.is_none() && agent.kind.is_none() && agent.frontend.wakes_up() {
                    agent.start_run(&mut state, Vec::new());
                }
            }
        })
    }

    /// Tells `Notification` hooks that the user is needed.
    fn notify(self: &Arc<Self>, kind: &'static str, message: String) {
        if self.shared.hooks.has(Event::Notification) {
            let inner = self.clone();
            tokio::spawn(async move {
                let payload = Map::from_iter([
                    ("notification_type".to_owned(), kind.into()),
                    ("message".to_owned(), message.into()),
                ]);
                inner.hook(Event::Notification, kind, payload).await;
            });
        }
    }

    fn job_changed(self: &Arc<Self>, job: &Arc<Job>) {
        let running = job.is_running();
        self.emit(AgentEvent::Job {
            id: job.id.clone(),
            title: job.title.clone(),
            running,
            text: job.describe(),
        });
        // Whoever stopped a job knows about its end.
        if running || job.cancel.is_cancelled() {
            return;
        }
        let mut state = lock(&self.state);
        state.ended_jobs.push(job.clone());
        if state.run.is_none() && self.kind.is_none() && self.frontend.wakes_up() {
            self.start_run(&mut state, Vec::new());
        }
    }

    fn tool_context(self: &Arc<Self>, call_id: &str, cancel: &CancellationToken) -> ToolContext {
        let (hidden, progress) = (self.clone(), self.clone());
        let id = call_id.to_owned();
        ToolContext {
            call_id: call_id.to_owned(),
            cwd: self.cwd.clone(),
            shell: self.shared.shell.clone(),
            env: self.shared.env.clone(),
            logs: lock(&self.logs).clone(),
            images: self.model().images,
            files: self.files.clone(),
            hidden: Arc::new(move |path, root| hidden.engine.hides(path, root)),
            jobs: self.jobs.clone(),
            cancel: cancel.clone(),
            progress: Arc::new(move |text| {
                progress.emit(AgentEvent::ToolProgress { id: id.clone(), text });
            }),
        }
    }
}

impl Shared {
    /// Counts a new subagent. Fails at the limit.
    fn count_subagent(&self) -> Result<(), String> {
        if self.subagents.fetch_add(1, Ordering::Relaxed) >= self.max_subagents {
            return Err(format!(
                "This session has already started {} subagents, which is the limit. Do the work yourself.",
                self.max_subagents
            ));
        }
        Ok(())
    }

    fn save_rule(&self, rule: &str) -> anyhow::Result<()> {
        config::add_allow_rule(&self.project_settings, rule)
    }
}
