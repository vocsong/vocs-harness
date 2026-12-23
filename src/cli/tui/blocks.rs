//! The conversation as the user sees it: messages, replies, tool calls and notices.
//!
//! Blocks are printed in their order as soon as they are finished. Those that still change are
//! drawn in the live area until then.

use std::{
    collections::{HashMap, HashSet, VecDeque},
    path::Path,
    time::{Duration, Instant},
};

use serde_json::Value;

use super::{
    highlight::Highlighter,
    markdown::{self, render},
    text::{ACCENT, BAD, BOLD, DIM, GOOD, Line, PLAIN, Style, WARNING, paragraph, reveal, tidy},
};
use crate::{
    agent::{AgentEvent, Level, Outcome},
    cli::input::attached,
    tools::{label, text_arg},
    types::{Block as Content, ResultContent, ToolResult, Usage},
    util::{first_line, format_cost, format_duration, format_tokens, plural},
};

// How much is shown of something until the user asks for details.
const COMMAND: usize = 4;
const OUTPUT: usize = 5;
const OWN_OUTPUT: usize = 30;
const DIFF: usize = 30;
const FILE: usize = 10;
const MESSAGE: usize = 20;
const STEPS: usize = 3;

/// Runs that took at least this long say so at their end.
const LONG_RUN: Duration = Duration::from_secs(30);

/// How to put things.
struct Look<'a> {
    width: usize,
    details: bool,
    /// The key that shows the details.
    key: &'a str,
}

impl Look<'_> {
    fn more(&self, count: usize, indent: &str) -> Line {
        let key = if self.key.is_empty() { String::new() } else { format!(" ({})", self.key) };
        Line::new(format!("{indent}… {}{key}", more(count, "line")), DIM)
    }

    /// The first lines, and how many are missing.
    fn head(&self, mut lines: Vec<Line>, max: usize, indent: &str) -> Vec<Line> {
        // A note that takes the place of one line would be silly.
        if !self.details && lines.len() > max + 1 {
            let left = lines.split_off(max).len();
            lines.push(self.more(left, indent));
        }
        lines
    }

    /// The last lines, and how many are missing.
    fn tail(&self, mut lines: Vec<Line>, max: usize, indent: &str) -> Vec<Line> {
        if !self.details && lines.len() > max + 1 {
            let left = lines.len() - max;
            lines.drain(..left);
            lines.insert(0, self.more(left, indent));
        }
        lines
    }

    /// Plain output, below what it belongs to.
    fn output(&self, text: &str, style: Style) -> Vec<Line> {
        let text = tidy(text);
        let lines = text.trim_end().lines().map(|line| {
            let line = Line::new(format!("  {line}"), style);
            if self.details { line.whole() } else { line.cut(self.width) }
        });
        lines.collect()
    }
}

/// "12 more lines"
pub fn more(count: usize, unit: &str) -> String {
    plural(count, unit).replacen(' ', " more ", 1)
}

/// A duration in whole seconds, for clocks that run.
pub fn clock(duration: Duration) -> String {
    match duration.as_secs() {
        seconds @ 0..60 => format!("{seconds}s"),
        _ => format_duration(duration),
    }
}

/// What a tool call is shown as: "Read src/main.rs".
pub fn call_title(name: &str, title: &str) -> Line {
    let title = first_line(&tidy(title), 400);
    match (label(name), name) {
        ("", "bash" | "shell") => Line::new("$ ", DIM).with(title, PLAIN),
        ("", _) => Line::new(if title.is_empty() { name } else { &title }, PLAIN),
        (label, _) => Line::new(label, BOLD).with(format!(" {title}"), PLAIN),
    }
}

/// A unified diff with line numbers. New files are shown as code.
pub fn diff(details: &Value, width: usize) -> Vec<Line> {
    let text = text_arg(details, "diff");
    let numbers = text.lines().filter_map(hunk_start).map(|(old, new)| old.max(new)).max();
    let digits = (numbers.unwrap_or(1) + text.lines().count()).to_string().len();
    let mut code =
        (details["created"] == true).then(|| Highlighter::new(text_arg(details, "path")));
    let blank = Line::from(" ".repeat(digits + 5).as_str());
    let mut lines = Vec::new();
    let (mut old, mut new) = (1, 1);
    for line in text.lines() {
        if let Some(start) = hunk_start(line) {
            if !lines.is_empty() {
                lines.push(Line::new(format!("  {:>digits$}", "…"), DIM));
            }
            (old, new) = start;
            continue;
        }
        let Some((sign, text)) = line.split_at_checked(1) else { continue };
        let (number, style) = match sign {
            "+" => (new, GOOD),
            "-" => (old, BAD),
            " " => (new, PLAIN),
            // "\ No newline at end of file"
            _ => {
                lines.push(blank.clone().with(text.trim(), DIM));
                continue;
            }
        };
        old += usize::from(sign != "+");
        new += usize::from(sign != "-");
        let text = reveal(text);
        let (sign, text) = match &mut code {
            Some(code) => (" ", code.line(&text)),
            None => (sign, Line::new(text, style)),
        };
        let mut start = Line::new(format!("  {number:>digits$} "), DIM).with(sign, style);
        start.push(" ", PLAIN);
        for row in text.split(width.saturating_sub(blank.width())) {
            start.append(row);
            lines.push(std::mem::replace(&mut start, blank.clone()));
        }
    }
    if details["cut"] == true {
        lines.push(Line::new("  … The rest is too long to be shown here.", WARNING));
    }
    lines
}

/// Reads `@@ -1,5 +1,6 @@`.
fn hunk_start(line: &str) -> Option<(usize, usize)> {
    let (old, new) = line.strip_prefix("@@ -")?.split_once(" +")?;
    let number = |text: &str| text.split([',', ' ']).next()?.parse().ok();
    Some((number(old)?, number(new)?))
}

/// Tokens and cost, for the end of a line.
pub fn spent(usage: &Usage) -> String {
    let mut text = format!("{} tokens", format_tokens(usage.prompt_tokens() + usage.output));
    if usage.cost > 0.0 {
        text.push_str(&format!(" · {}", format_cost(usage.cost)));
    }
    text
}

// Tool calls -------------------------------------------------------------------------------------

enum State {
    Running(Instant),
    Ended,
    Failed,
}

struct Call {
    id: String,
    name: String,
    title: String,
    state: State,
    output: String,
    images: usize,
    details: Value,
    /// What the subagent behind it did last, and how much that was in all.
    steps: VecDeque<Line>,
    count: usize,
}

impl Call {
    fn new(id: &str, name: &str, title: &str) -> Self {
        Self {
            id: id.to_owned(),
            name: name.to_owned(),
            title: title.to_owned(),
            state: State::Running(Instant::now()),
            output: String::new(),
            images: 0,
            details: Value::Null,
            steps: VecDeque::new(),
            count: 0,
        }
    }

    fn end(&mut self, result: &ToolResult) {
        self.state = if result.is_error { State::Failed } else { State::Ended };
        self.output = result.text();
        let images = result.content.iter();
        self.images = images.filter(|part| matches!(part, ResultContent::Image { .. })).count();
        self.details = result.details.clone().unwrap_or_default();
        self.steps.clear();
    }

    fn is_open(&self) -> bool {
        matches!(self.state, State::Running(_))
    }

    /// Whether it is one of those that come in rows and need only one line.
    fn is_slim(&self, look: &Look<'_>) -> bool {
        let looks = matches!(self.name.as_str(), "read" | "grep" | "glob" | "web_fetch" | "jobs");
        looks && !look.details
    }

    fn lines(&self, look: &Look<'_>) -> Vec<Line> {
        let mut lines = self.head(look);
        lines.extend(self.body(look));
        lines
    }

    fn head(&self, look: &Look<'_>) -> Vec<Line> {
        let mark = match self.state {
            State::Running(_) => ACCENT,
            State::Ended => GOOD,
            State::Failed => BAD,
        };
        let mut start = Line::new("● ", mark);
        let mut info = Line::default();
        for (text, style) in self.info() {
            info.push(if info.is_empty() { "  " } else { " · " }, DIM);
            info.push(text, style);
        }
        let room = look.width.saturating_sub(info.width()).max(look.width / 2);
        if !matches!(self.name.as_str(), "bash" | "shell") {
            start.append(match self.name.as_str() {
                // It was printed in full just before.
                "exit_plan" => Line::new("Plan", BOLD),
                name => call_title(name, &self.title),
            });
            let mut line = start.cut(room);
            line.append(info);
            return vec![line];
        }
        if self.name == "shell" {
            start = Line::new("! ", ACCENT.bold());
        } else {
            start.push("$ ", DIM);
        }
        let style = if self.name == "shell" { BOLD } else { PLAIN };
        let command = tidy(&self.title);
        let mut lines = Vec::new();
        for text in command.trim().lines() {
            start.push(text, style);
            let line = std::mem::replace(&mut start, Line::from("    "));
            lines.push(if look.details { line.whole() } else { line });
        }
        if let Some(first) = lines.first_mut() {
            if !look.details || first.width() + info.width() <= look.width {
                *first = first.cut(room);
                first.append(info);
            } else {
                lines.push(Line::from("  "));
                lines.last_mut().expect("just added").append(info);
            }
        }
        let lines = look.head(lines, COMMAND, "    ");
        if look.details { lines } else { lines.iter().map(|line| line.cut(look.width)).collect() }
    }

    /// What came of it, in a few words.
    fn info(&self) -> Vec<(String, Style)> {
        let details = &self.details;
        let mut info = Vec::new();
        if let State::Running(since) = self.state {
            if self.name == "agent" && self.count > 0 {
                info.push((plural(self.count, "call"), DIM));
            }
            if since.elapsed() >= Duration::from_secs(2) {
                info.push((clock(since.elapsed()), DIM));
            }
            return info;
        }
        if self.name == "exit_plan" && matches!(self.state, State::Ended) {
            info.push(("approved".into(), GOOD));
        }
        if let Some(summary) = details["summary"].as_str() {
            info.push((first_line(&tidy(summary), 60), DIM));
        }
        if let (Some(added), Some(removed)) =
            (details["added"].as_u64(), details["removed"].as_u64())
        {
            if details["created"] == true {
                info.push((format!("new, {}", plural(added as usize, "line")), DIM));
            } else {
                info.extend((added > 0).then(|| (format!("+{added}"), GOOD)));
                info.extend((removed > 0).then(|| (format!("-{removed}"), BAD)));
                if added + removed == 0 {
                    info.push(("no change".into(), DIM));
                }
            }
        }
        if let Some(code) = details["exitCode"].as_i64().filter(|code| *code != 0) {
            info.push((format!("exit code {code}"), BAD));
        }
        if let Some(seconds) = details["seconds"].as_f64().filter(|seconds| *seconds >= 1.0) {
            info.push((format_duration(Duration::from_secs_f64(seconds)), DIM));
        }
        if let Some(job) = details["job"].as_str() {
            info.push((format!("in the background as {}", tidy(job)), DIM));
        }
        if let Some(calls) = details["calls"].as_u64() {
            info.push((plural(calls as usize, "call"), DIM));
        }
        if let Ok(usage) = serde_json::from_value::<Usage>(details["usage"].clone()) {
            info.push((spent(&usage), DIM));
        }
        if self.images > 0 && details["summary"].is_null() {
            info.push((plural(self.images, "image"), DIM));
        }
        info
    }

    fn body(&self, look: &Look<'_>) -> Vec<Line> {
        let failed = matches!(self.state, State::Failed);
        match self.name.as_str() {
            // The first line says it already.
            "bash" if self.details["job"].is_string() && !look.details => Vec::new(),
            "bash" | "shell" => {
                let max = if self.name == "shell" { OWN_OUTPUT } else { OUTPUT };
                look.tail(look.output(command_output(&self.output), DIM), max, "  ")
            }
            "agent" if self.is_open() => {
                let steps = self.steps.iter().map(|step| {
                    let mut line = Line::from("  ");
                    line.append(step.clone().restyle(|_| DIM));
                    line.cut(look.width)
                });
                steps.collect()
            }
            "ask_user" if !failed => {
                let answer = self.output.strip_prefix("The user answered: ").unwrap_or_default();
                let indent = Line::from("  ");
                if answer.is_empty() {
                    return Vec::new();
                }
                paragraph(&tidy(answer), ACCENT, look.width, indent.clone(), &indent)
            }
            "exit_plan" if !failed => Vec::new(),
            _ if failed => look.head(look.output(&self.output, BAD), OUTPUT, "  "),
            "edit" | "write" if self.details["diff"].is_string() => {
                let max = if self.details["created"] == true { FILE } else { DIFF };
                look.head(diff(&self.details, look.width), max, "  ")
            }
            _ if self.is_open() => look.tail(look.output(&self.output, DIM), OUTPUT, "  "),
            _ if self.is_slim(look) => Vec::new(),
            "agent" => {
                if !look.details {
                    return Vec::new();
                }
                let answer = tidy(&self.output);
                let lines = markdown::lines(&answer, look.width.saturating_sub(2));
                let indented = lines.into_iter().map(|line| {
                    let mut start = Line::from("  ");
                    start.append(line.restyle(Style::dim));
                    start
                });
                indented.collect()
            }
            _ => look.head(look.output(&self.output, DIM), OUTPUT, "  "),
        }
    }
}

/// A finished call in full: what it was, and what came of it.
pub fn finished_call(name: &str, title: &str, result: &ToolResult) -> (Vec<Line>, Vec<Line>) {
    let look = Look { width: 10_000, details: true, key: "" };
    let mut call = Call::new("", name, title);
    call.end(result);
    (call.head(&look), call.body(&look))
}

/// The output of a command without what its first line says already.
fn command_output(text: &str) -> &str {
    let text = text.trim_end();
    let start = text.rfind('\n').map_or(0, |end| end + 1);
    let text =
        if text[start..].starts_with("[Exit code ") { text[..start].trim_end() } else { text };
    if text == "(no output)" { "" } else { text }
}

// Blocks -----------------------------------------------------------------------------------------

enum Kind {
    User {
        text: String,
        files: Vec<String>,
    },
    /// Markdown, from the model or from a command of the harness.
    Reply(String),
    Thinking(String),
    Call(Box<Call>),
    Search(String),
    Note(Style, String),
    Lines(Vec<Line>),
}

struct Block {
    kind: Kind,
    /// It can still change.
    open: bool,
    /// It belongs to the reply that arrives now, which can still turn out to be void.
    fresh: bool,
}

/// Blocks of the same class need no empty line between them.
#[derive(Clone, Copy, PartialEq)]
enum Class {
    Slim,
    Note,
    Big,
}

impl Block {
    fn class(&self, look: &Look<'_>) -> Class {
        match &self.kind {
            Kind::Call(call) if call.is_slim(look) => Class::Slim,
            Kind::Search(_) => Class::Slim,
            Kind::Thinking(_) if !look.details => Class::Slim,
            Kind::Note(..) => Class::Note,
            _ => Class::Big,
        }
    }

    fn lines(&self, look: &Look<'_>) -> Vec<Line> {
        let indent = Line::from("  ");
        match &self.kind {
            Kind::User { text, files } => {
                let start = Line::new("> ", ACCENT.bold());
                let lines = paragraph(&tidy(text), BOLD, look.width, start, &indent);
                let mut lines = look.head(lines, MESSAGE, "  ");
                if !files.is_empty() {
                    let names = format!("+ {}", tidy(&files.join(", ")));
                    lines.extend(paragraph(&names, DIM, look.width, indent.clone(), &indent));
                }
                lines
            }
            Kind::Reply(text) => markdown::lines(text, look.width),
            Kind::Thinking(text) if look.details => {
                let style = DIM.italic();
                paragraph(&tidy(text), style, look.width, indent.clone(), &indent)
            }
            // While the model thinks, the line below tells so.
            Kind::Thinking(_) if self.open => Vec::new(),
            Kind::Thinking(text) => {
                let text = first_line(&tidy(text).replace("**", ""), look.width);
                if text.is_empty() {
                    return Vec::new();
                }
                vec![Line::new("  ", PLAIN).with(text, DIM.italic()).cut(look.width)]
            }
            Kind::Call(call) => call.lines(look),
            Kind::Search(query) => {
                let title = Line::new("● ", GOOD)
                    .with("Search the web for", BOLD)
                    .with(format!(" {}", first_line(&tidy(query), 300)), PLAIN);
                vec![title.cut(look.width)]
            }
            Kind::Note(style, text) => {
                let mark = if *style == DIM { Line::default() } else { Line::new("! ", *style) };
                let indent = Line::from(" ".repeat(mark.width()).as_str());
                paragraph(&tidy(text), *style, look.width, mark, &indent)
            }
            Kind::Lines(lines) => {
                lines.iter().flat_map(|line| line.wrap(look.width, &indent)).collect()
            }
        }
    }
}

/// How far a reply is printed that can still grow.
#[derive(Default)]
struct Part {
    /// Where the part of the text begins that still matters.
    start: usize,
    /// How many of its lines are printed.
    done: usize,
    begun: bool,
}

impl Part {
    fn render(&self, text: &str, width: usize) -> markdown::Rendered {
        render(&text[self.start..], width, self.begun && self.start > 0)
    }

    /// The lines that are finished since the last time.
    fn take(&mut self, text: &str, width: usize, whole: bool) -> Vec<Line> {
        let mut rendered = self.render(text, width);
        let end = if whole { rendered.lines.len() } else { rendered.stable };
        let lines = rendered.lines.drain(..).take(end).skip(self.done).collect();
        self.done = end.max(self.done);
        let (at, before) = rendered.last;
        if at > 0 && before <= self.done {
            self.start += at;
            self.done -= before;
        }
        lines
    }

    fn rest(&self, text: &str, width: usize) -> Vec<Line> {
        self.render(text, width).lines.into_iter().skip(self.done).collect()
    }
}

pub struct Transcript {
    blocks: Vec<Block>,
    /// How many blocks are printed.
    printed: usize,
    /// How far the next one is.
    part: Part,
    /// What was printed last.
    above: Option<Class>,
    details: bool,
    /// The key that switches the details on.
    key: String,
    /// The block that the reply is adding to.
    current: Option<usize>,
    /// The messages and calls that are there, so that nothing appears twice.
    known: HashSet<String>,
    /// What the user wrote instead of these texts, for example `/review`.
    short: HashMap<String, String>,
    began: Option<(Instant, f64)>,
    cost: f64,
    manual_compaction: bool,
}

/// The text of a message without the files that came with it.
fn written(content: &[Content]) -> String {
    let own = content.iter().filter(|block| attached(block).is_none());
    own.filter_map(Content::as_text).collect::<Vec<_>>().join("\n")
}

impl Transcript {
    pub fn new(key: &str) -> Self {
        Self {
            blocks: Vec::new(),
            printed: 0,
            part: Part::default(),
            above: None,
            details: false,
            key: key.to_owned(),
            current: None,
            known: HashSet::new(),
            short: HashMap::new(),
            began: None,
            cost: 0.0,
            manual_compaction: false,
        }
    }

    // Printing -----------------------------------------------------------------------------------

    fn look(&self, width: usize) -> Look<'_> {
        Look { width, details: self.details, key: &self.key }
    }

    /// The lines that are finished since the last call.
    pub fn print(&mut self, width: usize) -> Vec<Line> {
        let mut out = Vec::new();
        let mut above = self.above;
        while let Some(block) = self.blocks.get(self.printed) {
            let mut part = std::mem::take(&mut self.part);
            let look = self.look(width);
            let lines = match &block.kind {
                Kind::Reply(text) => part.take(text, width, !block.open),
                _ if block.open => Vec::new(),
                _ => block.lines(&look),
            };
            if !lines.is_empty() {
                if !part.begun {
                    separate(&mut above, block.class(&look), &mut out);
                    part.begun = true;
                }
                out.extend(lines);
            }
            if block.open {
                self.part = part;
                break;
            }
            self.printed += 1;
        }
        self.above = above;
        out
    }

    /// The lines of everything that can still change.
    pub fn live(&self, width: usize) -> Vec<Line> {
        let look = self.look(width);
        let mut out = Vec::new();
        let mut above = self.above;
        for (index, block) in self.blocks.iter().enumerate().skip(self.printed) {
            let is_next = index == self.printed;
            let lines = match &block.kind {
                Kind::Reply(text) if is_next => self.part.rest(text, width),
                _ => block.lines(&look),
            };
            if !lines.is_empty() {
                if !(is_next && self.part.begun) {
                    separate(&mut above, block.class(&look), &mut out);
                }
                out.extend(lines);
            }
        }
        out
    }

    /// Prints everything again, for example because the width has changed.
    pub fn start_over(&mut self) {
        self.printed = 0;
        self.part = Part::default();
        self.above = None;
    }

    pub fn toggle_details(&mut self) -> bool {
        self.details = !self.details;
        self.start_over();
        self.details
    }

    /// Forgets everything except what came before the conversation.
    pub fn clear(&mut self) {
        let is_header = |block: &Block| matches!(block.kind, Kind::Lines(_));
        self.blocks.truncate(self.blocks.iter().take_while(|block| is_header(block)).count());
        self.known.clear();
        self.current = None;
        self.start_over();
    }

    // Adding -------------------------------------------------------------------------------------

    fn push(&mut self, kind: Kind, open: bool, fresh: bool) {
        self.blocks.push(Block { kind, open, fresh });
    }

    pub fn lines(&mut self, lines: Vec<Line>) {
        self.push(Kind::Lines(lines), false, false);
    }

    /// Something that a command of the harness has to show, as Markdown.
    pub fn page(&mut self, text: String) {
        self.push(Kind::Reply(text), false, false);
    }

    pub fn note(&mut self, level: Level, text: impl Into<String>) {
        let style = match level {
            Level::Info => DIM,
            Level::Warning => WARNING,
            Level::Error => BAD,
        };
        self.push(Kind::Note(style, text.into()), false, false);
    }

    /// Shows `short` for messages with this text.
    pub fn abbreviate(&mut self, text: &str, short: &str) {
        self.short.insert(text.to_owned(), short.to_owned());
    }

    /// What the user wrote instead of the text of a message.
    pub fn short(&self, content: &[Content]) -> Option<&str> {
        self.short.get(&written(content)).map(String::as_str)
    }

    /// Closes the block that the reply was adding to.
    fn next_part(&mut self) {
        if let Some(block) = self.current.take().and_then(|at| self.blocks.get_mut(at)) {
            block.open = false;
        }
    }

    /// Adds text to the reply, or begins a new part of it.
    fn add(&mut self, text: &str, thinks: bool) {
        let current = self.current.and_then(|at| self.blocks.get_mut(at));
        match current.map(|block| &mut block.kind) {
            Some(Kind::Reply(old)) if !thinks => old.push_str(text),
            Some(Kind::Thinking(old)) if thinks => old.push_str(text),
            _ => {
                self.next_part();
                self.current = Some(self.blocks.len());
                let text = text.to_owned();
                let kind = if thinks { Kind::Thinking(text) } else { Kind::Reply(text) };
                self.push(kind, true, true);
            }
        }
    }

    /// Takes back what arrived of a reply. What is printed already cannot be taken back, so a
    /// remark follows it.
    fn void_reply(&mut self, remark: &str) {
        self.next_part();
        let first = self.blocks.iter().position(|block| block.fresh);
        let Some(first) = first else { return };
        let shown = first < self.printed || (first == self.printed && self.part.begun);
        if shown {
            for block in &mut self.blocks {
                block.fresh = false;
            }
            self.note(Level::Info, remark);
        } else {
            self.blocks.retain(|block| !block.fresh);
        }
    }

    fn user_message(&mut self, content: &[Content]) {
        let mut files: Vec<String> =
            content.iter().filter_map(attached).map(str::to_owned).collect();
        let text = written(content);
        let images = content.iter().filter(|block| matches!(block, Content::Image { .. })).count();
        if images > 0 && !text.contains("[Image #") {
            files.push(plural(images, "image"));
        }
        let text = self.short.get(&text).cloned().unwrap_or(text);
        self.push(Kind::User { text, files }, false, false);
    }

    fn call_mut(&mut self, id: &str) -> Option<&mut Block> {
        let has_id = |block: &&mut Block| matches!(&block.kind, Kind::Call(call) if call.id == id);
        self.blocks.iter_mut().rev().find(has_id)
    }

    pub fn event(&mut self, event: &AgentEvent) {
        match event {
            AgentEvent::RunStart => self.began = Some((Instant::now(), self.cost)),
            AgentEvent::RunEnd { outcome, .. } => {
                self.next_part();
                self.run_ended(outcome);
            }
            AgentEvent::UserMessage { entry, content, .. } => {
                if self.known.insert(entry.clone()) {
                    self.user_message(content);
                }
            }
            AgentEvent::ThinkingDelta { text } => self.add(text, true),
            AgentEvent::TextDelta { text } => self.add(text, false),
            AgentEvent::CallStart { .. } => self.next_part(),
            AgentEvent::WebSearch { query } => {
                self.next_part();
                self.push(Kind::Search(query.clone()), false, true);
            }
            AgentEvent::ReplyEnd { .. } => {
                self.next_part();
                for block in &mut self.blocks {
                    block.fresh = false;
                }
            }
            AgentEvent::ReplyDiscarded { .. } => {
                self.void_reply("[This part of the answer was taken back.]");
            }
            AgentEvent::Retry { .. } => {
                self.void_reply("[The answer broke off here and starts again.]");
            }
            AgentEvent::ToolStart { id, name, title, input } => {
                if !self.known.insert(id.clone()) {
                    return;
                }
                if name == "exit_plan" {
                    // It is there to be read, before the user decides about it.
                    self.page(text_arg(input, "plan").to_owned());
                }
                self.push(Kind::Call(Box::new(Call::new(id, name, title))), true, false);
            }
            AgentEvent::ToolProgress { id, text } => {
                if let Some(Block { kind: Kind::Call(call), open: true, .. }) = self.call_mut(id) {
                    call.output.clone_from(text);
                }
            }
            AgentEvent::ToolEnd { id, result } => {
                if let Some(block) = self.call_mut(id)
                    && let Kind::Call(call) = &mut block.kind
                    && block.open
                {
                    call.end(result);
                    block.open = false;
                }
            }
            AgentEvent::Subagent { call, event, .. } => self.subagent(call, event),
            AgentEvent::CompactionStart { trigger } => self.manual_compaction = trigger == "manual",
            AgentEvent::CompactionEnd { tokens_before, error: None } => {
                let text = format!(
                    "── Summarized {} tokens. The model goes on with the summary. ──",
                    format_tokens(*tokens_before)
                );
                self.push(Kind::Note(DIM, text), false, false);
            }
            // Whoever asked for it is told by the command.
            AgentEvent::CompactionEnd { error: Some(_), .. } if self.manual_compaction => {}
            AgentEvent::CompactionEnd { error: Some(error), .. } => {
                let text = format!("The conversation could not be summarized: {error}");
                self.note(Level::Warning, text);
            }
            AgentEvent::Usage { total, .. } => self.cost = total.cost,
            AgentEvent::Job { running: false, title, text, .. } => {
                self.note(Level::Info, format!("{text}: {}", first_line(title, 100)));
            }
            AgentEvent::Notice { level, text } => self.note(*level, text),
            _ => {}
        }
    }

    fn subagent(&mut self, call: &str, event: &AgentEvent) {
        match event {
            AgentEvent::ToolStart { name, title, .. } => {
                if let Some(Block { kind: Kind::Call(call), open: true, .. }) = self.call_mut(call)
                {
                    call.count += 1;
                    call.steps.push_back(call_title(name, title));
                    if call.steps.len() > STEPS {
                        call.steps.pop_front();
                    }
                }
            }
            AgentEvent::Notice { level, text } => self.note(*level, text),
            _ => {}
        }
    }

    fn run_ended(&mut self, outcome: &Outcome) {
        match outcome {
            Outcome::Done | Outcome::Declined => {}
            Outcome::Aborted => self.note(Level::Warning, "Stopped."),
            Outcome::Refused { reason } => {
                let reason = if reason.is_empty() { "it gave no reason" } else { reason };
                self.note(Level::Warning, format!("The model declined to answer: {reason}"));
            }
            Outcome::Stopped { reason } => self.note(Level::Warning, format!("Stopped: {reason}")),
            Outcome::Limit { turns } => {
                let turns = plural(*turns as usize, "turn");
                self.note(Level::Warning, format!("Stopped after {turns}, which is the limit."));
            }
            Outcome::Failed { error } => self.note(Level::Error, error),
        }
        if let Some((since, cost)) = self.began.take()
            && since.elapsed() >= LONG_RUN
        {
            let mut text = format!("Worked for {}", clock(since.elapsed()));
            if self.cost > cost {
                text.push_str(&format!(" · {}", format_cost(self.cost - cost)));
            }
            self.note(Level::Info, text);
        }
    }
}

/// Puts an empty line in front of a block if it needs one.
fn separate(above: &mut Option<Class>, class: Class, out: &mut Vec<Line>) {
    if above.is_some_and(|above| above != class || class == Class::Big) {
        out.push(Line::default());
    }
    *above = Some(class);
}

/// The file that a call is about, while the model still writes it, and how many lines it has so
/// far. For showing progress.
pub fn arriving(name: &str, json: &str, cwd: &Path) -> String {
    let label = label(name).trim_end_matches(':');
    let mut text = if label.is_empty() { name.to_owned() } else { label.to_owned() };
    let path = json.split_once("\"path\"").and_then(|(_, rest)| {
        let value = rest.trim_start_matches([':', ' ']).strip_prefix('"')?;
        let end = value.find('"')?;
        serde_json::from_str::<String>(&format!("\"{}\"", &value[..end])).ok()
    });
    if let Some(path) = path {
        let path = crate::paths::resolve(cwd, &path);
        text.push_str(&format!(" {}", crate::paths::display(&path, cwd)));
    }
    let lines = json.matches("\\n").count();
    if lines > 5 {
        text.push_str(&format!(" ({})", plural(lines, "line")));
    }
    tidy(&text)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::types::{AssistantMessage, Origin};

    const WIDTH: usize = 60;

    fn transcript() -> Transcript {
        Transcript::new("ctrl+o")
    }

    fn texts(lines: &[Line]) -> Vec<String> {
        lines.iter().map(Line::text).collect()
    }

    impl Transcript {
        fn printed(&mut self) -> Vec<String> {
            texts(&self.print(WIDTH))
        }

        fn shown_live(&self) -> Vec<String> {
            texts(&self.live(WIDTH))
        }

        fn text(&mut self, text: &str) {
            self.event(&AgentEvent::TextDelta { text: text.into() });
        }

        fn think(&mut self, text: &str) {
            self.event(&AgentEvent::ThinkingDelta { text: text.into() });
        }

        fn reply_end(&mut self) {
            let message = AssistantMessage::default();
            self.event(&AgentEvent::ReplyEnd { entry: "e".into(), message });
        }

        fn start(&mut self, id: &str, name: &str, title: &str, input: Value) {
            self.event(&AgentEvent::ToolStart {
                id: id.into(),
                name: name.into(),
                title: title.into(),
                input,
            });
        }

        fn end(&mut self, id: &str, text: &str, is_error: bool, details: Value) {
            let result = ToolResult {
                tool_use_id: id.into(),
                tool_name: String::new(),
                content: vec![ResultContent::text(text)],
                is_error,
                details: Some(details),
            };
            self.event(&AgentEvent::ToolEnd { id: id.into(), result });
        }

        fn user(&mut self, entry: &str, text: &str) {
            self.event(&AgentEvent::UserMessage {
                entry: entry.into(),
                origin: Origin::Prompt,
                content: vec![Content::text(text)],
            });
        }
    }

    fn numbered(count: usize) -> String {
        (1..=count).map(|number| format!("line {number}\n")).collect()
    }

    #[test]
    fn a_reply_is_printed_while_it_arrives() {
        let mut t = transcript();
        t.user("1", "Hello\nthere");
        assert_eq!(t.printed(), ["> Hello", "  there"]);
        t.think("**Plan**\nLook around");
        assert_eq!((t.printed(), t.shown_live()), (vec![], vec![]));
        t.text("First ");
        assert_eq!(t.printed(), ["", "  Plan"]);
        assert_eq!(t.shown_live(), ["", "First"]);
        t.text("paragraph.\n\nSecond\n");
        assert_eq!(t.printed(), ["", "First paragraph."]);
        assert_eq!(t.shown_live(), ["", "Second"]);
        // Something else can come in between.
        t.note(Level::Info, "By the way");
        t.text("one.");
        assert_eq!(t.shown_live(), ["", "Second", "one.", "", "By the way"]);
        t.reply_end();
        assert_eq!(t.printed(), ["", "Second", "one.", "", "By the way"]);
        assert!(t.shown_live().is_empty());
        t.start_over();
        assert_eq!(t.printed().len(), 11);
    }

    #[test]
    fn void_replies_leave_no_trace_unless_they_were_printed() {
        let retry = AgentEvent::Retry { attempt: 1, max: 2, delay_ms: 1, error: "x".into() };
        let mut t = transcript();
        t.think("hm");
        t.text("Half");
        t.note(Level::Info, "stays");
        assert_eq!(t.printed(), ["  hm"]);
        t.text(" of\n\nit");
        t.event(&retry);
        assert_eq!(
            t.printed(),
            ["", "Half of", "", "it", "", "stays", "[The answer broke off here and starts again.]"]
        );

        let mut t = transcript();
        t.text("Half");
        assert!(t.printed().is_empty());
        t.note(Level::Info, "stays");
        t.event(&retry);
        assert_eq!(t.printed(), ["stays"]);
        t.text("All");
        t.reply_end();
        t.event(&AgentEvent::ReplyDiscarded { reason: String::new() });
        assert_eq!(t.printed(), ["", "All"], "what was kept stays");
    }

    #[test]
    fn small_calls_stand_close_together() {
        let mut t = transcript();
        t.start("1", "read", "src/a.rs", json!({}));
        t.start("2", "grep", "one in src", json!({}));
        assert_eq!(t.shown_live(), ["● Read src/a.rs", "● Search for one in src"]);
        t.end("2", "…", false, json!({"summary": "3 matches in 1 file"}));
        assert!(t.printed().is_empty(), "the first one is still open");
        t.end("1", "Cannot read it.", true, Value::Null);
        assert_eq!(
            t.printed(),
            [
                "● Read src/a.rs",
                "  Cannot read it.",
                "● Search for one in src  3 matches in 1 file"
            ]
        );
        // The same call is not shown twice.
        t.start("1", "read", "src/a.rs", json!({}));
        assert!(t.shown_live().is_empty());
    }

    #[test]
    fn commands_show_the_end_of_their_output() {
        let mut t = transcript();
        let command = "cargo test\ncargo build\na\nb\nc\nd";
        t.start("1", "bash", command, json!({"command": command}));
        t.event(&AgentEvent::ToolProgress { id: "1".into(), text: "so far".into() });
        assert_eq!(
            t.shown_live(),
            [
                "● $ cargo test",
                "    cargo build",
                "    a",
                "    b",
                "    … 2 more lines (ctrl+o)",
                "  so far"
            ]
        );
        let output = format!("{}\n[Exit code 3]", numbered(9));
        t.end("1", &output, true, json!({"exitCode": 3, "seconds": 4.25}));
        let printed = t.printed();
        assert_eq!(printed[0], "● $ cargo test  exit code 3 · 4.2s");
        assert_eq!(printed[5], "  … 4 more lines (ctrl+o)");
        assert_eq!(printed.last().unwrap(), "  line 9");
        t.toggle_details();
        let all = t.printed();
        assert_eq!(all.len(), 6 + 9, "{all:?}");
        t.start("2", "shell", "ls", json!({}));
        t.end("2", "(no output)", false, json!({"exitCode": 0, "seconds": 0.1}));
        assert_eq!(t.printed(), ["", "! ls"]);
    }

    #[test]
    fn edits_show_what_changed() {
        let mut t = transcript();
        let old = numbered(30);
        let new = old.replace("line 3\n", "line three\n").replace("line 20\n", "");
        let mut details = crate::tools::files::diff(&old, &new);
        details["path"] = "a.txt".into();
        t.start("1", "edit", "a.txt", json!({}));
        t.end("1", "Edited.", false, details);
        let printed = t.printed();
        assert_eq!(printed[0], "● Edit a.txt  +1 · -2");
        assert_eq!(printed[1], "   1   line 1");
        assert_eq!(printed[3..5], ["   3 - line 3", "   3 + line three"]);
        assert_eq!(printed[8], "   …");
        assert_eq!(printed[12], "  20 - line 20");
        assert_eq!(printed[13], "  20   line 21");

        let mut details = crate::tools::files::diff("", &numbered(14));
        details["created"] = true.into();
        t.start("2", "write", "b.txt", json!({}));
        t.end("2", "Created.", false, details);
        let printed = t.printed();
        assert_eq!(printed[1], "● Write b.txt  new, 14 lines");
        assert_eq!(printed[2], "   1   line 1");
        assert_eq!(printed.last().unwrap(), "  … 4 more lines (ctrl+o)");
    }

    #[test]
    fn long_lines_of_a_diff_are_complete() {
        let details =
            json!({"diff": "@@ -1 +1 @@\n-a\n+0123456789\u{202e}\n\\ No newline at end of file\n"});
        assert_eq!(
            texts(&diff(&details, 14)),
            [
                "  1 - a",
                "  1 + 01234567",
                "      89<U+202",
                "      E>",
                "      No newline at end of file"
            ]
        );
    }

    #[test]
    fn a_subagent_shows_its_last_steps() {
        let mut t = transcript();
        t.start("1", "agent", "look around", json!({}));
        for step in 1..=4 {
            let event = AgentEvent::ToolStart {
                id: step.to_string(),
                name: "read".into(),
                title: format!("{step}.rs"),
                input: json!({}),
            };
            t.event(&AgentEvent::Subagent {
                call: "1".into(),
                id: "agent_1".into(),
                kind: "explore".into(),
                description: "look around".into(),
                event: Box::new(event),
            });
        }
        assert_eq!(
            t.shown_live(),
            ["● Agent: look around  4 calls", "  Read 2.rs", "  Read 3.rs", "  Read 4.rs"]
        );
        let usage = Usage { input: 1500, output: 500, cost: 0.5, ..Usage::default() };
        t.end("1", "Found *it*.", false, json!({"calls": 4, "usage": usage}));
        assert_eq!(t.printed(), ["● Agent: look around  4 calls · 2.0k tokens · $0.50"]);
        t.toggle_details();
        assert_eq!(t.printed()[1], "  Found it.");
    }

    #[test]
    fn questions_and_plans_keep_their_answers() {
        let mut t = transcript();
        t.start("1", "ask_user", "Which one?", json!({}));
        t.end("1", "The user answered: the first", false, Value::Null);
        assert_eq!(t.printed(), ["● Question: Which one?", "  the first"]);
        t.start("2", "exit_plan", "Plan", json!({"plan": "# Plan\n1. Do it"}));
        // The plan can be read while the user is asked about it.
        assert_eq!(t.printed(), ["", "Plan", "", "1. Do it"]);
        t.end("2", "The user approved the plan.", false, Value::Null);
        assert_eq!(t.printed(), ["", "● Plan  approved"]);
    }

    #[test]
    fn messages_can_be_short() {
        let mut t = transcript();
        t.abbreviate("a long prompt", "/short");
        t.user("1", "a long prompt");
        t.user("1", "a long prompt");
        assert_eq!(t.printed(), ["> /short"]);
        assert_eq!(t.short(&[Content::text("a long prompt")]), Some("/short"));
        assert_eq!(t.short(&[Content::text("another")]), None);
        t.user("2", &numbered(40));
        assert_eq!(t.printed().last().unwrap(), "  … 20 more lines (ctrl+o)");
        t.event(&AgentEvent::UserMessage {
            entry: "3".into(),
            origin: Origin::Prompt,
            content: vec![crate::cli::input::file("text", "a.txt"), Content::text("Look")],
        });
        assert_eq!(t.printed(), ["", "> Look", "  + a.txt"]);
        t.lines(vec![Line::from("not at the start")]);
        t.clear();
        assert!(t.printed().is_empty());
    }

    #[test]
    fn progress_is_told_from_half_a_call() {
        let cwd = Path::new(if cfg!(windows) { r"C:\w" } else { "/w" });
        assert_eq!(arriving("write", r#"{"pa"#, cwd), "Write");
        let json = format!(r#"{{"path": "src/a.rs", "content": "{}"#, r"x\n".repeat(12));
        assert_eq!(arriving("write", &json, cwd), "Write src/a.rs (12 lines)");
        assert_eq!(arriving("agent", "", cwd), "Agent");
        assert_eq!(arriving("bash", "{}", cwd), "bash");
    }
}
