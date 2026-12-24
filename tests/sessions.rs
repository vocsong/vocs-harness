//! What happens to a session when several things happen at once, or when something goes wrong.

mod support;

use serde_json::{Value, json};
use support::{
    Reply, appears, call,
    world::{World, bash, prompt_entry, until, write_call},
};
use vocs_harness::{
    agent::{Agent, AgentEvent, Level, Outcome, When},
    paths,
    permissions::Mode,
    session::{EntryKind, Session},
    types::{Message, Origin},
};

/// A hook that says when it begins, and ends when the test wants it to.
fn gate(event: &str, matcher: &str) -> Value {
    let command = "touch began; until [ -e go ]; do sleep 0.05; done";
    let hook = json!({"type": "command", "command": command, "timeout": 30});
    json!({event: [{"matcher": matcher, "hooks": [hook]}]})
}

fn origins(session: &Session) -> Vec<Origin> {
    let messages = session.context().messages.into_iter();
    let origins = messages.filter_map(|message| match message {
        Message::User { origin, .. } => Some(origin),
        _ => None,
    });
    origins.collect()
}

fn prompts(session: &Session) -> Vec<String> {
    session.prompts().into_iter().map(|(_, text)| text).collect()
}

#[tokio::test]
async fn a_rewind_keeps_what_the_user_wrote_in_between() {
    let world = World::new([
        Reply::new([write_call("notes.md", "from the agent\n")]),
        Reply::text("one done"),
        Reply::new([bash("echo more >> notes.md")]),
        Reply::text("two done"),
    ])
    .await;
    world.write("notes.md", "original\n");
    let agent = world.free_agent().await;
    agent.prompt("one").await;
    world.write("notes.md", "from the agent\nand from the user\n");
    agent.prompt("two").await;
    let end = agent.session().leaf().unwrap().to_owned();
    let all = "from the agent\nand from the user\nmore\n";
    assert_eq!(world.read("notes.md").unwrap(), all);

    let (one, two) = (prompt_entry(&agent, "one"), prompt_entry(&agent, "two"));
    let moved = agent.move_to(&one, true).unwrap();
    assert!(moved.restored.is_empty());
    assert!(moved.skipped[0].1.contains("someone else changed it"), "{:?}", moved.skipped);
    assert_eq!(world.read("notes.md").unwrap(), all);
    agent.move_to(&end, true).unwrap();

    // What came after that can go.
    let moved = agent.move_to(&two, true).unwrap();
    assert_eq!((moved.restored.len(), moved.skipped.len()), (1, 0));
    assert_eq!(world.read("notes.md").unwrap(), "from the agent\nand from the user\n");
    world.check_history();
}

#[tokio::test]
async fn a_rewind_also_undoes_what_a_hook_formatted() {
    let world = World::new([
        Reply::new([write_call("a.txt", "x  =  1")]),
        Reply::new([call(
            "edit",
            json!({"path": "a.txt", "edits": [{"oldText": "1", "newText": " 2"}]}),
        )]),
        Reply::text("done"),
    ])
    .await;
    let format =
        json!({"type": "command", "command": "sed 's/  */ /g' a.txt > b.txt && cat b.txt > a.txt"});
    let hooks = json!({"PostToolUse": [{"matcher": "Edit|Write", "hooks": [format]}]});
    let world = world.set("hooks", hooks);
    world.write("a.txt", "x = 0");
    let agent = world.free_agent().await;
    agent.prompt("go").await;
    assert_eq!(world.read("a.txt").unwrap().trim_end(), "x = 2");
    let moved = agent.move_to(&prompt_entry(&agent, "go"), true).unwrap();
    assert_eq!((moved.restored.len(), moved.skipped.len()), (1, 0), "{:?}", moved.skipped);
    assert_eq!(world.read("a.txt").unwrap(), "x = 0");
}

#[tokio::test]
async fn a_rewind_tells_where_a_version_of_the_user_is() {
    let world = World::new([
        Reply::new([write_call("a.txt", "from the agent")]),
        Reply::new([bash("touch began; until [ -e go ]; do sleep 0.05; done")]),
        Reply::text("done"),
    ])
    .await;
    world.write("a.txt", "original");
    let agent = world.free_agent().await;
    agent.send("go", When::Later);
    appears(&world.path("began")).await;
    // Nobody can tell whether that is the work of the command.
    world.write("a.txt", "from the user");
    world.write("go", "");
    agent.wait().await;
    let mut events = agent.subscribe();
    let moved = agent.move_to(&prompt_entry(&agent, "go"), true).unwrap();
    assert_eq!((moved.restored.len(), world.read("a.txt").unwrap()), (1, "original".into()));
    let notice = until(&mut events, |event| matches!(event, AgentEvent::Notice { .. })).await;
    let AgentEvent::Notice { text, .. } = notice else { unreachable!() };
    let (about, copy) = text.split_once(" is in ").unwrap();
    assert!(about.starts_with("a.txt had also changed while a command"), "{text}");
    let copy = paths::resolve(world.work.path(), copy.trim_end_matches('.'));
    assert_eq!(std::fs::read_to_string(copy).unwrap(), "from the user");
}

#[tokio::test]
async fn a_version_that_the_user_went_back_to_stays_theirs() {
    let world = World::new([
        Reply::new([write_call("a.txt", "one\n")]),
        Reply::text("done"),
        Reply::new([call("read", json!({"path": "a.txt"}))]),
        Reply::new([write_call("a.txt", "two\n")]),
        Reply::text("done"),
    ])
    .await;
    world.write("a.txt", "original\n");
    let agent = world.free_agent().await;
    agent.prompt("one").await;
    world.write("a.txt", "one\nfrom the user\n");
    agent.prompt("two").await;
    assert_eq!(world.read("a.txt").unwrap(), "two\n");
    let moved = agent.restore_files(&prompt_entry(&agent, "two")).unwrap();
    assert_eq!((moved.restored.len(), moved.skipped.len()), (1, 0));
    assert_eq!(world.read("a.txt").unwrap(), "one\nfrom the user\n");

    let moved = agent.move_to(&prompt_entry(&agent, "one"), true).unwrap();
    assert!(moved.restored.is_empty());
    assert!(moved.skipped[0].1.contains("someone else changed it"), "{:?}", moved.skipped);
    assert_eq!(world.read("a.txt").unwrap(), "one\nfrom the user\n");
}

#[tokio::test]
async fn a_message_of_a_hook_does_not_make_changes_the_agents() {
    let world = World::new([Reply::new([write_call("a.txt", "one")]), Reply::text("done")]).await;
    let world = world.set("hooks", gate("Notification", ""));
    world.write("a.txt", "original");
    let agent = world.free_agent().await;
    agent.prompt("go").await;
    appears(&world.path("began")).await;
    world.write("a.txt", "from the user");
    world.write("go", "");
    agent.close().await;
    let moved = agent.move_to(&prompt_entry(&agent, "go"), true).unwrap();
    assert!(moved.restored.is_empty() && moved.skipped.len() == 1, "{moved:?}");
    assert_eq!(world.read("a.txt").unwrap(), "from the user");
}

/// The model knows only what it saw on the other day.
#[tokio::test]
async fn what_the_user_wrote_between_two_days_is_not_replaced() {
    let read = |path: &str| call("read", json!({"path": path}));
    let world = World::new([
        Reply::new([read("read.txt"), write_call("own.txt", "agent\n")]),
        Reply::text("Good night."),
        Reply::new([write_call("read.txt", "agent\n"), write_call("own.txt", "agent 2\n")]),
        Reply::new([read("read.txt"), read("own.txt")]),
        Reply::new([write_call("read.txt", "agent\n"), write_call("own.txt", "agent 2\n")]),
        Reply::text("Now I know."),
    ])
    .await;
    world.write("read.txt", "one\n");
    let agent = world.free_agent().await;
    assert_eq!(agent.prompt("look").await, Outcome::Done);
    let path = agent.session().path().unwrap().to_owned();
    agent.close().await;
    drop(agent);
    world.write("read.txt", "one\nof the user\n");
    world.write("own.txt", "agent\nand the user\n");

    let mut options = world.options(Session::open(&path).unwrap());
    options.mode = Some(Mode::BypassPermissions);
    let agent = Agent::start(options).await.unwrap();
    assert_eq!(agent.prompt("go on").await, Outcome::Done);
    let refused = world.input(3);
    assert_eq!(refused.matches("changed on disk since you last saw it").count(), 2, "{refused}");
    let found = world.input(4);
    assert!(found.contains("one\nof the user") && found.contains("agent\nand the user"), "{found}");
    // After another look, it knows what it does.
    assert_eq!(world.read("read.txt").as_deref(), Some("agent\n"));
    assert_eq!(world.read("own.txt").as_deref(), Some("agent 2\n"));
}

/// The new session has nothing to do with the files of the one before.
#[tokio::test]
async fn a_new_session_does_not_take_files_for_its_own() {
    let world = World::new([
        Reply::new([write_call("a.txt", "agent\n")]),
        Reply::text("Written."),
        Reply::new([bash("touch begun; until [ -e go ]; do sleep 0.1; done")]),
        Reply::text("Waited."),
    ])
    .await;
    let agent = world.free_agent().await;
    agent.prompt("write").await;
    agent.new_session().await.unwrap();
    let work = async {
        appears(&world.path("begun")).await;
        world.write("a.txt", "agent\nand the user\n");
        world.write("go", "");
    };
    tokio::join!(agent.prompt("wait"), work);
    let session = agent.session();
    let changes = session.entries().iter();
    let changes = changes.filter(|entry| matches!(entry.kind, EntryKind::FileChange { .. }));
    assert_eq!(changes.count(), 0);
}

#[tokio::test]
async fn a_prompt_during_a_switch_goes_to_the_new_session() {
    let world = World::new([Reply::text("first answer"), Reply::text("second answer")]).await;
    let world = world.set("hooks", gate("SessionEnd", ""));
    let agent = world.free_agent().await;
    agent.prompt("the first task").await;
    let old = agent.session().path().unwrap().to_owned();
    let switching = agent.clone();
    let switch = tokio::spawn(async move { switching.new_session().await });
    appears(&world.path("began")).await;

    agent.send("the second task", When::Later);
    assert!(agent.move_to("x", false).unwrap_err().to_string().contains("working"));
    assert!(agent.new_session().await.unwrap_err().to_string().contains("working"));
    world.write("go", "");
    switch.await.unwrap().unwrap();
    assert_eq!(agent.wait().await, Outcome::Done);
    let new = agent.session().path().unwrap().to_owned();
    assert_eq!(prompts(&agent.session()), ["the second task"]);
    assert!(!world.api.calls()[1].transcript().contains("the first task"));
    agent.close().await;
    drop(agent);
    assert_eq!(prompts(&Session::open(&old).unwrap()), ["the first task"]);
    assert_eq!(prompts(&Session::open(&new).unwrap()), ["the second task"]);
    world.check_history();
}

#[tokio::test]
async fn a_session_catches_up_once_it_can_be_saved() {
    let world = World::new([Reply::text("one"), Reply::text("two"), Reply::text("three")]).await;
    // Something is in the way of the folder.
    let folder = world.home.path().join("sessions");
    std::fs::write(&folder, "").unwrap();
    let agent = world.free_agent().await;
    let mut events = agent.subscribe();
    agent.prompt("first").await;
    agent.prompt("second").await;
    std::fs::remove_file(&folder).unwrap();
    agent.prompt("third").await;
    let mut notices = Vec::new();
    while let Ok(event) = events.try_recv() {
        if let AgentEvent::Notice { level, text } = event {
            notices.push((level, text));
        }
    }
    let levels: Vec<Level> = notices.iter().map(|(level, _)| *level).collect();
    assert_eq!(levels, [Level::Error, Level::Info], "{notices:?}");
    assert!(notices[0].1.contains("cannot be saved: cannot create"), "{notices:?}");

    let path = agent.session().path().unwrap().to_owned();
    agent.close().await;
    drop(agent);
    let session = Session::open(&path).unwrap();
    assert_eq!(prompts(&session), ["first", "second", "third"]);
    assert!(session.context().prefix.is_some() && session.damaged_lines == 0);
}

#[tokio::test]
async fn a_compaction_that_nobody_waits_for_stops() {
    let world = World::new([Reply::text("one"), Reply::Hang(Vec::new()), Reply::text("two")]).await;
    let agent = world.agent().await;
    agent.prompt("go").await;
    let mut events = agent.subscribe();
    let work = tokio::spawn({
        let agent = agent.clone();
        async move { agent.compact(None).await }
    });
    until(&mut events, |event| matches!(event, AgentEvent::RunStart)).await;
    agent.send("in between", When::Later);
    // Or the next prompt would get the reply that never ends.
    while world.api.calls().len() < 2 {
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    work.abort();
    let end = until(&mut events, |event| matches!(event, AgentEvent::RunEnd { .. })).await;
    let AgentEvent::RunEnd { outcome, unsent } = end else { unreachable!() };
    assert_eq!((outcome, unsent.len()), (Outcome::Aborted, 1));
    assert_eq!(agent.prompt("again").await, Outcome::Done);
    assert_eq!(prompts(&agent.session()), ["go", "again"]);
    world.check_history();
}

#[tokio::test]
async fn a_crash_during_a_compaction_loses_nothing() {
    let world = World::new([
        Reply::text("I looked at everything."),
        Reply::text("SUMMARY of the work"),
        Reply::text("on it"),
    ])
    .await;
    let world = world.set("hooks", gate("SessionStart", "compact"));
    let agent = world.free_agent().await;
    agent.prompt("a long task").await;
    let path = agent.session().path().unwrap().to_owned();
    let compacting = agent.clone();
    let compaction = tokio::spawn(async move { compacting.compact(None).await });
    appears(&world.path("began")).await;

    // If the program ended now, this is what would be left.
    let copy = path.with_file_name("killed.jsonl");
    std::fs::copy(&path, &copy).unwrap();
    let left = Session::open(&copy).unwrap();
    assert_eq!(prompts(&left), ["a long task"]);
    assert_eq!(left.context().messages.last().unwrap().text(), "I looked at everything.");

    world.write("go", "");
    compaction.await.unwrap().unwrap();
    agent.close().await;
    drop(agent);
    let session = Session::open(&path).unwrap();
    assert_eq!(origins(&session), [Origin::Context, Origin::Summary]);
    let agent = Agent::start(world.options(session)).await.unwrap();
    agent.prompt("go on").await;
    assert!(world.api.calls()[2].transcript().contains("SUMMARY of the work"));
    world.check_history();
}

#[tokio::test]
async fn the_output_of_a_command_waits_for_its_place() {
    let world = World::new([
        Reply::text("I see."),
        Reply::text("SUMMARY"),
        Reply::new([bash("touch began; sleep 60")]),
        Reply::text("ok"),
    ])
    .await;
    let world = world.set("hooks", gate("PreCompact", ""));
    let agent = world.free_agent().await;
    // Nothing is there yet that it could be added to.
    agent.shell("echo before everything", false).await;
    assert!(agent.session().entries().is_empty());
    agent.prompt("look").await;
    let expected = [Origin::Context, Origin::Shell, Origin::Prompt];
    assert_eq!(origins(&agent.session()), expected);

    // It does not make the agent work, also not after a compaction.
    let compacting = agent.clone();
    let compaction = tokio::spawn(async move { compacting.compact(None).await });
    appears(&world.path("began")).await;
    agent.shell("echo during the compaction", false).await;
    world.write("go", "");
    compaction.await.unwrap().unwrap();
    agent.wait().await;
    assert_eq!(world.api.calls().len(), 2);
    assert_eq!(origins(&agent.session()), [Origin::Context, Origin::Summary, Origin::Shell]);

    // Esc does not throw it away.
    std::fs::remove_file(world.path("began")).unwrap();
    let mut events = agent.subscribe();
    agent.send("wait", When::Later);
    appears(&world.path("began")).await;
    agent.shell("echo while it worked", false).await;
    agent.abort();
    let end = until(&mut events, |event| matches!(event, AgentEvent::RunEnd { .. })).await;
    let AgentEvent::RunEnd { outcome, unsent } = end else { unreachable!() };
    assert_eq!((outcome, unsent), (Outcome::Aborted, vec![]));
    agent.prompt("go on").await;
    let seen = world.api.calls()[3].transcript();
    assert!(seen.contains("during the compaction") && seen.contains("while it worked"), "{seen}");
    world.check_history();
}

#[tokio::test]
async fn esc_while_a_hook_decides_gives_waiting_messages_back() {
    let world = World::new([Reply::text("done"), Reply::text("two")]).await;
    let world = world.set("hooks", gate("Stop", ""));
    let agent = world.free_agent().await;
    let mut events = agent.subscribe();
    agent.send("one", When::Later);
    appears(&world.path("began")).await;
    agent.send("two", When::Later);
    agent.abort();
    let end = until(&mut events, |event| matches!(event, AgentEvent::RunEnd { .. })).await;
    let AgentEvent::RunEnd { outcome, unsent } = end else { unreachable!() };
    assert_eq!(outcome, Outcome::Aborted);
    assert_eq!(unsent.iter().map(|input| input.text()).collect::<Vec<_>>(), ["two"]);
    assert_eq!(prompts(&agent.session()), ["one"]);
    assert_eq!(world.api.calls().len(), 1);
}
