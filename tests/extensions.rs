//! Extensions in JavaScript, in TypeScript and without any help, used through the agent.
//!
//! These tests need Node.js 22.15 or later.

mod support;

use std::{
    io::{BufRead, Write as _},
    path::Path,
    sync::{Arc, Mutex},
    time::Duration,
};

use serde_json::{Value, json};
use support::{
    Reply, call,
    world::{Person, World, answer, bash, prompt_entry, until, write_call},
};
use vocs_harness::{
    agent::{
        Agent, AgentEvent, Approval, CommandKind, Expanded, Interceptor, Options, Outcome, When,
    },
    config::Settings,
    extensions::{Extensions, Place, Search},
    permissions::Mode,
    session::Session,
    types::{Effort, Message, ToolCall, ToolResult},
};

/// What the user was told, from the very start.
#[derive(Default)]
struct Notices(Mutex<Vec<String>>);

impl Interceptor for Notices {
    fn observe(&self, event: &AgentEvent) {
        if let AgentEvent::Notice { text, .. } = event {
            self.0.lock().unwrap().push(text.clone());
        }
    }
}

impl Notices {
    fn all(&self) -> Vec<String> {
        self.0.lock().unwrap().clone()
    }

    #[track_caller]
    fn has(&self, part: &str) {
        let all = self.all();
        assert!(all.iter().any(|notice| notice.contains(part)), "{part:?} is not in {all:#?}");
    }
}

/// Puts a file where the user keeps extensions.
fn install(world: &World, name: &str, source: &str) {
    let path = world.home().join("extensions").join(name);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, source).unwrap();
}

async fn world(replies: impl IntoIterator<Item = Reply>, name: &str, source: &str) -> World {
    let world = World::new(replies).await;
    install(&world, name, source);
    world
}

/// Starts an agent that may do anything, and returns what it says from the start.
async fn start(world: &World) -> (Agent, Arc<Notices>) {
    start_with(world, |options| options.mode = Some(Mode::BypassPermissions)).await
}

async fn start_with(world: &World, change: impl FnOnce(&mut Options)) -> (Agent, Arc<Notices>) {
    let notices = Arc::new(Notices::default());
    let mut options = world.options(world.new_session());
    options.interceptors.push(notices.clone());
    change(&mut options);
    (Agent::start(options).await.unwrap(), notices)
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

/// Runs a command that only has something to say.
async fn say(agent: &Agent, command: &str) -> String {
    let expanded = agent.expand(command).await.expect("the command exists").unwrap();
    assert_eq!(expanded.prompt, None);
    expanded.message.unwrap_or_default()
}

const GREETER: &str = r#"
import type { ExtensionAPI } from "@earendil-works/pi-coding-agent";
import { Type } from "typebox";
import { greeting } from "./lib/greeting";

interface Params { name: string; times?: number }

export default function (pi: ExtensionAPI) {
  pi.addContext("Greet everyone.");
  pi.registerTool({
    name: "greet",
    description: "Greets someone",
    parameters: Type.Object({
      name: Type.String({ description: "Who" }),
      times: Type.Optional(Type.Integer()),
    }),
    async execute(id: string, params: Params, signal, onUpdate, ctx) {
      onUpdate?.({ content: [{ type: "text", text: "Looking for words" }] });
      const text = greeting(params.name, params.times ?? 1);
      return { content: [{ type: "text", text }], details: { cwd: ctx.cwd, id } };
    },
  });
  pi.registerCommand("welcome", {
    description: "Welcomes someone",
    hint: "NAME",
    handler: async (args: string) => ({ message: "Here we go", prompt: `Welcome ${args}!` }),
  });
}
"#;

#[tokio::test]
async fn an_extension_adds_a_tool_a_command_and_text() {
    let replies = [
        Reply::call("greet", json!({"name": "Mo", "times": "2"})),
        Reply::call("greet", json!({"times": 1})),
        Reply::text("done"),
    ];
    let world = world(replies, "greeter/index.ts", GREETER).await;
    install(
        &world,
        "greeter/lib/greeting.ts",
        "enum Word { Hello = 'Hello' }\n\
         export const greeting = (name: string, times: number): string =>\n\
           Array(times).fill(`${Word.Hello} ${name}`).join(', ');\n",
    );
    let person = Person::will_say([Approval::Once]);
    let agent = world.agent_with(&person, Mode::Default).await;
    let mut events = agent.subscribe();

    let commands = agent.commands();
    let welcome = commands.iter().find(|command| command.name == "welcome").unwrap();
    assert_eq!((welcome.kind, welcome.hint.as_str()), (CommandKind::Extension, "NAME"));
    assert!(agent.runs_something("/welcome Mo"));
    let expanded = agent.expand("/welcome Mo").await.unwrap().unwrap();
    let expected = Expanded {
        message: Some("Here we go".into()),
        prompt: Some("Welcome Mo!".into()),
        terms: None,
    };
    assert_eq!(expanded, expected);

    assert_eq!(agent.prompt(expanded.prompt.unwrap().as_str()).await, Outcome::Done);
    let first = &world.api.calls()[0];
    assert!(first.has_tool("greet"));
    let transcript = first.transcript();
    assert!(transcript.contains("<extension name=\"greeter\">\nGreet everyone.\n</extension>"));
    assert!(transcript.ends_with("Welcome Mo!"), "{transcript}");

    let results = results(&agent);
    assert_eq!(results[0].text(), "Hello Mo, Hello Mo");
    let details = results[0].details.as_ref().unwrap();
    assert_eq!(details["id"], json!(results[0].tool_use_id));
    assert!(Path::new(details["cwd"].as_str().unwrap()).is_absolute());
    assert!(results[1].is_error && results[1].text().contains("\"name\" is missing"));
    assert_eq!(person.asked().len(), 1, "a tool that can change something needs approval");
    until(&mut events, |event| {
        matches!(event, AgentEvent::ToolProgress { text, .. } if text == "Looking for words")
    })
    .await;
    world.check_history();
    agent.close().await;
}

/// Windows does not start a script by itself, and the example in the manual has one.
#[tokio::test]
async fn an_extension_can_run_a_script() {
    let source = r#"export default (vh) => vh.registerTool({
        name: "deploy",
        description: "Deploys",
        parameters: { type: "object", properties: { version: { type: "string" } } },
        async execute(id, params, signal) {
            const { code, stdout } = await vh.exec("./deploy.sh", [params.version], { signal });
            return `${code}: ${stdout.trim()}`;
        },
    });"#;
    let deploy = Reply::call("deploy", json!({"version": "1.2 beta"}));
    let world = world([deploy, Reply::text("done")], "deploy.js", source).await;
    world.write("deploy.sh", "#!/bin/sh\necho \"version $1\"\nexit 3\n");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::Permissions::from_mode(0o755);
        std::fs::set_permissions(world.path("deploy.sh"), mode).unwrap();
    }
    let (agent, _) = start(&world).await;
    assert_eq!(agent.prompt("go").await, Outcome::Done);
    assert_eq!(texts(&agent), ["3: version 1.2 beta"]);
}

#[tokio::test]
async fn an_extension_can_stop_and_change_calls() {
    let guard = r#"
    export default (vh) => {
      vh.on("tool_call", (event) => {
        if (event.toolName !== "bash") return;
        const { command } = event.input;
        if (command.includes("secret")) return { block: true, reason: "that is secret" };
        if (command.includes("ask")) return { permission: "ask" };
        if (command.includes("fine")) return { permission: "allow" };
        if (command.includes("change")) event.input.command = "echo other";
        if (command.includes("confuse")) throw new Error("what is this");
      });
    };"#;
    let calls = [
        bash("echo secret"),
        bash("echo ask"),
        bash("echo fine > fine.txt"),
        bash("echo change"),
        bash("echo confuse"),
    ];
    let world = world([Reply::new(calls), Reply::text("done")], "guard.mjs", guard).await;
    let person = Person::will_say([]);
    let agent = world.agent_with(&person, Mode::Default).await;
    agent.prompt("go").await;

    let texts = texts(&agent);
    assert_eq!(texts[0], "A hook blocked this call: that is secret");
    assert_eq!(texts[1], "ask");
    assert_eq!(world.read("fine.txt").as_deref(), Some("fine\n"));
    assert_eq!(texts[3], "other");
    // It could not say whether the call is good, so the call must not run.
    assert!(texts[4].starts_with("A hook blocked this call:"), "{}", texts[4]);
    assert!(texts[4].ends_with("what is this"), "{}", texts[4]);
    assert_eq!(person.asked(), ["echo ask"]);
    agent.close().await;
}

#[tokio::test]
async fn an_extension_can_change_results_and_messages() {
    let editor = r#"
    export default (vh) => {
      vh.on("tool_result", (event) => {
        if (event.toolName !== "bash") return;
        const [{ text }] = event.content;
        return { content: [{ type: "text", text: text.toUpperCase() }], isError: true };
      });
      vh.on("input", (event, ctx) => {
        if (event.text === "ping") {
          ctx.ui.notify("pong");
          return { action: "handled" };
        }
        if (event.text === "bad") return { block: true, reason: "mind your words" };
        if (event.text.startsWith("?")) return { action: "transform", text: `${event.text.slice(1)}?` };
      });
      vh.on("before_agent_start", ({ systemPrompt }) => ({ systemPrompt: `${systemPrompt}\nBe brief.` }));
    };"#;
    let replies = [Reply::new([bash("echo hello")]), Reply::text("done"), Reply::text("again")];
    let world = world(replies, "editor.mjs", editor).await;
    let (agent, notices) = start(&world).await;

    assert_eq!(agent.prompt("ping").await, Outcome::Done);
    notices.has("editor: pong");
    let blocked = agent.prompt("bad").await;
    assert!(matches!(blocked, Outcome::Stopped { .. }), "{blocked:?}");
    notices.has("The message was not sent: mind your words");
    assert!(world.api.calls().is_empty());

    agent.prompt("?why").await;
    let first = world.api.calls()[0].transcript();
    assert!(first.contains("why?") && !first.contains("?why"), "{first}");
    let result = results(&agent).remove(0);
    assert_eq!((result.text().as_str(), result.is_error), ("HELLO", true));

    agent.prompt("more").await;
    let all = world.api.calls()[2].transcript();
    assert_eq!(all.matches("Be brief.").count(), 1, "once is enough: {all}");
    world.check_history();
    agent.close().await;
}

const KEEPER: &str = r#"
export default (vh) => {
  let started = 0;
  vh.on("session_start", () => { started += 1; });
  vh.registerCommand("count", {
    async handler() {
      const count = ((await vh.getState()) ?? 0) + 1;
      await vh.setState(count);
      return `${count}`;
    },
  });
  vh.registerCommand("mark", { handler: (args) => vh.appendEntry("mark", args).then(() => {}) });
  vh.registerCommand("marks", {
    handler(_, ctx) {
      const marks = ctx.sessionManager.getBranch().filter((entry) => entry.customType === "mark");
      const said = ctx.sessionManager.getEntries().filter((entry) => entry.message?.role === "assistant");
      return `${marks.map((entry) => entry.data)} ${said.length} ${started}`;
    },
  });
};"#;

#[tokio::test]
async fn data_goes_back_in_time_with_the_conversation() {
    let world = world([Reply::text("1"), Reply::text("2")], "keeper.mjs", KEEPER).await;
    let agent = world.free_agent().await;
    assert_eq!(say(&agent, "/count").await, "1");
    say(&agent, "/mark a").await;
    agent.prompt("one").await;
    assert_eq!(say(&agent, "/count").await, "2");
    say(&agent, "/mark b").await;
    agent.prompt("two").await;
    assert_eq!(say(&agent, "/count").await, "3");
    assert_eq!(say(&agent, "/marks").await, "a,b 2 1");

    agent.move_to(&prompt_entry(&agent, "one"), false).unwrap();
    assert_eq!(say(&agent, "/marks").await, "a 2 1");
    assert_eq!(say(&agent, "/count").await, "2");

    agent.new_session().await.unwrap();
    assert_eq!(say(&agent, "/count").await, "1");
    assert_eq!(say(&agent, "/marks").await, " 0 2");
    agent.close().await;
}

#[tokio::test]
async fn tools_can_come_later() {
    let source = r#"
    const tool = (name) => ({
      name,
      description: "Says its name",
      parameters: { type: "object", properties: {} },
      readOnly: true,
      execute: () => name,
    });
    export default (vh) => {
      vh.on("session_start", async () => {
        await new Promise((resolve) => setTimeout(resolve, 200));
        vh.registerTool(tool("early"));
      });
      vh.registerCommand("add", { handler: () => vh.registerTool(tool("late")) });
      vh.registerCommand("only", { handler: (names) => vh.setActiveTools(names.split(" ")) });
    };"#;
    let replies = [
        Reply::call("early", json!({})),
        Reply::text("one"),
        Reply::text("two"),
        Reply::new([call("late", json!({})), call("early", json!({}))]),
        Reply::text("three"),
    ];
    let world = world(replies, "tools.mjs", source).await;
    let (agent, notices) = start(&world).await;
    let mut events = agent.subscribe();
    agent.prompt("go").await;
    assert!(world.api.calls()[0].has_tool("early"), "the first request waits for it");

    say(&agent, "/add").await;
    until(&mut events, |event| matches!(event, AgentEvent::CommandsChanged)).await;
    notices.has("began without these tools: late");
    agent.prompt("more").await;
    assert!(!world.api.calls()[2].has_tool("late"), "a conversation keeps its tools");

    agent.new_session().await.unwrap();
    say(&agent, "/only late read").await;
    agent.prompt("again").await;
    assert!(world.api.calls()[3].has_tool("late"));
    let texts = texts(&agent);
    assert_eq!(texts[0], "late");
    assert_eq!(texts[1], "A hook blocked this call: tools has switched off this tool");
    world.check_history();
    agent.close().await;
}

#[tokio::test]
async fn an_extension_that_ends_is_started_again() {
    let source = r#"
    const tool = (name, execute) => ({ name, description: name, parameters: { type: "object" }, execute });
    export default (vh) => {
      vh.registerTool(tool("crash", () => { throw Object.assign(new Error("no"), {}); }));
      vh.registerTool(tool("die", () => { setImmediate(() => { throw new Error("out of memory"); }); return new Promise(() => {}); }));
      vh.registerTool(tool("live", () => "still here"));
    };"#;
    let mut replies = vec![Reply::call("crash", json!({}))];
    for _ in 0..4 {
        replies.push(Reply::call("die", json!({})));
        replies.push(Reply::call("live", json!({})));
    }
    replies.push(Reply::text("done"));
    let world = world(replies, "fragile.mjs", source).await;
    let (agent, notices) = start(&world).await;
    agent.prompt("go").await;

    let results = results(&agent);
    let texts: Vec<String> = results.iter().map(ToolResult::text).collect();
    assert_eq!(texts[0], "no");
    let lost = "The extension fragile, which has this tool, gave no answer: it ended: out of memory. The call may or may not have taken effect.";
    assert_eq!(texts[1..7], [lost, "still here", lost, "still here", lost, "still here"]);
    assert_eq!(texts[7], lost);
    assert!(texts[8].contains("it ended too often"), "{}", texts[8]);
    assert!(results[8].is_error);
    notices.has("The extension fragile ended: out of memory. It starts again when needed.");
    assert_eq!(answer(&agent), "done");

    agent.reload().await.unwrap();
    assert!(agent.tool_names().contains(&"live".to_owned()));
    agent.close().await;
}

#[tokio::test]
async fn problems_do_not_keep_the_agent_from_starting() {
    let world = world([Reply::text("fine")], "broken.ts", "export default (vh: ) => {};").await;
    install(&world, "number.mjs", "export default 5;");
    install(&world, "early.mjs", "throw new Error('not today');");
    install(&world, "missing.mjs", "import 'left-pad'; export default () => {};");
    install(
        &world,
        "names.mjs",
        "export default (vh) => {
           vh.registerTool({ name: 'bad name', parameters: { type: 'object' } });
           vh.registerShortcut('ctrl+k', {});
           vh.on('user_bash', () => {});
           vh.registerCommand('fails', () => { throw new Error('try later'); });
           vh.on('agent_start', () => { throw new Error('bad day'); });
         };",
    );
    install(&world, "notes.txt", "not an extension");
    let (agent, notices) = start_with(&world, |options| {
        options.extensions.push("nowhere.mjs".into());
    })
    .await;
    for part in [
        "The extension broken is off: it ended:",
        "The extension number is off: its default export has to be a function",
        "The extension early is off: not today",
        "The extension missing is off: Cannot find package 'left-pad'",
        "The extension names: the tool \"bad name\" was left out",
        "The extension names: registerShortcut, the event user_bash do not work in vh",
        "nowhere.mjs is off: there is no such file",
    ] {
        // The first one can fail in more than one way, depending on the version of Node.js.
        let part = part.trim_end_matches(" it ended:");
        notices.has(part);
    }
    assert_eq!(notices.all().len(), 7, "{:#?}", notices.all());

    let mut events = agent.subscribe();
    let failed = agent.expand("/fails").await.unwrap().unwrap_err();
    assert_eq!(failed, "/fails failed: try later");
    agent.prompt("hi").await;
    assert_eq!(answer(&agent), "fine");
    until(&mut events, |event| {
        matches!(event, AgentEvent::Notice { text, .. }
            if text == "names: its handler for agent_start failed: bad day")
    })
    .await;
    agent.close().await;
}

/// What extensions of pi do most, with the packages that come with pi.
const FROM_PI: &str = r#"
import { StringEnum } from "@earendil-works/pi-ai";
import {
  type ExtensionAPI, isToolCallEventType, truncateHead, DEFAULT_MAX_BYTES, createBashTool,
} from "@mariozechner/pi-coding-agent";
import { Text, Key, matchesKey } from "@earendil-works/pi-tui";
import { Type, type Static } from "@sinclair/typebox";

const Params = Type.Object({
  action: StringEnum(["list", "add"] as const),
  items: Type.Array(Type.Union([Type.String(), Type.Number()])),
  more: Type.Optional(Type.Record(Type.String(), Type.Boolean())),
});
type Params = Static<typeof Params>;

export default function (pi: ExtensionAPI) {
  const seen: string[] = [];
  for (const name of ["agent_start", "turn_start", "tool_execution_start", "tool_execution_end",
    "message_end", "turn_end", "agent_end"] as const) {
    pi.on(name, async (event) => { seen.push(event.type); });
  }
  pi.on("tool_call", async (event, ctx) => {
    if (isToolCallEventType("write", event) && event.input.path.endsWith(".env")) {
      const ok = await ctx.ui.confirm("Protected", "Write it?");
      if (!ok) return { block: true, reason: "protected" };
    }
  });
  pi.registerTool({
    name: "list",
    label: "List",
    description: "Lists",
    parameters: Params,
    async execute(_id, params: Params, _signal, _onUpdate, ctx) {
      const { content } = truncateHead(params.items.join("\n"), { maxBytes: DEFAULT_MAX_BYTES });
      return { content: [{ type: "text", text: content }], details: {} };
    },
    renderResult: () => new Text("never drawn", 0, 0),
  });
  pi.registerCommand("seen", {
    description: "What happened",
    handler: async (_args, ctx) => ctx.ui.notify(seen.join(" "), "info"),
  });
  pi.registerCommand("bash-tool", {
    description: "Uses something that is missing",
    handler: async (_args, ctx) => { createBashTool(ctx.cwd); },
  });
}
"#;

#[tokio::test]
async fn extensions_of_pi_run_as_they_are() {
    let replies = [
        Reply::new([
            call("list", json!({"action": "list", "items": ["a", 2]})),
            write_call(".env", "x"),
        ]),
        Reply::text("done"),
    ];
    let world = world(replies, "from-pi.ts", FROM_PI).await;
    let person = Person::will_say([]);
    person.answers.lock().unwrap().push_back("No".into());
    let agent = world.agent_with(&person, Mode::AcceptEdits).await;
    agent.prompt("go").await;
    let texts = texts(&agent);
    assert_eq!(texts, ["a\n2", "A hook blocked this call: protected"]);
    let question = person.questions.lock().unwrap()[0].clone();
    assert_eq!(question.question, "from-pi: Protected\nWrite it?");
    assert_eq!(question.options.len(), 2);
    assert_eq!(world.read(".env"), None);

    let mut events = agent.subscribe();
    let before = agent.expand("/seen").await.unwrap().unwrap();
    assert_eq!(before, Expanded::default());
    let notice = until(&mut events, |event| matches!(event, AgentEvent::Notice { .. })).await;
    let AgentEvent::Notice { text, .. } = notice else { unreachable!() };
    let calls = text
        .strip_prefix("from-pi: agent_start message_end turn_start message_end ")
        .and_then(|rest| rest.strip_suffix(" turn_end turn_start message_end turn_end agent_end"));
    let mut calls: Vec<&str> = calls.expect(&text).split(' ').collect();
    let (start, end) = ("tool_execution_start", "tool_execution_end");
    assert_eq!((calls[0], calls[3]), (start, end), "{text}");
    // Both run at the same time, so the rest can come in any order.
    calls.sort_unstable();
    assert_eq!(calls, [end, end, start, start]);
    let failed = agent.expand("/bash-tool").await.unwrap().unwrap_err();
    assert!(failed.contains("createBashTool from @mariozechner/pi-coding-agent does not work"));
    world.check_history();
    agent.close().await;
}

#[tokio::test]
async fn an_extension_can_drive_the_session() {
    let source = r#"
    export default (vh) => {
      vh.registerCommand("go", {
        async handler(args, ctx) {
          await vh.setSessionName("Mine");
          await vh.setMode("plan");
          await vh.setThinkingLevel("high");
          const known = await vh.setModel("claude-sonnet-5-6");
          const unknown = await vh.setModel("nobody/nothing-1");
          await vh.sendMessage({ content: "By the way." }, { deliverAs: "nextTurn" });
          await vh.sendUserMessage("First.");
          await vh.sendUserMessage("Second.", { deliverAs: "followUp" });
          await ctx.waitForIdle();
          return JSON.stringify([known, unknown, ctx.isIdle(), vh.getSessionName(), ctx.model.id, ctx.thinkingLevel]);
        },
      });
      vh.registerCommand("ask", {
        async handler(_, ctx) {
          const colour = await ctx.ui.select("Colour?", ["Red", "Blue"]);
          const name = await ctx.ui.input("Name?");
          const none = await ctx.ui.input("Anything else?");
          const late = await ctx.ui.input("Quick?", "", { timeout: 1 });
          return JSON.stringify([colour, name, none ?? null, late ?? null]);
        },
      });
      vh.registerCommand("shrink", { handler: (_, ctx) => { ctx.compact(); } });
    };"#;
    let world = world(
        [Reply::text("one"), Reply::text("two"), Reply::text("SUMMARY: a talk")],
        "driver.mjs",
        source,
    )
    .await;
    let person = Person::will_say([]);
    person.answers.lock().unwrap().extend(["Blue".to_owned(), "Mo".to_owned()]);
    let agent = world.agent_with(&person, Mode::Default).await;
    let mut events = agent.subscribe();

    let said: Value = serde_json::from_str(&say(&agent, "/go").await).unwrap();
    assert_eq!(said, json!([true, false, true, "Mine", "claude-sonnet-5-6", "high"]));
    assert_eq!((agent.mode(), agent.status().effort), (Mode::Plan, Some(Effort::High)));
    let calls = world.api.calls();
    assert_eq!(calls.len(), 2);
    assert_eq!(calls[0].body["model"], "claude-sonnet-5-6");
    assert!(calls[0].transcript().contains("By the way."));
    assert!(calls[0].transcript().contains("First."));
    assert!(calls[1].last_input().contains("Second."));

    let said: Value = serde_json::from_str(&say(&agent, "/ask").await).unwrap();
    assert_eq!(said, json!(["Blue", "Mo", null, null]));

    say(&agent, "/shrink").await;
    until(&mut events, |event| matches!(event, AgentEvent::CompactionEnd { .. })).await;
    agent.wait().await;
    world.check_history();
    agent.close().await;
}

#[tokio::test]
async fn reload_takes_in_what_changed() {
    let hello =
        |text: &str| format!("export default (vh) => vh.registerCommand('hi', () => '{text}');");
    let world = world([], "hi.mjs", &hello("one")).await;
    let agent = world.free_agent().await;
    assert_eq!(say(&agent, "/hi").await, "one");
    install(&world, "hi.mjs", &hello("two"));
    install(&world, "more.mjs", "export default (vh) => vh.registerCommand('more', () => 'yes');");
    agent.reload().await.unwrap();
    assert_eq!(say(&agent, "/hi").await, "two");
    assert_eq!(say(&agent, "/more").await, "yes");
    std::fs::remove_file(world.home().join("extensions/hi.mjs")).unwrap();
    agent.reload().await.unwrap();
    assert!(agent.expand("/hi").await.is_none());
    agent.close().await;
}

/// A subagent in the background goes on during a reload.
#[tokio::test]
async fn a_guard_is_there_during_a_reload() {
    let guard = r#"
    export default async (vh) => {
      await new Promise((done) => setTimeout(done, 300));
      vh.on("tool_call", () => ({ block: true, reason: "never" }));
    };"#;
    let world = world([], "guard.mjs", guard).await;
    let agent = world.free_agent().await;
    let call = ToolCall { id: "1".into(), name: "bash".into(), input: json!({"command": "ls"}) };
    let calls = async {
        for _ in 0..20 {
            tokio::time::sleep(Duration::from_millis(20)).await;
            let outcome = agent.extensions().before_tool(&call).await;
            assert!(outcome.block.is_some(), "nobody looked at the call");
        }
    };
    let (reloaded, ()) = tokio::join!(agent.reload(), calls);
    reloaded.unwrap();
    agent.close().await;
}

/// Without a session, nothing begins and nothing ends. An extension could commit files when a
/// session ends, for example.
#[tokio::test]
async fn an_ending_needs_a_beginning() {
    let source = r#"
    import { appendFileSync } from "node:fs";
    export default (vh) => {
      const log = (event, ctx) => appendFileSync(`${ctx.cwd}/log.txt`, `${event.type}\n`);
      vh.on("session_start", log);
      vh.on("session_shutdown", log);
    };"#;
    let world = world([], "log.mjs", source).await;
    let work = world.work.path();
    let search = Search::new(&world.home(), work, false, &Settings::default());
    let place = Place::new(world.home(), work.to_owned(), false, Arc::new(Person::default()));
    let (extensions, problems) = Extensions::start(search, place).await;
    assert_eq!((extensions.list().len(), problems.len()), (1, 0));
    extensions.close().await;
    assert_eq!(world.read("log.txt"), None);

    let agent = world.free_agent().await;
    agent.close().await;
    assert_eq!(world.read("log.txt").as_deref(), Some("session_start\nsession_shutdown\n"));
}

// Without any help --------------------------------------------------------------------------------

/// The other tests start this one in a process of its own. By itself it does nothing.
#[test]
fn bare_extension() {
    if std::env::var_os("VH_TEST_EXTENSION").is_some() {
        speak();
    }
}

fn tell(message: Value) {
    let mut out = std::io::stdout().lock();
    // The test runner has printed the start of a line.
    writeln!(out, "\n{message}").unwrap();
    out.flush().unwrap();
}

fn note(line: &str) {
    let mut file = std::fs::File::options().create(true).append(true).open("notes.txt").unwrap();
    writeln!(file, "{line}").unwrap();
}

/// An extension as someone would write it in a language of their own.
fn speak() {
    let mut lines = std::io::stdin().lock().lines();
    let mut waiting = None;
    while let Some(Ok(line)) = lines.next() {
        let message: Value = serde_json::from_str(&line).unwrap();
        let params = &message["params"];
        let result = match message["method"].as_str().unwrap_or_default() {
            "initialize" => {
                assert_eq!(params["protocol"], 1);
                json!({
                    "tools": [
                        {"name": "echo", "description": "Says it again", "readOnly": true, "inputSchema": {
                            "type": "object", "properties": {"text": {"type": "string"}},
                        }},
                        {"name": "wait", "description": "Never ends"},
                    ],
                    "commands": [{"name": "model", "description": "Says the model"}],
                    "hooks": ["tool_call"],
                    "events": ["session", "tool_end", "run_end"],
                    "context": "I am here.",
                })
            }
            "tool/call" if params["name"] == "wait" => {
                note("waits");
                waiting = Some(message["id"].clone());
                continue;
            }
            "tool/call" => {
                let progress = json!({"callId": params["callId"], "text": "half"});
                tell(json!({"jsonrpc": "2.0", "method": "tool/progress", "params": progress}));
                json!({"content": params["input"]["text"]})
            }
            "command/run" => {
                tell(json!({"jsonrpc": "2.0", "id": "q", "method": "session/state"}));
                // The answer is the next thing that comes, as nothing else happens now.
                let answer: Value = serde_json::from_str(&lines.next().unwrap().unwrap()).unwrap();
                assert_eq!(answer["id"], "q");
                json!({"message": answer["result"]["model"]})
            }
            "hook/tool_call" => json!({"block": params["input"]["text"] == "no", "reason": "no"}),
            "event" => {
                note(params["type"].as_str().unwrap());
                continue;
            }
            "$/cancel" => {
                assert_eq!(Some(&params["requestId"]), waiting.as_ref());
                note("cancelled");
                continue;
            }
            "shutdown" => {
                note("bye");
                json!({})
            }
            // It is fine not to know `sync`.
            _ => {
                let error = json!({"code": -32601, "message": "Method not found"});
                tell(json!({"jsonrpc": "2.0", "id": message["id"], "error": error}));
                continue;
            }
        };
        tell(json!({"jsonrpc": "2.0", "id": message["id"], "result": result}));
    }
}

fn bare_settings() -> Value {
    json!([{
        "name": "bare",
        "command": std::env::current_exe().unwrap(),
        "args": ["--exact", "bare_extension", "--nocapture"],
        "env": {"VH_TEST_EXTENSION": "1"},
    }])
}

#[tokio::test]
async fn any_program_can_be_an_extension() {
    let replies = [
        Reply::call("echo", json!({"text": "hello"})),
        Reply::call("echo", json!({"text": "no"})),
        Reply::call("wait", json!({})),
    ];
    let world = World::new(replies).await.set("extensions", bare_settings());
    let (agent, notices) = start(&world).await;
    assert_eq!(notices.all(), Vec::<String>::new());
    assert!(say(&agent, "/model").await.starts_with("anthropic/"));

    let mut events = agent.subscribe();
    agent.send("go", When::Later);
    let progress =
        until(&mut events, |event| matches!(event, AgentEvent::ToolProgress { .. })).await;
    assert!(matches!(progress, AgentEvent::ToolProgress { text, .. } if text == "half"));
    until(
        &mut events,
        |event| matches!(event, AgentEvent::ToolStart { name, .. } if name == "wait"),
    )
    .await;
    while !world.read("notes.txt").is_some_and(|notes| notes.contains("waits")) {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    agent.abort();
    assert_eq!(agent.wait().await, Outcome::Aborted);
    assert!(world.api.calls()[0].transcript().contains("I am here."));
    assert_eq!(texts(&agent)[..2], ["hello", "A hook blocked this call: no"]);

    // Not knowing `sync` was no problem, so nobody complained.
    assert_eq!(notices.all(), Vec::<String>::new());
    agent.close().await;
    let notes = world.read("notes.txt").unwrap();
    let notes: Vec<&str> = notes.lines().collect();
    assert_eq!(notes[..4], ["session", "tool_end", "tool_end", "waits"]);
    let mut end = notes[4..].to_vec();
    assert_eq!(end.pop(), Some("bye"));
    end.sort_unstable();
    assert_eq!(end, ["cancelled", "run_end", "tool_end"]);
}

#[tokio::test]
async fn a_resumed_session_has_its_extensions_back() {
    let world = world([Reply::text("1"), Reply::text("2")], "keeper.mjs", KEEPER).await;
    let agent = world.free_agent().await;
    say(&agent, "/mark a").await;
    say(&agent, "/count").await;
    agent.prompt("one").await;
    let path = agent.session().path().unwrap().to_owned();
    agent.close().await;
    drop(agent);

    let agent = Agent::start(world.options(Session::open(&path).unwrap())).await.unwrap();
    assert_eq!(say(&agent, "/marks").await, "a 1 1");
    assert_eq!(say(&agent, "/count").await, "2");
    agent.prompt("two").await;
    world.check_history();
    agent.close().await;
}
