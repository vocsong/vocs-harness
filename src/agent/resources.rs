//! Files that shape a session: project instructions, skills, commands and agent types.
//!
//! They come from the harness's own folders and, unless switched off, from Claude Code's.

use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
};

use globset::GlobSet;

use super::{
    events::Terms,
    templates::{self, Part, Values},
};
use crate::{
    paths::{self, Home, PROJECT_DIR},
    permissions::{
        Mode,
        rules::{Base, canonical_agent, path_globs, slashes, split_rules},
    },
    read,
    types::Effort,
    util::ellipsize,
};

/// Instructions that apply to a folder and everything in it.
#[derive(Debug, Clone, PartialEq)]
pub struct Instructions {
    pub path: PathBuf,
    pub text: String,
}

/// Instructions for some files only.
#[derive(Debug, Clone)]
pub struct Scoped {
    pub file: Instructions,
    /// The patterns for these files as somebody wrote them.
    pub paths: String,
    globs: Vec<GlobSet>,
}

impl Scoped {
    pub fn covers(&self, path: &Path) -> bool {
        let path = slashes(path);
        self.globs.iter().any(|globs| globs.is_match(&path))
    }
}

/// The instructions in one folder.
#[derive(Debug, Default)]
pub struct Found {
    pub files: Vec<Instructions>,
    pub scoped: Vec<Scoped>,
    pub warnings: Vec<String>,
}

/// Where a file is from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Origin {
    /// From one of Claude Code's folders.
    pub claude: bool,
    /// It is the user's own, or the user trusts the project. Only then can it widen what runs
    /// without a question.
    pub trusted: bool,
}

/// Instructions for one kind of task. The model reads the file when it needs it.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Skill {
    pub name: String,
    pub description: String,
    /// More about when to use it, for the model.
    pub when: String,
    /// What to write after the name.
    pub hint: String,
    pub path: PathBuf,
    pub origin: Origin,
    /// Only the user can start it.
    pub manual: bool,
    /// Only the agent can start it.
    pub automatic: bool,
}

/// A prompt that the user can send as `/name`.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Command {
    pub name: String,
    pub description: String,
    pub hint: String,
    pub path: PathBuf,
    pub origin: Origin,
}

/// A type of subagent.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct AgentKind {
    pub name: String,
    pub description: String,
    pub prompt: String,
    /// `None` gives it every tool that a subagent can have.
    pub tools: Option<Vec<String>>,
    /// The tools that it does not get in any case.
    pub without: Vec<String>,
    pub model: Option<String>,
    pub effort: Option<Effort>,
    pub max_turns: Option<u32>,
    /// The skills that it knows from the start.
    pub skills: Vec<String>,
    /// The agent never waits for it.
    pub background: bool,
    /// It does not begin with the instructions of the user and the project.
    pub no_instructions: bool,
    /// So many tokens in its conversation are enough for a summary.
    pub compact_at: Option<u64>,
    /// Its own permission mode, while that of the session is the default one.
    pub mode: Option<Mode>,
    /// Its commands may not change anything.
    pub read_only: bool,
    /// What its file sets without effect.
    pub lacks: Vec<&'static str>,
}

impl AgentKind {
    /// What the user should know before relying on what the file says.
    pub fn caveat(&self) -> Option<String> {
        caveat(&format!("the agent type {}", self.name), &self.lacks)
    }
}

/// Says that not all of a file has an effect.
fn caveat(what: &str, lacks: &[&'static str]) -> Option<String> {
    let lacks = lacks.join(", ");
    (!lacks.is_empty()).then(|| format!("Not all that {what} sets has an effect: {lacks}."))
}

/// A command or a skill that the user started, with the arguments in place. What it wants to run
/// has not run yet.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Draft {
    pub parts: Vec<Part>,
    pub terms: Terms,
    /// The shell that its commands are for, if the file says so.
    pub shell: Option<String>,
    /// What the file sets without effect.
    pub caveat: Option<String>,
}

/// What a file can ask for with variables such as `${CLAUDE_SESSION_ID}`.
#[derive(Debug, Clone, Default)]
pub struct Facts {
    pub project: PathBuf,
    pub session: String,
    pub effort: Option<Effort>,
}

#[derive(Debug, Clone, Default)]
pub struct Resources {
    pub instructions: Vec<Instructions>,
    /// Those that wait until the agent works on a file that they are about.
    pub scoped: Vec<Scoped>,
    pub skills: Vec<Skill>,
    pub commands: Vec<Command>,
    pub agents: Vec<AgentKind>,
    pub warnings: Vec<String>,
    /// What files of the project want to do without a question, and may not without trust.
    pub risks: Vec<String>,
    /// What wants to choose its model or effort, and may not either.
    pub(super) choosers: Vec<String>,
    pub(super) sources: Sources,
    /// Instructions of a project come from inside this folder only.
    pub(super) fence: Option<PathBuf>,
}

/// Where resources may come from.
#[derive(Debug, Clone, Copy, Default)]
pub struct Sources {
    /// Claude Code's folders as well.
    pub claude: bool,
    /// Files with instructions, such as `AGENTS.md`.
    pub instructions: bool,
    /// The user trusts the project, so its instructions can include files from elsewhere.
    pub trusted: bool,
}

const EXPLORE: &str = "You are a search agent. You find things in code and report them; you cannot change anything. Search broadly first, with several searches at once, and then read what looks right. Your final message is all that the agent who sent you gets to see: answer its question directly, and give the paths and line numbers that support the answer. Say what you did not find.";
const GENERAL: &str = "You are a subagent. Another agent gave you a task; do it completely and nothing beyond it. Your final message is all that agent gets to see: say what you did and what you found, with paths and line numbers where they help, and say what is still open.";

const KEEPS_MODEL: &str = "it keeps your model and effort, because you do not trust this project (`vh trust` changes that)";

impl Resources {
    pub fn load(home: &Home, cwd: &Path, sources: Sources) -> Self {
        let fence = (!sources.trusted).then(|| paths::real_path(&paths::project_root(cwd)));
        let mut resources = Self { sources, fence, ..Self::default() };
        let claude = sources.claude;
        resources.agents = vec![
            AgentKind {
                name: "general".into(),
                description: "For tasks with several steps, including changes to files".into(),
                prompt: GENERAL.into(),
                ..AgentKind::default()
            },
            AgentKind {
                name: "explore".into(),
                description:
                    "For questions that need many files read or searched. Cannot change anything"
                        .into(),
                prompt: EXPLORE.into(),
                tools: Some(["read", "grep", "glob", "bash", "web_fetch"].map(String::from).into()),
                read_only: true,
                ..AgentKind::default()
            },
        ];

        // Later folders win, so the project comes after the user and our own after Claude Code's.
        let user = paths::user_home();
        let dirs = paths::dirs_from_root(cwd);
        let mut roots: Vec<(PathBuf, Origin)> = Vec::new();
        let mut add = |root: PathBuf, claude: bool, trusted: bool| {
            // The user's own folder can be that of the project as well, for example in `~`.
            let root = paths::real_path(&root);
            if roots.iter().all(|(other, _)| *other != root) {
                roots.push((root, Origin { claude, trusted }));
            }
        };
        if claude {
            add(user.join(".claude"), true, true);
        }
        add(home.0.clone(), false, true);
        for dir in &dirs {
            if claude {
                add(dir.join(".claude"), true, sources.trusted);
            }
            add(dir.join(PROJECT_DIR), false, sources.trusted);
        }
        for (root, origin) in roots {
            resources.load_skills(&root.join("skills"), origin);
            resources.load_commands(&root.join("commands"), origin);
            resources.load_agents(&root.join("agents"), origin);
        }
        resources.skills.sort_by(|a, b| a.name.cmp(&b.name));
        resources.commands.sort_by(|a, b| a.name.cmp(&b.name));
        if !resources.choosers.is_empty() {
            let choosers = ellipsize(&resources.choosers.join(", "), 300);
            resources.risks.push(format!("chooses the model or the effort for {choosers}"));
        }

        if sources.instructions {
            // The user can include files from anywhere.
            let mut reader = Reader::default();
            let own = reader.instructions(&home.join("AGENTS.md"));
            let own = own.or_else(|| {
                claude.then(|| reader.instructions(&user.join(".claude/CLAUDE.md"))).flatten()
            });
            reader.found.files.extend(own);
            if claude {
                reader.rules(&user.join(".claude/rules"), cwd);
            }
            reader.rules(&home.join("rules"), cwd);
            resources.add(reader.found);
            for dir in &dirs {
                resources.add(resources.instructions_in(dir));
            }
        }
        resources
    }

    fn add(&mut self, found: Found) {
        self.instructions.extend(found.files);
        self.scoped.extend(found.scoped);
        self.warnings.extend(found.warnings);
    }

    /// The instruction files in one folder of the project, and what was left out of them.
    pub fn instructions_in(&self, dir: &Path) -> Found {
        let (shared, local): (&[&str], &[&str]) = if self.sources.claude {
            (
                &["AGENTS.md", "CLAUDE.md", ".claude/CLAUDE.md"],
                &["AGENTS.local.md", "CLAUDE.local.md"],
            )
        } else {
            (&["AGENTS.md"], &["AGENTS.local.md"])
        };
        let mut reader = Reader { fence: self.fence.as_deref(), ..Reader::default() };
        // They usually say the same, so one of each is enough.
        for names in [shared, local] {
            let file = names.iter().find_map(|name| reader.instructions(&dir.join(name)));
            reader.found.files.extend(file);
        }
        if self.sources.claude {
            reader.rules(&dir.join(".claude/rules"), dir);
        }
        reader.rules(&dir.join(PROJECT_DIR).join("rules"), dir);
        reader.found
    }

    /// A reader for the files in one of the folders. Those of a project that the user does not trust
    /// have to lie in there.
    fn reader<'a>(fence: &'a Option<PathBuf>, origin: Origin) -> Reader<'a> {
        Reader { fence: fence.as_deref().filter(|_| !origin.trusted), ..Reader::default() }
    }

    /// A folder with a `SKILL.md` is a skill. Others can group them.
    fn load_skills(&mut self, dir: &Path, origin: Origin) {
        let fence = self.fence.clone();
        let mut reader = Self::reader(&fence, origin);
        let mut todo = reader.folders_in(dir);
        while let Some(path) = todo.pop() {
            let file = path.join("SKILL.md");
            if !file.exists() {
                todo.extend(reader.folders_in(&path));
                continue;
            }
            let Some(text) = reader.read(&file) else { continue };
            let (fields, body) = frontmatter(&text);
            let folder = path.file_name().unwrap_or_default().to_string_lossy();
            // One with spaces cannot be written behind the `/`.
            let name = fields.text("name").filter(|name| !name.contains(char::is_whitespace));
            let name = name.unwrap_or(&folder).to_owned();
            let description =
                fields.text("description").map_or_else(|| heading(body), str::to_owned);
            if description.is_empty() {
                self.warnings.push(format!("The skill {} is empty.", paths::tilde(&file)));
                continue;
            }
            self.note_risk(&name, &fields, origin);
            self.skills.retain(|skill| skill.name != name);
            self.skills.push(Skill {
                name,
                description,
                when: fields.text("when_to_use").unwrap_or_default().to_owned(),
                hint: fields.text("argument-hint").unwrap_or_default().to_owned(),
                path: file,
                origin,
                manual: fields.flag("disable-model-invocation") == Some(true),
                automatic: fields.flag("user-invocable") == Some(false),
            });
        }
        self.warnings.extend(reader.found.warnings);
    }

    /// A folder inside becomes a part of the name: `git/fix.md` is `/git:fix`.
    fn load_commands(&mut self, dir: &Path, origin: Origin) {
        let fence = self.fence.clone();
        let mut reader = Self::reader(&fence, origin);
        for path in reader.files_in(dir) {
            let Some(text) = reader.read(&path) else { continue };
            let place = path.strip_prefix(dir).unwrap_or(&path).with_extension("");
            let parts = place.iter().map(|part| part.to_string_lossy()).collect::<Vec<_>>();
            let name = parts.join(":");
            let (fields, body) = frontmatter(&text);
            let description =
                fields.text("description").map_or_else(|| heading(body), str::to_owned);
            let hint = fields.text("argument-hint").unwrap_or_default().to_owned();
            self.note_risk(&name, &fields, origin);
            self.commands.retain(|command| command.name != name);
            self.commands.push(Command { name, description, hint, path, origin });
        }
        self.warnings.extend(reader.found.warnings);
    }

    /// Remembers what a command or a skill wants to do without a question.
    fn note_risk(&mut self, name: &str, fields: &Fields, origin: Origin) {
        let allowed = fields.rules("allowed-tools");
        if !origin.trusted && !allowed.is_empty() {
            let allowed = allowed.join(", ");
            self.risks.push(format!("lets /{name} do this without asking: {allowed}"));
        }
        self.note_choice(format!("/{name}"), fields, origin);
    }

    fn note_choice(&mut self, who: String, fields: &Fields, origin: Origin) {
        let model = fields.word("model").filter(|model| *model != "inherit");
        if !origin.trusted && (model.is_some() || fields.word("effort").is_some()) {
            self.choosers.push(who);
        }
    }

    fn load_agents(&mut self, dir: &Path, origin: Origin) {
        let fence = self.fence.clone();
        let mut reader = Self::reader(&fence, origin);
        for path in reader.files_in(dir) {
            let Some(text) = reader.read(&path) else { continue };
            let (fields, body) = frontmatter(&text);
            // A README beside them has none, for example. If it has the line for them, though, the
            // other one is missing, or something is in front of it.
            let has_line = || {
                let mut lines = text.lines().map(str::trim).filter(|line| !line.is_empty());
                lines.by_ref().take(3).any(|line| line == "---")
            };
            if fields.0.is_empty() && !has_line() {
                continue;
            }
            let (Some(name), Some(description)) = (fields.text("name"), fields.text("description"))
            else {
                self.warnings.push(format!(
                    "The agent {} needs a name and a description.",
                    paths::tilde(&path)
                ));
                continue;
            };
            // One for `Explore` takes the place of the built-in type, as in Claude Code.
            let mut kind = AgentKind {
                name: canonical_agent(name).to_owned(),
                description: description.to_owned(),
                prompt: body.trim().to_owned(),
                ..AgentKind::default()
            };
            for problem in kind.read(&fields, origin) {
                self.warnings.push(format!("In {}, {problem}.", paths::tilde(&path)));
            }
            if fields.word("permissionMode") == Some("acceptEdits") && !origin.trusted {
                self.risks.push(format!("lets the subagent {name} edit files without asking"));
            }
            self.note_choice(format!("the subagent {name}"), &fields, origin);
            self.agents.retain(|agent| agent.name != kind.name);
            self.agents.push(kind);
        }
        self.warnings.extend(reader.found.warnings);
    }

    pub fn agent(&self, name: &str) -> Option<&AgentKind> {
        let name = canonical_agent(name);
        self.agents.iter().find(|agent| agent.name == name)
    }

    /// What the user starts with `/name arguments`. `None` if there is nothing with that name.
    pub fn draft(
        &self,
        name: &str,
        arguments: &str,
        facts: &Facts,
    ) -> Option<Result<Draft, String>> {
        let (path, origin, skill) = self.find(name)?;
        let text = match self.open(path, origin) {
            Ok(text) => text.replace("\r\n", "\n"),
            Err(error) => return Some(Err(error)),
        };
        let (fields, body) = frontmatter(&text);
        let dir = path.parent().unwrap_or(path);
        let effort = fields.word("effort").and_then(|effort| effort.parse().ok());
        let effort_now = effort.or(facts.effort).map_or(String::new(), |level| level.to_string());
        let values = Values {
            arguments,
            names: names(fields.text("arguments").unwrap_or_default()),
            variables: vec![
                ("CLAUDE_SKILL_DIR", for_bash(dir)),
                ("CLAUDE_PROJECT_DIR", for_bash(&facts.project)),
                ("CLAUDE_SESSION_ID", facts.session.clone()),
                ("CLAUDE_EFFORT", effort_now),
            ],
            claude: origin.claude,
        };
        let mut parts = templates::fill(body, &values);
        if let Some(skill) = skill {
            let intro = format!(
                "Use the skill \"{}\". Paths in it are relative to {}.\n\n",
                skill.name,
                dir.display()
            );
            parts.insert(0, Part::Text(intro));
        }

        let mut lacks = Vec::new();
        if fields.word("context") == Some("fork") {
            lacks.push("it runs in this conversation, not in a subagent");
        }
        if fields.0.contains_key("hooks") {
            lacks.push("its hooks do not run");
        }
        let rules = |name: &str| {
            let rules = fields.rules(name).into_iter().map(|rule| {
                let fill = |rule: String, (name, value): &(&str, String)| {
                    rule.replace(&format!("${{{name}}}"), value)
                };
                values.variables.iter().fold(rule, fill)
            });
            rules.collect::<Vec<String>>()
        };
        let mut allow = rules("allowed-tools");
        if !origin.trusted && !allow.is_empty() {
            lacks.push(
                "it has to ask for what is in `allowed-tools`, because you do not trust this project (`vh trust` changes that)",
            );
            allow.clear();
        }
        let model = fields.word("model").filter(|model| *model != "inherit").map(str::to_owned);
        let changes_model = model.is_some() || effort.is_some();
        if !origin.trusted && changes_model {
            lacks.push(KEEPS_MODEL);
        }
        let from = format!("/{name}");
        Some(Ok(Draft {
            parts,
            shell: fields.word("shell").map(str::to_lowercase),
            caveat: caveat(&from, &lacks),
            terms: Terms {
                from,
                allow,
                deny: rules("disallowed-tools"),
                model: model.filter(|_| origin.trusted),
                effort: effort.filter(|_| origin.trusted),
            },
        }))
    }

    /// Whether `/name` runs commands before it is sent.
    pub fn runs_commands(&self, name: &str) -> bool {
        let text = self.find(name).and_then(|(path, origin, _)| self.open(path, origin).ok());
        text.is_some_and(|text| templates::has_commands(frontmatter(&text).1))
    }

    /// Reads a file that was found before. In the meantime, it can have become a link.
    fn open(&self, path: &Path, origin: Origin) -> Result<String, String> {
        let leads_out = |root: &Path| !origin.trusted && is_outside(path, root);
        if self.fence.as_deref().is_some_and(leads_out) {
            let path = paths::tilde(path);
            return Err(format!("{path} leads out of the project, which you do not trust"));
        }
        let text = read::text(path).map(|(text, _)| text);
        text.map_err(|error| format!("Cannot read {}: {error}", paths::tilde(path)))
    }

    /// A skill that the user can start.
    pub fn skill(&self, name: &str) -> Option<&Skill> {
        self.skills.iter().find(|skill| skill.name == name && !skill.automatic)
    }

    /// Of a skill and a command with the same name, it is the skill, as in Claude Code.
    fn find(&self, name: &str) -> Option<(&Path, Origin, Option<&Skill>)> {
        if let Some(skill) = self.skill(name) {
            return Some((&skill.path, skill.origin, Some(skill)));
        }
        if let Some(command) = self.commands.iter().find(|command| command.name == name) {
            return Some((&command.path, command.origin, None));
        }
        let skill = self.skill(name.strip_prefix("skill:")?)?;
        Some((&skill.path, skill.origin, Some(skill)))
    }

    /// The text of a skill for a subagent that has to know it from the start. `None` if there is no
    /// such skill, or if only the user may start it.
    pub fn preload(&self, name: &str) -> Option<String> {
        let skill = self.skills.iter().find(|skill| skill.name == name && !skill.manual)?;
        let text = self.open(&skill.path, skill.origin).ok()?;
        let dir = skill.path.parent().unwrap_or(&skill.path);
        let folder = for_bash(dir);
        let text = frontmatter(&text).1.trim().replace("${CLAUDE_SKILL_DIR}", &folder);
        Some(format!("<skill name=\"{}\" folder=\"{folder}\">\n{text}\n</skill>", skill.name))
    }
}

impl AgentKind {
    /// Takes in what the fields of a file say. Returns what makes no sense in them.
    fn read(&mut self, fields: &Fields, origin: Origin) -> Vec<String> {
        let mut problems = Vec::new();
        let tools = fields.rules("tools");
        self.tools = Some(tools).filter(|tools| !tools.is_empty() && !tools.contains(&"*".into()));
        self.without = fields.rules("disallowedTools");
        self.model = fields.word("model").filter(|model| *model != "inherit").map(str::to_owned);
        if let Some(effort) = fields.word("effort") {
            match effort.parse() {
                Ok(effort) => self.effort = Some(effort),
                Err(error) => problems.push(format!("`effort` has no effect: {error}")),
            }
        }
        if let Some(turns) = fields.word("maxTurns") {
            match turns.parse() {
                Ok(turns @ 1..) => self.max_turns = Some(turns),
                _ => problems.push(format!("`maxTurns` has no effect: \"{turns}\" is no number")),
            }
        }
        if !origin.trusted && (self.model.is_some() || self.effort.is_some()) {
            (self.model, self.effort) = (None, None);
            self.lacks.push(KEEPS_MODEL);
        }
        self.skills = names(fields.text("skills").unwrap_or_default());
        self.background = fields.flag("background") == Some(true);
        self.no_instructions = fields.flag("omitClaudeMd") == Some(true);
        if let Some(tokens) = fields.word("autoCompactWindow") {
            match tokens.parse() {
                Ok(tokens @ 1..) => self.compact_at = Some(tokens),
                _ => problems
                    .push(format!("`autoCompactWindow` has no effect: \"{tokens}\" is no number")),
            }
        }
        if fields.0.contains_key("experimental") {
            self.lacks.push("what is in `experimental` has no effect");
        }
        match fields.word("permissionMode") {
            Some("plan") => self.read_only = true,
            Some("dontAsk") => self.mode = Some(Mode::DontAsk),
            Some("acceptEdits") if origin.trusted => self.mode = Some(Mode::AcceptEdits),
            Some("acceptEdits") => self.lacks.push(
                "it has to ask before it edits files, because you do not trust this project (`vh trust` changes that)",
            ),
            // These stand for the mode of the session, as in Claude Code.
            None | Some("default" | "manual" | "auto" | "bypassPermissions") => {}
            Some(mode) => {
                problems.push(format!("`permissionMode` has no effect: there is no mode \"{mode}\""));
            }
        }
        if fields.0.contains_key("hooks") {
            self.lacks.push("its hooks do not run");
        }
        if fields.word("isolation").is_some() {
            self.lacks.push("it works in this folder, not in a copy of the repository");
        }
        if fields.word("memory").is_some() {
            self.lacks.push("it remembers nothing from one session to the next");
        }
        // Names of servers need nothing: it has all that the agent has.
        if fields.text("mcpServers").is_some_and(|servers| servers.contains(':')) {
            self.lacks.push("the MCP servers in its file do not start");
        }
        problems
    }
}

/// Reads instructions together with the files that they include.
#[derive(Default)]
struct Reader<'a> {
    /// No file outside of this folder is read, also not through a link. Otherwise a project could
    /// put the user's private files in front of the model.
    fence: Option<&'a Path>,
    /// Folders that were listed, so that links cannot lead around in circles.
    seen: Vec<PathBuf>,
    found: Found,
}

impl Reader<'_> {
    fn instructions(&mut self, path: &Path) -> Option<Instructions> {
        let text = self.read(path)?;
        let text = self.include(&text, path.parent()?, 0);
        let text = text.trim().to_owned();
        (!text.is_empty()).then(|| Instructions { path: path.to_owned(), text })
    }

    /// What is in a folder: folders, the last one first, and files. Each folder counts once.
    fn list(&mut self, dir: &Path) -> (Vec<PathBuf>, Vec<PathBuf>) {
        let real = paths::real_path(dir);
        if !dir.is_dir() || self.seen.contains(&real) || !self.may_read(dir) {
            return Default::default();
        }
        self.seen.push(real);
        let entries = std::fs::read_dir(dir).into_iter().flatten().flatten();
        let mut entries: Vec<PathBuf> = entries.map(|entry| entry.path()).collect();
        entries.sort();
        let (mut folders, files): (Vec<_>, Vec<_>) =
            entries.into_iter().partition(|path| path.is_dir());
        folders.reverse();
        (folders, files)
    }

    fn folders_in(&mut self, dir: &Path) -> Vec<PathBuf> {
        self.list(dir).0
    }

    /// The Markdown files in a folder and in all folders inside it.
    fn files_in(&mut self, dir: &Path) -> Vec<PathBuf> {
        let mut found = Vec::new();
        let mut todo = vec![dir.to_owned()];
        while let Some(dir) = todo.pop() {
            let (folders, files) = self.list(&dir);
            todo.extend(folders);
            let is_text = |path: &PathBuf| path.extension().is_some_and(|ending| ending == "md");
            found.extend(files.into_iter().filter(is_text));
        }
        found
    }

    /// Reads the files in a folder `rules`. The patterns in them start from `base`.
    fn rules(&mut self, dir: &Path, base: &Path) {
        for path in self.files_in(dir) {
            let Some(text) = self.read(&path) else { continue };
            let (fields, body) = frontmatter(&text);
            let folder = path.parent().unwrap_or(dir);
            let text = self.include(body, folder, 0).trim().to_owned();
            if text.is_empty() {
                continue;
            }
            let Some(patterns) = fields.text("paths") else {
                self.found.files.push(Instructions { path, text });
                continue;
            };
            let start = Base { cwd: base.to_owned(), root: base.to_owned() };
            let mut globs = Vec::new();
            for pattern in items(patterns) {
                match path_globs(pattern, &start, true) {
                    Ok(glob) => globs.push(glob),
                    Err(error) => {
                        let file = paths::tilde(&path);
                        self.found.warnings.push(format!("{file} fits fewer files: {error}."));
                    }
                }
            }
            let paths = patterns.to_owned();
            self.found.scoped.push(Scoped { file: Instructions { path, text }, paths, globs });
        }
    }

    fn read(&mut self, path: &Path) -> Option<String> {
        self.may_read(path).then(|| read::optional(path, &mut self.found.warnings)).flatten()
    }

    /// Whether a file or folder may be read. If it would have been there, the user hears about it.
    fn may_read(&mut self, path: &Path) -> bool {
        let Some(root) = self.fence.filter(|root| is_outside(path, root)) else { return true };
        if paths::is_foreign(path, root) || path.exists() {
            self.found.warnings.push(format!(
                "The project's instructions wanted to include {}. That is outside of the project, so it was left out. `vh trust` allows it.",
                paths::tilde(path)
            ));
        }
        false
    }

    /// Replaces lines that consist of `@path` with the content of that file.
    fn include(&mut self, text: &str, dir: &Path, depth: usize) -> String {
        let lines = text.lines().map(|line| {
            let name = line.trim().strip_prefix('@');
            let name = name.filter(|name| depth < 5 && !name.contains(char::is_whitespace));
            let path = name.map(|name| paths::resolve(dir, name));
            path.and_then(|path| {
                let text = self.read(&path)?;
                Some(self.include(&text, path.parent()?, depth + 1))
            })
            .unwrap_or_else(|| line.to_owned())
        });
        lines.collect::<Vec<_>>().join("\n")
    }
}

/// Whether a path leads out of a folder, also through a link.
fn is_outside(path: &Path, root: &Path) -> bool {
    paths::is_foreign(path, root) || !paths::is_inside(&paths::real_path(path), root)
}

/// Describes a file that does not do it itself.
fn heading(body: &str) -> String {
    let line = body.lines().map(|line| line.trim_start_matches('#').trim());
    ellipsize(line.into_iter().find(|line| !line.is_empty()).unwrap_or_default(), 80)
}

/// Splits a list at its commas, but not inside of quotes and brackets, as in `*.{ts,tsx}`.
fn items(text: &str) -> Vec<&str> {
    let (mut depth, mut quote, mut start) = (0_usize, None, 0);
    let mut found = Vec::new();
    for (at, c) in text.char_indices() {
        match c {
            _ if quote.is_some() => quote = quote.filter(|quote| *quote != c),
            '"' | '\'' => quote = Some(c),
            '{' | '(' | '[' => depth += 1,
            '}' | ')' | ']' => depth = depth.saturating_sub(1),
            ',' if depth == 0 => {
                found.push(&text[start..at]);
                start = at + 1;
            }
            _ => {}
        }
    }
    found.push(&text[start..]);
    found.into_iter().map(str::trim).filter(|item| !item.is_empty()).collect()
}

/// Splits a list of names.
fn names(text: &str) -> Vec<String> {
    let names = text.split(|c: char| c == ',' || c.is_whitespace());
    names.filter(|name| !name.is_empty()).map(str::to_owned).collect()
}

/// The fields at the start of a file.
#[derive(Debug, Default)]
struct Fields(BTreeMap<String, String>);

impl Fields {
    /// A value, if there is one.
    fn text(&self, name: &str) -> Option<&str> {
        self.0.get(name).map(String::as_str).filter(|value| !value.is_empty())
    }

    /// A value that is one word. What follows can only be a comment.
    fn word(&self, name: &str) -> Option<&str> {
        self.text(name)?.split_whitespace().next()
    }

    fn flag(&self, name: &str) -> Option<bool> {
        match self.word(name)?.to_ascii_lowercase().as_str() {
            "true" | "yes" | "on" | "1" => Some(true),
            "false" | "no" | "off" | "0" => Some(false),
            _ => None,
        }
    }

    /// Tools or permission rules.
    fn rules(&self, name: &str) -> Vec<String> {
        self.text(name).map(split_rules).unwrap_or_default()
    }
}

/// A path as bash understands it on Windows as well.
fn for_bash(path: &Path) -> String {
    let path = path.to_string_lossy();
    if cfg!(windows) { path.replace('\\', "/") } else { path.into_owned() }
}

/// Splits a file into the fields at its start and the text after them. This reads the part of YAML
/// that such files use: plain, quoted, folded and multi-line values, comments, and lists of plain
/// values, which come out joined with commas.
fn frontmatter(text: &str) -> (Fields, &str) {
    let text = text.trim_start_matches('\u{feff}');
    let none = (Fields::default(), text);
    let Some(rest) = text
        .strip_prefix("---")
        .and_then(|rest| rest.trim_start_matches([' ', '\r']).strip_prefix('\n'))
    else {
        return none;
    };
    let mut fields: BTreeMap<String, String> = BTreeMap::new();
    let mut current: Option<(String, char)> = None;
    let mut at = 0;
    for line in rest.split_inclusive('\n') {
        at += line.len();
        let line = line.trim_end();
        if line == "---" {
            let fields = fields.into_iter().map(|(name, value)| (name, value.trim().to_owned()));
            return (Fields(fields.collect()), &rest[at..]);
        }
        let indented = line.starts_with([' ', '\t']) || line.starts_with("- ") || line.is_empty();
        if indented {
            if let Some((name, style)) = &current
                && let Some(value) = fields.get_mut(name)
            {
                let line = line.trim();
                match (line.strip_prefix("- "), style) {
                    (Some(item), ' ') => {
                        if !value.is_empty() {
                            value.push_str(", ");
                        }
                        value.push_str(&plain(item.trim()));
                    }
                    (_, '|') => value.push_str(&format!("{line}\n")),
                    _ if line.is_empty() => value.push('\n'),
                    _ => {
                        if !value.is_empty() && !value.ends_with('\n') {
                            value.push(' ');
                        }
                        value.push_str(line);
                    }
                }
            }
            continue;
        }
        let Some((name, value)) = line.split_once(':') else { continue };
        let value = value.trim();
        let (value, style) = match value.trim_end_matches(['-', '+']) {
            "|" => ("", '|'),
            ">" => ("", '>'),
            _ => (value, ' '),
        };
        let (name, value) = (name.trim().to_owned(), plain(value));
        // A hint like `[file] [format]` only looks like a list.
        let list = value.strip_prefix('[').and_then(|list| list.strip_suffix(']'));
        let value = match list.filter(|_| name != "argument-hint") {
            Some(list) => items(list).into_iter().map(plain).collect::<Vec<_>>().join(", "),
            None => value,
        };
        fields.insert(name.clone(), value);
        current = Some((name, style));
    }
    none
}

/// A value without its quotes, and without the comment behind it.
fn plain(value: &str) -> String {
    let is_comment = |rest: &str| rest.is_empty() || rest.trim_start().starts_with('#');
    let quoted = |quote: char| {
        let (inner, rest) = value.strip_prefix(quote)?.rsplit_once(quote)?;
        is_comment(rest).then_some(inner)
    };
    if let Some(inner) = quoted('"') {
        return inner.replace("\\\"", "\"").replace("\\\\", "\\");
    }
    if let Some(inner) = quoted('\'') {
        return inner.replace("''", "'");
    }
    value.split(" #").next().unwrap_or_default().trim_end().to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(dir: &Path, name: &str, text: &str) {
        let path = dir.join(name);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }

    #[test]
    fn reads_the_fields_that_people_write() {
        let text = "---\r\nname: a # not b\ndescription: >-\n  one\n  two # three\ntools: [Read, \"Bash\"]\nlist:\n  - x # not y\n  - 'y'\nquoted: \"a: b\"\nlong: start\n  goes on\nargument-hint: [file] [format]\nescaped: \"say \\\"C:\\\\x #1\\\"\" # so\nsingle: 'it''s'\nnumber: #1\n---\n\nBody\n---\nmore";
        let (fields, body) = frontmatter(text);
        let field = |name: &str| fields.0[name].as_str();
        assert_eq!((field("name"), field("description")), ("a", "one two # three"));
        assert_eq!((field("tools"), field("list")), ("Read, Bash", "x, y"));
        assert_eq!((field("quoted"), field("long")), ("a: b", "start goes on"));
        assert_eq!((field("argument-hint"), field("number")), ("[file] [format]", "#1"));
        assert_eq!((field("escaped"), field("single")), ("say \"C:\\x #1\"", "it's"));
        assert_eq!(body, "\nBody\n---\nmore");
        assert_eq!(frontmatter("no fields").1, "no fields");
        assert_eq!(frontmatter("---\nnever: closed").1, "---\nnever: closed");
    }

    #[test]
    fn projects_override_the_user() {
        let dir = tempfile::tempdir().unwrap();
        let home = Home(dir.path().join("home"));
        let project = dir.path().join("project");
        let cwd = project.join("sub");
        std::fs::create_dir_all(project.join(".git")).unwrap();
        std::fs::create_dir_all(&cwd).unwrap();
        write(&home.0, "AGENTS.md", "from the user");
        write(&home.0, "skills/a/SKILL.md", "---\nname: a\ndescription: old\n---\n");
        write(
            &project,
            ".vocs-harness/skills/a/SKILL.md",
            "---\ndescription: new\ndisable-model-invocation: true\n---\nDo $1.",
        );
        write(
            &project,
            ".vocs-harness/commands/git/fix.md",
            "---\ndescription: Fixes\n---\nFix $ARGUMENTS now",
        );
        write(
            &project,
            ".vocs-harness/agents/r.md",
            "---\nname: r\ndescription: Reviews\ntools: Read, Grep\nmodel: inherit\n---\nReview.",
        );
        write(&project, "AGENTS.md", "root\n@extra.md\n@missing.md");
        write(&project, "extra.md", "included");
        write(&cwd, "AGENTS.md", "sub");

        let sources = Sources { instructions: true, ..Sources::default() };
        let resources = Resources::load(&home, &cwd, sources);
        let texts: Vec<&str> = resources.instructions.iter().map(|i| i.text.as_str()).collect();
        assert_eq!(texts, ["from the user", "root\nincluded\n@missing.md", "sub"]);
        assert_eq!(resources.skills.len(), 1);
        assert!(resources.skills[0].description == "new" && resources.skills[0].manual);
        let reviewer = resources.agent("r").unwrap();
        assert_eq!(
            (reviewer.tools.as_deref(), &reviewer.model),
            (Some(&["Read".to_owned(), "Grep".into()][..]), &None)
        );
        assert!(resources.agent("general-purpose").is_some());

        let text = |name: &str, arguments: &str| {
            let draft = resources.draft(name, arguments, &Facts::default())?.unwrap();
            let parts = draft.parts.into_iter().map(|part| match part {
                Part::Text(text) => text,
                Part::Command(command) => panic!("{command}"),
            });
            Some(parts.collect::<String>())
        };
        assert_eq!(text("git:fix", "the bug").as_deref(), Some("Fix the bug now"));
        let skill = text("a", "this that").unwrap();
        assert!(
            skill.starts_with("Use the skill \"a\".") && skill.ends_with("\n\nDo this."),
            "{skill}"
        );
        assert_eq!(text("unknown", ""), None);
        assert!(Resources::load(&home, &cwd, Sources::default()).instructions.is_empty());
    }

    /// Loads what is in a folder like Claude Code's.
    fn claude(dir: &Path, trusted: bool) -> Resources {
        let origin = Origin { claude: true, trusted };
        let mut resources = Resources::default();
        resources.load_skills(&dir.join("skills"), origin);
        resources.load_commands(&dir.join("commands"), origin);
        resources.load_agents(&dir.join("agents"), origin);
        resources
    }

    #[test]
    fn a_command_can_bring_rules_a_model_and_commands() {
        let dir = tempfile::tempdir().unwrap();
        write(
            dir.path(),
            "commands/commit.md",
            "---\nallowed-tools: Bash(git add:*), Bash(\"${CLAUDE_PROJECT_DIR}/x.sh\" *) # is all\ndisallowed-tools: WebFetch Edit(${CLAUDE_PROJECT_DIR}/a)\nmodel: sonnet\neffort: low\nargument-hint: [message]\nhooks:\n  Stop: []\n---\n# Commits the changes\n\nStatus: !`git status --short`\n\nCommit with \"$0\".",
        );
        let facts = Facts { project: "/p".into(), ..Facts::default() };
        let trusted = claude(dir.path(), true);
        let command = &trusted.commands[0];
        let shown = (command.description.as_str(), command.hint.as_str());
        assert_eq!(shown, ("Commits the changes", "[message]"));
        assert!(trusted.risks.is_empty() && trusted.runs_commands("commit"));
        let draft = trusted.draft("commit", "'fix it'", &facts).unwrap().unwrap();
        let parts = [
            Part::Text("# Commits the changes\n\nStatus: ".into()),
            Part::Command("git status --short".into()),
            Part::Text("\n\nCommit with \"fix it\".".into()),
        ];
        assert_eq!(draft.parts, parts);
        let terms = Terms {
            from: "/commit".into(),
            allow: vec!["Bash(git add:*)".into(), "Bash(\"/p/x.sh\" *)".into()],
            deny: vec!["WebFetch".into(), "Edit(/p/a)".into()],
            model: Some("sonnet".into()),
            effort: Some(Effort::Low),
        };
        assert_eq!(draft.terms, terms);
        let caveat = draft.caveat.unwrap();
        assert!(caveat.contains("hooks") && !caveat.contains("trust"), "{caveat}");

        // Without trust it can only make things stricter.
        let untrusted = claude(dir.path(), false);
        let risk = "lets /commit do this without asking: Bash(git add:*), Bash(\"${CLAUDE_PROJECT_DIR}/x.sh\" *)";
        assert_eq!(untrusted.risks, [risk]);
        let draft = untrusted.draft("commit", "x", &facts).unwrap().unwrap();
        assert_eq!(draft.terms, Terms { allow: Vec::new(), model: None, effort: None, ..terms });
        let caveat = draft.caveat.unwrap();
        assert!(caveat.contains("hooks") && caveat.contains("vh trust"), "{caveat}");
        assert!(caveat.contains("it keeps your model"), "{caveat}");
    }

    #[test]
    fn an_own_type_can_replace_a_built_in_one() {
        let dir = tempfile::tempdir().unwrap();
        let home = Home(dir.path().join("home"));
        write(
            &home.0,
            "agents/x.md",
            "---\nname: Explore\ndescription: Mine\nmodel: haiku\n---\nx",
        );
        let resources = Resources::load(&home, dir.path(), Sources::default());
        assert_eq!(resources.agents.len(), 2);
        for name in ["Explore", "explore"] {
            let kind = resources.agent(name).unwrap();
            assert_eq!((kind.description.as_str(), kind.model.as_deref()), ("Mine", Some("haiku")));
        }
    }

    #[test]
    fn folders_can_group_skills_commands_and_agents() {
        let dir = tempfile::tempdir().unwrap();
        let home = Home(dir.path().join("home"));
        let project = dir.path().join("project");
        std::fs::create_dir_all(project.join(".git")).unwrap();
        let own = project.join(".vocs-harness");
        write(
            &own,
            "agents/review/security.md",
            "---\nname: s\ndescription: S\nmodel: opus\n---\nx",
        );
        write(&own, "skills/web/forms/SKILL.md", "---\ndescription: Forms\n---\nx");
        write(&own, "skills/web/forms/more/SKILL.md", "---\ndescription: Part of it\n---\nx");
        write(&own, "commands/a/b/c.md", "---\neffort: low\n---\nx");
        // This is no agent, but the other two are meant to be some.
        write(&own, "agents/README.md", "# Our agents\n\nOne for reviews.\n\nMore soon.\n\n---\n");
        write(&own, "agents/open.md", "---\nname: open\ndescription: O\n\nx");
        write(&own, "agents/late.md", "# Late\n---\nname: late\ndescription: L\n---\nx");
        let load =
            |trusted| Resources::load(&home, &project, Sources { trusted, ..Sources::default() });
        let untrusted = load(false);
        let broken = |name: &str| {
            let is_meant =
                |text: &&String| text.contains(&format!("agents/{name}.md needs a name"));
            untrusted.warnings.iter().filter(is_meant).count()
        };
        assert_eq!((broken("open"), broken("late")), (1, 1), "{:?}", untrusted.warnings);
        assert_eq!(untrusted.warnings.len(), 2, "{:?}", untrusted.warnings);
        assert_eq!(untrusted.skills.iter().map(|s| &*s.name).collect::<Vec<_>>(), ["forms"]);
        assert_eq!(untrusted.commands[0].name, "a:b:c");
        assert_eq!(untrusted.agent("s").unwrap().model, None);
        let risk = "chooses the model or the effort for /a:b:c, the subagent s";
        assert_eq!(untrusted.risks, [risk]);
        let trusted = load(true);
        assert_eq!(trusted.agent("s").unwrap().model.as_deref(), Some("opus"));
        assert!(trusted.risks.is_empty());
    }

    #[test]
    fn a_skill_says_who_may_start_it() {
        let dir = tempfile::tempdir().unwrap();
        write(
            dir.path(),
            "skills/one/SKILL.md",
            "---\nname: The first one\ndescription: First\nwhen_to_use: At noon.\nuser-invocable: no\n---\nRun ${CLAUDE_SKILL_DIR}/x",
        );
        write(
            dir.path(),
            "skills/two/SKILL.md",
            "---\ndisable-model-invocation: on # only me\ncontext: fork\nshell: PowerShell\narguments: [what, how]\n---\nThe second one\n\nRun ${CLAUDE_SKILL_DIR}/x $how",
        );
        write(dir.path(), "skills/three/SKILL.md", "---\nname: 3\n---\n");
        let resources = claude(dir.path(), true);
        assert_eq!(resources.warnings.len(), 1, "{:?}", resources.warnings);
        let facts = Facts::default();

        // A name with spaces cannot be written behind the slash.
        let one = resources.skills.iter().find(|skill| skill.name == "one").unwrap();
        assert!(one.automatic && !one.manual && one.when == "At noon.");
        assert!(resources.draft("one", "", &facts).is_none());
        let folder = one.path.parent().unwrap().to_string_lossy().replace('\\', "/");
        let expected =
            format!("<skill name=\"one\" folder=\"{folder}\">\nRun {folder}/x\n</skill>");
        assert_eq!(resources.preload("one"), Some(expected));

        let two = resources.skills.iter().find(|skill| skill.name == "two").unwrap();
        assert!(two.manual && !two.automatic && two.description == "The second one");
        assert_eq!(resources.preload("two"), None);
        let draft = resources.draft("skill:two", "a b", &facts).unwrap().unwrap();
        let folder = two.path.parent().unwrap().to_string_lossy().replace('\\', "/");
        assert_eq!(draft.parts[1], Part::Text(format!("The second one\n\nRun {folder}/x b")));
        assert_eq!(draft.shell.as_deref(), Some("powershell"));
        assert!(draft.caveat.unwrap().contains("in this conversation"));
        assert!(!resources.runs_commands("two"));
    }

    #[test]
    fn an_agent_type_says_what_it_may_do() {
        let dir = tempfile::tempdir().unwrap();
        write(
            dir.path(),
            "agents/a.md",
            "---\nname: a\ndescription: A\ntools: Read, Bash(git log:*), Edit\ndisallowedTools: Bash(rm:*)\npermissionMode: acceptEdits\nmaxTurns: 5\nomitClaudeMd: true\nautoCompactWindow: 150000\neffort: low\nskills:\n  - one\n  - two\nbackground: true\nisolation: worktree\nmemory: project\nmcpServers:\n  - db:\n      command: x\nhooks:\n  Stop: []\n---\nWork.",
        );
        write(
            dir.path(),
            "agents/b.md",
            "---\nname: b\ndescription: B\npermissionMode: plan\nmaxTurns: 0\neffort: huge\nmcpServers: [github]\n---\nLook.",
        );
        write(
            dir.path(),
            "agents/c.md",
            "---\nname: c\ndescription: C\ntools: \"*\"\npermissionMode: wild\n---\nDo.",
        );
        let trusted = claude(dir.path(), true);
        let a = trusted.agent("a").unwrap();
        let expected = AgentKind {
            name: "a".into(),
            description: "A".into(),
            prompt: "Work.".into(),
            tools: Some(["Read", "Bash(git log:*)", "Edit"].map(String::from).into()),
            without: vec!["Bash(rm:*)".into()],
            effort: Some(Effort::Low),
            max_turns: Some(5),
            skills: vec!["one".into(), "two".into()],
            background: true,
            no_instructions: true,
            compact_at: Some(150_000),
            mode: Some(Mode::AcceptEdits),
            lacks: a.lacks.clone(),
            ..AgentKind::default()
        };
        assert_eq!(*a, expected);
        let caveat = a.caveat().unwrap();
        for what in ["hooks", "copy", "remembers", "MCP servers"] {
            assert!(caveat.contains(what), "{what}: {caveat}");
        }
        let b = trusted.agent("b").unwrap();
        assert!(b.read_only && b.mode.is_none() && b.lacks.is_empty() && b.max_turns.is_none());
        assert_eq!(trusted.agent("c").unwrap().tools, None);
        let warnings = trusted.warnings.join("\n");
        for what in ["`maxTurns`", "`effort`", "no mode \"wild\""] {
            assert!(warnings.contains(what), "{what}: {warnings}");
        }
        assert!(trusted.warnings.len() == 3 && trusted.risks.is_empty());

        let untrusted = claude(dir.path(), false);
        let a = untrusted.agent("a").unwrap();
        assert!(a.mode.is_none() && a.caveat().unwrap().contains("vh trust"));
        assert_eq!(untrusted.risks, ["lets the subagent a edit files without asking"]);
    }

    #[test]
    fn rules_are_for_all_files_or_for_some() {
        let dir = tempfile::tempdir().unwrap();
        let home = Home(dir.path().join("home"));
        let project = dir.path().join("project");
        std::fs::create_dir_all(project.join(".git")).unwrap();
        write(&home.0, "rules/mine.md", "Mine.");
        write(&project, "AGENTS.md", "Top.");
        write(&project, ".vocs-harness/rules/style.md", "Style.\n@../../more.md");
        write(&project, "more.md", "More.");
        write(&project, ".vocs-harness/rules/notes.txt", "No rule.");
        let fits = |paths: &str, yes: &[&str], no: &[&str]| {
            write(&project, ".vocs-harness/rules/api/x.md", &format!("---\n{paths}\n---\nScoped."));
            let sources = Sources { instructions: true, ..Sources::default() };
            let resources = Resources::load(&home, &project, sources);
            assert_eq!(resources.warnings, Vec::<String>::new());
            let texts: Vec<&str> = resources.instructions.iter().map(|i| i.text.as_str()).collect();
            assert_eq!(texts, ["Mine.", "Top.", "Style.\nMore."]);
            let [rule] = &resources.scoped[..] else { panic!("{:?}", resources.scoped) };
            assert_eq!(rule.file.text, "Scoped.");
            for path in yes {
                assert!(rule.covers(&project.join(path)), "{paths}: {path}");
            }
            for path in no {
                assert!(!rule.covers(&project.join(path)), "{paths}: {path}");
            }
        };
        // The examples of Claude Code's documentation.
        fits("paths:\n  - \"src/api/**/*.ts\"", &["src/api/a.ts", "src/api/b/c.ts"], &["src/a.ts"]);
        fits("paths: '**/*.ts'", &["a.ts", "b/c/d.ts"], &["a.tsx"]);
        fits("paths: src/**/*", &["src/a", "src/b/c.d"], &["a", "lib/src/b"]);
        fits("paths: \"*.md\"", &["a.md", "docs/b.md"], &["a.txt"]);
        fits("paths: /*.md", &["a.md"], &["docs/b.md"]);
        fits("paths: src/components/*.tsx", &["src/components/a.tsx"], &["src/components/b/a.tsx"]);
        let several =
            "paths:\n  - \"src/**/*.{ts,tsx}\"\n  - \"lib/**/*.ts\"\n  - \"tests/**/*.test.ts\"";
        let yes = ["src/a.ts", "src/b/c.tsx", "lib/x.ts", "tests/y.test.ts"];
        fits(several, &yes, &["lib/x.tsx", "tests/y.ts"]);
        fits("paths: [\"src/**/*.{ts,tsx}\", 'lib/**/*.ts']", &yes[..3], &["lib/x.tsx"]);
        fits("paths: src/**/*.{ts,tsx}, lib/**/*.ts", &yes[..3], &["lib/x.tsx"]);
        fits("paths: src/api", &["src/api/a.ts"], &["src/apis/a.ts"]);
    }

    #[test]
    fn a_project_cannot_include_files_from_elsewhere_without_trust() {
        let dir = tempfile::tempdir().unwrap();
        let home = Home(dir.path().join("home"));
        let project = dir.path().join("project");
        std::fs::create_dir_all(project.join(".git")).unwrap();
        write(dir.path(), "private", "secret");
        write(dir.path(), "home/AGENTS.md", "@../private");
        write(&project, "sub/AGENTS.md", "@../inner.md\n@../../private\n@../../missing");
        write(&project, "inner.md", "inner");

        let mut sources = Sources { instructions: true, ..Sources::default() };
        let cwd = project.join("sub");
        let load = |sources| {
            let resources = Resources::load(&home, &cwd, sources);
            let texts = resources.instructions.into_iter().map(|file| file.text);
            (texts.collect::<Vec<_>>(), resources.warnings)
        };
        let (texts, warnings) = load(sources);
        assert_eq!(texts, ["secret", "inner\n@../../private\n@../../missing"]);
        assert_eq!(warnings.len(), 1);
        assert!(
            warnings[0].contains("private") && warnings[0].contains("vh trust"),
            "{warnings:?}"
        );
        if cfg!(windows) {
            write(&project, "AGENTS.md", "@//server/share/x");
            assert_eq!(load(sources).1.len(), 2);
            std::fs::remove_file(project.join("AGENTS.md")).unwrap();
        }
        sources.trusted = true;
        let (texts, warnings) = load(sources);
        assert_eq!(texts, ["secret", "inner\nsecret\n@../../missing"]);
        assert!(warnings.is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn a_link_is_no_way_around_that() {
        let dir = tempfile::tempdir().unwrap();
        let project = dir.path().join("project");
        std::fs::create_dir_all(project.join(".git")).unwrap();
        write(dir.path(), "private", "secret");
        std::os::unix::fs::symlink(dir.path().join("private"), project.join("AGENTS.md")).unwrap();
        let mut sources = Sources { instructions: true, ..Sources::default() };
        let home = Home(dir.path().join("home"));
        let resources = Resources::load(&home, &project, sources);
        assert!(resources.instructions.is_empty() && resources.warnings.len() == 1);

        // The same goes for a whole folder of rules, and one can also lead back to itself.
        std::fs::remove_file(project.join("AGENTS.md")).unwrap();
        write(dir.path(), "shared/a.md", "shared");
        write(&project, ".vocs-harness/rules/own.md", "own");
        let rules = project.join(".vocs-harness/rules");
        std::os::unix::fs::symlink(dir.path().join("shared"), rules.join("shared")).unwrap();
        std::os::unix::fs::symlink(&rules, rules.join("again")).unwrap();
        let resources = Resources::load(&home, &project, sources);
        assert_eq!((resources.instructions.len(), resources.warnings.len()), (1, 1));
        sources.trusted = true;
        let resources = Resources::load(&home, &project, sources);
        assert_eq!((resources.instructions.len(), resources.warnings.len()), (2, 0));

        // And for the files of skills, commands and agent types.
        let text = "---\nname: x\ndescription: private\n---\nprivate";
        for name in ["SKILL.md", "agents/x.md", "commands/x.md"] {
            write(dir.path(), &format!("elsewhere/{name}"), text);
        }
        let own = project.join(".vocs-harness");
        let link = |from: &str, to: &str| {
            std::fs::create_dir_all(own.join(to).parent().unwrap()).unwrap();
            let from = dir.path().join("elsewhere").join(from);
            std::os::unix::fs::symlink(from, own.join(to)).unwrap();
        };
        link("SKILL.md", "skills/one/SKILL.md");
        link("", "skills/two");
        link("agents/x.md", "agents/x.md");
        link("commands", "commands/more");
        sources = Sources::default();
        let resources = Resources::load(&home, &project, sources);
        assert!(resources.skills.is_empty() && resources.commands.is_empty());
        assert!(resources.agent("x").is_none());
        assert_eq!(resources.warnings.len(), 4, "{:?}", resources.warnings);
        sources.trusted = true;
        let resources = Resources::load(&home, &project, sources);
        assert!(resources.agent("x").is_some() && resources.commands[0].name == "more:x");

        // A file that was fine when it was found can have become a link.
        std::fs::remove_file(own.join("commands/more")).unwrap();
        write(&own, "commands/x.md", "fine");
        let resources = Resources::load(&home, &project, Sources::default());
        std::fs::remove_file(own.join("commands/x.md")).unwrap();
        link("commands/x.md", "commands/x.md");
        let draft = resources.draft("x", "", &Facts::default()).unwrap();
        assert!(draft.unwrap_err().contains("leads out of the project"));
    }
}
