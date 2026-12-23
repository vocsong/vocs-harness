//! Styled text, and how it is measured, broken into lines and written to a terminal.

use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

use crate::tools::output::clean;

/// The basic colors, because the user's terminal decides how they look on its background.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Color {
    Red = 31,
    Green = 32,
    Yellow = 33,
    Magenta = 35,
    Cyan = 36,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Style {
    color: Option<Color>,
    bold: bool,
    dim: bool,
    italic: bool,
    underline: bool,
    strike: bool,
}

pub const PLAIN: Style =
    Style { color: None, bold: false, dim: false, italic: false, underline: false, strike: false };
pub const BOLD: Style = PLAIN.bold();
pub const DIM: Style = PLAIN.dim();
pub const ACCENT: Style = PLAIN.color(Color::Cyan);
pub const GOOD: Style = PLAIN.color(Color::Green);
pub const WARNING: Style = PLAIN.color(Color::Yellow);
pub const BAD: Style = PLAIN.color(Color::Red);

impl Style {
    pub const fn color(self, color: Color) -> Self {
        Self { color: Some(color), ..self }
    }

    pub const fn bold(self) -> Self {
        Self { bold: true, ..self }
    }

    pub const fn dim(self) -> Self {
        Self { dim: true, ..self }
    }

    pub const fn italic(self) -> Self {
        Self { italic: true, ..self }
    }

    pub const fn underline(self) -> Self {
        Self { underline: true, ..self }
    }

    pub const fn strike(self) -> Self {
        Self { strike: true, ..self }
    }

    /// The names of its parts, for places other than a terminal.
    pub fn names(self) -> Vec<&'static str> {
        let color = self.color.map(|color| match color {
            Color::Red => "red",
            Color::Green => "green",
            Color::Yellow => "yellow",
            Color::Magenta => "magenta",
            Color::Cyan => "cyan",
        });
        let parts = [
            (self.bold, "bold"),
            (self.dim, "dim"),
            (self.italic, "italic"),
            (self.underline, "underline"),
            (self.strike, "strike"),
        ];
        let parts = parts.into_iter().filter_map(|(on, name)| on.then_some(name));
        color.into_iter().chain(parts).collect()
    }

    /// The sequence that switches a terminal to this style, whatever it had before.
    fn write(self, colors: bool, out: &mut String) {
        out.push_str("\x1b[0");
        for (on, code) in [
            (self.bold, ";1"),
            (self.dim, ";2"),
            (self.italic, ";3"),
            (self.underline, ";4"),
            (self.strike, ";9"),
        ] {
            if on {
                out.push_str(code);
            }
        }
        if let Some(color) = self.color.filter(|_| colors) {
            out.push(';');
            out.push_str(&(color as u8).to_string());
        }
        out.push('m');
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Span {
    pub text: String,
    pub style: Style,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Line {
    pub spans: Vec<Span>,
    /// The line can be longer than the terminal is wide. When it is finished, it is printed in one
    /// piece and the terminal breaks it, so that copying it gives back what was written.
    pub whole: bool,
}

/// The narrowest line that a text is broken into, and the widest thing that has to fit there.
const NARROW: usize = 4;

/// The characters as the user sees them, with their widths. In some scripts, one of them can
/// consist of any number of letters. Terminals show those next to each other, so they are apart
/// here, too.
fn clusters(text: &str) -> impl Iterator<Item = (&str, usize)> {
    text.graphemes(true).flat_map(|cluster| {
        let fits = cluster.width() <= NARROW;
        let letters = cluster.split_inclusive(|_| true).filter(move |_| !fits);
        let parts = fits.then_some(cluster).into_iter().chain(letters);
        parts.map(|part| (part, part.width()))
    })
}

/// How many columns a text takes.
pub fn width(text: &str) -> usize {
    clusters(text).map(|(_, width)| width).sum()
}

/// Makes text from outside safe to show: no escape sequences, and tabs as spaces.
pub fn tidy(text: &str) -> String {
    clean(text).replace('\t', "    ")
}

/// Like [`tidy`], and characters that hide something or change the order of the text are spelled
/// out. For everything that the user has to judge.
pub fn reveal(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in tidy(text).chars() {
        match c {
            '\u{200b}'..='\u{200f}'
            | '\u{202a}'..='\u{202e}'
            | '\u{2060}'..='\u{206f}'
            | '\u{feff}'
            | '\u{e0000}'..='\u{e007f}' => out.push_str(&format!("<U+{:04X}>", c as u32)),
            c => out.push(c),
        }
    }
    out
}

/// One character as the user sees it, with its width.
#[derive(Clone, Copy)]
struct Cell<'a> {
    text: &'a str,
    width: usize,
    style: Style,
}

impl Cell<'_> {
    fn is_space(self) -> bool {
        self.text == " "
    }
}

fn from_cells(cells: &[Cell<'_>]) -> Line {
    let mut line = Line::default();
    for cell in cells {
        line.push(cell.text, cell.style);
    }
    line
}

impl Line {
    pub fn new(text: impl Into<String>, style: Style) -> Self {
        let mut line = Self::default();
        line.push(text, style);
        line
    }

    pub fn push(&mut self, text: impl Into<String>, style: Style) {
        let text = text.into();
        match self.spans.last_mut() {
            Some(last) if last.style == style => last.text.push_str(&text),
            _ if text.is_empty() => {}
            _ => self.spans.push(Span { text, style }),
        }
    }

    pub fn with(mut self, text: impl Into<String>, style: Style) -> Self {
        self.push(text, style);
        self
    }

    pub fn whole(mut self) -> Self {
        self.whole = true;
        self
    }

    pub fn append(&mut self, other: Self) {
        for span in other.spans {
            self.push(span.text, span.style);
        }
    }

    #[cfg(test)]
    pub fn text(&self) -> String {
        self.spans.iter().map(|span| span.text.as_str()).collect()
    }

    pub fn width(&self) -> usize {
        self.spans.iter().map(|span| width(&span.text)).sum()
    }

    pub fn is_empty(&self) -> bool {
        self.spans.iter().all(|span| span.text.is_empty())
    }

    /// Changes the style of everything in the line.
    pub fn restyle(mut self, change: impl Fn(Style) -> Style) -> Self {
        for span in &mut self.spans {
            span.style = change(span.style);
        }
        self
    }

    fn cells(&self) -> impl Iterator<Item = Cell<'_>> {
        self.spans.iter().flat_map(|span| {
            clusters(&span.text).map(|(text, width)| Cell { text, width, style: span.style })
        })
    }

    /// Cuts the line to a width and marks the cut.
    pub fn cut(&self, max: usize) -> Self {
        if self.width() <= max {
            return self.clone();
        }
        let mut cells = Vec::new();
        let mut used = 1;
        for cell in self.cells() {
            used += cell.width;
            if used > max {
                break;
            }
            cells.push(cell);
        }
        let style = cells.last().map_or(PLAIN, |cell| cell.style);
        from_cells(&cells).with("…", style)
    }

    /// Breaks the line wherever the width is used up.
    pub fn split(&self, max: usize) -> Vec<Self> {
        let max = max.max(2);
        let mut rows = Vec::new();
        let mut row = Vec::new();
        let mut used = 0;
        for cell in self.cells() {
            if used + cell.width > max {
                rows.push(from_cells(&row));
                row.clear();
                used = 0;
            }
            used += cell.width;
            row.push(cell);
        }
        rows.push(from_cells(&row));
        rows
    }

    /// Breaks the line between words. All lines after the first begin with `indent`.
    pub fn wrap(&self, max: usize, indent: &Self) -> Vec<Self> {
        let room = max.saturating_sub(indent.width()).max(NARROW);
        let mut lines: Vec<Self> = Vec::new();
        let mut row: Vec<Cell<'_>> = Vec::new();
        let mut used = 0;
        // Where the next line could begin.
        let mut stop = None;
        let mut has_word = false;
        let finish = |row: &[Cell<'_>], lines: &mut Vec<Self>| {
            let end = row.iter().rposition(|cell| !cell.is_space()).map_or(0, |last| last + 1);
            let text = from_cells(&row[..end]);
            if lines.is_empty() {
                lines.push(text);
            } else {
                let mut line = indent.clone();
                line.append(text);
                lines.push(line);
            }
        };
        for cell in self.cells() {
            // Text without spaces, like Chinese, breaks between any two characters.
            if has_word && cell.width > 1 {
                stop = Some(row.len());
            }
            // The word that moves to the next line can be too long for that one, too.
            while used + cell.width > if lines.is_empty() { max.max(NARROW) } else { room } {
                if cell.is_space() {
                    break;
                }
                let rest = row.split_off(stop.unwrap_or(row.len()));
                finish(&row, &mut lines);
                row = rest;
                used = row.iter().map(|cell| cell.width).sum();
                has_word = !row.is_empty();
                stop = None;
            }
            used += cell.width;
            row.push(cell);
            has_word |= !cell.is_space();
            if cell.is_space() && has_word {
                stop = Some(row.len());
            }
        }
        if !row.is_empty() || lines.is_empty() {
            finish(&row, &mut lines);
        }
        lines
    }

    /// The line as a terminal takes it. Nothing in it can control the terminal.
    pub fn render(&self, colors: bool) -> String {
        let mut out = String::new();
        let mut current = PLAIN;
        for span in &self.spans {
            if span.style != current {
                span.style.write(colors, &mut out);
                current = span.style;
            }
            out.extend(span.text.chars().filter(|c| !c.is_control()));
        }
        if current != PLAIN {
            out.push_str("\x1b[0m");
        }
        out
    }
}

impl From<&str> for Line {
    fn from(text: &str) -> Self {
        Self::new(text, PLAIN)
    }
}

/// Breaks a text at its line ends and between words. Every line begins with `first` or `indent`.
pub fn paragraph(text: &str, style: Style, max: usize, first: Line, indent: &Line) -> Vec<Line> {
    let mut lines = Vec::new();
    let mut start = first;
    for part in text.trim_end().split('\n') {
        start.push(part, style);
        lines.extend(start.wrap(max, indent));
        start = indent.clone();
    }
    lines
}

#[cfg(test)]
mod tests {
    use super::*;

    fn texts(lines: &[Line]) -> Vec<String> {
        lines.iter().map(Line::text).collect()
    }

    fn wrapped(text: &str, max: usize) -> Vec<String> {
        texts(&Line::from(text).wrap(max, &Line::from("  ")))
    }

    #[test]
    fn lines_break_between_words() {
        assert_eq!(wrapped("one two three", 8), ["one two", "  three"]);
        assert_eq!(wrapped("one two  three", 8), ["one two", "  three"]);
        assert_eq!(wrapped("one two", 7), ["one two"]);
        assert_eq!(wrapped("", 7), [""]);
        // Words that are too long are broken anywhere.
        assert_eq!(wrapped("a abcdefghijkl", 8), ["a", "  abcdef", "  ghijkl"]);
        assert_eq!(wrapped("    indented text", 14), ["    indented", "  text"]);
    }

    #[test]
    fn wide_characters_take_two_columns() {
        assert_eq!(width("日本語"), 6);
        assert_eq!(wrapped("日本語日本語", 8), ["日本語日", "  本語"]);
        assert_eq!(width("👩‍👩‍👧"), 2);
        assert_eq!(texts(&Line::from("日本語").split(5)), ["日本", "語"]);
        assert_eq!(Line::from("日本語").cut(5).text(), "日本…");
        assert_eq!(Line::from("short").cut(5).text(), "short");
    }

    #[test]
    fn letters_that_belong_together_can_be_wider_than_the_line() {
        // One character of 60 letters, as far as Unicode is concerned.
        let text = "\u{1100}".repeat(60);
        assert_eq!(text.graphemes(true).count(), 1);
        assert_eq!(width(&text), 120);
        for max in [1, 5, 80] {
            let rows = Line::from(text.as_str()).wrap(max, &Line::default());
            assert_eq!(texts(&rows).concat(), text);
            assert!(rows.iter().all(|row| row.width() <= max.max(NARROW)));
            let rows = Line::from(text.as_str()).split(max);
            assert_eq!(texts(&rows).concat(), text);
        }
        assert_eq!(width("\u{1112}\u{1161}\u{11ab}"), 2);
    }

    #[test]
    fn styles_survive_breaks() {
        let line = Line::from("one ").with("two three", BOLD);
        let rows = line.wrap(8, &Line::default());
        assert_eq!(rows[0].spans[1], Span { text: "two".into(), style: BOLD });
        assert_eq!(rows[1].spans[0].style, BOLD);
        assert_eq!(rows[0].render(true), "one \x1b[0;1mtwo\x1b[0m");
        assert_eq!(Line::new("x", BAD).render(true), "\x1b[0;31mx\x1b[0m");
        assert_eq!(Line::new("x", BAD).render(false), "\x1b[0mx\x1b[0m");
    }

    #[test]
    fn nothing_from_outside_controls_the_terminal() {
        assert_eq!(tidy("a\x1b[2Jb\tc"), "ab    c");
        assert_eq!(Line::from("a\x1b[2J\r\nb").render(true), "a[2Jb");
        assert_eq!(reveal("rm \u{202e}txt"), "rm <U+202E>txt");
    }

    #[test]
    fn a_text_keeps_its_own_line_ends() {
        let lines = paragraph("one two\n\nthree\n", PLAIN, 8, Line::from("> "), &Line::from("  "));
        assert_eq!(texts(&lines), ["> one", "  two", "", "  three"]);
    }
}
