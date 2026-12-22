//! The agent as a whole, against the mock API: every request goes over HTTP, every tool really
//! runs, and the API rejects a changed history.

mod support;

use std::{
    collections::VecDeque,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use async_trait::async_trait;
use serde_json::{Value, json};
use support::{Call, MockApi, Reply, call, text};
use tempfile::TempDir;
use tokio::sync::mpsc::UnboundedReceiver;
use vocs_harness::{
    agent::{
        Agent, AgentEvent, Approval, ApprovalRequest, Frontend, Options, Outcome, PlanReview,
        Question, Scope, When,
    },
    config,
    paths::Home,
    permissions::Mode,
    provider::RetryPolicy,
    session::{INTERRUPTED, Session},
    types::{AssistantMessage, Block, Effort, Message, Origin, StopReason},
};

/// Someone at the keyboard who has made up their mind in advance.
#[derive(Default)]
struct Person {
    approvals: Mutex<VecDeque<Approval>>,
    answers: Mutex<VecDeque<String>>,
    plans: Mutex<VecDeque<PlanReview>>,
    asked: Mutex<Vec<ApprovalRequest>>,
}

impl Person {
    fn will_say(approvals: impl IntoIterator<Item = Approval>) -> Arc<Self> {
        Arc::new(Self { approvals: Mutex::new(approvals.into_iter().collect()), ..Self::default() })
    }

    fn asked(&self) -> Vec<String> {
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

    async fn ask(&self, _: Question) -> Option<String> {
        self.answers.lock().unwrap().pop_front()
    }

    async fn review_plan(&self, _: String) -> PlanReview {
        let review = self.plans.lock().unwrap().pop_front();
        review.unwrap_or(PlanReview::Decline { feedback: None })
    }
}

struct World {
    api: MockApi,
    home: TempDir,
    work: TempDir,
    settings: Value,
}

impl World {
    async fn new(replies: impl IntoIterator<Item = Reply>) -> Self {
        Self::with(MockApi::scripted(replies).await)
    }

    fn with(api: MockApi) -> Self {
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

    fn set(mut self, key: &str, value: Value) -> Self {
        self.settings[key] = value;
        self
    }

    fn home(&self) -> Home {
        Home(self.home.path().to_owned())
    }

    fn path(&self, name: &str) -> PathBuf {
        self.work.path().join(name)
    }

    fn write(&self, name: &str, content: &str) {
        std::fs::write(self.path(name), content).unwrap();
    }

    fn read(&self, name: &str) -> Option<String> {
        std::fs::read_to_string(self.path(name)).ok()
    }

    fn new_session(&self) -> Session {
        Session::create(Some(&self.home().sessions_for(self.work.path())), self.work.path(), None)
    }

    fn options(&self, session: Session) -> Options {
        let file = self.home.path().join("settings.json");
        std::fs::write(file, self.settings.to_string()).unwrap();
        let loaded = config::load(&self.home(), self.work.path(), Some(true));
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

    async fn agent(&self) -> Agent {
        Agent::start(self.options(self.new_session())).await.unwrap()
    }

    async fn agent_with(&self, person: &Arc<Person>, mode: Mode) -> Agent {
        let mut options = self.options(self.new_session());
        options.frontend = person.clone();
        options.mode = Some(mode);
        Agent::start(options).await.unwrap()
    }

    /// An agent that may do anything.
    async fn free_agent(&self) -> Agent {
        let mut options = self.options(self.new_session());
        options.mode = Some(Mode::BypassPermissions);
        Agent::start(options).await.unwrap()
    }

    #[track_caller]
    fn check_history(&self) {
        assert_eq!(self.api.problems(), Vec::<String>::new());
    }

    fn input(&self, request: usize) -> String {
        self.api.calls()[request].last_input()
    }
}

/// Reads events until one fits.
async fn until(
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

fn answer(agent: &Agent) -> String {
    let messages = agent.session().context().messages;
    let last = messages.iter().rev().find_map(|message| match message {
        Message::Assistant(reply) => Some(reply.text()),
        _ => None,
    });
    last.unwrap_or_default()
}

fn write_call(path: &str, content: &str) -> Value {
    call("write", json!({"path": path, "content": content}))
}

fn bash(command: &str) -> Value {
    call("bash", json!({"command": command}))
}

fn prompt_entry(agent: &Agent, text: &str) -> String {
    let prompts = agent.session().prompts();
    prompts.into_iter().find(|(_, prompt)| prompt == text).expect("the prompt is there").0
}

#[tokio::test]
async fn a_long_session_never_changes_its_history() {
    let world = World::new([
        Reply::new([text("Looking."), call("read", json!({"path": "a.txt"})), bash("sleep 1")]),
        Reply::text("I saw your note."),
        Reply::text("Here is a plan."),
        Reply::new([write_call("b.txt", "new\n")]),
        Reply::text("Written."),
        Reply::text("After the restart."),
        Reply::text("On another branch."),
        Reply::text("SUMMARY: we worked on b.txt"),
        Reply::text("Going on."),
        Reply::text("With Sonnet."),
    ])
    .await;
    world.write("a.txt", "hello\n");
    let person = Arc::new(Person::default());
    let agent = world.agent_with(&person, Mode::Default).await;

    let mut events = agent.subscribe();
    agent.send("one", When::Later);
    until(
        &mut events,
        |event| matches!(event, AgentEvent::ToolStart { name, .. } if name == "bash"),
    )
    .await;
    agent.send("by the way", When::Steer);
    assert_eq!(agent.wait().await, Outcome::Done);

    agent.set_mode(Mode::Plan);
    agent.prompt("two").await;
    agent.set_mode(Mode::Default);
    assert_eq!(agent.set_effort(Effort::High), Ok(Effort::High));
    agent.prompt("three").await;
    assert_eq!(world.read("b.txt").as_deref(), Some("new\n"));

    let path = agent.session().path().unwrap().to_owned();
    agent.close().await;
    drop(agent);
    let mut options = world.options(Session::open(&path).unwrap());
    options.frontend = person;
    let agent = Agent::start(options).await.unwrap();
    assert_eq!(agent.effort(), Some(Effort::High));
    agent.prompt("four").await;

    let moved = agent.move_to(&prompt_entry(&agent, "three"), true).unwrap();
    assert_eq!(moved.prompt.as_deref(), Some("three"));
    assert_eq!(world.read("b.txt"), None, "the file did not exist at that point");
    agent.prompt("three again").await;
    let branch = world.api.calls().last().unwrap().transcript();
    assert!(branch.contains("two") && !branch.contains("Written."), "{branch}");

    agent.compact(Some("keep the file names")).await.unwrap();
    agent.prompt("five").await;
    let compacted = world.api.calls().last().unwrap().transcript();
    assert!(compacted.contains("SUMMARY: we worked on b.txt"), "{compacted}");
    assert!(compacted.contains("three again") && !compacted.contains("Looking."), "{compacted}");

    agent.set_model("sonnet").unwrap();
    assert_eq!(agent.prompt("six").await, Outcome::Done);
    assert_eq!(answer(&agent), "With Sonnet.");
    world.check_history();
    assert_eq!(world.api.calls().len(), 10);
}

#[tokio::test]
async fn steering_arrives_after_the_tools_and_follow_ups_at_the_end() {
    let world = World::new([
        Reply::new([bash("sleep 1; echo first")]),
        Reply::new([bash("echo second")]),
        Reply::text("done"),
        Reply::text("and the rest"),
    ])
    .await;
    let agent = world.free_agent().await;
    let mut events = agent.subscribe();
    agent.send("go", When::Later);
    until(&mut events, |event| matches!(event, AgentEvent::ToolStart { .. })).await;
    agent.send("later", When::Later);
    agent.send("now", When::Steer);
    let queue = until(
        &mut events,
        |event| matches!(event, AgentEvent::Queue { steering, follow_ups } if steering.len() + follow_ups.len() == 2),
    );
    queue.await;
    assert_eq!(agent.wait().await, Outcome::Done);

    let transcripts: Vec<String> = world.api.calls().iter().map(Call::transcript).collect();
    assert!(transcripts[1].ends_with("user: first\nuser: now"), "{}", transcripts[1]);
    assert!(!transcripts[2].contains("later"), "{}", transcripts[2]);
    assert!(transcripts[3].ends_with("assistant: done\nuser: later"), "{}", transcripts[3]);
    world.check_history();
}

#[tokio::test]
async fn stopping_kills_the_command_and_answers_every_call() {
    let marker = "alive.txt";
    let world = World::new([
        Reply::new([
            text("Two commands."),
            bash("echo started; (while true; do date +%s%N > alive.txt; sleep 0.1; done) & wait"),
            bash("echo never"),
        ]),
        Reply::text("I was stopped."),
    ])
    .await;
    let agent = world.free_agent().await;
    let mut events = agent.subscribe();
    agent.send("go", When::Later);
    agent.send("for later", When::Later);
    while !world.path(marker).exists() {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let started = Instant::now();
    agent.abort();
    assert_eq!(agent.wait().await, Outcome::Aborted);
    assert!(started.elapsed() < Duration::from_secs(4), "{:?}", started.elapsed());
    let end = until(&mut events, |event| matches!(event, AgentEvent::RunEnd { .. })).await;
    let AgentEvent::RunEnd { unsent, .. } = end else { unreachable!() };
    assert_eq!(unsent.iter().map(|input| input.text()).collect::<Vec<_>>(), ["for later"]);

    let before = world.read(marker);
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(world.read(marker), before, "the loop still runs");

    assert_eq!(agent.prompt("what happened?").await, Outcome::Done);
    let transcript = world.api.calls()[1].transcript();
    assert!(transcript.contains("The user stopped it after"), "{transcript}");
    assert!(transcript.contains("Not run, because the user stopped you."), "{transcript}");
    assert!(transcript.contains("The user stopped you before you were finished."), "{transcript}");
    world.check_history();
}

#[tokio::test]
async fn stopping_a_reply_keeps_its_text() {
    let world = World::with(
        MockApi::scripted([
            Reply::Hang(vec![text("Half a thought"), text("x")]),
            Reply::text("ok"),
        ])
        .await,
    );
    let agent = world.free_agent().await;
    let mut events = agent.subscribe();
    agent.send("go", When::Later);
    let mut shown = String::new();
    until(&mut events, |event| {
        if let AgentEvent::TextDelta { text } = event {
            shown.push_str(text);
        }
        shown.contains("thought")
    })
    .await;
    agent.abort();
    assert_eq!(agent.wait().await, Outcome::Aborted);
    assert!(answer(&agent).starts_with("Half a thought"));
    assert_eq!(agent.prompt("go on").await, Outcome::Done);
    assert!(world.api.calls()[1].transcript().contains("assistant: Half a thought"));
    world.check_history();
}

#[tokio::test]
async fn approvals_decide_what_runs() {
    let world = World::new([
        Reply::new([call("read", json!({"path": "a.txt"})), bash("git status"), bash("touch one")]),
        Reply::new([bash("touch two"), write_call("three", "3")]),
        Reply::new([bash("mkdir four"), bash("mkdir five")]),
        Reply::new([bash("touch six"), bash("touch seven")]),
    ])
    .await;
    world.write("a.txt", "hello\n");
    let person = Person::will_say([
        Approval::Once,
        Approval::Decline { feedback: Some("use a folder".into()), stop: false },
        Approval::Once,
        Approval::Always { rules: vec!["Bash(mkdir:*)".into()], scope: Scope::Project },
        Approval::Decline { feedback: None, stop: true },
    ]);
    let agent = world.agent_with(&person, Mode::Default).await;
    assert_eq!(agent.prompt("go").await, Outcome::Declined);

    // Reading, looking at the repository and the second mkdir did not have to be approved.
    assert_eq!(person.asked(), ["touch one", "touch two", "three", "mkdir four", "touch six"]);
    let exists = |name: &str| world.path(name).exists();
    assert!(exists("one") && exists("three") && exists("four") && exists("five"));
    assert!(!exists("two") && !exists("six") && !exists("seven"));
    assert!(world.input(2).contains("The user declined this call and said: use a folder"));
    let saved = world.read(".vocs-harness/settings.local.json").unwrap();
    assert!(saved.contains("Bash(mkdir:*)"), "{saved}");
    // The run ended, and all calls still have a result.
    let Some(Message::ToolResults { results }) = agent.session().context().messages.pop() else {
        panic!("no results");
    };
    assert_eq!(results.len(), 2);
    assert!(results[1].text().contains("the user declined another call"));
    world.check_history();
}

#[tokio::test]
async fn without_anyone_to_ask_the_model_is_told_so() {
    let world = World::new([Reply::new([bash("touch x")]), Reply::text("I could not.")]).await;
    let agent = world.agent().await;
    assert_eq!(agent.prompt("go").await, Outcome::Done);
    assert!(world.input(1).contains("nobody is there to give it"), "{}", world.input(1));
    assert!(!world.path("x").exists());
    assert!(!world.api.calls()[0].has_tool("ask_user"));
    assert!(!world.api.calls()[0].has_tool("exit_plan"));
}

#[tokio::test]
async fn plan_mode_refuses_changes_until_the_plan_is_approved() {
    let plan = |text: &str| call("exit_plan", json!({"plan": text}));
    let world = World::new([
        Reply::new([write_call("a.txt", "x"), bash("touch b.txt"), bash("ls")]),
        Reply::new([plan("# First plan")]),
        Reply::new([plan("# Second plan")]),
        Reply::new([write_call("a.txt", "x")]),
        Reply::text("Built."),
    ])
    .await;
    let person = Arc::new(Person::default());
    person.plans.lock().unwrap().extend([
        PlanReview::Decline { feedback: Some("smaller".into()) },
        PlanReview::Approve(Mode::AcceptEdits),
    ]);
    let agent = world.agent_with(&person, Mode::Plan).await;
    assert_eq!(agent.prompt("plan it").await, Outcome::Done);

    let first = world.api.calls()[0].transcript();
    assert!(first.contains("Plan mode is on.") && first.contains("exit_plan"), "{first}");
    let refused = world.input(1);
    assert_eq!(refused.matches("Plan mode").count(), 2, "{refused}");
    assert!(world.input(2).contains("said: smaller"));
    assert!(world.input(3).contains("approved the plan"));
    assert_eq!(world.read("a.txt").as_deref(), Some("x"));
    assert!(!world.path("b.txt").exists());
    assert_eq!(agent.mode(), Mode::AcceptEdits);
    assert_eq!(person.asked(), Vec::<String>::new());
    assert_eq!(
        world.api.calls().last().unwrap().transcript().matches("Plan mode is off").count(),
        1
    );
    world.check_history();
}

#[tokio::test]
async fn questions_reach_the_user() {
    let ask = |question: &str| {
        let options = json!([{"label": "Red", "description": "warm"}, {"label": "Blue"}]);
        call("ask_user", json!({"question": question, "options": options}))
    };
    let world = World::new([Reply::new([ask("Which?")]), Reply::new([ask("Really?")])]).await;
    let person = Arc::new(Person::default());
    person.answers.lock().unwrap().push_back("Blue".into());
    let agent = world.agent_with(&person, Mode::Default).await;
    // The second question gets no answer, so the user wants to say something else.
    assert_eq!(agent.prompt("go").await, Outcome::Declined);
    assert_eq!(world.input(1), "The user answered: Blue");
    world.check_history();
}

#[tokio::test]
async fn claude_code_hooks_can_block_and_add() {
    let world = World::new([
        Reply::new([bash("echo rm -rf build")]),
        Reply::text("Stopping."),
        Reply::text("Now I am done."),
    ])
    .await;
    // Written as for Claude Code: exit code 2 blocks, and stderr says why.
    world.write(
        "guard.sh",
        "input=$(cat)\ncase \"$input\" in *'rm -rf'*) echo 'No deleting here' >&2; exit 2;; esac\n",
    );
    world.write(
        "stop.sh",
        "if [ -e stopped ]; then exit 0; fi\ntouch stopped\necho '{\"decision\":\"block\",\"reason\":\"run the tests\"}'\n",
    );
    let hook = |command: &str| json!([{"hooks": [{"type": "command", "command": command}]}]);
    let mut before = hook("bash guard.sh");
    before[0]["matcher"] = "Bash".into();
    let world = world.set(
        "hooks",
        json!({
            "PreToolUse": before,
            "UserPromptSubmit": hook("echo 'It is Monday.'"),
            "Stop": hook("bash stop.sh"),
        }),
    );
    let agent = world.free_agent().await;
    assert_eq!(agent.prompt("clean up").await, Outcome::Done);
    assert!(world.api.calls()[0].transcript().contains("It is Monday."));
    assert!(world.input(1).contains("A hook blocked this call: No deleting here"));
    assert!(world.input(2).contains("A hook wants you to go on: run the tests"));
    assert_eq!(answer(&agent), "Now I am done.");
    world.check_history();
}

#[tokio::test]
async fn rewinding_restores_files_unless_someone_else_changed_them() {
    let world = World::new([
        Reply::new([write_call("a.txt", "agent 1\n"), write_call("new.txt", "agent\n")]),
        Reply::text("one done"),
        Reply::new([call("agent", json!({"description": "Edit", "prompt": "edit it"}))]),
        Reply::new([
            call(
                "edit",
                json!({"path": "a.txt", "edits": [{"oldText": "agent 1", "newText": "agent 2"}]}),
            ),
            write_call("mine.txt", "agent\n"),
        ]),
        Reply::text("edited"),
        Reply::text("two done"),
        Reply::text("again"),
    ])
    .await;
    world.write("a.txt", "user\n");
    world.write("mine.txt", "user\n");
    let agent = world.free_agent().await;
    agent.prompt("one").await;
    agent.prompt("two").await;
    assert_eq!(world.read("a.txt").as_deref(), Some("agent 2\n"));
    world.write("mine.txt", "changed by the user\n");

    // Back to the second prompt: what the subagent did is undone as well.
    let moved = agent.move_to(&prompt_entry(&agent, "two"), true).unwrap();
    assert_eq!(world.read("a.txt").as_deref(), Some("agent 1\n"));
    assert_eq!(world.read("mine.txt").as_deref(), Some("changed by the user\n"));
    assert_eq!(moved.restored.len(), 1);
    assert!(moved.skipped[0].0.ends_with("mine.txt"), "{:?}", moved.skipped);
    assert!(moved.skipped[0].1.contains("someone else"));

    // Back to the start, with the conversation kept.
    let moved = agent.restore_files(&prompt_entry(&agent, "one")).unwrap();
    assert_eq!(moved.restored.len(), 2);
    assert_eq!(world.read("a.txt").as_deref(), Some("user\n"));
    assert_eq!(world.read("new.txt"), None);
    agent.prompt("go on").await;
    let transcript = world.api.calls().last().unwrap().transcript();
    assert!(transcript.contains("The user undid your changes") && transcript.contains("one done"));
    world.check_history();
}

#[tokio::test]
async fn nothing_runs_from_a_refused_or_cut_off_reply() {
    let world = World::new([
        Reply::refusal(vec![bash("touch refused")]),
        Reply::ending(vec![text("Long"), bash("touch cut")], "max_tokens"),
        Reply::ending(vec![text("One, two,")], "max_tokens"),
        Reply::new([text("three.")]),
        Reply::new([]),
    ])
    .await;
    // Without this, the API would try another model after a refusal.
    let world = world.set("fallbacks", json!(false));
    let agent = world.free_agent().await;
    let Outcome::Refused { reason } = agent.prompt("bad").await else { panic!("not refused") };
    assert!(reason.contains("This looks risky."), "{reason}");
    assert!(agent.session().total_usage().output > 0, "a refusal is paid for");

    agent.move_to(&prompt_entry(&agent, "bad"), false).unwrap();
    assert_eq!(agent.prompt("good").await, Outcome::Done);
    assert!(world.input(2).contains("so it was not run"), "{}", world.input(2));
    assert!(world.api.calls()[3].transcript().contains("Your reply was cut off"));
    assert!(!world.path("refused").exists() && !world.path("cut").exists());

    let mut events = agent.subscribe();
    agent.prompt("say nothing").await;
    let discarded =
        until(&mut events, |event| matches!(event, AgentEvent::ReplyDiscarded { .. })).await;
    assert!(matches!(discarded, AgentEvent::ReplyDiscarded { reason } if reason.contains("empty")));
    world.check_history();
}

#[tokio::test]
async fn a_full_context_is_summarized_once_and_the_work_goes_on() {
    let world = World::new([
        Reply::new([bash("echo step one")]).with_input_tokens(60_000),
        Reply::text("SUMMARY of step one"),
        Reply::new([bash("echo step two")]),
        Reply::text("all done"),
    ])
    .await;
    let world = world.set("compaction", json!({"atTokens": 50_000}));
    let agent = world.free_agent().await;
    let mut events = agent.subscribe();
    assert_eq!(agent.prompt("the task").await, Outcome::Done);
    until(&mut events, |event| {
        matches!(event, AgentEvent::CompactionEnd { tokens_before, error: None } if *tokens_before >= 60_000)
    })
    .await;
    let calls = world.api.calls();
    assert_eq!(calls.len(), 4);
    assert!(calls[1].last_input().starts_with("Summarize this session"));
    assert!(calls[1].transcript().contains("step one"));
    let fresh = calls[2].transcript();
    assert!(fresh.contains("SUMMARY of step one") && fresh.contains("the task"), "{fresh}");
    assert!(!fresh.contains("Summarize this session"), "{fresh}");
    assert_eq!(answer(&agent), "all done");
    world.check_history();
}

#[tokio::test]
async fn a_request_that_is_too_long_is_summarized_from_a_transcript() {
    let world = World::new([
        Reply::new([bash("echo step one")]),
        Reply::too_long(),
        Reply::text("SUMMARY of step one"),
        Reply::text("all done"),
    ])
    .await;
    let agent = world.free_agent().await;
    assert_eq!(agent.prompt("the task").await, Outcome::Done);
    let summary = &world.api.calls()[2];
    assert_eq!(summary.messages().len(), 1);
    assert!(summary.last_input().contains("Assistant calls bash"), "{}", summary.last_input());
    assert_eq!(answer(&agent), "all done");
    world.check_history();
}

#[tokio::test]
async fn the_agent_hears_about_the_end_of_a_background_command() {
    let world = World::new([
        Reply::new([call("bash", json!({"command": "sleep 1; echo built", "background": true}))]),
        Reply::text("It runs."),
        Reply::new([call("jobs", json!({"action": "output", "id": "job_1"}))]),
        Reply::text("It is built."),
    ])
    .await;
    let person = Arc::new(Person::default());
    let agent = world.agent_with(&person, Mode::BypassPermissions).await;
    let mut events = agent.subscribe();
    assert_eq!(agent.prompt("build").await, Outcome::Done);
    assert_eq!(answer(&agent), "It runs.");
    // Nobody types anything: the end of the job starts the next run.
    until(&mut events, |event| matches!(event, AgentEvent::Job { running: false, .. })).await;
    until(&mut events, |event| matches!(event, AgentEvent::RunEnd { .. })).await;
    assert_eq!(answer(&agent), "It is built.");
    assert!(world.api.calls()[2].transcript().contains("job_1 ended after"));
    assert!(world.input(3).contains("built"));
    world.check_history();
}

/// Answers by what the request is about, since parallel requests arrive in any order.
fn by_topic(call: &Call) -> Reply {
    let transcript = call.transcript();
    let is_subagent = !call.has_tool("agent");
    let last = call.last_input();
    let agent = |prompt: &str, more: Value| {
        let mut input = json!({"description": prompt, "prompt": prompt});
        input.as_object_mut().unwrap().extend(more.as_object().unwrap().clone());
        support::call("agent", input)
    };
    // Each waits for a sign of the other, so this only works if they run at the same time.
    let meet = |own: &str, other: &str| {
        let wait =
            format!("for i in $(seq 200); do [ -e {other} ] && exec echo {own}; sleep 0.1; done");
        Reply::new([bash(&format!("touch {own}; {wait}; echo alone"))])
    };
    match (is_subagent, last.as_str()) {
        (true, "look at A") => meet("A", "B"),
        (true, "look at B") => meet("B", "A"),
        (true, "what was it?") if transcript.contains("found A") => Reply::text("still A"),
        (true, "A") => Reply::text("found A"),
        (true, "B") => Reply::text("found B"),
        (false, "ask both") => {
            Reply::new([agent("look at A", json!({})), agent("look at B", json!({}))])
        }
        (false, "ask again") => Reply::new([agent("what was it?", json!({"resume": "agent_1"}))]),
        (false, _) => Reply::text("done"),
        _ => Reply::error(400, "invalid_request_error", &format!("unexpected: {last}")),
    }
}

#[tokio::test]
async fn subagents_work_at_the_same_time_and_can_be_resumed() {
    let world = World::with(MockApi::start(by_topic).await);
    let agent = world.free_agent().await;
    assert_eq!(agent.prompt("ask both").await, Outcome::Done);
    let transcript = world.api.calls().last().unwrap().transcript();
    assert!(transcript.contains("found A") && transcript.contains("found B"), "{transcript}");
    assert!(transcript.contains("agent_1 made 1 tool call"), "{transcript}");

    // Also after a restart.
    let path = agent.session().path().unwrap().to_owned();
    agent.close().await;
    drop(agent);
    let mut options = world.options(Session::open(&path).unwrap());
    options.mode = Some(Mode::BypassPermissions);
    let agent = Agent::start(options).await.unwrap();
    assert_eq!(agent.prompt("ask again").await, Outcome::Done);
    let last = world.api.calls().last().unwrap().last_input();
    assert!(last.contains("still A"), "{last}");
    let usage = agent.session().total_usage();
    assert!(usage.cost > 0.0);
    world.check_history();
}

#[tokio::test]
async fn an_explorer_cannot_change_anything() {
    let world = World::new([
        Reply::new([call(
            "agent",
            json!({"description": "Look", "prompt": "look", "type": "explore"}),
        )]),
        Reply::new([bash("touch sneaky")]),
        Reply::text("I may not."),
        Reply::text("ok"),
    ])
    .await;
    let agent = world.free_agent().await;
    agent.prompt("go").await;
    assert!(!world.path("sneaky").exists());
    assert!(!world.api.calls()[1].has_tool("write"));
    assert!(world.input(2).contains("only look"), "{}", world.input(2));
    world.check_history();
}

#[tokio::test]
async fn a_session_goes_on_after_a_crash_during_a_tool_call() {
    let world = World::new([Reply::text("Let me check what happened.")]).await;
    let mut session = world.new_session();
    session.append_message(Message::user("deploy")).unwrap();
    session
        .append_message(Message::Assistant(AssistantMessage {
            content: vec![Block::tool_use("toolu_1", "bash", json!({"command": "deploy.sh"}))],
            provider: "anthropic".into(),
            model: "claude-opus-5-6".into(),
            stop_reason: StopReason::ToolUse,
            ..AssistantMessage::default()
        }))
        .unwrap();
    let path = session.path().unwrap().to_owned();
    drop(session);
    // The crash came in the middle of the next line.
    let mut bytes = std::fs::read(&path).unwrap();
    bytes.extend_from_slice(br#"{"id":"abc","parentId":"#);
    std::fs::write(&path, bytes).unwrap();

    let agent = Agent::start(world.options(Session::open(&path).unwrap())).await.unwrap();
    assert_eq!(agent.prompt("what happened?").await, Outcome::Done);
    assert!(world.api.calls()[0].transcript().contains(INTERRUPTED));
    world.check_history();
}

#[tokio::test]
async fn the_user_can_run_commands_too() {
    let world = World::new([Reply::text("I see.")]).await;
    let agent = world.agent().await;
    let output = agent.shell("echo for the model", false).await;
    assert!(!output.is_error);
    agent.shell("echo secret", true).await;
    agent.prompt("look").await;
    let transcript = world.api.calls()[0].transcript();
    assert!(transcript.contains("$ echo for the model\n\nfor the model"), "{transcript}");
    assert!(!transcript.contains("secret"));
    let shell =
        agent.session().context().messages.iter().any(
            |message| matches!(message, Message::User { origin, .. } if *origin == Origin::Shell),
        );
    assert!(shell);

    let running = agent.clone();
    let command = tokio::spawn(async move { running.shell("sleep 30", true).await });
    tokio::time::sleep(Duration::from_millis(300)).await;
    agent.abort();
    let output = tokio::time::timeout(Duration::from_secs(5), command).await.unwrap().unwrap();
    assert!(output.is_error);
    world.check_history();
}

#[tokio::test]
async fn instructions_are_found_where_the_work_is() {
    let world = World::new([
        Reply::new([call("read", json!({"path": "sub/deep/x.txt"}))]),
        Reply::new([call("read", json!({"path": "sub/deep/x.txt"}))]),
        Reply::text("ok"),
    ])
    .await;
    world.write("AGENTS.md", "Top rule.");
    std::fs::create_dir_all(world.path("sub/deep")).unwrap();
    world.write("sub/AGENTS.md", "Inner rule.");
    world.write("sub/deep/x.txt", "x");
    let agent = world.agent().await;
    agent.prompt("go").await;
    let calls = world.api.calls();
    assert!(calls[0].transcript().contains("Top rule."));
    assert!(!calls[0].transcript().contains("Inner rule."));
    assert_eq!(calls[2].transcript().matches("Inner rule.").count(), 1);
    world.check_history();
}

#[tokio::test]
async fn a_failing_api_ends_the_run_with_its_message() {
    let world = World::new([
        Reply::error(401, "authentication_error", "invalid x-api-key"),
        Reply::overloaded(),
        Reply::overloaded(),
        Reply::overloaded(),
        Reply::text("better"),
    ])
    .await;
    let agent = world.agent().await;
    let Outcome::Failed { error } = agent.prompt("hi").await else { panic!("it worked") };
    assert!(error.contains("invalid x-api-key"), "{error}");
    assert!(matches!(agent.prompt("again").await, Outcome::Failed { .. }));
    assert_eq!(agent.prompt("once more").await, Outcome::Done);
    world.check_history();
}

#[tokio::test]
async fn an_agent_can_work_without_a_session_file() {
    let world = World::new([Reply::new([write_call("a.txt", "x")]), Reply::text("ok")]).await;
    let mut options = world.options(Session::create(None, Path::new("."), None));
    options.mode = Some(Mode::AcceptEdits);
    let agent = Agent::start(options).await.unwrap();
    assert_eq!(agent.prompt("go").await, Outcome::Done);
    assert!(agent.session().path().is_none());
    assert!(!world.home.path().join("sessions").exists());
    assert!(!world.home.path().join("checkpoints").exists());
}
