//! Draws below the shell prompt instead of taking over the terminal.
//!
//! Finished lines are printed once and then belong to the terminal, which scrolls, searches and
//! copies them as always. Only the live area at the bottom is drawn again, and of that only the
//! rows that changed.

use std::{
    fmt::Write as _,
    io::{self, Write},
};

use super::text::Line;

/// The terminal shows everything between these at once, if it knows them.
const BEGIN: &str = "\x1b[?2026h\x1b[?25l";
const END: &str = "\x1b[?2026l";

pub struct Screen<W> {
    out: W,
    columns: usize,
    height: usize,
    colors: bool,
    /// The live area as it was drawn.
    rows: Vec<String>,
    /// The row of the live area that the cursor is in.
    at: usize,
}

impl<W: Write> Screen<W> {
    pub fn new(out: W, (columns, height): (usize, usize), colors: bool) -> Self {
        Self { out, columns, height, colors, rows: Vec::new(), at: 0 }
    }

    /// How wide a line can be. The last column stays free, because terminals differ in what
    /// happens there.
    pub fn width(&self) -> usize {
        self.columns.saturating_sub(1).max(4)
    }

    pub fn height(&self) -> usize {
        self.height.max(3)
    }

    /// Takes over a new size. If this returns true, nothing on the screen is where it was, and
    /// everything has to be printed again.
    pub fn resize(&mut self, (columns, height): (usize, usize)) -> bool {
        let lost = columns != self.columns || height < self.rows.len();
        (self.columns, self.height) = (columns, height);
        lost
    }

    /// Prints `finished` above the live area, and draws the live area. The cursor is given as a
    /// line of the live area and a column. Without one it is hidden.
    pub fn draw(
        &mut self,
        finished: &[Line],
        live: &[Line],
        cursor: Option<(usize, usize)>,
    ) -> io::Result<()> {
        let (rows, cursor) = self.arrange(live, cursor);
        if finished.is_empty() && rows == self.rows && cursor.is_some_and(|(row, _)| row == self.at)
        {
            // Only the column can have changed.
            return self.put_cursor(cursor);
        }
        let mut out = String::from(BEGIN);
        if self.at > 0 {
            let _ = write!(out, "\x1b[{}A", self.at);
        }
        out.push('\r');
        let mut at = 0;
        let mut go_to = |row: usize, out: &mut String| {
            while at < row {
                out.push_str("\r\n");
                at += 1;
            }
        };
        if finished.is_empty() {
            for (index, row) in rows.iter().enumerate() {
                if self.rows.get(index) != Some(row) {
                    go_to(index, &mut out);
                    out.push('\r');
                    out.push_str(row);
                    out.push_str("\x1b[K");
                }
            }
            if self.rows.len() > rows.len() {
                go_to(rows.len(), &mut out);
                out.push_str("\r\x1b[J");
            }
        } else {
            for line in finished {
                out.push_str(&line.render(self.colors));
                // In the last column this would erase the last character.
                if line.is_empty() || !line.width().is_multiple_of(self.columns) {
                    out.push_str("\x1b[K");
                }
                out.push_str("\r\n");
            }
            for (index, row) in rows.iter().enumerate() {
                go_to(index, &mut out);
                out.push_str(row);
                out.push_str("\x1b[K");
            }
            out.push_str("\x1b[J");
        }
        let (row, column) = cursor.unwrap_or((rows.len().saturating_sub(1), 0));
        go_to(row, &mut out);
        if at > row {
            let _ = write!(out, "\x1b[{}A", at - row);
        }
        place(column, cursor.is_some(), &mut out);
        out.push_str(END);
        self.rows = rows;
        self.at = row;
        self.write(&out)
    }

    /// The rows of the live area. If it does not fit, the end is what matters.
    fn arrange(
        &self,
        live: &[Line],
        cursor: Option<(usize, usize)>,
    ) -> (Vec<String>, Option<(usize, usize)>) {
        let mut rows = Vec::with_capacity(live.len());
        let mut found = None;
        for (index, line) in live.iter().enumerate() {
            if let Some((_, column)) = cursor.filter(|(row, _)| *row == index) {
                found = Some((rows.len(), column.min(self.width())));
            }
            for row in line.split(self.width()) {
                rows.push(row.render(self.colors));
            }
        }
        let extra = rows.len().saturating_sub(self.height());
        rows.drain(..extra);
        (rows, found.map(|(row, column)| (row.saturating_sub(extra), column)))
    }

    fn put_cursor(&mut self, cursor: Option<(usize, usize)>) -> io::Result<()> {
        let mut out = String::new();
        place(cursor.map_or(0, |(_, column)| column), cursor.is_some(), &mut out);
        self.write(&out)
    }

    /// Empties the terminal, with everything that has scrolled away.
    pub fn clear(&mut self) -> io::Result<()> {
        self.rows.clear();
        self.at = 0;
        self.write("\x1b[2J\x1b[3J\x1b[H")
    }

    /// Removes the live area and shows the cursor where it began.
    pub fn leave(&mut self) -> io::Result<()> {
        self.draw(&[], &[], None)?;
        self.write("\r\x1b[J\x1b[?25h")
    }

    /// Sends something else to the terminal that shows nothing, like a title.
    pub fn write(&mut self, sequence: &str) -> io::Result<()> {
        self.out.write_all(sequence.as_bytes())?;
        self.out.flush()
    }
}

fn place(column: usize, visible: bool, out: &mut String) {
    out.push('\r');
    if column > 0 {
        let _ = write!(out, "\x1b[{column}C");
    }
    if visible {
        out.push_str("\x1b[?25h");
    }
}

#[cfg(test)]
mod tests {
    use std::num::NonZero;

    use super::*;
    use crate::cli::tui::text::{BOLD, PLAIN};

    fn screen(columns: u16, height: u16) -> Screen<vt100::Parser> {
        let size = |value| NonZero::new(value).unwrap();
        let terminal = vt100::Parser::new(size(height), size(columns), 1000);
        Screen::new(terminal, (columns.into(), height.into()), true)
    }

    fn lines(text: &str) -> Vec<Line> {
        text.split('\n').map(Line::from).collect()
    }

    impl Screen<vt100::Parser> {
        /// Everything that was ever printed, as if one had scrolled up.
        fn everything(&mut self) -> String {
            let (_, columns) = self.out.screen().size();
            let mut all = Vec::new();
            for offset in (0..=self.out.screen().scrollback_len()).rev() {
                self.out.screen_mut().set_scrollback(offset);
                let rows = self.out.screen().rows(0, columns.get());
                all.extend(rows.take(if offset > 0 { 1 } else { usize::MAX }));
            }
            all.join("\n").trim_end().to_owned()
        }

        fn cursor(&self) -> (u16, u16) {
            self.out.screen().cursor_position()
        }
    }

    #[test]
    fn finished_lines_stay_and_the_live_area_moves_down() {
        let mut screen = screen(20, 6);
        screen.draw(&[], &lines("live 1\n> "), Some((1, 2))).unwrap();
        assert_eq!(screen.everything(), "live 1\n>");
        assert_eq!(screen.cursor(), (1, 2));
        screen.draw(&lines("done 1\ndone 2"), &lines("live 2\n> ab"), Some((1, 4))).unwrap();
        assert_eq!(screen.everything(), "done 1\ndone 2\nlive 2\n> ab");
        for number in 3..=20 {
            let done = lines(&format!("done {number}"));
            screen.draw(&done, &lines("live\n>"), Some((1, 1))).unwrap();
        }
        let expected: Vec<String> = (1..=20).map(|number| format!("done {number}")).collect();
        assert_eq!(screen.everything(), format!("{}\nlive\n>", expected.join("\n")));
        assert_eq!(screen.cursor(), (5, 1));
    }

    #[test]
    fn only_changed_rows_are_drawn() {
        let mut screen = screen(20, 10);
        screen.draw(&[], &lines("a\nb\nc\nd"), Some((3, 1))).unwrap();
        // The terminal has something else in the first row now. It stays, because nobody drew
        // over it.
        screen.write("\x1b7\x1b[1;1Hx\x1b8").unwrap();
        screen.draw(&[], &lines("a\nB\nc\nd\ne"), Some((1, 0))).unwrap();
        assert_eq!(screen.everything(), "x\nB\nc\nd\ne");
        assert_eq!(screen.cursor(), (1, 0));
        screen.draw(&[], &lines("a\nB"), Some((0, 1))).unwrap();
        assert_eq!(screen.everything(), "x\nB");
        // The cursor alone can move, too.
        screen.draw(&[], &lines("a\nB"), Some((0, 0))).unwrap();
        assert_eq!(screen.cursor(), (0, 0));
        screen.draw(&[], &lines("a\nB"), Some((1, 1))).unwrap();
        assert_eq!(screen.cursor(), (1, 1));
        screen.draw(&[], &lines("a\nB"), None).unwrap();
        assert!(screen.out.screen().hide_cursor());
        screen.leave().unwrap();
        assert_eq!(screen.everything(), "");
        assert!(!screen.out.screen().hide_cursor());
    }

    #[test]
    fn long_lines_are_left_to_the_terminal_once_they_are_finished() {
        let mut screen = screen(10, 8);
        let long = Line::from("0123456789abcdefghij").whole();
        screen.draw(&[], &[long.clone(), Line::from(">")], Some((1, 1))).unwrap();
        assert_eq!(screen.everything(), "012345678\n9abcdefgh\nij\n>");
        assert_eq!(screen.cursor(), (3, 1));
        screen.draw(&[long, Line::from("next")], &[Line::from(">")], Some((0, 1))).unwrap();
        assert_eq!(screen.everything(), "0123456789\nabcdefghij\nnext\n>");
        assert!(screen.out.screen().row_wrapped(0));
    }

    #[test]
    fn a_live_area_that_does_not_fit_shows_its_end() {
        let mut screen = screen(20, 4);
        screen.draw(&lines("before"), &lines("1\n2\n3\n4\n5\n6"), Some((5, 1))).unwrap();
        assert_eq!(screen.everything(), "before\n3\n4\n5\n6");
        assert_eq!(screen.cursor(), (3, 1));
        screen.draw(&[], &lines("1\n2"), Some((1, 0))).unwrap();
        assert_eq!(screen.everything(), "before\n1\n2");
    }

    #[test]
    fn a_new_width_needs_a_new_start() {
        let mut screen = screen(20, 5);
        screen.draw(&lines("a"), &lines("1\n2\n3"), None).unwrap();
        assert!(!screen.resize((20, 9)));
        assert!(!screen.resize((20, 3)));
        assert!(screen.resize((20, 2)));
        assert!(screen.resize((30, 9)));
        screen.clear().unwrap();
        assert_eq!(screen.everything(), "");
        assert_eq!(screen.cursor(), (0, 0));
        let styled = Line::new("a", BOLD).with("b", PLAIN);
        screen.draw(&[styled], &[], None).unwrap();
        let cells = screen.out.screen();
        assert!(cells.cell(0, 0).unwrap().bold() && !cells.cell(0, 1).unwrap().bold());
    }
}
