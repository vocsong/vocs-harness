//! A session as a page to read or to share: one HTML file that loads nothing and runs nothing.

use std::{
    collections::HashSet,
    fmt::Write as _,
    path::{Path, PathBuf},
};

use anyhow::Context as _;
use pulldown_cmark::{CodeBlockKind, Event, LinkType, Parser, Tag, TagEnd, html};

use super::{
    admin::current_dir,
    input::attached,
    say,
    tui::{
        blocks::{finished_call, spent},
        highlight::Highlighter,
        markdown::EXTRAS,
        text::{Line, tidy},
    },
};
use crate::{
    agent::{self, AgentEvent},
    paths::{self, Home},
    session::{EntryKind, Session, list, short_id},
    tools::text_arg,
    types::{Block, ImageSource, Message, ResultContent, ToolResult},
    util::{first_line, format_tokens, plural},
};

/// What everybody should know who passes such a page on.
pub const CAUTION: &str = "The page holds everything from this conversation, also what the agent read from files and what commands printed. Look through it before you share it.";

const STYLE: &str = include_str!("export.css");

/// `vh export`
pub fn run(session: Option<&str>, output: Option<&Path>) -> anyhow::Result<u8> {
    let home = Home::from_env();
    let cwd = current_dir()?;
    let path = match session {
        Some(query) => list::find(&home, &cwd, query)?,
        None => list::in_dir(&home.sessions_for(&cwd))
            .into_iter()
            .next()
            .map(|session| session.path)
            .context("there are no sessions in this folder")?,
    };
    let session = Session::read(&path)?;
    let events = agent::past(&session);
    if output == Some(Path::new("-")) {
        say(page(&session, &events));
        return Ok(0);
    }
    say(write(&session, &events, output, &cwd)?.display());
    eprintln!("vh: {CAUTION}");
    Ok(0)
}

/// Writes the page, by default into this folder, and returns where it is.
pub fn write(
    session: &Session,
    events: &[AgentEvent],
    to: Option<&Path>,
    cwd: &Path,
) -> anyhow::Result<PathBuf> {
    let name = PathBuf::from(format!("vh-session-{}.html", short_id(session.id())));
    let path = paths::resolve(cwd, &to.unwrap_or(&name).to_string_lossy());
    std::fs::write(&path, page(session, events))
        .with_context(|| format!("cannot write {}", path.display()))?;
    Ok(path)
}

/// The page. `events` are the past of the session.
fn page(session: &Session, events: &[AgentEvent]) -> String {
    let mut body = Body::new(session, false);
    body.events(events);
    let title = session.name().map_or_else(
        || body.prompts.first().cloned().unwrap_or_else(|| "A session".to_owned()),
        |name| first_line(&tidy(name), 100),
    );
    let mut contents = String::new();
    if body.prompts.len() > 2 {
        let count = plural(body.prompts.len(), "prompt");
        let _ = write!(contents, "<nav><details><summary>{count}</summary><ol>");
        for (index, prompt) in body.prompts.iter().enumerate() {
            let _ = write!(contents, "<li><a href=\"#prompt-{index}\">{}</a>", escape(prompt));
        }
        contents.push_str("</ol></details></nav>\n");
    }
    format!(
        "<!doctype html>
<html lang=\"en\">
<head>
<meta charset=\"utf-8\">
<meta name=\"viewport\" content=\"width=device-width, initial-scale=1\">
<meta name=\"referrer\" content=\"no-referrer\">
<meta http-equiv=\"Content-Security-Policy\" content=\"default-src 'none'; style-src 'unsafe-inline'; img-src data:\">
<title>{title}</title>
<style>
{STYLE}</style>
</head>
<body>
<header>
<h1>{title}</h1>
<p>{facts}</p>
</header>
{contents}<main>
{main}</main>
<footer>Written by vh {version}</footer>
</body>
</html>",
        title = escape(&title),
        facts = escape(&facts(session, body.prompts.len()).join(" · ")),
        main = body.out,
        version = env!("CARGO_PKG_VERSION"),
    )
}

/// When and where it was, with which models, and what it took.
fn facts(session: &Session, prompts: usize) -> Vec<String> {
    let began = session.header.timestamp.parse::<jiff::Timestamp>().ok();
    let began = began.map(|time| time.to_zoned_datetime(jiff::tz::TimeZone::system()));
    let mut facts: Vec<String> =
        began.map(|time| time.strftime("%Y-%m-%d %H:%M").to_string()).into_iter().collect();
    facts.push(paths::tilde(&session.header.cwd));
    let mut models: Vec<&str> = Vec::new();
    for entry in session.current_path() {
        if let EntryKind::Message { message: Message::Assistant(reply) } = &entry.kind
            && !models.contains(&reply.model.as_str())
        {
            models.push(&reply.model);
        }
    }
    if !models.is_empty() {
        facts.push(models.join(", "));
    }
    facts.push(plural(prompts, "prompt"));
    facts.push(spent(&session.total_usage()));
    facts
}

struct Body<'a> {
    session: &'a Session,
    out: String,
    /// The first lines of the prompts, for the title and the list of contents.
    prompts: Vec<String>,
    /// The subagents whose work was shown already. They can get several tasks.
    told: HashSet<String>,
    /// Whether this is the work of a subagent.
    nested: bool,
}

impl<'a> Body<'a> {
    fn new(session: &'a Session, nested: bool) -> Self {
        Self { session, out: String::new(), prompts: Vec::new(), told: HashSet::new(), nested }
    }

    fn events(&mut self, events: &[AgentEvent]) {
        let mut thinking = String::new();
        let mut call = None;
        for event in events {
            if !matches!(event, AgentEvent::ThinkingStart | AgentEvent::ThinkingDelta { .. }) {
                self.thinking(&std::mem::take(&mut thinking));
            }
            match event {
                AgentEvent::UserMessage { content, .. } => self.prompt(content),
                AgentEvent::ThinkingDelta { text } => thinking.push_str(text),
                AgentEvent::TextDelta { text } => self.block("div", "reply", &markdown(text)),
                AgentEvent::WebSearch { query } => {
                    let query = escape(&first_line(&tidy(query), 300));
                    self.block("div", "call", &format!("<b>Search the web for</b> {query}"));
                }
                AgentEvent::ToolStart { name, title, input, .. } => {
                    call = Some((name.as_str(), title.as_str(), input));
                }
                AgentEvent::ToolEnd { result, .. } => {
                    if let Some((name, title, input)) = call.take() {
                        if name == "exit_plan" {
                            self.block("div", "reply plan", &markdown(text_arg(input, "plan")));
                        }
                        self.call(name, title, result);
                    }
                }
                AgentEvent::CompactionEnd { tokens_before, error: None } => {
                    let tokens = format_tokens(*tokens_before);
                    let text =
                        format!("Summarized {tokens} tokens. The model went on with the summary.");
                    self.block("p", "note", &text);
                }
                _ => {}
            }
        }
        self.thinking(&thinking);
    }

    fn prompt(&mut self, content: &[Block]) {
        let written = content.iter().filter(|block| attached(block).is_none());
        let texts: Vec<&str> = written.filter_map(Block::as_text).collect();
        let text = tidy(texts.join("\n").trim());
        // Links in the list of contents lead here.
        let id = if self.nested {
            String::new()
        } else {
            format!(" id=\"prompt-{}\"", self.prompts.len())
        };
        let first = first_line(&text, 100);
        self.prompts.push(if first.is_empty() { "(an attachment)".into() } else { first });
        let _ = write!(self.out, "<section class=\"prompt\"{id}><p>{}</p>", escape(&text));
        for block in content {
            if let Block::Image { source } = block {
                self.out.push_str(&picture(source));
            } else if let (Some(name), Some(text)) = (attached(block), block.as_text()) {
                let text = text.split_once("\">\n").map_or(text, |(_, text)| text);
                let text = text.strip_suffix("\n</file>").unwrap_or(text);
                self.fold("file", false, &escape(name), &pre(&escape(&tidy(text))));
            }
        }
        self.out.push_str("</section>\n");
    }

    fn thinking(&mut self, text: &str) {
        if !text.trim().is_empty() {
            self.fold("thinking", false, "Thinking", &markdown(text));
        }
    }

    fn call(&mut self, name: &str, title: &str, result: &ToolResult) {
        let (head, body) = finished_call(name, title, result);
        let mut lines = head.iter().chain(&body).map(styled);
        let head = lines.next().unwrap_or_default();
        let mut inside = if name == "agent" && !result.is_error {
            self.subagent(result) + &markdown(&result.text())
        } else {
            pre(&lines.collect::<Vec<_>>().join("\n"))
        };
        for part in &result.content {
            if let ResultContent::Image { source } = part {
                inside.push_str(&picture(source));
            }
        }
        if inside.is_empty() {
            return self.block("div", "call", &head);
        }
        // Changes are what most people look for.
        let details = result.details.as_ref();
        let is_change = details.is_some_and(|details| details["diff"].is_string());
        self.fold("call", is_change, &head, &inside);
    }

    /// What the subagent behind a call did.
    fn subagent(&mut self, result: &ToolResult) -> String {
        let id = result.details.as_ref().map_or("", |details| text_arg(details, "agent"));
        let file = self.session.entries().iter().find_map(|entry| match &entry.kind {
            EntryKind::Agent { agent, session: Some(file), .. } if agent == id => Some(file),
            _ => None,
        });
        let Some(session) = file.and_then(|file| Session::read(file).ok()) else {
            return String::new();
        };
        if !self.told.insert(id.to_owned()) {
            return String::new();
        }
        let mut work = Body::new(&session, true);
        work.events(&agent::past(&session));
        format!("<details class=\"work\"><summary>Its work</summary>{}</details>", work.out)
    }

    fn block(&mut self, tag: &str, class: &str, inside: &str) {
        let _ = writeln!(self.out, "<{tag} class=\"{class}\">{inside}</{tag}>");
    }

    fn fold(&mut self, class: &str, open: bool, head: &str, inside: &str) {
        let open = if open { " open" } else { "" };
        let _ = writeln!(
            self.out,
            "<details class=\"{class}\"{open}><summary>{head}</summary>{inside}</details>"
        );
    }
}

fn escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            c => out.push(c),
        }
    }
    out
}

fn styled(line: &Line) -> String {
    let mut out = String::new();
    for span in &line.spans {
        let (classes, text) = (span.style.names().join(" "), escape(&span.text));
        if classes.is_empty() {
            out.push_str(&text);
        } else {
            let _ = write!(out, "<span class=\"{classes}\">{text}</span>");
        }
    }
    out
}

fn pre(text: &str) -> String {
    if text.is_empty() { String::new() } else { format!("<pre>{text}</pre>") }
}

fn picture(source: &ImageSource) -> String {
    let (kind, data) = (escape(&source.media_type), escape(&source.data));
    format!("<img alt=\"\" src=\"data:{kind};base64,{data}\">")
}

/// Markdown from the model. HTML in it is only text, and the only links that work lead to the web.
fn markdown(source: &str) -> String {
    let source = tidy(source);
    let mut events = Vec::new();
    let mut code: Option<(Highlighter, String)> = None;
    let mut links = Vec::new();
    for event in Parser::new_ext(&source, EXTRAS) {
        events.push(match event {
            Event::Start(Tag::CodeBlock(kind)) => {
                let language = match &kind {
                    CodeBlockKind::Fenced(name) => name.as_ref(),
                    CodeBlockKind::Indented => "",
                };
                code = Some((Highlighter::new(language), String::new()));
                continue;
            }
            Event::End(TagEnd::CodeBlock) => {
                let Some((mut colors, text)) = code.take() else { continue };
                let lines: Vec<String> =
                    text.lines().map(|line| styled(&colors.line(line))).collect();
                Event::Html(pre(&lines.join("\n")).into())
            }
            Event::Text(text) => match &mut code {
                Some((_, block)) => {
                    block.push_str(&text);
                    continue;
                }
                None => Event::Text(text),
            },
            Event::Html(text) | Event::InlineHtml(text) => Event::Text(text),
            Event::Start(Tag::HtmlBlock) => Event::Start(Tag::Paragraph),
            Event::End(TagEnd::HtmlBlock) => Event::End(TagEnd::Paragraph),
            // Pictures from elsewhere are not loaded, but one can go there.
            Event::Start(Tag::Link { dest_url, .. } | Tag::Image { dest_url, .. }) => {
                let address = dest_url.to_ascii_lowercase();
                let works = ["http://", "https://", "mailto:"]
                    .iter()
                    .any(|start| address.starts_with(start));
                links.push(works);
                if !works {
                    continue;
                }
                Event::Start(Tag::Link {
                    link_type: LinkType::Inline,
                    dest_url,
                    title: "".into(),
                    id: "".into(),
                })
            }
            Event::End(TagEnd::Link | TagEnd::Image) => {
                if links.pop() != Some(true) {
                    continue;
                }
                Event::End(TagEnd::Link)
            }
            other => other,
        });
    }
    let mut out = String::new();
    html::push_html(&mut out, events.into_iter());
    out.trim_end().to_owned()
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::types::{AssistantMessage, Origin};

    #[test]
    fn markdown_cannot_bring_anything_active() {
        let shown = markdown(
            "**Bold** <script>alert(1)</script> [a](javascript:alert(1)) ![b](https://x.org/b.png) [c](src/c.rs)",
        );
        assert_eq!(
            shown,
            "<p><strong>Bold</strong> &lt;script&gt;alert(1)&lt;/script&gt; a <a href=\"https://x.org/b.png\">b</a> c</p>"
        );
        let block = markdown("<img src=x onerror=alert(1)>\n<b>\n\nafter");
        assert!(block.starts_with("<p>&lt;img src=x onerror=alert(1)&gt;"), "{block}");
        assert_eq!(
            markdown("```rust\nlet a = \"<b>\";\n```"),
            "<pre><span class=\"magenta\">let</span> a = <span class=\"green\">&quot;&lt;b&gt;&quot;</span>;</pre>"
        );
        assert!(markdown("| a | b |\n|---|---|\n| 1 | 2 |").contains("<td>1</td>"));
    }

    #[test]
    fn a_page_shows_the_conversation() {
        let mut session = Session::create(None, Path::new("/work"), None);
        let mut say = |message: Message| session.append_message(message).unwrap();
        say(Message::user_from(Origin::Context, "secret instructions"));
        let picture = Block::Image { source: ImageSource::base64("image/png", "QUJD") };
        let file = Block::text("<file path=\"a.txt\">\nalpha <1>\n</file>");
        say(Message::User {
            content: vec![file, picture, Block::text("Is 1 < 2?\nTell me.")],
            origin: Origin::Prompt,
        });
        say(Message::Assistant(AssistantMessage {
            model: "claude-opus-5-6".into(),
            content: vec![
                Block::text("Let me *see*."),
                Block::tool_use("1", "bash", json!({"command": "echo '<x>'"})),
                Block::tool_use("2", "write", json!({"path": "b.txt", "content": "b"})),
                Block::tool_use("3", "github__find", json!({"query": "bug"})),
            ],
            ..AssistantMessage::default()
        }));
        let result = |id: &str, text: &str, details: serde_json::Value| ToolResult {
            tool_use_id: id.into(),
            tool_name: String::new(),
            content: vec![ResultContent::Text { text: text.into() }],
            is_error: false,
            details: Some(details),
        };
        let diff =
            json!({"diff": "@@ -1 +1 @@\n-a\n+b", "added": 1, "removed": 1, "path": "b.txt"});
        say(Message::ToolResults {
            results: vec![
                result("1", "<x>", json!({"exitCode": 0})),
                result("2", "Written.", diff),
                result("3", "nothing", json!({})),
            ],
        });
        let page = page(&session, &agent::past(&session));
        for part in [
            "<title>Is 1 &lt; 2?</title>",
            "<p>Is 1 &lt; 2?\nTell me.</p>",
            "<img alt=\"\" src=\"data:image/png;base64,QUJD\">",
            "<summary>a.txt</summary><pre>alpha &lt;1&gt;</pre>",
            "<div class=\"reply\"><p>Let me <em>see</em>.</p></div>",
            "echo &#39;&lt;x&gt;&#39;</summary>",
            "<details class=\"call\" open>",
            "<span class=\"green\">+</span> <span class=\"green\">b</span>",
            "github__find</span> bug</summary>",
            "claude-opus-5-6 · 1 prompt",
        ] {
            assert!(page.contains(part), "{part}\n{page}");
        }
        assert!(!page.contains("secret") && !page.contains("<script"), "{page}");
        assert!(!page.contains("<nav>"), "one prompt needs no list");
    }
}
