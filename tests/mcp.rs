//! MCP servers of every kind, used by the model through the agent.

mod support;

use std::{sync::Arc, time::Duration};

use serde_json::{Value, json};
use support::{
    PATIENCE, Reply, call,
    mcp_server::{Era, HttpServer, run_if_asked, stdio_settings},
    world::{Person, World, answer, until},
};
use vocs_harness::{
    agent::{Agent, AgentEvent, Approval, Level, Outcome, Scope},
    permissions::Mode,
    types::{Message, ResultContent, ToolResult},
};

/// The other tests start this one in a process of its own. By itself it does nothing.
#[test]
fn fake_mcp_server() {
    run_if_asked();
}

fn mcp(input: Value) -> Value {
    call("mcp", input)
}

fn use_tool(name: &str, arguments: Value) -> Value {
    mcp(json!({"tool": format!("fake/{name}"), "arguments": arguments}))
}

/// A world with one server, and a model that makes these calls one after the other.
async fn world(server: Value, calls: impl IntoIterator<Item = Value>) -> World {
    let mut replies: Vec<Reply> = calls.into_iter().map(|call| Reply::new([call])).collect();
    replies.push(Reply::text("done"));
    World::new(replies).await.set("mcpServers", json!({"fake": server}))
}

fn http_settings(server: &HttpServer) -> Value {
    json!({"type": "http", "url": server.url, "headers": {"Authorization": "Bearer sesame"}})
}

fn results(agent: &Agent) -> Vec<ToolResult> {
    let messages = agent.session().context().messages;
    let results = messages.into_iter().filter_map(|message| match message {
        Message::ToolResults { results } => Some(results),
        _ => None,
    });
    results.flatten().collect()
}

fn texts(agent: &Agent) -> Vec<String> {
    results(agent).iter().map(ToolResult::text).collect()
}

/// Finds a tool, calls it, answers a question and sees an error, whatever the server speaks.
async fn check_server(server: Value) {
    let world = world(
        server,
        [
            mcp(json!({"search": "sum of two numbers"})),
            use_tool("add", json!({"a": 2, "b": "3"})),
            use_tool("ask_name", json!({})),
            use_tool("slow", json!({})),
            use_tool("fail", json!({})),
        ],
    )
    .await;
    let person = Person::will_say([]);
    person.answers.lock().unwrap().push_back("Mo".into());
    let agent = world.agent_with(&person, Mode::Default).await;
    let mut events = agent.subscribe();
    agent.mcp().unwrap().settle(PATIENCE).await;
    assert_eq!(agent.prompt("go").await, Outcome::Done);

    let first = world.api.calls()[0].transcript();
    assert!(first.contains("- fake: add, store_note, ask_name, slow, forever"), "{first}");
    assert!(first.contains("Use add for sums."));
    let texts = texts(&agent);
    assert!(texts[0].starts_with("## fake/add\nCalculator: Adds two numbers\nArguments: {"));
    assert_eq!(texts[1..], ["5", "Hello Mo", "finally", "The disk is full"]);
    assert!(results(&agent)[4].is_error);
    let question = person.questions.lock().unwrap()[0].question.clone();
    assert!(question.contains("The MCP server fake asks: What is your name?"), "{question}");

    let mut progress = Vec::new();
    while let Ok(event) = events.try_recv() {
        if let AgentEvent::ToolProgress { text, .. } = event {
            progress.push(text);
        }
    }
    assert_eq!(progress, ["Working (1/2)", "Working (2/2)"]);
    assert_eq!(person.asked().len(), 4, "a search needs no approval, a call does");
    world.check_history();
    agent.close().await;
}

#[tokio::test]
async fn a_modern_server_on_stdio() {
    check_server(stdio_settings(Era::Modern)).await;
}

#[tokio::test]
async fn an_old_server_on_stdio() {
    check_server(stdio_settings(Era::Old)).await;
}

#[tokio::test]
async fn an_old_server_that_ignores_what_it_does_not_know() {
    check_server(stdio_settings(Era::Silent)).await;
}

#[tokio::test]
async fn an_old_server_that_ends_when_it_is_surprised() {
    check_server(stdio_settings(Era::Touchy)).await;
}

#[tokio::test]
async fn a_slow_server_that_got_both_greetings() {
    check_server(stdio_settings(Era::SlowBoth)).await;
}

#[tokio::test]
async fn a_modern_server_over_http() {
    let server = HttpServer::start(Era::Modern).await;
    check_server(http_settings(&server)).await;
    assert_eq!(server.methods()[..2], ["server/discover", "tools/list"]);
    assert!(!server.methods().iter().any(|method| method == "initialize"));
}

#[tokio::test]
async fn an_old_server_over_http() {
    let server = HttpServer::start(Era::Old).await;
    check_server(http_settings(&server)).await;
    let expected = ["server/discover", "initialize", "notifications/initialized", "tools/list"];
    assert_eq!(server.methods()[..4], expected);
    assert_eq!(server.sessions(), 1);
}

#[tokio::test]
async fn approvals_and_rules_name_the_tool_behind_the_call() {
    let note = |text: &str| use_tool("store_note", json!({"text": text}));
    let world = world(
        stdio_settings(Era::Modern),
        [
            note("one"),
            note("two"),
            call("mcp__fake__store_note", json!({"text": "three"})),
            use_tool("slow", json!({})),
            use_tool("add", json!({"a": 1, "b": 1})),
        ],
    )
    .await
    .set("permissions", json!({"deny": ["mcp__fake__slow"], "ask": ["mcp__fake__add"]}));
    let person = Person::will_say([Approval::Always {
        rules: vec!["mcp__fake__store_note".into()],
        scope: Scope::Session,
    }]);
    let agent = world.agent_with(&person, Mode::Default).await;
    agent.prompt("go").await;
    let texts = texts(&agent);
    assert_eq!(texts[..3], ["Noted: one", "Noted: two", "Noted: three"]);
    assert!(texts[3].contains("permission rule mcp__fake__slow"), "{}", texts[3]);
    assert_eq!(texts[4], "2");
    let asked = person.asked.lock().unwrap();
    assert_eq!(asked.len(), 2);
    assert_eq!(asked[0].title, "fake/store_note {\"text\":\"one\"}");
    assert_eq!(asked[0].suggestions, ["mcp__fake__store_note"]);
}

#[tokio::test]
async fn plan_mode_allows_only_what_reads() {
    let world = world(
        stdio_settings(Era::Modern),
        [use_tool("add", json!({"a": 1, "b": 1})), use_tool("store_note", json!({"text": "x"}))],
    )
    .await;
    let person = Person::will_say([]);
    let agent = world.agent_with(&person, Mode::Plan).await;
    agent.prompt("go").await;
    let texts = texts(&agent);
    assert_eq!(texts[0], "2");
    assert!(texts[1].contains("Plan mode is on"), "{}", texts[1]);
    // The server only claims that `add` reads, so the user decides.
    assert_eq!(person.asked().len(), 1);
}

#[tokio::test]
async fn a_server_that_crashed_is_started_again() {
    let world = world(
        stdio_settings(Era::Modern),
        [use_tool("crash", json!({})), use_tool("add", json!({"a": 20, "b": 22}))],
    )
    .await;
    let agent = world.free_agent().await;
    agent.prompt("go").await;
    let texts = texts(&agent);
    assert!(texts[0].contains("the server ended: fatal: out of cheese"), "{}", texts[0]);
    assert!(texts[0].contains("may or may not have taken effect"));
    assert_eq!(texts[1], "42");
}

#[tokio::test]
async fn an_old_http_server_may_forget_the_session() {
    let server = HttpServer::start(Era::Old).await;
    let world = world(http_settings(&server), [use_tool("add", json!({"a": 1, "b": 2}))]).await;
    let agent = world.free_agent().await;
    agent.mcp().unwrap().settle(PATIENCE).await;
    server.forget_session();
    agent.prompt("go").await;
    assert_eq!(texts(&agent), ["3"]);
    assert_eq!(server.sessions(), 2);
}

#[tokio::test]
async fn arguments_can_become_headers() {
    let server = HttpServer::start(Era::Modern).await;
    let world = world(
        http_settings(&server),
        [
            use_tool("where", json!({"region": "eu-1"})),
            use_tool("where", json!({"region": "München"})),
            use_tool("where", json!({})),
            use_tool("broken", json!({"x": 1})),
        ],
    )
    .await;
    let agent = world.free_agent().await;
    agent.prompt("go").await;
    let texts = texts(&agent);
    assert_eq!(texts[..3], ["eu-1", "München", "Done."]);
    assert!(texts[3].contains("no tool \"broken\""), "{}", texts[3]);
}

#[tokio::test]
async fn stopping_a_call_tells_the_server() {
    let log = tempfile::NamedTempFile::new().unwrap();
    let mut settings = stdio_settings(Era::Old);
    settings["env"]["VH_TEST_MCP_LOG"] = json!(log.path());
    let world = world(settings, [use_tool("forever", json!({}))]).await;
    let agent = world.free_agent().await;
    let mut events = agent.subscribe();
    agent.send("go", vocs_harness::agent::When::Later);
    until(&mut events, |event| matches!(event, AgentEvent::ToolStart { .. })).await;
    let logged = |text: &str| std::fs::read_to_string(log.path()).unwrap().contains(text);
    let wait = async |text: &str| {
        for _ in 0..500 {
            if logged(text) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("the server did not get {text}");
    };
    wait("\"forever\"").await;
    agent.abort();
    assert_eq!(agent.wait().await, Outcome::Aborted);
    wait("notifications/cancelled").await;
    assert!(texts(&agent)[0].contains("may or may not have taken effect"));
}

#[tokio::test]
async fn servers_that_do_not_work_are_reported() {
    let server = HttpServer::start(Era::Modern).await;
    let replies = [
        Reply::new([mcp(json!({"search": ""}))]),
        Reply::new([mcp(json!({"tool": "nowhere/x"}))]),
        Reply::text("done"),
    ];
    let world = World::new(replies).await.set(
        "mcpServers",
        json!({
            "gone": {"command": "vh-no-such-program"},
            "locked": {"url": server.url},
            "unset": {"command": "x", "env": {"KEY": "${VH_NO_SUCH_VAR}"}},
            "off": {"command": "vh-no-such-program", "disabled": true},
        }),
    );
    let agent = world.free_agent().await;
    let mut events = agent.subscribe();
    agent.prompt("go").await;
    let first = world.api.calls()[0].transcript();
    for expected in [
        "- gone: not available (cannot start vh-no-such-program",
        "- locked: not available (it wants a sign-in (HTTP 401)",
        "- unset: not available (the environment variable VH_NO_SUCH_VAR is not set)",
    ] {
        assert!(first.contains(expected), "no \"{expected}\" in {first}");
    }
    assert!(!first.contains("- off"));
    let texts = texts(&agent);
    assert!(texts[0].contains("No MCP tool matches") && texts[0].contains("gone is not available"));
    assert!(texts[1].contains("The servers are: gone, locked, unset."), "{}", texts[1]);
    let mut warnings = 0;
    while let Ok(event) = events.try_recv() {
        warnings += usize::from(matches!(event, AgentEvent::Notice { level: Level::Warning, .. }));
    }
    assert!(warnings <= 3);
}

#[tokio::test]
async fn pictures_reach_the_model_and_bad_arguments_are_explained() {
    let world = world(
        stdio_settings(Era::Modern),
        [
            use_tool("picture", json!({})),
            use_tool("add", json!({"a": "x"})),
            use_tool("fail_with_picture", json!({})),
        ],
    )
    .await;
    let agent = world.free_agent().await;
    agent.prompt("go").await;
    let results = results(&agent);
    assert!(matches!(
        results[0].content[..],
        [ResultContent::Text { .. }, ResultContent::Image { .. },]
    ));
    let problem = results[1].text();
    assert!(problem.contains("a and b have to be numbers"), "{problem}");
    assert!(problem.contains("Arguments: {\"type\":\"object\""), "{problem}");
    // The API takes only text from a call that failed.
    let saved = results[2].text();
    let file = saved.strip_prefix("[image/png, saved as ").and_then(|rest| rest.strip_suffix(']'));
    assert!(std::fs::read(file.expect(&saved)).unwrap().starts_with(b"\x89PNG"));
    assert!(results[2].is_error && !results[2].has_images());
    assert_eq!(answer(&agent), "done");
    world.check_history();
}

#[tokio::test]
async fn servers_and_their_tools_can_be_left_out() {
    let calls = || [use_tool("add", json!({"a": 1, "b": 1})), mcp(json!({"search": "note"}))];
    let texts_without = async |name: &str| {
        let world = world(stdio_settings(Era::Modern), calls()).await;
        let mut options = world.options(world.new_session());
        options.mode = Some(Mode::BypassPermissions);
        options.exclude_tools = vec![name.into()];
        let agent = Agent::start(options).await.unwrap();
        agent.prompt("go").await;
        (world.api.calls()[0].has_tool("mcp"), texts(&agent))
    };
    let (_, texts) = texts_without("mcp__fake__add").await;
    assert_eq!(texts[0], "You may not use fake/add.");
    assert!(texts[1].contains("store_note"), "{}", texts[1]);
    let (_, texts) = texts_without("mcp__fake").await;
    assert!(texts[1].contains("No MCP tool matches"), "{}", texts[1]);
    assert!(!texts_without("mcp__*").await.0 && texts_without("mcp__other").await.0);
}

#[tokio::test]
async fn subagents_can_be_limited_to_some_servers() {
    let world = World::new([
        Reply::call("agent", json!({"description": "add", "prompt": "add", "type": "adder"})),
        Reply::new([mcp(json!({"search": "note"})), use_tool("add", json!({"a": 4, "b": 4}))]),
        Reply::text("It is 8."),
        Reply::text("done"),
    ])
    .await
    .set("mcpServers", json!({"fake": stdio_settings(Era::Modern)}));
    let agents = world.home().join("agents");
    std::fs::create_dir_all(&agents).unwrap();
    std::fs::write(
        agents.join("adder.md"),
        "---\nname: adder\ndescription: Adds\ntools: Read, mcp__fake__add\n---\nYou add.",
    )
    .unwrap();
    let agent: Arc<Agent> = Arc::new(world.free_agent().await);
    agent.prompt("go").await;
    let calls = world.api.calls();
    assert!(calls[1].has_tool("mcp") && calls[1].has_tool("read") && !calls[1].has_tool("bash"));
    let input = calls[2].last_input();
    assert!(input.contains("No MCP tool matches") && input.contains('8'), "{input}");
}
