//! The interactive interface in the terminal.

mod app;
pub(super) mod blocks;
mod clipboard;
mod commands;
mod complete;
#[cfg(windows)]
mod console;
mod dialogs;
mod editor;
mod focus;
pub(super) mod highlight;
mod keys;
pub(super) mod markdown;
mod menu;
mod pickers;
mod prompts;
mod screen;
mod status;
mod terminal;
pub(super) mod text;
mod tree;

#[cfg(test)]
pub(crate) use self::{commands::BUILT_IN, keys::ACTIONS};

pub(super) use self::keys::Keys;

use std::{
    io::{self, Stdout},
    time::Instant,
};

use tokio::sync::mpsc;

use self::{
    app::{App, Begin},
    focus::{Press, SEEN},
    keys::Action,
    menu::{Choice, Menu, Reply},
    pickers::{session_choices, trust_menu},
    screen::Screen,
    terminal::{Input, Terminal},
    text::{ACCENT, Line},
};
use super::{StartArgs, input::Draft, setup::Setup, signals::Signals};
use crate::{
    agent::Level,
    config::{self, Trust},
    paths::{self, Home},
    permissions::Mode,
    session::list,
};

/// Keeps the title of the window, and brings it back.
const KEEP_TITLE: &str = "\x1b[22;0t";
const OLD_TITLE: &str = "\x1b[23;0t";

/// The terminal with everything that is needed to use it. Gives it back when it is dropped.
struct Stage {
    screen: Screen<Stdout>,
    terminal: Terminal,
    signals: Signals,
    inputs: mpsc::UnboundedReceiver<Input>,
    keys: Keys,
}

/// How a question before the start was answered.
enum Answer {
    Choice(usize),
    /// The user left it open.
    None,
    Quit,
}

impl Stage {
    fn enter(home: &Home, keys: Keys) -> anyhow::Result<Self> {
        let (terminal, inputs) = Terminal::enter(home.join("logs/crash.log"))?;
        let mut screen = Screen::new(io::stdout(), terminal::size(), terminal::has_colors());
        screen.write(KEEP_TITLE)?;
        Ok(Self { screen, terminal, signals: Signals::without_interrupts(), inputs, keys })
    }

    /// Asks something before there is an agent.
    async fn choose(&mut self, mut menu: Menu) -> anyhow::Result<Answer> {
        let mut shown = None;
        let answer = loop {
            let mut lines = vec![Line::new("─".repeat(self.screen.width()), ACCENT)];
            let (rows, cursor) = menu.view(self.screen.width(), self.screen.height() - 1);
            lines.extend(rows);
            let cursor = cursor.map(|(row, column)| (row + 1, column));
            self.screen.draw(&[], &lines, cursor)?;
            let shown = *shown.get_or_insert_with(Instant::now);
            let input = tokio::select! {
                input = self.inputs.recv() => input.unwrap_or(Input::Closed),
                () = self.signals.next() => Input::Closed,
            };
            // What was typed before anybody could read the question does not answer it.
            let is_early = shown.elapsed() < SEEN;
            match input {
                Input::Key(key) => {
                    let action = self.keys.action(&key);
                    let press = Press::of(&key, action, &menu, "");
                    if is_early && matches!(press, Press::Enter | Press::Write) {
                        menu.forget();
                        continue;
                    }
                    match menu.key(&key, action) {
                        Reply::Open | Reply::Turned(_) => {}
                        Reply::Cancelled if action == Some(Action::Cancel) => break Answer::Quit,
                        Reply::Cancelled => break Answer::None,
                        Reply::Chosen(choices, _) => {
                            break choices.first().map_or(Answer::None, |at| Answer::Choice(*at));
                        }
                    }
                }
                Input::Paste(_) if is_early => {}
                Input::Paste(text) => menu.insert(&text),
                Input::Resize => {
                    if self.screen.resize(terminal::size()) {
                        self.screen.clear()?;
                    }
                }
                Input::Focus(_) => {}
                Input::Closed => break Answer::Quit,
            }
        };
        self.screen.draw(&[], &[], None)?;
        Ok(answer)
    }
}

impl Drop for Stage {
    fn drop(&mut self) {
        let _ = self.screen.leave().and_then(|()| self.screen.write(OLD_TITLE));
    }
}

/// Whether the project may use its own settings. `None` means that the user wants to leave.
async fn trust(
    stage: &mut Stage,
    home: &Home,
    setup: &mut Setup,
    notes: &mut Vec<(Level, String)>,
) -> anyhow::Result<Option<()>> {
    let root = paths::project_root(&setup.cwd);
    let answer = Trust::load(home).answer(&root);
    if answer.is_none() {
        let choices = vec![
            Choice::new("Yes, and remember that", ""),
            Choice::new("Yes, but only this time", ""),
            Choice::new("No, leave them off", "You can still work here. /trust shows them again"),
        ];
        let menu = trust_menu(&paths::tilde(&root), &setup.loaded.risks, choices).confirms();
        match stage.choose(menu).await? {
            Answer::Choice(at @ (0 | 1)) => {
                if at == 0 {
                    Trust::set(home, &root, true)?;
                }
                setup.loaded = config::load(home, &setup.cwd, Some(true));
                return Ok(Some(()));
            }
            Answer::Choice(_) => Trust::set(home, &root, false)?,
            Answer::None => {}
            Answer::Quit => return Ok(None),
        }
    }
    let text = "This project's own hooks, servers, extensions or allow rules are off, because you do not trust it. /trust shows them.";
    notes.push((Level::Info, text.into()));
    Ok(Some(()))
}

pub(super) async fn run(args: &StartArgs) -> anyhow::Result<u8> {
    let home = Home::from_env();
    let mut run = args.run.clone();
    let cwd = super::setup::working_dir(&run)?;
    // These two come from the user's own settings, whatever the project is.
    let own = config::load(&home, &cwd, None).settings;
    let (keys, problems) = Keys::new(&own.keys);
    let mut notes: Vec<(Level, String)> =
        problems.into_iter().map(|problem| (Level::Warning, problem)).collect();

    let mut stage = Stage::enter(&home, keys)?;
    if run.resume.as_deref() == Some("") {
        let sessions = list::in_dir(&home.sessions_for(&cwd));
        if sessions.is_empty() {
            anyhow::bail!("there are no sessions in this folder yet");
        }
        let menu = Menu::new("Which session?".to_owned(), session_choices(&sessions));
        match stage.choose(menu.searchable()).await? {
            Answer::Choice(at) => {
                run.resume = Some(sessions[at].path.to_string_lossy().into_owned());
            }
            Answer::None | Answer::Quit => return Ok(0),
        }
    }
    let mut setup = Setup::new(&run)?;
    if setup.loaded.needs_trust && trust(&mut stage, &home, &mut setup, &mut notes).await?.is_none()
    {
        return Ok(0);
    }

    let usual = setup.loaded.settings.permission_mode;
    let begin = Begin {
        cwd: setup.cwd.clone(),
        keys: own.keys,
        bell: own.bell != Some(false),
        bypass: run.yolo || run.permission_mode.or(usual) == Some(Mode::BypassPermissions),
        saves: !run.no_session,
        first: Draft::new(&args.prompt, None, &setup.base)?.finish(),
        home,
        notes,
    };
    let mut app = App::new(stage, begin);
    app.start(setup, run);
    let (agent, result) = app.run().await;
    let Some(agent) = agent else { return result.map(|()| 0) };
    let id = {
        let session = agent.session();
        let is_worth_it = session.path().is_some() && !session.prompts().is_empty();
        is_worth_it.then(|| commands::short(session.id()).to_owned())
    };
    if let Some(id) = id {
        // If the terminal was closed, nobody reads this, but the agent still has to end.
        super::tell(format!("\nGo on with this session: vh -r {id}"));
    }
    agent.close().await;
    result.map(|()| 0)
}
