//! Permission rules in Claude Code's syntax: `Bash(npm test:*)`, `Read(./.env)`,
//! `WebFetch(domain:example.com)`, `mcp__server__tool`.

use std::path::{Path, PathBuf};

use globset::{GlobBuilder, GlobSet, GlobSetBuilder};

use super::{
    disguise::Suspect,
    shell::{Command, Script, Word},
};
use crate::paths;

/// The built-in types of subagents, and what they are called in Claude Code.
const AGENTS: &[(&str, &str)] = &[("general", "general-purpose"), ("explore", "Explore")];

/// The name that a type of subagents has here.
pub fn canonical_agent(name: &str) -> &str {
    AGENTS.iter().find(|(_, theirs)| *theirs == name).map_or(name, |(ours, _)| ours)
}

/// The name that it has in Claude Code.
pub fn claude_agent(name: &str) -> &str {
    AGENTS.iter().find(|(ours, _)| *ours == name).map_or(name, |(_, theirs)| theirs)
}

/// Maps the tool names of Claude Code and pi to the names used here.
pub fn canonical_tool(name: &str) -> String {
    match name.to_ascii_lowercase().as_str() {
        "multiedit" | "notebookedit" => "edit".into(),
        "ls" | "find" => "glob".into(),
        "webfetch" => "web_fetch".into(),
        "websearch" => "web_search".into(),
        "task" => "agent".into(),
        "askuserquestion" => "ask_user".into(),
        "exitplanmode" => "exit_plan".into(),
        // MCP names are case-sensitive.
        _ if name.starts_with("mcp__") => name.to_owned(),
        lower => lower.to_owned(),
    }
}

/// The name that Claude Code uses for a tool, for hook scripts written for it.
pub fn claude_tool(name: &str) -> &str {
    match name {
        "read" => "Read",
        "write" => "Write",
        "edit" => "Edit",
        "bash" => "Bash",
        "grep" => "Grep",
        "glob" => "Glob",
        "web_fetch" => "WebFetch",
        "web_search" => "WebSearch",
        "agent" => "Agent",
        "ask_user" => "AskUserQuestion",
        "exit_plan" => "ExitPlanMode",
        other => other,
    }
}

#[derive(Debug, Clone)]
pub struct Rule {
    /// The rule as written.
    pub text: String,
    tool: String,
    spec: Option<String>,
    /// For a pattern with quotes, as in `Bash("my tool.sh" *)`: the program, and the pattern
    /// without the quotes.
    plain: Option<(String, String)>,
    paths: Option<GlobSet>,
}

/// Where relative patterns in a rule start.
#[derive(Debug, Clone)]
pub struct Base {
    /// The folder that the agent works in.
    pub cwd: PathBuf,
    /// The folder that a pattern with one leading `/` starts from.
    pub root: PathBuf,
}

impl Rule {
    pub fn parse(text: &str, base: &Base) -> Result<Self, String> {
        let text = text.trim();
        let (tool, spec) = match text.split_once('(') {
            Some((tool, rest)) => {
                let spec = rest
                    .strip_suffix(')')
                    .ok_or_else(|| format!("rule \"{text}\" has no closing parenthesis"))?;
                (tool, Some(spec.trim()).filter(|spec| !matches!(*spec, "" | "*")))
            }
            None => (text, None),
        };
        let valid = |c: char| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '*' | '.' | ':');
        if tool.is_empty() || !tool.chars().all(valid) {
            return Err(format!("rule \"{text}\" does not start with a tool name"));
        }
        let tool = canonical_tool(tool);
        let paths = match spec {
            Some(spec) if is_file_tool(&tool) => Some(path_globs(spec, base, true)?),
            // A repository can have others in it.
            Some(spec) if tool == "git" => Some(path_globs(spec, base, false)?),
            _ => None,
        };
        let plain = spec.filter(|_| tool == "bash").and_then(without_quotes);
        Ok(Self { text: text.to_owned(), tool, spec: spec.map(str::to_owned), plain, paths })
    }

    /// Whether the rule is about this tool. `Read` covers all tools that read files, and `Edit`
    /// all tools that change them.
    pub fn covers(&self, tool: &str) -> bool {
        match (self.tool.as_str(), tool) {
            ("read", "read" | "grep" | "glob") | ("edit" | "write", "edit" | "write") => true,
            (rule, tool) if rule.starts_with("mcp__") => covers_name(rule, tool),
            (rule, tool) => wildcard(rule, tool),
        }
    }

    /// Whether the rule matches a tool by name alone.
    pub fn matches_tool(&self, tool: &str) -> bool {
        self.spec.is_none() && self.covers(tool)
    }

    /// Whether the rule is about certain files. One without a pattern is about the tools for files,
    /// not about every command.
    pub fn is_about_files(&self) -> bool {
        self.paths.is_some()
    }

    pub fn matches_path(&self, tool: &str, path: &Path) -> bool {
        self.covers(tool)
            && match &self.paths {
                Some(globs) => globs.is_match(slashes(path)),
                None => self.spec.is_none(),
            }
    }

    pub fn matches_domain(&self, tool: &str, host: &str) -> bool {
        self.covers(tool)
            && match self.spec.as_deref() {
                None => true,
                Some(spec) => {
                    let domain = spec.strip_prefix("domain:").unwrap_or(spec);
                    wildcard(&domain.to_ascii_lowercase(), &host.to_ascii_lowercase())
                }
            }
    }

    /// Whether the rule is about a type of subagents, as in `Agent(explore)`. Both of its names
    /// count.
    pub fn matches_agent(&self, tool: &str, kind: &str) -> bool {
        let names = [canonical_agent(kind), claude_agent(kind)];
        let fits = |spec: &str| names.iter().any(|name| wildcard(spec, name));
        self.covers(tool) && self.spec.as_deref().is_none_or(fits)
    }

    /// Whether the rule allows this command. Strict: anything unusual does not match.
    pub fn allows_command(&self, command: &Command) -> bool {
        if self.tool != "bash" {
            return false;
        }
        let Some(spec) = self.spec.as_deref() else {
            return true;
        };
        let fits = |command: &Command| {
            let line = command.line();
            matches_line(spec, &line)
                || self.plain.as_ref().is_some_and(|(program, plain)| {
                    // Without the quotes, `my` with the argument `tool.sh` looks the same.
                    command.words.first().is_some_and(|word| **word == **program)
                        && matches_line(plain, &line)
                })
        };
        command.env_is_safe() && (fits(command) || fits(&command.unwrapped()))
    }

    /// Whether the rule forbids something in this command line. Broad: it is enough that a part of it
    /// could be what the rule is about.
    pub fn forbids(&self, text: &str, suspects: &[Suspect]) -> bool {
        self.tool == "bash"
            && self.spec.as_deref().is_none_or(|spec| {
                matches_line(spec, text.trim())
                    || suspects.iter().any(|suspect| suspect.could_be(spec))
            })
    }

    /// Whether the rule could be about a command line that shows its commands only when it runs.
    /// A rule for a program with certain arguments could, because the arguments can be anywhere.
    pub fn could_mean(&self, text: &str) -> bool {
        let is_specific = self.spec.as_deref().is_some_and(|spec| {
            let spec = spec.strip_suffix('*').unwrap_or(spec);
            spec.trim_end_matches([':', ' ']).contains(' ')
        });
        let script = Script::parse(text);
        let is_open = |command: &Command| command.words.iter().any(|word: &Word| word.open);
        self.tool == "bash" && is_specific && (script.opaque || script.commands.iter().any(is_open))
    }

    /// Whether the rule allows a command line that is exactly what it says.
    pub fn allows_exactly(&self, text: &str) -> bool {
        self.tool == "bash" && self.spec.as_deref().is_none_or(|spec| spec == text.trim())
    }

    /// Whether the rule lets git do what the settings of the repository in `top` say.
    pub fn trusts_repository(&self, top: &Path) -> bool {
        self.tool == "git" && self.paths.as_ref().is_some_and(|globs| globs.is_match(slashes(top)))
    }
}

/// Splits `Bash(git log:*),Edit` at commas and spaces that are not inside parentheses.
pub fn split_rules(text: &str) -> Vec<String> {
    let mut rules = vec![String::new()];
    let mut depth = 0;
    for c in text.chars() {
        match c {
            '(' => depth += 1,
            ')' => depth -= 1,
            c if depth <= 0 && (c == ',' || c.is_whitespace()) => {
                rules.push(String::new());
                continue;
            }
            _ => {}
        }
        rules.last_mut().expect("starts with one").push(c);
    }
    rules.retain(|rule| !rule.is_empty());
    rules
}

/// Whether a name like `mcp__server` or `mcp__server__get_*` covers an MCP tool.
pub fn covers_name(rule: &str, tool: &str) -> bool {
    wildcard(rule, tool) || tool.strip_prefix(rule).is_some_and(|rest| rest.starts_with("__"))
}

/// The program in a pattern, and the pattern as [`Command::line`] would write it. `None` if it has
/// no quotes, or if they mean more than that a word has spaces.
fn without_quotes(spec: &str) -> Option<(String, String)> {
    let mut quote = None;
    let mut has_quotes = false;
    for c in spec.chars() {
        match quote {
            Some(end) if c == end => quote = None,
            // It stands for itself here, and would stand for anything without the quotes.
            Some(_) if c == '*' => return None,
            None if matches!(c, '"' | '\'') => (quote, has_quotes) = (Some(c), true),
            _ => {}
        }
    }
    let script = Script::parse(spec);
    let [command] = script.commands.as_slice() else { return None };
    let is_simple = command.env.is_empty() && command.writes.is_empty() && command.reads.is_empty();
    let program = command.words.first()?;
    let program = program.strip_suffix(":*").unwrap_or(program).to_owned();
    (has_quotes && !script.opaque && is_simple).then(|| (program, command.line()))
}

fn is_file_tool(tool: &str) -> bool {
    matches!(tool, "read" | "grep" | "glob" | "edit" | "write")
}

/// `npm test:*` and `npm test *` match the command with or without arguments.
pub(super) fn matches_line(spec: &str, line: &str) -> bool {
    if let Some(prefix) = spec.strip_suffix(":*").or_else(|| spec.strip_suffix(" *"))
        && !prefix.contains('*')
    {
        return line
            .strip_prefix(prefix)
            .is_some_and(|rest| rest.is_empty() || rest.starts_with(' '));
    }
    wildcard(spec, line)
}

/// Matches `*` against any text. Everything else is literal.
fn wildcard(pattern: &str, text: &str) -> bool {
    let mut parts = pattern.split('*');
    let first = parts.next().unwrap_or("");
    let Some(mut rest) = text.strip_prefix(first) else {
        return false;
    };
    let mut parts: Vec<&str> = parts.collect();
    let Some(last) = parts.pop() else {
        return rest.is_empty();
    };
    for part in parts {
        match rest.find(part) {
            Some(at) => rest = &rest[at + part.len()..],
            None => return false,
        }
    }
    rest.ends_with(last)
}

pub fn slashes(path: &Path) -> String {
    path.to_string_lossy().replace('\\', "/")
}

/// Builds the globs for a path pattern, following Claude Code's rules:
/// `//x` is absolute, `~/x` is in the home folder, `/x` starts at the settings' project, and
/// anything else starts at the working folder. A name without a slash matches at any depth.
/// `is_deep` is whether what is inside a folder counts as well.
pub fn path_globs(spec: &str, base: &Base, is_deep: bool) -> Result<GlobSet, String> {
    let spec = spec.replace('\\', "/");
    let (root, pattern) = if let Some(rest) = spec.strip_prefix("//") {
        let absolute = paths::resolve(Path::new("/"), &format!("/{}", literal_prefix(rest)));
        (slashes(&absolute), rest[literal_prefix(rest).len()..].to_owned())
    } else if let Some(rest) = spec.strip_prefix("~/") {
        (slashes(&paths::user_home()), rest.to_owned())
    } else if spec.as_bytes().get(1) == Some(&b':') {
        (String::new(), spec.clone())
    } else if let Some(rest) = spec.strip_prefix('/') {
        (slashes(&base.root), rest.to_owned())
    } else {
        let rest = spec.strip_prefix("./").unwrap_or(&spec);
        let anywhere = !spec.starts_with("./") && !rest.trim_end_matches('/').contains('/');
        let rest = if anywhere { format!("**/{rest}") } else { rest.to_owned() };
        (slashes(&base.cwd), rest)
    };
    let pattern = pattern.trim_matches('/');
    let root = root.trim_end_matches('/');
    let full = match (root.is_empty(), pattern.is_empty()) {
        (true, _) => pattern.to_owned(),
        (_, true) => escape(root),
        _ => format!("{}/{pattern}", escape(root)),
    };
    let mut globs = GlobSetBuilder::new();
    // A rule for a folder covers what is inside it, and one for all of that covers the folder.
    let folder = full.strip_suffix("/**").or_else(|| full.strip_suffix("/*")).unwrap_or(&full);
    let deep = [folder, &format!("{full}/**")];
    for glob in std::iter::once(&*full).chain(deep.into_iter().filter(|_| is_deep)) {
        let glob = GlobBuilder::new(glob)
            .literal_separator(true)
            .case_insensitive(cfg!(windows))
            .backslash_escape(true)
            .build()
            .map_err(|error| format!("bad path pattern \"{spec}\": {error}"))?;
        globs.add(glob);
    }
    globs.build().map_err(|error| error.to_string())
}

/// Makes every character of a path literal in a pattern.
pub fn escape(path: &str) -> String {
    let mut out = String::with_capacity(path.len());
    for c in path.chars() {
        if matches!(c, '*' | '?' | '[' | ']' | '{' | '}') {
            out.extend(['[', c, ']']);
        } else {
            out.push(c);
        }
    }
    out
}

/// The part of a pattern before the first folder with a wildcard.
fn literal_prefix(pattern: &str) -> &str {
    match pattern.find(['*', '?', '[', '{']) {
        Some(at) => &pattern[..pattern[..at].rfind('/').map_or(0, |slash| slash + 1)],
        None => pattern,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn base() -> Base {
        let root = if cfg!(windows) { r"C:\work\app" } else { "/work/app" };
        Base { cwd: Path::new(root).join("sub"), root: root.into() }
    }

    fn rule(text: &str) -> Rule {
        Rule::parse(text, &base()).unwrap()
    }

    fn allows(rule_text: &str, command: &str) -> bool {
        rule(rule_text).allows_command(&Script::parse(command).commands[0])
    }

    #[test]
    fn matches_commands_by_prefix_on_word_boundaries() {
        assert!(allows("Bash(npm test:*)", "npm test"));
        assert!(allows("Bash(npm test:*)", "npm test -- -w"));
        assert!(allows("Bash(npm test *)", "npm test a"));
        assert!(!allows("Bash(npm test:*)", "npm testing"));
        assert!(allows("Bash(git status)", "git status"));
        assert!(!allows("Bash(git status)", "git status -s"));
        assert!(allows("Bash(git * main)", "git push origin main"));
        assert!(!allows("Bash(git * main)", "git push origin main2"));
        assert!(allows("Bash", "anything at all"));
        assert!(allows("bash(ls:*)", "timeout 5 ls x"));
        for rule in ["Bash(\"my tools/x.sh\" *)", "Bash('my tools/x.sh':*)"] {
            assert!(
                allows(rule, "\"my tools/x.sh\" a b") && allows(rule, "'my tools/x.sh'"),
                "{rule}"
            );
            for other in ["\"my tools/x.sh2\"", "'my tools/y.sh'", "my tools/x.sh a b"] {
                assert!(!allows(rule, other), "{rule}: {other}");
            }
        }
        assert!(!allows("Bash(ls \"*\")", "ls -a"));
        assert!(!allows("Bash(ls:*)", "LD_PRELOAD=x ls"));
    }

    #[test]
    fn rules_can_trust_a_repository() {
        let (text, top) = if cfg!(windows) {
            ("Git(C:/work/app)", r"C:\work\app")
        } else {
            ("Git(//work/app)", "/work/app")
        };
        assert!(rule(text).trusts_repository(Path::new(top)));
        assert!(!rule(text).trusts_repository(&Path::new(top).join("docs")));
        assert!(rule("Git(./docs)").trusts_repository(&base().cwd.join("docs")));
        assert!(!rule("Git").trusts_repository(Path::new(top)));
        assert!(!rule("Read").trusts_repository(Path::new(top)));
    }

    #[test]
    fn path_rules_follow_their_anchor() {
        let base = base();
        let inside = base.cwd.join("src/a.rs");
        assert!(rule("Edit(src/**)").matches_path("write", &inside));
        assert!(!rule("Edit(/src/**)").matches_path("edit", &inside));
        assert!(rule("Edit(/sub/src/**)").matches_path("edit", &inside));
        assert!(rule("Read(.env)").matches_path("read", &base.cwd.join("deep/.env")));
        assert!(rule("Read(./.env)").matches_path("grep", &base.cwd.join(".env")));
        assert!(!rule("Read(./.env)").matches_path("read", &base.cwd.join("deep/.env")));
        assert!(rule("Read(secrets)").matches_path("read", &base.cwd.join("secrets/a/b")));
        for text in ["Read(./secrets/**)", "Read(secrets/*)"] {
            assert!(rule(text).matches_path("read", &base.cwd.join("secrets")), "{text}");
            assert!(!rule(text).matches_path("read", &base.cwd.join("secrets.txt")), "{text}");
        }
        assert!(rule("Read(~/.ssh/**)").matches_path("read", &paths::user_home().join(".ssh/id")));
        assert!(rule("Read").matches_path("glob", &inside));
        assert!(!rule("Read").matches_path("edit", &inside));
        assert!(!rule("Edit(src/*.rs)").matches_path("edit", &base.cwd.join("src/a/b.rs")));
    }

    #[test]
    fn absolute_path_rules() {
        let (text, path) = if cfg!(windows) {
            ("Read(//c/data/**)", r"C:\data\x\y")
        } else {
            ("Read(//data/**)", "/data/x/y")
        };
        assert!(rule(text).matches_path("read", Path::new(path)));
    }

    #[test]
    fn both_names_of_an_agent_type_count() {
        for (text, kind, fits) in [
            ("Agent(explore)", "Explore", true),
            ("Agent(Explore)", "explore", true),
            ("Task(general-purpose)", "general", true),
            ("Agent(Exp*)", "explore", true),
            ("Agent", "tester", true),
            ("Agent(explore)", "general", false),
            ("Agent(tester)", "Tester", false),
        ] {
            assert_eq!(rule(text).matches_agent("agent", kind), fits, "{text}: {kind}");
        }
    }

    #[test]
    fn mcp_rules_cover_a_server_or_a_tool() {
        assert!(rule("mcp__github").matches_tool("mcp__github__get_issue"));
        assert!(rule("mcp__github__get_*").matches_tool("mcp__github__get_issue"));
        assert!(!rule("mcp__github__get_*").matches_tool("mcp__github__delete"));
        assert!(!rule("mcp__git").matches_tool("mcp__github__get_issue"));
    }

    #[test]
    fn domain_rules() {
        let exact = rule("WebFetch(domain:example.com)");
        assert!(exact.matches_domain("web_fetch", "Example.com"));
        assert!(!exact.matches_domain("web_fetch", "evil-example.com"));
        assert!(
            rule("WebFetch(domain:*.example.com)").matches_domain("web_fetch", "a.example.com")
        );
        assert!(rule("WebFetch").matches_domain("web_fetch", "x.org"));
    }

    #[test]
    fn rules_are_split_outside_of_parentheses() {
        assert_eq!(split_rules("Bash(git log:*),Edit"), ["Bash(git log:*)", "Edit"]);
        assert_eq!(split_rules("Read  Bash(a, b)"), ["Read", "Bash(a, b)"]);
        assert_eq!(split_rules(""), Vec::<String>::new());
    }

    #[test]
    fn rejects_malformed_rules() {
        for text in ["", "Bash(ls", "(x)", "Ba sh(x)"] {
            assert!(Rule::parse(text, &base()).is_err(), "{text}");
        }
    }

    #[test]
    fn wildcards() {
        assert!(wildcard("a*c", "abc") && wildcard("*", "") && wildcard("a*b*c", "a1b2c"));
        assert!(!wildcard("a*c", "ab") && !wildcard("a", "ab") && !wildcard("ab*b", "ab"));
    }
}
