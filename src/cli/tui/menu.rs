//! Lists to choose from: for approvals, questions and pickers.

use std::collections::BTreeSet;

use crossterm::event::{KeyCode, KeyEvent};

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
    /// The same before what is in `typed` ticked some.
    before: BTreeSet<usize>,
    /// The first choice means yes and the last one no, so that these words stand for them.
    confirms: bool,
    text: Editor,
    /// What was typed since the last other key and is not in a field.
    typed: String,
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
            before: BTreeSet::new(),
            confirms: false,
            text: Editor::default(),
            typed: String::new(),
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

    /// The first choice is a yes, and the last one a no.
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
        let mut text =
            if self.writes() { self.text.written().text.trim().to_owned() } else { String::new() };
        // The choice itself says that already.
        if self.confirms && matches!(text.to_lowercase().as_str(), "n" | "no") {
            text.clear();
        }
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
        // Enter answers, whatever it does in the field for prompts.
        let is_enter = event.code == KeyCode::Enter && event.modifiers.is_empty();
        let action = if is_enter { Some(Action::Send) } else { action };
        let Some(action) = action else {
            if let Some(c) = typed(event) {
                self.type_in(c);
            }
            return Reply::Open;
        };
        let typed = std::mem::take(&mut self.typed);
        match action {
            Action::Stop | Action::Cancel => return Reply::Cancelled,
            // This ends a line that was meant for something else.
            Action::Send
                if self.ticked.is_none() && !typed.is_empty() && self.named(&typed).is_none() => {}
            Action::Send => return self.choose(),
            Action::Up => self.move_by(-1),
            Action::Down | Action::Complete => self.move_by(1),
            Action::PageUp => self.page(-1),
            Action::PageDown => self.page(1),
            action if self.writes() => {
                self.text.act(action, self.width);
            }
            Action::Left | Action::Right if self.filter.as_ref().is_none_or(Editor::is_empty) => {
                return Reply::Turned(if action == Action::Left { -1 } else { 1 });
            }
            Action::NewLine => {}
            action => {
                if let Some(filter) = &mut self.filter
                    && filter.act(action, self.width)
                {
                    self.update_filter();
                }
            }
        }
        Reply::Open
    }

    /// Whether something typed only goes to a choice so far, and says nothing by itself.
    pub fn is_name(&self, typed: &str) -> bool {
        let is_no = self.confirms && "no".starts_with(&typed.to_lowercase());
        self.filter.is_none() && self.ticked.is_none() && (is_no || self.named(typed).is_some())
    }

    /// What comes next does not go on with what was typed before.
    pub fn forget(&mut self) {
        self.typed.clear();
    }

    /// Takes back everything that was done, because it was meant for something else.
    pub fn restart(&mut self) {
        (self.at, self.top) = (0, 0);
        self.typed.clear();
        self.text = Editor::default();
    }

    /// The choice that something typed stands for: by its number, or as a yes or no.
    fn named(&self, typed: &str) -> Option<usize> {
        let last = self.shown.len().checked_sub(1)?;
        if let Ok(number) = typed.parse::<usize>() {
            return number.checked_sub(1).filter(|choice| *choice <= last);
        }
        let begins = |word: &str| !typed.is_empty() && word.starts_with(&typed.to_lowercase());
        match self.confirms {
            true if begins("yes") => Some(0),
            // In a field, the word can be the beginning of more.
            true if begins("no") && self.field().is_none() => Some(last),
            _ => None,
        }
    }

    /// The choice that takes text.
    fn field(&self) -> Option<usize> {
        self.shown.iter().position(|choice| self.choices[*choice].takes_text)
    }

    /// Typing never chooses anything: it can be the beginning of an answer in words, or meant for
    /// something else. It only goes to the choice that it stands for, and once it stands for none,
    /// all of it is text.
    fn type_in(&mut self, c: char) {
        if self.writes() || self.filter.is_some() {
            return self.insert(c.encode_utf8(&mut [0; 4]));
        }
        if self.ticks(c) {
            return;
        }
        let before = std::mem::take(&mut self.typed);
        if before.is_empty() && c == ' ' {
            return;
        }
        let mut typed = format!("{before}{c}");
        if self.ticked.is_some() && !before.is_empty() {
            // Every number is one of its own there.
            typed = c.to_string();
            if self.named(&typed).is_none() {
                self.typed = before;
                return self.insert(&typed);
            }
        }
        if self.field().is_none() && self.named(&typed).is_none() && self.named(&before).is_some() {
            // Another number instead of the one before.
            let last = c.to_string();
            typed = if self.named(&last).is_some() { last } else { typed };
        }
        match self.named(&typed) {
            Some(choice) => {
                self.at = choice;
                self.typed = typed;
            }
            None if self.field().is_some() => self.insert(&typed),
            None => self.typed = typed,
        }
    }

    /// If there can be several choices, a number ticks its choice, and a space the current one.
    fn ticks(&mut self, c: char) -> bool {
        let choice = if c == ' ' { Some(self.at) } else { self.named(c.encode_utf8(&mut [0; 4])) };
        let is_plain = |place: &usize| {
            self.shown.get(*place).is_some_and(|choice| !self.choices[*choice].takes_text)
        };
        let (Some(ticked), Some(place)) = (&self.ticked, choice.filter(is_plain)) else {
            return false;
        };
        if self.typed.is_empty() {
            self.before = ticked.clone();
        }
        if c != ' ' || !self.typed.is_empty() {
            self.typed.push(c);
        }
        self.at = place;
        self.tick();
        true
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
        let mut typed = std::mem::take(&mut self.typed);
        // `4 spaces` is an answer in words, although the 4 went to the choice with the field at
        // first. With `4use spaces`, somebody has chosen it and then written.
        if self.writes() && text.starts_with(char::is_alphabetic) {
            typed.clear();
        }
        if self.ticked.is_some() && !self.writes() {
            // `1and more` ticks the first one and goes on. `2 of them` is an answer in words.
            if typed.contains(' ') {
                self.ticked = Some(std::mem::take(&mut self.before));
            } else {
                typed.clear();
            }
        }
        if !self.writes() {
            if let Some(filter) = &mut self.filter {
                filter.insert(text.lines().next().unwrap_or_default());
                self.update_filter();
                return;
            }
            // The only place where text makes sense.
            match self.field() {
                Some(field) => self.at = field,
                None => return,
            }
        }
        self.text.insert(&format!("{typed}{text}"));
    }

    // Drawing ------------------------------------------------------------------------------------

    /// The menu as it fits into the space, and where the cursor is.
    pub fn view(&mut self, width: usize, height: usize) -> (Vec<Line>, Option<(usize, usize)>) {
        self.width = width.saturating_sub(5);
        let mut cursor = None;
        let mut lines = self.title.wrap(width, &Line::default());
        let mut note = Vec::new();
        if !self.note.is_empty() {
            note.push(Line::default());
            note.extend(self.note.wrap(width, &Line::default()));
        }
        let mut hint = Vec::new();
        if !self.hint.is_empty() {
            hint.push(Line::default());
            let lines = self.hint.lines().map(|line| Line::new(line, DIM));
            hint.extend(lines.flat_map(|line| line.wrap(width, &Line::default())));
        }
        let body = self.body.as_ref().map_or_else(Vec::new, |body| body(width));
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
            self.numbered(width, usize::MAX, &mut end, &mut cursor);
            // What it is about has to stay in sight. If there is little room, only the choice that
            // the cursor is at is there in full.
            let about = if body.is_empty() { 0 } else { body.len().min(3) + 2 };
            let around = lines.len() + about + note.len() + 1 + hint.len();
            if around + end.len() > height {
                let others = self.choices.len().saturating_sub(1);
                let room = height.saturating_sub(around + others).max(2);
                end.clear();
                self.numbered(width, room, &mut end, &mut cursor);
            }
        }
        end.extend(hint);

        if self.body.is_some() {
            let all = body;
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

    /// The few choices of a question. The current one gets up to `room` lines, and all others as well
    /// if there is no limit, or else one line each.
    fn numbered(
        &self,
        width: usize,
        room: usize,
        lines: &mut Vec<Line>,
        cursor: &mut Option<(usize, usize)>,
    ) {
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
            let is_short = room < usize::MAX && !is_current;
            let mut line = Line::new(if is_current { "› " } else { "  " }, ACCENT.bold());
            line.push(format!("{}. ", place + 1), style);
            if let Some(ticked) = self.ticked.as_ref().filter(|_| !choice.takes_text) {
                line.push(if ticked.contains(&place) { "[x] " } else { "[ ] " }, style);
            }
            let label = tidy(&choice.label);
            if is_short {
                line.push(label.replace('\n', " "), style);
                lines.push(line.cut(width));
                continue;
            }
            line.push(label, style);
            let mut rows = line.wrap(width, &indent);
            if !choice.detail.is_empty() {
                let mut detail = indent.clone();
                detail.push(tidy(&choice.detail).replace('\n', " "), DIM);
                rows.extend(detail.wrap(width, &indent));
            }
            if rows.len() > room {
                rows.truncate(room - 1);
                rows.push(Line::new("     …", DIM));
            }
            lines.extend(rows);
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
    fn only_enter_answers_a_question() {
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
        assert_eq!(approval().press(KeyCode::Enter), Reply::Chosen(vec![0], String::new()));
        assert_eq!(approval().press(KeyCode::Esc), Reply::Cancelled);
        let mut menu = approval();
        menu.press(KeyCode::Up);
        assert_eq!(menu.press(KeyCode::Enter), Reply::Chosen(vec![2], String::new()));
        // Also if the user has put something else on it for their prompts.
        let enter = KeyEvent::from(KeyCode::Enter);
        let reply = approval().key(&enter, Some(Action::NewLine));
        assert_eq!(reply, Reply::Chosen(vec![0], String::new()));
        // A number goes to its choice.
        let mut menu = approval();
        menu.write("2");
        assert_eq!(menu.current(), Some(1));
        assert_eq!(menu.press(KeyCode::Enter), Reply::Chosen(vec![1], String::new()));
    }

    /// What is chosen once all of this was typed and the enter key was pressed.
    fn answer(mut menu: Menu, typed: &str) -> Reply {
        menu.write(typed);
        menu.press(KeyCode::Enter)
    }

    #[test]
    fn whatever_is_typed_into_an_approval_approves_nothing() {
        for text in [
            "2 folders are enough, please stop",
            "why do you need this?",
            "yes, but not now",
            "yesterday this failed",
            "2nd one is wrong",
            "12",
            "7",
            "no, use yarn",
            "never do that",
        ] {
            let reply = Reply::Chosen(vec![2], text.to_owned());
            assert_eq!(answer(approval().confirms(), text), reply);
        }
        // Words that stand for a choice.
        let chosen = |typed: &str| answer(approval().confirms(), typed);
        for typed in ["", "y", "Y", "ye", "yes", "1", " "] {
            assert_eq!(chosen(typed), Reply::Chosen(vec![0], String::new()), "{typed:?}");
        }
        for typed in ["n", "No", "3"] {
            assert_eq!(chosen(typed), Reply::Chosen(vec![2], String::new()), "{typed:?}");
        }
        // The number of the field is not a part of the text, unless it reads like one.
        assert_eq!(chosen("3use yarn"), Reply::Chosen(vec![2], "use yarn".into()));
        for text in ["3 spaces", "33", "3. of them", "3%"] {
            assert_eq!(chosen(text), Reply::Chosen(vec![2], text.into()));
        }
        // What was typed before another key is over.
        let mut menu = approval().confirms();
        menu.write("y");
        menu.press(KeyCode::Down);
        menu.write("1");
        assert_eq!(menu.press(KeyCode::Enter), Reply::Chosen(vec![0], String::new()));
        // Pasted text goes on after what was typed.
        let mut menu = approval().confirms();
        menu.write("1");
        menu.insert(" is enough\n");
        assert_eq!(menu.press(KeyCode::Enter), Reply::Chosen(vec![2], "1 is enough".into()));
    }

    #[test]
    fn a_line_for_something_else_is_no_answer() {
        let trust = || {
            let choices =
                vec![Choice::new("Yes", ""), Choice::new("Once", ""), Choice::new("No", "")];
            Menu::new("Go on?".to_owned(), choices).confirms()
        };
        for text in ["fix the bug", "yes please", "2nd", "fix bug 2", "12 of them"] {
            let mut menu = trust();
            menu.write(text);
            assert_eq!(menu.press(KeyCode::Enter), Reply::Open, "{text:?}");
            assert_eq!(answer(menu, "n"), Reply::Chosen(vec![2], String::new()));
        }
        for (typed, choice) in [("2", 1), ("no", 2), ("yes", 0), ("13", 2), ("yn", 2), ("32", 1)] {
            assert_eq!(
                answer(trust(), typed),
                Reply::Chosen(vec![choice], String::new()),
                "{typed}"
            );
        }
        let mut menu = trust();
        menu.insert("fix the bug\n");
        assert_eq!(menu.press(KeyCode::Enter), Reply::Chosen(vec![0], String::new()));
        let mut menu = trust().note(Line::from("This changes much."));
        assert_eq!(menu.shows(40, 20)[..4], ["Go on?", "", "This changes much.", ""]);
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
        // A number can also be the beginning of an answer in words, and then it ticks nothing.
        for (typed, ticked, text) in [
            ("12", vec![0, 1], ""),
            ("121", vec![1], ""),
            ("1 ", vec![0], ""),
            ("1and more", vec![0, 2], "and more"),
            (" and more", vec![0, 2], "and more"),
            ("13and more", vec![0, 2], "and more"),
            ("2 of them, you choose", vec![2], "2 of them, you choose"),
            ("4 or 5", vec![2], "4 or 5"),
        ] {
            let menu = Menu::new("?".to_owned(), choices()).multiple();
            assert_eq!(answer(menu, typed), Reply::Chosen(ticked, text.into()), "{typed:?}");
        }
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
