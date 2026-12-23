//! What a context starts with: the system prompt, and a message with the facts of the session.
//!
//! The system prompt never holds anything that differs between sessions. That lets sessions share
//! a prompt cache, and it keeps facts that can change out of the part that must not.

use std::{path::Path, time::Duration};

use super::resources::{Instructions, Resources, Skill};
use crate::{
    docs, git,
    proc::{self, Rest, Shell},
    util::{ellipsize, plural},
};

pub const SYSTEM: &str = include_str!("system.md");

/// Skills beyond this many characters are listed by name only.
const MAX_SKILL_LIST: usize = 16_000;

/// Facts about the session.
pub struct Facts<'a> {
    pub cwd: &'a Path,
    pub extra_dirs: &'a [std::path::PathBuf],
    pub shell: &'a Shell,
    pub resources: &'a Resources,
    /// Whether to begin with the instructions of the user and the project.
    pub instructions: bool,
    /// Whether to list the agent types and skills.
    pub agents: bool,
    pub skills: bool,
    /// Where the manual of the harness is, if the model should know.
    pub manual: Option<std::path::PathBuf>,
    /// What git would do here that the user has not agreed to.
    pub git_risk: Option<String>,
    /// What MCP servers and extensions have to say.
    pub more: Vec<String>,
}

/// The first message of a context.
pub async fn context_message(facts: &Facts<'_>) -> String {
    let mut parts = vec![environment(facts).await];
    if facts.instructions {
        parts.extend(facts.resources.instructions.iter().map(instructions));
    }
    if facts.skills {
        parts.extend(skills(&facts.resources.skills));
    }
    if facts.agents {
        let lines: Vec<String> = facts
            .resources
            .agents
            .iter()
            .map(|agent| format!("- {}: {}", agent.name, ellipsize(&agent.description, 500)))
            .collect();
        parts.push(format!(
            "<agent_types>\nTypes for the agent tool:\n{}\n</agent_types>",
            lines.join("\n")
        ));
    }
    parts.extend(facts.more.iter().cloned());
    parts.join("\n\n")
}

async fn environment(facts: &Facts<'_>) -> String {
    let os = match std::env::consts::OS {
        "windows" => "Windows",
        "macos" => "macOS",
        "linux" => "Linux",
        other => other,
    };
    let mut shell = facts.shell.name();
    if facts.shell.is_posix() && cfg!(windows) {
        shell += " (Git for Windows). Write Unix commands and paths; C:/dir and /c/dir both work";
    }
    let mut lines = vec![format!("Working directory: {}", facts.cwd.display())];
    for dir in facts.extra_dirs {
        lines.push(format!("Also open: {}", dir.display()));
    }
    let git = match &facts.git_risk {
        Some(risk) => format!(
            "not looked at, because this is a repository that {risk}, and the user has not agreed to that"
        ),
        None => git_state(facts.cwd).await,
    };
    lines.push(format!("Git: {git}"));
    lines.push(format!("System: {os} ({})", std::env::consts::ARCH));
    lines.push(format!("Shell: {shell}"));
    lines.push(format!("Date: {}", jiff::ZonedDateTime::now().date()));
    if let Some(dir) = &facts.manual {
        lines.push(format!(
            "Manual of vh, the program that runs you: {} ({}). Read the page that fits if the user asks about vh, or wants to set it up or extend it: settings, permissions, hooks, skills, MCP servers, extensions.",
            dir.display(),
            docs::names().join(", ")
        ));
    }
    format!("<environment>\n{}\n</environment>", lines.join("\n"))
}

async fn git_state(cwd: &Path) -> String {
    let mut command = proc::program("git");
    command.args(["status", "--porcelain=v1", "--branch"]).current_dir(cwd);
    // Do not take a lock that could disturb a git command that the user runs.
    command.env("GIT_OPTIONAL_LOCKS", "0");
    let result = proc::capture(command, None, Duration::from_secs(3), Rest::Stop).await;
    let status = match result {
        Ok(result) if result.code == Some(0) => result.stdout,
        // Git can be missing, or slow in a large repository. The files still tell the branch.
        failed => {
            let Some(head) = git::branch(cwd) else { return "not a repository".into() };
            let why = failed.map_or_else(
                |error| error.to_string(),
                |result| result.stderr.lines().next().unwrap_or("it gives no reason").to_owned(),
            );
            return format!("{head} is checked out, but `git status` failed ({why})");
        }
    };
    let mut lines = status.lines();
    let head = lines.next().unwrap_or("").trim_start_matches("## ");
    let head = head.trim_start_matches("No commits yet on ");
    let branch = head.split("...").next().unwrap_or(head);
    let state = match lines.count() {
        0 => "clean".to_owned(),
        changed => format!("{} changed or untracked", plural(changed, "file")),
    };
    if branch.starts_with("HEAD (no branch)") {
        format!("no branch checked out, {state}")
    } else {
        format!("branch {branch}, {state}")
    }
}

/// Wraps instructions so that the model knows where they come from.
pub fn instructions(file: &Instructions) -> String {
    format!("<instructions path=\"{}\">\n{}\n</instructions>", file.path.display(), file.text)
}

fn skills(skills: &[Skill]) -> Option<String> {
    let mut length = 0;
    let lines: Vec<String> = skills
        .iter()
        .filter(|skill| !skill.manual)
        .map(|skill| {
            let about = format!("{} {}", skill.description, skill.when);
            let line = format!(
                "- {}: {} ({})",
                skill.name,
                ellipsize(about.trim(), 1_000),
                skill.path.display()
            );
            length += line.len();
            if length <= MAX_SKILL_LIST {
                line
            } else {
                format!("- {} ({})", skill.name, skill.path.display())
            }
        })
        .collect();
    (!lines.is_empty()).then(|| {
        format!(
            "<skills>\nEach skill is a file with instructions for one kind of task. When a task fits one, read its file first and follow it. Paths in it are relative to its folder, which is also what `${{CLAUDE_SKILL_DIR}}` stands for. Something like !`date` in it stands for what that command prints, so run it if you need that.\n{}\n</skills>",
            lines.join("\n")
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn the_context_message_has_facts_instructions_and_skills() {
        let dir = tempfile::tempdir().unwrap();
        let skill = |name: &str, manual| Skill {
            name: name.into(),
            description: format!("about {name}"),
            when: "Use it often.".into(),
            path: "/s/SKILL.md".into(),
            manual,
            ..Skill::default()
        };
        let resources = Resources {
            instructions: vec![Instructions {
                path: "/p/AGENTS.md".into(),
                text: "Be nice.".into(),
            }],
            skills: vec![skill("one", false), skill("two", true)],
            ..Resources::default()
        };
        let facts = Facts {
            cwd: dir.path(),
            extra_dirs: &[],
            shell: &Shell::find(None),
            resources: &resources,
            instructions: true,
            agents: false,
            skills: true,
            manual: Some("manual".into()),
            git_risk: None,
            more: vec!["<extra/>".into()],
        };
        let text = context_message(&facts).await;
        assert!(text.contains(&format!("Working directory: {}", dir.path().display())));
        assert!(text.contains("Git: not a repository"), "{text}");
        assert!(text.contains("AGENTS.md\">\nBe nice.\n</instructions>"));
        assert!(text.contains("- one: about one Use it often. (") && !text.contains("two"));
        assert!(text.contains("runs you: manual (acp.md, customizing.md, "), "{text}");
        assert!(!text.contains("<agent_types>") && text.ends_with("<extra/>"));
    }

    #[tokio::test]
    async fn a_failing_git_does_not_hide_the_repository() {
        let dir = tempfile::tempdir().unwrap();
        let mut init = std::process::Command::new("git");
        init.args(["init", "-q", "-b", "main"]).current_dir(dir.path());
        assert!(init.output().unwrap().status.success());
        std::fs::write(dir.path().join(".git/index"), "no index").unwrap();
        let state = git_state(dir.path()).await;
        let expected = "main is checked out, but `git status` failed (";
        assert!(state.starts_with(expected), "{state}");
    }

    #[test]
    fn the_system_prompt_has_no_session_facts() {
        assert!(!SYSTEM.contains("claude-") && !SYSTEM.contains("202"));
    }
}
