//! Turns command line options into a running agent.

use std::{
    path::{Path, PathBuf},
    sync::Arc,
};

use anyhow::{Context as _, bail};

use super::RunArgs;
use crate::{
    agent::{Agent, Frontend, Interceptor, Options},
    config::{self, Loaded},
    paths::{self, Home},
    permissions::Mode,
    read,
    session::{Session, list},
};

/// The folder, settings and session of a run.
pub struct Setup {
    pub home: Home,
    /// The folder that paths on the command line are relative to. A session that goes on can
    /// belong to another one.
    pub base: PathBuf,
    pub cwd: PathBuf,
    pub loaded: Loaded,
    pub session: Session,
}

pub fn working_dir(args: &RunArgs) -> anyhow::Result<PathBuf> {
    let current = std::env::current_dir().context("cannot find the current folder")?;
    let dir = args.cwd.as_ref().map_or(current.clone(), |dir| current.join(dir));
    if !dir.is_dir() {
        bail!("{} is not a folder", dir.display());
    }
    Ok(paths::real_path(&dir))
}

impl Setup {
    /// Begins or goes on with the session that the command line asks for.
    pub fn new(args: &RunArgs) -> anyhow::Result<Self> {
        let home = Home::from_env();
        let cwd = working_dir(args)?;
        let sessions = home.sessions_for(&cwd);
        let saved = (!args.no_session).then_some(sessions.as_path());
        let session = if args.go_on {
            match list::in_dir(&sessions).first() {
                Some(last) => Session::open(&last.path)?,
                None => Session::create(saved, &cwd, None),
            }
        } else if let Some(query) = &args.resume {
            if query.is_empty() {
                bail!("which session? Use --resume with an id, or -c for the last one");
            }
            Session::open(&list::find(&home, &cwd, query)?)?
        } else if let Some(query) = &args.fork {
            let old = Session::read(&list::find(&home, &cwd, query)?)?;
            old.fork(saved, old.leaf())
        } else {
            Session::create(saved, &cwd, None)
        };
        let wanted = args.cwd.is_some().then(|| cwd.clone());
        Self::with_session(args, home, cwd, session, wanted.as_deref())
    }

    /// Prepares for a session. `wanted` is the folder that it has to belong to, if that matters.
    pub fn with_session(
        args: &RunArgs,
        home: Home,
        base: PathBuf,
        session: Session,
        wanted: Option<&Path>,
    ) -> anyhow::Result<Self> {
        // The conversation refers to files relative to its own folder.
        let cwd = paths::real_path(&session.header.cwd);
        if wanted.is_some_and(|wanted| wanted != cwd) {
            bail!("that session belongs to {}, so it cannot go on elsewhere", cwd.display());
        }
        if !cwd.is_dir() {
            bail!("the folder of that session is gone: {}", cwd.display());
        }
        let loaded = config::load(&home, &cwd, args.trust.then_some(true));
        Ok(Self { home, base, cwd, loaded, session })
    }

    pub async fn start(
        self,
        args: &RunArgs,
        front: Arc<dyn Frontend>,
        interceptors: Vec<Arc<dyn Interceptor>>,
    ) -> anyhow::Result<Agent> {
        let Self { home, base, cwd, loaded, session } = self;
        let resolve = |path: &PathBuf| paths::resolve(&base, &path.to_string_lossy());
        let mut options = Options::new(home, cwd, loaded, session);
        options.frontend = front;
        options.model = args.model.clone();
        options.effort = args.effort;
        options.mode = if args.yolo { Some(Mode::BypassPermissions) } else { args.permission_mode };
        options.tools = args.tools.clone();
        options.exclude_tools = args.exclude_tools.clone();
        options.system_prompt = args.system_prompt.as_deref().map(text_or_file).transpose()?;
        options.append_system_prompt =
            args.append_system_prompt.as_deref().map(text_or_file).transpose()?;
        options.no_instructions = args.no_instructions;
        options.extra_dirs = args.add_dir.iter().map(resolve).collect();
        options.extensions = args.extension.iter().map(resolve).collect();
        options.no_extensions = args.no_extensions;
        options.allow = args.allow.iter().flat_map(|rules| split_rules(rules)).collect();
        options.deny = args.deny.iter().flat_map(|rules| split_rules(rules)).collect();
        options.max_turns = args.max_turns;
        options.interceptors = interceptors;
        let agent = Agent::start(options).await?;
        if let Some(name) = &args.name {
            agent.rename(name);
        }
        Ok(agent)
    }
}

/// What to tell someone whose project settings were not used.
pub const NOT_TRUSTED: &str = "This project has settings of its own, such as hooks, MCP servers, extensions, allow rules or programs for git. They are off, because you have not trusted this folder. Use --trust for one run, or `vh trust` for good.";

fn text_or_file(value: &str) -> anyhow::Result<String> {
    match value.strip_prefix('@') {
        Some(path) => {
            let text = read::text(std::path::Path::new(path));
            Ok(text.with_context(|| format!("cannot read {path}"))?.0)
        }
        None => Ok(value.to_owned()),
    }
}

/// Splits `Bash(git log:*),Edit` at commas and spaces that are not inside parentheses.
fn split_rules(text: &str) -> Vec<String> {
    let mut rules = vec![String::new()];
    let mut depth = 0;
    for c in text.chars() {
        match c {
            '(' => depth += 1,
            ')' => depth -= 1,
            ',' | ' ' if depth <= 0 => {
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rules_are_split_outside_of_parentheses() {
        assert_eq!(split_rules("Bash(git log:*),Edit"), ["Bash(git log:*)", "Edit"]);
        assert_eq!(split_rules("Read  Bash(a, b)"), ["Read", "Bash(a, b)"]);
        assert_eq!(split_rules(""), Vec::<String>::new());
    }
}
