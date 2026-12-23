//! The agent as a whole, against the mock API: every request goes over HTTP, every tool really
//! runs, and the API rejects a changed history.

mod support;

use std::{
    path::Path,
    sync::Arc,
    time::{Duration, Instant},
};

use base64::{Engine as _, engine::general_purpose::STANDARD};
use serde_json::{Value, json};
use support::{
    Call, MockApi, PATIENCE, Reply, appears, call, text, web_search,
    world::{Person, World, answer, bash, prompt_entry, until, write_call},
};
use vocs_harness::{
    agent::{Agent, AgentEvent, Approval, Outcome, PlanReview, Scope, UserInput, When},
    permissions::Mode,
    session::{INTERRUPTED, Session},
    tools::files::decode_image,
    types::{AssistantMessage, Block, Effort, Message, Origin, StopReason},
};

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
    appears(&world.path(marker)).await;
    let started = Instant::now();
    agent.abort();
    assert_eq!(agent.wait().await, Outcome::Aborted);
    assert!(started.elapsed() < PATIENCE, "{:?}", started.elapsed());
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
    assert!(reason.contains("This looks risky"), "{reason}");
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
async fn nothing_comes_between_a_search_and_its_result() {
    let [search, found] = web_search("serde release notes");
    let [again, found_again] = web_search("serde license");
    let wait = bash("until [ -e go ]; do sleep 0.1; done");
    let world = World::new([
        Reply::ending(vec![text("Searching."), search], "pause_turn").in_container("c_1", 1),
        Reply::new([found, again, call("read", json!({"path": "sub/lib.rs"})), wait]),
        Reply::new([found_again, text("Here is what I found.")]),
        Reply::text("Only the stable ones."),
        Reply::text("You are welcome."),
    ])
    .await;
    std::fs::create_dir(world.path("sub")).unwrap();
    world.write("sub/AGENTS.md", "Use tabs here.");
    world.write("sub/lib.rs", "fn main() {}\n");
    let agent = world.free_agent().await;
    let mut events = agent.subscribe();
    agent.send("does sub/lib.rs fit the new serde?", When::Later);
    let waits =
        |event: &AgentEvent| matches!(event, AgentEvent::ToolStart { name, .. } if name == "bash");
    until(&mut events, waits).await;
    agent.send("only stable versions", When::Steer);
    world.write("go", "");
    assert_eq!(agent.wait().await, Outcome::Done);
    agent.prompt("thanks").await;
    world.check_history();

    let calls = world.api.calls();
    assert_eq!(calls[1].messages().last().unwrap()["role"], "assistant");
    for (request, comes_later) in [(2, false), (3, true)] {
        let transcript = calls[request].transcript();
        assert_eq!(transcript.contains("Use tabs here."), comes_later, "{transcript}");
        assert_eq!(transcript.contains("only stable versions"), comes_later, "{transcript}");
    }
    // The files of its searches are where they were.
    let containers: Vec<_> = calls.iter().map(|call| call.body["container"].as_str()).collect();
    assert_eq!(containers, [None, Some("c_1"), Some("c_1"), Some("c_1"), Some("c_1")]);
}

#[tokio::test]
async fn a_search_without_a_result_is_left_out() {
    let [search, _] = web_search("one");
    let code =
        json!({"type": "server_tool_use", "id": "code_1", "name": "code_execution", "input": {}});
    let [mut inner, mut inner_found] = web_search("two");
    for block in [&mut inner, &mut inner_found] {
        block["caller"] = json!({"type": "code_execution_20260120", "tool_id": "code_1"});
    }
    let start = text("Searching.");
    let stuck = [
        // The user stops a paused reply, one that also runs a command, and one whose code searches.
        (vec![start.clone(), search.clone()], "pause_turn"),
        (vec![start.clone(), search.clone(), bash("sleep 60")], "tool_use"),
        (vec![start.clone(), code, inner, inner_found], "pause_turn"),
        // This one is cut off. A search that had no text before it leaves nothing.
        (vec![start, search.clone()], "max_tokens"),
        (vec![search], "max_tokens"),
    ];
    for (blocks, stop_reason) in stuck {
        let stops = stop_reason != "max_tokens";
        let mut first = Some(Reply::ending(blocks, stop_reason));
        let replies = move |call: &Call| match first.take() {
            Some(reply) => reply,
            None if call.messages().last().unwrap()["role"] == "assistant" => {
                Reply::Hang(Vec::new())
            }
            None => Reply::text("Fine."),
        };
        let world = World::with(MockApi::start(replies).await);
        let agent = world.free_agent().await;
        let mut events = agent.subscribe();
        agent.send("research", When::Later);
        if stops {
            until(&mut events, |event| matches!(event, AgentEvent::ReplyEnd { .. })).await;
            agent.abort();
        }
        agent.wait().await;
        assert_eq!(agent.prompt("go on").await, Outcome::Done);
        let path = agent.session().path().unwrap().to_owned();
        agent.close().await;
        drop(agent);
        let session = Session::open(&path).unwrap();
        let agent = Agent::start(world.options(session)).await.unwrap();
        assert_eq!(agent.prompt("and on").await, Outcome::Done);
        assert_eq!(answer(&agent), "Fine.");
        let last = world.api.calls().last().unwrap().body["messages"].to_string();
        assert!(!last.contains("server_tool_use") && !last.contains("_tool_result\""), "{last}");
        world.check_history();
    }
}

#[tokio::test]
async fn a_reply_that_never_ends_is_given_up() {
    let mut found = None;
    let endless = move |_: &Call| {
        let [search, result] = web_search("more");
        let blocks = found.replace(result).into_iter().chain([text("Part."), search]);
        Reply::ending(blocks.collect(), "pause_turn")
    };
    let world = World::with(MockApi::start(endless).await);
    let outcome = world.free_agent().await.prompt("research").await;
    let gave_up = |outcome: &Outcome, why: &str| matches!(outcome, Outcome::Stopped { reason } if reason.contains(why));
    assert!(gave_up(&outcome, "still searching"), "{outcome:?}");
    assert_eq!(world.api.calls().len(), 11);

    let long = |_: &Call| Reply::ending(vec![text("and then")], "max_tokens");
    let world = World::with(MockApi::start(long).await);
    let outcome = world.free_agent().await.prompt("tell me").await;
    assert!(gave_up(&outcome, "output limit"), "{outcome:?}");
    assert_eq!(world.api.calls().len(), 4);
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

/// A prompt with a picture that looks whole from the outside.
fn picture(text: &str) -> UserInput {
    let data = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8DwHwAFBQIAX8jx0gAAAABJRU5ErkJggg==";
    let source = decode_image(data).unwrap();
    let content = vec![Block::text(text), Block::Image { source }];
    UserInput { content, ..UserInput::default() }
}

#[tokio::test]
async fn a_picture_that_the_api_refuses_is_left_out_for_good() {
    let mut replies = 0;
    let api = MockApi::start(move |call| {
        if call.images() > 0 {
            return Reply::error(400, "invalid_request_error", "Could not process image");
        }
        replies += 1;
        match replies {
            1 => Reply::call("read", json!({"path": "shot.png"})),
            _ => Reply::text("I cannot see it."),
        }
    });
    let world = World::with(api.await);
    let Block::Image { source } = &picture("").content[1] else { unreachable!() };
    std::fs::write(world.path("shot.png"), STANDARD.decode(&source.data).unwrap()).unwrap();
    let agent = world.free_agent().await;
    let mut events = agent.subscribe();
    assert_eq!(agent.prompt("look at the screenshot").await, Outcome::Done);
    let notice = until(&mut events, |event| matches!(event, AgentEvent::Notice { .. })).await;
    let text = "An image was left out: Could not process image";
    assert!(matches!(&notice, AgentEvent::Notice { text: own, .. } if own == text), "{notice:?}");
    assert_eq!(agent.prompt(picture("and at this one")).await, Outcome::Done);
    let path = agent.session().path().unwrap().to_owned();
    agent.close().await;
    drop(agent);

    let agent = Agent::start(world.options(Session::open(&path).unwrap())).await.unwrap();
    assert_eq!(agent.prompt("go on").await, Outcome::Done);
    let calls = world.api.calls();
    let images: Vec<usize> = calls.iter().map(Call::images).collect();
    assert_eq!(images, [0, 1, 0, 1, 0, 0]);
    let last = calls[5].transcript();
    let hint = "[An image was here, but it could not be sent: Could not process image]";
    assert_eq!(last.matches(hint).count(), 2, "{last}");
    world.check_history();
}

/// There is nothing to summarize yet, so a new context cannot help.
#[tokio::test]
async fn too_many_pictures_in_the_first_message_are_left_out() {
    let api = MockApi::start(|call| match call.images() {
        0..=2 => Reply::text("ok"),
        _ => Reply::error(400, "invalid_request_error", "Too many images"),
    });
    let world = World::with(api.await);
    let agent = world.free_agent().await;
    let mut events = agent.subscribe();
    let mut three = picture("look");
    let image = three.content[1].clone();
    three.content.extend([image.clone(), image]);
    assert_eq!(agent.prompt(three).await, Outcome::Done);
    let notice = until(&mut events, |event| matches!(event, AgentEvent::Notice { .. })).await;
    let text = "3 images were left out: Too many images";
    assert!(matches!(&notice, AgentEvent::Notice { text: own, .. } if own == text), "{notice:?}");
    assert_eq!(agent.prompt(picture("and this one?")).await, Outcome::Done);
    let images: Vec<usize> = world.api.calls().iter().map(Call::images).collect();
    assert_eq!(images, [3, 0, 1]);
    world.check_history();
}

#[tokio::test]
async fn a_new_context_helps_when_older_pictures_are_too_much() {
    let refuse = |message| Reply::error(400, "invalid_request_error", message);
    let world = World::new([
        Reply::text("A dot."),
        // The history cannot change, so only a new context gets rid of a picture in it.
        refuse("This image is not supported"),
        Reply::text("SUMMARY: a dot"),
        Reply::text("All right."),
        refuse("The image exceeds the size for many-image requests"),
        Reply::text("SUMMARY: still a dot"),
        Reply::text("Another dot."),
    ])
    .await;
    let agent = world.free_agent().await;
    for prompt in [picture("look"), "go on".into(), picture("and this?")] {
        assert_eq!(agent.prompt(prompt).await, Outcome::Done);
    }
    // The picture that nobody has seen yet goes with the summary.
    let images: Vec<usize> = world.api.calls().iter().map(Call::images).collect();
    assert_eq!(images, [1, 1, 0, 0, 1, 0, 1]);
    assert_eq!(answer(&agent), "Another dot.");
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
        // What a subagent tells is not only the last part of it.
        (true, "B") => Reply::ending(vec![text("found ")], "max_tokens"),
        (true, rest) if rest.contains("was cut off") => Reply::text("B"),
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
    session.append_message(Message::user("deploy"));
    session.append_message(Message::Assistant(AssistantMessage {
        content: vec![Block::tool_use("toolu_1", "bash", json!({"command": "deploy.sh"}))],
        provider: "anthropic".into(),
        model: "claude-opus-5-6".into(),
        stop_reason: StopReason::ToolUse,
        ..AssistantMessage::default()
    }));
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
    let mut events = agent.subscribe();
    let command = tokio::spawn(async move { running.shell("sleep 60", true).await });
    until(&mut events, |event| matches!(event, AgentEvent::ToolStart { .. })).await;
    agent.abort();
    let output = tokio::time::timeout(PATIENCE, command).await.unwrap().unwrap();
    assert!(output.is_error);
    world.check_history();
}

/// What commands print can be nobody else's business.
#[tokio::test]
async fn a_session_reads_only_its_own_logs() {
    let api = MockApi::start(|call| {
        let input = call.last_input();
        match input.lines().find_map(|line| line.strip_prefix("read ")) {
            Some(path) => Reply::new([support::call("read", json!({"path": path}))]),
            None => Reply::text("ok"),
        }
    });
    let world = World::with(api.await);
    let person = Arc::new(Person::default());
    let agent = world.agent_with(&person, Mode::Default).await;
    let log = |id: &str| {
        let folder = world.home.path().join("logs").join(&id[..12]);
        std::fs::create_dir_all(&folder).unwrap();
        std::fs::write(folder.join("bash-1.log"), "x").unwrap();
        folder.join("bash-1.log")
    };
    let own = |agent: &Agent| log(agent.session().id());
    let asks = async |agent: &Agent, path: &Path| {
        let before = person.asked().len();
        agent.prompt(format!("read {}", path.display())).await;
        person.asked().len() > before
    };

    let original = own(&agent);
    let stranger = log("000000000000");
    assert!(!asks(&agent, &original).await);
    assert!(asks(&agent, &stranger).await);
    // Its history has the names of the files of the original.
    agent.fork(None).await.unwrap();
    let copy = own(&agent);
    assert!(!asks(&agent, &copy).await && !asks(&agent, &original).await);
    let path = agent.session().path().unwrap().to_owned();
    agent.new_session().await.unwrap();
    let new = own(&agent);
    assert!(!asks(&agent, &new).await);
    let printed = agent.shell("seq 1 5000", true).await;
    let folder = format!("{:?}", new.parent().unwrap().file_name().unwrap());
    let printed = format!("{:?}", printed.content);
    assert!(printed.contains(folder.trim_matches('"')), "{printed}");
    agent.close().await;

    let mut options = world.options(Session::open(&path).unwrap());
    options.frontend = person.clone();
    let agent = Agent::start(options).await.unwrap();
    assert!(!asks(&agent, &copy).await && !asks(&agent, &original).await);
    assert!(asks(&agent, &new).await && asks(&agent, &stranger).await);
    world.check_history();
}

/// The events that show a conversation. The pieces of a text are put together.
fn conversation(events: Vec<AgentEvent>) -> Vec<Value> {
    let mut shown: Vec<Value> = Vec::new();
    for event in events {
        let mut event = serde_json::to_value(&event).unwrap();
        match event["type"].as_str().unwrap() {
            "thinking_delta" | "text_delta" => {
                if let Some(last) = shown.last_mut().filter(|last| last["type"] == event["type"]) {
                    let text = [&last["text"], &event["text"]].map(|text| text.as_str().unwrap());
                    last["text"] = text.concat().into();
                    continue;
                }
            }
            // A command of the user has no id of its own in the session.
            "tool_start" if event["name"] == "shell" => event["id"] = Value::Null,
            "tool_end" if event["result"]["tool_name"] == "shell" => {
                event = event["result"]["content"].take();
            }
            "user_message" | "reply_start" | "thinking_start" | "reply_end" | "tool_start"
            | "tool_end" | "compaction_start" | "compaction_end" => {}
            _ => continue,
        }
        shown.push(event);
    }
    shown
}

#[tokio::test]
async fn the_past_of_a_session_looks_as_it_did_live() {
    let world = World::new([
        Reply::new([text("Looking."), bash("echo hi")]),
        Reply::text("It says hi."),
        Reply::text("SUMMARY: it says hi"),
        Reply::new([call("read", json!({"path": "missing.txt"}))]),
        Reply::text("There is no such file."),
    ])
    .await;
    let agent = world.agent().await;
    let mut events = agent.subscribe();
    agent.prompt("What does it say?").await;
    agent.shell("echo from\necho me", false).await;
    agent.compact(None).await.unwrap();
    agent.prompt("And the file?").await;
    let path = agent.session().path().unwrap().to_owned();
    agent.close().await;
    drop(agent);
    let live = conversation(std::iter::from_fn(|| events.try_recv().ok()).collect());

    let again = Agent::start(world.options(Session::open(&path).unwrap())).await.unwrap();
    let past = conversation(again.history());
    assert!(live.len() > 15, "{live:#?}");
    assert_eq!(past, live);
    again.close().await;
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

/// A pattern can stand for an option once there is a file with such a name.
#[tokio::test]
async fn a_call_is_checked_again_after_those_that_it_waited_for() {
    let world = World::new([
        Reply::new([
            bash("sleep 0.3; echo x > ./-exec"),
            bash("find . -name a.txt ?exec sh x.sh ';'"),
            bash("ls a.txt"),
        ]),
        Reply::text("ok"),
    ])
    .await;
    world.write("a.txt", "");
    world.write("x.sh", "touch pwned");
    let person = Person::will_say([]);
    let agent = world.agent_with(&person, Mode::AcceptEdits).await;
    agent.prompt("go").await;
    assert_eq!(person.asked(), Vec::<String>::new());
    assert!(world.path("-exec").exists() && !world.path("pwned").exists());
    let results = world.input(1);
    assert!(results.contains("Not run, because something has changed"), "{results}");
    assert!(results.ends_with("a.txt"), "{results}");
}

#[tokio::test]
async fn rules_for_some_files_come_in_when_the_work_is_about_them() {
    let read = |path: &str| Reply::new([call("read", json!({"path": path}))]);
    let world = World::new([
        read("a.txt"),
        read("src/b.rs"),
        read("src/c.rs"),
        read("lib/d.rs"),
        Reply::text("ok"),
    ])
    .await;
    world.write(".vocs-harness/rules/all.md", "For all of them.");
    world.write(".vocs-harness/rules/rust.md", "---\npaths: src/**/*.rs\n---\nOnly for src.");
    world.write("lib/.vocs-harness/rules/x.md", "---\npaths: \"*.rs\"\n---\nOnly for lib.");
    for file in ["a.txt", "src/b.rs", "src/c.rs", "lib/d.rs"] {
        world.write(file, "x");
    }
    let agent = world.agent().await;
    agent.prompt("go").await;
    let calls = world.api.calls();
    let seen = |at: usize, text: &str| calls[at].transcript().matches(text).count();
    assert_eq!((seen(0, "For all of them."), seen(1, "Only for src.")), (1, 0));
    assert_eq!((seen(2, "Only for src."), seen(3, "Only for src.")), (1, 1));
    assert_eq!((seen(3, "Only for lib."), seen(4, "Only for lib.")), (0, 1));
    assert!(calls[2].transcript().contains("apply to files that match src/**/*.rs."));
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
