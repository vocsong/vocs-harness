//! An agent in empty folders, with the mock API and a scripted person.

use std::{
    collections::VecDeque,
    path::PathBuf,
    sync::{Arc, Mutex},
    time::Duration,
};

use async_trait::async_trait;
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::sync::mpsc::UnboundedReceiver;
use vocs_harness::{
    agent::{
        Agent, AgentEvent, Approval, ApprovalRequest, Frontend, Options, PlanReview, Question,
    },
    config,
    paths::Home,
    permissions::Mode,
    provider::RetryPolicy,
    session::Session,
    types::Message,
};

use super::{MockApi, Reply, call};

/// Someone at the keyboard who has made up their mind in advance.
#[derive(Default)]
pub struct Person {
    pub approvals: Mutex<VecDeque<Approval>>,
    pub answers: Mutex<VecDeque<String>>,
    pub plans: Mutex<VecDeque<PlanReview>>,
    pub asked: Mutex<Vec<ApprovalRequest>>,
    pub questions: Mutex<Vec<Question>>,
}

impl Person {
    pub fn will_say(approvals: impl IntoIterator<Item = Approval>) -> Arc<Self> {
        Arc::new(Self { approvals: Mutex::new(approvals.into_iter().collect()), ..Self::default() })
    }

    pub fn asked(&self) -> Vec<String> {
        self.asked.lock().unwrap().iter().map(|request| request.title.clone()).collect()
    }
}

#[async_trait]
impl Frontend for Person {
    fn can_ask(&self) -> bool {
        true
    }

    async fn approve(&self, request: ApprovalRequest) -> Approval {
        self.asked.lock().unwrap().push(request);
        self.approvals.lock().unwrap().pop_front().unwrap_or(Approval::Once)
    }

    async fn ask(&self, question: Question) -> Option<String> {
        self.questions.lock().unwrap().push(question);
        self.answers.lock().unwrap().pop_front()
    }

    async fn review_plan(&self, _: String) -> PlanReview {
        let review = self.plans.lock().unwrap().pop_front();
        review.unwrap_or(PlanReview::Decline { feedback: None })
    }
}

pub struct World {
    pub api: MockApi,
    pub home: TempDir,
    pub work: TempDir,
    pub settings: Value,
}

impl World {
    pub async fn new(replies: impl IntoIterator<Item = Reply>) -> Self {
        Self::with(MockApi::scripted(replies).await)
    }

    pub fn with(api: MockApi) -> Self {
        let mut settings = api.settings();
        // The tests must not depend on what the user of this machine has set up.
        settings["compat"] = json!({"claude": false});
        Self {
            api,
            home: tempfile::tempdir().unwrap(),
            work: tempfile::tempdir().unwrap(),
            settings,
        }
    }

    pub fn set(mut self, key: &str, value: Value) -> Self {
        self.settings[key] = value;
        self
    }

    pub fn home(&self) -> Home {
        Home(self.home.path().to_owned())
    }

    pub fn path(&self, name: &str) -> PathBuf {
        self.work.path().join(name)
    }

    pub fn write(&self, name: &str, content: &str) {
        let path = self.path(name);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, content).unwrap();
    }

    pub fn read(&self, name: &str) -> Option<String> {
        std::fs::read_to_string(self.path(name)).ok()
    }

    pub fn new_session(&self) -> Session {
        Session::create(Some(&self.home().sessions_for(self.work.path())), self.work.path(), None)
    }

    pub fn options(&self, session: Session) -> Options {
        self.options_if(true, session)
    }

    /// The same, but the user may not trust the project.
    pub fn options_if(&self, trusted: bool, session: Session) -> Options {
        let file = self.home.path().join("settings.json");
        std::fs::write(file, self.settings.to_string()).unwrap();
        let loaded = config::load(&self.home(), self.work.path(), Some(trusted));
        assert_eq!(loaded.warnings, Vec::<String>::new());
        let mut options = Options::new(self.home(), self.work.path().to_owned(), loaded, session);
        options.retry_policy = Some(RetryPolicy {
            max: 2,
            first_delay: Duration::from_millis(5),
            max_delay: Duration::from_millis(20),
            ..RetryPolicy::default()
        });
        options
    }

    pub async fn agent(&self) -> Agent {
        Agent::start(self.options(self.new_session())).await.unwrap()
    }

    pub async fn agent_with(&self, person: &Arc<Person>, mode: Mode) -> Agent {
        let mut options = self.options(self.new_session());
        options.frontend = person.clone();
        options.mode = Some(mode);
        Agent::start(options).await.unwrap()
    }

    /// An agent that may do anything.
    pub async fn free_agent(&self) -> Agent {
        let mut options = self.options(self.new_session());
        options.mode = Some(Mode::BypassPermissions);
        Agent::start(options).await.unwrap()
    }

    #[track_caller]
    pub fn check_history(&self) {
        assert_eq!(self.api.problems(), Vec::<String>::new());
    }

    pub fn input(&self, request: usize) -> String {
        self.api.calls()[request].last_input()
    }
}

/// Reads events until one fits.
pub async fn until(
    events: &mut UnboundedReceiver<AgentEvent>,
    mut fits: impl FnMut(&AgentEvent) -> bool,
) -> AgentEvent {
    let wait = async {
        loop {
            let event = events.recv().await.expect("the agent is alive");
            if fits(&event) {
                return event;
            }
        }
    };
    tokio::time::timeout(Duration::from_secs(20), wait).await.expect("the event arrives")
}

pub fn answer(agent: &Agent) -> String {
    let messages = agent.session().context().messages;
    let last = messages.iter().rev().find_map(|message| match message {
        Message::Assistant(reply) => Some(reply.text()),
        _ => None,
    });
    last.unwrap_or_default()
}

pub fn write_call(path: &str, content: &str) -> Value {
    call("write", json!({"path": path, "content": content}))
}

pub fn bash(command: &str) -> Value {
    call("bash", json!({"command": command}))
}

pub fn prompt_entry(agent: &Agent, text: &str) -> String {
    let prompts = agent.session().prompts();
    prompts.into_iter().find(|(_, prompt)| prompt == text).expect("the prompt is there").0
}
