//! Markdown for the terminal, also while the model still writes it.

use std::ops::Range;

use pulldown_cmark::{
    Alignment, BlockQuoteKind, CodeBlockKind, Event, HeadingLevel, Options, Parser, Tag, TagEnd,
};

use super::{
    highlight::Highlighter,
    text::{ACCENT, BOLD, DIM, GOOD, Line, PLAIN, Style, tidy},
};

/// What models use beyond plain Markdown.
pub const EXTRAS: Options = Options::ENABLE_TABLES
    .union(Options::ENABLE_STRIKETHROUGH)
    .union(Options::ENABLE_TASKLISTS)
    .union(Options::ENABLE_GFM);

pub struct Rendered {
    pub lines: Vec<Line>,
    /// How many of the lines stay as they are, whatever comes after this text.
    pub stable: usize,
    /// Where the last block begins: its place in the source, and the number of lines before it.
    /// Everything in front of it is complete.
    pub last: (usize, usize),
}

/// Renders Markdown. `follows` tells whether there is something above it, to keep a distance from.
pub fn render(source: &str, width: usize, follows: bool) -> Rendered {
    let complete = source.rfind('\n').map_or(0, |end| end + 1);
    let mut writer = Writer { source, complete, width, follows, ..Writer::default() };
    for (event, range) in Parser::new_ext(source, EXTRAS).into_offset_iter() {
        writer.event(event, range);
    }
    writer.flush();
    Rendered { lines: writer.lines, stable: writer.stable, last: writer.last }
}

/// The lines of a finished text.
pub fn lines(source: &str, width: usize) -> Vec<Line> {
    render(source, width, false).lines
}

enum Container {
    Quote,
    /// The number of the next item, if they have numbers.
    List(Option<u64>),
    /// How far the item is indented.
    Item(usize),
}

struct Code {
    /// `None` if the block is only indented.
    fence: Option<String>,
    text: String,
}

struct Table {
    alignments: Vec<Alignment>,
    rows: Vec<Vec<Line>>,
}

#[derive(Default)]
struct Writer<'a> {
    source: &'a str,
    /// Where the line begins that is still being written. What it belongs to can change: a "2"
    /// after a list becomes its next item with the dot.
    complete: usize,
    width: usize,
    follows: bool,
    lines: Vec<Line>,
    stable: usize,
    last: (usize, usize),
    containers: Vec<Container>,
    /// Whether the innermost container is still empty.
    fresh: bool,
    /// The start of the item that begins, until its first line is written.
    marker: Option<Line>,
    /// The text that is being put together, with its own line breaks.
    text: Vec<Line>,
    styles: Vec<Style>,
    /// Where the links that are open lead, and what they say.
    links: Vec<(String, String)>,
    code: Option<Code>,
    table: Option<Table>,
}

impl Writer<'_> {
    fn event(&mut self, event: Event<'_>, range: Range<usize>) {
        match event {
            Event::Start(tag) => self.start(tag, range.start),
            Event::End(tag) => self.end(tag, range),
            Event::Text(text) => match &mut self.code {
                Some(code) => code.text.push_str(&text),
                None => self.push(&text, self.style()),
            },
            Event::Code(text) | Event::InlineMath(text) | Event::DisplayMath(text) => {
                self.push(&text, self.style().color(super::text::Color::Cyan));
            }
            Event::Html(text) => {
                for line in text.lines() {
                    self.push(line, PLAIN);
                    self.text.push(Line::default());
                }
            }
            Event::InlineHtml(text) if text.starts_with("<br") => self.text.push(Line::default()),
            Event::InlineHtml(text) => self.push(&text, self.style()),
            Event::FootnoteReference(name) => self.push(&format!("[^{name}]"), DIM),
            // Models put a line break where they want one.
            Event::SoftBreak | Event::HardBreak => self.text.push(Line::default()),
            Event::Rule => {
                self.block(range.start);
                let mut line = self.begin_line();
                let length = self.width.saturating_sub(line.width()).min(40);
                line.push("─".repeat(length), DIM);
                self.lines.push(line);
            }
            Event::TaskListMarker(true) => self.push("[x] ", GOOD),
            Event::TaskListMarker(false) => self.push("[ ] ", DIM),
        }
    }

    fn start(&mut self, tag: Tag<'_>, at: usize) {
        match tag {
            Tag::Paragraph | Tag::HtmlBlock => self.block(at),
            Tag::Heading { level, .. } => {
                self.block(at);
                let style = if level == HeadingLevel::H1 { BOLD.underline() } else { BOLD };
                self.styles.push(style);
            }
            Tag::BlockQuote(kind) => {
                self.block(at);
                self.containers.push(Container::Quote);
                self.fresh = true;
                if let Some(kind) = kind {
                    let title = match kind {
                        BlockQuoteKind::Note => "Note",
                        BlockQuoteKind::Tip => "Tip",
                        BlockQuoteKind::Important => "Important",
                        BlockQuoteKind::Warning => "Warning",
                        BlockQuoteKind::Caution => "Caution",
                    };
                    let line = self.begin_line().with(title, ACCENT.bold());
                    self.lines.push(line);
                    self.fresh = true;
                }
            }
            Tag::CodeBlock(kind) => {
                self.block(at);
                let fence = match kind {
                    CodeBlockKind::Fenced(name) => Some(name.to_string()),
                    CodeBlockKind::Indented => None,
                };
                self.code = Some(Code { fence, text: String::new() });
            }
            Tag::List(first) => {
                self.block(at);
                self.containers.push(Container::List(first));
                self.fresh = true;
            }
            Tag::Item => {
                self.block(at);
                let sign = match self.containers.last_mut() {
                    Some(Container::List(Some(number))) => {
                        *number += 1;
                        format!("{}. ", *number - 1)
                    }
                    _ => "- ".to_owned(),
                };
                let before = self.marker.take().unwrap_or_else(|| self.prefix());
                self.containers.push(Container::Item(sign.len()));
                self.marker = Some(before.with(sign, DIM));
                self.fresh = true;
            }
            Tag::Table(alignments) => {
                self.block(at);
                self.table = Some(Table { alignments, rows: Vec::new() });
            }
            Tag::TableHead | Tag::TableRow => {
                if let Some(table) = &mut self.table {
                    table.rows.push(Vec::new());
                }
            }
            Tag::Emphasis => self.styles.push(self.style().italic()),
            Tag::Strong => self.styles.push(self.style().bold()),
            Tag::Strikethrough => self.styles.push(self.style().strike()),
            Tag::Link { dest_url, .. } => {
                self.links.push((dest_url.to_string(), String::new()));
                self.styles.push(self.style().underline());
            }
            Tag::Image { dest_url, .. } => {
                self.push("[image: ", DIM);
                self.links.push((dest_url.to_string(), String::new()));
            }
            _ => {}
        }
    }

    fn end(&mut self, tag: TagEnd, range: Range<usize>) {
        match tag {
            TagEnd::Paragraph | TagEnd::HtmlBlock => self.flush(),
            TagEnd::Heading(_) => {
                self.styles.pop();
                self.flush();
            }
            TagEnd::BlockQuote(_) | TagEnd::List(_) => {
                self.flush();
                self.containers.pop();
                self.fresh = false;
            }
            TagEnd::Item => {
                self.flush();
                if self.marker.is_some() {
                    let line = trimmed(self.begin_line());
                    self.lines.push(line);
                }
                self.containers.pop();
                self.fresh = false;
            }
            TagEnd::CodeBlock => {
                if let Some(code) = self.code.take() {
                    self.code_block(&code, range);
                }
            }
            TagEnd::TableCell => {
                let cell = std::mem::take(&mut self.text);
                if let Some(row) = self.table.as_mut().and_then(|table| table.rows.last_mut()) {
                    let mut line = Line::default();
                    for part in cell {
                        if !line.is_empty() {
                            line.push(" ", PLAIN);
                        }
                        line.append(part);
                    }
                    row.push(line);
                }
            }
            TagEnd::Table => {
                if let Some(table) = self.table.take() {
                    self.table(&table);
                }
            }
            TagEnd::Emphasis | TagEnd::Strong | TagEnd::Strikethrough => {
                self.styles.pop();
            }
            TagEnd::Link => {
                self.styles.pop();
                if let Some((url, text)) = self.links.pop()
                    && url != text
                    && url.strip_prefix("mailto:") != Some(&text)
                {
                    self.push(&format!(" ({url})"), DIM);
                }
            }
            TagEnd::Image => {
                self.push("]", DIM);
                if let Some((url, _)) = self.links.pop() {
                    self.push(&format!(" ({url})"), DIM);
                }
            }
            _ => {}
        }
    }

    fn style(&self) -> Style {
        self.styles.last().copied().unwrap_or(PLAIN)
    }

    fn push(&mut self, text: &str, style: Style) {
        if let Some((_, said)) = self.links.last_mut() {
            said.push_str(text);
        }
        if self.text.is_empty() {
            self.text.push(Line::default());
        }
        if let Some(line) = self.text.last_mut() {
            line.push(tidy(text), style);
        }
    }

    /// Something new begins, so what came before is complete.
    fn block(&mut self, at: usize) {
        self.flush();
        if at < self.complete {
            self.stable = self.lines.len();
            if self.containers.is_empty() {
                self.last = (at, self.lines.len());
            }
        }
        if self.fresh {
            return;
        }
        let in_list = self.containers.iter().any(|one| matches!(one, Container::Item(_)));
        let gap = if self.lines.is_empty() {
            self.follows
        } else {
            // In lists, only blank lines that are really there. Whether a list has any would
            // otherwise depend on items that are still to come.
            !in_list && !matches!(self.containers.last(), Some(Container::List(_)))
                || blank_before(self.source, at)
        };
        if gap {
            self.lines.push(trimmed(self.prefix()));
        }
    }

    /// What stands in front of every line in the containers that are open.
    fn prefix(&self) -> Line {
        let mut line = Line::default();
        for container in &self.containers {
            match container {
                Container::Quote => line.push("│ ", DIM),
                Container::List(_) => {}
                Container::Item(indent) => line.push(" ".repeat(*indent), PLAIN),
            }
        }
        line
    }

    fn begin_line(&mut self) -> Line {
        self.fresh = false;
        self.marker.take().unwrap_or_else(|| self.prefix())
    }

    /// Writes the text that was put together.
    fn flush(&mut self) {
        let mut text = std::mem::take(&mut self.text);
        while text.last().is_some_and(Line::is_empty) {
            text.pop();
        }
        for part in text {
            let mut line = self.begin_line();
            line.append(part);
            self.lines.extend(line.wrap(self.width, &self.prefix()));
        }
    }

    fn code_block(&mut self, code: &Code, range: Range<usize>) {
        let name = code.fence.as_deref().unwrap_or_default().trim();
        let mut highlighter = Highlighter::new(name);
        let first = self.lines.len();
        if code.fence.is_some() {
            let label =
                if name.is_empty() { "╭─".into() } else { format!("╭─ {}", tidy(name)) };
            let top = self.begin_line().with(label, DIM);
            self.lines.push(top);
        }
        for line in code.text.lines() {
            let mut row = self.begin_line();
            row.append(highlighter.line(&tidy(line)));
            self.lines.push(row.whole());
        }
        if code.fence.is_none() {
            return;
        }
        if is_closed(&self.source[range.clone()]) {
            let bottom = self.begin_line().with("╰─", DIM);
            self.lines.push(bottom);
        }
        // Every line of the source is a line here, and those that are complete stay.
        let complete = self.source[range.start..].matches('\n').count();
        if complete > 0 {
            self.stable = (first + complete).min(self.lines.len());
        }
    }

    fn table(&mut self, table: &Table) {
        let columns = table.rows.iter().map(Vec::len).max().unwrap_or(0);
        let indent = self.marker.as_ref().map_or_else(|| self.prefix().width(), Line::width);
        let room = self.width.saturating_sub(indent + 3 * columns.saturating_sub(1));
        let widest = |column: usize| {
            let cells = table.rows.iter().filter_map(|row| row.get(column));
            cells.map(Line::width).max().unwrap_or(0).max(1)
        };
        let mut widths: Vec<usize> = (0..columns).map(widest).collect();
        // The widest column gives way until the table fits.
        while widths.iter().sum::<usize>() > room {
            match widths.iter_mut().max() {
                Some(width) if *width > 4 => *width -= 1,
                _ => break,
            }
        }
        let rows: Vec<Vec<Vec<Line>>> = table
            .rows
            .iter()
            .map(|row| {
                let cell = |(column, width): (usize, &usize)| {
                    row.get(column).cloned().unwrap_or_default().wrap(*width, &Line::default())
                };
                widths.iter().enumerate().map(cell).collect()
            })
            .collect();
        let height = |row: &Vec<Vec<Line>>| row.iter().map(Vec::len).max().unwrap_or(0);
        // Lines between the rows help only if many of them are broken.
        let tall = rows.iter().skip(1).filter(|row| height(row) > 1).count();
        let is_tall = tall * 3 >= rows.len().saturating_sub(1).max(1);
        let bars: Vec<String> = widths.iter().map(|width| "─".repeat(*width)).collect();
        let bars = bars.join("─┼─");
        for (index, row) in rows.iter().enumerate() {
            if index == 1 || (index > 1 && is_tall) {
                let line = self.begin_line().with(bars.clone(), DIM);
                self.lines.push(line);
            }
            for part in 0..height(row) {
                let mut line = self.begin_line();
                for (column, cell) in row.iter().enumerate() {
                    if column > 0 {
                        line.push(" │ ", DIM);
                    }
                    let text = cell.get(part).cloned().unwrap_or_default();
                    let free = widths[column].saturating_sub(text.width());
                    let left = match table.alignments.get(column) {
                        Some(Alignment::Right) => free,
                        Some(Alignment::Center) => free / 2,
                        _ => 0,
                    };
                    line.push(" ".repeat(left), PLAIN);
                    line.append(if index == 0 { text.restyle(Style::bold) } else { text });
                    if column + 1 < columns {
                        line.push(" ".repeat(free - left), PLAIN);
                    }
                }
                self.lines.push(line);
            }
        }
    }
}

/// The line without spaces at its end.
fn trimmed(mut line: Line) -> Line {
    while let Some(last) = line.spans.last_mut() {
        last.text.truncate(last.text.trim_end().len());
        if !last.text.is_empty() {
            break;
        }
        line.spans.pop();
    }
    line
}

/// Whether the line before the one at this place is blank.
fn blank_before(source: &str, at: usize) -> bool {
    let line = source[..at].rfind('\n').unwrap_or(0);
    let before = source[..line].rfind('\n').map_or(0, |end| end + 1);
    line > 0 && source[before..line].trim_matches([' ', '\t', '>', '\r']).is_empty()
}

/// Whether a code block has its second fence.
fn is_closed(block: &str) -> bool {
    let block = block.trim_end();
    let Some((first, rest)) = block.split_once('\n') else { return false };
    let fence = if first.trim_start().starts_with('~') { '~' } else { '`' };
    let last = rest.rsplit('\n').next().unwrap_or_default().trim_matches([' ', '\t', '>', '\r']);
    last.len() >= 3 && last.chars().all(|c| c == fence)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn shown(source: &str, width: usize) -> String {
        let lines: Vec<String> = lines(source, width).iter().map(Line::text).collect();
        lines.join("\n")
    }

    #[test]
    fn text_has_its_usual_parts() {
        let source = "# Title\nSome **bold** and `code`,\nnext line\n\nA [link](http://x.y) and <http://z.z>.\n\n---\n> quoted\n> > twice\n\n![pic](a.png)";
        assert_eq!(
            shown(source, 40),
            "Title\n\nSome bold and code,\nnext line\n\nA link (http://x.y) and http://z.z.\n\n────────────────────────────────────────\n\n│ quoted\n│\n│ │ twice\n\n[image: pic] (a.png)"
        );
        let all = lines(source, 40);
        assert_eq!(all[0].spans[0].style, BOLD.underline());
        assert_eq!(all[2].spans[1].style, BOLD);
        assert_eq!(all[2].spans[3].style, ACCENT);
    }

    #[test]
    fn lists_keep_their_shape() {
        let source = "Do:\n- one\n- two is a longer text\n  1. first\n  2. second\n\n     more\n- [x] done\n-\n\n1. a\n\n2. b";
        assert_eq!(
            shown(source, 14),
            "Do:\n\n- one\n- two is a\n  longer text\n  1. first\n  2. second\n\n     more\n- [x] done\n-\n\n1. a\n\n2. b"
        );
        assert_eq!(shown("- - a\n  - b\n- ```\n  c\n  ```", 14), "- - a\n  - b\n- ╭─\n  c\n  ╰─");
    }

    #[test]
    fn code_is_not_broken() {
        let source =
            "Run:\n```sh\necho a very long line that goes on\n\tb\n```\nand\n\n    indented";
        let all = lines(source, 12);
        let texts: Vec<String> = all.iter().map(Line::text).collect();
        assert_eq!(
            texts,
            [
                "Run:",
                "",
                "╭─ sh",
                "echo a very long line that goes on",
                "    b",
                "╰─",
                "",
                "and",
                "",
                "indented"
            ]
        );
        assert!(all[3].whole && !all[0].whole);
    }

    #[test]
    fn tables_fit() {
        let source =
            "| Name | What it is |\n|:--|--:|\n| a | short |\n| b | `x` and some more words |\n";
        let wide = [
            "Name │            What it is",
            "─────┼──────────────────────",
            "a    │                 short",
            "b    │ x and some more words",
        ];
        assert_eq!(shown(source, 40), wide.join("\n"));
        let narrow = [
            "Name │    What it is",
            "─────┼──────────────",
            "a    │         short",
            "─────┼──────────────",
            "b    │    x and some",
            "     │    more words",
        ];
        assert_eq!(shown(source, 20), narrow.join("\n"));
    }

    /// Feeds a text piece by piece and prints lines as soon as they are stable.
    fn stream(source: &str, width: usize) -> Vec<Line> {
        let mut printed: Vec<Line> = Vec::new();
        let (mut start, mut done) = (0, 0);
        for end in (1..=source.len()).filter(|end| source.is_char_boundary(*end)) {
            let part = render(&source[start..end], width, !printed.is_empty() && start > 0);
            assert!(part.stable >= done, "at {end}: {:?}", &source[start..end]);
            printed.extend_from_slice(&part.lines[done..part.stable]);
            done = part.stable;
            let (at, lines) = part.last;
            if at > 0 && lines <= done {
                start += at;
                done -= lines;
            }
        }
        let rest = render(&source[start..], width, start > 0);
        printed.extend_from_slice(&rest.lines[done..]);
        printed
    }

    #[test]
    fn a_text_looks_the_same_when_it_arrives_in_pieces() {
        for source in [
            "# Title\n\nSome **bold** text that needs to be broken into lines.\n\n- one\n- two\n  - three\n\n- four\n\nEnd",
            "Code:\n\n```rust\nfn main() {\n    /* one\n    two */\n}\n```\n\nAfter.\n\n```\nopen\nend",
            "1. a\n   ```sh\n   ls\n   ```\n2. b\n\n> quote\n>\n> - x\n> - y\n\n| a | b |\n|---|---|\n| 1 | 2 |\n\nlast",
            "a\n===\n\nb\n---\nc\n\n***\n\n<div>\nhtml\n</div>\n\nd",
        ] {
            let whole = lines(source, 20);
            assert_eq!(stream(source, 20), whole, "{source}");
        }
        // Long code arrives line by line.
        let part = render("```\na\nb\nc", 20, false);
        assert_eq!((part.lines.len(), part.stable), (4, 3));
        assert_eq!(render("```\na\nb\n", 20, false).stable, 3);
        assert_eq!(render("```ru", 20, false).stable, 0);
    }
}
