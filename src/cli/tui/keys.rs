//! What the keys do. Every action has a name, so that the settings can give it other keys.

use std::collections::{BTreeMap, HashMap};

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

use crate::config::KeyList;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Action {
    Send,
    Queue,
    Unqueue,
    NewLine,
    Stop,
    Cancel,
    Quit,
    Mode,
    Model,
    Details,
    OpenEditor,
    PasteImage,
    CopyReply,
    History,
    Redraw,
    Suspend,
    Complete,
    Up,
    Down,
    PageUp,
    PageDown,
    Left,
    Right,
    WordLeft,
    WordRight,
    LineStart,
    LineEnd,
    DeleteBack,
    DeleteForward,
    DeleteWordBack,
    DeleteWord,
    DeleteToStart,
    DeleteToEnd,
    Yank,
    YankOlder,
    Undo,
}

/// The actions with their names, their usual keys and what they do.
pub const ACTIONS: &[(Action, &str, &str, &str)] = &[
    (Action::Send, "send", "enter", "send (a working agent gets it after its current step)"),
    (Action::Queue, "queue", "alt+enter ctrl+q", "send once the agent is done"),
    (Action::Unqueue, "unqueue", "alt+up alt+q", "take waiting messages back into the field"),
    (Action::NewLine, "newLine", "shift+enter ctrl+j ctrl+enter", "new line (also \\ and Enter)"),
    (Action::Stop, "stop", "escape", "stop the agent or leave a menu; twice: rewind to a prompt"),
    (Action::Cancel, "cancel", "ctrl+c", "stop the agent, empty the field, or quit"),
    (Action::Quit, "quit", "ctrl+d", "quit, if the field is empty"),
    (Action::Mode, "mode", "shift+tab", "next permission mode"),
    (Action::Model, "model", "ctrl+p alt+p", "choose a model"),
    (Action::Details, "details", "ctrl+o", "show or hide all output and thinking"),
    (Action::OpenEditor, "openEditor", "ctrl+g", "write in your own editor ($VISUAL or $EDITOR)"),
    (Action::PasteImage, "pasteImage", "ctrl+v alt+v", "paste an image or text from the clipboard"),
    (Action::CopyReply, "copyReply", "ctrl+x", "copy the last answer"),
    (Action::History, "history", "ctrl+r", "search what you wrote before"),
    (Action::Redraw, "redraw", "ctrl+l", "draw everything again"),
    (
        Action::Suspend,
        "suspend",
        if cfg!(windows) { "" } else { "ctrl+z" },
        "suspend (`fg` brings it back)",
    ),
    (Action::Complete, "complete", "tab", "complete a command or a file name"),
    (Action::Up, "up", "up", "up, or the message before"),
    (Action::Down, "down", "down", "down, or the message after"),
    (Action::PageUp, "pageUp", "pageup", "page up in menus"),
    (Action::PageDown, "pageDown", "pagedown", "page down in menus"),
    (Action::Left, "left", "left ctrl+b", "one character to the left"),
    (Action::Right, "right", "right ctrl+f", "one character to the right"),
    (Action::WordLeft, "wordLeft", "ctrl+left alt+left alt+b", "one word to the left"),
    (Action::WordRight, "wordRight", "ctrl+right alt+right alt+f", "one word to the right"),
    (Action::LineStart, "lineStart", "home ctrl+a", "start of the line"),
    (Action::LineEnd, "lineEnd", "end ctrl+e", "end of the line"),
    (Action::DeleteBack, "deleteBack", "backspace shift+backspace ctrl+h", "delete to the left"),
    (Action::DeleteForward, "deleteForward", "delete", "delete to the right"),
    (
        Action::DeleteWordBack,
        "deleteWordBack",
        "ctrl+w alt+backspace ctrl+backspace",
        "delete the word before",
    ),
    (Action::DeleteWord, "deleteWord", "alt+d alt+delete ctrl+delete", "delete the word after"),
    (Action::DeleteToStart, "deleteToStart", "ctrl+u", "delete to the start of the line"),
    (Action::DeleteToEnd, "deleteToEnd", "ctrl+k", "delete to the end of the line"),
    (Action::Yank, "yank", "ctrl+y", "insert what was deleted last"),
    (Action::YankOlder, "yankOlder", "alt+y", "then: what was deleted before that"),
    // Older terminals send the same for all of these, and it arrives as Ctrl+7.
    (
        Action::Undo,
        "undo",
        if cfg!(windows) { "ctrl+z ctrl+-" } else { "ctrl+- ctrl+_ ctrl+/ ctrl+7" },
        "undo",
    ),
];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct Key {
    code: KeyCode,
    modifiers: KeyModifiers,
}

impl Key {
    /// Different terminals report the same key in different ways.
    fn from_event(event: &KeyEvent) -> Self {
        let known = KeyModifiers::CONTROL | KeyModifiers::ALT | KeyModifiers::SHIFT;
        let mut modifiers = event.modifiers & known;
        let code = match event.code {
            KeyCode::BackTab => {
                modifiers |= KeyModifiers::SHIFT;
                KeyCode::Tab
            }
            KeyCode::Char(c) => {
                if c.is_uppercase() {
                    modifiers |= KeyModifiers::SHIFT;
                } else if !c.is_alphabetic() {
                    // Whether shift is needed for a sign depends on the keyboard.
                    modifiers -= KeyModifiers::SHIFT;
                }
                KeyCode::Char(c.to_lowercase().next().unwrap_or(c))
            }
            code => code,
        };
        Self { code, modifiers }
    }

    /// Reads a name like `ctrl+shift+x`.
    fn parse(name: &str) -> Option<Self> {
        let mut modifiers = KeyModifiers::NONE;
        let mut rest = name.trim();
        while let Some((modifier, key)) = rest.split_once('+').filter(|(_, key)| !key.is_empty()) {
            modifiers |= match modifier.trim().to_lowercase().as_str() {
                "ctrl" | "control" => KeyModifiers::CONTROL,
                "alt" | "option" | "meta" => KeyModifiers::ALT,
                "shift" => KeyModifiers::SHIFT,
                _ => return None,
            };
            rest = key;
        }
        let code = match rest.trim().to_lowercase().as_str() {
            "enter" | "return" => KeyCode::Enter,
            "escape" | "esc" => KeyCode::Esc,
            "tab" => KeyCode::Tab,
            "space" => KeyCode::Char(' '),
            "backspace" => KeyCode::Backspace,
            "delete" | "del" => KeyCode::Delete,
            "insert" => KeyCode::Insert,
            "home" => KeyCode::Home,
            "end" => KeyCode::End,
            "pageup" => KeyCode::PageUp,
            "pagedown" => KeyCode::PageDown,
            "up" => KeyCode::Up,
            "down" => KeyCode::Down,
            "left" => KeyCode::Left,
            "right" => KeyCode::Right,
            name => {
                let mut chars = name.chars();
                match (chars.next()?, chars.as_str()) {
                    (c, "") => KeyCode::Char(c),
                    ('f', number) => KeyCode::F(number.parse().ok()?),
                    _ => return None,
                }
            }
        };
        Some(Self { code, modifiers })
    }
}

/// Which key does what.
pub struct Keys {
    actions: HashMap<Key, Action>,
    /// The first key of every action, to mention it.
    names: HashMap<Action, String>,
}

impl Keys {
    /// Takes the usual keys, changed by the settings. Also returns what is wrong there.
    pub fn new(settings: &BTreeMap<String, KeyList>) -> (Self, Vec<String>) {
        let mut keys = Self { actions: HashMap::new(), names: HashMap::new() };
        let mut problems = Vec::new();
        for name in settings.keys() {
            if !ACTIONS.iter().any(|(_, known, ..)| known == name) {
                problems.push(format!("Settings: there is no key action \"{name}\"."));
            }
        }
        // Keys from the settings win over the usual keys of other actions.
        for own in [false, true] {
            for (action, name, usual, _) in ACTIONS {
                let wanted: Option<Vec<&str>> = settings.get(*name).map(|keys| match keys {
                    KeyList::One(key) => vec![key.as_str()],
                    KeyList::Several(list) => list.iter().map(String::as_str).collect(),
                });
                // Without any that works, the usual ones stay. An empty list switches it off.
                let works = |keys: &Vec<&str>| {
                    keys.is_empty() || keys.iter().any(|key| Key::parse(key).is_some())
                };
                let stays = !wanted.as_ref().is_some_and(works);
                let mut list = wanted.unwrap_or_default();
                if !own {
                    let usual = usual.split(' ').filter(|key| !key.is_empty() && stays);
                    list = usual.collect();
                }
                for key in list {
                    match Key::parse(key) {
                        Some(parsed) => {
                            keys.actions.insert(parsed, *action);
                            keys.names.entry(*action).or_insert_with(|| key.to_lowercase());
                        }
                        None => problems.push(format!(
                            "Settings: \"{key}\" is not a key, so \"{name}\" is not on it."
                        )),
                    }
                }
            }
        }
        (keys, problems)
    }

    pub fn action(&self, event: &KeyEvent) -> Option<Action> {
        self.actions.get(&Key::from_event(event)).copied()
    }

    /// The key for an action, as it is written in a hint.
    pub fn name(&self, action: Action) -> &str {
        match self.names.get(&action).map_or("", String::as_str) {
            "escape" => "esc",
            name => name,
        }
    }

    /// All keys for an action.
    pub fn all(&self, action: Action, usual: &str, settings: &BTreeMap<String, KeyList>) -> String {
        let name = ACTIONS.iter().find(|(known, ..)| *known == action).map_or("", |one| one.1);
        match settings.get(name) {
            Some(KeyList::One(key)) => key.clone(),
            Some(KeyList::Several(list)) => list.join(", "),
            None => usual.replace(' ', ", "),
        }
    }
}

/// The text that a key stands for, if it is not a command.
pub fn typed(event: &KeyEvent) -> Option<char> {
    let KeyCode::Char(c) = event.code else { return None };
    let commands = event.modifiers & (KeyModifiers::CONTROL | KeyModifiers::ALT);
    // AltGr is reported as both together.
    let is_text = commands.is_empty() || commands == KeyModifiers::CONTROL | KeyModifiers::ALT;
    is_text.then_some(c)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn event(code: KeyCode, modifiers: KeyModifiers) -> KeyEvent {
        KeyEvent::new(code, modifiers)
    }

    #[test]
    fn every_action_has_a_name_and_its_own_keys() {
        let (keys, problems) = Keys::new(&BTreeMap::new());
        assert_eq!(problems, Vec::<String>::new());
        let mut names: Vec<&str> = ACTIONS.iter().map(|(_, name, ..)| *name).collect();
        names.sort_unstable();
        names.dedup();
        assert_eq!(names.len(), ACTIONS.len());
        let count: usize =
            ACTIONS.iter().map(|(_, _, usual, _)| usual.split_whitespace().count()).sum();
        assert_eq!(keys.actions.len(), count, "no key has two meanings");
    }

    #[test]
    fn keys_are_recognized_in_all_their_forms() {
        let (keys, _) = Keys::new(&BTreeMap::new());
        let action = |code, modifiers| keys.action(&event(code, modifiers));
        assert_eq!(action(KeyCode::BackTab, KeyModifiers::NONE), Some(Action::Mode));
        assert_eq!(action(KeyCode::Tab, KeyModifiers::SHIFT), Some(Action::Mode));
        assert_eq!(action(KeyCode::Char('o'), KeyModifiers::CONTROL), Some(Action::Details));
        assert_eq!(action(KeyCode::Enter, KeyModifiers::ALT), Some(Action::Queue));
        assert_eq!(action(KeyCode::Char('O'), KeyModifiers::SHIFT), None);
        assert_eq!(typed(&event(KeyCode::Char('O'), KeyModifiers::SHIFT)), Some('O'));
        let alt_gr = KeyModifiers::CONTROL | KeyModifiers::ALT;
        assert_eq!(typed(&event(KeyCode::Char('@'), alt_gr)), Some('@'));
        assert_eq!(typed(&event(KeyCode::Char('x'), KeyModifiers::ALT)), None);
        assert_eq!(Key::parse("ctrl++").unwrap().code, KeyCode::Char('+'));
        assert_eq!(Key::parse("F12").unwrap().code, KeyCode::F(12));
    }

    #[test]
    fn the_settings_can_move_keys() {
        let settings = serde_json::from_value(serde_json::json!({
            "details": "ctrl+t",
            "queue": [],
            "model": ["f2", "ctrl+o"],
            "dance": "x",
            "undo": "hyper+x",
            "send": ["cmd+enter"],
            "history": ["cmd+r", "f3"],
        }))
        .unwrap();
        let (keys, problems) = Keys::new(&settings);
        assert_eq!(problems.len(), 4, "{problems:?}");
        let expected = "Settings: \"cmd+enter\" is not a key, so \"send\" is not on it.";
        assert!(problems.contains(&expected.to_owned()), "{problems:?}");
        // The usual key stays if none of the others exists.
        let enter = event(KeyCode::Enter, KeyModifiers::NONE);
        assert_eq!(keys.action(&enter), Some(Action::Send));
        assert_eq!(keys.name(Action::History), "f3");
        let ctrl = |c| keys.action(&event(KeyCode::Char(c), KeyModifiers::CONTROL));
        assert_eq!((ctrl('t'), ctrl('o')), (Some(Action::Details), Some(Action::Model)));
        assert_eq!((ctrl('q'), ctrl('p')), (None, None));
        assert_eq!(keys.name(Action::Details), "ctrl+t");
        assert_eq!(keys.name(Action::Stop), "esc");
        assert_eq!(keys.name(Action::Queue), "");
    }
}
