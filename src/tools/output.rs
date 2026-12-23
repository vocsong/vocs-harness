//! Keeps long output within limits. Whatever is cut is announced, and stays available in a file.

use std::{
    fs::File,
    io::Write,
    path::{Path, PathBuf},
};

use crate::{
    read,
    util::{format_size, random_id},
};

pub const MAX_LINES: usize = 2000;
pub const MAX_BYTES: usize = 50 * 1024;

/// A part of a longer text.
#[derive(Debug, Clone, PartialEq)]
pub struct Part {
    pub text: String,
    /// How many lines the part has.
    pub lines: usize,
    pub total_lines: usize,
    /// A single line was too long to show in full.
    pub cut_line: bool,
}

impl Part {
    pub fn is_whole(&self) -> bool {
        self.lines == self.total_lines && !self.cut_line
    }
}

/// The number of lines, where a newline at the end does not start another one.
pub fn count_lines(text: &str) -> usize {
    text.lines().count()
}

/// The largest prefix of whole characters within `max` bytes.
pub fn floor(text: &str, max: usize) -> &str {
    &text[..text.floor_char_boundary(max)]
}

/// Whole lines from the start.
pub fn head(text: &str, max_lines: usize, max_bytes: usize) -> Part {
    let total_lines = count_lines(text);
    let mut end = 0;
    let mut lines = 0;
    for line in text.split_inclusive('\n').take(max_lines) {
        // The newline of the last line does not have to fit.
        if end + line.trim_end_matches('\n').len() > max_bytes {
            break;
        }
        end += line.len();
        lines += 1;
    }
    if lines == 0 && total_lines > 0 {
        return Part {
            text: floor(text, max_bytes).to_owned(),
            lines: 1,
            total_lines,
            cut_line: true,
        };
    }
    let part = if lines < total_lines { text[..end].trim_end_matches('\n') } else { text };
    Part { text: part.to_owned(), lines, total_lines, cut_line: false }
}

/// Whole lines from the end.
pub fn tail(text: &str, max_lines: usize, max_bytes: usize) -> Part {
    let total_lines = count_lines(text);
    let mut start = text.len();
    let mut lines = 0;
    for line in text.split_inclusive('\n').rev().take(max_lines) {
        if text.len() - (start - line.len()) > max_bytes {
            break;
        }
        start -= line.len();
        lines += 1;
    }
    if lines == 0 && total_lines > 0 {
        let from = text.ceil_char_boundary(text.len().saturating_sub(max_bytes));
        return Part { text: text[from..].to_owned(), lines: 1, total_lines, cut_line: true };
    }
    Part { text: text[start..].to_owned(), lines, total_lines, cut_line: false }
}

/// Cuts a long text after its first lines, and saves all of it in a file that the model can read.
pub fn shorten(text: &str, logs: &Path, kind: &str) -> String {
    let part = head(text, MAX_LINES, MAX_BYTES);
    if part.is_whole() {
        return part.text;
    }
    let path = logs.join(format!("{kind}-{}.md", random_id(8)));
    let saved = std::fs::create_dir_all(logs).and_then(|()| std::fs::write(&path, text));
    let rest = match saved {
        Ok(()) => format!("The full text is in {}.", path.display()),
        Err(error) => format!("The full text could not be saved: {error}."),
    };
    let shown = if part.cut_line {
        format!("the start of line 1 of {}", part.total_lines)
    } else {
        format!("lines 1-{} of {}", part.lines, part.total_lines)
    };
    format!("{}\n\n[Showing {shown}. {rest}]", part.text)
}

/// Collects the output of a command: the end in memory, and everything in a file if it is long.
#[derive(Debug)]
pub struct Collector {
    /// The end of the output, at least twice what is shown.
    recent: Vec<u8>,
    bytes: usize,
    newlines: usize,
    log: PathBuf,
    file: Option<File>,
    /// The file stops here, because a command such as `yes` would fill the disk.
    max_log: usize,
}

impl Collector {
    pub fn new(log: PathBuf) -> Self {
        let max_log = read::MAX_SIZE;
        Self { recent: Vec::new(), bytes: 0, newlines: 0, log, file: None, max_log }
    }

    /// Writes the log from the start, for output that others want to follow.
    pub fn with_log(log: PathBuf) -> std::io::Result<Self> {
        let mut collector = Self::new(log);
        collector.open()?;
        Ok(collector)
    }

    fn open(&mut self) -> std::io::Result<()> {
        if let Some(dir) = self.log.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let mut file = File::create(&self.log)?;
        file.write_all(&self.recent)?;
        self.file = Some(file);
        Ok(())
    }

    pub fn push(&mut self, chunk: &[u8]) {
        let room = self.max_log.saturating_sub(self.bytes);
        self.bytes += chunk.len();
        self.newlines += chunk.iter().filter(|byte| **byte == b'\n').count();
        self.recent.extend_from_slice(chunk);
        match &mut self.file {
            Some(file) => {
                let _ = file.write_all(&chunk[..chunk.len().min(room)]);
            }
            None if self.bytes > MAX_BYTES || self.newlines > MAX_LINES => {
                let _ = self.open();
            }
            None => {}
        }
        if self.recent.len() > 4 * MAX_BYTES {
            self.recent.drain(..self.recent.len() - 2 * MAX_BYTES);
        }
    }

    pub fn log(&self) -> Option<&Path> {
        self.file.as_ref().map(|_| self.log.as_path())
    }

    pub fn is_empty(&self) -> bool {
        self.bytes == 0
    }

    /// The end of the output as plain text, and a note about what is missing.
    pub fn text(&self) -> (String, Option<String>) {
        let recent = clean(&String::from_utf8_lossy(&self.recent));
        let part = tail(&recent, MAX_LINES, MAX_BYTES);
        let whole = part.is_whole() && self.recent.len() == self.bytes;
        let text = part.text.trim_end().to_owned();
        if whole {
            return (text, None);
        }
        let ends_open = self.recent.last().is_some_and(|byte| *byte != b'\n');
        let total = self.newlines + usize::from(ends_open);
        let shown = if part.cut_line {
            format!("the end of line {total}")
        } else {
            format!("lines {}-{total} of {total}", (total + 1).saturating_sub(part.lines).max(1))
        };
        let full = match self.log() {
            Some(log) if self.bytes > self.max_log => {
                format!("The first {}: {}", format_size(self.max_log as u64), log.display())
            }
            Some(log) => format!("Full output: {}", log.display()),
            None => "The full output could not be saved".into(),
        };
        (text, Some(format!("[Showing {shown}. {full}]")))
    }

    /// The last lines, for showing progress.
    pub fn preview(&self, lines: usize) -> String {
        let from = self.recent.len().saturating_sub(8 * 1024);
        let recent = clean(&String::from_utf8_lossy(&self.recent[from..]));
        tail(recent.trim_end(), lines, 8 * 1024).text
    }
}

/// Turns terminal output into plain text: no escape sequences or control characters, and only the
/// final state of a line that was redrawn.
pub fn clean(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for line in text.split_inclusive('\n') {
        let (body, end) = match line.strip_suffix('\n') {
            Some(body) => (body.strip_suffix('\r').unwrap_or(body), "\n"),
            None => (line, ""),
        };
        // A carriage return goes back to the start of the line, as progress bars do.
        let body = body.trim_end_matches('\r');
        let body = body.rsplit('\r').next().unwrap_or(body);
        strip_escapes(body, &mut out);
        out.push_str(end);
    }
    out
}

fn strip_escapes(text: &str, out: &mut String) {
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\u{1b}' => match chars.next() {
                Some('[') => {
                    while chars.next().is_some_and(|c| !('\u{40}'..='\u{7e}').contains(&c)) {}
                }
                // Titles, links and other strings end with a bell or `ESC \`.
                Some(']' | 'P' | '_' | '^') => {
                    while let Some(c) = chars.next() {
                        if c == '\u{7}' || (c == '\u{1b}' && chars.next_if_eq(&'\\').is_some()) {
                            break;
                        }
                    }
                }
                Some('(' | ')') => {
                    chars.next();
                }
                _ => {}
            },
            '\t' => out.push('\t'),
            c if c.is_control() => {}
            c => out.push(c),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn head_keeps_whole_lines() {
        let part = head("a\nb\nc\n", 2, 100);
        assert_eq!((part.text.as_str(), part.lines, part.total_lines), ("a\nb", 2, 3));
        assert!(head("a\nb\n", 2, 100).is_whole());
        assert_eq!(head("a\nb\n", 2, 100).text, "a\nb\n");
        assert_eq!(head("aaaa\nbbbb\ncc", 10, 9).text, "aaaa\nbbbb");
        assert_eq!(head("aaaa\nbbbb\ncc", 10, 8).text, "aaaa");
        let long = head("ääää", 10, 5);
        assert_eq!((long.text.as_str(), long.cut_line), ("ää", true));
        assert!(head("", 10, 10).is_whole());
    }

    #[test]
    fn tail_keeps_whole_lines() {
        let part = tail("a\nb\nc\n", 2, 100);
        assert_eq!((part.text.as_str(), part.lines, part.total_lines), ("b\nc\n", 2, 3));
        assert_eq!(tail("aaaa\nbbbb\ncc", 10, 7).text, "bbbb\ncc");
        let long = tail("ääää", 10, 5);
        assert_eq!((long.text.as_str(), long.cut_line), ("ää", true));
        assert!(tail("", 10, 10).is_whole());
    }

    #[test]
    fn terminal_output_becomes_plain_text() {
        assert_eq!(clean("\u{1b}[31mred\u{1b}[0m\r\n"), "red\n");
        assert_eq!(clean(" 10%\r 50%\r100%\ndone"), "100%\ndone");
        assert_eq!(clean("\u{1b}]8;;http://x\u{1b}\\link\u{1b}]8;;\u{7}\tb\u{0}"), "link\tb");
    }

    #[test]
    fn long_output_is_saved_and_announced() {
        let dir = tempfile::tempdir().unwrap();
        let mut collector = Collector::new(dir.path().join("logs/a.log"));
        collector.push(b"one\n");
        assert_eq!(collector.text(), ("one".into(), None));
        assert!(collector.log().is_none());
        for number in 2..=30_000 {
            collector.push(format!("line {number}\n").as_bytes());
        }
        let (text, note) = collector.text();
        assert!(text.ends_with("line 30000"));
        assert!(text.len() <= MAX_BYTES && count_lines(&text) == MAX_LINES);
        let note = note.unwrap();
        assert!(note.starts_with("[Showing lines 28001-30000 of 30000. Full output: "), "{note}");
        let log = std::fs::read_to_string(collector.log().unwrap()).unwrap();
        assert!(log.starts_with("one\nline 2\n") && log.ends_with("line 30000\n"));
    }

    #[test]
    fn a_log_has_a_limit() {
        let dir = tempfile::tempdir().unwrap();
        let mut collector = Collector::with_log(dir.path().join("a.log")).unwrap();
        assert_eq!(collector.max_log, read::MAX_SIZE);
        collector.max_log = 100 * 1024 + 1;
        for _ in 0..200 {
            collector.push(&b"y\n".repeat(512));
        }
        let (text, note) = collector.text();
        assert!(text.ends_with("y\ny"));
        let note = note.unwrap();
        assert!(note.contains("of 102400. The first 100.0 KB: "), "{note}");
        let log = std::fs::read(collector.log().unwrap()).unwrap();
        assert_eq!(log.len(), collector.max_log);
    }

    #[test]
    fn one_endless_line_is_cut() {
        let dir = tempfile::tempdir().unwrap();
        let mut collector = Collector::new(dir.path().join("a.log"));
        collector.push("x".repeat(300_000).as_bytes());
        let (text, note) = collector.text();
        assert_eq!(text.len(), MAX_BYTES);
        assert!(note.unwrap().starts_with("[Showing the end of line 1."));
    }
}
