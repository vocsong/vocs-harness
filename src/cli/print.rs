//! `vh -p`: one prompt, one answer.

use std::{sync::Arc, time::Instant};

use anyhow::{Context as _, bail};
use serde_json::{Value, json};
use tokio::sync::mpsc;

use super::{
    Format, INTERRUPTED, StartArgs,
    input::{self, Draft},
    say,
    setup::{NOT_TRUSTED, Setup},
    signals::Signals,
    tell, warn,
};
use crate::{
    agent::{Agent, AgentEvent, Expanded, Forward, Level, Outcome, Unattended, UserInput, When},
    util::{first_line, plural},
};

pub async fn run(args: &StartArgs) -> anyhow::Result<u8> {
    let started = Instant::now();
    let setup = Setup::new(&args.run)?;
    if setup.loaded.needs_trust {
        warn(format!("vh: {NOT_TRUSTED}"));
    }
    let needs_input = args.prompt.is_empty();
    let piped = tokio::task::spawn_blocking(move || input::piped(needs_input)).await??;
    let mut draft = Draft::new(&args.prompt, piped, &setup.base)?;
    if draft.is_empty() {
        bail!("there is no prompt. Try: vh -p \"what does this project do?\"");
    }
    let (sender, mut events) = mpsc::unbounded_channel();
    let mut signals = Signals::listen();
    let agent = tokio::select! {
        agent = setup.start(&args.run, Arc::new(Unattended), vec![Arc::new(Forward(sender))]) => agent?,
        () = signals.next() => return Ok(INTERRUPTED),
    };

    let stream = args.output_format == Format::StreamJson;
    // Whoever reads the events can go away at any time.
    let mut is_read = true;
    if stream {
        let session = agent.session();
        is_read = tell(json!({
            "type": "session",
            "id": session.id(),
            "file": session.path(),
            "cwd": agent.cwd(),
            "model": agent.model().full_name(),
            "tools": agent.tool_names(),
        }));
    }
    let command = tokio::select! {
        command = agent.expand(&draft.text) => command.transpose().map_err(anyhow::Error::msg),
        () = signals.next() => {
            close(&agent, &mut signals).await;
            return Ok(INTERRUPTED);
        }
    };
    let command = match command {
        Ok(command) => command,
        Err(error) => {
            close(&agent, &mut signals).await;
            return Err(error);
        }
    };
    let sends = command.as_ref().is_none_or(|command| command.prompt.is_some());
    let Expanded { message, prompt, terms } = command.unwrap_or_default();
    if let Some(prompt) = prompt {
        draft.text = prompt;
    }
    if let Some(input) = draft.finish().filter(|_| sends) {
        agent.send(UserInput { terms, ..input }, When::Later);
    }

    // Without a prompt, something can still run: an extension can send messages, too.
    let mut turns = 0;
    let mut asks = false;
    let mut stopped = false;
    let mut ended = None;
    while is_read {
        // In this order: once the agent is idle, all of its events are in the channel.
        let running = agent.is_running();
        let event = match events.try_recv() {
            Ok(event) => event,
            Err(_) if !running => break,
            Err(_) => tokio::select! {
                event = events.recv() => event.context("the agent ended unexpectedly")?,
                () = signals.next() => {
                    if stopped {
                        std::process::exit(INTERRUPTED.into());
                    }
                    stopped = true;
                    agent.abort();
                    continue;
                }
            },
        };
        turns += u32::from(matches!(event, AgentEvent::ReplyEnd { .. }));
        asks |= matches!(event, AgentEvent::ReplyStart { .. });
        if stream && (args.partial || !is_partial(&event)) {
            is_read = tell(serde_json::to_string(&event)?);
        }
        report(&event, args.verbose, "");
        if let AgentEvent::RunEnd { outcome, .. } = event {
            ended = Some(outcome);
        }
    }

    let running = agent.jobs().running();
    if running > 0 {
        warn(format!("vh: {} stopped, because the program ends here.", plural(running, "job")));
    }
    close(&agent, &mut signals).await;
    if !is_read {
        return Ok(0);
    }
    let (outcome, answer) = match ended {
        Some(outcome) => {
            if let Some(message) = message {
                warn(format!("vh: {message}"));
            }
            (outcome, agent.answer().trim().to_owned())
        }
        None => (Outcome::Done, message.unwrap_or_default()),
    };
    // Whoever asked for an answer did not get one. An extension can also take care of a prompt, and
    // then nobody asks the model.
    let is_silent = outcome == Outcome::Done && answer.is_empty() && asks;
    if args.output_format == Format::Text {
        if !answer.is_empty() {
            say(&answer);
        }
    } else {
        say(result(&agent, &outcome, &answer, turns, started, is_silent));
    }
    let problem = match &outcome {
        Outcome::Done => return Ok(is_silent.into()),
        Outcome::Aborted => return Ok(INTERRUPTED),
        Outcome::Declined => "A call was declined.".to_owned(),
        Outcome::Refused { reason } => format!("The model declined to answer: {reason}"),
        Outcome::Stopped { reason } => format!("Stopped: {reason}"),
        Outcome::Limit { turns } => format!("Stopped after {}.", plural(*turns as usize, "turn")),
        Outcome::Failed { error } => error.clone(),
    };
    warn(format!("vh: {problem}"));
    Ok(1)
}

/// Stops everything that still runs. Whoever cannot wait for that sends a second signal.
async fn close(agent: &Agent, signals: &mut Signals) {
    tokio::select! {
        () = agent.close() => {}
        () = signals.next() => std::process::exit(INTERRUPTED.into()),
    }
}

fn is_partial(event: &AgentEvent) -> bool {
    match event {
        AgentEvent::ThinkingStart
        | AgentEvent::ThinkingDelta { .. }
        | AgentEvent::TextDelta { .. }
        | AgentEvent::CallStart { .. }
        | AgentEvent::CallDelta { .. }
        | AgentEvent::ToolProgress { .. } => true,
        AgentEvent::Subagent { event, .. } => is_partial(event),
        _ => false,
    }
}

/// Tells a person at the terminal what goes on.
fn report(event: &AgentEvent, verbose: bool, indent: &str) {
    match event {
        AgentEvent::Notice { level, text } if verbose || *level != Level::Info => {
            warn(format!("vh: {indent}{text}"));
        }
        AgentEvent::Retry { attempt, max, error, .. } => {
            warn(format!(
                "vh: {indent}{} Trying again ({attempt} of {max}).",
                first_line(error, 300)
            ));
        }
        AgentEvent::ToolStart { name, title, .. } if verbose => {
            warn(format!("{indent}{name} {}", first_line(title, 150)));
        }
        AgentEvent::ToolEnd { result, .. } if verbose && result.is_error => {
            warn(format!("{indent}  failed: {}", first_line(&result.text(), 150)));
        }
        AgentEvent::CompactionEnd { error: None, .. } if verbose => {
            warn(format!("vh: {indent}The conversation was summarized."));
        }
        AgentEvent::Subagent { event, .. } => report(event, verbose, "    "),
        _ => {}
    }
}

/// The names are Claude Code's, so that scripts for its JSON output work here as well.
fn result(
    agent: &Agent,
    outcome: &Outcome,
    answer: &str,
    turns: u32,
    started: Instant,
    is_silent: bool,
) -> Value {
    let session = agent.session();
    let usage = session.total_usage();
    let subtype = match outcome {
        Outcome::Done if is_silent => "error_empty_reply",
        Outcome::Done => "success",
        Outcome::Limit { .. } => "error_max_turns",
        _ => "error_during_execution",
    };
    json!({
        "type": "result",
        "subtype": subtype,
        "is_error": *outcome != Outcome::Done || is_silent,
        "result": answer,
        "outcome": outcome,
        "num_turns": turns,
        "duration_ms": started.elapsed().as_millis() as u64,
        "total_cost_usd": usage.cost,
        "usage": {
            "input_tokens": usage.input,
            "output_tokens": usage.output,
            "cache_read_input_tokens": usage.cache_read,
            "cache_creation_input_tokens": usage.cache_write,
        },
        "session_id": session.id(),
        "session_file": session.path(),
        "model": agent.model().full_name(),
    })
}
