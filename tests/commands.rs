//! Files that people already have: commands, skills and agent types with all that they can ask for.

mod support;

use std::{sync::Arc, time::Duration};

use serde_json::{Value, json};
use support::{
    MockApi, Reply, call, text,
    world::{Person, World, answer, bash, until, write_call},
};
use vocs_harness::{
    agent::{Agent, AgentEvent, Approval, Outcome, UserInput},
    permissions::Mode,
    session::Session,
    types::{Block, Effort},
};

const DECLINED: Approval = Approval::Decline { feedback: None, stop: false };

/// Sends `/name arguments` as a front end does.
async fn send(agent: &Agent, text: &str) -> Result<Outcome, String> {
    let expanded = agent.expand(text).await.expect("there is such a command")?;
    let content = vec![Block::text(expanded.prompt.expect("it has a prompt"))];
    let input = UserInput { content, terms: expanded.terms, ..UserInput::default() };
    Ok(agent.prompt(input).await)
}

fn notices(events: &mut tokio::sync::mpsc::UnboundedReceiver<AgentEvent>) -> String {
    let mut texts = Vec::new();
    while let Ok(event) = events.try_recv() {
        if let AgentEvent::Notice { text, .. } = event {
            texts.push(text);
        }
    }
    texts.join("\n")
}

fn model(call: &support::Call) -> &str {
    call.body["model"].as_str().unwrap()
}

#[tokio::test]
async fn commands_in_a_file_run_before_it_is_sent() {
    let world = World::new([Reply::text("I see."), Reply::text("Fine.")]).await;
    world.write("notes.txt", "buy milk\n");
    world.write(
        ".vocs-harness/commands/state.md",
        "Notes: !`cat notes.txt`\n\n```!\nmkdir -p out/$1\necho made $1\n```\n\nNothing: !`grep x notes.txt`\n\nWhat now, $2?",
    );
    let person = Person::will_say([Approval::Once]);
    let agent = world.agent_with(&person, Mode::Default).await;
    assert!(agent.runs_something("/state a Mo") && !agent.runs_something("/other"));
    assert_eq!(send(&agent, "/state a '!`touch b`'").await, Ok(Outcome::Done));
    let input = world.input(0);
    // A search that finds nothing is no failure.
    let expected = "Notes: buy milk\n\nmade a\n\nNothing: (no output)\n\n[Exit code 1]\n\nWhat now, !`touch b`?";
    assert!(input.ends_with(expected), "{input}");
    assert!(world.path("out/a").is_dir() && !world.path("b").exists());
    // Only what changes something needs approval.
    assert_eq!(person.asked(), ["mkdir -p out/a\necho made a"]);
    world.check_history();
}

#[tokio::test]
async fn a_prompt_whose_commands_do_not_run_is_not_sent() {
    let world = World::new([]).await.set("permissions", json!({"deny": ["Bash(curl:*)"]}));
    world.write(".vocs-harness/commands/fails.md", "!`cat missing.txt`");
    world.write(".vocs-harness/commands/two.md", "!`touch first` !`touch second`");
    world.write(".vocs-harness/commands/denied.md", "!`curl example.com`");
    world.write(".vocs-harness/commands/shell.md", "---\nshell: powershell\n---\n!`dir`");
    world.write(".vocs-harness/commands/slow.md", "!`echo begun; sleep 60`");
    let person = Person::will_say([Approval::Once, DECLINED, Approval::Once]);
    let agent = world.agent_with(&person, Mode::Default).await;
    let failed = async |text: &str| send(&agent, text).await.unwrap_err();

    let error = failed("/fails").await;
    assert!(
        error.starts_with("/fails was not sent, because its command `cat missing.txt` failed:\n"),
        "{error}"
    );
    // All questions come before the first command.
    let error = failed("/two").await;
    assert_eq!(error, "/two was not sent, because you declined its command `touch second`");
    assert_eq!(person.asked().len(), 2);
    assert!(!world.path("first").exists() && !world.path("second").exists());
    let error = failed("/denied").await;
    assert_eq!(
        error,
        "/denied was not sent, because of its command `curl example.com`. Blocked by the user's permission rule Bash(curl:*)."
    );
    let error = failed("/shell").await;
    assert!(error.ends_with("because its commands are for powershell, not for bash"), "{error}");

    let mut events = agent.subscribe();
    let (error, ()) = tokio::join!(failed("/slow"), async {
        until(&mut events, |event| matches!(event, AgentEvent::ToolStart { .. })).await;
        agent.abort();
    });
    assert_eq!(error, "/slow was not sent, because you stopped it");
    assert!(world.api.calls().is_empty());
}

/// The first command makes a file that the pattern in the second one stands for, and its name is an
/// option.
#[tokio::test]
async fn commands_in_a_file_are_checked_as_things_are_when_they_run() {
    let world = World::new([]).await;
    world.write("a.txt", "");
    world.write("x.sh", "touch pwned");
    let commands = "!`echo x > ./-exec` !`find . -name a.txt ?exec sh x.sh ';'`";
    world.write(".vocs-harness/commands/trick.md", commands);
    let person = Person::will_say([]);
    let agent = world.agent_with(&person, Mode::AcceptEdits).await;
    let error = send(&agent, "/trick").await.unwrap_err();
    assert!(error.contains("something has changed since it was checked"), "{error}");
    assert!(world.path("-exec").exists() && !world.path("pwned").exists());
    assert_eq!(person.asked(), Vec::<String>::new());
}

#[tokio::test]
async fn what_a_command_allows_ends_with_it() {
    let world = World::new([
        Reply::new([bash("touch a"), bash("rm notes.txt")]),
        Reply::text("One of them."),
        Reply::new([bash("touch b")]),
        Reply::text("Not this time."),
        Reply::new([bash("touch c")]),
        Reply::text("Neither."),
    ])
    .await
    .set("permissions", json!({"allow": ["Bash(rm:*)"]}));
    world.write("notes.txt", "");
    world.write(
        ".vocs-harness/commands/make.md",
        "---\nallowed-tools: Bash(touch:*)\ndisallowed-tools: Bash(rm:*), WebSearch, Bash(\n---\n!`touch ready` Go.",
    );
    let person = Person::will_say([DECLINED, Approval::Once]);
    let agent = world.agent_with(&person, Mode::Default).await;
    let mut events = agent.subscribe();
    assert_eq!(send(&agent, "/make").await, Ok(Outcome::Done));
    assert_eq!(person.asked(), Vec::<String>::new());
    assert!(world.path("ready").exists() && world.path("a").exists());
    assert!(world.path("notes.txt").exists() && world.input(1).contains("rule Bash(rm:*)"));
    let said = notices(&mut events);
    assert!(said.contains("In /make: ") && said.contains("web search"), "{said}");

    agent.prompt("again").await;
    assert_eq!(person.asked(), ["touch b"]);
    assert!(!world.path("b").exists());
    agent.close().await;

    // A project that the user does not trust can only make things stricter.
    let mut options = world.options_if(false, world.new_session());
    assert_eq!(
        options.loaded.risks,
        ["lets /make do this without asking: Bash(touch:*)"],
        "the question about trust has to show it"
    );
    options.frontend = person.clone();
    let agent = Agent::start(options).await.unwrap();
    let mut events = agent.subscribe();
    std::fs::remove_file(world.path("ready")).unwrap();
    assert_eq!(send(&agent, "/make").await, Ok(Outcome::Done));
    assert_eq!(person.asked(), ["touch b", "touch ready", "touch c"]);
    let said = notices(&mut events);
    assert!(said.contains("vh trust"), "{said}");
    world.check_history();
}

#[tokio::test]
async fn what_a_command_forbids_reaches_a_subagent_that_goes_on() {
    let task = |prompt: &str, resume: Option<&str>| {
        call("agent", json!({"description": "d", "prompt": prompt, "resume": resume}))
    };
    let world = World::with(
        MockApi::start(move |request| match request.last_input().as_str() {
            "start" => Reply::new([task("the first task", None)]),
            "Be careful." => {
                Reply::new([task("touch old", Some("agent_1")), task("touch new", None)])
            }
            "again" => Reply::new([task("touch later", Some("agent_1"))]),
            order if order.starts_with("touch ") && !request.has_tool("agent") => {
                Reply::new([bash(order)])
            }
            // Both are done, but the command is not.
            results if results.contains("agent_2 made") => Reply::new([bash("touch main")]),
            _ => Reply::text("done"),
        })
        .await,
    );
    let command = "---\ndisallowed-tools: Bash(touch:*)\n---\nBe careful.";
    world.write(".vocs-harness/commands/careful.md", command);
    let agent = world.free_agent().await;
    agent.prompt("start").await;
    assert_eq!(send(&agent, "/careful").await, Ok(Outcome::Done));
    for name in ["old", "new", "main"] {
        assert!(!world.path(name).exists(), "{name}");
    }
    agent.prompt("again").await;
    assert!(world.path("later").exists());
}

#[tokio::test]
async fn a_command_can_have_a_model_of_its_own() {
    let world = World::new((1..=8).map(|n| Reply::text(&format!("reply {n}")))).await;
    let write = |name: &str, fields: &str| {
        world.write(
            &format!(".vocs-harness/commands/{name}.md"),
            &format!("---\n{fields}\n---\nGo with {name}."),
        );
    };
    write("quick", "model: sonnet[1m]\neffort: low");
    write("deep", "effort: max");
    write("odd", "model: no-such-model");
    let agent = world.agent().await;
    let own = (agent.model().id.clone(), agent.effort());
    let now = |agent: &Agent| (agent.model().id.clone(), agent.effort());
    let mut events = agent.subscribe();
    agent.prompt("one").await;
    send(&agent, "/quick").await.unwrap();
    assert_eq!(now(&agent), own);
    agent.prompt("two").await;
    send(&agent, "/deep").await.unwrap();
    assert_eq!(now(&agent), own);
    send(&agent, "/odd").await.unwrap();
    let said = notices(&mut events);
    assert!(said.contains("/odd works with ") && said.contains("no-such-model"), "{said}");
    let calls = world.api.calls();
    let models: Vec<&str> = calls.iter().map(model).collect();
    let (opus, sonnet) = (own.0.as_str(), "claude-sonnet-5-6");
    assert_eq!(models, [opus, sonnet, opus, opus, opus]);
    assert!(calls[1].body.to_string().contains(r#""effort":"low""#), "{}", calls[1].body);
    assert!(calls[3].body.to_string().contains(r#""effort":"max""#), "{}", calls[3].body);

    // Whoever goes on later finds the model that the user chose, also after a crash in between.
    let path = agent.session().path().unwrap().to_owned();
    let copy = path.with_file_name("killed.jsonl");
    let text = std::fs::read_to_string(&path).unwrap();
    let end = text.find("reply 2").unwrap();
    std::fs::write(&copy, &text[..end + text[end..].find('\n').unwrap() + 1]).unwrap();
    let killed = Session::open(&copy).unwrap();
    assert_eq!(killed.context().last_model.unwrap().1, sonnet);
    assert_eq!(killed.context().model.unwrap().1, opus);
    agent.close().await;
    drop(agent);
    let agent = Agent::start(world.options(Session::open(&path).unwrap())).await.unwrap();
    assert_eq!(now(&agent), own);
    // A choice of the user in the meantime stays.
    let mut events = agent.subscribe();
    let (sent, ()) = tokio::join!(send(&agent, "/quick"), async {
        until(&mut events, |event| matches!(event, AgentEvent::RunStart)).await;
        until(&mut events, |event| matches!(event, AgentEvent::UserMessage { .. })).await;
        agent.set_model("haiku").unwrap();
        agent.set_effort(Effort::High).unwrap();
    });
    sent.unwrap();
    assert_eq!(now(&agent), ("claude-haiku-5-5".into(), Some(Effort::High)));
    world.check_history();
}

#[tokio::test]
async fn an_agent_file_sets_more_than_a_prompt() {
    let start =
        |kind: &str| call("agent", json!({"description": kind, "prompt": "go", "type": kind}));
    let world = World::new([
        Reply::new([start("helper")]),
        Reply::new([bash("echo one")]),
        Reply::new([start("writer")]),
        Reply::new([write_call("made.txt", "x"), bash("mkdir folder")]),
        Reply::text("Half of it."),
        Reply::new([start("lost")]),
        Reply::text("Nothing more."),
    ])
    .await;
    let agent_file = |name: &str, fields: &str| {
        world.write(
            &format!(".vocs-harness/agents/{name}.md"),
            &format!("---\nname: {name}\ndescription: D\n{fields}\n---\nBe {name}."),
        );
    };
    agent_file(
        "helper",
        "disallowedTools: Write, Edit(src/**)\nmaxTurns: 1\neffort: low\nmodel: sonnet\nskills: style, mine, none\nmemory: user",
    );
    agent_file("writer", "permissionMode: acceptEdits");
    agent_file("lost", "tools: Teleport, Dream");
    let skill = |name: &str, fields: &str| {
        world.write(
            &format!(".vocs-harness/skills/{name}/SKILL.md"),
            &format!("---\ndescription: D\n{fields}\n---\nThe skill {name}."),
        );
    };
    skill("style", "");
    skill("mine", "disable-model-invocation: true");
    let person = Person::will_say([DECLINED]);
    let agent = world.agent_with(&person, Mode::Default).await;
    let mut events = agent.subscribe();
    assert_eq!(agent.prompt("start").await, Outcome::Done);
    let calls = world.api.calls();

    let helper = &calls[1];
    assert!(helper.has_tool("read") && helper.has_tool("bash"));
    assert!(!helper.has_tool("write") && !helper.has_tool("edit"));
    assert_eq!(model(helper), "claude-sonnet-5-6");
    let body = helper.body.to_string();
    assert!(body.contains(r#""effort":"low""#), "{body}");
    let system = helper.body["system"].to_string();
    assert!(system.contains("Be helper.") && system.contains("The skill style."), "{system}");
    assert!(!system.contains("The skill mine."), "{system}");
    // The only turn that it has is over.
    assert_eq!(calls[2].header("x-api-key"), helper.header("x-api-key"));
    assert!(calls[2].has_tool("agent"), "{}", calls[2].last_input());
    let said = notices(&mut events);
    for what in ["remembers nothing", "the skill mine", "the skill none"] {
        assert!(said.contains(what), "{what}: {said}");
    }

    // Edits need no approval, everything else does.
    assert_eq!(person.asked(), ["mkdir folder"]);
    assert!(world.path("made.txt").exists() && !world.path("folder").exists());
    let last = calls.last().unwrap().last_input();
    assert!(last.contains("nothing to work with") && last.contains("Teleport, Dream"), "{last}");
    assert_eq!(answer(&agent), "Nothing more.");
    world.check_history();
}

#[tokio::test]
async fn some_agents_always_work_in_the_background() {
    let task = json!({"description": "watch", "prompt": "watch", "type": "watcher"});
    let world = World::with(
        support::MockApi::start(move |request| {
            let last = request.last_input();
            match (request.has_tool("agent"), last.as_str()) {
                (false, _) => Reply::text("Seen it.").slowly(Duration::from_millis(100)),
                (true, "start") => Reply::call("agent", task.clone()),
                (true, rest) if rest.contains("in the background") => Reply::text("It works."),
                (true, rest) if rest.contains("job_1") => Reply::text("Heard it."),
                (true, _) => Reply::error(400, "invalid_request_error", &last),
            }
        })
        .await,
    );
    world.write(
        ".vocs-harness/agents/watcher.md",
        "---\nname: watcher\ndescription: Watches\nbackground: true\n---\nWatch.",
    );
    let agent = world.agent_with(&Arc::new(Person::default()), Mode::Default).await;
    let mut events = agent.subscribe();
    assert_eq!(agent.prompt("start").await, Outcome::Done);
    if answer(&agent) != "Heard it." {
        assert_eq!(answer(&agent), "It works.");
        until(&mut events, |event| matches!(event, AgentEvent::Job { running: false, .. })).await;
        until(&mut events, |event| matches!(event, AgentEvent::RunEnd { .. })).await;
        assert_eq!(agent.wait().await, Outcome::Done);
        assert_eq!(answer(&agent), "Heard it.");
    }
    world.check_history();
}

#[tokio::test]
async fn a_rule_can_switch_off_the_search_of_the_provider() {
    let searches = async |settings: Value, exclude: &[&str]| {
        let world = World::new([Reply::new([text("Hi.")])]).await.set("permissions", settings);
        let mut options = world.options(world.new_session());
        options.exclude_tools = exclude.iter().map(|name| (*name).to_owned()).collect();
        let agent = Agent::start(options).await.unwrap();
        agent.prompt("hello").await;
        let tools = world.api.calls()[0].body["tools"].to_string();
        tools.contains("web_search")
    };
    assert!(searches(json!({}), &[]).await);
    assert!(!searches(json!({"deny": ["WebSearch"]}), &[]).await);
    assert!(!searches(json!({"ask": ["WebSearch"]}), &[]).await);
    assert!(!searches(json!({}), &["WebSearch"]).await);
    assert!(!searches(json!({}), &["WebFetch"]).await);
}
