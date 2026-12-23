//! The command line.

mod acp;
mod admin;
mod export;
mod extensions;
mod input;
mod mcp;
mod print;
mod rpc;
mod setup;
mod signals;
pub(crate) mod tui;

use std::{
    io::{IsTerminal, Write},
    path::PathBuf,
    process::ExitCode,
    time::Duration,
};

use clap::{Args, Parser, Subcommand, ValueEnum};

use crate::{
    paths::Home, permissions::Mode, tools::output::clean, types::Effort, util::create_private_dir,
};

#[derive(Parser)]
#[command(
    name = "vh",
    version,
    about = "A coding agent for the terminal",
    after_help = "Examples:\n  vh                                   start in this folder\n  vh \"fix the failing test\"            start with a prompt\n  vh -c                                go on with the last session\n  vh -p \"what does main.rs do?\"        print the answer and exit\n  git diff | vh -p \"review this\"       read more input from a pipe\n  vh -m sonnet:high @notes.md \"do it\"  choose a model and attach a file",
    args_conflicts_with_subcommands = true
)]
pub(crate) struct Cli {
    #[command(subcommand)]
    command: Option<Command>,
    #[command(flatten)]
    start: StartArgs,
}

#[derive(Args)]
struct StartArgs {
    /// The first prompt. An argument like @file attaches that file
    #[arg(value_name = "PROMPT")]
    prompt: Vec<String>,
    /// Print the answer and exit
    #[arg(short, long)]
    print: bool,
    /// What --print writes
    #[arg(long, value_enum, default_value_t = Format::Text, value_name = "FORMAT")]
    output_format: Format,
    /// Include text in stream-json as the model writes it
    #[arg(long, alias = "include-partial-messages")]
    partial: bool,
    /// Show tool calls on stderr while --print works
    #[arg(long)]
    verbose: bool,
    #[command(flatten)]
    run: RunArgs,
}

/// Options for everything that starts an agent.
#[derive(Args, Clone, Default)]
struct RunArgs {
    /// Work in this folder instead of the current one
    #[arg(short = 'C', long, value_name = "DIR", help_heading = "Session")]
    cwd: Option<PathBuf>,
    /// Go on with the last session of this folder
    #[arg(short = 'c', long = "continue", help_heading = "Session", conflicts_with_all = ["resume", "fork"])]
    go_on: bool,
    /// Go on with a session, given by id, name or file. Without a value, pick one from a list
    #[arg(short, long, alias = "session", value_name = "SESSION", num_args = 0..=1, default_missing_value = "", help_heading = "Session")]
    resume: Option<String>,
    /// Go on with a copy of a session
    #[arg(long, value_name = "SESSION", help_heading = "Session", conflicts_with = "resume")]
    fork: Option<String>,
    /// Do not save the session
    #[arg(long, help_heading = "Session")]
    no_session: bool,
    /// Give the session a name
    #[arg(short, long, help_heading = "Session")]
    name: Option<String>,

    /// The model, for example opus, sonnet:high or openai/gpt-5.5
    #[arg(short, long, help_heading = "Model")]
    model: Option<String>,
    /// How hard the model works: low, medium, high, xhigh or max
    #[arg(long, alias = "thinking", value_name = "LEVEL", help_heading = "Model")]
    effort: Option<Effort>,
    /// Stop after this many requests to the model
    #[arg(long, value_name = "N", help_heading = "Model")]
    max_turns: Option<u32>,
    /// Replace the system prompt. @file reads it from a file
    #[arg(long, value_name = "TEXT", help_heading = "Model")]
    system_prompt: Option<String>,
    /// Add to the system prompt. @file reads it from a file
    #[arg(long, value_name = "TEXT", help_heading = "Model")]
    append_system_prompt: Option<String>,
    /// Leave out AGENTS.md and CLAUDE.md files
    #[arg(long, alias = "no-context-files", help_heading = "Model")]
    no_instructions: bool,

    /// What the agent may do without asking: default, acceptEdits, plan, dontAsk or bypassPermissions
    #[arg(long, value_name = "MODE", help_heading = "Permissions", conflicts_with = "yolo")]
    permission_mode: Option<Mode>,
    /// Never ask, and allow everything except what a deny rule forbids
    #[arg(long, alias = "dangerously-skip-permissions", help_heading = "Permissions")]
    yolo: bool,
    /// Allow matching tool calls, for example "Bash(npm test:*)"
    #[arg(
        long,
        alias = "allowedTools",
        alias = "allowed-tools",
        value_name = "RULE",
        help_heading = "Permissions"
    )]
    allow: Vec<String>,
    /// Forbid matching tool calls
    #[arg(
        long,
        alias = "disallowedTools",
        alias = "disallowed-tools",
        value_name = "RULE",
        help_heading = "Permissions"
    )]
    deny: Vec<String>,
    /// Open another folder as well
    #[arg(long, value_name = "DIR", help_heading = "Permissions")]
    add_dir: Vec<PathBuf>,
    /// Trust this project, just this once: its hooks, MCP servers, extensions, allow rules and git programs
    #[arg(long, help_heading = "Permissions")]
    trust: bool,

    /// Offer only these tools, separated by commas. "minimal" means read, write, edit and bash
    #[arg(short, long, value_delimiter = ',', help_heading = "Tools")]
    tools: Option<Vec<String>>,
    /// Leave out these tools
    #[arg(long, value_delimiter = ',', value_name = "TOOLS", help_heading = "Tools")]
    exclude_tools: Vec<String>,
    /// Load an extension from this file or folder
    #[arg(short, long, value_name = "PATH", help_heading = "Tools")]
    extension: Vec<PathBuf>,
    /// Do not load the extensions in your folders and settings
    #[arg(long, help_heading = "Tools")]
    no_extensions: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
enum Format {
    /// Only the answer
    Text,
    /// One JSON object with the answer, the cost and the session
    Json,
    /// One JSON object per line for everything that happens
    StreamJson,
}

#[derive(Subcommand)]
enum Command {
    /// Take commands as JSON lines on stdin, for other programs
    Rpc(Box<RunArgs>),
    /// Work with an editor over the Agent Client Protocol
    Acp(Box<RunArgs>),
    /// List saved sessions
    Sessions {
        /// Show the sessions of every folder
        #[arg(long)]
        all: bool,
        #[arg(long)]
        json: bool,
        #[command(subcommand)]
        action: Option<SessionAction>,
    },
    /// Write a session as an HTML page, to read or to share
    Export {
        /// The session, given by id, name or file. Without it, the last one of this folder
        session: Option<String>,
        /// Where to write the page. "-" prints it
        #[arg(short, long, value_name = "FILE")]
        output: Option<PathBuf>,
    },
    /// List models
    Models {
        /// Show models whose name contains this, also of providers without a key
        search: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// Trust a folder: its hooks, MCP servers, extensions, allow rules and git programs
    Trust {
        /// Do not ask first
        #[arg(short, long, conflicts_with_all = ["revoke", "list"])]
        yes: bool,
        /// Take the trust back
        #[arg(long)]
        revoke: bool,
        /// Show all answers
        #[arg(long, conflicts_with = "revoke")]
        list: bool,
        dir: Option<PathBuf>,
    },
    /// List, add and remove MCP servers
    Mcp {
        #[command(subcommand)]
        action: Option<mcp::Action>,
    },
    /// List extensions and check that they start
    Extensions {
        #[arg(long)]
        json: bool,
    },
    /// Show or change your settings
    Config {
        #[command(subcommand)]
        action: Option<ConfigAction>,
    },
    /// Check the setup
    Doctor,
}

#[derive(Subcommand)]
enum SessionAction {
    /// Delete sessions
    Delete {
        /// Ids, names or files
        #[arg(required = true)]
        sessions: Vec<String>,
    },
}

#[derive(Subcommand)]
enum ConfigAction {
    /// Print one setting, for example: vh config get permissions.allow
    Get { key: String },
    /// Change one setting, for example: vh config set model sonnet:high
    Set {
        key: String,
        /// JSON, or plain text. Several values make a list
        #[arg(required = true)]
        value: Vec<String>,
    },
    /// Remove one setting
    Unset { key: String },
    /// Print where the settings file is
    Path,
}

/// The exit code after a run that the user stopped.
const INTERRUPTED: u8 = 130;

pub fn main() -> ExitCode {
    let cli = Cli::parse();
    let runtime = match tokio::runtime::Builder::new_multi_thread().enable_all().build() {
        Ok(runtime) => runtime,
        Err(error) => {
            warn(format!("vh: {error}"));
            return ExitCode::FAILURE;
        }
    };
    let code = runtime.block_on(run(cli)).unwrap_or_else(|error| {
        warn(format!("vh: {error:#}"));
        1
    });
    // A thread that waits for input would keep the program alive.
    runtime.shutdown_timeout(Duration::from_millis(200));
    ExitCode::from(code)
}

async fn run(cli: Cli) -> anyhow::Result<u8> {
    // Conversations and keys are nobody else's business. Whoever needs the folder reports that it
    // is missing.
    let _ = create_private_dir(&Home::from_env().0);
    match cli.command {
        None => start(cli.start).await,
        Some(Command::Rpc(args)) => rpc::run(&args).await,
        Some(Command::Acp(args)) => acp::run(&args).await,
        Some(Command::Sessions { all, json, action }) => match action {
            None => admin::sessions(all, json),
            Some(SessionAction::Delete { sessions }) => admin::delete_sessions(&sessions),
        },
        Some(Command::Export { session, output }) => {
            export::run(session.as_deref(), output.as_deref())
        }
        Some(Command::Models { search, json }) => admin::models(search.as_deref(), json),
        Some(Command::Trust { list: true, .. }) => admin::trusted(),
        Some(Command::Trust { revoke: true, dir, .. }) => admin::distrust(dir),
        Some(Command::Trust { yes, dir, .. }) => admin::trust(yes, dir),
        Some(Command::Mcp { action }) => mcp::run(action).await,
        Some(Command::Extensions { json }) => extensions::run(json).await,
        Some(Command::Config { action }) => admin::config(action),
        Some(Command::Doctor) => admin::doctor(),
    }
}

async fn start(args: StartArgs) -> anyhow::Result<u8> {
    if args.print || !has_terminal() || args.output_format != Format::Text {
        return print::run(&args).await;
    }
    tui::run(&args).await
}

/// Whether somebody is there who can answer a question.
fn has_terminal() -> bool {
    std::io::stdin().is_terminal() && std::io::stdout().is_terminal()
}

/// Asks for a decision. Everything but a clear yes means no.
fn confirms(question: &str) -> bool {
    let mut out = std::io::stdout().lock();
    let _ = write!(out, "{question} [y/N] ").and_then(|()| out.flush());
    let mut answer = String::new();
    let _ = std::io::stdin().read_line(&mut answer);
    matches!(answer.trim().to_lowercase().as_str(), "y" | "yes")
}

/// Writes a line to stdout. When nobody reads it any more, for example after `| head`, the program
/// ends quietly. As long as an agent is there, [`tell`] is the right one: its commands have to end
/// as well.
fn say(line: impl std::fmt::Display) {
    if !tell(line) {
        std::process::exit(0);
    }
}

/// Writes a line to stdout. Returns whether somebody can still read it.
fn tell(line: impl std::fmt::Display) -> bool {
    let mut out = std::io::stdout().lock();
    let line = harmless(line.to_string(), out.is_terminal());
    writeln!(out, "{line}").and_then(|()| out.flush()).is_ok()
}

/// Writes a line to stderr.
fn warn(line: impl std::fmt::Display) {
    let mut out = std::io::stderr().lock();
    let line = harmless(line.to_string(), out.is_terminal());
    let _ = writeln!(out, "{line}");
}

/// Much of what is written comes from a model, a web page or a project. Escape sequences in it must
/// not control the user's terminal. Files and other programs get the text as it is.
fn harmless(line: String, on_terminal: bool) -> String {
    if on_terminal { clean(&line) } else { line }
}

#[cfg(test)]
mod tests {
    use clap::CommandFactory;

    use super::*;

    #[test]
    fn nothing_that_is_said_controls_the_terminal() {
        let line = "a\tb \u{1b}[8mhidden\u{1b}[0m \u{1b}]0;title\u{7}end\nnext";
        assert_eq!(harmless(line.into(), true), "a\tb hidden end\nnext");
        assert_eq!(harmless(line.into(), false), line);
    }

    #[test]
    fn the_arguments_are_consistent() {
        Cli::command().debug_assert();
    }

    #[test]
    fn prompts_and_commands_can_be_told_apart() {
        let cli = Cli::parse_from(["vh", "-p", "-m", "opus:high", "fix", "it", "@a.txt"]);
        assert!(cli.command.is_none() && cli.start.print);
        assert_eq!(cli.start.prompt, ["fix", "it", "@a.txt"]);
        assert_eq!(cli.start.run.model.as_deref(), Some("opus:high"));

        assert!(matches!(Cli::parse_from(["vh", "doctor"]).command, Some(Command::Doctor)));
        let cli = Cli::parse_from(["vh", "rpc", "--yolo", "--tools", "read,bash"]);
        let Some(Command::Rpc(args)) = cli.command else { panic!("not rpc") };
        assert!(args.yolo);
        assert_eq!(args.tools.unwrap(), ["read", "bash"]);
        assert_eq!(Cli::parse_from(["vh", "-r"]).start.run.resume.as_deref(), Some(""));
        assert!(Cli::try_parse_from(["vh", "--effort", "huge"]).is_err());
    }
}
