//! Decides whether a tool call may run, must ask, or is refused.
//!
//! This is a policy layer, not a sandbox: a command that is allowed to run can do whatever the user
//! can.

pub mod rules;
pub mod shell;

use std::{
    fmt,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};

use serde::{Deserialize, Serialize};

use self::{
    rules::{Base, Rule},
    shell::Script,
};
use crate::{paths, util::lock};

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
            Self::Shell { command, posix } => {
                let script = Script::parse(command);
                *posix
                    && !script.opaque
                    && script
                        .commands
                        .iter()
                        .all(|c| c.writes.is_empty() && c.read_only_paths().is_some())
            }
            Self::Edit(_) | Self::Agent { .. } => false,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum Decision {
    Allow,
    /// Refused, with the reason for the model.
    Deny(String),
    Ask(Ask),
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Ask {
    /// Why the call needs approval, as the end of a sentence: "This runs a command".
    pub reason: String,
    /// Rules that would allow this call and similar ones from now on.
    pub suggestions: Vec<String>,
}

#[derive(Debug, Default, Clone)]
pub struct RuleSet {
    pub allow: Vec<Rule>,
    pub ask: Vec<Rule>,
    pub deny: Vec<Rule>,
}

#[derive(Debug)]
pub struct Engine {
    base: Base,
    /// Folders that the agent works in. Real paths, so that a symlink cannot lead out.
    workspace: Vec<PathBuf>,
    /// Folders that can always be read, such as skills and tool logs.
    readable: Arc<Mutex<Vec<PathBuf>>>,
    rules: Arc<Mutex<RuleSet>>,
    mode: Arc<Mutex<Mode>>,
    /// Nothing may be changed, whatever the mode and the rules say.
    read_only: bool,
}

/// Files that change what the harness or the shell may do. Editing them always asks.
const PROTECTED: &[&str] = &[
    ".git",
    ".vocs-harness",
    ".claude",
    ".mcp.json",
    ".bashrc",
    ".bash_profile",
    ".profile",
    ".zshrc",
    ".zprofile",
    ".gitconfig",
    ".ssh",
];

impl Engine {
    pub fn new(base: Base, extra_dirs: &[PathBuf], rules: RuleSet, mode: Mode) -> Self {
        let workspace =
            std::iter::once(&base.cwd).chain(extra_dirs).map(|dir| paths::real_path(dir)).collect();
        Self {
            base,
            workspace,
            readable: Arc::default(),
            rules: Arc::new(Mutex::new(rules)),
            mode: Arc::new(Mutex::new(mode)),
            read_only: false,
        }
    }

    /// An engine for a subagent. It shares the rules and the mode, so what the user changes while
    /// it runs applies to it as well.
    pub fn child(&self, read_only: bool) -> Self {
        Self {
            base: self.base.clone(),
            workspace: self.workspace.clone(),
            readable: self.readable.clone(),
            rules: self.rules.clone(),
            mode: self.mode.clone(),
            read_only: self.read_only || read_only,
        }
    }

    pub fn mode(&self) -> Mode {
        *lock(&self.mode)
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

    /// The rules as they are now.
    pub fn rules(&self) -> RuleSet {
        lock(&self.rules).clone()
    }

    pub fn in_workspace(&self, path: &Path) -> bool {
        let path = paths::real_path(path);
        self.workspace.iter().any(|root| paths::is_inside(&path, root))
    }

    /// Whether a deny rule keeps the file from being read.
    pub fn forbids_reading(&self, path: &Path) -> bool {
        lock(&self.rules).deny.iter().any(|rule| rule.matches_path("read", path))
    }

    /// Checks a call. `tool` is the canonical tool name, or `mcp__server__tool`.
    pub fn check(&self, tool: &str, access: &Access) -> Decision {
        let mode = self.mode();
        let rules = lock(&self.rules).clone();
        if let Some(rule) = rules.deny.iter().find(|rule| self.forbids(rule, tool, access)) {
            return Decision::Deny(format!(
                "Blocked by the user's permission rule {}. Do not try to get around it; find another way or tell the user what you need.",
                rule.text
            ));
        }
        if self.read_only && !self.fits_plan(access) {
            return Decision::Deny(
                "This agent may only look and not change anything. Say in your answer what should be done instead.".into(),
            );
        }
        if mode == Mode::Plan && !self.fits_plan(access) {
            return Decision::Deny(
                "Plan mode is on, so nothing may be changed yet. Finish the plan and present it."
                    .into(),
            );
        }
        let decision =
            if let Some(rule) = rules.ask.iter().find(|rule| self.forbids(rule, tool, access)) {
                Decision::Ask(Ask {
                    reason: format!("matches the ask rule {}", rule.text),
                    suggestions: Vec::new(),
                })
            } else if mode == Mode::BypassPermissions {
                Decision::Allow
            } else {
                self.judge(tool, access, &rules.allow, mode)
            };
        match decision {
            Decision::Ask(ask) if mode == Mode::DontAsk => Decision::Deny(format!(
                "Not allowed: this {}, and this session does not ask for approval.",
                ask.reason
            )),
            decision => decision,
        }
    }

    fn fits_plan(&self, access: &Access) -> bool {
        // Subagents inherit plan mode, so starting one is safe.
        matches!(access, Access::Agent { .. }) || access.is_read_only()
    }

    fn judge(&self, tool: &str, access: &Access, allow: &[Rule], mode: Mode) -> Decision {
        match access {
            Access::None | Access::Agent { .. } => Decision::Allow,
            Access::Read(paths) => self.judge_read(tool, paths, allow),
            Access::Edit(paths) => self.judge_edit(tool, paths, allow, mode),
            Access::Shell { command, posix } => self.judge_shell(command, *posix, allow, mode),
            Access::Fetch { host } => {
                if allow.iter().any(|rule| rule.matches_domain(tool, host)) {
                    return Decision::Allow;
                }
                Decision::Ask(Ask {
                    reason: format!("fetches from {host}"),
                    suggestions: vec![format!("WebFetch(domain:{host})")],
                })
            }
            Access::External { read_only, trusted } => {
                if (*read_only && *trusted) || allow.iter().any(|rule| rule.matches_tool(tool)) {
                    return Decision::Allow;
                }
                let suggestions = vec![tool.to_owned()];
                Decision::Ask(Ask { reason: format!("uses {tool}"), suggestions })
            }
        }
    }

    fn can_read(&self, tool: &str, path: &Path, allow: &[Rule]) -> bool {
        let real = paths::real_path(path);
        self.workspace
            .iter()
            .chain(lock(&self.readable).iter())
            .any(|root| paths::is_inside(&real, root))
            || allow.iter().any(|rule| rule.matches_path(tool, &real))
    }

    fn judge_read(&self, tool: &str, targets: &[PathBuf], allow: &[Rule]) -> Decision {
        let outside = targets.iter().find(|path| !self.can_read(tool, path, allow));
        match outside {
            None => Decision::Allow,
            Some(path) => {
                let dir =
                    if path.is_dir() { path.as_path() } else { path.parent().unwrap_or(path) };
                Decision::Ask(Ask {
                    reason: format!("reads {}, which is outside the workspace", paths::tilde(path)),
                    suggestions: vec![format!("Read({}/**)", absolute_pattern(dir))],
                })
            }
        }
    }

    fn judge_edit(&self, tool: &str, targets: &[PathBuf], allow: &[Rule], mode: Mode) -> Decision {
        let mut ask = Ask { reason: String::new(), suggestions: Vec::new() };
        for path in targets {
            let real = paths::real_path(path);
            if is_protected(&real) {
                ask.reason = format!("changes {}, a protected file", paths::tilde(path));
                ask.suggestions.clear();
                return Decision::Ask(ask);
            }
            if allow.iter().any(|rule| rule.matches_path(tool, &real)) {
                continue;
            }
            let inside = self.workspace.iter().any(|root| paths::is_inside(&real, root));
            if inside && mode == Mode::AcceptEdits {
                continue;
            }
            if inside {
                ask.reason = format!("changes {}", paths::display(path, &self.base.cwd));
                ask.suggestions = vec!["Edit(./**)".into()];
            } else {
                let dir = path.parent().unwrap_or(path);
                ask.reason =
                    format!("changes {}, which is outside the workspace", paths::tilde(path));
                ask.suggestions = vec![format!("Edit({}/**)", absolute_pattern(dir))];
            }
        }
        if ask.reason.is_empty() { Decision::Allow } else { Decision::Ask(ask) }
    }

    fn judge_shell(&self, text: &str, posix: bool, allow: &[Rule], mode: Mode) -> Decision {
        if allow.iter().any(|rule| rule.allows_exactly(text)) {
            return Decision::Allow;
        }
        let script = if posix { Script::parse(text) } else { Script::unknown(text) };
        let whole = format!("Bash({})", text.trim());
        if script.opaque {
            return Decision::Ask(Ask {
                reason: "runs a command that is too complex to check".into(),
                suggestions: vec![whole],
            });
        }
        let mut suggestions: Vec<String> = Vec::new();
        let mut reason = None;
        for command in &script.commands {
            let writes: Vec<PathBuf> =
                command.writes.iter().map(|path| paths::resolve(&self.base.cwd, path)).collect();
            // A variable in a redirection could point anywhere.
            let unclear = command.writes.iter().any(|path| path.contains('$'));
            if unclear {
                reason.get_or_insert("writes to a file whose name is not known yet".to_owned());
            } else if let Decision::Ask(ask) = self.judge_edit("write", &writes, allow, mode) {
                reason.get_or_insert(ask.reason);
                suggestions.extend(ask.suggestions);
            }
            if command.words.is_empty() || allow.iter().any(|rule| rule.allows_command(command)) {
                continue;
            }
            match command.read_only_paths() {
                Some(named) => {
                    let outside = named.iter().find(|path| {
                        path.contains('$')
                            || !self.can_read("read", &paths::resolve(&self.base.cwd, path), allow)
                    });
                    if let Some(path) = outside {
                        reason
                            .get_or_insert(format!("reads {path}, which is outside the workspace"));
                        suggestions.push(format!("Bash({})", command.line()));
                    }
                }
                None => {
                    reason.get_or_insert("runs a command".to_owned());
                    suggestions.push(format!("Bash({})", shell::suggest_rule(command)));
                }
            }
        }
        match reason {
            None => Decision::Allow,
            Some(reason) => {
                suggestions.dedup();
                Decision::Ask(Ask { reason, suggestions })
            }
        }
    }

    /// Whether a deny or ask rule applies to the call.
    fn forbids(&self, rule: &Rule, tool: &str, access: &Access) -> bool {
        match access {
            Access::Read(targets) | Access::Edit(targets) => {
                rule.matches_tool(tool)
                    || targets.iter().any(|path| {
                        rule.matches_path(tool, path)
                            || rule.matches_path(tool, &paths::real_path(path))
                    })
            }
            Access::Shell { command, .. } => {
                rule.matches_tool(tool)
                    || rule.forbids_script(command)
                    || self.names_forbidden_file(rule, command)
            }
            Access::Fetch { host } => rule.matches_domain(tool, host),
            Access::Agent { kind } => rule.matches_name(tool, kind),
            Access::None | Access::External { .. } => rule.matches_tool(tool),
        }
    }

    /// Applies `Read` and `Edit` rules to the files that a command line names. This is a best
    /// effort: a program can open files that are not on its command line.
    fn names_forbidden_file(&self, rule: &Rule, command: &str) -> bool {
        // A plain `Read` or `Edit` rule is about the tools, not about every command.
        if rule.matches_tool("read") || rule.matches_tool("edit") {
            return false;
        }
        let named = |words: &[String], tool: &str| {
            words.iter().any(|word| rule.matches_path(tool, &paths::resolve(&self.base.cwd, word)))
        };
        Script::parse(command).commands.iter().any(|command| {
            named(command.words.get(1..).unwrap_or_default(), "read")
                || named(&command.reads, "read")
                || named(&command.writes, "edit")
        })
    }
}

fn is_protected(path: &Path) -> bool {
    path.components().any(|part| {
        let name = part.as_os_str().to_string_lossy();
        PROTECTED.iter().any(|protected| name.eq_ignore_ascii_case(protected))
    })
}

/// A path as an absolute pattern in rule syntax. Rules are matched against real paths, so the
/// pattern has to name the real one too.
fn absolute_pattern(path: &Path) -> String {
    let text = rules::escape(&paths::real_path(path).to_string_lossy().replace('\\', "/"));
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
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path().join("work");
        std::fs::create_dir(&cwd).unwrap();
        let cwd = paths::real_path(&cwd);
        let base = Base { cwd: cwd.clone(), root: cwd.clone() };
        let parse = |rules: &[&str]| rules.iter().map(|r| Rule::parse(r, &base).unwrap()).collect();
        let rules = RuleSet { allow: parse(allow), ask: parse(ask), deny: parse(deny) };
        Fixture { _dir: dir, engine: Engine::new(base, &[], rules, mode), cwd }
    }

    impl Fixture {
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
        matches!(decision, Decision::Deny(_))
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
        assert!(asks(&f.shell("ls > out.txt")));
        assert!(asks(&f.engine.check("web_fetch", &Access::Fetch { host: "x.org".into() })));
        assert_eq!(f.engine.check("ask_user", &Access::None), Decision::Allow);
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
        for protected in [".git/hooks/pre-commit", ".vocs-harness/settings.json", ".claude/x"] {
            assert!(asks(&f.edit(protected)), "{protected}");
        }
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
    }

    #[test]
    fn ask_rules_beat_allow_rules_and_bypass() {
        for mode in [Mode::Default, Mode::BypassPermissions] {
            let f = fixture(mode, &["Bash"], &["Bash(git push:*)"], &[]);
            assert!(asks(&f.shell("git push")), "{mode}");
            assert_eq!(f.shell("make"), Decision::Allow, "{mode}");
        }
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
        let Decision::Ask(ask) = f.shell("npm test -- a && cargo build --release") else {
            panic!("should ask");
        };
        assert_eq!(ask.suggestions, ["Bash(npm test:*)", "Bash(cargo build:*)"]);
        for rule in &ask.suggestions {
            f.engine.allow(rule).unwrap();
        }
        assert_eq!(f.shell("npm test -- b && cargo build"), Decision::Allow);

        let Decision::Ask(ask) = f.read("../elsewhere/file") else {
            panic!("should ask");
        };
        f.engine.allow(&ask.suggestions[0]).unwrap();
        assert_eq!(f.read("../elsewhere/file"), Decision::Allow);
        assert_eq!(f.read("../elsewhere/deep/file"), Decision::Allow);
        assert!(asks(&f.read("../other")));
    }

    #[test]
    fn suggestions_work_for_folders_with_pattern_characters() {
        let f = fixture(Mode::Default, &[], &[], &[]);
        for dir in ["../[id]", "../{a,b}"] {
            let Decision::Ask(ask) = f.read(&format!("{dir}/file")) else {
                panic!("should ask");
            };
            f.engine.allow(&ask.suggestions[0]).unwrap();
            assert_eq!(f.read(&format!("{dir}/other")), Decision::Allow, "{ask:?}");
        }
        assert!(asks(&f.read("../i/file")) && asks(&f.read("../a/file")));
    }

    #[test]
    fn a_complex_command_can_still_be_allowed_exactly() {
        let f = fixture(Mode::Default, &[], &[], &[]);
        let command = "for f in a b; do echo $f; done";
        let Decision::Ask(ask) = f.shell(command) else {
            panic!("should ask");
        };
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
    }

    #[test]
    fn modes_parse_from_several_spellings() {
        assert_eq!("accept-edits".parse(), Ok(Mode::AcceptEdits));
        assert_eq!("acceptEdits".parse(), Ok(Mode::AcceptEdits));
        assert_eq!("yolo".parse(), Ok(Mode::BypassPermissions));
        assert!("whatever".parse::<Mode>().is_err());
    }
}
