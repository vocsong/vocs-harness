//! The lines around the field: what the agent does right now, and the state of the session.

use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

use super::{
    blocks::{arriving, clock},
    text::{ACCENT, BAD, Color, DIM, Line, PLAIN, Style, WARNING, tidy},
};
use crate::{
    agent::AgentEvent,
    permissions::Mode,
    types::Effort,
    util::{first_line, format_cost, format_tokens, plural},
};

/// How long one picture of the pulse lasts.
pub const PULSE: Duration = Duration::from_millis(250);

enum Doing {
    Waiting,
    Thinking,
    Writing,
    /// The model writes a tool call.
    Calling {
        name: String,
        json: String,
    },
    Searching,
    Summarizing,
    Retrying {
        until: Instant,
        attempt: u32,
        max: u32,
        error: String,
    },
}

/// What the agent does right now.
pub struct Activity {
    began: Instant,
    doing: Doing,
    /// How many tools run.
    tools: usize,
}

impl Activity {
    pub fn new() -> Self {
        Self { began: Instant::now(), doing: Doing::Waiting, tools: 0 }
    }

    pub fn event(&mut self, event: &AgentEvent) {
        self.doing = match event {
            AgentEvent::ReplyStart { .. } | AgentEvent::ReplyEnd { .. } => Doing::Waiting,
            AgentEvent::ThinkingStart | AgentEvent::ThinkingDelta { .. } => Doing::Thinking,
            AgentEvent::TextDelta { .. } => Doing::Writing,
            AgentEvent::CallStart { name, .. } => {
                Doing::Calling { name: name.clone(), json: String::new() }
            }
            AgentEvent::CallDelta { json, .. } => {
                if let Doing::Calling { json: known, .. } = &mut self.doing {
                    known.push_str(json);
                }
                return;
            }
            AgentEvent::WebSearch { .. } => Doing::Searching,
            AgentEvent::Retry { attempt, max, delay_ms, error } => Doing::Retrying {
                until: Instant::now() + Duration::from_millis(*delay_ms),
                attempt: *attempt,
                max: *max,
                error: first_line(&tidy(error), 100),
            },
            AgentEvent::CompactionStart { .. } => Doing::Summarizing,
            AgentEvent::CompactionEnd { .. } => Doing::Waiting,
            AgentEvent::ToolStart { .. } => {
                self.tools += 1;
                Doing::Waiting
            }
            AgentEvent::ToolEnd { .. } => {
                self.tools = self.tools.saturating_sub(1);
                Doing::Waiting
            }
            _ => return,
        };
    }

    /// `key` is the one that stops the agent.
    pub fn line(&self, cwd: &Path, key: &str) -> Line {
        let (text, style) = match &self.doing {
            Doing::Waiting if self.tools > 0 => ("Working".to_owned(), PLAIN),
            Doing::Waiting => ("Waiting for the model".to_owned(), PLAIN),
            Doing::Thinking => ("Thinking".to_owned(), PLAIN),
            Doing::Writing => ("Writing".to_owned(), PLAIN),
            Doing::Calling { name, json } => (arriving(name, json, cwd), PLAIN),
            Doing::Searching => ("Searching the web".to_owned(), PLAIN),
            Doing::Summarizing => ("Summarizing the conversation".to_owned(), PLAIN),
            Doing::Retrying { until, attempt, max, error } => {
                let wait = until.saturating_duration_since(Instant::now());
                let wait = clock(wait + Duration::from_millis(999));
                let error = error.trim_end_matches('.');
                (format!("{error}. Trying again in {wait} ({attempt} of {max})"), WARNING)
            }
        };
        pulse(self.began, &text, style, key)
    }
}

/// A line that shows that something is going on.
pub fn pulse(began: Instant, text: &str, style: Style, key: &str) -> Line {
    let time = began.elapsed();
    let picture = ["·", "•", "●", "•"][(time.as_millis() / PULSE.as_millis()) as usize % 4];
    let mut line = Line::new(picture, ACCENT).with(format!(" {text}…"), style);
    line.push(format!(" {}", clock(time)), DIM);
    if !key.is_empty() {
        line.push(format!(" · {key} to stop"), DIM);
    }
    line
}

/// The state of the session, for the lines below the field.
#[derive(Default)]
pub struct State {
    pub mode: Mode,
    pub model: String,
    pub effort: Option<Effort>,
    pub context: (u64, u64),
    pub cost: f64,
    pub jobs: usize,
    pub folder: PathBuf,
    pub branch: Option<String>,
    pub name: Option<String>,
    /// What extensions have to show.
    pub notes: BTreeMap<String, String>,
}

pub fn mode_style(mode: Mode) -> Style {
    match mode {
        Mode::Default => DIM,
        Mode::AcceptEdits => PLAIN.color(Color::Magenta),
        Mode::Plan => ACCENT,
        Mode::DontAsk => WARNING,
        Mode::BypassPermissions => BAD,
    }
}

impl State {
    /// `key` is the one that changes the mode.
    pub fn lines(&self, width: usize, key: &str) -> Vec<Line> {
        let mode = match self.mode {
            Mode::Default => "ask before changes",
            mode => mode.label(),
        };
        let mut first = Line::new(format!("  {mode}"), mode_style(self.mode));
        if !key.is_empty() {
            first.push(format!(" ({key})"), DIM);
        }
        let mut add = |text: String, style: Style| {
            first.push(" · ", DIM);
            first.push(text, style);
        };
        let effort = self.effort.map(|effort| format!(" {effort}")).unwrap_or_default();
        add(format!("{}{effort}", self.model), DIM);
        let (used, limit) = self.context;
        if used > 0 && limit > 0 {
            let percent = (used * 100).div_ceil(limit).min(100);
            let style = if percent >= 80 { WARNING } else { DIM };
            add(format!("{percent}% of {}", format_tokens(limit)), style);
        }
        if self.cost > 0.0 {
            add(format_cost(self.cost), DIM);
        }
        if self.jobs > 0 {
            add(plural(self.jobs, "background job"), ACCENT);
        }

        let mut second = Line::new(format!("  {}", crate::paths::tilde(&self.folder)), DIM);
        if let Some(branch) = &self.branch {
            second.push(format!(" ({})", tidy(branch)), DIM);
        }
        if let Some(name) = &self.name {
            second.push(format!(" · {}", first_line(&tidy(name), 60)), DIM);
        }
        for note in self.notes.values() {
            second.push(format!(" · {}", first_line(&tidy(note), 80)), DIM);
        }
        vec![first.cut(width), second.cut(width)]
    }
}

/// The branch that is checked out in a project, or the start of the commit.
pub fn branch(root: &Path) -> Option<String> {
    let git = root.join(".git");
    let dir = match std::fs::read_to_string(&git) {
        // In a worktree this is a file that names the real folder.
        Ok(text) => root.join(text.trim().strip_prefix("gitdir: ")?),
        Err(_) => git,
    };
    let head = std::fs::read_to_string(dir.join("HEAD")).ok()?;
    let head = head.trim();
    let branch = head.strip_prefix("ref: refs/heads/").map(str::to_owned);
    branch.or_else(|| Some(head.get(..8)?.to_owned()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_activity_follows_the_events() {
        let mut activity = Activity::new();
        let cwd = Path::new(if cfg!(windows) { r"C:\w" } else { "/w" });
        let mut text = |events: &[AgentEvent]| {
            events.iter().for_each(|event| activity.event(event));
            activity.line(cwd, "esc").text()
        };
        assert_eq!(text(&[]), "· Waiting for the model… 0s · esc to stop");
        assert!(text(&[AgentEvent::ThinkingStart]).contains("Thinking…"));
        assert!(text(&[AgentEvent::TextDelta { text: "a".into() }]).contains("Writing…"));
        let start = AgentEvent::CallStart { id: "1".into(), name: "write".into() };
        let delta = |json: &str| AgentEvent::CallDelta { id: "1".into(), json: json.into() };
        let shown = text(&[start, delta("{\"path\": \"a"), delta(".txt\", \"content\": \"x")]);
        assert!(shown.contains("Write a.txt…"), "{shown}");
        let retry = AgentEvent::Retry {
            attempt: 2,
            max: 10,
            delay_ms: 3000,
            error: "The API is overloaded.\nmore".into(),
        };
        let shown = text(&[retry]);
        assert!(shown.contains("The API is overloaded. Trying again in 3s (2 of 10)"), "{shown}");
        let start = |id: &str| AgentEvent::ToolStart {
            id: id.into(),
            name: "bash".into(),
            title: String::new(),
            input: serde_json::Value::Null,
        };
        assert!(text(&[start("1"), start("2")]).contains("Working…"));
    }

    #[test]
    fn the_state_fits_in_two_lines() {
        let mut state = State {
            model: "Claude Opus".into(),
            effort: Some(Effort::Medium),
            folder: "/w/app".into(),
            ..State::default()
        };
        let texts = |state: &State, width| -> Vec<String> {
            state.lines(width, "shift+tab").iter().map(Line::text).collect()
        };
        assert_eq!(
            texts(&state, 80),
            ["  ask before changes (shift+tab) · Claude Opus medium", "  /w/app"]
        );
        state.mode = Mode::Plan;
        state.context = (900_000, 1_000_000);
        state.cost = 1.5;
        state.jobs = 1;
        state.branch = Some("main".into());
        state.name = Some("Fix it".into());
        state.notes.insert("x".into(), "3 todos".into());
        assert_eq!(
            texts(&state, 100),
            [
                "  plan (shift+tab) · Claude Opus medium · 90% of 1.0M · $1.50 · 1 background job",
                "  /w/app (main) · Fix it · 3 todos"
            ]
        );
        assert!(texts(&state, 30).iter().all(|line| line.chars().count() <= 30));
    }

    #[test]
    fn branches_are_found_in_checkouts_and_worktrees() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        assert_eq!(branch(root), None);
        std::fs::create_dir_all(root.join(".git/worktrees/w")).unwrap();
        std::fs::write(root.join(".git/HEAD"), "ref: refs/heads/feat/x\n").unwrap();
        assert_eq!(branch(root).as_deref(), Some("feat/x"));
        std::fs::write(root.join(".git/worktrees/w/HEAD"), "0123456789abcdef\n").unwrap();
        std::fs::create_dir(root.join("w")).unwrap();
        std::fs::write(root.join("w/.git"), "gitdir: ../.git/worktrees/w\n").unwrap();
        assert_eq!(branch(&root.join("w")).as_deref(), Some("01234567"));
    }
}
