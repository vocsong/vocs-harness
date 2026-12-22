//! Lists to choose from: for approvals, questions and pickers.

use std::collections::BTreeSet;

use crossterm::event::KeyEvent;

use super::{
    editor::Editor,
    keys::{Action, typed},
    text::{ACCENT, BOLD, DIM, Line, PLAIN, tidy, width as width_of},
};

/// How many choices a list shows at once.
const ROWS: usize = 12;

pub struct Choice {
    pub label: String,
    /// More about it.
    pub detail: String,
    /// The user can write something with it.
    pub takes_text: bool,
}

impl Choice {
    pub fn new(label: impl Into<String>, detail: impl Into<String>) -> Self {
        Self { label: label.into(), detail: detail.into(), takes_text: false }
    }

    pub fn with_text(label: impl Into<String>) -> Self {
        Self { takes_text: true, ..Self::new(label, "") }
    }
}

/// What a key did.
#[derive(Debug, PartialEq)]
pub enum Reply {
    Open,
    /// These choices, and what the user wrote.
    Chosen(Vec<usize>, String),
    Cancelled,
    /// Left or right was pressed on a choice.
    Turned(isize),
}

/// Lines that depend on the width.
pub type Body = Box<dyn Fn(usize) -> Vec<Line> + Send>;

pub struct Menu {
    title: Line,
    body: Option<Body>,
    /// What belongs to the body, but has to be visible at all times.
    note: Line,
    choices: Vec<Choice>,
    /// The choices that match the filter.
    shown: Vec<usize>,
    /// The place in `shown` that the cursor is at.
    at: usize,
    filter: Option<Editor>,
    /// The choices that are ticked, if there can be several.
    ticked: Option<BTreeSet<usize>>,
    /// The first choice means yes and the last one no, so that `y` and `n` choose them.
    confirms: bool,
    text: Editor,
    pub hint: String,
    /// The first line of the body that is visible.
    top: usize,
    /// How the body was drawn: its lines, and how many of them fit.
    drawn: (usize, usize),
    width: usize,
}

impl Menu {
    pub fn new(title: impl Into<Line>, choices: Vec<Choice>) -> Self {
        Self {
            title: title.into(),
            body: None,
            note: Line::default(),
            shown: (0..choices.len()).collect(),
            choices,
            at: 0,
            filter: None,
            ticked: None,
            confirms: false,
            text: Editor::default(),
            hint: String::new(),
            top: 0,
            drawn: (0, 0),
            width: 80,
        }
    }

    pub fn body(mut self, body: Body) -> Self {
        self.body = Some(body);
        self
    }

    pub fn note(mut self, note: Line) -> Self {
        self.note = note;
        self
    }

    /// `y` chooses the first choice, and `n` the last one. If that takes text, it only goes there.
    pub fn confirms(mut self) -> Self {
        self.confirms = true;
        self
    }

    /// Typing narrows the list down.
    pub fn searchable(mut self) -> Self {
        self.filter = Some(Editor::default());
        self
    }

    pub fn multiple(mut self) -> Self {
        self.ticked = Some(BTreeSet::new());
        self
    }

    /// Begins with a text in the field.
    pub fn text(mut self, text: &str) -> Self {
        self.text.insert(text);
        self
    }

    /// Begins at a certain choice.
    pub fn at(mut self, choice: usize) -> Self {
        self.at = choice.min(self.shown.len().saturating_sub(1));
        self
    }

    pub fn hint(mut self, hint: impl Into<String>) -> Self {
        self.hint = hint.into();
        self
    }

    /// The choice that the cursor is at.
    pub fn current(&self) -> Option<usize> {
        self.shown.get(self.at).copied()
    }

    /// Whether typed text goes into the field of a choice.
    fn writes(&self) -> bool {
        self.choices.is_empty()
            || self.current().is_some_and(|choice| self.choices[choice].takes_text)
    }

    fn choose(&self) -> Reply {
        let text =
            if self.writes() { self.text.written().text.trim().to_owned() } else { String::new() };
        let current = self.current();
        let mut chosen: Vec<usize> = match &self.ticked {
            Some(ticked) if !ticked.is_empty() => {
                let mut ticked = ticked.clone();
                // Whoever writes something wants to say it.
                ticked.extend(current.filter(|_| !text.is_empty()));
                ticked.into_iter().collect()
            }
            _ => current.into_iter().collect(),
        };
        if self.choices.is_empty() {
            chosen.clear();
        } else if chosen.is_empty() {
            return Reply::Open;
        }
        Reply::Chosen(chosen, text)
    }

    fn move_by(&mut self, by: isize) {
        let count = self.shown.len().max(1) as isize;
        self.at = (self.at as isize + by).rem_euclid(count) as usize;
    }

    fn page(&mut self, by: isize) {
        let (lines, room) = self.drawn;
        if lines > room {
            let step = room.saturating_sub(1).max(1) as isize * by;
            self.top = self.top.saturating_add_signed(step).min(lines - room);
        } else {
            let last = self.shown.len().saturating_sub(1);
            self.at = self.at.saturating_add_signed(by * (ROWS as isize - 1)).min(last);
        }
    }

    fn update_filter(&mut self) {
        let Some(filter) = &self.filter else { return };
        let words: Vec<String> =
            filter.text().to_lowercase().split_whitespace().map(str::to_owned).collect();
        let matches = |choice: &Choice| {
            let text = format!("{} {}", choice.label, choice.detail).to_lowercase();
            words.iter().all(|word| text.contains(word.as_str()))
        };
        self.shown = (0..self.choices.len()).filter(|at| matches(&self.choices[*at])).collect();
        self.at = 0;
    }

    pub fn key(&mut self, event: &KeyEvent, action: Option<Action>) -> Reply {
        match action {
            Some(Action::Stop | Action::Cancel) => return Reply::Cancelled,
            Some(Action::Send) => return self.choose(),
            Some(Action::Up) => self.move_by(-1),
            Some(Action::Down | Action::Complete) => self.move_by(1),
            Some(Action::PageUp) => self.page(-1),
            Some(Action::PageDown) => self.page(1),
            Some(action) if self.writes() => {
                self.text.act(action, self.width);
            }
            Some(action @ (Action::Left | Action::Right))
                if self.filter.as_ref().is_none_or(Editor::is_empty) =>
            {
                return Reply::Turned(if action == Action::Left { -1 } else { 1 });
            }
            Some(Action::NewLine) => {}
            Some(action) => {
                if let Some(filter) = &mut self.filter
                    && filter.act(action, self.width)
                {
                    self.update_filter();
                }
            }
            None => {
                if let Some(c) = typed(event) {
                    return self.type_in(c);
                }
            }
        }
        Reply::Open
    }

    fn type_in(&mut self, c: char) -> Reply {
        if !self.writes() && self.filter.is_none() {
            let number = c.to_digit(10).and_then(|digit| (digit as usize).checked_sub(1));
            if let Some(choice) = number.filter(|number| *number < self.shown.len()) {
                self.at = choice;
                if self.writes() {
                    return Reply::Open;
                }
                if self.ticked.is_none() {
                    return self.choose();
                }
                self.tick();
                return Reply::Open;
            }
            if c == ' ' {
                self.tick();
                return Reply::Open;
            }
            if self.confirms {
                match c.to_ascii_lowercase() {
                    'y' => {
                        self.at = 0;
                        return self.choose();
                    }
                    'n' => {
                        self.at = self.shown.len().saturating_sub(1);
                        if !self.writes() {
                            return self.choose();
                        }
                    }
                    _ => {}
                }
                return Reply::Open;
            }
        }
        self.insert(c.encode_utf8(&mut [0; 4]));
        Reply::Open
    }

    fn tick(&mut self) {
        let current = self.current();
        if let (Some(ticked), Some(current)) = (&mut self.ticked, current)
            && !ticked.remove(&current)
        {
            ticked.insert(current);
        }
    }

    /// Takes typed or pasted text. This never chooses anything by itself.
    pub fn insert(&mut self, text: &str) {
        if !self.writes() {
            if let Some(filter) = &mut self.filter {
                filter.insert(text.lines().next().unwrap_or_default());
                self.update_filter();
                return;
            }
            // The only place where text makes sense.
            let field = self.shown.iter().position(|choice| self.choices[*choice].takes_text);
            match field {
                Some(field) => self.at = field,
                None => return,
            }
        }
        self.text.insert(text);
    }

    // Drawing ------------------------------------------------------------------------------------

    /// The menu as it fits into the space, and where the cursor is.
    pub fn view(&mut self, width: usize, height: usize) -> (Vec<Line>, Option<(usize, usize)>) {
        self.width = width.saturating_sub(5);
        let mut cursor = None;
        let mut lines = self.title.wrap(width, &Line::default());
        let mut end = Vec::new();
        if let Some(filter) = &self.filter {
            let (field, (_, column)) = filter.view(width.saturating_sub(2), 1, 0);
            let mut line = Line::new("/ ", DIM);
            line.append(field.into_iter().next().unwrap_or_default());
            if filter.is_empty() {
                line.push("type to search", DIM);
            }
            cursor = Some((end.len(), column + 2));
            end.push(line);
            let room = height.saturating_sub(lines.len() + 3).clamp(3, ROWS);
            end.extend(self.list(width, room));
        } else {
            self.numbered(width, &mut end, &mut cursor);
        }
        if !self.hint.is_empty() {
            end.push(Line::default());
            let lines = self.hint.lines().map(|line| Line::new(line, DIM));
            end.extend(lines.flat_map(|line| line.wrap(width, &Line::default())));
        }
        let mut note = Vec::new();
        if !self.note.is_empty() {
            note.push(Line::default());
            note.extend(self.note.wrap(width, &Line::default()));
        }

        if let Some(body) = &self.body {
            let all = body(width);
            if !all.is_empty() {
                lines.push(Line::default());
            }
            let around = lines.len() + note.len() + end.len() + 1;
            let room = height.saturating_sub(around).max(3);
            let cut = all.len() > room;
            let room = if cut { room - 1 } else { room };
            self.drawn = (all.len(), room);
            self.top = self.top.min(all.len().saturating_sub(room));
            lines.extend(all.iter().skip(self.top).take(room).cloned());
            if cut {
                let last = self.top + room;
                let text = format!(
                    "  … lines {}-{last} of {} (page up and page down)",
                    self.top + 1,
                    all.len()
                );
                lines.push(Line::new(text, ACCENT));
            }
        }
        lines.extend(note);
        if !end.is_empty() {
            lines.push(Line::default());
        }
        let above = lines.len();
        lines.extend(end);
        (lines, cursor.map(|(row, column)| (row + above, column)))
    }

    /// Rows of a list that can be long.
    fn list(&self, width: usize, room: usize) -> Vec<Line> {
        if self.shown.is_empty() {
            return vec![Line::new("  Nothing matches.", DIM)];
        }
        let label = |choice: &usize| tidy(&self.choices[*choice].label).replace('\n', " ");
        let widest = self.shown.iter().map(|choice| width_of(&label(choice))).max().unwrap_or(0);
        let has_details = self.shown.iter().any(|choice| !self.choices[*choice].detail.is_empty());
        let column = if has_details { widest.min(width * 3 / 5) } else { width };
        let room = room.min(self.shown.len());
        let first = self.at.saturating_sub(room / 2).min(self.shown.len() - room);
        let rows = self.shown.iter().enumerate().skip(first).take(room);
        let mut lines: Vec<Line> = rows
            .map(|(place, choice)| {
                let is_current = place == self.at;
                let style = if is_current { ACCENT } else { PLAIN };
                let mut line = Line::new(if is_current { "› " } else { "  " }, ACCENT.bold());
                let name = Line::new(label(choice), style).cut(column);
                let gap = column.saturating_sub(name.width()) + 2;
                line.append(name);
                let detail = tidy(&self.choices[*choice].detail).replace('\n', " ");
                if !detail.is_empty() {
                    line.push(" ".repeat(gap), PLAIN);
                    line.push(detail, DIM);
                }
                line.cut(width)
            })
            .collect();
        if room < self.shown.len() {
            let place = format!("  {} of {}", self.at + 1, self.shown.len());
            lines.push(Line::new(place, DIM));
        }
        lines
    }

    /// The few choices of a question, each in full.
    fn numbered(&self, width: usize, lines: &mut Vec<Line>, cursor: &mut Option<(usize, usize)>) {
        let indent = Line::from("     ");
        let field = |lines: &mut Vec<Line>, cursor: &mut Option<(usize, usize)>, current: bool| {
            let (rows, (row, column)) = self.text.view(width.saturating_sub(5), 6, 0);
            if current {
                *cursor = Some((lines.len() + row, column + 5));
            }
            lines.extend(rows.into_iter().map(|row| {
                let mut line = indent.clone();
                line.append(row);
                line
            }));
        };
        if self.choices.is_empty() {
            let (rows, (row, column)) = self.text.view(width.saturating_sub(2), 6, 0);
            *cursor = Some((row, column + 2));
            for (index, row) in rows.into_iter().enumerate() {
                let mut line = Line::new(if index == 0 { "> " } else { "  " }, ACCENT.bold());
                line.append(row);
                lines.push(line);
            }
            return;
        }
        for (place, choice) in self.choices.iter().enumerate() {
            let is_current = place == self.at;
            let style = if is_current { ACCENT } else { PLAIN };
            let mut line = Line::new(if is_current { "› " } else { "  " }, ACCENT.bold());
            line.push(format!("{}. ", place + 1), style);
            if let Some(ticked) = self.ticked.as_ref().filter(|_| !choice.takes_text) {
                line.push(if ticked.contains(&place) { "[x] " } else { "[ ] " }, style);
            }
            line.push(tidy(&choice.label), style);
            lines.extend(line.wrap(width, &indent));
            if !choice.detail.is_empty() {
                let mut detail = indent.clone();
                detail.push(tidy(&choice.detail).replace('\n', " "), DIM);
                lines.extend(detail.wrap(width, &indent));
            }
            if choice.takes_text && (is_current || !self.text.is_empty()) {
                field(lines, cursor, is_current);
            }
        }
    }
}

impl From<String> for Line {
    fn from(text: String) -> Self {
        Self::new(text, BOLD)
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use crossterm::event::{KeyCode, KeyModifiers};

    use super::*;
    use crate::cli::tui::keys::Keys;

    impl Menu {
        fn press(&mut self, code: KeyCode) -> Reply {
            let (keys, _) = Keys::new(&BTreeMap::new());
            let event = KeyEvent::new(code, KeyModifiers::NONE);
            let action = keys.action(&event);
            self.key(&event, action)
        }

        fn write(&mut self, text: &str) {
            for c in text.chars() {
                assert_eq!(self.press(KeyCode::Char(c)), Reply::Open);
            }
        }

        fn shows(&mut self, width: usize, height: usize) -> Vec<String> {
            self.view(width, height).0.iter().map(Line::text).collect()
        }
    }

    fn approval() -> Menu {
        let choices = vec![
            Choice::new("Yes", ""),
            Choice::new("Yes, always", "Until the end"),
            Choice::with_text("No, and say why"),
        ];
        Menu::new("Go on?".to_owned(), choices).hint("esc to stop")
    }

    #[test]
    fn a_question_is_answered_with_one_key() {
        assert_eq!(
            approval().shows(40, 20),
            [
                "Go on?",
                "",
                "› 1. Yes",
                "  2. Yes, always",
                "     Until the end",
                "  3. No, and say why",
                "",
                "esc to stop"
            ]
        );
        assert_eq!(approval().press(KeyCode::Char('2')), Reply::Chosen(vec![1], String::new()));
        assert_eq!(approval().press(KeyCode::Enter), Reply::Chosen(vec![0], String::new()));
        assert_eq!(approval().press(KeyCode::Esc), Reply::Cancelled);
        assert_eq!(approval().press(KeyCode::Char('7')), Reply::Open);
        let mut menu = approval();
        menu.press(KeyCode::Up);
        assert_eq!(menu.press(KeyCode::Enter), Reply::Chosen(vec![2], String::new()));
    }

    #[test]
    fn a_confirmation_knows_yes_and_no() {
        let mut menu = approval().confirms().note(Line::from("This changes much."));
        assert_eq!(menu.shows(40, 20)[..4], ["Go on?", "", "This changes much.", ""]);
        menu.write("abc");
        assert_eq!(menu.current(), Some(0), "other letters mean nothing");
        menu.write("n");
        assert_eq!(menu.current(), Some(2));
        menu.write("yes, but not now");
        let (reply, text) = (vec![2], "yes, but not now".to_owned());
        assert_eq!(menu.press(KeyCode::Enter), Reply::Chosen(reply, text));
        assert_eq!(
            approval().confirms().press(KeyCode::Char('y')),
            Reply::Chosen(vec![0], String::new())
        );
    }

    #[test]
    fn text_goes_to_the_choice_that_takes_it() {
        let mut menu = approval();
        menu.write("use 2 spaces");
        let (lines, cursor) = menu.view(40, 20);
        assert_eq!(lines[6].text(), "     use 2 spaces");
        assert_eq!(cursor, Some((6, 17)));
        assert_eq!(menu.press(KeyCode::Enter), Reply::Chosen(vec![2], "use 2 spaces".into()));
        // Pasting something never answers a question.
        let mut menu = approval();
        menu.insert("1\n");
        assert_eq!(menu.current(), Some(2));
        let mut menu = Menu::new("?".to_owned(), vec![Choice::new("a", "")]);
        menu.insert("1\n");
        assert_eq!(menu.current(), Some(0));
        // Without choices there is only the text.
        let mut menu = Menu::new("Name?".to_owned(), Vec::new());
        menu.write("1 two");
        assert_eq!(menu.shows(40, 9), ["Name?", "", "> 1 two"]);
        assert_eq!(menu.press(KeyCode::Enter), Reply::Chosen(vec![], "1 two".into()));
    }

    #[test]
    fn several_choices_can_be_ticked() {
        let choices = || vec![Choice::new("a", ""), Choice::new("b", ""), Choice::with_text("c")];
        let mut menu = Menu::new("?".to_owned(), choices()).multiple();
        menu.press(KeyCode::Char(' '));
        menu.press(KeyCode::Char('2'));
        assert_eq!(menu.shows(40, 9)[2..4], ["  1. [x] a", "› 2. [x] b"]);
        menu.press(KeyCode::Char('2'));
        menu.press(KeyCode::Down);
        menu.write("d 1");
        assert_eq!(menu.press(KeyCode::Enter), Reply::Chosen(vec![0, 2], "d 1".into()));
        let mut menu = Menu::new("?".to_owned(), choices()).multiple();
        menu.press(KeyCode::Down);
        assert_eq!(menu.press(KeyCode::Enter), Reply::Chosen(vec![1], String::new()));
    }

    #[test]
    fn long_lists_are_searched() {
        let choices: Vec<Choice> =
            (1..=40).map(|number| Choice::new(format!("model {number}"), "fast")).collect();
        let mut menu = Menu::new("Model".to_owned(), choices).searchable().at(20);
        let lines = menu.shows(40, 40);
        assert_eq!((lines.len(), lines[2].as_str()), (16, "/ type to search"));
        assert_eq!(lines[9], "› model 21  fast");
        assert_eq!(lines[15], "  21 of 40");
        assert_eq!(menu.press(KeyCode::Right), Reply::Turned(1));
        menu.write("4 mod");
        assert_eq!(
            menu.shows(40, 40)[3..],
            [
                "› model 4   fast",
                "  model 14  fast",
                "  model 24  fast",
                "  model 34  fast",
                "  model 40  fast"
            ]
        );
        assert_eq!(menu.press(KeyCode::Down), Reply::Open);
        assert_eq!(menu.press(KeyCode::Enter), Reply::Chosen(vec![13], String::new()));
        menu.write("x");
        assert_eq!(menu.press(KeyCode::Enter), Reply::Open, "nothing to choose");
    }

    #[test]
    fn a_long_body_can_be_scrolled() {
        let body = |_| (1..=30).map(|number| Line::from(format!("{number}").as_str())).collect();
        let mut menu = approval().body(Box::new(body));
        let lines = menu.shows(40, 20);
        assert_eq!(lines.len(), 20);
        assert_eq!(lines[1..4], ["", "1", "2"]);
        assert_eq!(lines[12], "  … lines 1-10 of 30 (page up and page down)");
        for _ in 0..5 {
            menu.press(KeyCode::PageDown);
        }
        assert_eq!(
            menu.shows(40, 20)[11..13],
            ["30", "  … lines 21-30 of 30 (page up and page down)"]
        );
        menu.press(KeyCode::PageUp);
        assert_eq!(menu.shows(40, 20)[2], "12");
        assert!(menu.shows(40, 8).contains(&"› 1. Yes".to_owned()));
    }
}
