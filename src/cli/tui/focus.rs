//! Who gets the keys while the agent asks something: the question, or the field for the next message.
//!
//! A question can come while somebody writes. Then no key may approve anything by accident, and none
//! may send what was meant as an answer. What only goes to a choice counts from the first moment, or
//! the next key would answer with another one.

use std::time::{Duration, Instant};

use crossterm::event::{KeyCode, KeyEvent};

use super::{
    keys::{Action, typed},
    menu::Menu,
};

/// People pause between words, and go on without looking at the screen.
const PAUSE: Duration = Duration::from_millis(1000);
/// Nobody has read a question sooner than this.
pub const SEEN: Duration = Duration::from_millis(250);

/// What a key is for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Press {
    /// It answers, or sends what is in the field.
    Enter,
    /// It goes to a choice, or shows more of the question.
    Look,
    /// A letter or number that stands for a choice. More can follow, and then it is text.
    Name(char),
    /// It writes or changes a text.
    Write,
    Other,
}

impl Press {
    /// `before` is what was typed for the question so far.
    pub fn of(key: &KeyEvent, action: Option<Action>, menu: &Menu, before: &str) -> Self {
        let is_enter = key.code == KeyCode::Enter && key.modifiers.is_empty();
        match action {
            Some(Action::Send | Action::Queue) => Self::Enter,
            // It answers a question, whatever else it does in the field.
            _ if is_enter => Self::Enter,
            Some(
                Action::Up | Action::Down | Action::Complete | Action::PageUp | Action::PageDown,
            ) => Self::Look,
            Some(
                Action::NewLine
                | Action::Left
                | Action::Right
                | Action::WordLeft
                | Action::WordRight
                | Action::LineStart
                | Action::LineEnd
                | Action::DeleteBack
                | Action::DeleteForward
                | Action::DeleteWordBack
                | Action::DeleteWord
                | Action::DeleteToStart
                | Action::DeleteToEnd
                | Action::Yank
                | Action::YankOlder
                | Action::Undo,
            ) => Self::Write,
            Some(_) => Self::Other,
            None => match typed(key) {
                Some(c) if menu.is_name(&format!("{before}{c}")) => Self::Name(c),
                Some(_) => Self::Write,
                None => Self::Other,
            },
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Owner {
    Question,
    Field,
    /// It came too soon to be meant for what is on the screen now.
    Nobody,
}

/// Follows who has the keys, as long as there are questions.
#[derive(Debug, Default)]
pub struct Focus {
    /// When the text in the field changed last.
    written: Option<Instant>,
    /// Since when the question has the keys. Until then, the field has them.
    asked: Option<Instant>,
    /// When the user answered a question last.
    answered: Option<Instant>,
    /// This question came right after the answer to another one, so nobody is busy with the field.
    follows: bool,
    /// The user deals with this question already.
    engaged: bool,
    /// When the field took the keys back from the question.
    back: Option<Instant>,
    /// What went to the question so early that it may have been meant for the field.
    early: String,
}

impl Focus {
    /// The text in the field has changed.
    pub fn wrote(&mut self, now: Instant) {
        self.written = Some(now);
    }

    /// The user has answered the question.
    pub fn answered(&mut self, now: Instant) {
        self.answered = Some(now);
    }

    /// Another question comes next, or none.
    pub fn next(&mut self) {
        (self.asked, self.back) = (None, None);
    }

    /// What was typed for the question so far, as long as it may be for the field.
    pub fn early(&self) -> &str {
        &self.early
    }

    pub fn take_early(&mut self) -> String {
        std::mem::take(&mut self.early)
    }

    /// Whether the question has the keys. It waits until whoever is writing makes a pause.
    /// `has_text` is about the field.
    pub fn is_asked(&mut self, has_text: bool, now: Instant) -> bool {
        let is_writing = has_text && since(self.written, now).is_some_and(|time| time < PAUSE);
        if self.asked.is_none() && !is_writing {
            self.asked = Some(now);
            self.follows = since(self.answered, now).is_some_and(|time| time < PAUSE);
            self.engaged = self.follows;
            self.back = None;
            self.early.clear();
        }
        self.asked.is_some()
    }

    /// Who gets a key while there is a question.
    pub fn owner(&mut self, press: Press, has_text: bool, now: Instant) -> Owner {
        if !self.is_asked(has_text, now) {
            let is_new = since(self.back, now).is_some_and(|time| time < PAUSE);
            return if press == Press::Enter && is_new { Owner::Nobody } else { Owner::Field };
        }
        let seen = if has_text && !self.follows { PAUSE } else { SEEN };
        let is_early = since(self.asked, now).is_some_and(|time| time < seen);
        match press {
            Press::Enter if is_early => {
                self.early.clear();
                return Owner::Nobody;
            }
            Press::Look => self.engaged = true,
            Press::Name(c) if is_early && !self.engaged => self.early.push(c),
            // Whoever goes on writing means the field. The question waits for the next pause.
            Press::Write if is_early && !self.engaged => {
                self.asked = None;
                self.back = Some(now);
                self.written = Some(now);
                return Owner::Field;
            }
            _ => {}
        }
        Owner::Question
    }

    /// When a question that waits gets the keys.
    pub fn due(&self) -> Option<Instant> {
        self.written.filter(|_| self.asked.is_none()).map(|written| written + PAUSE)
    }
}

fn since(moment: Option<Instant>, now: Instant) -> Option<Duration> {
    moment.map(|moment| now.saturating_duration_since(moment))
}

#[cfg(test)]
mod tests {
    use crossterm::event::KeyModifiers;

    use super::{
        super::{keys::Keys, menu::Choice},
        Owner::{Field, Nobody, Question},
        *,
    };

    /// Lets time pass as it likes.
    struct Clock {
        focus: Focus,
        begin: Instant,
        has_text: bool,
    }

    impl Clock {
        /// A question comes at 0 ms. If there is a text in the field, it was written long ago.
        fn new(has_text: bool) -> Self {
            let begin = Instant::now() + Duration::from_secs(60);
            let mut focus = Focus::default();
            focus.wrote(begin.checked_sub(Duration::from_secs(9)).unwrap());
            assert!(focus.is_asked(has_text, begin));
            Self { focus, begin, has_text }
        }

        fn at(&self, ms: u64) -> Instant {
            self.begin + Duration::from_millis(ms)
        }

        /// Who gets each of these keys.
        fn owners(&mut self, presses: &[(u64, Press)]) -> Vec<Owner> {
            let owners = presses.iter().map(|(ms, press)| {
                let now = self.at(*ms);
                let owner = self.focus.owner(*press, self.has_text, now);
                if owner == Field && *press != Press::Enter {
                    self.focus.wrote(now);
                    self.has_text = true;
                }
                owner
            });
            owners.collect()
        }
    }

    #[test]
    fn enter_counts_once_the_question_was_there_for_a_while() {
        let keys = [(0, Press::Enter), (200, Press::Enter), (260, Press::Enter)];
        assert_eq!(Clock::new(false).owners(&keys), [Nobody, Nobody, Question]);
        // Whoever has begun a text may be about to send it.
        let keys = [(260, Press::Enter), (990, Press::Enter), (1010, Press::Enter)];
        assert_eq!(Clock::new(true).owners(&keys), [Nobody, Nobody, Question]);
    }

    #[test]
    fn a_choice_counts_from_the_first_moment() {
        for has_text in [false, true] {
            let mut clock = Clock::new(has_text);
            let keys = [(10, Press::Look), (820, Press::Look), (1020, Press::Enter)];
            assert_eq!(clock.owners(&keys), [Question; 3]);
        }
        let keys = [(700, Press::Name('y')), (850, Press::Enter), (1100, Press::Enter)];
        assert_eq!(Clock::new(true).owners(&keys), [Question, Nobody, Question]);
        // After that, words are for the question as well.
        let keys = [(700, Press::Look), (800, Press::Write), (1010, Press::Enter)];
        assert_eq!(Clock::new(true).owners(&keys), [Question; 3]);
    }

    #[test]
    fn whoever_goes_on_writing_means_the_field() {
        let mut clock = Clock::new(true);
        let keys = [(700, Press::Name('y')), (750, Press::Name('e')), (800, Press::Write)];
        assert_eq!(clock.owners(&keys), [Question, Question, Field]);
        assert_eq!(clock.focus.take_early(), "ye");
        // It could still be an answer, so nothing is sent yet.
        assert_eq!(clock.owners(&[(1000, Press::Enter)]), [Nobody]);
        let keys = [(1100, Press::Write), (1700, Press::Write), (1850, Press::Enter)];
        assert_eq!(clock.owners(&keys), [Field; 3]);
        // The question is back after a pause, and nothing from before counts.
        assert_eq!(clock.focus.due(), Some(clock.at(2700)));
        assert!(!clock.focus.is_asked(true, clock.at(2690)));
        assert!(clock.focus.is_asked(true, clock.at(2710)));
        assert_eq!(clock.owners(&[(2800, Press::Enter)]), [Nobody]);
        // The same with the first letter of a new message.
        let keys = [(100, Press::Write), (500, Press::Enter), (1090, Press::Write)];
        assert_eq!(Clock::new(false).owners(&keys), [Field, Nobody, Field]);
        assert_eq!(Clock::new(false).owners(&[(300, Press::Write)]), [Question]);
    }

    #[test]
    fn a_question_that_comes_while_somebody_writes_waits() {
        let mut clock = Clock::new(true);
        clock.focus.next();
        clock.focus.wrote(clock.at(0));
        let keys = [(300, Press::Look), (900, Press::Write), (1000, Press::Enter)];
        assert_eq!(clock.owners(&keys), [Field; 3]);
        assert!(!clock.focus.is_asked(true, clock.at(1890)));
        assert!(clock.focus.is_asked(true, clock.at(1910)));
    }

    /// The agent asks everything about one reply in a row.
    #[test]
    fn the_next_question_gets_the_keys_at_once() {
        let mut clock = Clock::new(true);
        clock.focus.answered(clock.at(2000));
        clock.focus.next();
        assert!(clock.focus.is_asked(true, clock.at(2010)));
        let keys = [
            (2050, Press::Name('y')),
            (2100, Press::Enter),
            (2150, Press::Write),
            (2200, Press::Enter),
            (2300, Press::Enter),
        ];
        assert_eq!(clock.owners(&keys), [Question, Nobody, Question, Nobody, Question]);
        assert_eq!(clock.focus.early(), "");
        // Much later, somebody may be back at the field.
        clock.focus.answered(clock.at(3000));
        clock.focus.next();
        assert!(clock.focus.is_asked(true, clock.at(9000)));
        assert_eq!(clock.owners(&[(9400, Press::Write)]), [Field]);
    }

    #[test]
    fn keys_are_told_apart() {
        let (keys, _) = Keys::new(&std::collections::BTreeMap::new());
        let choices = vec![Choice::new("Yes", ""), Choice::with_text("No, and say why")];
        let menu = Menu::new("Go on?".to_owned(), choices).confirms();
        let press = |code: KeyCode, before: &str| {
            let key = KeyEvent::new(code, KeyModifiers::NONE);
            Press::of(&key, keys.action(&key), &menu, before)
        };
        for (code, expected) in [
            (KeyCode::Enter, Press::Enter),
            (KeyCode::Up, Press::Look),
            (KeyCode::Tab, Press::Look),
            (KeyCode::Backspace, Press::Write),
            (KeyCode::Esc, Press::Other),
            (KeyCode::F(9), Press::Other),
            (KeyCode::Char('x'), Press::Write),
        ] {
            assert_eq!(press(code, ""), expected, "{code:?}");
        }
        for (before, c, is_name) in [
            ("", 'y', true),
            ("y", 'e', true),
            ("yes", 't', false),
            ("", 'n', true),
            ("n", 'o', true),
            ("no", 'w', false),
            ("", '2', true),
            ("", '7', false),
        ] {
            let expected = if is_name { Press::Name(c) } else { Press::Write };
            assert_eq!(press(KeyCode::Char(c), before), expected, "{before}{c}");
        }
        // Enter answers also if it begins a new line in the field.
        let enter = KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE);
        assert_eq!(Press::of(&enter, Some(Action::NewLine), &menu, ""), Press::Enter);
    }
}
