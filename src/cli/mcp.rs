//! `vh mcp`: the MCP servers in the settings.

use std::{path::PathBuf, sync::Arc, time::Duration};

use anyhow::{Context, bail};
use clap::{Args, Subcommand, ValueEnum};
use serde::Deserialize;
use serde_json::{Map, Value, json};

use super::{
    admin::{current_dir, table},
    say,
    setup::NOT_TRUSTED,
    warn,
};
use crate::{
    agent::Unattended,
    config::{self, Loaded},
    mcp::{Host, ServerConfig, Servers, State},
    paths::{self, Home},
    read,
    util::first_line,
};

#[derive(Subcommand)]
pub enum Action {
    /// List the servers and check that they work. This is the default
    List {
        #[arg(long)]
        json: bool,
    },
    /// Add a server
    #[command(after_help = "Examples:
  vh mcp add docs https://example.com/mcp
  vh mcp add github https://api.githubcopilot.com/mcp -H 'Authorization: Bearer ${GITHUB_TOKEN}'
  vh mcp add files -- npx -y @modelcontextprotocol/server-filesystem ~/notes
  vh mcp add db -e DATABASE_URL='${DATABASE_URL}' -- my-db-server --read-only

${NAME} is replaced when the server starts, so that the secret itself is not in the file.
The arguments of `claude mcp add` work as well.")]
    Add(AddArgs),
    /// Add a server from its settings in JSON
    AddJson {
        /// How the agent and permission rules call it
        name: String,
        /// For example '{"type": "http", "url": "https://example.com/mcp"}'
        json: String,
        #[command(flatten)]
        place: Place,
    },
    /// Remove a server
    Remove {
        name: String,
        #[command(flatten)]
        place: Place,
    },
    /// Show what the tools of a server do
    Tools {
        /// Only this server
        server: Option<String>,
        /// Include the arguments
        #[arg(long)]
        json: bool,
    },
}

#[derive(Args)]
pub struct AddArgs {
    /// How the agent and permission rules call it, for example github
    name: String,
    /// The address of an HTTP server, or a command. Put -- before a command with options
    #[arg(required = true, value_name = "URL | COMMAND")]
    target: Vec<String>,
    #[command(flatten)]
    place: Place,
    /// What kind of server it is. Follows from the address or the command if you leave it out
    #[arg(short, long)]
    transport: Option<Transport>,
    /// An environment variable for the command
    #[arg(short, long, value_name = "NAME=VALUE")]
    env: Vec<String>,
    /// A header for every request to the address
    #[arg(short = 'H', long, value_name = "NAME: VALUE")]
    header: Vec<String>,
    /// Give up on a tool call after this many milliseconds
    #[arg(long, value_name = "MS")]
    timeout: Option<u64>,
}

#[derive(Clone, Copy, PartialEq, ValueEnum)]
enum Transport {
    Stdio,
    #[value(alias = "streamable-http")]
    Http,
    #[value(hide = true)]
    Sse,
}

/// Where a server is saved.
#[derive(Args)]
pub struct Place {
    /// In this project's .mcp.json, for everyone who works on it
    #[arg(long, conflicts_with = "scope")]
    project: bool,
    /// For you everywhere, for everyone in this project, or for you in this project
    #[arg(short, long, default_value = "user", hide_default_value = true)]
    scope: Scope,
}

#[derive(Clone, Copy, PartialEq, ValueEnum)]
enum Scope {
    User,
    Project,
    Local,
}

impl Place {
    fn scope(&self) -> Scope {
        if self.project { Scope::Project } else { self.scope }
    }
}

impl Scope {
    const ALL: [Self; 3] = [Self::User, Self::Project, Self::Local];

    fn file(self) -> anyhow::Result<PathBuf> {
        let root = || Ok::<_, anyhow::Error>(paths::project_root(&current_dir()?));
        Ok(match self {
            Self::User => Home::from_env().join("settings.json"),
            Self::Project => root()?.join(".mcp.json"),
            Self::Local => root()?.join(".vocs-harness/settings.local.json"),
        })
    }

    /// What to write behind a command so that it means this file.
    fn flag(self) -> &'static str {
        match self {
            Self::User => "",
            Self::Project => " --project",
            Self::Local => " --scope local",
        }
    }
}

pub async fn run(action: Option<Action>) -> anyhow::Result<u8> {
    match action.unwrap_or(Action::List { json: false }) {
        Action::List { json } => list(json).await,
        Action::Add(args) => add(&args.name, describe(&args)?, args.place.scope()),
        Action::AddJson { name, json, place } => add(&name, parse(&json)?, place.scope()),
        Action::Remove { name, place } => remove(&name, place.scope()),
        Action::Tools { server, json } => tools(server.as_deref(), json).await,
    }
}

fn has_server(path: &std::path::Path, name: &str) -> bool {
    let text = read::text(path).map(|(text, _)| text).unwrap_or_default();
    let value: Value = serde_json::from_str(&text).unwrap_or_default();
    value["mcpServers"].get(name).is_some()
}

/// Splits `NAME=VALUE` or `Name: value`.
fn pairs(items: &[String], separator: char) -> anyhow::Result<Map<String, Value>> {
    let split = |item: &String| match item.split_once(separator) {
        Some((name, value)) if !name.trim().is_empty() => {
            Ok((name.trim().to_owned(), Value::from(value.trim())))
        }
        _ => bail!("\"{item}\" has no \"{separator}\" between a name and a value"),
    };
    items.iter().map(split).collect()
}

fn describe(args: &AddArgs) -> anyhow::Result<Value> {
    let first = &args.target[0];
    let is_url = first.starts_with("http://") || first.starts_with("https://");
    match args.transport {
        Some(Transport::Sse) => check(&json!({"type": "sse", "url": first}))?,
        Some(Transport::Http) if !is_url => {
            bail!("a server of the type http needs an address such as https://example.com/mcp")
        }
        Some(Transport::Stdio) if is_url => {
            bail!("a server of the type stdio needs a command, not an address")
        }
        _ => {}
    }
    let mut server = if is_url {
        if args.target.len() > 1 {
            bail!("an address takes no arguments; found \"{}\"", args.target[1]);
        }
        if !args.env.is_empty() {
            bail!("--env is for commands. An address takes --header");
        }
        let mut server = json!({"type": "http", "url": first});
        if !args.header.is_empty() {
            server["headers"] = pairs(&args.header, ':')?.into();
        }
        server
    } else {
        if !args.header.is_empty() {
            bail!("--header is for addresses. A command takes --env");
        }
        let mut server = json!({"command": first});
        if args.target.len() > 1 {
            server["args"] = args.target[1..].into();
        }
        if !args.env.is_empty() {
            server["env"] = pairs(&args.env, '=')?.into();
        }
        server
    };
    if let Some(timeout) = args.timeout {
        server["timeout"] = timeout.into();
    }
    Ok(server)
}

fn parse(text: &str) -> anyhow::Result<Value> {
    let server = serde_json::from_str(text).with_context(|| {
        let lost = "the settings are not valid JSON, because the quotes got lost on the way. In Windows PowerShell, write \\\" for each of them";
        if text.contains('"') { "the settings are not valid JSON" } else { lost }
    })?;
    check(&server)?;
    Ok(server)
}

/// Makes sure that a server with these settings can start.
fn check(server: &Value) -> anyhow::Result<()> {
    let config = ServerConfig::deserialize(server).context("the settings do not fit a server")?;
    config.problem().map_or(Ok(()), |problem| bail!(problem))
}

fn add(name: &str, server: Value, scope: Scope) -> anyhow::Result<u8> {
    let fits = |c: char| c.is_ascii_alphanumeric() || "-_.".contains(c);
    if name.is_empty() || !name.chars().all(fits) {
        bail!("the name \"{name}\" may only have letters, digits, \"-\", \"_\" and \".\"");
    }
    let path = scope.file()?;
    if has_server(&path, name) {
        bail!(
            "{} already has a server \"{name}\". Remove it first: vh mcp remove {name}{}",
            paths::tilde(&path),
            scope.flag()
        );
    }
    config::update(&path, &["mcpServers", name], Some(server.clone()))?;
    say(format!("Added {name} to {}. Check it with: vh mcp", paths::tilde(&path)));
    let values = [&server["env"], &server["headers"]].into_iter().filter_map(Value::as_object);
    let plain = |value: &Value| !value.as_str().unwrap_or_default().contains("${");
    if scope == Scope::Project
        && let Some((name, _)) = values.flatten().find(|(_, value)| plain(value))
    {
        say(format!(
            "Everyone with access to the project can read the value of {name} there. For a secret, use a variable such as ${{NAME}}."
        ));
    }
    if scope != Scope::User {
        let loaded = config::load(&Home::from_env(), &current_dir()?, None);
        if !loaded.trusted {
            say("The servers of a project only start in trusted folders: vh trust");
        }
    }
    Ok(0)
}

fn remove(name: &str, scope: Scope) -> anyhow::Result<u8> {
    let path = scope.file()?;
    if !has_server(&path, name) {
        let mut problem = format!("{} has no server \"{name}\"", paths::tilde(&path));
        for other in Scope::ALL {
            let path = other.file()?;
            if has_server(&path, name) {
                let (path, flag) = (paths::tilde(&path), other.flag());
                problem += &format!(". {path} has it: vh mcp remove {name}{flag}");
            }
        }
        bail!(problem);
    }
    config::update(&path, &["mcpServers", name], None)?;
    say(format!("Removed {name} from {}", paths::tilde(&path)));
    Ok(0)
}

/// Connects to the servers of this folder, or to one of them.
async fn connect(only: Option<&str>) -> anyhow::Result<(Loaded, Servers)> {
    let cwd = current_dir()?;
    let loaded = config::load(&Home::from_env(), &cwd, None);
    for warning in &loaded.warnings {
        warn(format!("vh: {warning}"));
    }
    let mut configs = loaded.settings.mcp_servers.clone();
    if let Some(name) = only {
        configs.retain(|other, _| other == name);
        if configs.is_empty() {
            bail!("there is no server \"{name}\"");
        }
    }
    let servers = Servers::new(&configs, Host { cwd, frontend: Arc::new(Unattended) });
    servers.start(&(Arc::new(|_: &str, _: &str| {}) as _));
    servers.settle(Duration::from_secs(90)).await;
    Ok((loaded, servers))
}

async fn list(as_json: bool) -> anyhow::Result<u8> {
    let (loaded, servers) = connect(None).await?;
    let summary = servers.summary();
    servers.close().await;
    let off = loaded.settings.mcp_servers.iter().filter(|(_, config)| config.disabled);
    if as_json {
        let rows: Vec<Value> = summary
            .iter()
            .map(|(name, ready, text)| json!({"name": name, "ready": ready, "text": text}))
            .chain(off.map(|(name, _)| json!({"name": name, "ready": false, "text": "disabled"})))
            .collect();
        say(serde_json::to_string_pretty(&rows)?);
    } else {
        let mut rows: Vec<Vec<String>> = summary
            .iter()
            .map(|(name, ready, text)| {
                vec![if *ready { "ok" } else { "!!" }.into(), name.clone(), text.clone()]
            })
            .collect();
        rows.extend(off.map(|(name, _)| vec!["-".into(), name.clone(), "disabled".into()]));
        if rows.is_empty() {
            say("There are no MCP servers here. Add one with: vh mcp add NAME URL | COMMAND");
        }
        table(&rows);
        if loaded.needs_trust {
            say(format!("\n{NOT_TRUSTED}"));
        }
    }
    Ok(u8::from(summary.iter().any(|(_, ready, _)| !ready)))
}

async fn tools(only: Option<&str>, as_json: bool) -> anyhow::Result<u8> {
    let (_, servers) = connect(only).await?;
    let mut rows = Vec::new();
    let mut all = Vec::new();
    let mut failed = false;
    for server in &servers.list {
        match server.state() {
            State::Ready(client) => {
                for tool in client.known_tools().iter() {
                    let name = format!("{}/{}", server.name, tool.name);
                    rows.push(vec![name.clone(), first_line(&tool.description, 100)]);
                    all.push(json!({
                        "tool": name,
                        "description": tool.description,
                        "readOnly": tool.read_only,
                        "arguments": tool.schema,
                    }));
                }
            }
            State::Failed(problem) => {
                failed = true;
                warn(format!("vh: {}: {problem}", server.name));
            }
            State::Waiting | State::Connecting => {}
        }
    }
    servers.close().await;
    if as_json {
        say(serde_json::to_string_pretty(&all)?);
    } else {
        table(&rows);
    }
    Ok(u8::from(failed))
}

#[cfg(test)]
mod tests {
    use clap::Parser;

    use super::*;

    #[derive(Parser)]
    struct Line {
        #[command(flatten)]
        args: AddArgs,
    }

    fn server(line: &[&str]) -> anyhow::Result<Value> {
        describe(&Line::try_parse_from([&["add"], line].concat())?.args)
    }

    #[test]
    fn servers_are_described_in_the_usual_way() {
        assert_eq!(
            server(&["x", "https://a.b/mcp", "-H", "Authorization: Bearer ${T}"]).unwrap(),
            json!({"type": "http", "url": "https://a.b/mcp", "headers": {"Authorization": "Bearer ${T}"}})
        );
        assert_eq!(
            server(&["x", "-e", "A=b=c", "--timeout", "5000", "--", "npx", "-y", "thing"]).unwrap(),
            json!({"command": "npx", "args": ["-y", "thing"], "env": {"A": "b=c"}, "timeout": 5000})
        );
        assert!(server(&["-e", "A", "x", "npx"]).is_err());
        assert!(server(&["-e", "A=1", "x", "https://a.b"]).is_err());
        assert!(server(&["-H", "A: 1", "x", "npx"]).is_err());
        assert!(server(&["x", "https://a.b", "more"]).is_err());
        assert!(server(&["x"]).is_err());
    }

    /// These are from its documentation.
    #[test]
    fn the_arguments_of_claude_code_work_as_well() {
        let words = |line: &str| crate::util::split_words(line);
        for (line, expected) in [
            (
                "--transport http notion https://mcp.notion.com/mcp",
                json!({"type": "http", "url": "https://mcp.notion.com/mcp"}),
            ),
            (
                "--transport http api https://a.b/mcp --header \"Authorization: Bearer x\"",
                json!({"type": "http", "url": "https://a.b/mcp", "headers": {"Authorization": "Bearer x"}}),
            ),
            (
                "--env KEY=v --transport stdio airtable -- npx -y airtable-mcp-server",
                json!({"command": "npx", "args": ["-y", "airtable-mcp-server"], "env": {"KEY": "v"}}),
            ),
            (
                "--transport http paypal --scope project https://mcp.paypal.com/mcp",
                json!({"type": "http", "url": "https://mcp.paypal.com/mcp"}),
            ),
        ] {
            let words = words(line);
            let words: Vec<&str> = words.iter().map(String::as_str).collect();
            assert_eq!(server(&words).unwrap(), expected, "{line}");
        }
        let problem = |line: &[&str]| server(line).unwrap_err().to_string();
        assert!(problem(&["-t", "sse", "x", "https://a.b/sse"]).contains("often ends in /mcp"));
        assert!(problem(&["-t", "http", "x", "npx"]).contains("needs an address"));
        assert!(problem(&["-t", "stdio", "x", "https://a.b"]).contains("needs a command"));

        assert!(parse(r#"{"type": "http", "url": "https://a.b", "headers": {"A": "b"}}"#).is_ok());
        assert!(parse(r#"{"type": "stdio", "command": "x", "args": ["y"]}"#).is_ok());
        for text in ["{", "[]", r#"{"type": "http"}"#, r#"{"command": 1}"#, "{}"] {
            assert!(parse(text).is_err(), "{text}");
        }
    }
}
