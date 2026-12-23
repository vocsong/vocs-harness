//! Files that shape a session: project instructions, skills, commands and agent types.
//!
//! They come from the harness's own folders and, unless switched off, from Claude Code's.

use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
};

use crate::{
    paths::{self, Home, PROJECT_DIR},
    read,
    util::ellipsize,
};

/// Instructions that apply to a folder and everything in it.
#[derive(Debug, Clone, PartialEq)]
pub struct Instructions {
    pub path: PathBuf,
    pub text: String,
}

/// Instructions for one kind of task. The model reads the file when it needs it.
#[derive(Debug, Clone, PartialEq)]
pub struct Skill {
    pub name: String,
    pub description: String,
    pub path: PathBuf,
    /// Only the user can start it.
    pub manual: bool,
}

/// A prompt that the user can send as `/name`.
#[derive(Debug, Clone, PartialEq)]
pub struct Command {
    pub name: String,
    pub description: String,
    pub hint: String,
    pub path: PathBuf,
}

/// A type of subagent.
#[derive(Debug, Clone, PartialEq)]
pub struct AgentKind {
    pub name: String,
    pub description: String,
    pub prompt: String,
    /// `None` gives it every tool that a subagent can have.
    pub tools: Option<Vec<String>>,
    pub model: Option<String>,
    /// Its commands may not change anything.
    pub read_only: bool,
}

#[derive(Debug, Clone, Default)]
pub struct Resources {
    pub instructions: Vec<Instructions>,
    pub skills: Vec<Skill>,
    pub commands: Vec<Command>,
    pub agents: Vec<AgentKind>,
    pub warnings: Vec<String>,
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
                tools: None,
                model: None,
                read_only: false,
            },
            AgentKind {
                name: "explore".into(),
                description:
                    "For questions that need many files read or searched. Cannot change anything"
                        .into(),
                prompt: EXPLORE.into(),
                tools: Some(["read", "grep", "glob", "bash", "web_fetch"].map(String::from).into()),
                model: None,
                read_only: true,
            },
        ];

        // Later folders win, so the project comes after the user and our own after Claude Code's.
        let user = paths::user_home();
        let dirs = paths::dirs_from_root(cwd);
        let mut roots = Vec::new();
        if claude {
            roots.push(user.join(".claude"));
        }
        roots.push(home.0.clone());
        for dir in &dirs {
            if claude {
                roots.push(dir.join(".claude"));
            }
            roots.push(dir.join(PROJECT_DIR));
        }
        roots.dedup();
        for root in &roots {
            resources.load_skills(&root.join("skills"));
            resources.load_commands(&root.join("commands"), "");
            resources.load_agents(&root.join("agents"));
        }
        resources.skills.sort_by(|a, b| a.name.cmp(&b.name));
        resources.commands.sort_by(|a, b| a.name.cmp(&b.name));

        if sources.instructions {
            // The user can include files from anywhere.
            let mut reader = Reader::default();
            let own = reader.instructions(&home.join("AGENTS.md"));
            let own = own.or_else(|| {
                claude.then(|| reader.instructions(&user.join(".claude/CLAUDE.md"))).flatten()
            });
            resources.instructions.extend(own);
            for dir in &dirs {
                let (found, warnings) = resources.instructions_in(dir);
                resources.instructions.extend(found);
                resources.warnings.extend(warnings);
            }
        }
        resources
    }

    /// The instruction files in one folder of the project, and what was left out of them.
    pub fn instructions_in(&self, dir: &Path) -> (Vec<Instructions>, Vec<String>) {
        let (shared, local): (&[&str], &[&str]) = if self.sources.claude {
            (
                &["AGENTS.md", "CLAUDE.md", ".claude/CLAUDE.md"],
                &["AGENTS.local.md", "CLAUDE.local.md"],
            )
        } else {
            (&["AGENTS.md"], &["AGENTS.local.md"])
        };
        let mut reader = Reader { fence: self.fence.as_deref(), warnings: Vec::new() };
        // They usually say the same, so one of each is enough.
        let found = [shared, local]
            .into_iter()
            .filter_map(|names| names.iter().find_map(|name| reader.instructions(&dir.join(name))));
        (found.collect(), reader.warnings)
    }

    fn load_skills(&mut self, dir: &Path) {
        for path in list(dir) {
            let file = if path.is_dir() { path.join("SKILL.md") } else { continue };
            let Some(text) = read::optional(&file, &mut self.warnings) else { continue };
            let (fields, _) = frontmatter(&text);
            let folder = path.file_name().unwrap_or_default().to_string_lossy().into_owned();
            let name =
                fields.get("name").filter(|name| !name.is_empty()).cloned().unwrap_or(folder);
            let Some(description) = fields.get("description").filter(|text| !text.is_empty())
            else {
                self.warnings
                    .push(format!("The skill {} has no description.", paths::tilde(&file)));
                continue;
            };
            let manual =
                fields.get("disable-model-invocation").is_some_and(|value| value == "true");
            self.skills.retain(|skill| skill.name != name);
            self.skills.push(Skill { name, description: description.clone(), path: file, manual });
        }
    }

    fn load_commands(&mut self, dir: &Path, prefix: &str) {
        for path in list(dir) {
            let stem = path.file_stem().unwrap_or_default().to_string_lossy().into_owned();
            let name = format!("{prefix}{stem}");
            if path.is_dir() {
                self.load_commands(&path, &format!("{name}:"));
                continue;
            }
            if path.extension().is_none_or(|extension| extension != "md") {
                continue;
            }
            let Some(text) = read::optional(&path, &mut self.warnings) else { continue };
            let (fields, body) = frontmatter(&text);
            let first = || body.lines().find(|line| !line.trim().is_empty()).unwrap_or("").trim();
            let description =
                fields.get("description").cloned().unwrap_or_else(|| ellipsize(first(), 80));
            let hint = fields.get("argument-hint").cloned().unwrap_or_default();
            self.commands.retain(|command| command.name != name);
            self.commands.push(Command { name, description, hint, path });
        }
    }

    fn load_agents(&mut self, dir: &Path) {
        for path in list(dir) {
            if path.extension().is_none_or(|extension| extension != "md") {
                continue;
            }
            let Some(text) = read::optional(&path, &mut self.warnings) else { continue };
            let (fields, body) = frontmatter(&text);
            let (Some(name), Some(description)) = (fields.get("name"), fields.get("description"))
            else {
                self.warnings.push(format!(
                    "The agent {} needs a name and a description.",
                    paths::tilde(&path)
                ));
                continue;
            };
            let tools = fields.get("tools").map(|tools| {
                tools
                    .split(',')
                    .map(|tool| tool.trim().to_owned())
                    .filter(|tool| !tool.is_empty())
                    .collect()
            });
            let model =
                fields.get("model").filter(|model| !model.is_empty() && *model != "inherit");
            self.agents.retain(|agent| agent.name != *name);
            self.agents.push(AgentKind {
                name: name.clone(),
                description: description.clone(),
                prompt: body.trim().to_owned(),
                tools: tools.filter(|tools: &Vec<String>| {
                    !tools.is_empty() && !tools.contains(&"*".into())
                }),
                model: model.cloned(),
                read_only: false,
            });
        }
    }

    pub fn agent(&self, name: &str) -> Option<&AgentKind> {
        // Claude Code's names for the built-in types.
        let name = match name {
            "general-purpose" => "general",
            "Explore" => "explore",
            name => name,
        };
        self.agents.iter().find(|agent| agent.name == name)
    }

    /// Turns the name of a command or skill into the prompt that it stands for. `None` if there is
    /// neither with that name.
    pub fn expand(&self, name: &str, arguments: &str) -> Option<Result<String, String>> {
        let load = |path: &Path| {
            read::text(path)
                .map(|(text, _)| text)
                .map_err(|error| format!("Cannot read {}: {error}", paths::tilde(path)))
        };
        if let Some(command) = self.commands.iter().find(|command| command.name == name) {
            return Some(load(&command.path).map(|text| fill(frontmatter(&text).1, arguments)));
        }
        let name = name.strip_prefix("skill:").unwrap_or(name);
        let skill = self.skills.iter().find(|skill| skill.name == name)?;
        Some(load(&skill.path).map(|text| {
            let body = fill(frontmatter(&text).1, arguments);
            let dir = skill.path.parent().unwrap_or(&skill.path);
            format!(
                "Use the skill \"{}\". Paths in it are relative to {}.\n\n{body}",
                skill.name,
                dir.display()
            )
        }))
    }
}

/// Reads instructions together with the files that they include.
#[derive(Default)]
struct Reader<'a> {
    /// No file outside of this folder is read, also not through a link. Otherwise a project could
    /// put the user's private files in front of the model.
    fence: Option<&'a Path>,
    warnings: Vec<String>,
}

impl Reader<'_> {
    fn instructions(&mut self, path: &Path) -> Option<Instructions> {
        let text = self.read(path)?;
        let text = self.include(&text, path.parent()?, 0);
        let text = text.trim().to_owned();
        (!text.is_empty()).then(|| Instructions { path: path.to_owned(), text })
    }

    fn read(&mut self, path: &Path) -> Option<String> {
        let is_outside = |root: &Path| {
            paths::is_foreign(path, root) || !paths::is_inside(&paths::real_path(path), root)
        };
        if self.fence.is_some_and(is_outside) {
            if self.fence.is_some_and(|root| paths::is_foreign(path, root)) || path.exists() {
                self.warnings.push(format!(
                    "The project's instructions wanted to include {}. That is outside of the project, so it was left out. `vh trust` allows it.",
                    paths::tilde(path)
                ));
            }
            return None;
        }
        read::optional(path, &mut self.warnings)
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

fn list(dir: &Path) -> Vec<PathBuf> {
    let mut entries: Vec<PathBuf> =
        std::fs::read_dir(dir).into_iter().flatten().flatten().map(|entry| entry.path()).collect();
    entries.sort();
    entries
}

/// Puts the arguments into a command's text.
fn fill(body: &str, arguments: &str) -> String {
    let words: Vec<&str> = arguments.split_whitespace().collect();
    let mut out = String::new();
    let mut used = false;
    let mut rest = body.trim();
    while let Some(at) = rest.find('$') {
        out.push_str(&rest[..at]);
        rest = &rest[at + 1..];
        let digits = rest.len() - rest.trim_start_matches(|c: char| c.is_ascii_digit()).len();
        if let Some(after) = rest.strip_prefix("ARGUMENTS").or_else(|| rest.strip_prefix('@')) {
            out.push_str(arguments);
            rest = after;
        } else if digits > 0 && !rest.starts_with('0') {
            let index: usize = rest[..digits].parse().unwrap_or(usize::MAX);
            out.push_str(words.get(index - 1).unwrap_or(&""));
            rest = &rest[digits..];
        } else {
            out.push('$');
            continue;
        }
        used = true;
    }
    out.push_str(rest);
    if !used && !arguments.is_empty() {
        out.push_str(&format!("\n\nArguments: {arguments}"));
    }
    out
}

/// Splits a file into the fields at its start and the text after them. This reads the part of YAML
/// that such files use: plain, quoted, folded and multi-line values, and lists of plain values,
/// which come out joined with commas.
fn frontmatter(text: &str) -> (BTreeMap<String, String>, &str) {
    let text = text.trim_start_matches('\u{feff}');
    let none = (BTreeMap::new(), text);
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
            return (fields.collect(), &rest[at..]);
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
                        value.push_str(unquote(item.trim()));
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
        let value = match value.strip_prefix('[').and_then(|list| list.strip_suffix(']')) {
            Some(list) => {
                list.split(',').map(|item| unquote(item.trim())).collect::<Vec<_>>().join(", ")
            }
            None => unquote(value).to_owned(),
        };
        fields.insert(name.trim().to_owned(), value);
        current = Some((name.trim().to_owned(), style));
    }
    none
}

fn unquote(value: &str) -> &str {
    for quote in ['"', '\''] {
        if let Some(inner) = value.strip_prefix(quote).and_then(|value| value.strip_suffix(quote)) {
            return inner;
        }
    }
    value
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
        let text = "---\r\nname: a\ndescription: >-\n  one\n  two\ntools: [Read, \"Bash\"]\nlist:\n  - x\n  - 'y'\nquoted: \"a: b\"\nlong: start\n  goes on\n---\n\nBody\n---\nmore";
        let (fields, body) = frontmatter(text);
        let field = |name: &str| fields[name].as_str();
        assert_eq!((field("name"), field("description")), ("a", "one two"));
        assert_eq!((field("tools"), field("list")), ("Read, Bash", "x, y"));
        assert_eq!((field("quoted"), field("long")), ("a: b", "start goes on"));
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

        let expand =
            |name: &str, arguments: &str| resources.expand(name, arguments).map(Result::unwrap);
        assert_eq!(expand("git:fix", "the bug").as_deref(), Some("Fix the bug now"));
        let skill = expand("a", "this that").unwrap();
        assert!(
            skill.starts_with("Use the skill \"a\".") && skill.ends_with("\n\nDo this."),
            "{skill}"
        );
        assert_eq!(expand("unknown", ""), None);
        assert!(Resources::load(&home, &cwd, Sources::default()).instructions.is_empty());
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
        let sources = Sources { instructions: true, ..Sources::default() };
        let resources = Resources::load(&Home(dir.path().join("home")), &project, sources);
        assert!(resources.instructions.is_empty() && resources.warnings.len() == 1);
    }

    #[test]
    fn arguments_go_where_the_text_wants_them() {
        assert_eq!(fill("a $1 b $2 c $3.", "x y"), "a x b y c .");
        assert_eq!(fill("all: $@", "x y"), "all: x y");
        assert_eq!(fill("costs $5 and $x", ""), "costs  and $x");
        assert_eq!(fill("plain", "x y"), "plain\n\nArguments: x y");
        assert_eq!(fill("plain", ""), "plain");
    }
}
