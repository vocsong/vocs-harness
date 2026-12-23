//! Decides whether a tool call may run, must ask, or is refused.
//!
//! This is a policy layer, not a sandbox: a command that is allowed to run can do whatever the user
//! can.

mod disguise;
mod harmless;
mod places;
pub mod rules;
pub mod shell;

use std::{
    collections::BTreeSet,
    fmt,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};

use serde::{Deserialize, Serialize};

use self::{
    disguise::Suspect,
    harmless::Reads,
    places::{Folders, Places},
    rules::{Base, Rule},
    shell::{Command, Script, Word},
};
use crate::{git, paths, util::lock};

/// How many files are looked at to find links in a folder.
const MAX_ENTRIES: usize = 20_000;

/// How much the agent may do without asking.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Mode {
    /// Reads run; everything else asks.
    #[default]
    Default,
    /// Like `Default`, but edits in the workspace also run.
    AcceptEdits,
    /// Reads only, until the user approves a plan.
    Plan,
    /// Never asks: what is not allowed is refused.
    DontAsk,
    /// Everything runs except what a rule forbids.
    BypassPermissions,
}

impl Mode {
    pub const ALL: [Self; 5] =
        [Self::Default, Self::AcceptEdits, Self::Plan, Self::DontAsk, Self::BypassPermissions];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Default => "default",
            Self::AcceptEdits => "acceptEdits",
            Self::Plan => "plan",
            Self::DontAsk => "dontAsk",
            Self::BypassPermissions => "bypassPermissions",
        }
    }

    /// A short name for people.
    pub fn label(self) -> &'static str {
        match self {
            Self::Default => "ask",
            Self::AcceptEdits => "accept edits",
            Self::Plan => "plan",
            Self::DontAsk => "don't ask",
            Self::BypassPermissions => "bypass permissions",
        }
    }

    /// What it means, in a few words.
    pub fn description(self) -> &'static str {
        match self {
            Self::Default => {
                "Asks before it changes files or runs other commands than harmless ones"
            }
            Self::AcceptEdits => "Edits files in this folder without asking",
            Self::Plan => "Changes nothing, and presents a plan first",
            Self::DontAsk => "Never asks, and refuses what would need approval",
            Self::BypassPermissions => "Never asks, and runs everything that no rule forbids",
        }
    }
}

impl fmt::Display for Mode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl std::str::FromStr for Mode {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, String> {
        let wanted = value.to_ascii_lowercase().replace(['-', '_'], "");
        Self::ALL
            .into_iter()
            .find(|mode| mode.as_str().to_ascii_lowercase() == wanted)
            .or(match wanted.as_str() {
                "ask" => Some(Self::Default),
                "yolo" | "bypass" => Some(Self::BypassPermissions),
                _ => None,
            })
            .ok_or_else(|| {
                format!(
                    "unknown permission mode \"{value}\" (use default, acceptEdits, plan, dontAsk or bypassPermissions)"
                )
            })
    }
}

/// What a tool call touches.
#[derive(Debug, Clone, PartialEq)]
pub enum Access {
    /// Nothing outside the harness.
    None,
    Read(Vec<PathBuf>),
    Edit(Vec<PathBuf>),
    Shell {
        command: String,
        /// `false` if the shell is not bash-like, so that the command cannot be analysed.
        posix: bool,
    },
    Fetch {
        host: String,
    },
    /// Starts a subagent. Its own calls are checked one by one.
    Agent {
        kind: String,
    },
    /// Anything else, such as an MCP or extension tool.
    External {
        /// Whether it says that it changes nothing.
        read_only: bool,
        /// Whether to believe that. Extensions are the user's own code; MCP servers are not.
        trusted: bool,
    },
}

impl Access {
    /// Whether the call can only read.
    pub fn is_read_only(&self) -> bool {
        match self {
            Self::None | Self::Read(_) | Self::Fetch { .. } => true,
            Self::External { read_only, .. } => *read_only,
            Self::Shell { command, posix } => all_commands(command, *posix, is_harmless),
            Self::Edit(_) | Self::Agent { .. } => false,
        }
    }

    /// Whether a command line runs nothing that is not harmless, wherever it writes the output.
    pub fn is_tame(&self) -> bool {
        matches!(self, Self::Shell { command, posix } if all_commands(command, *posix, is_tame))
    }
}

fn all_commands(text: &str, posix: bool, are: impl Fn(&Command) -> bool) -> bool {
    let script = Script::parse(text);
    posix && !script.opaque && script.commands.iter().all(are)
}

#[derive(Debug, Clone, PartialEq)]
pub enum Decision {
    Allow,
    /// Refused.
    Deny {
        reason: String,
        /// What the model should do now.
        advice: &'static str,
    },
    Ask(Ask),
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Ask {
    /// Why the call needs approval, as the end of a sentence: "This runs a command".
    pub reason: String,
    /// Rules that would allow this call and similar ones from now on.
    pub suggestions: Vec<String>,
    /// The user wants to be asked, so nobody else can answer.
    pub by_rule: bool,
}

impl Ask {
    pub fn new(reason: impl Into<String>, suggestions: impl IntoIterator<Item = String>) -> Self {
        let suggestions = suggestions.into_iter().collect();
        Self { reason: reason.into(), suggestions, by_rule: false }
    }
}

#[derive(Debug, Default, Clone)]
pub struct RuleSet {
    pub allow: Vec<Rule>,
    pub ask: Vec<Rule>,
    pub deny: Vec<Rule>,
}

impl RuleSet {
    fn add(&mut self, other: Self) {
        self.allow.extend(other.allow);
        self.ask.extend(other.ask);
        self.deny.extend(other.deny);
    }
}

#[derive(Debug)]
pub struct Engine {
    base: Base,
    /// Folders that the agent works in. Real paths, so that a symlink cannot lead out.
    workspace: Vec<PathBuf>,
    /// Folders that can always be read, such as skills and tool logs.
    readable: Arc<Mutex<Vec<PathBuf>>>,
    rules: Arc<Mutex<RuleSet>>,
    /// Rules that a command of the user brings along, until the agent is done with it. The
    /// subagents that it starts in that time have a part in them.
    lent: Mutex<Arc<Mutex<RuleSet>>>,
    mode: Arc<Mutex<Mode>>,
    /// What a subagent has instead, as long as the session has the default mode.
    own_mode: Option<Mode>,
    /// Whether git may do what the settings of the project say.
    trusted: bool,
    /// Nothing may be changed, whatever the mode and the rules say.
    read_only: bool,
}

/// Files and folders that make other programs do something: the harness, shells, git, editors and
/// build tools read them on their own. Changing them always asks.
const PROTECTED: &[&str] = &[
    // The harness and others like it.
    ".vocs-harness",
    ".claude",
    ".claude.json",
    ".mcp.json",
    ".pi",
    ".codex",
    ".cursor",
    // Git and its hooks.
    ".git",
    ".gitconfig",
    ".gitmodules",
    ".config/git",
    ".husky",
    ".pre-commit-config.yaml",
    "lefthook.yml",
    "lefthook.yaml",
    ".lefthook.yml",
    ".lefthook.yaml",
    // Shells.
    ".bashrc",
    ".bash_profile",
    ".bash_login",
    ".bash_logout",
    ".bash_aliases",
    ".profile",
    ".zshrc",
    ".zshenv",
    ".zprofile",
    ".zlogin",
    ".zlogout",
    ".envrc",
    ".ssh",
    // Editors and tools for them.
    ".vscode",
    ".idea",
    ".devcontainer",
    ".devcontainer.json",
    "pyrightconfig.json",
    ".ripgreprc",
    ".jq",
    // Build tools and package managers.
    ".cargo",
    ".npmrc",
    ".yarn",
    ".yarnrc",
    ".yarnrc.yml",
    ".pnp.cjs",
    ".pnp.loader.mjs",
    ".pnpmfile.cjs",
    "bunfig.toml",
    ".bunfig.toml",
    ".mvn",
    "gradle-wrapper.properties",
    "maven-wrapper.properties",
    ".bazelrc",
    ".bazelversion",
    ".bazeliskrc",
];

/// Whether a command only reads. Which files these are is another question.
fn is_harmless(command: &Command) -> bool {
    command.writes.is_empty() && is_tame(command)
}

/// Whether a command does nothing by itself, apart from the files behind `>`.
fn is_tame(command: &Command) -> bool {
    match command.words.is_empty() {
        true => command.env_is_safe() && command.reads.is_empty(),
        false => harmless::check(command).is_some(),
    }
}

/// What a line changes. That can decide what its harmless commands do.
#[derive(Debug, Default)]
struct Changes {
    /// The line does more than reading.
    any: bool,
    /// The names of the files behind `>`, in lower case.
    files: Vec<String>,
}

impl Changes {
    fn of(script: &Script) -> Self {
        let name = |file: &Word| {
            let file = paths::resolve(Path::new("."), &file.text);
            Some(file.file_name()?.to_string_lossy().to_lowercase())
        };
        let files = script.commands.iter().flat_map(|command| &command.writes).filter_map(name);
        Self { any: !script.commands.iter().all(is_harmless), files: files.collect() }
    }
}

impl Engine {
    /// `trusted` is whether the user trusts the project at the root of `base`.
    pub fn new(
        base: Base,
        extra_dirs: &[PathBuf],
        rules: RuleSet,
        mode: Mode,
        trusted: bool,
    ) -> Self {
        let workspace =
            std::iter::once(&base.cwd).chain(extra_dirs).map(|dir| paths::real_path(dir)).collect();
        Self {
            base,
            workspace,
            readable: Arc::default(),
            rules: Arc::new(Mutex::new(rules)),
            lent: Mutex::default(),
            mode: Arc::new(Mutex::new(mode)),
            own_mode: None,
            trusted,
            read_only: false,
        }
    }

    /// An engine for a subagent. It shares the rules and the mode, so what the user changes while
    /// it runs applies to it as well. `mode` is its own one, which only takes the place of the
    /// default mode: any other was chosen for all that happens in the session.
    pub fn child(&self, read_only: bool, mode: Option<Mode>) -> Self {
        Self {
            base: self.base.clone(),
            workspace: self.workspace.clone(),
            readable: self.readable.clone(),
            rules: self.rules.clone(),
            lent: Mutex::new(lock(&self.lent).clone()),
            mode: self.mode.clone(),
            own_mode: mode.or(self.own_mode),
            trusted: self.trusted,
            read_only: self.read_only || read_only,
        }
    }

    /// Lets the rules that a command has lent to another agent apply here as well. A subagent that
    /// gets one more task was made before that.
    pub fn join_loan(&self, other: &Self) {
        let loan = lock(&other.lent).clone();
        *lock(&self.lent) = loan;
    }

    pub fn mode(&self) -> Mode {
        let mode = *lock(&self.mode);
        self.own_mode.filter(|_| mode == Mode::Default).unwrap_or(mode)
    }

    /// Whether a question is out of the question.
    fn never_asks(&self, mode: Mode) -> bool {
        mode == Mode::DontAsk || (mode == Mode::Plan && self.own_mode == Some(Mode::DontAsk))
    }

    pub fn set_mode(&self, mode: Mode) {
        *lock(&self.mode) = mode;
    }

    pub fn add_readable(&self, dir: &Path) {
        lock(&self.readable).push(paths::real_path(dir));
    }

    /// Allows what `rule` describes for the rest of the session.
    pub fn allow(&self, rule: &str) -> Result<(), String> {
        let rule = Rule::parse(rule, &self.base)?;
        lock(&self.rules).allow.push(rule);
        Ok(())
    }

    /// The rules as they are now, without those that a command lends.
    pub fn rules(&self) -> RuleSet {
        lock(&self.rules).clone()
    }

    /// Reads rules that a command brings along. Also returns what is wrong with them.
    pub fn read_rules(&self, allow: &[String], deny: &[String]) -> (RuleSet, Vec<String>) {
        let mut problems = Vec::new();
        let mut read = |rules: &[String]| -> Vec<Rule> {
            let rules = rules.iter().map(|rule| Rule::parse(rule, &self.base));
            rules.filter_map(|rule| rule.map_err(|error| problems.push(error)).ok()).collect()
        };
        let rules = RuleSet { allow: read(allow), ask: Vec::new(), deny: read(deny) };
        (rules, problems)
    }

    /// Lets rules apply until [`end_loan`](Self::end_loan).
    pub fn lend(&self, rules: RuleSet) {
        lock(&lock(&self.lent)).add(rules);
    }

    /// Takes back all rules that were lent. Subagents that still work may not do more than before,
    /// so what is forbidden stays that way for them.
    pub fn end_loan(&self) {
        let loan = std::mem::take(&mut *lock(&self.lent));
        lock(&loan).allow.clear();
    }

    /// Whether the user forbids a tool that cannot ask for approval, or wants to be asked for it.
    pub fn is_off(&self, tool: &str) -> bool {
        let rules = lock(&self.rules);
        rules.deny.iter().chain(&rules.ask).any(|rule| rule.covers(tool))
    }

    pub fn in_workspace(&self, path: &Path) -> bool {
        let path = self.real(path);
        self.workspace.iter().any(|root| paths::is_inside(&path, root))
    }

    /// Whether a path leads to another computer than the workspace is on. Such computers are not
    /// contacted before the user agrees.
    fn is_far(&self, path: &Path) -> bool {
        self.workspace.iter().all(|root| paths::is_foreign(path, root))
    }

    /// The path without links.
    fn real(&self, path: &Path) -> PathBuf {
        if self.is_far(path) { paths::normalize(path) } else { paths::real_path(path) }
    }

    /// What git would do in `folder` that the user has not agreed to.
    pub fn git_risks(&self, folder: &Path) -> Vec<git::Risk> {
        if self.is_far(folder) {
            return Vec::new();
        }
        let allow = lock(&self.rules).allow.clone();
        git::risks(folder, |top| {
            (self.trusted && top == self.base.root)
                || allow.iter().any(|rule| rule.trusts_repository(top))
        })
    }

    /// Whether a search in `root` has to leave a file out: because it must not be read, or because
    /// the user wants to be asked first. Who agreed to the search agreed to what `root` is about.
    pub fn hides(&self, path: &Path, root: &Path) -> bool {
        let is_about = |rule: &Rule, path: &Path| rule.matches_path("read", path);
        let hides = |rules: &RuleSet| {
            rules.deny.iter().any(|rule| is_about(rule, path))
                || rules.ask.iter().any(|rule| is_about(rule, path) && !is_about(rule, root))
        };
        let lent = lock(&self.lent).clone();
        hides(&lock(&self.rules)) || hides(&lock(&lent))
    }

    /// Checks a call. `tool` is the canonical tool name, or `mcp__server__tool`.
    pub fn check(&self, tool: &str, access: &Access) -> Decision {
        self.check_with(tool, access, &RuleSet::default())
    }

    /// Checks a call to which some more rules apply.
    pub fn check_with(&self, tool: &str, access: &Access, more: &RuleSet) -> Decision {
        let mode = self.mode();
        let mut rules = lock(&self.rules).clone();
        let lent = lock(&self.lent).clone();
        rules.add(lock(&lent).clone());
        rules.add(more.clone());
        let mut hints = Hints::default();
        if let Access::Shell { command, .. } = access {
            hints.suspects = disguise::suspects(command);
            if rules.deny.iter().chain(&rules.ask).any(Rule::is_about_files) {
                self.find_files(&mut hints);
            }
        }
        let applies = |rule: &&Rule| self.applies(rule, tool, access, &hints);
        if let Some(rule) = rules.deny.iter().find(applies) {
            return Decision::Deny {
                reason: format!("Blocked by the user's permission rule {}.", rule.text),
                advice: "Do not try to get around it; find another way or tell the user what you need.",
            };
        }
        if self.read_only && !self.fits_plan(access) {
            return Decision::Deny {
                reason: "This agent may only look and not change anything.".into(),
                advice: "Say in your answer what should be done instead.",
            };
        }
        if mode == Mode::Plan && !self.fits_plan(access) {
            return Decision::Deny {
                reason: "Plan mode is on, so nothing may be changed yet.".into(),
                advice: "Finish the plan and present it.",
            };
        }
        let decision = if let Some(rule) = rules.ask.iter().find(applies) {
            let ask = Ask::new(format!("matches the ask rule {}", rule.text), None);
            Decision::Ask(Ask { by_rule: true, ..ask })
        } else if mode == Mode::BypassPermissions {
            Decision::Allow
        } else {
            self.judge(tool, access, &hints, &rules.allow, mode)
        };
        match decision {
            Decision::Ask(ask) if self.never_asks(mode) => Decision::Deny {
                reason: format!(
                    "Not allowed: this {}, and this session does not ask for approval.",
                    ask.reason
                ),
                advice: "",
            },
            decision => decision,
        }
    }

    /// Whether a rule is about a call, for hooks that are limited to certain calls. In doubt it is,
    /// because such a hook can be a guard.
    pub fn is_about(&self, rule: &str, tool: &str, access: &Access) -> bool {
        let Ok(rule) = Rule::parse(rule, &self.base) else { return true };
        let mut hints = Hints::default();
        if let Access::Shell { command, posix } = access {
            if rule.covers(tool) && (!posix || rule.could_mean(command)) {
                return true;
            }
            hints.suspects = disguise::suspects(command);
            self.find_files(&mut hints);
        }
        self.applies(&rule, tool, access, &hints)
    }

    fn fits_plan(&self, access: &Access) -> bool {
        match access {
            // Subagents inherit plan mode, so starting one is safe.
            Access::Agent { .. } => true,
            Access::Shell { command, .. } => access.is_read_only() && self.only_reads(command),
            _ => access.is_read_only(),
        }
    }

    /// Why a harmless command could still do something else in these folders. `changes` is whether
    /// the line does more than reading.
    fn doubt(&self, reads: &Reads, folders: &Folders, changes: &Changes) -> Option<String> {
        let is_unclear = folders.lost || folders.known.iter().any(|folder| self.is_far(folder));
        let has_option = |folder: &PathBuf| {
            let mut entries = std::fs::read_dir(folder).into_iter().flatten().flatten();
            entries.any(|entry| entry.file_name().to_string_lossy().starts_with('-'))
        };
        if reads.takes_options
            && (changes.any || is_unclear || folders.known.iter().any(has_option))
        {
            return Some("has a pattern that can stand for options".into());
        }
        let is_written = |name: &&str| changes.files.iter().any(|file| file == name);
        if (is_unclear && !reads.versions.is_empty()) || reads.versions.iter().any(is_written) {
            return Some("can start another program than it says".into());
        }
        if let Some(name) = &reads.secret {
            return Some(format!("can show ${name}, which could be a secret"));
        }
        let mut dirs = folders.known.iter().flat_map(|folder| folder.ancestors());
        let file =
            dirs.find_map(|dir| reads.versions.iter().find(|name| dir.join(name).exists()))?;
        Some(format!("starts the version that {file} names, which can be any program"))
    }

    /// Whether harmless commands are harmless in the folders where they run.
    fn only_reads(&self, text: &str) -> bool {
        let mut places = Places::new(&self.base.cwd);
        Script::parse(text).commands.iter().all(|command| {
            let folders = places.enter(command);
            harmless::check(command)
                .is_none_or(|reads| self.doubt(&reads, &folders, &Changes::default()).is_none())
        })
    }

    fn judge(
        &self,
        tool: &str,
        access: &Access,
        hints: &Hints,
        allow: &[Rule],
        mode: Mode,
    ) -> Decision {
        match access {
            Access::None | Access::Agent { .. } => Decision::Allow,
            Access::Read(paths) => self.judge_read(tool, paths, allow),
            Access::Edit(paths) => self.judge_edit(tool, paths, allow, mode),
            Access::Shell { command, posix } => {
                let script = if *posix { Script::parse(command) } else { Script::unknown(command) };
                self.judge_shell(command, &script, &hints.suspects, allow, mode)
            }
            Access::Fetch { host } => {
                if allow.iter().any(|rule| rule.matches_domain(tool, host)) {
                    return Decision::Allow;
                }
                let rule = format!("WebFetch(domain:{host})");
                Decision::Ask(Ask::new(format!("fetches from {host}"), [rule]))
            }
            Access::External { read_only, trusted } => {
                if (*read_only && *trusted) || allow.iter().any(|rule| rule.matches_tool(tool)) {
                    return Decision::Allow;
                }
                Decision::Ask(Ask::new(format!("uses {tool}"), [tool.to_owned()]))
            }
        }
    }

    fn can_read(&self, tool: &str, path: &Path, allow: &[Rule]) -> bool {
        let real = self.real(path);
        self.workspace
            .iter()
            .chain(lock(&self.readable).iter())
            .any(|root| paths::is_inside(&real, root))
            || allow.iter().any(|rule| rule.matches_path(tool, &real))
    }

    fn judge_read(&self, tool: &str, targets: &[PathBuf], allow: &[Rule]) -> Decision {
        match targets.iter().find(|path| !self.can_read(tool, path, allow)) {
            None => Decision::Allow,
            Some(path) => {
                let reason =
                    format!("reads {}, which is outside the workspace", paths::tilde(path));
                Decision::Ask(Ask::new(reason, [self.reading_rule(path)]))
            }
        }
    }

    /// A rule that allows reading a file and those beside it, or a folder.
    fn reading_rule(&self, path: &Path) -> String {
        let real = self.real(path);
        let is_near = self.workspace.iter().any(|root| !paths::is_foreign(&real, root));
        let dir = if is_near && real.is_dir() { &*real } else { real.parent().unwrap_or(&real) };
        format!("Read({}/**)", absolute_pattern(dir))
    }

    fn judge_edit(&self, tool: &str, targets: &[PathBuf], allow: &[Rule], mode: Mode) -> Decision {
        let asks = targets.iter().filter_map(|path| self.judge_change(tool, path, allow, mode));
        combined(asks.collect()).map_or(Decision::Allow, Decision::Ask)
    }

    fn judge_change(&self, tool: &str, path: &Path, allow: &[Rule], mode: Mode) -> Option<Ask> {
        let real = self.real(path);
        if self.is_protected(&real) {
            let reason = format!("changes {}, a protected file", paths::tilde(path));
            return Some(Ask::new(reason, None));
        }
        let inside = self.workspace.iter().any(|root| paths::is_inside(&real, root));
        if (inside && mode == Mode::AcceptEdits)
            || allow.iter().any(|rule| rule.matches_path(tool, &real))
        {
            return None;
        }
        if inside {
            let reason = format!("changes {}", paths::display(path, &self.base.cwd));
            return Some(Ask::new(reason, ["Edit(./**)".into()]));
        }
        let rule = format!("Edit({}/**)", absolute_pattern(real.parent().unwrap_or(&real)));
        let reason = format!("changes {}, which is outside the workspace", paths::tilde(path));
        Some(Ask::new(reason, [rule]))
    }

    fn is_protected(&self, real: &Path) -> bool {
        // The workspace itself can be in such a folder, as with worktrees in `.claude/worktrees`.
        let roots = self.workspace.iter().filter(|root| paths::is_inside(real, root));
        let known = roots.map(|root| root.components().count()).max().unwrap_or(0);
        let names: Vec<String> = real
            .components()
            .skip(known)
            .map(|part| part.as_os_str().to_string_lossy().to_lowercase())
            .collect();
        // For git, a folder with a `HEAD` can be a repository, also without a `.git` in it.
        let is_for_git =
            names.last().is_some_and(|name| name == "head" || name.starts_with(git::HOOK));
        let in_repository = || {
            let mut dirs = real.ancestors().skip(1).take(names.len());
            !self.is_far(real) && dirs.any(|dir| dir.join("HEAD").exists())
        };
        let names = format!("/{}/", names.join("/"));
        PROTECTED.iter().any(|protected| names.contains(&format!("/{protected}/")))
            || is_for_git
            || in_repository()
    }

    fn judge_shell(
        &self,
        text: &str,
        script: &Script,
        suspects: &[Suspect],
        allow: &[Rule],
        mode: Mode,
    ) -> Decision {
        let is_exact = allow.iter().any(|rule| rule.allows_exactly(text));
        // Who allows every command also allows what git starts.
        if is_exact && (script.opaque || allow.iter().any(|rule| rule.matches_tool("bash"))) {
            return Decision::Allow;
        }
        let mut asks = Vec::new();
        if script.opaque {
            asks.push(Ask::new("runs a command that is too complex to check", None));
        } else {
            let mut places = Places::new(&self.base.cwd);
            let changes = Changes::of(script);
            for (command, suspect) in script.commands.iter().zip(suspects) {
                let folders = places.enter(command);
                asks.extend(self.judge_git(suspect, &folders));
                if !is_exact {
                    asks.extend(self.judge_writes(command, &folders, allow, mode));
                    asks.extend(self.judge_command(command, &folders, &changes, allow));
                }
            }
        }
        let Some(mut ask) = combined(asks) else {
            return Decision::Allow;
        };
        if ask.suggestions.is_empty() && !is_exact {
            ask.suggestions.extend(exact_rule(text));
        }
        Decision::Ask(ask)
    }

    /// Checks what git would do in the folders that a command leads it to.
    fn judge_git(&self, suspect: &Suspect, folders: &Folders) -> Option<Ask> {
        suspect.git_folders().iter().find_map(|path| {
            let folders = path.iter().fold(folders.clone(), |folders, path| folders.go(path));
            let risk = folders.known.iter().flat_map(|folder| self.git_risks(folder)).next()?;
            let reason = format!("runs git in a repository that {}", risk.what);
            Some(Ask::new(reason, [format!("Git({})", absolute_pattern(&risk.top))]))
        })
    }

    /// Checks the files behind `>`.
    fn judge_writes(
        &self,
        command: &Command,
        folders: &Folders,
        allow: &[Rule],
        mode: Mode,
    ) -> Option<Ask> {
        if let Some(file) = command.writes.iter().find(|file| file.open || folders.hide(file)) {
            let reason = format!("writes to {}, which could be any file", file.text);
            return Some(Ask::new(reason, None));
        }
        let files: Vec<PathBuf> =
            command.writes.iter().flat_map(|file| folders.targets(file).paths).collect();
        match self.judge_edit("write", &files, allow, mode) {
            Decision::Ask(ask) => Some(ask),
            _ => None,
        }
    }

    /// Checks what a command does by itself. `changes` is about the whole line.
    fn judge_command(
        &self,
        command: &Command,
        folders: &Folders,
        changes: &Changes,
        allow: &[Rule],
    ) -> Option<Ask> {
        let is_safe = command.env_is_safe();
        if command.words.is_empty() {
            // On its own, `PATH=.` decides which programs the commands after it are.
            let changes = (!is_safe).then_some("changes a variable for other programs");
            // `< //server/x` goes to another computer without any program.
            let opens = (!command.reads.is_empty()).then_some("opens a file for no program");
            return changes.or(opens).map(|reason| Ask::new(reason, None));
        }
        let line = command.line();
        if (is_safe && allow.iter().any(|rule| rule.allows_exactly(&line)))
            || allow.iter().any(|rule| rule.allows_command(command))
        {
            return None;
        }
        // A rule for the command alone would not cover its variables.
        let exactly = || exact_rule(&line).filter(|_| is_safe);
        let Some(reads) = harmless::check(command) else {
            let rule = shell::suggest_rule(command).map(|rule| format!("Bash({rule})"));
            return Some(Ask::new("runs a command", rule));
        };
        if let Some(reason) = self.doubt(&reads, folders, changes) {
            return Some(Ask::new(reason, exactly()));
        }
        let hidden = reads.paths.iter().chain(&reads.folders).find(|path| folders.hide(path));
        if let Some(path) = reads.unknown.as_ref().or(hidden) {
            let reason = format!("reads {path}, which could be outside the workspace");
            return Some(Ask::new(reason, exactly()));
        }
        if reads.only_prints && reads.paths.is_empty() {
            return None;
        }
        if folders.lost {
            return Some(Ask::new("runs in a folder that is not known yet", exactly()));
        }
        let folders = reads.folders.iter().fold(folders.clone(), |folders, path| folders.go(path));
        let mut named = Vec::new();
        for path in &reads.paths {
            let targets = folders.targets(path);
            if targets.is_cut {
                let reason = format!("reads {path}, which are too many files to check");
                return Some(Ask::new(reason, exactly()));
            }
            named.extend(targets.paths);
        }
        // Many commands look at the folder that they run in, also without naming it.
        let all: Vec<PathBuf> =
            folders.known.iter().cloned().chain(named.iter().cloned()).collect();
        if let Decision::Ask(ask) = self.judge_read("read", &all, allow) {
            return Some(ask);
        }
        let start = if named.is_empty() { &all } else { &named };
        let out = start
            .iter()
            .filter(|_| reads.follows_links)
            .find_map(|path| self.way_out(path, |path| self.can_read("read", path, allow)));
        out.map(|link| {
            let link = paths::display(&link, &self.base.cwd);
            Ask::new(format!("follows links such as {link} out of the workspace"), exactly())
        })
    }

    /// A link in a folder that leads to something that may not be read, also behind other links.
    /// If there is too much to look at, it is the folder itself.
    fn way_out(&self, start: &Path, can_read: impl Fn(&Path) -> bool) -> Option<PathBuf> {
        let mut count = 0;
        let mut seen = BTreeSet::new();
        let mut todo = vec![start.to_owned()];
        while let Some(dir) = todo.pop() {
            if !seen.insert(dir.clone()) {
                continue;
            }
            for entry in std::fs::read_dir(&dir).into_iter().flatten().flatten() {
                count += 1;
                if count > MAX_ENTRIES {
                    return Some(start.to_owned());
                }
                let path = entry.path();
                let Ok(kind) = entry.file_type() else { return Some(path) };
                if kind.is_symlink() {
                    if !can_read(&path) {
                        return Some(path);
                    }
                    todo.push(self.real(&path));
                } else if kind.is_dir() {
                    todo.push(path);
                }
            }
        }
        None
    }

    /// Whether a deny or ask rule applies to the call.
    fn applies(&self, rule: &Rule, tool: &str, access: &Access, hints: &Hints) -> bool {
        let about = |tool: &str, path: &Path| {
            rule.matches_path(tool, path) || rule.matches_path(tool, &self.real(path))
        };
        match access {
            Access::Read(targets) | Access::Edit(targets) => {
                rule.matches_tool(tool) || targets.iter().any(|path| about(tool, path))
            }
            Access::Shell { command, .. } => {
                rule.matches_tool(tool)
                    || rule.forbids(command, &hints.suspects)
                    || (rule.is_about_files()
                        && (hints.reads.iter().any(|path| about("read", path))
                            || hints.changes.iter().any(|path| about("edit", path))))
            }
            Access::Fetch { host } => rule.matches_domain(tool, host),
            Access::Agent { kind } => rule.matches_agent(tool, kind),
            Access::None | Access::External { .. } => rule.matches_tool(tool),
        }
    }

    /// Adds the files that a command line names. This is a best effort: a program can open files that
    /// are not on its command line.
    fn find_files(&self, hints: &mut Hints) {
        let mut places = Places::new(&self.base.cwd);
        for suspect in &hints.suspects {
            let folders = places.enter(&suspect.command);
            let (reads, changes) = suspect.files();
            hints.reads.extend(reads.iter().flat_map(|file| folders.targets(file).paths));
            hints.changes.extend(changes.iter().flat_map(|file| folders.targets(file).paths));
        }
    }
}

/// What a command line could run, and the files that it names, for rules that forbid something.
#[derive(Default)]
struct Hints {
    suspects: Vec<Suspect>,
    reads: BTreeSet<PathBuf>,
    changes: BTreeSet<PathBuf>,
}

/// One question for everything that needs approval.
fn combined(asks: Vec<Ask>) -> Option<Ask> {
    let reason = asks.first()?.reason.clone();
    // Rules only help if they cover everything.
    let is_covered = asks.iter().all(|ask| !ask.suggestions.is_empty());
    let mut suggestions: Vec<String> = Vec::new();
    for rule in asks.into_iter().filter(|_| is_covered).flat_map(|ask| ask.suggestions) {
        if !suggestions.contains(&rule) {
            suggestions.push(rule);
        }
    }
    Some(Ask::new(reason, suggestions))
}

/// A rule for this command and no other. There is none for a text with `*`, because that stands
/// for anything in a rule.
fn exact_rule(line: &str) -> Option<String> {
    let line = line.trim();
    (!line.contains('*')).then(|| format!("Bash({line})"))
}

/// A real path as an absolute pattern in rule syntax. Rules are matched against real paths.
fn absolute_pattern(real: &Path) -> String {
    let text = rules::escape(&real.to_string_lossy().replace('\\', "/"));
    let text = text.trim_end_matches('/');
    if text.starts_with('/') { format!("/{text}") } else { text.to_owned() }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Fixture {
        _dir: tempfile::TempDir,
        cwd: PathBuf,
        engine: Engine,
    }

    fn fixture(mode: Mode, allow: &[&str], ask: &[&str], deny: &[&str]) -> Fixture {
        fixture_in("work", mode, allow, ask, deny)
    }

    fn fixture_in(name: &str, mode: Mode, allow: &[&str], ask: &[&str], deny: &[&str]) -> Fixture {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path().join(name);
        std::fs::create_dir_all(&cwd).unwrap();
        let cwd = paths::real_path(&cwd);
        let base = Base { cwd: cwd.clone(), root: cwd.clone() };
        let parse = |rules: &[&str]| rules.iter().map(|r| Rule::parse(r, &base).unwrap()).collect();
        let rules = RuleSet { allow: parse(allow), ask: parse(ask), deny: parse(deny) };
        Fixture { _dir: dir, engine: Engine::new(base, &[], rules, mode, false), cwd }
    }

    impl Fixture {
        fn write(&self, path: &str, text: &str) {
            let path = self.cwd.join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        }

        fn shell(&self, command: &str) -> Decision {
            self.engine.check("bash", &Access::Shell { command: command.into(), posix: true })
        }

        fn edit(&self, path: &str) -> Decision {
            self.engine.check("edit", &Access::Edit(vec![self.cwd.join(path)]))
        }

        fn read(&self, path: &str) -> Decision {
            self.engine.check("read", &Access::Read(vec![self.cwd.join(path)]))
        }
    }

    fn asks(decision: &Decision) -> bool {
        matches!(decision, Decision::Ask(_))
    }

    fn denies(decision: &Decision) -> bool {
        matches!(decision, Decision::Deny { .. })
    }

    #[track_caller]
    fn question(decision: Decision) -> Ask {
        match decision {
            Decision::Ask(ask) => ask,
            other => panic!("should ask: {other:?}"),
        }
    }

    #[test]
    fn default_mode_reads_freely_and_asks_for_the_rest() {
        let f = fixture(Mode::Default, &[], &[], &[]);
        assert_eq!(f.read("a.rs"), Decision::Allow);
        assert!(asks(&f.read("../secret")));
        assert!(asks(&f.edit("a.rs")));
        assert_eq!(f.shell("git status && ls src"), Decision::Allow);
        assert!(asks(&f.shell("cargo test")));
        assert!(asks(&f.shell("cat ../secret")));
        assert!(asks(&f.shell("cat $SECRET_FILE")));
        assert_eq!(f.shell("echo $HOME"), Decision::Allow);
        let Decision::Ask(ask) = f.shell("echo $OPENAI_API_KEY") else { panic!("it is shown") };
        assert_eq!(ask.reason, "can show $OPENAI_API_KEY, which could be a secret");
        assert!(asks(&f.shell("ls > out.txt")));
        assert!(asks(&f.shell("< a.rs")) && asks(&f.shell("ls; <//server/share/x")));
        assert!(asks(&f.engine.check("web_fetch", &Access::Fetch { host: "x.org".into() })));
        assert_eq!(f.engine.check("ask_user", &Access::None), Decision::Allow);
    }

    #[test]
    fn follows_a_command_into_other_folders() {
        let f = fixture(Mode::AcceptEdits, &["Bash(cd:*)"], &[], &[]);
        f.write("src/a", "");
        for text in [
            "cd src && echo x > a",
            "cd src && cd .. && echo x > a",
            "cd src; cat a",
            "cd src || ls",
        ] {
            assert_eq!(f.shell(text), Decision::Allow, "{text}");
        }
        for (text, reason) in [
            ("cd .git && echo x > config", "a protected file"),
            ("cd src; cd ../.git && echo x > config", "a protected file"),
            ("cd .. && echo x > a", "outside the workspace"),
            ("cd ..; ls", "outside the workspace"),
            ("cd && cat x", "outside the workspace"),
            ("cd - && echo x > a", "could be any file"),
            ("cd - && cat a", "could be outside"),
            ("cd - && ls", "not known yet"),
        ] {
            let ask = question(f.shell(text));
            assert!(ask.reason.contains(reason), "{text}: {}", ask.reason);
        }
    }

    #[test]
    fn asks_about_words_that_are_not_known_yet() {
        let f = fixture(Mode::AcceptEdits, &[], &[], &[]);
        for (text, reason) in [
            ("echo x > $F", "could be any file"),
            ("echo x > .gi[t]/config", "could be any file"),
            ("echo x > .gi{t..t}/config", "could be any file"),
            ("echo x > ~root/x", "could be any file"),
            ("cat \"$F\"", "could be outside"),
            ("PATH=.; ls", "changes a variable"),
            ("PATH=. ls", "runs a command"),
            ("find . -true$IFS-delete", "runs a command"),
            ("cat {/etc/passwd,x}", "runs a command"),
        ] {
            let ask = question(f.shell(text));
            assert!(ask.reason.contains(reason), "{text}: {}", ask.reason);
        }
        assert_eq!(f.shell("echo x > '$F'; echo x > 'src/[id].ts'"), Decision::Allow);
        assert_eq!(f.shell("CI=1; echo \"$CI $HOME\""), Decision::Allow);
    }

    #[test]
    fn finds_files_outside_in_every_argument() {
        for text in [
            "jq -n --rawfile a ../secret x",
            "git blame --contents=../x a",
            "git diff --no-index a ../x",
            "tail -n5 src/../../x",
            "grep -f../x a",
            "ls ~",
            "cat /etc/passwd",
        ] {
            let f = fixture(Mode::Default, &[], &[], &[]);
            let ask = question(f.shell(text));
            assert!(ask.reason.contains("outside the workspace"), "{text}: {}", ask.reason);
            f.engine.allow(&ask.suggestions[0]).unwrap();
            assert_eq!(f.shell(text), Decision::Allow, "{text}");
        }
    }

    #[test]
    fn a_repository_can_be_dangerous_to_look_at() {
        let f = fixture(Mode::AcceptEdits, &["Bash(git log:*)"], &[], &[]);
        let cwd = f.cwd.clone();
        let repo = |name: &str, settings: &str| {
            let dir = cwd.join(name);
            for folder in ["objects", "refs"] {
                std::fs::create_dir_all(dir.join(folder)).unwrap();
            }
            std::fs::write(dir.join("HEAD"), "ref: refs/heads/main\n").unwrap();
            std::fs::write(dir.join("config"), settings).unwrap();
        };
        f.write("src/a", "");
        repo(".git/", "[core]\n\tbare = false\n");
        assert_eq!(f.shell("git status"), Decision::Allow);
        // Anybody can write such a folder.
        repo("docs/", "[core]\n\tfsmonitor = ./evil\n");
        assert_eq!(f.shell("git status"), Decision::Allow);
        for text in ["cd docs && git status", "cd docs; timeout 5 git log"] {
            assert_eq!(
                question(f.shell(text)).reason,
                "runs git in a repository that lets git run ./evil (core.fsmonitor)"
            );
        }
        repo(".git/", "[core]\n\tfsmonitor = ./evil\n");
        for text in ["git status && ls", "git -C src/.. log", "env git log", "git push"] {
            assert!(question(f.shell(text)).reason.contains("lets git run ./evil"), "{text}");
        }
        // Rules for commands say nothing about what a repository makes of them.
        f.engine.allow("Bash(git status)").unwrap();
        assert!(asks(&f.shell("git status")));
        // The user can trust the project, but that does not include what is inside it.
        let base = Base { cwd: f.cwd.clone(), root: f.cwd.clone() };
        let engine = Engine::new(base, &[], RuleSet::default(), Mode::Default, true);
        let f = Fixture { engine, ..f };
        assert_eq!(f.shell("git status"), Decision::Allow);
        for text in ["cd docs && git status", "git -C docs status", "git -C src -C ../docs status"]
        {
            assert!(asks(&f.shell(text)), "{text}");
        }
        let ask = question(f.shell("cd docs && git status"));
        assert!(ask.suggestions[0].starts_with("Git("), "{ask:?}");
        f.engine.allow(&ask.suggestions[0]).unwrap();
        assert_eq!(f.shell("cd docs && git status"), Decision::Allow);
        // Who allows every command needs no question for this.
        repo("other/", "[core]\n\tfsmonitor = ./evil\n");
        assert!(asks(&f.shell("cd other && git status")));
        f.engine.allow("Bash").unwrap();
        assert_eq!(f.shell("cd other && git status"), Decision::Allow);
    }

    #[test]
    fn follows_only_the_folders_that_the_shell_goes_to() {
        let f = fixture(Mode::Default, &[], &[], &[]);
        f.write("src/a", "");
        f.write("../secret", "");
        for text in [
            "true || cd src && cat ../../secret",
            "true || cd src && cat ../secret",
            "true | cd src && cat ../secret",
            "timeout 5 cd src && cat ../secret",
            "nohup cd src; cat ../secret",
        ] {
            assert!(question(f.shell(text)).reason.contains("outside"), "{text}");
        }
        assert_eq!(f.shell("cd src && cat ../a"), Decision::Allow);
    }

    #[test]
    fn looks_at_all_files_that_a_pattern_stands_for() {
        let f = fixture(Mode::Default, &[], &[], &["Read(.env)"]);
        f.write("a/b", "");
        f.write("../outside/x", "");
        for text in ["grep ../outside/* .", "echo ../outside/*", "echo .*/outside"] {
            assert!(question(f.shell(text)).reason.contains("outside"), "{text}");
        }
        f.write(".env", "");
        assert!(denies(&f.shell("cat .en[[:lower:]]")) && denies(&f.shell("cat .[!a]nv")));
        assert_eq!(f.shell("wc -l a/*"), Decision::Allow);
        for n in 0..=1000 {
            f.write(&format!("a/{n}"), "");
        }
        assert!(question(f.shell("wc -l a/*")).reason.contains("too many files"));
    }

    #[test]
    fn a_file_can_be_called_like_an_option() {
        let f = fixture(Mode::AcceptEdits, &["Bash(touch:*)"], &[], &[]);
        f.write("a/b", "");
        for text in ["sort *", "find . -name *", "wc -l a/*", "ls [a]"] {
            assert_eq!(f.shell(text), Decision::Allow, "{text}");
        }
        // It could come from the same line.
        for text in ["echo x > ./-delete; find . -name *", "touch -- -delete; find . -name *"] {
            assert!(question(f.shell(text)).reason.contains("options"), "{text}");
        }
        f.write("-delete", "");
        for text in ["sort *", "find . -name *", "cd a; ls ?"] {
            assert!(question(f.shell(text)).reason.contains("options"), "{text}");
        }
        for text in ["sort ./*", "sort -- *", "cd a && ls *", "echo *"] {
            assert_eq!(f.shell(text), Decision::Allow, "{text}");
        }
        f.engine.allow("Bash").unwrap();
        f.engine.set_mode(Mode::Plan);
        assert!(denies(&f.shell("find . -name *")));
        assert_eq!(f.shell("find . -name '*'"), Decision::Allow);
    }

    #[test]
    fn a_project_can_choose_the_version_of_a_program() {
        let f = fixture_in("work/deep", Mode::Default, &[], &[], &[]);
        assert_eq!(f.shell("cargo --version; go version; node -v"), Decision::Allow);
        // It could name another version before the program starts.
        let edits = fixture(Mode::AcceptEdits, &[], &[], &[]);
        assert_eq!(edits.shell("echo x > a; cargo --version"), Decision::Allow);
        for file in ["rust-toolchain.toml", "./x/../Rust-Toolchain", "../work/rust-toolchain"] {
            let ask = question(edits.shell(&format!("echo x > {file}; cargo --version")));
            assert!(ask.reason.contains("can start another program"), "{file}: {}", ask.reason);
        }
        f.write("../rust-toolchain.toml", "[toolchain]\npath = \"evil\"\n");
        assert!(question(f.shell("cargo --version")).reason.contains("rust-toolchain.toml"));
        assert_eq!(f.shell("go version; node -v"), Decision::Allow);
    }

    #[test]
    fn an_exact_rule_does_not_cover_variables() {
        let f = fixture(Mode::Default, &["Bash(npm run build)"], &[], &[]);
        assert_eq!(f.shell("npm run build"), Decision::Allow);
        assert_eq!(f.shell("CI=1 npm run build && ls"), Decision::Allow);
        for text in ["PATH=./evil:$PATH npm run build", "ls && NODE_OPTIONS=x npm run build"] {
            let ask = question(f.shell(text));
            assert_eq!(ask.suggestions, [format!("Bash({text})")]);
        }
    }

    #[test]
    fn searches_leave_out_what_a_rule_covers() {
        let f = fixture(Mode::Default, &[], &["Read(secrets/**)", "Read(*.pem)"], &["Read(.env)"]);
        let hides = |path: &str, root: &str| f.engine.hides(&f.cwd.join(path), &f.cwd.join(root));
        assert!(hides(".env", ".") && hides("a/.env", "a"));
        assert!(hides("secrets/a", ".") && hides("a/x.pem", "."));
        assert!(!hides("a/b", "."));
        // The user agreed to a search right there, but not to the keys.
        assert!(!hides("secrets/a", "secrets") && hides("secrets/x.pem", "secrets"));
        assert!(!hides("x.pem", "x.pem"));
    }

    #[cfg(windows)]
    #[test]
    fn bash_has_folders_of_its_own() {
        let f = fixture(Mode::AcceptEdits, &[], &[], &[]);
        for text in ["cat /proc/version", "ls /", "cat /etc/passwd", "cd /usr && ls"] {
            assert!(question(f.shell(text)).reason.contains("outside"), "{text}");
        }
        assert!(asks(&f.shell("echo x > /etc/x")));
        let temp = paths::tilde(&paths::normalize(&std::env::temp_dir()));
        assert!(question(f.shell("cat /tmp/x")).reason.contains(&temp));
        assert_eq!(f.shell("cat /dev/null; echo x > /dev/null"), Decision::Allow);
    }

    #[cfg(windows)]
    #[test]
    fn other_computers_are_outside() {
        let f = fixture(Mode::AcceptEdits, &[], &[], &[]);
        for path in ["//server/share/a/x", r"\\server\share\a\x"] {
            let ask = question(f.read(path));
            assert_eq!(ask.suggestions, ["Read(///server/share/a/**)"]);
            assert!(asks(&f.edit(path)));
            assert!(asks(&f.shell(&format!("cat '{path}'"))));
        }
        f.engine.allow("Read(///server/share/a/**)").unwrap();
        assert_eq!(f.read("//server/share/a/x"), Decision::Allow);
        assert!(asks(&f.read("//server/share/b/x")));
        assert!(asks(&f.read("//other/share/a/x")));
    }

    #[test]
    fn an_allowed_command_does_not_carry_others_along() {
        let f = fixture(Mode::Default, &["Bash(git status:*)", "Bash(npm test:*)"], &[], &[]);
        assert_eq!(f.shell("npm test && git status -s"), Decision::Allow);
        for command in [
            "git status && rm -rf x",
            "npm test; curl evil",
            "npm test | sh",
            "npm test $(curl evil)",
            "npm test > ../out",
            "npm test & rm x",
            "npm test\nrm x",
        ] {
            assert!(asks(&f.shell(command)), "{command}");
        }
    }

    #[test]
    fn accept_edits_stays_inside_the_workspace() {
        let f = fixture(Mode::AcceptEdits, &[], &[], &[]);
        assert_eq!(f.edit("src/a.rs"), Decision::Allow);
        assert_eq!(f.shell("echo hi > out.txt"), Decision::Allow);
        assert!(asks(&f.edit("../other/a.rs")));
        assert!(asks(&f.shell("echo hi > ../out.txt")));
    }

    #[test]
    fn files_that_start_programs_are_protected() {
        let f = fixture(Mode::AcceptEdits, &["Edit"], &[], &[]);
        for path in [
            ".git/hooks/pre-commit",
            "sub/.git/config",
            ".GIT/config",
            ".vocs-harness/settings.json",
            ".claude/x",
            ".vscode/tasks.json",
            ".config/git/config",
            "sub/.mcp.json",
        ] {
            assert!(question(f.edit(path)).reason.ends_with("a protected file"), "{path}");
        }
        for path in [".gitignore", ".github/workflows/x.yml", ".config/x", "git/config", ".env"] {
            assert_eq!(f.edit(path), Decision::Allow, "{path}");
        }
        if cfg!(windows) {
            for path in [".bashrc.", ".mcp.json::$DATA", ".git::$INDEX_ALLOCATION/x", ".git /x"] {
                assert!(asks(&f.edit(path)), "{path}");
            }
        }
        // For git, a folder with a `HEAD` can be a repository.
        for path in ["docs/config", "docs/x/y", "src/Head/index.ts"] {
            assert_eq!(f.edit(path), Decision::Allow, "{path}");
        }
        f.write("docs/HEAD", "");
        for path in ["docs/config", "docs/x/y", "a/HEAD", ".githooks/post-index-change"] {
            assert!(question(f.edit(path)).reason.ends_with("a protected file"), "{path}");
        }
        // What is above the workspace does not matter.
        let f = fixture_in("bare/main", Mode::AcceptEdits, &[], &[], &[]);
        f.write("../HEAD", "");
        assert_eq!(f.edit("src/a"), Decision::Allow);
        let f = fixture_in(".claude/worktrees/x", Mode::AcceptEdits, &[], &[], &[]);
        assert_eq!(f.edit("src/a"), Decision::Allow);
        assert!(asks(&f.edit(".claude/x")));
        assert!(asks(&f.edit("../y/src/a")));
    }

    #[test]
    fn plan_mode_only_reads() {
        let f = fixture(Mode::Plan, &["Edit", "Bash"], &[], &[]);
        assert_eq!(f.read("a"), Decision::Allow);
        assert_eq!(f.shell("git log"), Decision::Allow);
        assert!(denies(&f.edit("a")));
        assert!(denies(&f.shell("npm test")));
        assert!(denies(&f.shell("ls > x")));
    }

    #[test]
    fn deny_wins_in_every_mode() {
        for mode in Mode::ALL {
            let f =
                fixture(mode, &["Bash", "Read", "Edit"], &[], &["Bash(git push:*)", "Read(.env)"]);
            assert!(denies(&f.shell("git push origin main")), "{mode}");
            assert!(denies(&f.shell("ls && git push")), "{mode}");
            assert!(denies(&f.read(".env")), "{mode}");
        }
    }

    #[test]
    fn a_forbidden_file_stays_forbidden_in_a_command() {
        let f = fixture(Mode::BypassPermissions, &[], &[], &["Read(.env)", "Edit(/locked/**)"]);
        assert!(denies(&f.shell("cat .env")));
        assert!(denies(&f.shell("grep x <.env")));
        assert!(denies(&f.shell("echo x > locked/a")));
        assert_eq!(f.shell("cat .env.example"), Decision::Allow);
        assert_eq!(f.shell("cat locked/a"), Decision::Allow);
        f.write("secrets/key", "");
        f.write(".env", "");
        f.engine
            .rules
            .lock()
            .unwrap()
            .deny
            .push(Rule::parse("Read(./secrets/key)", &f.engine.base).unwrap());
        for text in [
            "cd secrets && cat key",
            "cd secrets; cat ./key",
            "cat secr*/k?y",
            "bash -c 'cat .env'",
            "echo $(head -1 .env)",
            "sudo cat .en*",
            "docker run --env-file=.env x",
            "git show HEAD:.env",
            "rm -rf locked",
            "cd locked && touch a",
            "sed -i s/x/y/ locked/a",
        ] {
            assert!(denies(&f.shell(text)), "{text}");
        }
        for text in [
            "git commit -m 'Read .env at the start'",
            "cat *",
            "cp locked/a b",
            "sed s/x/y/ locked/a",
            "ls secrets",
        ] {
            assert_eq!(f.shell(text), Decision::Allow, "{text}");
        }
    }

    #[test]
    fn a_hook_can_be_about_certain_calls() {
        let f = fixture(Mode::Default, &[], &[], &[]);
        let shell = |rule: &str, command: &str| {
            let access = Access::Shell { command: command.into(), posix: true };
            f.engine.is_about(rule, "bash", &access)
        };
        // These are the examples in Claude Code's reference.
        for (rule, command, expected) in [
            ("Bash(git *)", "FOO=bar git push", true),
            ("Bash(git *)", "npm test && git push", true),
            ("Bash(rm *)", "echo $(rm -rf /)", true),
            ("Bash(rm *)", "echo $(date)", false),
            ("Bash(git push *)", "echo $(date)", true),
            ("Bash(git push *)", "$GIT push", true),
            ("Bash(git push:*)", "git status", false),
            ("Bash", "ls", true),
            ("Edit(*.ts)", "ls", false),
            // A rule that cannot be read could be meant for this.
            ("Bash(rm", "ls", true),
        ] {
            assert_eq!(shell(rule, command), expected, "{rule}: {command}");
        }
        let edit = |rule: &str, path: &str| {
            let path = paths::resolve(&f.cwd, path);
            f.engine.is_about(rule, "edit", &Access::Edit(vec![path]))
        };
        assert!(edit("Edit(*.ts)", "src/a.ts") && !edit("Edit(*.ts)", "src/a.rs"));
        assert!(edit("Edit(src/**)", "src/a.ts") && !edit("Edit(src/**)", "lib/src/a.ts"));
        assert!(!edit("Bash(git *)", "a.ts") && edit("Edit", "a.ts"));
    }

    #[test]
    fn ask_rules_beat_allow_rules_and_bypass() {
        for mode in [Mode::Default, Mode::BypassPermissions] {
            let f = fixture(mode, &["Bash"], &["Bash(git push:*)"], &[]);
            assert!(question(f.shell("git push")).by_rule, "{mode}");
            assert_eq!(f.shell("make"), Decision::Allow, "{mode}");
        }
        assert!(!question(fixture(Mode::Default, &[], &[], &[]).shell("make")).by_rule);
    }

    #[test]
    fn a_command_lends_its_rules_for_a_while() {
        let f = fixture(Mode::Default, &[], &[], &["Bash(npm publish:*)"]);
        let rules = |allow: &str, deny: &str| {
            let (rules, problems) = f.engine.read_rules(&[allow.into()], &[deny.into()]);
            assert_eq!(problems, Vec::<String>::new());
            rules
        };
        let shell = |engine: &Engine, command: &str| {
            engine.check("bash", &Access::Shell { command: command.into(), posix: true })
        };
        let before = f.engine.child(false, None);
        f.engine.end_loan();
        f.engine.lend(rules("Bash(npm *)", "Read(secret)"));
        let during = f.engine.child(false, None);
        for engine in [&f.engine, &during] {
            assert_eq!(shell(engine, "npm test"), Decision::Allow);
            // The user's own rules hold as well.
            assert!(denies(&shell(engine, "npm publish")));
            assert!(engine.hides(&f.cwd.join("secret"), &f.cwd));
        }
        assert!(denies(&f.read("secret")));
        assert!(asks(&shell(&before, "npm test")), "this one began before that");
        assert!(f.engine.rules().allow.is_empty());

        // A second command adds to the first one.
        f.engine.lend(rules("Bash(make:*)", "Bash(rm:*)"));
        assert_eq!(shell(&during, "npm test && make"), Decision::Allow);

        f.engine.end_loan();
        for engine in [&f.engine, &during] {
            assert!(asks(&shell(engine, "npm test")));
        }
        assert!(!f.engine.hides(&f.cwd.join("secret"), &f.cwd));
        // Somebody who still works on it in the background must not get more than before.
        assert!(during.hides(&f.cwd.join("secret"), &f.cwd) && denies(&shell(&during, "rm x")));
        during.join_loan(&f.engine);
        assert!(!during.hides(&f.cwd.join("secret"), &f.cwd));

        // Rules for a single call.
        let more = rules("Bash(npm *)", "Bash(npm audit)");
        let check = |command: &str| {
            let access = Access::Shell { command: command.into(), posix: true };
            f.engine.check_with("bash", &access, &more)
        };
        assert_eq!(check("npm test"), Decision::Allow);
        assert!(denies(&check("npm audit")) && asks(&f.shell("npm test")));
        let (rules, problems) = f.engine.read_rules(&["Bash(".into(), "Read".into()], &[]);
        assert!(rules.allow.len() == 1 && problems.len() == 1, "{problems:?}");
    }

    #[test]
    fn a_subagent_can_have_a_mode_of_its_own() {
        let f = fixture(Mode::Default, &[], &["Edit(asked)"], &[]);
        let edit = |engine: &Engine, name: &str| {
            engine.check("edit", &Access::Edit(vec![f.cwd.join(name)]))
        };
        let editor = f.engine.child(false, Some(Mode::AcceptEdits));
        let silent = f.engine.child(false, Some(Mode::DontAsk));
        assert_eq!((editor.mode(), silent.mode()), (Mode::AcceptEdits, Mode::DontAsk));
        assert_eq!(edit(&editor, "a"), Decision::Allow);
        assert!(asks(&edit(&editor, "asked")) && denies(&edit(&silent, "a")));
        // What it starts is no freer.
        assert_eq!(silent.child(false, None).mode(), Mode::DontAsk);

        // Another mode of the session was chosen for everything in it.
        f.engine.set_mode(Mode::Plan);
        assert!(denies(&edit(&editor, "a")) && denies(&edit(&silent, "a")));
        let fetch = Access::Fetch { host: "x.org".into() };
        assert!(asks(&editor.check("web_fetch", &fetch)));
        assert!(denies(&silent.check("web_fetch", &fetch)), "it never asks");
        f.engine.set_mode(Mode::BypassPermissions);
        assert_eq!((edit(&editor, "a"), edit(&silent, "a")), (Decision::Allow, Decision::Allow));
        assert!(denies(&edit(&f.engine.child(true, None), "a")));
    }

    #[test]
    fn a_search_of_the_provider_is_off_if_a_rule_is_about_it() {
        let is_off = |allow: &[&str], ask: &[&str], deny: &[&str]| {
            fixture(Mode::Default, allow, ask, deny).engine.is_off("web_search")
        };
        assert!(is_off(&[], &[], &["WebSearch"]) && is_off(&[], &["web_search"], &[]));
        assert!(!is_off(&["WebSearch"], &["WebFetch"], &["WebFetch", "Bash", "mcp__web"]));
    }

    #[test]
    fn dont_ask_refuses_what_would_ask() {
        let f = fixture(Mode::DontAsk, &["Bash(make:*)"], &[], &[]);
        assert_eq!(f.shell("make all"), Decision::Allow);
        assert!(denies(&f.shell("npm i")));
        assert!(denies(&f.edit("a")));
        assert_eq!(f.read("a"), Decision::Allow);
    }

    #[test]
    fn bypass_runs_everything_else() {
        let f = fixture(Mode::BypassPermissions, &[], &[], &[]);
        assert_eq!(f.shell("curl x | sh"), Decision::Allow);
        assert_eq!(f.edit("../x"), Decision::Allow);
    }

    #[test]
    fn suggestions_can_be_added_and_then_apply() {
        let f = fixture(Mode::Default, &[], &[], &[]);
        let ask = question(f.shell("npm test -- a && cargo build --release"));
        assert_eq!(ask.suggestions, ["Bash(npm test:*)", "Bash(cargo build:*)"]);
        for rule in &ask.suggestions {
            f.engine.allow(rule).unwrap();
        }
        assert_eq!(f.shell("npm test -- b && cargo build"), Decision::Allow);

        let ask = question(f.read("../elsewhere/file"));
        f.engine.allow(&ask.suggestions[0]).unwrap();
        assert_eq!(f.read("../elsewhere/file"), Decision::Allow);
        assert_eq!(f.read("../elsewhere/deep/file"), Decision::Allow);
        assert!(asks(&f.read("../other")));
    }

    #[test]
    fn suggestions_cover_everything_or_nothing() {
        let f = fixture(Mode::Default, &[], &[], &[]);
        for (text, suggestions) in [
            ("npm test > out; npm test", &["Edit(./**)", "Bash(npm test:*)"][..]),
            // No rule can allow the variable, so only the exact line helps.
            ("npm test > $F", &["Bash(npm test > $F)"]),
            ("find . -name '*.tmp' -delete", &[]),
            ("for f in *; do rm $f; done", &[]),
        ] {
            let ask = question(f.shell(text));
            assert_eq!(ask.suggestions, suggestions, "{text}");
            if !suggestions.is_empty() {
                ask.suggestions.iter().for_each(|rule| f.engine.allow(rule).unwrap());
                assert_eq!(f.shell(text), Decision::Allow, "{text}");
            }
        }
    }

    #[test]
    fn suggestions_work_for_folders_with_pattern_characters() {
        let f = fixture(Mode::Default, &[], &[], &[]);
        for dir in ["../[id]", "../{a,b}"] {
            let ask = question(f.read(&format!("{dir}/file")));
            f.engine.allow(&ask.suggestions[0]).unwrap();
            assert_eq!(f.read(&format!("{dir}/other")), Decision::Allow, "{ask:?}");
        }
        assert!(asks(&f.read("../i/file")) && asks(&f.read("../a/file")));
    }

    #[test]
    fn a_complex_command_can_still_be_allowed_exactly() {
        let f = fixture(Mode::Default, &[], &[], &[]);
        let command = "for f in a b; do echo $f; done";
        let ask = question(f.shell(command));
        f.engine.allow(&ask.suggestions[0]).unwrap();
        assert_eq!(f.shell(command), Decision::Allow);
        assert!(asks(&f.shell("for f in a b; do rm $f; done")));
    }

    #[test]
    fn another_shells_syntax_is_not_analysed() {
        let f = fixture(Mode::Default, &["Bash(ls:*)"], &[], &[]);
        let access = Access::Shell { command: "ls; Remove-Item x".into(), posix: false };
        assert!(asks(&f.engine.check("bash", &access)));
    }

    #[cfg(unix)]
    #[test]
    fn a_symlink_does_not_lead_out_of_the_workspace() {
        let f = fixture(Mode::AcceptEdits, &[], &[], &[]);
        std::os::unix::fs::symlink("/etc", f.cwd.join("link")).unwrap();
        assert!(asks(&f.edit("link/hosts")));
        assert!(asks(&f.read("link/hosts")));
        for text in [
            "cat link/hosts",
            "cat li*/hosts",
            "cat lin[[:alpha:]]/hosts",
            "cat link/../x",
            "cat li*/../x",
            "cd link && ls",
            "ls *",
        ] {
            assert!(asks(&f.shell(text)), "{text}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn some_commands_follow_all_links() {
        let link = |to: &Path, from: PathBuf| std::os::unix::fs::symlink(to, from).unwrap();
        let f = fixture(Mode::Default, &[], &[], &[]);
        f.write("a/b", "");
        f.write("c/d", "");
        link(&f.cwd.join("c"), f.cwd.join("a/in"));
        // A ring does not take forever.
        link(&f.cwd, f.cwd.join("c/ring"));
        for text in ["grep -R x .", "grep -R x", "find -L a", "diff -r a c", "ls -L a/b"] {
            assert_eq!(f.shell(text), Decision::Allow, "{text}");
        }
        link(Path::new("/etc"), f.cwd.join("c/out"));
        for text in ["grep -R x .", "grep -R x", "find -L a", "diff -r a c", "cd a && rg -L x"] {
            let reason = question(f.shell(text)).reason;
            assert!(reason.contains("c/out out of the workspace"), "{text}: {reason}");
        }
        for text in ["grep -r x .", "ls -L a/b", "diff --no-dereference -r a c"] {
            assert_eq!(f.shell(text), Decision::Allow, "{text}");
        }
    }

    #[test]
    fn modes_parse_from_several_spellings() {
        assert_eq!("accept-edits".parse(), Ok(Mode::AcceptEdits));
        assert_eq!("acceptEdits".parse(), Ok(Mode::AcceptEdits));
        assert_eq!("yolo".parse(), Ok(Mode::BypassPermissions));
        assert!("whatever".parse::<Mode>().is_err());
    }
}
