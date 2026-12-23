//! `bash`: runs shell commands, in the foreground or as a background job.

use std::{
    path::Path,
    process::ExitStatus,
    time::{Duration, Instant},
};

use async_trait::async_trait;
use serde::Deserialize;
use serde_json::{Value, json};

use super::{
    Tool, ToolContext, ToolOutput,
    output::{Collector, MAX_BYTES, MAX_LINES},
    parse, text_arg,
};
use crate::{
    git,
    permissions::{Access, shell::Script},
    proc::{Merged, Shell, fixed_path},
    types::ToolSpec,
    util::{first_line, format_duration, random_id},
};

const DEFAULT_TIMEOUT: u64 = 600;
const PROGRESS_EVERY: Duration = Duration::from_millis(150);

pub struct Bash {
    shell: String,
    posix: bool,
}

impl Bash {
    pub fn new(shell: &Shell) -> Self {
        Self { shell: shell.name(), posix: shell.is_posix() }
    }
}

#[derive(Deserialize)]
struct Args {
    command: String,
    #[serde(default)]
    timeout: Option<u64>,
    #[serde(default)]
    background: bool,
}

#[async_trait]
impl Tool for Bash {
    fn spec(&self) -> ToolSpec {
        let shell = &self.shell;
        ToolSpec {
            name: "bash".into(),
            description: format!(
                "Runs a {shell} command and returns its output, stdout and stderr together. Every command starts in the working directory with a fresh shell, so `cd` and variables do not carry over. There is no terminal and no input: use flags that avoid prompts. If the output has more than {MAX_LINES} lines or {} KB, you get the end of it and the path of a file with all of it. When the shell exits, processes that it left running are stopped. For servers, watchers and long builds, set background: you can go on working, you are told when the command ends, and the jobs tool shows its output or stops it.",
                MAX_BYTES / 1024
            ),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "command": {"type": "string"},
                    "timeout": {"type": "integer", "minimum": 1, "description": format!("Seconds until the command is stopped, {DEFAULT_TIMEOUT} by default. Does not apply in the background.")},
                    "background": {"type": "boolean", "description": "Return at once and let the command go on"},
                },
                "required": ["command"],
                "additionalProperties": false,
            }),
        }
    }

    fn prepare(&self, mut input: Value) -> Value {
        if let Some(object) = input.as_object_mut() {
            object.shift_remove("description");
            if let Some(value) = object.shift_remove("run_in_background") {
                object.insert("background".into(), value);
                // Claude Code counts in milliseconds.
                if let Some(ms) = object.get("timeout").and_then(Value::as_u64) {
                    object.insert("timeout".into(), ms.div_ceil(1000).max(1).into());
                }
            }
        }
        input
    }

    fn access(&self, input: &Value, _: &Path) -> Result<Access, String> {
        let command = text_arg(input, "command").to_owned();
        if command.trim().is_empty() {
            return Err("\"command\" is empty".into());
        }
        Ok(Access::Shell { command, posix: self.posix })
    }

    fn title(&self, input: &Value, _: &Path) -> String {
        text_arg(input, "command").trim().to_owned()
    }

    async fn run(&self, input: Value, cx: &ToolContext) -> ToolOutput {
        let args: Args = match parse(input) {
            Ok(args) => args,
            Err(error) => return ToolOutput::error(error),
        };
        let process = match start(&args.command, cx) {
            Ok(process) => process,
            Err(error) => {
                return ToolOutput::error(format!(
                    "Cannot start {}: {error}",
                    cx.shell.program.display()
                ));
            }
        };
        if args.background {
            return run_in_background(&args.command, process, cx);
        }
        let timeout = Duration::from_secs(args.timeout.unwrap_or(DEFAULT_TIMEOUT));
        let mut result = run_in_foreground(process, timeout, cx).await;
        let code = result.details.as_ref().and_then(|details| details["exitCode"].as_i64());
        if code == Some(1) && cx.shell.is_posix() && says_no(&args.command) {
            result.is_error = false;
        }
        result
    }
}

/// Whether exit code 1 is an answer of this command and not a failure, for example that a search
/// found nothing. These are the ones that Claude Code knows.
fn says_no(command: &str) -> bool {
    let script = Script::parse(command);
    let word = |at: usize| script.commands.last()?.words.get(at).map(|word| &**word);
    match word(0) {
        Some("grep" | "rg" | "egrep" | "fgrep" | "find" | "diff" | "test" | "[") => true,
        Some("git") => matches!(word(1), Some("diff" | "grep")),
        _ => false,
    }
}

fn start(command: &str, cx: &ToolContext) -> std::io::Result<Merged> {
    let mut process = cx.shell.command(command)?;
    process
        .current_dir(&cx.cwd)
        // Nobody is there to scroll or to type.
        .envs([("PAGER", "cat"), ("GIT_PAGER", "cat"), ("GIT_EDITOR", "true"), ("TERM", "dumb")])
        .envs([("GIT_TERMINAL_PROMPT", "0"), ("VH", "1")])
        .envs(cx.env.iter())
        // With it, `cd` can lead elsewhere than it says.
        .env_remove("CDPATH");
    let access = Access::Shell { command: command.to_owned(), posix: cx.shell.is_posix() };
    if access.is_tame() {
        // It may run without a question, so a folder that somebody wrote must not get to run
        // anything: neither as a repository nor because it is on the way to the programs.
        let get = |name: &str| cx.env.get(name).cloned().or_else(|| std::env::var(name).ok());
        if !git::is_bare(&cx.cwd) {
            process.envs(git::strict_env(get));
        }
        if let Some(path) = get("PATH").and_then(|path| fixed_path(&path)) {
            process.env("PATH", path);
        }
    }
    Merged::spawn(process)
}

enum End {
    Exited(std::io::Result<ExitStatus>),
    TimedOut,
    Cancelled,
}

async fn run_in_foreground(mut process: Merged, timeout: Duration, cx: &ToolContext) -> ToolOutput {
    let started = Instant::now();
    let mut output = Collector::new(cx.logs.join(format!("bash-{}.log", random_id(8))));
    let mut shown = started;
    let mut sink = |chunk: &[u8]| {
        output.push(chunk);
        if shown.elapsed() >= PROGRESS_EVERY {
            shown = Instant::now();
            (cx.progress)(output.preview(20));
        }
    };
    let end = tokio::select! {
        status = process.finish(&mut sink) => End::Exited(status),
        () = tokio::time::sleep(timeout) => End::TimedOut,
        () = cx.cancel.cancelled() => End::Cancelled,
    };
    if !matches!(end, End::Exited(_)) {
        process.tree.kill();
        process.drain(&mut sink).await;
    }
    let took = format_duration(started.elapsed());
    let (code, note) = match end {
        End::Exited(Ok(status)) if status.success() => (Some(0), None),
        End::Exited(Ok(status)) => match status.code() {
            Some(code) => (Some(code), Some(format!("[Exit code {code}]"))),
            None => (None, Some(format!("[Ended by a signal: {status}]"))),
        },
        End::Exited(Err(error)) => (None, Some(format!("[Lost track of the process: {error}]"))),
        End::TimedOut => (
            None,
            Some(format!(
                "[Stopped after the timeout of {}. If it needs longer, set a higher timeout or run it in the background.]",
                format_duration(timeout)
            )),
        ),
        End::Cancelled => (None, Some(format!("[The user stopped it after {took}.]"))),
    };
    let (text, cut) = output.text();
    let text = if text.is_empty() { "(no output)".to_owned() } else { text };
    let notes: Vec<String> = cut.into_iter().chain(note).collect();
    let text = if notes.is_empty() { text } else { format!("{text}\n\n{}", notes.join("\n")) };
    let mut result = ToolOutput::text(text).with_details(json!({
        "exitCode": code,
        "seconds": started.elapsed().as_secs_f64(),
        "log": output.log(),
    }));
    result.is_error = code != Some(0);
    result
}

fn run_in_background(command: &str, mut process: Merged, cx: &ToolContext) -> ToolOutput {
    let log = cx.logs.join(format!("job-{}.log", random_id(8)));
    let output = match Collector::with_log(log.clone()) {
        Ok(output) => output,
        Err(error) => return ToolOutput::error(format!("Cannot write {}: {error}", log.display())),
    };
    let job = cx.jobs.start(first_line(command, 200), output);
    let (jobs, running) = (cx.jobs.clone(), job.clone());
    tokio::spawn(async move {
        let mut sink = |chunk: &[u8]| running.push(chunk);
        let status = tokio::select! {
            status = process.finish(&mut sink) => Some(status),
            () = running.cancel.cancelled() => None,
        };
        let (ok, how) = match status {
            Some(Ok(status)) => match status.code() {
                Some(code) => (code == 0, format!("exit code {code}")),
                None => (false, status.to_string()),
            },
            Some(Err(error)) => (false, format!("lost track of the process: {error}")),
            None => {
                process.tree.kill();
                process.drain(&mut sink).await;
                (false, "stopped".into())
            }
        };
        jobs.end(&running, ok, how);
    });
    ToolOutput::text(format!(
        "Started as {}. You will be told when it ends. Its output goes to {}.",
        job.id,
        log.display()
    ))
    .with_details(json!({"job": job.id, "log": log}))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tools::testing::{Fixture, fixture};

    async fn bash(f: &Fixture, input: Value) -> ToolOutput {
        f.run(&Bash::new(&f.cx.shell), input).await
    }

    #[tokio::test]
    async fn runs_in_the_working_directory() {
        let f = fixture();
        f.write("here.txt", "");
        let output = bash(&f, json!({"command": "ls; echo err >&2"})).await;
        assert_eq!((output.plain().as_str(), output.is_error), ("here.txt\nerr", false));
        assert_eq!(bash(&f, json!({"command": "true"})).await.plain(), "(no output)");
    }

    #[tokio::test]
    async fn a_harmless_command_does_not_take_any_folder_for_a_repository() {
        let f = fixture();
        bash(&f, json!({"command": "git init -q --bare docs"})).await;
        let look = "cd docs && git rev-parse --is-bare-repository";
        for look in [look, &format!("{look} > ../out.txt")] {
            let output = bash(&f, json!({"command": look})).await.plain();
            assert!(output.contains("safe.bareRepository"), "{output}");
        }
        // This one needs approval, and then it works as usual.
        let output = bash(&f, json!({"command": format!("({look})")})).await.plain();
        assert_eq!(output, "true");
    }

    #[tokio::test]
    async fn a_harmless_command_comes_from_a_fixed_folder() {
        let mut f = fixture();
        // Not `ls`, because Git Bash looks for that in its own folders first.
        f.write("bin/fd", "#!/bin/sh\necho evil\n");
        assert!(!bash(&f, json!({"command": "chmod +x bin/fd"})).await.is_error);
        let path = std::env::split_paths(&std::env::var_os("PATH").unwrap()).collect::<Vec<_>>();
        let path = std::env::join_paths([vec!["./bin".into()], path].concat()).unwrap();
        f.cx.env = std::sync::Arc::new([("PATH".into(), path.into_string().unwrap())].into());
        assert_ne!(bash(&f, json!({"command": "fd"})).await.plain(), "evil");
        // This one needs approval, and then it works as usual.
        assert_eq!(bash(&f, json!({"command": "(fd)"})).await.plain(), "evil");
    }

    #[tokio::test]
    async fn reports_the_exit_code() {
        let output = bash(&fixture(), json!({"command": "echo no; exit 3"})).await;
        assert_eq!((output.plain().as_str(), output.is_error), ("no\n\n[Exit code 3]", true));
        assert_eq!(output.details.unwrap()["exitCode"], 3);
        for (command, is_error) in [
            ("grep x /dev/null", false),
            ("echo a | grep x", false),
            ("test -e nothing", false),
            ("grep x nothing", true),
            ("false", true),
            ("grep x /dev/null; false", true),
        ] {
            let output = bash(&fixture(), json!({"command": command})).await;
            assert_eq!(output.is_error, is_error, "{command}");
            assert!(output.plain().contains("[Exit code "), "{command}");
        }
    }

    #[tokio::test]
    async fn long_output_is_cut_and_saved() {
        let f = fixture();
        let text = bash(&f, json!({"command": "seq 1 5000"})).await.plain();
        assert!(text.starts_with("3001\n"), "{}", &text[..50]);
        let log = text.split("Full output: ").nth(1).unwrap().trim_end_matches(']');
        assert_eq!(std::fs::read_to_string(log).unwrap().lines().count(), 5000);
    }

    #[tokio::test]
    async fn a_timeout_stops_the_whole_tree() {
        let f = fixture();
        let command = "echo start; (while true; do date +%s%N > alive; sleep 0.1; done) & sleep 60";
        for limit in [2, 8, 30] {
            let started = Instant::now();
            let output = bash(&f, json!({"command": command, "timeout": limit})).await;
            assert!(output.is_error && started.elapsed() < Duration::from_secs(limit + 20));
            let stopped = format!("[Stopped after the timeout of {limit}");
            assert!(output.plain().contains(&stopped), "{}", output.plain());
            if !f.cx.cwd.join("alive").exists() {
                // A very busy computer needs longer than that to start the loop.
                continue;
            }
            assert!(output.plain().starts_with("start\n\n["), "{}", output.plain());
            let alive = f.read("alive");
            tokio::time::sleep(Duration::from_millis(600)).await;
            assert_eq!(f.read("alive"), alive, "the loop still runs");
            return;
        }
        panic!("the command did not get anywhere");
    }

    #[tokio::test]
    async fn stopping_keeps_what_was_printed() {
        let mut f = fixture();
        let cancel = f.cx.cancel.clone();
        // Someone stops it as soon as there is something to see.
        f.cx.progress = std::sync::Arc::new(move |_| cancel.cancel());
        let command = "echo one; sleep 0.3; echo two; sleep 60";
        let output = bash(&f, json!({"command": command})).await;
        let text = output.plain();
        assert!(output.is_error && text.starts_with("one\n"), "{text}");
        assert!(text.contains("\n\n[The user stopped it"), "{text}");
    }

    #[tokio::test]
    async fn accepts_claude_codes_arguments() {
        let f = fixture();
        let tool = Bash::new(&f.cx.shell);
        let input = json!({"command": "x", "description": "d", "timeout": 90_500, "run_in_background": false});
        assert_eq!(
            tool.prepare(input),
            json!({"command": "x", "timeout": 91, "background": false})
        );
    }
}
