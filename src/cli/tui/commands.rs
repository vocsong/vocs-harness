//! The commands of the interface, which begin with a slash.

use std::{fmt::Write as _, path::Path};

use super::{
    app::{App, OnStop},
    blocks::spent,
    complete::Item,
    keys::{ACTIONS, Action},
};
use crate::{
    agent::{Agent, CommandInfo, Level, When},
    cli::export::{self, CAUTION},
    config::{self, Trust},
    paths::{self, PROJECT_DIR},
    permissions::Mode,
    session::{Session, list},
    types::Effort,
    util::{first_line, format_tokens, plural},
};

pub struct Command {
    pub name: &'static str,
    pub aliases: &'static [&'static str],
    /// What to write after the name.
    pub hint: &'static str,
    pub about: &'static str,
}

const fn command(
    name: &'static str,
    aliases: &'static [&'static str],
    hint: &'static str,
    about: &'static str,
) -> Command {
    Command { name, aliases, hint, about }
}

pub const BUILT_IN: &[Command] = &[
    command("help", &[], "", "show the important keys, and all commands"),
    command("keys", &[], "", "show all keys, and their names for the settings"),
    command("model", &[], "[name]", "choose the model"),
    command("effort", &["thinking"], "[level]", "choose how hard the model works"),
    command("mode", &[], "[mode]", "choose what the agent may do without asking"),
    command("plan", &[], "[prompt]", "switch to plan mode, which changes nothing"),
    command("new", &["clear"], "", "start a new conversation"),
    command("resume", &["sessions"], "[session]", "go on with an earlier session of this folder"),
    command("rewind", &["undo", "checkpoint"], "", "go back to an earlier prompt, also with files"),
    command("tree", &[], "", "go to any point of the session, on any branch"),
    command("fork", &[], "", "go on in a copy of the session"),
    command("name", &["rename"], "[name]", "name the session"),
    command("compact", &[], "[what to keep]", "summarize the conversation to free the context"),
    command("copy", &[], "", "copy the last answer"),
    command("export", &[], "[file]", "write the conversation as an HTML page"),
    command(
        "session",
        &["status", "cost", "usage"],
        "",
        "show the session, its files and its cost",
    ),
    command("jobs", &["tasks"], "[job | stop job]", "show background jobs, or stop one"),
    command("permissions", &["allow"], "[allow rule]", "show the permission rules, or add one"),
    command("mcp", &[], "[reconnect server]", "show the MCP servers"),
    command("extensions", &[], "", "show the extensions"),
    command("skills", &[], "", "show the skills"),
    command("agents", &[], "", "show the types of subagents"),
    command("init", &[], "", "let the agent write an AGENTS.md for this project"),
    command("trust", &[], "", "trust this project: its hooks, servers, extensions and rules"),
    command("reload", &[], "", "read instructions, skills, commands and extensions again"),
    command("quit", &["exit"], "", "quit"),
];

pub fn find(name: &str) -> Option<&'static Command> {
    BUILT_IN.iter().find(|command| command.name == name || command.aliases.contains(&name))
}

/// Whether the user can start it. What they made themselves takes the place of a command that is
/// built in, but a project that they do not trust cannot do that, for example with `/trust`.
pub fn is_in_reach(command: &CommandInfo) -> bool {
    command.trusted || find(&command.name).is_none()
}

/// Splits `/name arguments`. A path like `/usr/bin` is something else.
pub fn split(text: &str) -> Option<(&str, &str)> {
    let line = text.strip_prefix('/')?;
    let (name, arguments) = line.split_once(char::is_whitespace).unwrap_or((line, ""));
    (!name.is_empty() && !name.contains('/')).then_some((name, arguments.trim()))
}

/// The keys that everybody needs.
const IMPORTANT: &[Action] = &[
    Action::Send,
    Action::Queue,
    Action::Unqueue,
    Action::NewLine,
    Action::Stop,
    Action::Cancel,
    Action::Quit,
    Action::Mode,
    Action::Model,
    Action::Details,
    Action::OpenEditor,
    Action::PasteImage,
    Action::CopyReply,
    Action::History,
    Action::Complete,
];

const INIT: &str = "Write an AGENTS.md in the root of this project. Agents that work here read it at the start of every session, so it has to be short and true: only what they need and cannot see at a glance.

Look at the project first: its README, its build files and CI configuration, existing instructions for agents or contributors, and enough of the code to know how it is built up. Then write down:
- the commands to build, test and lint, and how to run a single test
- the structure, as far as it takes several files to understand it
- conventions and traps that a newcomer would get wrong

Leave out what is obvious, general advice, and anything that you did not verify. If there is an AGENTS.md already, improve it instead of replacing it.";

impl App {
    pub fn command(&mut self, agent: &Agent, command: &Command, arguments: &str) {
        match command.name {
            "help" => self.help(),
            "keys" => self.show_keys(),
            "model" if arguments.is_empty() => self.pick_model(),
            "model" => match agent.set_model(arguments) {
                Ok(model) => self.note(Level::Info, format!("The model is {}.", model.name)),
                Err(error) => self.note(Level::Error, sentence(&error)),
            },
            "effort" if arguments.is_empty() => self.pick_effort(),
            "effort" => {
                let effort =
                    arguments.parse::<Effort>().and_then(|effort| agent.set_effort(effort));
                match effort {
                    Ok(effort) => self.note(Level::Info, format!("The effort is {effort}.")),
                    Err(error) => self.note(Level::Error, sentence(&error)),
                }
            }
            "mode" if arguments.is_empty() => self.pick_mode(),
            "mode" => match arguments.parse::<Mode>() {
                Ok(mode) if !self.modes().contains(&mode) && mode != Mode::DontAsk => {
                    self.note(
                        Level::Error,
                        "That mode never asks, so it has to be chosen at the start: vh --yolo",
                    );
                }
                Ok(mode) => {
                    agent.set_mode(mode);
                    self.note(Level::Info, format!("{}.", mode.description()));
                }
                Err(error) => self.note(Level::Error, sentence(&error)),
            },
            "plan" => {
                agent.set_mode(Mode::Plan);
                if arguments.is_empty() {
                    self.note(Level::Info, format!("{}.", Mode::Plan.description()));
                } else {
                    self.send(agent, arguments, Vec::new(), None, When::Steer);
                }
            }
            "new" => {
                let agent = agent.clone();
                let work = async move { agent.new_session().await };
                self.spawn("Starting again", OnStop::Agent, work, Self::report);
            }
            "resume" if arguments.is_empty() => self.pick_session(),
            "resume" => match list::find(agent.home(), agent.cwd(), arguments) {
                Ok(path) => self.resume(path),
                Err(error) => self.note(Level::Error, format!("{error:#}")),
            },
            "rewind" => self.pick_prompt(),
            "tree" => self.pick_entry(),
            "fork" => {
                let old = {
                    let session = agent.session();
                    let is_kept = session.path().is_some() && !session.prompts().is_empty();
                    is_kept.then(|| session.id().to_owned())
                };
                let Some(old) = old else {
                    // There would be no way back to the original.
                    return self.note(Level::Info, "There is no saved conversation to copy.");
                };
                let agent = agent.clone();
                let work = async move { agent.fork(None).await };
                self.spawn("Copying the session", OnStop::Agent, work, move |app, result| {
                    if result.is_ok() {
                        let text =
                            format!("This is a copy now. The original: vh -r {}", short(&old));
                        app.note(Level::Info, text);
                    }
                    app.report(result);
                });
            }
            "name" if arguments.is_empty() => self.ask_name(),
            "name" => agent.rename(&first_line(arguments, 200)),
            "compact" => {
                let (agent, wish) = (agent.clone(), arguments.to_owned());
                let work = async move {
                    agent.compact(Some(wish.as_str()).filter(|wish| !wish.is_empty())).await
                };
                self.spawn("Summarizing the conversation", OnStop::Agent, work, |app, result| {
                    app.report(result.map_err(anyhow::Error::msg));
                });
            }
            "copy" => self.copy_reply(),
            "export" => {
                let events = agent.history();
                let to = Some(arguments).filter(|file| !file.is_empty()).map(Path::new);
                match export::write(&agent.session(), &events, to, agent.cwd()) {
                    Ok(path) => {
                        let text = format!("Written to {}. {CAUTION}", paths::tilde(&path));
                        self.note(Level::Info, text);
                    }
                    Err(error) => self.report(Err(error)),
                }
            }
            "session" => self.show_session(agent),
            "jobs" => self.jobs(agent, arguments),
            "permissions" => self.permissions(agent, arguments),
            "mcp" => self.servers(agent, arguments),
            "extensions" => self.show_extensions(agent),
            "skills" => self.show_skills(agent),
            "agents" => self.show_agents(agent),
            "init" => {
                self.transcript.abbreviate(INIT, "/init");
                self.send(agent, INIT, Vec::new(), None, When::Later);
            }
            "trust" => self.ask_trust(),
            "reload" => {
                let agent = agent.clone();
                let work = async move { agent.reload().await };
                self.spawn("Reading everything again", OnStop::Nothing, work, |app, result| match result {
                    Ok(()) => app.note(Level::Info, "Instructions, skills, commands, agent types and extensions are up to date. Settings are read when vh starts."),
                    Err(error) => app.report(Err(anyhow::Error::msg(error))),
                });
            }
            "quit" => self.quit(),
            other => unreachable!("there is no command {other}"),
        }
    }

    /// Tells when something did not work.
    pub fn report(&mut self, result: anyhow::Result<()>) {
        if let Err(error) = result {
            self.note(Level::Error, sentence(&format!("{error:#}")));
        }
    }

    /// What can follow after a command.
    pub fn values(&self, name: &str) -> Vec<Item> {
        let Some(agent) = &self.agent else { return Vec::new() };
        match name {
            "model" => self
                .ready_models(agent)
                .into_iter()
                .map(|model| Item::new(model.full_name(), model.name.clone()))
                .collect(),
            "effort" => {
                let efforts = agent.model().efforts.clone();
                efforts.iter().map(|(effort, _)| Item::new(effort.as_str(), "")).collect()
            }
            "mode" => {
                let modes = self.modes();
                modes.iter().map(|mode| Item::new(mode.as_str(), mode.description())).collect()
            }
            "jobs" => {
                let jobs = agent.jobs().list();
                let running = jobs.iter().rev().filter(|job| job.is_running());
                let stop = running.map(|job| Item::new(format!("stop {}", job.id), &*job.title));
                let show = jobs.iter().rev().map(|job| Item::new(&*job.id, &*job.title));
                show.chain(stop).collect()
            }
            "mcp" => {
                let servers = agent.mcp().map_or(&[][..], |servers| &servers.list);
                let item = |name: &str| Item::new(format!("reconnect {name}"), "");
                servers.iter().map(|server| item(&server.name)).collect()
            }
            _ => Vec::new(),
        }
    }

    // Pages --------------------------------------------------------------------------------------

    fn help(&mut self) {
        let mut text = String::from("| Key | What it does |\n|---|---|\n");
        for (action, _, usual, about) in ACTIONS {
            let keys = self.stage.keys.all(*action, usual, &self.begin.keys);
            if IMPORTANT.contains(action) && !keys.is_empty() {
                let _ = writeln!(text, "| {} | {about} |", plain(&keys));
            }
        }
        text.push_str("\n| Command | What it does |\n|---|---|\n");
        let own = self.agent.as_ref().map_or_else(Vec::new, Agent::commands);
        let own: Vec<CommandInfo> = own.into_iter().filter(is_in_reach).collect();
        let is_replaced = |name: &str| own.iter().any(|command| command.name == name);
        for command in BUILT_IN.iter().filter(|command| !is_replaced(command.name)) {
            let name = usage(command.name, command.hint);
            let _ = writeln!(text, "| {} | {} |", plain(&name), command.about);
        }
        for command in &own {
            let about = first_line(&command.description, 100);
            let name = usage(&command.name, &command.hint);
            let _ = writeln!(text, "| {} | {} |", plain(&name), plain(&about));
        }
        text.push_str("\n- `@path` mentions a file, and attaches an image\n");
        text.push_str("- `!command` runs a command in your shell. The agent sees it with your next message; with `!!` it does not\n");
        text.push_str("- What you write while the agent works reaches it after its current step\n");
        text.push_str("- To change something about `vh` itself, just ask the agent: it knows its own documentation\n");
        self.transcript.page(text);
    }

    fn show_keys(&mut self) {
        let mut text = String::from("| Key | What it does | Name |\n|---|---|---|\n");
        for (action, name, usual, about) in ACTIONS {
            let keys = self.stage.keys.all(*action, usual, &self.begin.keys);
            // Only Unix knows how to do that.
            if *action != Action::Suspend || cfg!(unix) {
                let _ = writeln!(text, "| {} | {about} | {name} |", plain(&keys));
            }
        }
        let settings = code(&paths::tilde(&self.begin.home.join("settings.json")));
        let _ = write!(
            text,
            "\n`\"keys\": {{\"queue\": [\"ctrl+q\", \"f2\"]}}` in {settings} gives an action other keys.\n"
        );
        self.transcript.page(text);
    }

    fn show_session(&mut self, agent: &Agent) {
        let status = agent.status();
        let resources = agent.resources();
        let mut text = String::new();
        let mut add = |name: &str, value: String| {
            let _ = writeln!(text, "- **{name}:** {value}");
        };
        if let Some(name) = &status.session_name {
            add("Name", plain(name));
        }
        add("Session", format!("`{}`", status.session_id));
        add(
            "File",
            match &status.session_file {
                Some(file) => code(&paths::tilde(file)),
                None => "not saved".into(),
            },
        );
        add("Folder", code(&paths::tilde(&status.cwd)));
        let effort = status.effort.map(|effort| format!(", effort {effort}")).unwrap_or_default();
        add("Model", format!("{} (`{}`{effort})", agent.model().name, status.model));
        add("Mode", format!("{}. {}", status.mode.label(), status.mode.description()));
        let (used, limit) = (status.context_tokens, status.context_limit);
        add("Context", format!("{} of {} tokens", format_tokens(used), format_tokens(limit)));
        add("Used so far", spent(&status.usage));
        add("Tools", agent.tool_names().join(", "));
        let files = resources.instructions.iter().map(|file| code(&paths::tilde(&file.path)));
        let files: Vec<String> = files.collect();
        if !files.is_empty() {
            add("Instructions", files.join(", "));
        }
        self.transcript.page(text);
    }

    fn jobs(&mut self, agent: &Agent, arguments: &str) {
        let (first, second) = arguments.split_once(' ').unwrap_or((arguments, ""));
        let stops = matches!(first, "stop" | "kill");
        let id = if stops { second.trim() } else { first };
        if id.is_empty() {
            let jobs = agent.jobs().list();
            if jobs.is_empty() {
                self.note(Level::Info, "There are no background jobs.");
                return;
            }
            let lines = jobs.iter().map(|job| {
                format!("- {}: {}\n", plain(&job.describe()), code(&first_line(&job.title, 200)))
            });
            let end =
                "\n`/jobs job_1` shows the output of a job, and `/jobs stop job_1` ends it.\n";
            self.transcript.page(lines.collect::<String>() + end);
            return;
        }
        let Some(job) = agent.jobs().find(id) else {
            self.note(Level::Error, format!("There is no job \"{id}\"."));
            return;
        };
        if stops {
            // The end is reported when it is there.
            job.cancel.cancel();
            return;
        }
        let mut text = format!("{}: {}\n\n", plain(&job.describe()), code(&job.title));
        text.push_str(&fenced(&job.text()));
        if let Some(log) = job.log() {
            let _ = write!(text, "\nAll of it: {}\n", code(&paths::tilde(&log)));
        }
        self.transcript.page(text);
    }

    fn permissions(&mut self, agent: &Agent, arguments: &str) {
        if !arguments.is_empty() {
            let rule = arguments.strip_prefix("allow ").unwrap_or(arguments).trim();
            match agent.allow(rule) {
                Ok(()) => {
                    self.note(Level::Info, format!("Allowed until this session ends: {rule}"))
                }
                Err(error) => self.note(Level::Error, sentence(&error)),
            }
            return;
        }
        let mode = agent.mode();
        let mut text = format!("Mode **{}**: {}.\n", mode.label(), mode.description());
        let rules = agent.rules();
        for (what, rules) in [("Allow", rules.allow), ("Ask", rules.ask), ("Deny", rules.deny)] {
            if !rules.is_empty() {
                let _ = write!(text, "\n**{what}**\n\n");
                for rule in rules {
                    let _ = writeln!(text, "- {}", code(&rule.text));
                }
            }
        }
        let _ = write!(
            text,
            "\n`/permissions allow Bash(npm test:*)` allows something until the session ends. Rules that stay are under `permissions` in {} (yours) or `{PROJECT_DIR}/settings.json` (the project's).\n",
            code(&paths::tilde(&agent.home().join("settings.json"))),
        );
        self.transcript.page(text);
    }

    fn servers(&mut self, agent: &Agent, arguments: &str) {
        let Some(servers) = agent.mcp().filter(|servers| !servers.list.is_empty()) else {
            self.note(Level::Info, "There are no MCP servers. Add one outside of this session: vh mcp add NAME URL | COMMAND");
            return;
        };
        if let Some(name) = arguments.strip_prefix("reconnect") {
            let name = name.trim().to_owned();
            let Some(server) = servers.list.iter().find(|server| server.name == name).cloned()
            else {
                self.note(Level::Error, format!("There is no server \"{name}\"."));
                return;
            };
            let work =
                async move { server.client().await.map(|client| client.known_tools().len()) };
            self.spawn(&format!("Connecting to {name}"), OnStop::Task, work, move |app, result| {
                match result {
                    Ok(count) => {
                        let tools = plural(count, "tool");
                        app.note(Level::Info, format!("{name} is ready and has {tools}."));
                    }
                    Err(error) => app.note(Level::Error, format!("{name}: {error}")),
                }
            });
            return;
        }
        let lines = servers.summary().into_iter().map(|(name, ready, text)| {
            let mark = if ready { "" } else { "not ready: " };
            format!("- **{}**: {mark}{}\n", plain(&name), plain(&text))
        });
        let mut text: String = lines.collect();
        text.push_str("\n`/mcp reconnect NAME` tries again with one that is not ready.\n");
        self.transcript.page(text);
    }

    fn show_extensions(&mut self, agent: &Agent) {
        let list = agent.extensions().list();
        let folder = code(&paths::tilde(&agent.home().join("extensions")));
        if list.is_empty() {
            self.transcript.page(format!("There are no extensions. They go into {folder}, or into `{PROJECT_DIR}/extensions` in a project. The agent can write one for you."));
            return;
        }
        let lines = list.iter().map(|extension| {
            let adds = extension.manifest().describe();
            format!(
                "- **{}**: {} ({})\n",
                plain(extension.name()),
                plain(&adds),
                code(extension.origin())
            )
        });
        let logs = code(&paths::tilde(&agent.extensions().logs()));
        self.transcript
            .page(lines.collect::<String>() + &format!("\nWhat they print is in {logs}.\n"));
    }

    fn show_skills(&mut self, agent: &Agent) {
        let resources = agent.resources();
        if resources.skills.is_empty() {
            let folder = code(&paths::tilde(&agent.home().join("skills")));
            self.transcript.page(format!("There are no skills. They go into {folder}, or into `{PROJECT_DIR}/skills` in a project."));
            return;
        }
        let lines = resources.skills.iter().map(|skill| {
            let about = plain(&first_line(&skill.description, 200));
            let name = plain(&skill.name);
            match (skill.manual, skill.automatic) {
                (true, _) => format!("- **/{name}** (only you can start it): {about}\n"),
                (_, true) => format!("- **{name}** (only the agent can start it): {about}\n"),
                _ => format!("- **/{name}**: {about}\n"),
            }
        });
        self.transcript.page(lines.collect());
    }

    fn show_agents(&mut self, agent: &Agent) {
        let resources = agent.resources();
        let lines = resources.agents.iter().map(|kind| {
            let model = kind.model.as_ref().map(|model| format!(" ({model})")).unwrap_or_default();
            let about = plain(&first_line(&kind.description, 200));
            let lacks = kind.caveat().map(|text| format!("  - {}\n", plain(&text)));
            let lacks = lacks.unwrap_or_default();
            format!("- **{}**{model}: {about}\n{lacks}", plain(&kind.name))
        });
        let folder = code(&paths::tilde(&agent.home().join("agents")));
        let end = format!(
            "\nThe agent starts them by itself when they help. Your own go into {folder}, or into `{PROJECT_DIR}/agents` in a project.\n"
        );
        self.transcript.page(lines.collect::<String>() + &end);
    }

    pub fn copy_reply(&mut self) {
        let answer = self.agent.as_ref().and_then(Agent::last_answer);
        match answer {
            Some(answer) => self.copy(answer),
            None => self.note(Level::Info, "There is no answer yet."),
        }
    }

    /// Goes on with another session.
    pub fn resume(&mut self, path: std::path::PathBuf) {
        let Some(agent) = self.agent.clone() else { return };
        let work = async move {
            let session = tokio::task::spawn_blocking(move || Session::open(&path)).await??;
            agent.switch_session(session).await
        };
        self.spawn("Opening the session", OnStop::Agent, work, Self::report);
    }

    /// Keeps the answer about the project's own settings.
    pub fn trust(&mut self, trusted: bool) {
        let root = paths::project_root(&self.begin.cwd);
        let result = Trust::set(&self.begin.home, &root, trusted);
        if result.is_ok() {
            let text = if trusted {
                "This project is trusted. Its settings take effect the next time vh starts here."
            } else {
                "This project is not trusted. Its settings are off the next time vh starts here."
            };
            self.note(Level::Info, text);
        }
        self.report(result);
    }

    /// Makes a model the one for new sessions.
    pub fn save_model(&mut self, name: &str, effort: Option<Effort>) {
        let path = self.begin.home.join("settings.json");
        let effort = effort.map(|effort| effort.as_str().into());
        let result = config::update(&path, &["model"], Some(name.into()))
            .and_then(|()| config::update(&path, &["effort"], effort));
        if result.is_ok() {
            self.note(Level::Info, format!("New sessions start with {name}, too."));
        }
        self.report(result);
    }
}

/// The start of an id, which is enough to find the session.
pub fn short(id: &str) -> &str {
    id.get(..12).unwrap_or(id)
}

/// Begins with a capital letter and ends with a full stop.
fn sentence(text: &str) -> String {
    let mut chars = text.trim().chars();
    let first = chars.next().map(|c| c.to_uppercase().to_string()).unwrap_or_default();
    let end = if text.trim_end().ends_with(['.', '!', '?', ')', '`']) { "" } else { "." };
    format!("{first}{}{end}", chars.as_str())
}

fn usage(name: &str, hint: &str) -> String {
    format!("/{name} {hint}").trim_end().to_owned()
}

// Markdown ---------------------------------------------------------------------------------------

/// Text in which nothing means anything to Markdown.
fn plain(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '\n' | '\r' => out.push(' '),
            '\\' | '`' | '*' | '_' | '[' | ']' | '<' | '>' | '#' | '|' | '~' | '&' => {
                out.push('\\');
                out.push(c);
            }
            c => out.push(c),
        }
    }
    out
}

/// A piece of code in a line, with a fence that does not occur in it.
fn code(text: &str) -> String {
    let text = text.replace(['\n', '\r'], " ");
    let fence = "`".repeat(longest_fence(&text) + 1);
    let space = if text.starts_with('`') || text.ends_with('`') { " " } else { "" };
    format!("{fence}{space}{text}{space}{fence}")
}

fn fenced(text: &str) -> String {
    let fence = "`".repeat((longest_fence(text) + 1).max(3));
    format!("{fence}\n{}\n{fence}\n", text.trim_end())
}

fn longest_fence(text: &str) -> usize {
    text.split(|c| c != '`').map(str::len).max().unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use super::*;

    #[test]
    fn names_are_unique() {
        let mut names = HashSet::new();
        for command in BUILT_IN {
            assert!(names.insert(command.name), "{}", command.name);
            assert!(command.aliases.iter().all(|alias| names.insert(alias)), "{}", command.name);
        }
        assert_eq!(find("clear").unwrap().name, "new");
        assert!(find("nothing").is_none());
    }

    #[test]
    fn commands_are_not_paths() {
        assert_eq!(split("/model opus:high "), Some(("model", "opus:high")));
        assert_eq!(split("/plan\nfix it"), Some(("plan", "fix it")));
        assert_eq!(split("/usr/bin is full"), None);
        assert_eq!(split("/"), None);
        assert_eq!(split(" /help"), None);
        assert_eq!(split("help"), None);
    }

    #[test]
    fn text_is_safe_in_markdown() {
        assert_eq!(plain("a_b *c*\n<x>"), "a\\_b \\*c\\* \\<x\\>");
        assert_eq!(code("a`b"), "``a`b``");
        assert_eq!(code("`"), "`` ` ``");
        assert_eq!(fenced("a\n```\n"), "````\na\n```\n````\n");
        assert_eq!(sentence("the agent is working"), "The agent is working.");
        assert_eq!(sentence(""), ".");
    }
}
