//! `vh acp`, driven over its pipes as an editor would.

mod support;

use std::{process::Stdio, time::Duration};

use serde_json::{Value, json};
use support::{
    PATIENCE, Reply, call,
    mcp_server::{Era, run_if_asked, stdio_settings},
    program::World,
    text,
};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader, Lines},
    process::{Child, ChildStdin, ChildStdout},
};
use vocs_harness::paths::{real_path, to_uri};

/// The other tests start this one in a process of its own. By itself it does nothing.
#[test]
fn fake_mcp_server() {
    run_if_asked();
}

/// An editor.
struct Client {
    child: Child,
    input: ChildStdin,
    lines: Lines<BufReader<ChildStdout>>,
    next: u64,
    /// What arrived and nobody has asked for yet.
    seen: Vec<Value>,
    cwd: Value,
}

impl Client {
    async fn start(world: &World, args: &[&str], capabilities: Value) -> Self {
        let mut all = vec!["acp"];
        all.extend(args);
        let mut child = world.command(&all).stdin(Stdio::piped()).spawn().unwrap();
        let mut client = Self {
            input: child.stdin.take().unwrap(),
            lines: BufReader::new(child.stdout.take().unwrap()).lines(),
            child,
            next: 1,
            seen: Vec::new(),
            cwd: json!(real_path(world.work.path())),
        };
        let params = json!({"protocolVersion": 1, "clientCapabilities": capabilities});
        let answer = client.call("initialize", params).await.unwrap();
        assert_eq!(answer["protocolVersion"], 1);
        client
    }

    async fn write(&mut self, message: Value) {
        self.input.write_all(format!("{message}\n").as_bytes()).await.unwrap();
    }

    async fn notify(&mut self, method: &str, params: Value) {
        self.write(json!({"jsonrpc": "2.0", "method": method, "params": params})).await;
    }

    /// Sends a request and returns its id.
    async fn send(&mut self, method: &str, params: Value) -> u64 {
        let id = self.next;
        self.next += 1;
        let message = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
        self.write(message).await;
        id
    }

    /// Waits for a message. The others are kept.
    #[track_caller]
    fn until<'a>(
        &'a mut self,
        mut fits: impl FnMut(&Value) -> bool + 'a,
    ) -> impl Future<Output = Value> + 'a {
        let caller = std::panic::Location::caller();
        async move {
            let deadline = tokio::time::Instant::now() + PATIENCE;
            while let Ok(line) = tokio::time::timeout_at(deadline, self.lines.next_line()).await {
                let line = line.unwrap().expect("it is still running");
                let message: Value = serde_json::from_str(&line).unwrap();
                assert_eq!(message["jsonrpc"], "2.0");
                if fits(&message) {
                    return message;
                }
                self.seen.push(message);
            }
            panic!("nothing fits at {caller}. This arrived: {:#?}", self.seen);
        }
    }

    #[track_caller]
    fn answer(&mut self, id: u64) -> impl Future<Output = Result<Value, Value>> {
        let answer = self.until(move |message| message["id"] == id && message["method"].is_null());
        async move {
            let mut answer = answer.await;
            match answer.get_mut("error") {
                Some(error) => Err(error.take()),
                None => Ok(answer["result"].take()),
            }
        }
    }

    async fn call(&mut self, method: &str, params: Value) -> Result<Value, Value> {
        let id = self.send(method, params).await;
        self.answer(id).await
    }

    /// Waits for a question of the agent.
    #[track_caller]
    fn asked(&mut self, method: &'static str) -> impl Future<Output = Value> {
        self.until(move |message| message["method"] == method && !message["id"].is_null())
    }

    async fn reply(&mut self, question: &Value, result: Value) {
        self.write(json!({"jsonrpc": "2.0", "id": question["id"], "result": result})).await;
    }

    async fn choose(&mut self, option: &str) -> Value {
        let question = self.asked("session/request_permission").await;
        let outcome = json!({"outcome": {"outcome": "selected", "optionId": option}});
        self.reply(&question, outcome).await;
        question["params"].clone()
    }

    fn place(&self) -> Value {
        json!({"cwd": self.cwd, "mcpServers": []})
    }

    async fn new_session(&mut self) -> String {
        let place = self.place();
        let session = self.call("session/new", place).await.unwrap();
        session["sessionId"].as_str().unwrap().to_owned()
    }

    async fn send_prompt(&mut self, session: &str, words: &str) -> u64 {
        let params = json!({"sessionId": session, "prompt": [{"type": "text", "text": words}]});
        self.send("session/prompt", params).await
    }

    /// One turn without questions. Returns its stop reason.
    async fn prompt(&mut self, session: &str, words: &str) -> String {
        let id = self.send_prompt(session, words).await;
        self.stop_reason(id).await
    }

    #[track_caller]
    fn stop_reason(&mut self, prompt: u64) -> impl Future<Output = String> {
        let answer = self.answer(prompt);
        async move { answer.await.unwrap()["stopReason"].as_str().unwrap().to_owned() }
    }

    /// Takes the updates that arrived, in their order.
    fn updates(&mut self) -> Vec<Value> {
        let (updates, others): (Vec<Value>, Vec<Value>) =
            self.seen.drain(..).partition(|message| message["method"] == "session/update");
        self.seen = others;
        updates.into_iter().map(|mut message| message["params"]["update"].take()).collect()
    }

    /// The text that the client shows after these updates.
    fn said(&mut self) -> String {
        said(&self.updates())
    }

    async fn close(mut self) {
        drop(self.input);
        let status = tokio::time::timeout(PATIENCE, self.child.wait()).await;
        assert!(status.expect("it ends").unwrap().success());
    }
}

fn said(updates: &[Value]) -> String {
    let messages = updates.iter().filter(|update| is(update, "agent_message_chunk"));
    messages.map(|update| update["content"]["text"].as_str().unwrap()).collect()
}

fn is(update: &Value, kind: &str) -> bool {
    update["sessionUpdate"] == kind
}

/// The kinds of updates, each once per row of equal ones.
fn kinds(updates: &[Value]) -> Vec<&str> {
    let mut kinds: Vec<&str> =
        updates.iter().map(|update| update["sessionUpdate"].as_str().unwrap()).collect();
    kinds.dedup();
    kinds
}

fn bash(command: &str) -> Value {
    call("bash", json!({"command": command}))
}

fn write(path: &str, content: &str) -> Reply {
    Reply::call("write", json!({"path": path, "content": content}))
}

#[tokio::test]
async fn a_turn_from_start_to_end() {
    let world = World::new([
        Reply::new([text("Let me look."), bash("echo 42")]),
        Reply::text("It is 42."),
        Reply::text("Again."),
    ])
    .await;
    let mut client = Client::start(&world, &[], json!({})).await;
    let place = client.place();
    let session = client.call("session/new", place).await.unwrap();
    assert!(client.updates().is_empty(), "the client does not know the session yet");
    assert_eq!(session["modes"]["currentModeId"], "default");
    let options = session["configOptions"].as_array().unwrap();
    let ids: Vec<&Value> = options.iter().map(|option| &option["id"]).collect();
    assert_eq!(ids, ["mode", "model", "effort"]);
    assert!(options.iter().all(|option| {
        let choices = option["options"].as_array().unwrap();
        choices.iter().any(|choice| choice["value"] == option["currentValue"])
    }));

    let id = session["sessionId"].as_str().unwrap();
    let prompt = client.send_prompt(id, "\nWhat is it?\nPlease").await;
    let answer = client.answer(prompt).await.unwrap();
    assert_eq!(answer["stopReason"], "end_turn");
    let usage = &answer["usage"];
    let count = |name: &str| usage[name].as_u64().unwrap();
    // The stand-in counts everything that is new as written to the cache.
    assert!(count("cachedWriteTokens") > 0 && count("outputTokens") > 0);
    assert!(count("cachedReadTokens") > 0, "the second call uses the cache of the first one");
    let updates = client.updates();
    assert_eq!(
        kinds(&updates),
        [
            "available_commands_update",
            "session_info_update",
            "agent_thought_chunk",
            "agent_message_chunk",
            "tool_call",
            "usage_update",
            "tool_call_update",
            "agent_thought_chunk",
            "agent_message_chunk",
            "usage_update",
        ]
    );
    assert_eq!(updates[1]["title"], "What is it?");
    assert_eq!(said(&updates), "Let me look.It is 42.");
    let calls: Vec<&Value> =
        updates.iter().filter(|update| !update["toolCallId"].is_null()).collect();
    assert_eq!((&calls[0]["status"], &calls[0]["kind"]), (&json!("pending"), &json!("execute")));
    assert_eq!(calls[1]["title"], "echo 42");
    assert_eq!(calls[1]["rawInput"]["command"], "echo 42");
    let end = calls.last().unwrap();
    assert_eq!(end["status"], "completed");
    assert_eq!(end["content"][0]["content"]["text"].as_str().unwrap().trim(), "42");
    let cost = updates.last().unwrap()["cost"]["amount"].as_f64().unwrap();
    assert!(cost > 0.0);

    // The usage is that of the turn, and the cost that of the session.
    let again = client.send_prompt(id, "Again").await;
    let answer = client.answer(again).await.unwrap();
    assert!(answer["usage"]["outputTokens"].as_u64().unwrap() < count("outputTokens"));
    let updates = client.updates();
    assert!(updates.last().unwrap()["cost"]["amount"].as_f64().unwrap() > cost);
    assert!(!kinds(&updates).contains(&"session_info_update"));
    world.check_history();
    client.close().await;
}

#[tokio::test]
async fn the_client_approves_changes() {
    let world = World::new([
        write("a.txt", "one\n"),
        write("a.txt", "two\n"),
        Reply::call(
            "edit",
            json!({"path": "a.txt", "edits": [{"oldText": "one", "newText": "1"}]}),
        ),
        write("b.txt", "b\n"),
        Reply::text("done"),
        write("c.txt", "c\n"),
    ])
    .await;
    let mut client = Client::start(&world, &[], json!({})).await;
    let session = client.new_session().await;
    let prompt = client.send_prompt(&session, "go").await;

    let asked = client.choose("once").await;
    assert_eq!(asked["sessionId"], session.as_str());
    let shown = &asked["toolCall"];
    assert_eq!((&shown["kind"], &shown["title"]), (&json!("edit"), &json!("Write a.txt")));
    assert_eq!(shown["locations"][0]["path"], json!(real_path(&world.path("a.txt"))));
    assert_eq!(shown["content"][0]["content"]["text"], "This changes a.txt.");
    assert_eq!(
        (&shown["content"][1]["oldText"], &shown["content"][1]["newText"]),
        (&Value::Null, &json!("one\n"))
    );

    let asked = client.choose("decline").await;
    assert_eq!(asked["toolCall"]["content"][1]["oldText"], "one\n");
    let asked = client.choose("session").await;
    assert_eq!(asked["toolCall"]["content"][1]["newText"], "1");
    let names: Vec<&str> =
        asked["options"].as_array().unwrap().iter().map(|o| o["kind"].as_str().unwrap()).collect();
    assert_eq!(names, ["allow_once", "allow_always", "allow_always", "reject_once"]);
    // The last answer covers other files as well.
    assert_eq!(client.stop_reason(prompt).await, "end_turn");
    assert_eq!(std::fs::read_to_string(world.path("a.txt")).unwrap(), "1\n");
    assert!(world.path("b.txt").is_file());
    let updates = client.updates();
    let ends: Vec<&Value> = updates
        .iter()
        .filter(|update| matches!(update["status"].as_str(), Some("completed" | "failed")))
        .collect();
    let states: Vec<&str> = ends.iter().map(|end| end["status"].as_str().unwrap()).collect();
    assert_eq!(states, ["completed", "failed", "completed", "completed"]);
    assert_eq!(ends[2]["content"][0]["type"], "diff");
    assert_eq!(ends[2]["locations"][0]["line"], 1);

    // The dialog closes because the turn was cancelled.
    let mut other = Client::start(&world, &[], json!({})).await;
    let session = other.new_session().await;
    let prompt = other.send_prompt(&session, "go on").await;
    let question = other.asked("session/request_permission").await;
    other.reply(&question, json!({"outcome": {"outcome": "cancelled"}})).await;
    assert_eq!(other.stop_reason(prompt).await, "cancelled");
    assert!(!world.path("c.txt").exists());
    world.check_history();
    client.close().await;
    other.close().await;
}

#[tokio::test]
async fn a_turn_can_be_cancelled_at_any_time() {
    let world = World::new([
        Reply::text("one two three four five six").slowly(Duration::from_millis(300)),
        write("a.txt", "a"),
        Reply::Hang(vec![text("Hm")]),
        Reply::text("Fine."),
    ])
    .await;
    let mut client = Client::start(&world, &[], json!({})).await;
    let session = client.new_session().await;
    let target = json!({"sessionId": session});

    // While text arrives.
    let prompt = client.send_prompt(&session, "count").await;
    client.until(|message| is(&message["params"]["update"], "agent_message_chunk")).await;
    client.notify("session/cancel", target.clone()).await;
    assert_eq!(client.stop_reason(prompt).await, "cancelled");

    // While a question is open. It is taken back.
    let prompt = client.send_prompt(&session, "write").await;
    let question = client.asked("session/request_permission").await;
    client.notify("session/cancel", target.clone()).await;
    let withdrawn = client.until(|message| message["method"] == "$/cancel_request").await;
    assert_eq!(withdrawn["params"]["requestId"], question["id"]);
    assert_eq!(client.stop_reason(prompt).await, "cancelled");

    // Right after the prompt, before the model gets it.
    let calls = world.api.calls().len();
    let prompt = client.send_prompt(&session, "never mind").await;
    client.notify("session/cancel", target).await;
    assert_eq!(client.stop_reason(prompt).await, "cancelled");
    assert!(world.api.calls().len() <= calls + 1);

    // By taking the request back.
    let prompt = client.send_prompt(&session, "think").await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    client.notify("$/cancel_request", json!({"requestId": prompt})).await;
    assert_eq!(client.answer(prompt).await.unwrap_err()["code"], -32800);

    assert!(!world.path("a.txt").exists());
    client.close().await;
}

#[tokio::test]
async fn the_next_prompt_can_come_right_after_a_cancellation() {
    let world = World::new([
        Reply::text("One."),
        Reply::Hang(Vec::new()),
        Reply::text("Two."),
        Reply::Hang(vec![text("Hm")]),
        Reply::text("Three."),
    ])
    .await;
    let mut client = Client::start(&world, &[], json!({})).await;
    let session = client.new_session().await;
    client.prompt(&session, "one").await;

    // The request is gone at once, and the work ends behind it.
    let prompt = client.send_prompt(&session, "/compact").await;
    let began = std::time::Instant::now();
    while world.api.calls().len() < 2 && began.elapsed() < PATIENCE {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    client.notify("$/cancel_request", json!({"requestId": prompt})).await;
    let next = client.send_prompt(&session, "two").await;
    assert_eq!(client.answer(prompt).await.unwrap_err()["code"], -32800);
    assert_eq!(client.stop_reason(next).await, "end_turn");

    let prompt = client.send_prompt(&session, "count").await;
    client.until(|message| is(&message["params"]["update"], "agent_message_chunk")).await;
    client.notify("session/cancel", json!({"sessionId": session})).await;
    let next = client.send_prompt(&session, "three").await;
    assert_eq!(client.stop_reason(prompt).await, "cancelled");
    assert_eq!(client.stop_reason(next).await, "end_turn");
    assert!(world.api.calls()[4].last_input().ends_with("three"));
    world.check_history();
    client.close().await;
}

#[tokio::test]
async fn sessions_go_on_in_another_process() {
    let world = World::new([
        Reply::new([text("Looking."), bash("echo hi")]),
        Reply::text("It says hi."),
        Reply::text("Still here."),
        Reply::text("In a copy."),
    ])
    .await;
    let mut client = Client::start(&world, &["-m", "sonnet:low"], json!({})).await;
    let session = client.new_session().await;
    assert_eq!(client.prompt(&session, "What does it say?").await, "end_turn");
    client.call("session/new", client.place()).await.unwrap();
    client.close().await;

    let mut client = Client::start(&world, &["-m", "opus:high"], json!({})).await;
    let list = client.call("session/list", json!({"cwd": client.cwd})).await.unwrap();
    let [listed] = &list["sessions"].as_array().unwrap()[..] else { panic!("{list}") };
    assert_eq!(
        (&listed["sessionId"], &listed["title"]),
        (&json!(session), &json!("What does it say?"))
    );
    assert!(listed["updatedAt"].as_str().unwrap().ends_with('Z'));
    assert_eq!(client.call("session/list", json!({})).await.unwrap(), list);
    assert_eq!(
        client.call("session/list", json!({"cursor": "100"})).await.unwrap()["sessions"],
        json!([])
    );

    let mut place = client.place();
    place["sessionId"] = session.as_str().into();
    let loaded = client.call("session/load", place.clone()).await.unwrap();
    let model = &loaded["configOptions"][1]["currentValue"];
    assert!(model.as_str().unwrap().contains("sonnet"), "the session keeps its model: {model}");
    assert_eq!(loaded["configOptions"][2]["currentValue"], "low");
    let updates = client.updates();
    assert_eq!(
        kinds(&updates),
        [
            "user_message_chunk",
            "agent_thought_chunk",
            "agent_message_chunk",
            "tool_call",
            "tool_call_update",
            "agent_thought_chunk",
            "agent_message_chunk"
        ],
        "all of it comes before the answer"
    );
    assert_eq!(updates[0]["content"]["text"], "What does it say?");
    assert_eq!(said(&updates), "Looking.It says hi.");

    assert_eq!(client.prompt(&session, "And now?").await, "end_turn");
    let updates = client.updates();
    assert_eq!(kinds(&updates)[..2], ["available_commands_update", "usage_update"]);
    assert_eq!(said(&updates), "Still here.");
    // It is open here, so it goes on where it is. Nothing is shown again.
    client.call("session/resume", place.clone()).await.unwrap();
    assert!(client.updates().is_empty());

    let copy = client.call("session/fork", place.clone()).await.unwrap();
    let copy = copy["sessionId"].as_str().unwrap().to_owned();
    assert_ne!(copy, session);
    assert_eq!(client.prompt(&copy, "Hello?").await, "end_turn");
    assert!(world.api.calls().last().unwrap().transcript().contains("And now?"));
    world.check_history();

    let target = json!({"sessionId": session});
    client.call("session/close", target.clone()).await.unwrap();
    assert_eq!(client.call("session/close", target.clone()).await.unwrap_err()["code"], -32002);
    client.call("session/resume", place.clone()).await.unwrap();
    client.call("session/delete", target).await.unwrap();
    assert_eq!(client.call("session/resume", place).await.unwrap_err()["code"], -32002);
    let list = client.call("session/list", json!({})).await.unwrap();
    assert_eq!(list["sessions"].as_array().unwrap().len(), 1);
    client.close().await;
}

#[tokio::test]
async fn modes_models_and_plans() {
    let world = World::new([
        write("a.txt", "a"),
        Reply::call("exit_plan", json!({"plan": "# Write a file\nJust one."})),
        write("a.txt", "a"),
        Reply::text("done"),
        Reply::call("exit_plan", json!({"plan": "Another one"})),
    ])
    .await;
    let mut client = Client::start(&world, &[], json!({})).await;
    let session = client.new_session().await;
    let set = |id: &str, value: &str| json!({"sessionId": session, "configId": id, "value": value});

    client.call("session/set_mode", json!({"sessionId": session, "modeId": "plan"})).await.unwrap();
    let prompt = client.send_prompt(&session, "write a file").await;
    let asked = client.choose("acceptEdits").await;
    assert_eq!(asked["toolCall"]["kind"], "switch_mode");
    assert_eq!(asked["toolCall"]["content"][0]["content"]["text"], "# Write a file\nJust one.");
    assert_eq!(client.stop_reason(prompt).await, "end_turn");
    assert!(world.path("a.txt").is_file());
    let updates = client.updates();
    let modes: Vec<&Value> = updates
        .iter()
        .filter(|update| is(update, "current_mode_update"))
        .map(|update| &update["currentModeId"])
        .collect();
    assert_eq!(modes, ["plan", "acceptEdits"]);
    // The question belongs to the call that the client already shows.
    let call = &asked["toolCall"]["toolCallId"];
    assert_eq!(
        updates.iter().filter(|u| is(u, "tool_call") && u["toolCallId"] == *call).count(),
        1
    );

    let options = client.call("session/set_config_option", set("mode", "plan")).await.unwrap();
    assert_eq!(options["configOptions"][0]["currentValue"], "plan");
    let options = client.call("session/set_config_option", set("model", "haiku")).await.unwrap();
    let model = options["configOptions"][1]["currentValue"].as_str().unwrap();
    assert!(model.contains("haiku"), "{model}");
    let options = client.call("session/set_config_option", set("effort", "max")).await.unwrap();
    assert_eq!(options["configOptions"][2]["currentValue"], "max");
    for (id, value) in [("mode", "x"), ("model", "no-such-model"), ("effort", "x"), ("color", "x")]
    {
        let error = client.call("session/set_config_option", set(id, value)).await.unwrap_err();
        assert_eq!(error["code"], -32602, "{error}");
    }

    // Whoever wants to change the plan says how with the next prompt.
    let prompt = client.send_prompt(&session, "another").await;
    client.choose("decline").await;
    assert_eq!(client.stop_reason(prompt).await, "end_turn");
    world.check_history();
    client.close().await;
}

#[tokio::test]
async fn questions_reach_the_user_in_the_best_form() {
    let which = json!({
        "question": "Which color?",
        "options": [{"label": "Red", "description": "like roses"}, {"label": "Blue"}],
    });
    let open = json!({"question": "What is your name?"});
    let world = World::new([
        Reply::call("ask_user", which.clone()),
        Reply::call("ask_user", open.clone()),
        Reply::text("Hello Mo"),
        Reply::call("ask_user", which),
        Reply::call("ask_user", open),
        Reply::text("Hello Mo"),
    ])
    .await;
    let mut client = Client::start(&world, &[], json!({"elicitation": {"form": {}}})).await;
    let session = client.new_session().await;
    let prompt = client.send_prompt(&session, "paint").await;
    let question = client.asked("elicitation/create").await;
    let params = &question["params"];
    assert_eq!((&params["mode"], &params["sessionId"]), (&json!("form"), &json!(session)));
    let fields = &params["requestedSchema"]["properties"];
    assert_eq!(fields["answer"]["title"], "Which color?");
    assert_eq!(fields["answer"]["oneOf"][0]["description"], "like roses");
    let green = json!({"action": "accept", "content": {"answer_other": "Green"}});
    client.reply(&question, green).await;
    let question = client.asked("elicitation/create").await;
    client.reply(&question, json!({"action": "accept", "content": {"answer": "Mo"}})).await;
    assert_eq!(client.stop_reason(prompt).await, "end_turn");
    let calls = world.api.calls();
    assert!(calls[1].last_input().contains("The user answered: Green"));
    assert!(calls[2].last_input().contains("The user answered: Mo"));
    client.close().await;

    let mut client = Client::start(&world, &[], json!({})).await;
    let session = client.new_session().await;
    let prompt = client.send_prompt(&session, "paint").await;
    let asked = client.choose("1").await;
    assert_eq!(asked["toolCall"]["title"], "Which color?");
    // This client has no way to ask for text, so the question becomes a message.
    assert_eq!(client.stop_reason(prompt).await, "end_turn");
    assert!(world.api.calls()[4].last_input().contains("The user answered: Blue"));
    assert_eq!(client.said(), "What is your name?");
    assert_eq!(client.prompt(&session, "Mo").await, "end_turn");
    world.check_history();
    client.close().await;
}

const HELPER: &str = r#"
export default (vh) => {
  vh.registerCommand("status", { description: "Says how it is", handler: (_, ctx) => ctx.ui.notify("All well", "warning") });
  vh.registerCommand("nudge", { description: "Sends a message", handler: () => { vh.sendUserMessage("From the extension"); } });
};"#;

#[tokio::test]
async fn slash_commands_work() {
    let world = World::new([
        Reply::text("Reviewed."),
        Reply::text("Nudged."),
        Reply::text("A summary."),
        Reply::text("What is /nothing?"),
    ])
    .await;
    let commands = world.home().join("commands");
    std::fs::create_dir_all(&commands).unwrap();
    std::fs::write(
        commands.join("review.md"),
        "---\ndescription: Reviews a file\nargument-hint: FILE\n---\nReview $ARGUMENTS well.",
    )
    .unwrap();
    std::fs::write(world.path("helper.mjs"), HELPER).unwrap();
    let mut client = Client::start(&world, &["-e", "helper.mjs"], json!({})).await;
    let session = client.new_session().await;
    let update =
        client.until(|message| is(&message["params"]["update"], "available_commands_update")).await;
    let offered = update["params"]["update"]["availableCommands"].as_array().unwrap().clone();
    let names: Vec<&str> = offered.iter().map(|c| c["name"].as_str().unwrap()).collect();
    assert_eq!(names, ["compact", "status", "nudge", "review"]);
    assert_eq!(offered[3]["input"]["hint"], "FILE");

    assert_eq!(client.prompt(&session, "/review a.rs").await, "end_turn");
    assert_eq!(world.api.calls()[0].last_input(), "Review a.rs well.");
    let updates = client.updates();
    assert!(!kinds(&updates).contains(&"user_message_chunk"), "the client knows its own prompt");

    assert_eq!(client.prompt(&session, "/status").await, "end_turn");
    assert_eq!(client.said(), "helper: All well");
    assert_eq!(world.api.calls().len(), 1);

    // The extension sends this message, so the client gets to see it.
    assert_eq!(client.prompt(&session, "/nudge").await, "end_turn");
    let updates = client.updates();
    let echo = updates.iter().find(|update| is(update, "user_message_chunk")).unwrap();
    assert_eq!(echo["content"]["text"], "From the extension");
    assert_eq!(said(&updates), "Nudged.");

    assert_eq!(client.prompt(&session, "/compact keep names").await, "end_turn");
    assert!(world.api.calls()[2].last_input().contains("keep names"));
    assert!(client.said().starts_with("Summarized "));
    // Unknown ones are ordinary text.
    assert_eq!(client.prompt(&session, "/nothing").await, "end_turn");
    assert!(world.api.calls()[3].last_input().ends_with("/nothing"));
    world.check_history();
    client.close().await;
}

#[tokio::test]
async fn refusals_and_failures() {
    let world = World::new([
        Reply::text("Hello."),
        Reply::refusal(vec![text("Well, first")]),
        Reply::text("Better."),
        Reply::error(400, "invalid_request_error", "Your credit balance is too low"),
        Reply::new([bash("echo 1")]),
    ])
    .await;
    let mut client = Client::start(&world, &["--max-turns", "1"], json!({})).await;
    let session = client.new_session().await;
    client.prompt(&session, "hi").await;
    client.updates();
    assert_eq!(client.prompt(&session, "something dark").await, "refusal");
    let said = client.said();
    assert!(said.starts_with("Well, first") && said.contains("taken back"), "{said}");
    assert!(said.contains("This looks risky") && said.contains("taken out"), "{said}");
    assert_eq!(client.prompt(&session, "something nice").await, "end_turn");
    let transcript = world.api.calls().last().unwrap().transcript();
    assert!(transcript.contains("hi") && !transcript.contains("something dark"), "{transcript}");

    let prompt = client.send_prompt(&session, "more").await;
    let error = client.answer(prompt).await.unwrap_err();
    assert_eq!(error["code"], -32603);
    assert!(error["message"].as_str().unwrap().contains("credit balance is too low"), "{error}");
    assert_eq!(error["data"]["usage"]["outputTokens"], 0);

    assert_eq!(client.prompt(&session, "loop").await, "max_turn_requests");
    client.close().await;
}

#[tokio::test]
async fn servers_and_folders_come_from_the_client() {
    let other = tempfile::tempdir().unwrap();
    let file = other.path().join("a.txt");
    std::fs::write(&file, "from the other folder").unwrap();
    let world = World::new([
        Reply::new([
            call("mcp", json!({"tool": "fake/add", "arguments": {"a": 2, "b": 3}})),
            call("read", json!({"path": file})),
        ]),
        Reply::text("done"),
    ])
    .await;
    let settings = stdio_settings(Era::Modern);
    let mut client = Client::start(&world, &[], json!({})).await;
    let place = json!({
        "cwd": client.cwd,
        "additionalDirectories": [other.path()],
        "mcpServers": [{
            "name": "fake",
            "command": settings["command"],
            "args": settings["args"],
            "env": [{"name": "VH_TEST_MCP", "value": settings["env"]["VH_TEST_MCP"]}],
        }],
    });
    let session = client.call("session/new", place).await.unwrap();
    let session = session["sessionId"].as_str().unwrap().to_owned();
    let blocks = json!([
        {"type": "text", "text": "Add what is in "},
        {"type": "resource", "resource": {"uri": to_uri(&world.path("n.txt")), "text": "2 3"}},
    ]);
    let prompt =
        client.send("session/prompt", json!({"sessionId": session, "prompt": blocks})).await;
    // The other folder belongs to the session, so only the server's tool needs an approval.
    let asked = client.choose("once").await;
    assert!(asked["toolCall"]["title"].as_str().unwrap().starts_with("fake/add"), "{asked}");
    assert_eq!(client.stop_reason(prompt).await, "end_turn");
    let calls = world.api.calls();
    assert_eq!(calls[0].last_input(), "<file path=\"n.txt\">\n2 3\n</file>\nAdd what is in @n.txt");
    assert!(calls[1].last_input().starts_with('5'));
    assert!(calls[1].last_input().contains("from the other folder"));
    world.check_history();
    client.close().await;
}

#[tokio::test]
async fn a_subagent_can_ask_as_well() {
    let world = World::new([
        Reply::call("agent", json!({"description": "write it", "prompt": "write a.txt"})),
        write("a.txt", "a"),
        Reply::text("I wrote it."),
        Reply::text("done"),
    ])
    .await;
    let mut client = Client::start(&world, &[], json!({})).await;
    let session = client.new_session().await;
    let prompt = client.send_prompt(&session, "delegate").await;
    let asked = client.choose("once").await;
    let words = asked["toolCall"]["content"][0]["content"]["text"].as_str().unwrap();
    assert!(words.contains("The subagent \"general\" wants to do it."), "{words}");
    assert_eq!(client.stop_reason(prompt).await, "end_turn");
    let updates = client.updates();
    let of = |id: &Value| -> Vec<Value> {
        let own = updates.iter().filter(|update| update["toolCallId"] == *id);
        own.map(|update| update["status"].clone()).collect()
    };
    assert_eq!(of(&asked["toolCall"]["toolCallId"]), ["in_progress", "completed"]);
    let parent = updates.iter().find(|update| update["kind"] == "think").unwrap();
    let progress = updates.iter().filter(|u| u["toolCallId"] == parent["toolCallId"]);
    let shown = progress.map(|u| u["content"][0]["content"]["text"].clone());
    let shown: Vec<Value> = shown.filter(|text| !text.is_null()).collect();
    assert_eq!(shown[0], "Write a.txt");
    assert!(shown.last().unwrap().as_str().unwrap().starts_with("I wrote it."));
    client.close().await;
}

#[tokio::test]
async fn wrong_requests_get_an_answer() {
    let world = World::new([]).await;
    let refused = world.run(&["acp", "--resume", "x"]).await;
    assert_eq!(refused.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&refused.stderr).contains("--resume does not fit here"));

    let mut client = Client::start(&world, &[], json!({})).await;
    client.input.write_all(b"hello\n").await.unwrap();
    let complaint = client.until(|message| message["id"].is_null()).await;
    assert_eq!(complaint["error"]["code"], -32700);
    let mut code = async |method: &str, params: Value| {
        client.call(method, params).await.unwrap_err()["code"].as_i64().unwrap()
    };
    assert_eq!(code("session/dance", json!({})).await, -32601);
    assert_eq!(code("session/new", json!({"cwd": "relative"})).await, -32602);
    assert_eq!(code("session/new", json!({})).await, -32602);
    assert_eq!(code("session/prompt", json!({"sessionId": "x", "prompt": []})).await, -32002);
    assert_eq!(code("session/list", json!({"cursor": "x"})).await, -32602);
    let session = client.new_session().await;
    let empty = json!({"sessionId": session, "prompt": []});
    assert_eq!(client.call("session/prompt", empty).await.unwrap_err()["code"], -32602);
    client.close().await;
}

/// `printf '…' | vh acp`
#[tokio::test]
async fn a_script_gets_the_answers_to_everything_that_it_sends() {
    let world = World::new([]).await;
    for _ in 0..5 {
        let mut child = world.command(&["acp"]).stdin(Stdio::piped()).spawn().unwrap();
        let params = json!({"protocolVersion": 1, "clientCapabilities": {}});
        let first = json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": params});
        let second = json!({"jsonrpc": "2.0", "id": 2, "method": "session/list", "params": {}});
        let mut input = child.stdin.take().unwrap();
        input.write_all(format!("{first}\n{second}\n").as_bytes()).await.unwrap();
        drop(input);
        let output = tokio::time::timeout(PATIENCE, child.wait_with_output()).await;
        let output = output.expect("it ends").unwrap();
        let answers = String::from_utf8(output.stdout).unwrap();
        let answers = answers.lines().map(|line| serde_json::from_str::<Value>(line).unwrap());
        let mut ids: Vec<u64> = answers.filter_map(|answer| answer["id"].as_u64()).collect();
        ids.sort_unstable();
        assert_eq!((ids, output.status.code()), (vec![1, 2], Some(0)));
    }
}

#[cfg(unix)]
#[tokio::test]
async fn a_signal_ends_the_server_and_its_commands() {
    let command = "while sleep 0.1; do echo x >> alive.txt; done";
    let world = World::new([Reply::call("bash", json!({"command": command}))]).await;
    let mut client = Client::start(&world, &["--yolo"], json!({})).await;
    let session = client.new_session().await;
    client.send_prompt(&session, "go").await;
    let size = || std::fs::metadata(world.path("alive.txt")).map_or(0, |data| data.len());
    let began = std::time::Instant::now();
    while size() == 0 && began.elapsed() < PATIENCE {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    // SAFETY: sending a signal has no preconditions.
    unsafe { libc::kill(client.child.id().unwrap() as i32, libc::SIGTERM) };
    let ended = tokio::time::timeout(PATIENCE, client.child.wait()).await;
    assert!(ended.expect("it ends").unwrap().success());
    let before = size();
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(before > 0 && before == size());
}

#[tokio::test]
async fn an_untrusted_project_is_mentioned_in_the_first_turn() {
    let world = World::new([Reply::text("Hello.")]).await;
    let project = world.path(".vocs-harness");
    std::fs::create_dir(&project).unwrap();
    std::fs::write(project.join("settings.json"), r#"{"permissions": {"allow": ["Bash"]}}"#)
        .unwrap();
    let mut client = Client::start(&world, &[], json!({})).await;
    let session = client.new_session().await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(client.prompt(&session, "hi").await, "end_turn");
    let said = client.said();
    assert!(
        said.contains("you have not trusted this folder") && said.ends_with("Hello."),
        "{said}"
    );

    let capabilities = json!({"session": {"notices": {}}});
    let mut client = Client::start(&world, &[], capabilities).await;
    client.new_session().await;
    let notice = client.until(|message| is(&message["params"]["update"], "notice")).await;
    assert_eq!(notice["params"]["update"]["severity"], "warning");
    client.close().await;
}
