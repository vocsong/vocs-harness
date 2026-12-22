//! `vh -p`: one prompt, one answer.

use std::{sync::Arc, time::Instant};

use anyhow::bail;
use serde_json::{Value, json};
use tokio::sync::mpsc;

use super::{
    Format, INTERRUPTED, StartArgs, input, say,
    setup::{NOT_TRUSTED, Setup},
};
use crate::{
    agent::{Agent, AgentEvent, Forward, Level, Outcome, Unattended, When},
    types::Message,
    util::{first_line, plural},
};

pub async fn run(args: &StartArgs) -> anyhow::Result<u8> {
    let started = Instant::now();
    let setup = Setup::new(&args.run)?;
    if setup.loaded.needs_trust {
        eprintln!("vh: {NOT_TRUSTED}");
    }
    let piped = tokio::task::spawn_blocking(input::piped).await??;
    let (sender, mut events) = mpsc::unbounded_channel();
    let agent =
        setup.start(&args.run, Arc::new(Unattended), vec![Arc::new(Forward(sender))]).await?;
    let Some(prompt) = input::build(&args.prompt, piped, agent.cwd(), &agent.resources())? else {
        bail!("there is no prompt. Try: vh -p \"what does this project do?\"");
    };

    let stream = args.output_format == Format::StreamJson;
    if stream {
        let session = agent.session();
        say(json!({
            "type": "session",
            "id": session.id(),
            "file": session.path(),
            "cwd": agent.cwd(),
            "model": agent.model().full_name(),
            "tools": agent.tool_names(),
        }));
    }
    agent.send(prompt, When::Later);
    let mut turns = 0;
    let mut stopped = false;
    let outcome = loop {
        let event = tokio::select! {
            event = events.recv() => event,
            _ = tokio::signal::ctrl_c() => {
                if stopped {
                    std::process::exit(INTERRUPTED.into());
                }
                stopped = true;
                agent.abort();
                continue;
            }
        };
        let Some(event) = event else { bail!("the agent ended unexpectedly") };
        turns += u32::from(matches!(event, AgentEvent::ReplyEnd { .. }));
        if stream && (args.partial || !is_partial(&event)) {
            say(serde_json::to_string(&event)?);
        }
        report(&event, args.verbose, "");
        if let AgentEvent::RunEnd { outcome, .. } = event {
            break outcome;
        }
    };

    let running = agent.jobs().running();
    if running > 0 {
        eprintln!("vh: {} stopped, because the program ends here.", plural(running, "job"));
    }
    agent.close().await;
    let answer = answer(&agent);
    if args.output_format == Format::Text {
        if !answer.is_empty() {
            say(&answer);
        }
    } else {
        say(result(&agent, &outcome, &answer, turns, started));
    }
    let problem = match &outcome {
        Outcome::Done => return Ok(0),
        Outcome::Aborted => return Ok(INTERRUPTED),
        Outcome::Declined => "A call was declined.".to_owned(),
        Outcome::Refused { reason } => format!("The model declined to answer: {reason}"),
        Outcome::Stopped { reason } => format!("Stopped: {reason}"),
        Outcome::Failed { error } => error.clone(),
    };
    eprintln!("vh: {problem}");
    Ok(1)
}

/// The last reply. After a failure it can be from an earlier step.
fn answer(agent: &Agent) -> String {
    let messages = agent.session().context().messages;
    let last = messages.iter().rev().find_map(|message| match message {
        Message::Assistant(reply) => Some(reply.text()),
        _ => None,
    });
    last.unwrap_or_default().trim().to_owned()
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
            eprintln!("vh: {indent}{text}");
        }
        AgentEvent::Retry { attempt, max, error, .. } => {
            eprintln!("vh: {indent}{} Trying again ({attempt} of {max}).", first_line(error, 300));
        }
        AgentEvent::ToolStart { name, title, .. } if verbose => {
            eprintln!("{indent}{name} {}", first_line(title, 150));
        }
        AgentEvent::ToolEnd { result, .. } if verbose && result.is_error => {
            eprintln!("{indent}  failed: {}", first_line(&result.text(), 150));
        }
        AgentEvent::Subagent { event, .. } => report(event, verbose, "    "),
        _ => {}
    }
}

/// The names are Claude Code's, so that scripts for its JSON output work here as well.
fn result(agent: &Agent, outcome: &Outcome, answer: &str, turns: u32, started: Instant) -> Value {
    let session = agent.session();
    let usage = session.total_usage();
    let subtype = match outcome {
        Outcome::Done => "success",
        Outcome::Stopped { .. } => "error_max_turns",
        _ => "error_during_execution",
    };
    json!({
        "type": "result",
        "subtype": subtype,
        "is_error": *outcome != Outcome::Done,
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
