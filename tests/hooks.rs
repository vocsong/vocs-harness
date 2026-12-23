//! Hook scripts written for Claude Code, run by the agent as a whole.

mod support;

use std::{
    sync::Arc,
    time::{Duration, Instant},
};

use serde_json::{Value, json};
use support::{
    MockApi, Reply, call,
    world::{Person, World, answer, bash, until, write_call},
};
use vocs_harness::{
    agent::{AgentEvent, Approval, Level, Outcome},
    permissions::Mode,
    session::Session,
};

/// Keeps what a hook gets on stdin.
const RECORD: &str = "input=$(cat); printf '%s\\n' \"$input\" >> log";

/// What the hooks with [`RECORD`] got, for one event.
fn recorded(world: &World, event: &str) -> Vec<Value> {
    let log = world.read("log").unwrap_or_default();
    let all = log.lines().map(|line| serde_json::from_str::<Value>(line).unwrap());
    all.filter(|input| input["hook_event_name"] == event).collect()
}

fn hook(command: impl Into<String>) -> Value {
    json!([{"hooks": [{"type": "command", "command": command.into()}]}])
}

/// A hook that prints JSON.
fn says(answer: &Value) -> Value {
    hook(format!("echo '{answer}'"))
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
    let mut events = agent.subscribe();
    assert_eq!(agent.prompt("clean up").await, Outcome::Done);
    let is_told = "A hook wants the agent to go on: run the tests";
    until(&mut events, |event| matches!(event, AgentEvent::Notice { text, .. } if text == is_told))
        .await;
    assert!(world.api.calls()[0].transcript().contains("It is Monday."));
    assert!(world.input(1).contains("A hook blocked this call: No deleting here"));
    assert!(world.input(2).contains("A hook wants you to go on: run the tests"));
    assert_eq!(answer(&agent), "Now I am done.");
    world.check_history();
}

#[tokio::test]
async fn a_hook_can_answer_for_the_user_but_not_against_a_rule() {
    let world = World::new([
        Reply::new([bash("touch one")]),
        Reply::new([bash("touch two")]),
        Reply::text("done"),
    ])
    .await;
    let answer = json!({"hookSpecificOutput": {"permissionDecision": "allow"}}).to_string();
    let hook = json!({"type": "command", "command": format!("echo '{answer}'")});
    let world = world
        .set("hooks", json!({"PreToolUse": [{"hooks": [hook]}]}))
        .set("permissions", json!({"ask": ["Bash(touch two)"]}));
    let person = Person::will_say([Approval::Decline { feedback: None, stop: false }]);
    let agent = world.agent_with(&person, Mode::Default).await;
    agent.prompt("go").await;
    assert_eq!(person.asked(), ["touch two"]);
    assert!(world.path("one").exists() && !world.path("two").exists());
}

#[tokio::test]
async fn hooks_see_a_call_and_its_result_and_change_both() {
    let world = World::new([
        Reply::new([bash("echo secret")]),
        Reply::new([bash("echo no >&2; exit 3")]),
        Reply::new([write_call("a.txt", "x\n")]),
        Reply::text("done"),
    ])
    .await;
    let specific = |answer: Value| says(&json!({"hookSpecificOutput": answer}));
    let mut before = specific(json!({
        "updatedInput": {"command": "echo changed"},
        "additionalContext": "about the call",
    }));
    before[0]["hooks"][0]["if"] = "Bash(echo secret)".into();
    let mut after = specific(json!({
        "updatedToolOutput": {"stdout": "hidden", "stderr": ""},
        "additionalContext": "about the result",
    }));
    after[0]["matcher"] = "Bash".into();
    after.as_array_mut().unwrap().extend(hook(RECORD).as_array().unwrap().clone());
    let world = world.set(
        "hooks",
        json!({"PreToolUse": before, "PostToolUse": after, "PostToolUseFailure": hook(RECORD)}),
    );
    let agent = world.free_agent().await;
    assert_eq!(agent.prompt("go").await, Outcome::Done);

    let added = |text: &str| format!("[A hook of the user adds]\n{text}");
    let expected = ["hidden", &added("about the call"), &added("about the result")].join("\n");
    assert_eq!(world.input(1), expected);
    let [first, write] = &recorded(&world, "PostToolUse")[..] else { panic!("two calls worked") };
    assert_eq!(first["tool_name"], "Bash");
    assert_eq!(first["tool_input"], json!({"command": "echo changed"}));
    assert_eq!(first["tool_response"]["stdout"], "changed");
    assert_eq!(first["permission_mode"], "bypassPermissions");
    assert_eq!(first["session_id"], agent.session().id());
    assert!(first["tool_use_id"].is_string() && first["duration_ms"].is_u64());
    assert!(first["effort"]["level"].is_string() && first["agent_id"].is_null());
    assert_eq!(write["tool_name"], "Write");
    assert!(write["tool_response"]["filePath"].as_str().unwrap().ends_with("a.txt"));

    let failed = recorded(&world, "PostToolUseFailure");
    assert_eq!(failed.len(), 1);
    assert_eq!(failed[0]["error"], "no\n\n[Exit code 3]");
    assert_eq!(failed[0]["is_interrupt"], false);
    world.check_history();
}

#[tokio::test]
async fn a_hook_can_answer_a_permission_request() {
    let calls = ["touch one", "touch two", "touch three", "touch four"];
    let replies = calls.iter().map(|command| Reply::new([bash(command)]));
    let replies: Vec<Reply> = replies.chain([Reply::text("done")]).collect();
    let world = World::new(replies).await;
    let decide = |answer: Value| json!({"hookSpecificOutput": {"decision": answer}}).to_string();
    let allow = decide(json!({"behavior": "allow"}));
    let change = decide(json!({"behavior": "allow", "updatedInput": {"command": "touch 2"}}));
    let deny = decide(json!({"behavior": "deny", "message": "not that one"}));
    world.write(
        "decide.sh",
        &format!(
            "input=$(cat); printf '%s\\n' \"$input\" >> log\ncase \"$input\" in\n*one*) echo '{allow}';;\n*two*) echo '{change}';;\n*three*) echo '{deny}';;\nesac\n"
        ),
    );
    let world = world.set("hooks", json!({"PermissionRequest": hook("bash decide.sh")}));
    let person = Arc::new(Person::default());
    let agent = world.agent_with(&person, Mode::Default).await;
    agent.prompt("go").await;
    // The person only has to decide what the hook leaves open.
    assert_eq!(person.asked(), ["touch four"]);
    assert!(world.path("one").exists() && world.path("2").exists());
    assert!(!world.path("two").exists() && !world.path("three").exists());
    assert_eq!(world.input(3), "A hook blocked this call: not that one");
    let requests = recorded(&world, "PermissionRequest");
    assert_eq!(requests.len(), 4);
    assert_eq!(requests[0]["permission_suggestions"][0]["rules"][0]["toolName"], "Bash");
    assert!(requests[0]["tool_use_id"].is_null());
    world.check_history();
}

#[tokio::test]
async fn a_hook_can_approve_when_nobody_is_there() {
    let world = World::new([
        Reply::new([bash("touch one")]),
        Reply::new([bash("touch two")]),
        Reply::text("done"),
    ])
    .await;
    let answer = json!({"hookSpecificOutput": {"decision": {"behavior": "allow"}}});
    let world = world
        .set("hooks", json!({"PermissionRequest": says(&answer)}))
        .set("permissions", json!({"ask": ["Bash(touch two)"]}));
    let agent = world.agent().await;
    agent.prompt("go").await;
    assert!(world.path("one").exists() && !world.path("two").exists());
    assert!(world.input(2).contains("matches the ask rule Bash(touch two)"));
}

#[tokio::test]
async fn a_hook_can_end_the_run() {
    let world = World::new([Reply::new([bash("echo hi")])]).await;
    let answer = json!({"continue": false, "stopReason": "that is enough"});
    let world = world.set("hooks", json!({"PostToolUse": says(&answer)}));
    let agent = world.free_agent().await;
    let outcome = agent.prompt("go").await;
    assert_eq!(outcome, Outcome::Stopped { reason: "that is enough".into() });
}

#[tokio::test]
async fn a_hook_cannot_keep_the_agent_from_stopping_forever() {
    let world = World::with(MockApi::start(|_| Reply::text("I am done.")).await);
    let block = json!({"decision": "block", "reason": "go on"});
    let mut stop = hook(RECORD);
    stop.as_array_mut().unwrap().extend(says(&block).as_array().unwrap().clone());
    let world = world.set("hooks", json!({"Stop": stop}));
    let agent = world.free_agent().await;
    let mut events = agent.subscribe();
    assert_eq!(agent.prompt("go").await, Outcome::Done);
    assert_eq!(world.api.calls().len(), 9);
    until(
        &mut events,
        |event| matches!(event, AgentEvent::Notice { text, .. } if text.contains("8 times in a row")),
    )
    .await;
    let seen = recorded(&world, "Stop");
    assert_eq!(seen[0]["last_assistant_message"], "I am done.");
    assert_eq!(
        (&seen[0]["stop_hook_active"], &seen[1]["stop_hook_active"]),
        (&json!(false), &json!(true))
    );
    assert_eq!(seen[0]["background_tasks"], json!([]));
    world.check_history();
}

#[tokio::test]
async fn subagents_have_hooks_of_their_own() {
    let explore = json!({"description": "Look", "prompt": "look", "type": "explore"});
    let world = World::new([
        Reply::new([call("agent", explore)]),
        Reply::new([bash("ls")]),
        Reply::text("found it"),
        Reply::text("ok"),
    ])
    .await;
    let start = json!({"hookSpecificOutput": {"additionalContext": "Mind the gap."}});
    let on = |matcher: &str, mut hook: Value| {
        hook[0]["matcher"] = matcher.into();
        hook[0].clone()
    };
    let world = world.set(
        "hooks",
        json!({
            "SubagentStart": [on("Explore", says(&start)), on("Plan", hook("touch wrong"))],
            "SubagentStop": [on("Explore|Plan", hook(RECORD))],
            "PreToolUse": [on("Agent|Bash", hook(RECORD))],
            "Stop": hook("echo wrong >&2; exit 0"),
        }),
    );
    let agent = world.free_agent().await;
    assert_eq!(agent.prompt("go").await, Outcome::Done);
    assert!(world.api.calls()[1].transcript().contains("Mind the gap."));
    assert!(!world.api.calls()[0].transcript().contains("Mind the gap."));
    assert!(!world.path("wrong").exists());

    let main = agent.session().path().unwrap().to_owned();
    let calls = recorded(&world, "PreToolUse");
    assert_eq!(calls[0]["tool_name"], "Agent");
    assert_eq!(calls[0]["tool_input"]["subagent_type"], "Explore");
    assert!(calls[0]["agent_id"].is_null());
    assert_eq!(
        (&calls[1]["agent_id"], &calls[1]["agent_type"]),
        (&json!("agent_1"), &json!("Explore"))
    );
    let stop = &recorded(&world, "SubagentStop")[0];
    assert_eq!(stop["agent_type"], "Explore");
    assert_eq!(stop["last_assistant_message"], "found it");
    assert_eq!(stop["transcript_path"], json!(main));
    let own = stop["agent_transcript_path"].as_str().unwrap();
    assert!(own.contains("agents") && std::path::Path::new(own).exists());
}

#[tokio::test]
async fn hooks_follow_a_session_from_its_start_to_its_end() {
    let world = World::new([Reply::text("one"), Reply::text("two"), Reply::text("three")]).await;
    let title = json!({"hookSpecificOutput": {
        "sessionTitle": "Login page",
        "additionalContext": "It is Monday.",
    }});
    let mut start = hook(RECORD);
    start.as_array_mut().unwrap().extend(says(&title).as_array().unwrap().clone());
    let mut only_new = hook("touch only-new");
    only_new[0]["matcher"] = "clear".into();
    start.as_array_mut().unwrap().extend(only_new.as_array().unwrap().clone());
    let mut end = hook(RECORD);
    end[0]["hooks"][0]["timeout"] = 30.into();
    let world = world.set("hooks", json!({"SessionStart": start, "SessionEnd": end}));
    let agent = world.free_agent().await;
    assert_eq!(agent.session().name(), Some("Login page"));
    agent.prompt("one").await;
    assert!(world.api.calls()[0].transcript().contains("It is Monday."));
    let path = agent.session().path().unwrap().to_owned();

    agent.fork(None).await.unwrap();
    assert!(!world.path("only-new").exists());
    agent.new_session().await.unwrap();
    assert!(world.path("only-new").exists());
    agent.switch_session(Session::open(&path).unwrap()).await.unwrap();
    // The model knows it already.
    agent.prompt("two").await;
    assert_eq!(world.api.calls()[1].transcript().matches("It is Monday.").count(), 1);
    agent.close().await;

    let all = |event: &str, key: &str| -> Vec<String> {
        let inputs = recorded(&world, event);
        inputs.iter().map(|input| input[key].as_str().unwrap().to_owned()).collect()
    };
    assert_eq!(all("SessionStart", "source"), ["startup", "fork", "clear", "resume"]);
    assert_eq!(all("SessionEnd", "reason"), ["resume", "clear", "resume", "other"]);
    let titles = recorded(&world, "SessionStart");
    assert!(titles[0]["session_title"].is_null() && titles[3]["session_title"] == "Login page");
    world.check_history();
}

#[tokio::test]
async fn a_hook_in_the_background_can_wake_the_agent() {
    let mut replies = vec!["Started.", "I will fix it."].into_iter();
    let api = MockApi::start(move |_| Reply::text(replies.next().unwrap_or("Good."))).await;
    let world = World::with(api);
    let slow = json!([{"hooks": [
        {"type": "command", "command": "until [ -e go ]; do sleep 0.1; done; echo 'the build is broken' >&2; exit 2", "asyncRewake": true},
        {"type": "command", "command": format!("echo '{}'", json!({"systemMessage": "by the way"})), "async": true},
    ]}]);
    let world = world.set("hooks", json!({"UserPromptSubmit": slow}));
    let person = Arc::new(Person::default());
    let agent = world.agent_with(&person, Mode::Default).await;
    let mut events = agent.subscribe();
    assert_eq!(agent.prompt("build").await, Outcome::Done);
    world.write("go", "");
    until(&mut events, |event| matches!(event, AgentEvent::RunEnd { .. })).await;
    // Nobody types anything: what the hook found starts the next run.
    let is_told = "A hook has news for the agent: the build is broken";
    until(&mut events, |event| matches!(event, AgentEvent::Notice { text, .. } if text == is_told))
        .await;
    until(&mut events, |event| matches!(event, AgentEvent::RunEnd { .. })).await;
    assert_eq!(answer(&agent), "I will fix it.");
    let heard = || world.api.calls().last().unwrap().transcript();
    assert!(heard().contains("the build is broken"), "{}", heard());
    // The other one wakes nobody. What it says goes along with the next request.
    let deadline = Instant::now() + Duration::from_secs(30);
    while !heard().contains("by the way") {
        assert!(Instant::now() < deadline, "{}", heard());
        agent.prompt("and now?").await;
    }
    world.check_history();
}

#[tokio::test]
async fn a_failing_guard_lets_nothing_through_if_it_is_set_so() {
    let world = World::new([
        Reply::new([bash("touch one")]),
        Reply::new([bash("touch two")]),
        Reply::text("done"),
    ])
    .await;
    let guard = |rule: &str, on_failure: &str| json!({"type": "command", "command": "exit 9", "if": rule, "onFailure": on_failure});
    let hooks = [guard("Bash(touch one)", "continue"), guard("Bash(touch two)", "block")];
    let world = world.set("hooks", json!({"PreToolUse": [{"hooks": hooks}]}));
    let agent = world.free_agent().await;
    let mut events = agent.subscribe();
    agent.prompt("go").await;
    assert!(world.path("one").exists() && !world.path("two").exists());
    until(
        &mut events,
        |event| matches!(event, AgentEvent::Notice { level: Level::Warning, text } if text.contains("exit code 9")),
    )
    .await;
    assert!(world.input(2).contains("The PreToolUse hook `exit 9` failed: exit code 9."));
}
