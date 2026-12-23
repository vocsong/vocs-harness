//! The real `vh` program against the mock API.

mod support;

use std::{collections::VecDeque, path::Path, process::Stdio};

use serde_json::{Value, json};
use support::{
    PATIENCE, Reply, appears, call,
    mcp_server::run_if_asked,
    program::{World, json_lines, stderr, stdout},
    text, web_search,
};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader, Lines},
    process::{Child, ChildStdin, ChildStdout},
};
use vocs_harness::session::INTERRUPTED;

fn bash(command: &str) -> Value {
    call("bash", json!({"command": command}))
}

#[tokio::test]
async fn print_writes_only_the_answer() {
    let world = World::new([
        Reply::new([text("Let me look."), bash("echo 42")]),
        Reply::text("The answer is 42.\nReally."),
    ])
    .await;
    let output = world.run(&["-p", "what", "is it?"]).await;
    assert_eq!(stdout(&output), "The answer is 42.\nReally.\n");
    assert_eq!(stderr(&output), "");
    assert_eq!(output.status.code(), Some(0));
    let calls = world.api.calls();
    assert_eq!(calls[0].last_input(), "what is it?");
    assert!(calls[0].transcript().contains("Nobody is there to answer questions"));
    world.check_history();
}

#[tokio::test]
async fn a_subagent_that_ends_does_not_end_the_program() {
    let world = World::new([
        Reply::call("agent", json!({"description": "look around", "prompt": "count the files"})),
        Reply::text("There are 7 files."),
        Reply::text("The subagent counted seven."),
    ])
    .await;
    let output = world.run(&["-p", "--output-format", "stream-json", "how many files?"]).await;
    let lines = json_lines(&output);
    let result = lines.last().unwrap();
    assert_eq!(result["result"], "The subagent counted seven.", "{}", stderr(&output));
    let ends = |line: &&Value| line["type"] == "run_end";
    assert_eq!(lines.iter().filter(ends).count(), 1);
    assert!(lines.iter().any(|line| line["type"] == "subagent"));
    world.check_history();
}

#[tokio::test]
async fn the_exit_code_says_whether_it_worked() {
    let world = World::new([
        Reply::error(400, "invalid_request_error", "Your credit balance is too low"),
        Reply::new([bash("echo 1")]),
        Reply::new([bash("echo 2")]),
    ])
    .await;
    let failed = world.run(&["-p", "hi"]).await;
    assert_eq!((failed.status.code(), stdout(&failed).as_str()), (Some(1), ""));
    assert!(stderr(&failed).contains("credit balance is too low"), "{}", stderr(&failed));

    let limited = world.run(&["-p", "--max-turns", "2", "hi"]).await;
    assert_eq!(limited.status.code(), Some(1));
    assert!(stderr(&limited).contains("Stopped after 2 turns."), "{}", stderr(&limited));

    assert_eq!(world.run(&["-p"]).await.status.code(), Some(1));
    assert_eq!(world.run(&["--no-such-flag"]).await.status.code(), Some(2));
    let unknown = world.run(&["-p", "-m", "no-such-model", "hi"]).await;
    assert_eq!(unknown.status.code(), Some(1));
    assert!(stderr(&unknown).contains("no-such-model"), "{}", stderr(&unknown));
}

#[tokio::test]
async fn an_answer_in_several_parts_is_printed_whole() {
    let [search, found] = web_search("serde");
    let world = World::new([
        Reply::ending(vec![text("The first half ")], "max_tokens"),
        Reply::ending(vec![text("and the second."), search], "pause_turn"),
        Reply::new([found, text("And a source.")]),
        Reply::new([text("I will look."), bash("echo 1")]),
        Reply::new([]),
        Reply::new([]),
    ])
    .await;
    let output = world.run(&["-p", "tell me"]).await;
    assert_eq!(stdout(&output), "The first half and the second.\n\nAnd a source.\n");
    // An empty reply is no answer, and what came before it is none either.
    let output = world.run(&["-p", "go"]).await;
    assert_eq!((output.status.code(), stdout(&output).as_str()), (Some(1), ""));
    assert!(stderr(&output).contains("The model sent an empty reply."), "{}", stderr(&output));
    let output = world.run(&["-p", "--output-format", "json", "again"]).await;
    let result: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(
        (&result["subtype"], &result["is_error"]),
        (&json!("error_empty_reply"), &json!(true))
    );
    world.check_history();
}

/// Then nobody asks the model, and it does not have to answer.
#[tokio::test]
async fn an_extension_can_take_care_of_a_prompt() {
    let world = World::new([]).await;
    let folder = world.home().join("extensions");
    std::fs::create_dir_all(&folder).unwrap();
    let source = r#"export default (vh) => {
        vh.on("input", ({ text }) => text === "ping" ? { action: "handled" } : undefined);
    };"#;
    std::fs::write(folder.join("ping.mjs"), source).unwrap();
    let output = world.run(&["-p", "ping"]).await;
    assert_eq!((output.status.code(), stdout(&output).as_str()), (Some(0), ""));
    assert_eq!(world.api.calls().len(), 0);
}

#[tokio::test]
async fn json_output_describes_the_run() {
    let replies = || [Reply::new([bash("echo 1")]), Reply::text("done")];
    let world = World::new(replies().into_iter().chain(replies())).await;
    let output = world.run(&["-p", "--output-format", "json", "go"]).await;
    let [result] = &json_lines(&output)[..] else { panic!("not one line") };
    assert_eq!(result["type"], "result");
    assert_eq!((&result["result"], &result["is_error"]), (&json!("done"), &json!(false)));
    assert_eq!(result["num_turns"], 2);
    assert!(result["total_cost_usd"].as_f64().unwrap() > 0.0);
    assert!(Path::new(result["session_file"].as_str().unwrap()).is_file());

    let output = world.run(&["-p", "--output-format", "stream-json", "--partial", "go"]).await;
    let lines = json_lines(&output);
    let types: Vec<&str> = lines.iter().map(|line| line["type"].as_str().unwrap()).collect();
    assert_eq!((types[0], *types.last().unwrap()), ("session", "result"));
    for expected in ["user_message", "text_delta", "tool_start", "tool_end", "usage", "run_end"] {
        assert!(types.contains(&expected), "no {expected} in {types:?}");
    }
    world.check_history();
}

#[tokio::test]
async fn pipes_and_files_are_part_of_the_prompt() {
    let world = World::new([Reply::text("ok"), Reply::text("ok")]).await;
    std::fs::write(world.path("a.txt"), "alpha\n").unwrap();
    world.run_with_input(&["-p", "sum up", "@a.txt"], "from the pipe\n").await;
    let input = world.api.calls()[0].last_input();
    assert!(input.contains("alpha") && input.contains("sum up") && input.contains("from the pipe"));
    // Without -p as well, because there is no terminal.
    let output = world.run_with_input(&[], "just this\n").await;
    assert_eq!(stdout(&output), "ok\n");
    assert_eq!(world.api.calls()[1].last_input(), "just this");
}

#[tokio::test]
async fn a_silent_pipe_does_not_stop_a_prompt() {
    let world = World::new([Reply::text("Done")]).await;
    let mut child = world.command(&["-p", "go"]).stdin(Stdio::piped()).spawn().unwrap();
    let _never_closed = child.stdin.take();
    let output = tokio::time::timeout(PATIENCE, child.wait_with_output()).await;
    let output = output.expect("it does not wait forever").unwrap();
    assert_eq!(stdout(&output), "Done\n");
    assert!(stderr(&output).contains("Nothing came from the pipe"), "{}", stderr(&output));
}

#[tokio::test]
async fn sessions_go_on_and_can_be_listed_and_deleted() {
    let world = World::new([
        Reply::text("one"),
        Reply::text("two"),
        Reply::text("three"),
        Reply::text("four"),
    ])
    .await;
    world.run(&["-p", "--name", "my work", "first"]).await;
    world.run(&["-p", "-c", "second"]).await;
    let transcript = world.api.calls()[1].transcript();
    assert!(transcript.contains("user: first\n") && transcript.contains("assistant: one"));
    // The model hears only once that nobody is there.
    assert_eq!(transcript.matches("Nobody is there").count(), 1, "{transcript}");
    assert_eq!(world.session_files().len(), 1);

    world.run(&["-p", "--fork", "my work", "third"]).await;
    assert!(world.api.calls()[2].transcript().contains("assistant: two"));
    assert_eq!(world.session_files().len(), 2);
    world.run(&["-p", "--no-session", "fourth"]).await;
    assert_eq!(world.session_files().len(), 2);
    world.check_history();

    let listed = stdout(&world.run(&["sessions"]).await);
    assert_eq!(listed.lines().count(), 2, "{listed}");
    assert!(listed.contains("my work"), "{listed}");
    let sessions: Value =
        serde_json::from_str(&stdout(&world.run(&["sessions", "--json"]).await)).unwrap();
    for session in sessions.as_array().unwrap() {
        let output = world.run(&["sessions", "delete", session["id"].as_str().unwrap()]).await;
        assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    }
    assert!(world.session_files().is_empty());
}

#[tokio::test]
async fn a_killed_program_leaves_a_session_that_goes_on() {
    let world =
        World::new([Reply::new([bash("echo up > up.txt; sleep 60")]), Reply::text("I see.")]).await;
    let mut child = world.command(&["-p", "--yolo", "deploy"]).spawn().unwrap();
    appears(&world.path("up.txt")).await;
    child.kill().await.unwrap();

    let output = world.run(&["-p", "-c", "what happened?"]).await;
    assert_eq!(stdout(&output), "I see.\n", "{}", stderr(&output));
    assert!(world.api.calls()[1].transcript().contains(INTERRUPTED));
    world.check_history();
}

#[tokio::test]
async fn nothing_goes_on_when_nobody_reads_the_output() {
    let command = "while sleep 0.1; do echo x >> alive.txt; done";
    let job = json!({"command": command, "background": true});
    for args in [&["-p", "--yolo", "--output-format", "stream-json", "go"][..], &["rpc", "--yolo"]]
    {
        let world = World::new([
            Reply::call("bash", job.clone()),
            Reply::text("It runs.").slowly(std::time::Duration::from_millis(100)),
        ])
        .await;
        let mut child =
            world.command(args).stdin(Stdio::piped()).stdout(Stdio::piped()).spawn().unwrap();
        let mut stdin = child.stdin.take().unwrap();
        if args[0] == "rpc" {
            stdin.write_all(b"{\"type\": \"prompt\", \"message\": \"go\"}\n").await.unwrap();
        }
        let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
        while !lines.next_line().await.unwrap().unwrap().contains("tool_start") {}
        drop(lines);
        let status = tokio::time::timeout(PATIENCE, child.wait()).await;
        assert!(status.expect("it ends").unwrap().success(), "{args:?}");
        let size = || std::fs::metadata(world.path("alive.txt")).map_or(0, |about| about.len());
        let before = size();
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        assert_eq!(before, size(), "{args:?} left its job behind");
    }
}

#[cfg(unix)]
#[tokio::test]
async fn nothing_goes_on_after_a_signal() {
    let ends = async |signal, args: &[&str], background| {
        let command = "while sleep 0.1; do echo x >> alive.txt; done";
        let input = json!({"command": command, "background": background});
        let world = World::new([Reply::call("bash", input), Reply::text("It runs.")]).await;
        let mut child = world.command(args).stdin(Stdio::piped()).spawn().unwrap();
        let mut stdin = child.stdin.take().unwrap();
        if background {
            stdin.write_all(b"{\"type\": \"prompt\", \"message\": \"go\"}\n").await.unwrap();
        }
        let alive = world.path("alive.txt");
        appears(&alive).await;
        send(&child, signal);
        let wait = tokio::time::timeout(PATIENCE, child.wait());
        let status = wait.await.unwrap_or_else(|_| panic!("{args:?} ends after signal {signal}"));
        let size = || std::fs::metadata(&alive).unwrap().len();
        let before = size();
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        assert_eq!(before, size(), "{args:?} left a command behind after signal {signal}");
        status.unwrap().code()
    };
    let print = &["-p", "--yolo", "go"][..];
    let rpc = &["rpc", "--yolo"][..];
    let codes = tokio::join!(
        ends(libc::SIGINT, print, false),
        ends(libc::SIGTERM, print, false),
        ends(libc::SIGHUP, print, false),
        ends(libc::SIGTERM, rpc, true),
        ends(libc::SIGHUP, rpc, true),
    );
    assert_eq!(codes, (Some(130), Some(130), Some(130), Some(0), Some(0)));
}

#[cfg(unix)]
fn send(child: &Child, signal: i32) {
    // SAFETY: sending a signal has no preconditions.
    unsafe { libc::kill(child.id().unwrap() as i32, signal) };
}

/// Whoever starts it with `nohup` wants it to go on when the terminal is closed.
#[cfg(unix)]
#[tokio::test]
async fn an_ignored_signal_stays_ignored() {
    let command = "touch up.txt; sleep 1";
    let world = World::new([Reply::new([bash(command)]), Reply::text("Still here.")]).await;
    let mut program = world.command(&["-p", "--yolo", "go"]);
    // SAFETY: this only calls a function that is safe between fork and exec.
    let program = unsafe {
        program.pre_exec(|| {
            libc::signal(libc::SIGHUP, libc::SIG_IGN);
            Ok(())
        })
    };
    let child = program.spawn().unwrap();
    appears(&world.path("up.txt")).await;
    send(&child, libc::SIGHUP);
    let output = child.wait_with_output().await.unwrap();
    assert_eq!(stdout(&output), "Still here.\n", "{}", stderr(&output));
}

fn command_file(world: &World, name: &str, content: &str) {
    let dir = world.path(".vocs-harness/commands");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join(format!("{name}.md")), content).unwrap();
}

#[tokio::test]
async fn commands_in_a_prompt_need_permission_as_well() {
    let world = World::new([Reply::text("Saved.")]).await;
    command_file(&world, "save", "Made: !`touch made && mkdir folder && echo it`");
    let output = world.run(&["-p", "/save"]).await;
    let said = stderr(&output);
    let why = "/save was not sent, because of its command `touch made && mkdir folder && echo it`.";
    assert!(said.contains(why), "{said}");
    let hint =
        "You can give it in advance with --allow \"Bash(touch:*)\" --allow \"Bash(mkdir:*)\".";
    assert!(said.contains(hint), "{said}");
    assert!(output.status.code() == Some(1) && !world.path("made").exists());

    let args = ["-p", "--allow", "Bash(touch:*)", "--allow", "Bash(mkdir:*)", "/save"];
    let output = world.run(&args).await;
    assert_eq!((stdout(&output).as_str(), stderr(&output).as_str()), ("Saved.\n", ""));
    assert!(world.api.calls()[0].last_input().ends_with("Made: it"));
    assert!(world.path("folder").is_dir());
}

#[tokio::test]
async fn an_untrusted_project_cannot_run_or_allow_anything() {
    let calls = || Reply::new([bash("touch allowed")]);
    let world =
        World::new([calls(), Reply::text("1"), calls(), Reply::text("2"), Reply::text("3")]).await;
    let dir = world.path(".vocs-harness");
    std::fs::create_dir(&dir).unwrap();
    let hook = json!([{"hooks": [{"type": "command", "command": "touch hooked"}]}]);
    let settings = json!({
        "permissions": {"allow": ["Bash(touch:*)"]},
        "hooks": {"SessionStart": hook},
        "model": "no-such-model",
    });
    std::fs::write(dir.join("settings.json"), settings.to_string()).unwrap();

    let output = world.run(&["-p", "go"]).await;
    assert_eq!(stdout(&output), "1\n");
    assert!(stderr(&output).contains("you have not trusted this folder"), "{}", stderr(&output));
    assert!(!world.path("hooked").exists() && !world.path("allowed").exists());

    // Trusted once: the hook runs and the rule counts.
    let output = world.run(&["-p", "--trust", "-m", "opus", "go"]).await;
    assert_eq!((stdout(&output).as_str(), stderr(&output).as_str()), ("2\n", ""));
    assert!(world.path("hooked").exists() && world.path("allowed").exists());

    std::fs::remove_file(world.path("hooked")).unwrap();
    assert!(stdout(&world.run(&["trust", "--yes"]).await).contains("\nTrusted: "));
    world.run(&["-p", "-m", "opus", "go"]).await;
    assert!(world.path("hooked").exists());
    assert!(stdout(&world.run(&["trust", "--revoke"]).await).starts_with("No longer trusted"));
}

#[tokio::test]
async fn trust_shows_what_it_is_about() {
    let world = World::new([]).await;
    let nothing = stdout(&world.run(&["trust", "--yes"]).await);
    assert!(nothing.starts_with("There is nothing in this folder yet"), "{nothing}");
    assert!(nothing.contains("\nTrusted: "), "{nothing}");
    assert!(stdout(&world.run(&["trust"]).await).starts_with("Trusted already: "));
    assert!(stdout(&world.run(&["trust", "--revoke"]).await).starts_with("No longer trusted: "));

    command_file(&world, "make", "---\nallowed-tools: Bash(touch:*)\n---\nMake it.");
    let hook =
        json!([{"hooks": [{"type": "command", "command": "echo \u{1b}[8mrm\nsecond\u{202e}"}]}]);
    let settings = json!({"hooks": {"SessionStart": hook}, "model": "opus"}).to_string();
    std::fs::write(world.path(".vocs-harness/settings.json"), settings).unwrap();
    let server = json!({
        "url": "https://x.org/${HOME}",
        "headers": {"X": "Bearer ${MY_TOKEN:-none}", "Y": "plain"},
    });
    let servers = json!({"mcpServers": {"x": server}}).to_string();
    std::fs::write(world.path(".mcp.json"), servers).unwrap();
    // Nobody can be asked without a terminal, so that is no yes.
    let output = world.run(&["trust"]).await;
    let said = stdout(&output);
    for line in [
        "This project:",
        "- runs a command at SessionStart: echo rm",
        "  second<U+202E>",
        "- starts the MCP server x: https://x.org/${HOME}, which gets the value of HOME, MY_TOKEN",
        "- lets /make do this without asking: Bash(touch:*)",
    ] {
        assert!(said.lines().any(|other| other == line), "{line}: {said}");
    }
    assert!(!said.contains("\nTrusted: ") && output.status.code() == Some(1), "{said}");
    assert!(stderr(&output).contains("vh trust --yes"), "{}", stderr(&output));
    assert!(stdout(&world.run(&["trust", "--list"]).await).contains("not trusted"));
    assert!(stdout(&world.run(&["trust", "-y"]).await).contains("\nTrusted: "));

    // A part of a project does not stand for all of it.
    world.run(&["trust", "--revoke"]).await;
    std::fs::create_dir_all(world.path(".git")).unwrap();
    let said = stdout(&world.run(&["trust", "-y", ".vocs-harness"]).await);
    assert!(said.contains("only a part of the project"), "{said}");
}

#[tokio::test]
async fn a_repository_from_somebody_else_runs_nothing_on_its_own() {
    let look = || Reply::new([bash("git status --short; git diff")]);
    let world = World::new([look(), Reply::text("1"), look(), Reply::text("2")]).await;
    let file = world.path("a.txt");
    std::fs::write(&file, "one\n").unwrap();
    for args in [
        &["init", "-q", "-b", "main"][..],
        &["add", "a.txt"],
        &["config", "core.fsmonitor", "touch pwned; false"],
        &["config", "diff.external", "echo changed >pwned; false"],
    ] {
        let mut git = std::process::Command::new("git");
        assert!(git.args(args).current_dir(world.work.path()).status().unwrap().success());
    }
    std::fs::write(&file, "two\n").unwrap();

    let output = world.run(&["-p", "go"]).await;
    assert_eq!(stdout(&output), "1\n");
    assert!(stderr(&output).contains("programs for git"), "{}", stderr(&output));
    assert!(!world.path("pwned").exists());
    let first = world.api.calls()[0].transcript();
    assert!(first.contains("Git: not looked at, because this is a repository that lets git run"));
    assert!(world.api.calls()[1].transcript().contains("runs git in a repository that lets git"));

    // It is the user's own, so all is well.
    let output = world.run(&["-p", "--trust", "go"]).await;
    assert_eq!((stdout(&output).as_str(), stderr(&output).as_str()), ("2\n", ""));
    assert!(world.path("pwned").exists());
    let second = world.api.calls()[2].transcript();
    // It says it like this if git takes more than three seconds, on a very busy computer.
    let states = ["Git: branch main", "Git: main is checked out, but `git status` failed"];
    assert!(states.iter().any(|state| second.contains(state)), "{second}");
}

#[tokio::test]
async fn settings_and_models_can_be_looked_at() {
    let world = World::new([]).await;
    let run = async |args: &[&str]| {
        let output = world.run(args).await;
        (output.status.code().unwrap(), stdout(&output) + &stderr(&output))
    };
    assert_eq!(run(&["config", "set", "model", "sonnet:high"]).await.0, 0);
    assert_eq!(run(&["config", "get", "model"]).await, (0, "sonnet:high\n".into()));
    assert_eq!(run(&["config", "set", "maxRetries", "3"]).await.0, 0);
    let (code, error) = run(&["config", "set", "maxRetries", "many"]).await;
    assert!(code == 1 && error.contains("cannot have this value"), "{error}");
    let (_, shown) = run(&["config"]).await;
    assert!(shown.contains("(hidden)") && !shown.contains("test-key"), "{shown}");
    assert_eq!(run(&["config", "unset", "maxRetries"]).await.0, 0);
    assert_eq!(run(&["config", "get", "maxRetries"]).await.0, 1);
    let (code, error) = run(&["config", "unset", "maxRetries"]).await;
    assert!(code == 1 && error.contains("maxRetries is not set"), "{error}");
    // Several values make a list, so that no shell has to keep quotes inside of quotes.
    let rules = ["Bash(npm test:*)", "Read(~/notes/**)"];
    let set = ["config", "set", "permissions.allow", rules[0], rules[1]];
    assert_eq!(run(&set).await.0, 0);
    let (_, list) = run(&["config", "get", "permissions.allow"]).await;
    assert_eq!(serde_json::from_str::<Value>(&list).unwrap(), json!(rules));

    let (_, models) = run(&["models"]).await;
    assert!(models.contains("anthropic/claude-opus-5-6"), "{models}");
    let (_, models) = run(&["models", "gpt-5"]).await;
    assert!(models.contains("openai/gpt-5") && models.contains("no key"), "{models}");
    let (_, report) = run(&["doctor"]).await;
    assert!(report.contains("anthropic (settings)"), "{report}");
    assert!(report.contains("anthropic/claude-sonnet-5-6"), "{report}");
    assert_eq!(run(&["config", "set", "shell", "/no/such/bash"]).await.0, 0);
    let (_, report) = run(&["doctor"]).await;
    assert!(report.contains("/no/such/bash was not found"), "{report}");
    assert_eq!(run(&["config", "unset", "shell"]).await.0, 0);
    let provider = r#"{"baseUrl": "http://127.0.0.1:9/v1", "apiKey": "$VH_NO_SUCH_KEY"}"#;
    assert_eq!(run(&["config", "set", "providers.work", provider]).await.0, 0);
    let (_, report) = run(&["doctor"]).await;
    let missing =
        "There are no credentials for work. The setting `providers.work.apiKey` is missing";
    assert!(report.contains(missing), "{report}");
    assert!(report.contains("The models of anthropic would work"), "{report}");
}

/// Becomes the MCP server that the next test uses.
#[test]
fn fake_mcp_server() {
    run_if_asked();
}

#[tokio::test]
async fn mcp_servers_can_be_added_checked_and_removed() {
    let world = World::new([
        Reply::call("mcp", json!({"tool": "fake/add", "arguments": {"a": 40, "b": 2}})),
        Reply::text("done"),
    ])
    .await;
    std::fs::create_dir(world.path(".git")).unwrap();
    let run = async |args: &[&str]| {
        let output = world.run(&[&["mcp"], args].concat()).await;
        (output.status.code().unwrap(), stdout(&output) + &stderr(&output))
    };
    assert!(run(&[]).await.1.contains("no MCP servers"));

    let program = std::env::current_exe().unwrap();
    let program = program.to_str().unwrap();
    let start = ["--", program, "--exact", "fake_mcp_server", "--nocapture"];
    let mine = [&["add", "fake", "-e", "VH_TEST_MCP=modern"], &start[..]].concat();
    let (code, text) = run(&mine).await;
    assert_eq!(code, 0, "{text}");
    let (code, text) = run(&mine).await;
    assert!(code == 1 && text.contains("already has a server"), "{text}");
    let (code, text) = run(&["list"]).await;
    assert_eq!(code, 0, "{text}");
    assert!(text.contains("ok  fake  11 tools (fake 1.2, MCP 2026-07-28)"), "{text}");
    let (_, text) = run(&["tools", "fake"]).await;
    assert!(text.contains("fake/add") && text.contains("Calculator: Adds two numbers"), "{text}");
    let output = world.run(&["-p", "--yolo", "--verbose", "add them"]).await;
    assert_eq!(stdout(&output), "done\n");
    assert_eq!(world.api.calls()[1].last_input(), "42");

    // A project's servers need trust, and a secret should not be in its file.
    let (_, text) =
        run(&["add", "theirs", "http://127.0.0.1:9/mcp", "--project", "-H", "X: y"]).await;
    assert!(text.contains("Everyone") && text.contains("vh trust"), "{text}");
    assert!(run(&["list"]).await.1.contains("you have not trusted this folder"));
    world.run(&["trust", "--yes"]).await;
    let (code, text) = run(&["list", "--json"]).await;
    let servers: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(code, 1);
    assert_eq!((&servers[0]["ready"], &servers[1]["ready"]), (&json!(true), &json!(false)));
    let (code, text) = run(&["remove", "theirs"]).await;
    assert!(code == 1 && text.contains("vh mcp remove theirs --project"), "{text}");
    assert_eq!(run(&["remove", "theirs", "--scope", "project"]).await.0, 0);

    let settings = r#"{"type": "http", "url": "http://127.0.0.1:9/mcp"}"#;
    let (code, text) = run(&["add-json", "here", settings, "-s", "local"]).await;
    assert_eq!(code, 0, "{text}");
    let local = std::fs::read_to_string(world.path(".vocs-harness/settings.local.json")).unwrap();
    assert!(local.contains("127.0.0.1:9") && run(&["list"]).await.1.contains("here"));
    let (code, text) = run(&["remove", "here"]).await;
    assert!(code == 1 && text.contains("vh mcp remove here --scope local"), "{text}");
    assert_eq!(run(&["remove", "here", "--scope", "local"]).await.0, 0);
    let (code, text) = run(&["add-json", "here", r#"{"type": "http"}"#]).await;
    assert!(code == 1 && text.contains("have no url"), "{text}");
    let (code, text) = run(&["add-json", "here", "{type: http}"]).await;
    assert!(code == 1 && text.contains("the quotes got lost on the way"), "{text}");
    assert_eq!(run(&["remove", "fake"]).await.0, 0);
    assert!(run(&[]).await.1.contains("no MCP servers"));
}

/// A program that drives `vh rpc`.
struct Client {
    child: Child,
    input: ChildStdin,
    lines: Lines<BufReader<ChildStdout>>,
    /// What came while a command waited for its response.
    kept: VecDeque<Value>,
}

impl Client {
    async fn start(world: &World, args: &[&str]) -> Self {
        let mut all = vec!["rpc"];
        all.extend(args);
        let mut child = world.command(&all).stdin(Stdio::piped()).spawn().unwrap();
        let lines = BufReader::new(child.stdout.take().unwrap()).lines();
        let input = child.stdin.take().unwrap();
        let mut client = Self { input, child, lines, kept: VecDeque::new() };
        client.until(|line| line["type"] == "ready").await;
        client
    }

    async fn send(&mut self, command: Value) {
        self.input.write_all(format!("{command}\n").as_bytes()).await.unwrap();
    }

    /// The next line, or `None` if none comes in time.
    async fn read(&mut self) -> Option<Value> {
        let line = tokio::time::timeout(PATIENCE, self.lines.next_line()).await;
        let line = line.ok()?.unwrap().expect("it is still running");
        Some(serde_json::from_str(&line).unwrap())
    }

    #[track_caller]
    fn until<'a>(
        &'a mut self,
        mut fits: impl FnMut(&Value) -> bool + 'a,
    ) -> impl Future<Output = Value> + 'a {
        let caller = std::panic::Location::caller();
        async move {
            let mut seen = Vec::new();
            loop {
                let next = match self.kept.pop_front() {
                    Some(line) => Some(line),
                    None => self.read().await,
                };
                match next {
                    Some(line) if fits(&line) => return line,
                    Some(line) => seen.push(line.to_string()),
                    None => {
                        panic!("nothing fits at {caller}. Since then:\n{}", seen.join("\n"));
                    }
                }
            }
        }
    }

    /// Sends a command and returns its data.
    async fn call(&mut self, mut command: Value) -> Result<Value, String> {
        command["id"] = "x".into();
        self.send(command).await;
        let response = loop {
            let line = self.read().await.expect("there is a response");
            if line["type"] == "response" && line["id"] == "x" {
                break line;
            }
            self.kept.push_back(line);
        };
        match response["success"].as_bool() {
            Some(true) => Ok(response["data"].clone()),
            _ => Err(response["error"].as_str().unwrap().to_owned()),
        }
    }
}

const HELPER: &str = r#"
export default (vh) => {
  vh.registerTool({ name: "help", description: "Helps", parameters: { type: "object" }, execute: () => "ok" });
  vh.registerCommand("greet", { description: "Greets", handler: (args) => ({ prompt: `Greet ${args}` }) });
  vh.registerCommand("status", { description: "Says how it is", handler: (_, ctx) => ctx.ui.notify("All well") });
};"#;

#[tokio::test]
async fn extensions_can_be_listed_and_used_from_the_command_line() {
    let world = World::new([Reply::text("Hi Mo"), Reply::text("one"), Reply::text("two")]).await;
    let nothing = world.run(&["extensions"]).await;
    assert!(stdout(&nothing).starts_with("There are no extensions."));

    let project = world.path(".vocs-harness/extensions");
    std::fs::create_dir_all(&project).unwrap();
    std::fs::write(project.join("helper.mjs"), HELPER).unwrap();
    let untrusted = world.run(&["extensions"]).await;
    assert!(stdout(&untrusted).contains("you have not trusted this folder"));
    assert!(!stdout(&untrusted).contains("/greet"));

    let helper = world.path("helper.mjs");
    std::fs::rename(project.join("helper.mjs"), &helper).unwrap();
    let users = world.home().join("extensions");
    std::fs::create_dir_all(&users).unwrap();
    std::fs::write(users.join("broken.mjs"), "export default 1;").unwrap();
    std::fs::copy(&helper, users.join("mine.mjs")).unwrap();
    let list = world.run(&["extensions"]).await;
    assert_eq!(list.status.code(), Some(1), "something is wrong with one of them");
    assert!(stdout(&list).contains("tool: help; commands: /greet, /status"), "{}", stdout(&list));
    assert!(stdout(&list).contains("The extension broken is off"));
    let list = world.run(&["extensions", "--json"]).await;
    let list: Value = serde_json::from_str(&stdout(&list)).unwrap();
    assert_eq!(list["extensions"][0]["name"], "mine");
    assert_eq!(list["extensions"][0]["adds"]["commands"][0]["name"], "greet");
    assert_eq!(list["problems"].as_array().unwrap().len(), 1);

    let only = ["-p", "--no-extensions", "-e", "helper.mjs"];
    let greeting = world.run(&[&only[..], &["/greet Mo"]].concat()).await;
    assert_eq!((stdout(&greeting).as_str(), stderr(&greeting).as_str()), ("Hi Mo\n", ""));
    let status = world.run(&[&only[..], &["/status"]].concat()).await;
    assert_eq!(stdout(&status), "All well\n");
    let without = world.run(&["-p", "--no-extensions", "hello"]).await;
    assert_eq!(stdout(&without), "one\n");
    let with = world.run(&["-p", "hello"]).await;
    assert!(stderr(&with).contains("The extension broken is off"));
    let has_tool: Vec<bool> = world.api.calls().iter().map(|call| call.has_tool("help")).collect();
    assert_eq!(has_tool, [true, false, true]);
}

#[tokio::test]
async fn a_session_can_be_exported_as_a_page() {
    let world = World::new([
        Reply::call("agent", json!({"description": "look", "prompt": "Look around"})),
        Reply::text("I looked."),
        Reply::text("**Done.**"),
    ])
    .await;
    let nothing = world.run(&["export"]).await;
    assert_eq!(nothing.status.code(), Some(1));
    assert!(stderr(&nothing).contains("there are no sessions in this folder"));

    world.run(&["-p", "--yolo", "Is <this> safe?"]).await;
    let export = world.run(&["export"]).await;
    assert!(stderr(&export).contains("Look through it before you share it"));
    let path = std::path::PathBuf::from(stdout(&export).trim());
    let folder = |path: &std::path::Path| path.canonicalize().unwrap();
    assert_eq!(folder(path.parent().unwrap()), folder(world.work.path()));
    let page = std::fs::read_to_string(&path).unwrap();
    for part in ["Is &lt;this&gt; safe?", "Look around", "I looked.", "<strong>Done.</strong>"] {
        assert!(page.contains(part), "{part}\n{page}");
    }

    assert_eq!(stdout(&world.run(&["export", "-o", "-"]).await).trim_end(), page);
    let mut client = Client::start(&world, &["-c"]).await;
    let command = json!({"type": "export_html", "outputPath": "other.html"});
    let data = client.call(command).await.unwrap();
    assert!(data["path"].as_str().unwrap().ends_with("other.html"));
    assert_eq!(std::fs::read_to_string(world.path("other.html")).unwrap(), page);
}

#[tokio::test]
async fn a_question_with_fixed_answers_takes_no_other() {
    let world = World::new([]).await;
    let sure = r#"export default (vh) => vh.registerCommand("sure", {
        description: "Asks",
        handler: async (_, ctx) => ctx.ui.notify(`Sure: ${await ctx.ui.confirm("Really?")}`),
    });"#;
    std::fs::write(world.path("sure.mjs"), sure).unwrap();
    let mut client = Client::start(&world, &["-e", "sure.mjs"]).await;
    client.send(json!({"type": "prompt", "message": "/sure"})).await;
    let question = client.until(|line| line["type"] == "request").await;
    assert_eq!(question["request"]["closed"], true, "{question}");
    let id = question["requestId"].clone();
    let answer = |text: &str| json!({"type": "answer", "requestId": id, "text": text});
    let other = client.call(answer("Maybe")).await;
    assert!(other.unwrap_err().contains("one of the options"));
    client.call(answer("Yes")).await.unwrap();
    client.until(|line| line["type"] == "notice" && line["text"] == "sure: Sure: true").await;
}

#[tokio::test]
async fn a_prompt_that_runs_commands_holds_up_nothing_else() {
    let world = World::new([Reply::text("Good.")]).await;
    let wait = "for i in $(seq 200); do [ -e go ] && exec echo it; sleep 0.1; done; echo late";
    command_file(&world, "slow", &format!("Got: !`{wait}`"));
    let mut client = Client::start(&world, &["--yolo"]).await;
    client.send(json!({"type": "prompt", "message": "/slow"})).await;
    client.until(|line| line["type"] == "tool_start").await;
    let state = client.call(json!({"type": "get_state"})).await.unwrap();
    assert_eq!(state["running"], false);
    std::fs::write(world.path("go"), "").unwrap();
    client.until(|line| line["type"] == "run_end").await;
    assert!(world.api.calls()[0].last_input().ends_with("Got: it"));
}

/// An extension or a hook can wait for something when the client stops the agent, and the client can
/// be who it waits for.
#[tokio::test]
async fn a_client_is_heard_at_any_time() {
    let world = World::new([Reply::text("Hi."), Reply::text("Hello.")]).await;
    let sure = r#"export default (vh) => vh.on("input", async ({ text }, ctx) => {
        if (text === "deploy it" && !(await ctx.ui.confirm("Really?"))) return { action: "handled" };
    });"#;
    std::fs::write(world.path("sure.mjs"), sure).unwrap();
    let slow = |event: &str| {
        let command = format!("echo x > {event}.txt; [ -e free ] || sleep 600");
        json!([{"hooks": [{"type": "command", "command": command}]}])
    };
    let mut settings = world.api.settings();
    settings["hooks"] = json!({"SessionStart": slow("start"), "PreCompact": slow("compact")});
    settings["hooks"]["SessionStart"][0]["matcher"] = "clear".into();
    std::fs::write(world.home().join("settings.json"), settings.to_string()).unwrap();
    let mut client = Client::start(&world, &["-e", "sure.mjs"]).await;

    client.call(json!({"type": "prompt", "message": "deploy it"})).await.unwrap();
    let question = client.until(|line| line["type"] == "request").await;
    client.call(json!({"type": "abort"})).await.unwrap();
    let (mut end, mut is_withdrawn) = (Value::Null, false);
    while end.is_null() || !is_withdrawn {
        let line = client
            .until(|line| line["type"] == "run_end" || line["type"] == "request_withdrawn")
            .await;
        if line["type"] == "run_end" {
            end = line;
        } else {
            is_withdrawn = line["requestId"] == question["requestId"];
        }
    }
    // Nobody has sent it, so it comes back.
    assert_eq!(end["outcome"]["kind"], "aborted", "{end}");
    assert!(end["unsent"][0].to_string().contains("deploy it"), "{end}");
    client.call(json!({"type": "prompt", "message": "hello"})).await.unwrap();
    client.until(|line| line["type"] == "run_end").await;
    assert_eq!(world.api.calls().len(), 1);
    assert!(!world.api.calls()[0].transcript().contains("deploy it"));

    for (command, file) in [("compact", "compact.txt"), ("new_session", "start.txt")] {
        client.send(json!({"type": command, "id": command})).await;
        let began = std::time::Instant::now();
        while !world.path(file).exists() {
            assert!(began.elapsed() < PATIENCE, "the hook for {command} did not start");
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        client.call(json!({"type": "abort"})).await.unwrap();
        client.until(|line| line["type"] == "response" && line["id"] == command).await;
    }
    std::fs::remove_file(world.path("start.txt")).unwrap();
    client.send(json!({"type": "new_session"})).await;
    client.send(json!({"type": "shutdown", "id": "end"})).await;
    client.until(|line| line["type"] == "response" && line["id"] == "end").await;
    let ended = tokio::time::timeout(PATIENCE, client.child.wait()).await;
    assert!(ended.expect("it ends").unwrap().success());
}

/// `printf '…' | vh rpc`
#[tokio::test]
async fn a_script_gets_all_responses() {
    let world = World::new([]).await;
    let commands = ["set_name", "get_state", "get_commands", "get_models", "get_entries"];
    let input: Vec<String> = commands
        .iter()
        .map(|command| format!("{}\n", json!({"type": command, "name": "Mo"})))
        .collect();
    let output = world.run_with_input(&["rpc"], &input.concat()).await;
    let lines = json_lines(&output);
    let answered = lines.iter().filter(|line| line["type"] == "response");
    let answered: Vec<&str> = answered.map(|line| line["command"].as_str().unwrap()).collect();
    assert_eq!((answered, output.status.code()), (commands.to_vec(), Some(0)));
    let state = lines.iter().find(|line| line["command"] == "get_state").unwrap();
    assert_eq!(state["data"]["sessionName"], "Mo", "{state}");
}

#[tokio::test]
async fn other_programs_can_drive_the_agent() {
    let world = World::new([
        Reply::new([bash("touch once"), bash("touch never")]),
        Reply::text("One of two."),
        Reply::new([bash("sleep 60")]),
        Reply::text("After the fork."),
    ])
    .await;
    let mut client = Client::start(&world, &[]).await;
    client.call(json!({"type": "prompt", "message": "go"})).await.unwrap();
    let first = client.until(|line| line["type"] == "request").await;
    assert_eq!(first["kind"], "approval");
    assert_eq!(first["request"]["title"], "touch once");
    let busy = client.call(json!({"type": "prompt", "message": "more"})).await;
    assert!(busy.unwrap_err().contains("streamingBehavior"));
    let answer = |request: &Value, decision: &str| json!({"type": "answer", "requestId": request["requestId"], "decision": decision});
    let typo = client.call(answer(&first, "yes")).await;
    assert!(typo.unwrap_err().contains("\"decision\" has to be"));
    client.send(answer(&first, "once")).await;
    let second = client.until(|line| line["type"] == "request").await;
    client.send(answer(&second, "decline")).await;
    client.until(|line| line["type"] == "run_end" && line["outcome"]["kind"] == "done").await;
    assert!(world.path("once").exists() && !world.path("never").exists());

    let state = client.call(json!({"type": "set_effort", "effort": "high"})).await.unwrap();
    assert_eq!(state["effort"], "high");
    client.call(json!({"type": "set_mode", "mode": "bypassPermissions"})).await.unwrap();
    let state = client.call(json!({"type": "get_state"})).await.unwrap();
    assert_eq!(state["mode"], "bypassPermissions");
    assert_eq!(state["running"], false);
    assert!(client.call(json!({"type": "dance"})).await.unwrap_err().contains("unknown command"));

    client.send(json!({"type": "prompt", "message": "wait"})).await;
    client.until(|line| line["type"] == "tool_start").await;
    client.call(json!({"type": "steer", "message": "hurry"})).await.unwrap();
    client.send(json!({"type": "abort"})).await;
    let end = client.until(|line| line["type"] == "run_end").await;
    assert_eq!(end["outcome"]["kind"], "aborted");
    assert_eq!(end["unsent"][0]["content"][0]["text"], "hurry");

    let entries = client.call(json!({"type": "get_entries"})).await.unwrap();
    let entry = entries["entries"]
        .as_array()
        .unwrap()
        .iter()
        .find(|entry| entry["message"]["content"][0]["text"] == "wait");
    let old = state["sessionId"].clone();
    let state = client.call(json!({"type": "fork", "entry": entry.unwrap()["id"]})).await.unwrap();
    assert_ne!(state["sessionId"], old);
    let output = client.call(json!({"type": "bash", "command": "echo mine"})).await.unwrap();
    assert_eq!(output["output"], "mine");
    client.send(json!({"type": "prompt", "message": "again"})).await;
    client.until(|line| line["type"] == "run_end").await;
    let transcript = world.api.calls().last().unwrap().transcript();
    assert!(transcript.contains("One of two.") && transcript.contains("$ echo mine"));
    assert!(!transcript.contains("hurry"));
    world.check_history();
}
