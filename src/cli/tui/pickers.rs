//! Lists that the user opens: models, sessions, earlier prompts and more.

use std::{path::PathBuf, sync::Arc};

use crossterm::event::KeyEvent;

use super::{
    app::{App, OnStop},
    keys::Action,
    menu::{Choice, Menu, Reply},
    text::{DIM, Line, WARNING, reveal, tidy},
    tree,
};
use crate::{
    agent::{Agent, Level},
    cli::admin::age,
    config,
    permissions::Mode,
    provider::{anthropic::LOGIN_HELP, catalog::Model},
    session::list::{self, Summary},
    types::Effort,
    util::{first_line, format_cost, format_tokens, plural},
};

/// What an open menu is about, with what its choices stand for.
pub enum Picker {
    Model {
        models: Vec<Arc<Model>>,
        effort: Option<Effort>,
    },
    Effort(Vec<Effort>),
    Mode(Vec<Mode>),
    Session(Vec<PathBuf>),
    /// Points of the session to go to.
    Entry(Vec<String>),
    /// What to take back on the way to an entry.
    Extent(String),
    History(Vec<String>),
    Name,
    Trust,
}

/// What to bring back to an earlier state.
const EXTENTS: [&str; 3] =
    ["The conversation and the files", "Only the conversation", "Only the files"];

/// The effort that a model works with, if the user wants `wish`.
fn effort_of(model: &Model, wish: Option<Effort>) -> Option<Effort> {
    wish.or(model.default_effort).and_then(|effort| model.clamp_effort(effort))
}

fn model_hint(model: &Model, wish: Option<Effort>) -> String {
    let keys = "enter to use it · tab to use it for new sessions, too · esc to leave";
    match effort_of(model, wish) {
        Some(effort) if model.efforts.len() > 1 => format!("←/→ effort: {effort}\n{keys}"),
        Some(effort) => format!("effort: {effort}\n{keys}"),
        None => format!("no adjustable effort\n{keys}"),
    }
}

/// The sessions as choices.
pub fn session_choices(sessions: &[Summary]) -> Vec<Choice> {
    let choice = |session: &Summary| {
        let title = first_line(session.title(), 100);
        let title = if title.is_empty() { "(no prompt)".to_owned() } else { title };
        let messages = plural(session.messages, "message");
        Choice::new(title, format!("{} · {messages}", age(session.modified)))
    };
    sessions.iter().map(choice).collect()
}

/// Asks whether to use what the project brings along.
pub fn trust_menu(folder: &str, risks: &[String], choices: Vec<Choice>) -> Menu {
    let risks: Vec<String> = risks.iter().map(|risk| reveal(risk)).collect();
    let title = format!("Do you trust the settings of this project? ({})", tidy(folder));
    let menu = Menu::new(title, choices).hint("enter to choose · esc to leave it open");
    menu.body(Box::new(move |width| {
        let mut lines = Line::from(
            "It comes with settings that take effect only if you trust it. This project:",
        )
        .wrap(width, &Line::default());
        for risk in &risks {
            lines.extend(
                Line::new("- ", DIM).with(risk.as_str(), WARNING).wrap(width, &Line::from("  ")),
            );
        }
        lines
    }))
}

impl App {
    fn open(&mut self, menu: Menu, picker: Picker) {
        self.menu = Some((menu, picker));
    }

    /// Whether the agent rests. If not, says why nothing happens.
    fn rests(&mut self, agent: &Agent) -> bool {
        let rests = !agent.is_running();
        if !rests {
            self.note(Level::Warning, "That has to wait until the agent is done.");
        }
        rests
    }

    pub fn ready_models(&self, agent: &Agent) -> Vec<Arc<Model>> {
        let registry = agent.registry();
        let models = registry.catalog.models().iter();
        models.filter(|model| registry.is_ready(&model.provider)).cloned().collect()
    }

    pub fn pick_model(&mut self) {
        let Some(agent) = self.agent.clone() else { return };
        let models = self.ready_models(&agent);
        if models.is_empty() {
            let text = format!("No provider has credentials. For Claude: {LOGIN_HELP}");
            self.note(Level::Warning, text);
            return;
        }
        let choice = |model: &Arc<Model>| {
            let mut detail =
                format!("{} · {} context", model.full_name(), format_tokens(model.context));
            if let Some(price) = &model.price {
                let (input, output) = (format_cost(price.input), format_cost(price.output));
                detail.push_str(&format!(" · {input} in, {output} out per million"));
            }
            Choice::new(model.name.clone(), detail)
        };
        let current = agent.model();
        let at = models.iter().position(|model| model.full_name() == current.full_name());
        let effort = agent.effort();
        let menu = Menu::new("Which model?".to_owned(), models.iter().map(choice).collect())
            .searchable()
            .at(at.unwrap_or(0))
            .hint(model_hint(&models[at.unwrap_or(0)], effort));
        self.open(menu, Picker::Model { models, effort });
    }

    pub fn pick_effort(&mut self) {
        let Some(agent) = &self.agent else { return };
        let (model, current) = (agent.model(), agent.effort());
        let efforts: Vec<Effort> = model.efforts.iter().map(|(effort, _)| *effort).collect();
        if efforts.is_empty() {
            self.note(Level::Info, format!("{} has no adjustable effort.", model.name));
            return;
        }
        let choice = |effort: &Effort| {
            let is_usual = Some(*effort) == model.default_effort;
            Choice::new(effort.as_str(), if is_usual { "the usual one" } else { "" })
        };
        let at = efforts.iter().position(|effort| Some(*effort) == current).unwrap_or(0);
        let title = format!("How hard should {} work?", model.name);
        let menu = Menu::new(title, efforts.iter().map(choice).collect()).at(at);
        self.open(menu, Picker::Effort(efforts));
    }

    pub fn pick_mode(&mut self) {
        let modes = self.modes();
        let choice = |mode: &Mode| Choice::new(mode.label(), mode.description());
        let at = modes.iter().position(|mode| *mode == self.state.mode).unwrap_or(0);
        let title = "What may the agent do without asking?".to_owned();
        let menu = Menu::new(title, modes.iter().map(choice).collect()).at(at);
        self.open(menu, Picker::Mode(modes));
    }

    pub fn pick_session(&mut self) {
        let Some(agent) = self.agent.clone() else { return };
        if !self.rests(&agent) {
            return;
        }
        let dir = agent.home().sessions_for(agent.cwd());
        let current = agent.session().id().to_owned();
        let work = tokio::task::spawn_blocking(move || {
            let mut sessions = list::in_dir(&dir);
            sessions.retain(|session| session.id != current);
            sessions
        });
        self.spawn("Looking for sessions", OnStop::Task, work, |app, sessions| {
            let sessions = sessions.unwrap_or_default();
            if sessions.is_empty() {
                app.note(Level::Info, "There are no other sessions in this folder.");
                return;
            }
            let menu = Menu::new("Which session?".to_owned(), session_choices(&sessions));
            let paths = sessions.into_iter().map(|session| session.path).collect();
            app.open(menu.searchable(), Picker::Session(paths));
        });
    }

    /// Lets the user go back to one of their prompts.
    pub fn pick_prompt(&mut self) {
        let Some(agent) = self.agent.clone() else { return };
        if !self.rests(&agent) {
            return;
        }
        let (choices, entries): (Vec<Choice>, Vec<String>) = {
            let session = agent.session();
            let prompts = session.prompts().into_iter().rev();
            let found = prompts.map(|(entry, _)| {
                let text = match &session.entry(&entry).expect("it is there").kind {
                    crate::session::EntryKind::Message {
                        message: crate::types::Message::User { content, .. },
                    } => tree::draft(content).0,
                    _ => String::new(),
                };
                let files = tree::changed_files(&session, &entry).len();
                let detail = match files {
                    0 => String::new(),
                    files => format!("{} changed since", plural(files, "file")),
                };
                (Choice::new(first_line(&tidy(&text), 100), detail), entry)
            });
            found.unzip()
        };
        if entries.is_empty() {
            self.note(Level::Info, "There is no earlier prompt.");
            return;
        }
        let menu = Menu::new("Go back to just before which prompt?".to_owned(), choices);
        self.open(menu.searchable(), Picker::Entry(entries));
    }

    /// Lets the user go to any point of the session.
    pub fn pick_entry(&mut self) {
        let Some(agent) = self.agent.clone() else { return };
        if !self.rests(&agent) {
            return;
        }
        let rows = tree::rows(&agent.session());
        if rows.is_empty() {
            self.note(Level::Info, "The session is still empty.");
            return;
        }
        let at = rows.iter().rposition(|row| row.current).unwrap_or(0);
        let choice = |row: &tree::Row| {
            let mark = if row.current { "• " } else { "  " };
            Choice::new(format!("{mark}{}{}", "  ".repeat(row.depth), row.text), "")
        };
        let menu = Menu::new("Go to which point?".to_owned(), rows.iter().map(choice).collect())
            .searchable()
            .at(at)
            .hint(
                "• is the way to where you are now · a message of yours comes back into the field",
            );
        self.open(menu, Picker::Entry(rows.into_iter().map(|row| row.id).collect()));
    }

    /// Lets the user search what they wrote before.
    pub fn pick_history(&mut self) {
        let mut texts: Vec<String> = Vec::new();
        for text in self.editor.history().iter().rev() {
            if !texts.contains(text) {
                texts.push(text.clone());
            }
        }
        if texts.is_empty() {
            self.note(Level::Info, "You have not written anything here before.");
            return;
        }
        let choice = |text: &String| Choice::new(first_line(&tidy(text), 300), "");
        let menu =
            Menu::new("What you wrote before".to_owned(), texts.iter().map(choice).collect());
        self.open(menu.searchable(), Picker::History(texts));
    }

    pub fn ask_name(&mut self) {
        let menu = Menu::new("What should the session be called?".to_owned(), Vec::new());
        let name = self.state.name.clone().unwrap_or_default();
        self.open(menu.text(&name), Picker::Name);
    }

    pub fn ask_trust(&mut self) {
        let loaded = config::load(&self.begin.home, &self.begin.cwd, None);
        if !loaded.needs_trust {
            let text = if loaded.trusted {
                "This project is trusted already. `vh trust --revoke` takes that back."
            } else {
                "This project has no settings that need trust."
            };
            self.note(Level::Info, text);
            return;
        }
        let choices = vec![Choice::new("Yes, from the next start on", ""), Choice::new("No", "")];
        let folder = crate::paths::tilde(&crate::paths::project_root(&self.begin.cwd));
        self.open(trust_menu(&folder, &loaded.risks, choices).confirms(), Picker::Trust);
    }

    // Choosing -----------------------------------------------------------------------------------

    pub fn menu_key(&mut self, key: &KeyEvent, action: Option<Action>) {
        let Some((mut menu, mut picker)) = self.menu.take() else { return };
        // In the list of models this key means more than going down.
        let keeps = action == Some(Action::Complete) && matches!(picker, Picker::Model { .. });
        let reply = menu.key(key, if keeps { Some(Action::Send) } else { action });
        if let Picker::Model { models, effort } = &mut picker
            && let Some(model) = menu.current().map(|at| &models[at])
        {
            if let Reply::Turned(by) = reply {
                let known: Vec<Effort> = model.efforts.iter().map(|(effort, _)| *effort).collect();
                let now = effort_of(model, *effort);
                if let Some(at) = known.iter().position(|effort| Some(*effort) == now) {
                    *effort = Some(known[at.saturating_add_signed(by).min(known.len() - 1)]);
                }
            }
            menu.hint = model_hint(model, *effort);
        }
        match reply {
            Reply::Open | Reply::Turned(_) => self.menu = Some((menu, picker)),
            Reply::Cancelled => {}
            Reply::Chosen(choices, text) => {
                self.chosen(picker, choices.first().copied().unwrap_or(0), &text, keeps);
            }
        }
    }

    fn chosen(&mut self, picker: Picker, at: usize, text: &str, keeps: bool) {
        let Some(agent) = self.agent.clone() else { return };
        match picker {
            Picker::Model { models, effort } => {
                let model = &models[at];
                let effort = effort_of(model, effort);
                let end = effort.map(|effort| format!(":{effort}")).unwrap_or_default();
                if let Err(error) = agent.set_model(&format!("{}{end}", model.full_name())) {
                    self.note(Level::Error, error);
                } else if keeps {
                    self.save_model(&model.full_name(), effort);
                }
            }
            Picker::Effort(efforts) => {
                if let Err(error) = agent.set_effort(efforts[at]) {
                    self.note(Level::Error, error);
                }
            }
            Picker::Mode(modes) => agent.set_mode(modes[at]),
            Picker::Session(mut paths) => self.resume(paths.swap_remove(at)),
            Picker::Entry(mut entries) => {
                let entry = entries.swap_remove(at);
                let files = tree::changed_files(&agent.session(), &entry);
                if files.is_empty() {
                    return self.go_to(&agent, &entry, true, false);
                }
                let mut choices: Vec<Choice> =
                    EXTENTS.iter().map(|extent| Choice::new(*extent, "")).collect();
                // The files of another branch only come with its conversation.
                let is_ahead = !agent.session().current_path().iter().any(|own| own.id == entry);
                if is_ahead {
                    choices.pop();
                }
                let names: Vec<String> =
                    files.iter().map(|path| crate::paths::display(path, &self.begin.cwd)).collect();
                let menu = Menu::new("What should go back to how it was?".to_owned(), choices)
                    .body(Box::new(move |width| {
                        let mut lines = vec![Line::from("These files changed on the way:")];
                        let names = names.iter().map(|name| Line::new(format!("- {name}"), DIM));
                        lines.extend(names.map(|line| line.cut(width)));
                        lines
                    }))
                    .hint("What commands did to other files stays as it is.");
                self.open(menu, Picker::Extent(entry));
            }
            Picker::Extent(entry) => self.go_to(&agent, &entry, at != 2, at != 1),
            Picker::History(mut texts) => self.editor.set(&texts.swap_remove(at)),
            Picker::Name if text.is_empty() => {}
            Picker::Name => agent.rename(&first_line(text, 200)),
            Picker::Trust => {
                if at == 0 {
                    self.trust(true);
                }
            }
        }
    }

    fn go_to(&mut self, agent: &Agent, entry: &str, talk: bool, files: bool) {
        if !talk {
            match agent.restore_files(entry) {
                Ok(moved) => self.tell_files(&moved.restored, &moved.skipped),
                Err(error) => self.report(Err(error)),
            }
            return;
        }
        // The prompt that is there, to change it.
        let written = self.written_at(entry);
        match agent.move_to(entry, files) {
            Ok(_) => {
                if let Some((text, images)) = written {
                    self.editor.put_back(&text, images);
                }
            }
            Err(error) => self.report(Err(error)),
        }
    }
}
