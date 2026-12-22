//! The field in which prompts are written.

use std::{collections::HashMap, ops::Range};

use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

use super::{
    keys::Action,
    text::{ACCENT, Line, PLAIN},
};
use crate::{tools::output::clean, types::ImageSource, util::plural};

/// Pasted texts and images are single characters in the text, from a range that is meant for
/// private use. So the cursor steps over them, and they are deleted as a whole.
const FIRST_PART: u32 = 0xf_0000;
const LAST_PART: u32 = 0xf_ffff;

/// A pasted text beyond this is only named, so that the field stays readable.
const MAX_LINES: usize = 10;
const MAX_CHARS: usize = 1000;

/// How many old states and deleted texts are kept.
const MEMORY: usize = 200;

enum Part {
    Text(String),
    Image(ImageSource),
}

/// What was written, ready to be sent.
#[derive(Debug, Default, PartialEq)]
pub struct Written {
    pub text: String,
    pub images: Vec<ImageSource>,
}

#[derive(Clone, Copy, PartialEq)]
enum Last {
    Other,
    Typed,
    Killed,
    Yanked,
}

pub struct Editor {
    text: String,
    /// The place of the cursor in the text.
    cursor: usize,
    /// The column that moving up and down aims at.
    column: Option<usize>,
    last: Last,
    undo: Vec<(String, usize)>,
    kills: Vec<String>,
    /// Where the text from the kill ring is, and how old it is.
    yanked: (usize, usize),
    parts: Vec<Part>,
    history: Vec<String>,
    /// The entry of the history that is shown, and what was in the field before.
    place: Option<(usize, String)>,
}

impl Default for Editor {
    fn default() -> Self {
        Self::new(Vec::new())
    }
}

impl Editor {
    pub fn new(history: Vec<String>) -> Self {
        Self {
            text: String::new(),
            cursor: 0,
            column: None,
            last: Last::Other,
            undo: Vec::new(),
            kills: Vec::new(),
            yanked: (0, 0),
            parts: Vec::new(),
            history,
            place: None,
        }
    }

    pub fn is_empty(&self) -> bool {
        self.text.is_empty()
    }

    /// The text as it is in the field, with one character for every pasted part.
    pub fn text(&self) -> &str {
        &self.text
    }

    pub fn cursor(&self) -> usize {
        self.cursor
    }

    /// Replaces everything. The old text can be brought back.
    pub fn set(&mut self, text: &str) {
        self.remember(Last::Other);
        self.text = normal(text);
        self.cursor = self.text.len();
    }

    /// Empties the field and returns what was in it.
    pub fn take(&mut self) -> Written {
        let written = self.written();
        self.clear();
        self.parts.clear();
        self.undo.clear();
        written
    }

    pub fn clear(&mut self) {
        self.remember(Last::Other);
        self.text.clear();
        self.cursor = 0;
        self.place = None;
    }

    /// What is in the field, with the pasted parts in full.
    pub fn written(&self) -> Written {
        let mut written = Written::default();
        let mut images = HashMap::new();
        for c in self.text.chars() {
            match self.part(c) {
                Some((_, Part::Text(text))) => written.text.push_str(text),
                Some((number, Part::Image(source))) => {
                    if images.insert(number, ()).is_none() {
                        written.images.push(source.clone());
                    }
                    written.text.push_str(&self.label(c));
                }
                None => written.text.push(c),
            }
        }
        written
    }

    // Parts --------------------------------------------------------------------------------------

    fn part(&self, c: char) -> Option<(usize, &Part)> {
        let number = (c as u32).checked_sub(FIRST_PART)? as usize;
        Some((number, self.parts.get(number)?))
    }

    /// How a character looks in the field. Parts are counted in the order of the text, because the
    /// model gets the images in that order.
    fn label(&self, c: char) -> String {
        let Some((_, part)) = self.part(c) else {
            return if c == '\t' { "    ".into() } else { c.into() };
        };
        let is_text = |part: &Part| matches!(part, Part::Text(_));
        let mut same: Vec<char> = Vec::new();
        for other in self.text.chars() {
            let is_same = self.part(other).is_some_and(|(_, one)| is_text(one) == is_text(part));
            if is_same && !same.contains(&other) {
                same.push(other);
            }
            if other == c {
                break;
            }
        }
        let number = same.len();
        match part {
            Part::Text(text) => {
                let lines = plural(text.lines().count(), "line");
                format!("[Pasted text #{number}, {lines}]")
            }
            Part::Image(_) => format!("[Image #{number}]"),
        }
    }

    fn width(&self, grapheme: &str) -> usize {
        match grapheme.chars().next() {
            Some(c) if c == '\t' || self.part(c).is_some() => self.label(c).width(),
            _ => grapheme.width(),
        }
    }

    fn width_of(&self, range: Range<usize>) -> usize {
        self.text[range].graphemes(true).map(|grapheme| self.width(grapheme)).sum()
    }

    /// Keeps a part and returns the character that stands for it.
    fn add_part(&mut self, part: Part) -> Option<char> {
        let number = FIRST_PART + self.parts.len() as u32;
        let c = char::from_u32(number).filter(|_| number <= LAST_PART)?;
        self.parts.push(part);
        Some(c)
    }

    fn insert_part(&mut self, part: Part) {
        if let Some(c) = self.add_part(part) {
            self.remember(Last::Other);
            self.put(c.encode_utf8(&mut [0; 4]));
        }
    }

    pub fn insert_image(&mut self, source: ImageSource) {
        self.insert_part(Part::Image(source));
    }

    /// Inserts pasted text. A long one is shown as a short note.
    pub fn paste(&mut self, text: &str) {
        let mut text = normal(text);
        if self.cursor == self.text.len() {
            // Whoever copies a whole line does not want an empty one after it.
            text.truncate(text.trim_end_matches('\n').len());
        }
        if text.lines().count() > MAX_LINES || text.chars().count() > MAX_CHARS {
            self.insert_part(Part::Text(text));
        } else if !text.is_empty() {
            self.remember(Last::Other);
            self.put(&text);
        }
    }

    /// Puts back what was sent, in front of what is there now.
    pub fn put_back(&mut self, text: &str, images: Vec<ImageSource>) {
        self.remember(Last::Other);
        let mut text = normal(text);
        for (index, image) in images.into_iter().enumerate() {
            let Some(c) = self.add_part(Part::Image(image)) else { break };
            let label = format!("[Image #{}]", index + 1);
            match text.find(&label) {
                Some(at) => text.replace_range(at..at + label.len(), c.encode_utf8(&mut [0; 4])),
                None => text.push(c),
            }
        }
        if !self.text.trim().is_empty() {
            text.push_str("\n\n");
        }
        self.text.insert_str(0, &text);
        self.cursor = self.text.len();
    }

    // Changes ------------------------------------------------------------------------------------

    /// Keeps the state before a change. Characters typed in a row are one change.
    fn remember(&mut self, change: Last) {
        if (change != Last::Typed || self.last != Last::Typed)
            && self.undo.last().is_none_or(|(text, _)| *text != self.text)
        {
            self.undo.push((self.text.clone(), self.cursor));
            if self.undo.len() > MEMORY {
                self.undo.remove(0);
            }
        }
        self.last = change;
        self.column = None;
        if change != Last::Yanked {
            self.place = None;
        }
    }

    fn put(&mut self, text: &str) {
        self.text.insert_str(self.cursor, text);
        self.cursor += text.len();
    }

    pub fn insert(&mut self, text: &str) {
        // A new word is a new change.
        if text.chars().all(char::is_whitespace) {
            self.last = Last::Other;
        }
        self.remember(Last::Typed);
        self.put(&normal(text));
    }

    /// Replaces a part of the text, for example with a completion.
    pub fn replace(&mut self, range: Range<usize>, text: &str) {
        self.remember(Last::Other);
        self.text.replace_range(range.clone(), text);
        self.cursor = range.start + text.len();
    }

    pub fn undo(&mut self) {
        while let Some((text, cursor)) = self.undo.pop() {
            if text != self.text {
                self.text = text;
                self.cursor = cursor;
                break;
            }
        }
        self.last = Last::Other;
        self.column = None;
    }

    fn delete(&mut self, range: Range<usize>) {
        if !range.is_empty() {
            self.remember(Last::Other);
            self.text.replace_range(range.clone(), "");
            self.cursor = range.start;
        }
    }

    /// Deletes a part of the text and keeps it. What is deleted in a row stays together.
    fn kill(&mut self, range: Range<usize>) {
        if range.is_empty() {
            return;
        }
        let killed = self.text[range.clone()].to_owned();
        let forward = range.start == self.cursor;
        let goes_on = self.last == Last::Killed;
        self.remember(Last::Killed);
        match self.kills.last_mut() {
            Some(last) if goes_on && forward => last.push_str(&killed),
            Some(last) if goes_on => last.insert_str(0, &killed),
            _ => self.kills.push(killed),
        }
        self.text.replace_range(range.clone(), "");
        self.cursor = range.start;
    }

    pub fn delete_back(&mut self) {
        self.delete(self.left_of(self.cursor)..self.cursor);
    }

    pub fn delete_forward(&mut self) {
        self.delete(self.cursor..self.right_of(self.cursor));
    }

    pub fn delete_word_back(&mut self) {
        self.kill(self.word_left_of(self.cursor)..self.cursor);
    }

    pub fn delete_word(&mut self) {
        self.kill(self.cursor..self.word_right_of(self.cursor));
    }

    /// Deletes to the start of the line, or the line end before it.
    pub fn delete_to_start(&mut self) {
        let start = self.line_start();
        self.kill(if start == self.cursor { self.left_of(start) } else { start }..self.cursor);
    }

    /// Deletes to the end of the line, or the line end itself.
    pub fn delete_to_end(&mut self) {
        let end = self.line_end();
        self.kill(self.cursor..if end == self.cursor { self.right_of(end) } else { end });
    }

    /// Inserts what was deleted last.
    pub fn yank(&mut self) {
        if let Some(text) = self.kills.last().cloned() {
            self.remember(Last::Yanked);
            self.yanked = (self.cursor, 0);
            self.put(&text);
        }
    }

    /// Replaces what was just inserted by what was deleted before that.
    pub fn yank_older(&mut self) {
        if self.last != Last::Yanked || self.kills.is_empty() {
            return;
        }
        let (start, age) = self.yanked;
        let age = (age + 1) % self.kills.len();
        let text = self.kills[self.kills.len() - 1 - age].clone();
        self.text.replace_range(start..self.cursor, "");
        self.cursor = start;
        self.put(&text);
        self.yanked = (start, age);
    }

    /// Does what a key stands for, if it is about the text. `width` is that of the field.
    pub fn act(&mut self, action: Action, width: usize) -> bool {
        match action {
            Action::NewLine => self.insert("\n"),
            Action::Up => self.up(columns(width)),
            Action::Down => self.down(columns(width)),
            Action::Left => self.left(),
            Action::Right => self.right(),
            Action::WordLeft => self.word_left(),
            Action::WordRight => self.word_right(),
            Action::LineStart => self.home(),
            Action::LineEnd => self.end(),
            Action::DeleteBack => self.delete_back(),
            Action::DeleteForward => self.delete_forward(),
            Action::DeleteWordBack => self.delete_word_back(),
            Action::DeleteWord => self.delete_word(),
            Action::DeleteToStart => self.delete_to_start(),
            Action::DeleteToEnd => self.delete_to_end(),
            Action::Yank => self.yank(),
            Action::YankOlder => self.yank_older(),
            Action::Undo => self.undo(),
            _ => return false,
        }
        true
    }

    // Movement -----------------------------------------------------------------------------------

    fn go_to(&mut self, place: usize) {
        self.cursor = place;
        self.column = None;
        self.last = Last::Other;
    }

    fn left_of(&self, place: usize) -> usize {
        place - self.text[..place].graphemes(true).next_back().map_or(0, str::len)
    }

    fn right_of(&self, place: usize) -> usize {
        place + self.text[place..].graphemes(true).next().map_or(0, str::len)
    }

    fn word_left_of(&self, place: usize) -> usize {
        let text = self.text[..place].trim_end_matches(|c| !is_word(c));
        // Between two words there may be nothing else to delete than what separates them.
        text.trim_end_matches(is_word).len()
    }

    fn word_right_of(&self, place: usize) -> usize {
        let text = self.text[place..].trim_start_matches(|c| !is_word(c));
        self.text.len() - text.trim_start_matches(is_word).len()
    }

    fn line_start(&self) -> usize {
        self.text[..self.cursor].rfind('\n').map_or(0, |end| end + 1)
    }

    fn line_end(&self) -> usize {
        self.text[self.cursor..].find('\n').map_or(self.text.len(), |at| self.cursor + at)
    }

    pub fn left(&mut self) {
        self.go_to(self.left_of(self.cursor));
    }

    pub fn right(&mut self) {
        self.go_to(self.right_of(self.cursor));
    }

    pub fn word_left(&mut self) {
        self.go_to(self.word_left_of(self.cursor));
    }

    pub fn word_right(&mut self) {
        self.go_to(self.word_right_of(self.cursor));
    }

    pub fn home(&mut self) {
        self.go_to(self.line_start());
    }

    pub fn end(&mut self) {
        self.go_to(self.line_end());
    }

    /// Moves to the row above, or to the entry before in the history.
    pub fn up(&mut self, width: usize) {
        if !self.move_rows(width, -1) {
            self.older();
        }
    }

    pub fn down(&mut self, width: usize) {
        if !self.move_rows(width, 1) {
            self.newer();
        }
    }

    fn move_rows(&mut self, width: usize, by: isize) -> bool {
        let rows = self.rows(width);
        let row = self.row_of_cursor(&rows);
        let Some(target) = row.checked_add_signed(by).and_then(|row| rows.get(row)) else {
            return false;
        };
        let column = self.column.unwrap_or_else(|| self.width_of(rows[row].start..self.cursor));
        let mut place = target.start;
        let mut used = 0;
        for grapheme in self.text[target.clone()].graphemes(true) {
            used += self.width(grapheme);
            if used > column {
                break;
            }
            place += grapheme.len();
        }
        // The end of a broken row is the start of the next one.
        if place == target.end && place > target.start && self.breaks_at(target, &rows) {
            place = self.left_of(place);
        }
        self.go_to(place);
        self.column = Some(column);
        true
    }

    // History ------------------------------------------------------------------------------------

    /// Adds what was sent.
    pub fn add_to_history(&mut self, text: &str) {
        if !text.trim().is_empty() && self.history.last().map(String::as_str) != Some(text) {
            self.history.push(text.to_owned());
        }
        self.place = None;
    }

    pub fn history(&self) -> &[String] {
        &self.history
    }

    fn older(&mut self) {
        let (place, draft) = match self.place.take() {
            Some((place, draft)) => (place, draft),
            None => (self.history.len(), self.text.clone()),
        };
        self.show_history(place.saturating_sub(1), draft);
    }

    fn newer(&mut self) {
        if let Some((place, draft)) = self.place.take() {
            self.show_history(place + 1, draft);
        }
    }

    fn show_history(&mut self, place: usize, draft: String) {
        self.text = self.history.get(place).unwrap_or(&draft).clone();
        self.cursor = self.text.len();
        self.column = None;
        self.last = Last::Other;
        self.place = (place < self.history.len()).then_some((place, draft));
    }

    // Drawing ------------------------------------------------------------------------------------

    /// The rows that the text takes at a width.
    fn rows(&self, width: usize) -> Vec<Range<usize>> {
        let mut rows = Vec::new();
        let mut line = 0;
        for text in self.text.split('\n') {
            let mut start = line;
            let mut used = 0;
            let mut stop = None;
            for (at, grapheme) in text.grapheme_indices(true) {
                let at = line + at;
                let length = self.width(grapheme);
                if used + length > width && at > start {
                    let next = stop.unwrap_or(at);
                    rows.push(start..next);
                    start = next;
                    used = self.width_of(start..at);
                    stop = None;
                }
                used += length;
                if grapheme == " " {
                    stop = Some(at + 1);
                }
            }
            line += text.len();
            rows.push(start..line);
            line += 1;
        }
        rows
    }

    /// Whether a row ends because the width was used up.
    fn breaks_at(&self, row: &Range<usize>, rows: &[Range<usize>]) -> bool {
        rows.iter().any(|next| next.start == row.end && next.start != row.start)
    }

    fn row_of_cursor(&self, rows: &[Range<usize>]) -> usize {
        rows.iter().rposition(|row| row.start <= self.cursor).unwrap_or(0)
    }

    /// The part of the text that fits, with the place of the cursor. The first `marked` bytes are
    /// highlighted.
    pub fn view(&self, width: usize, height: usize, marked: usize) -> (Vec<Line>, (usize, usize)) {
        let rows = self.rows(columns(width));
        let current = self.row_of_cursor(&rows);
        let first = current.saturating_sub(height / 2).min(rows.len().saturating_sub(height));
        let column = self.width_of(rows[current].start..self.cursor);
        let lines = rows.iter().skip(first).take(height).map(|row| {
            let mut line = Line::default();
            for (at, c) in self.text[row.clone()].char_indices() {
                let special = self.part(c).is_some() || row.start + at < marked;
                line.push(self.label(c), if special { ACCENT } else { PLAIN });
            }
            line
        });
        (lines.collect(), (current - first, column))
    }
}

/// How much of a row the text can take. The cursor needs a place behind the last character.
fn columns(width: usize) -> usize {
    width.max(4) - 1
}

fn is_word(c: char) -> bool {
    c.is_alphanumeric() || c == '_' || (FIRST_PART..=LAST_PART).contains(&(c as u32))
}

/// Text from outside, with plain line ends and nothing that is not text.
fn normal(text: &str) -> String {
    let text = clean(&text.replace("\r\n", "\n").replace('\r', "\n"));
    text.replace(|c| (FIRST_PART..=LAST_PART).contains(&(c as u32)), "\u{fffd}")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn editor(text: &str) -> Editor {
        let mut editor = Editor::default();
        // A bar marks the cursor.
        let cursor = text.find('|').unwrap();
        editor.text = text.replacen('|', "", 1);
        editor.cursor = cursor;
        editor
    }

    impl Editor {
        fn state(&self) -> String {
            format!("{}|{}", &self.text[..self.cursor], &self.text[self.cursor..])
        }
    }

    /// The text after an action.
    fn after(text: &str, action: impl Fn(&mut Editor)) -> String {
        let mut editor = editor(text);
        action(&mut editor);
        editor.state()
    }

    #[test]
    fn moves_and_deletes_by_character_word_and_line() {
        assert_eq!(after("añ👩‍👩‍👧|b", Editor::left), "añ|👩‍👩‍👧b");
        assert_eq!(after("a|👩‍👩‍👧b", Editor::delete_forward), "a|b");
        assert_eq!(after("one two.  |", Editor::word_left), "one |two.  ");
        assert_eq!(after("one| two-three", Editor::word_right), "one two|-three");
        assert_eq!(after("one two  |x", Editor::delete_word_back), "one |x");
        assert_eq!(after("a\nbc|d\ne", Editor::home), "a\n|bcd\ne");
        assert_eq!(after("a\nbc|d\ne", Editor::end), "a\nbcd|\ne");
        assert_eq!(after("a\nbc|d", Editor::delete_to_start), "a\n|d");
        assert_eq!(after("a\n|d", Editor::delete_to_start), "a|d");
        assert_eq!(after("a|b\nc", Editor::delete_to_end), "a|\nc");
        assert_eq!(after("a|\nc", Editor::delete_to_end), "a|c");
        assert_eq!(after("|", Editor::delete_back), "|");
    }

    #[test]
    fn deleted_text_can_be_inserted_again() {
        let mut editor = editor("one two three|");
        editor.delete_word_back();
        editor.delete_word_back();
        assert_eq!(editor.state(), "one |");
        editor.home();
        editor.delete_word();
        assert_eq!(editor.state(), "| ");
        editor.yank();
        assert_eq!(editor.state(), "one| ");
        editor.yank_older();
        assert_eq!(editor.state(), "two three| ");
        editor.yank_older();
        assert_eq!(editor.state(), "one| ");
    }

    #[test]
    fn changes_can_be_undone_word_by_word() {
        let mut editor = Editor::default();
        for c in ["a", "b", " ", "c", "d"] {
            editor.insert(c);
        }
        editor.delete_back();
        editor.undo();
        assert_eq!(editor.text(), "ab cd");
        editor.undo();
        assert_eq!(editor.text(), "ab");
        editor.undo();
        assert_eq!(editor.text(), "");
        editor.undo();
        assert_eq!(editor.text(), "");
    }

    #[test]
    fn up_and_down_go_through_rows_and_then_the_history() {
        let mut editor = editor("abc def\nx\nghi jkl|");
        editor.history = vec!["first".into(), "second".into()];
        editor.up(20);
        assert_eq!(editor.state(), "abc def\nx|\nghi jkl");
        editor.up(20);
        assert_eq!(editor.state(), "abc def|\nx\nghi jkl", "the column is kept");
        editor.up(20);
        assert_eq!(editor.state(), "second|");
        editor.up(20);
        editor.up(20);
        assert_eq!(editor.state(), "first|");
        editor.down(20);
        editor.down(20);
        assert_eq!(editor.state(), "abc def\nx\nghi jkl|");
        editor.down(20);
        assert_eq!(editor.state(), "abc def\nx\nghi jkl|");
        // Rows that are broken by the width count as well.
        let mut editor = self::editor("abc def ghi|");
        editor.up(8);
        assert_eq!(editor.state(), "abc| def ghi");
        editor.down(8);
        assert_eq!(editor.state(), "abc def ghi|");
    }

    #[test]
    fn long_pastes_are_one_character() {
        let mut editor = editor("see: |");
        editor.paste("two\r\nlines\n");
        assert_eq!(editor.state(), "see: two\nlines|");
        let long: String = (1..=12).map(|number| format!("line {number}\n")).collect();
        editor.insert(" ");
        editor.paste(&long);
        let source = ImageSource {
            kind: "base64".into(),
            media_type: "image/png".into(),
            data: "AA==".into(),
        };
        editor.insert_image(source.clone());
        let (lines, cursor) = editor.view(60, 5, 3);
        assert_eq!(lines[1].text(), "lines [Pasted text #1, 12 lines][Image #1]");
        assert_eq!(cursor, (1, 42));
        assert_eq!(lines[0].spans[0].text, "see");
        let written = editor.written();
        assert_eq!(written.text, format!("see: two\nlines {}[Image #1]", long.trim_end()));
        assert_eq!(written.images, [source]);
        editor.delete_back();
        editor.delete_back();
        assert_eq!(editor.take().text, "see: two\nlines ");
        assert!(editor.is_empty());
        // What looks like a part and is none stays out.
        editor.paste("\u{f0000}\u{1b}[2J");
        assert_eq!(editor.text(), "\u{fffd}");
    }

    #[test]
    fn what_was_sent_can_be_put_back() {
        let image = |data: &str| ImageSource::base64("image/png", data);
        let mut editor = editor("a |");
        editor.insert_image(image("1"));
        editor.insert(" b");
        let sent = editor.take();
        assert_eq!(sent.text, "a [Image #1] b");
        editor.insert("new");
        editor.insert_image(image("2"));
        editor.put_back(&sent.text, sent.images);
        let written = editor.written();
        assert_eq!(written.text, "a [Image #1] b\n\nnew[Image #2]");
        assert_eq!(written.images, [image("1"), image("2")]);
    }

    #[test]
    fn the_view_follows_the_cursor() {
        let text: Vec<String> = (1..=20).map(|number| number.to_string()).collect();
        let mut editor = editor(&format!("{}|", text.join("\n")));
        let (lines, cursor) = editor.view(10, 5, 0);
        assert_eq!((lines[0].text().as_str(), cursor), ("16", (4, 2)));
        for _ in 0..10 {
            editor.up(9);
        }
        let (lines, cursor) = editor.view(10, 5, 0);
        assert_eq!((lines[0].text().as_str(), cursor), ("8", (2, 2)));
        // A full row leaves room for the cursor.
        let (lines, cursor) = self::editor("abcdefghi|").view(10, 5, 0);
        assert_eq!((lines.len(), cursor), (1, (0, 9)));
        let (lines, cursor) = self::editor("abcdefghij|").view(10, 5, 0);
        assert_eq!((lines.len(), cursor), (2, (1, 1)));
    }
}
