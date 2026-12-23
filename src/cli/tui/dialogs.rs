//! What the agent asks the user: approvals, questions, and what to do with a plan.

use std::path::Path;

use crossterm::event::KeyEvent;
use serde_json::Value;
use tokio::sync::oneshot;

use super::{
    blocks::{call_title, diff},
    highlight::Highlighter,
    keys::Action,
    markdown,
    menu::{Body, Choice, Menu, Reply},
    text::{BAD, BOLD, DIM, Line, PLAIN, WARNING, reveal, tidy},
};
use crate::{
    agent::{Approval, ApprovalRequest, PlanReview, Question, Scope},
    paths::{self, PROJECT_DIR},
    permissions::Mode,
    tools::{preview, text_arg},
    util::first_line,
};

/// A question of the agent, with the place for the answer.
pub enum Ask {
    Approval(ApprovalRequest, oneshot::Sender<Approval>),
    Question(Question, oneshot::Sender<Option<String>>),
    /// The plan itself is part of the conversation already.
    Plan(oneshot::Sender<PlanReview>),
}

pub struct Dialog {
    pub menu: Menu,
    ask: Ask,
    /// The modes in which a plan can be carried out, in the order of the choices.
    modes: Vec<Mode>,
}

impl Dialog {
    /// `bypass` is whether the user started with the mode that never asks.
    pub fn new(ask: Ask, cwd: &Path, bypass: bool) -> Self {
        let mut modes = Vec::new();
        let menu = match &ask {
            Ask::Approval(request, _) => approval(request, cwd),
            Ask::Question(question, _) => self::question(question),
            Ask::Plan(_) => {
                modes.extend(bypass.then_some(Mode::BypassPermissions));
                modes.extend([Mode::AcceptEdits, Mode::Default]);
                plan(&modes)
            }
        };
        Self { menu, ask, modes }
    }

    /// Whether the agent does not wait for the answer any more.
    pub fn is_void(&self) -> bool {
        match &self.ask {
            Ask::Approval(_, answer) => answer.is_closed(),
            Ask::Question(_, answer) => answer.is_closed(),
            Ask::Plan(answer) => answer.is_closed(),
        }
    }

    /// Takes a key. Returns nothing once the question is answered.
    pub fn key(mut self, event: &KeyEvent, action: Option<Action>) -> Option<Self> {
        let answer = match self.menu.key(event, action) {
            Reply::Open | Reply::Turned(_) => return Some(self),
            Reply::Cancelled => None,
            Reply::Chosen(choices, text) => Some((choices, text)),
        };
        // If nobody waits any more, there is nothing to do.
        match self.ask {
            Ask::Approval(request, sender) => {
                let _ = sender.send(approval_answer(request, answer));
            }
            Ask::Question(question, sender) => {
                let given = answer.map(|(choices, text)| answer_text(&question, &choices, &text));
                if given.as_ref().is_some_and(String::is_empty) {
                    return Some(Self { ask: Ask::Question(question, sender), ..self });
                }
                let _ = sender.send(given);
            }
            Ask::Plan(sender) => {
                let _ = sender.send(plan_answer(&self.modes, answer));
            }
        }
        None
    }
}

// Approvals --------------------------------------------------------------------------------------

const DECLINE: &str = "No, and tell the agent what to do instead";

fn approval(request: &ApprovalRequest, cwd: &Path) -> Menu {
    let ApprovalRequest { call, suggestions, .. } = request;
    let (title, body) = subject(request, cwd);
    let mut choices = vec![Choice::new("Yes", "")];
    if !suggestions.is_empty() {
        let command = text_arg(&call.input, "command");
        let words: Vec<String> = suggestions.iter().map(|rule| in_words(rule, command)).collect();
        let words = reveal(&words.join(" and "));
        choices.push(Choice::new(format!("Yes, and allow {words} in this session"), ""));
        // The rule for a script would have all of it once more.
        let rules: Vec<String> = suggestions.iter().map(|rule| first_line(rule, 100)).collect();
        let rules = format!("adds {} to {PROJECT_DIR}/settings.local.json", rules.join(", "));
        choices.push(Choice::new(
            format!("Yes, and always allow {words} in this project"),
            reveal(&rules),
        ));
    }
    choices.push(Choice::with_text(DECLINE));
    let mut menu = Menu::new(title, choices)
        .confirms()
        .note(note(request))
        .hint("enter to choose · esc to say no and stop the agent");
    if let Some(body) = body {
        menu = menu.body(body);
    }
    menu
}

fn approval_answer(request: ApprovalRequest, answer: Option<(Vec<usize>, String)>) -> Approval {
    let last = if request.suggestions.is_empty() { 1 } else { 3 };
    let always = |scope| Approval::Always { rules: request.suggestions.clone(), scope };
    match answer {
        None => Approval::Decline { feedback: None, stop: true },
        Some((choices, text)) => match choices.first() {
            Some(choice) if *choice == last => {
                let feedback = (!text.is_empty()).then_some(text);
                let stop = feedback.is_none();
                Approval::Decline { feedback, stop }
            }
            Some(1) => always(Scope::Session),
            Some(2) => always(Scope::Project),
            _ => Approval::Once,
        },
    }
}

/// Why it needs approval, unless that is clear from the question, and who wants it.
fn note(request: &ApprovalRequest) -> Line {
    let reason = &request.reason;
    let is_clear = reason == "runs a command"
        || reason.starts_with("uses ")
        || reason.starts_with("fetches from ")
        || (reason.starts_with("changes ") && !reason.contains(", "));
    let mut note = Line::default();
    if !is_clear {
        note.push(format!("This {}.", reveal(reason)), WARNING);
    }
    if let Some(agent) = &request.agent {
        note.push(if note.is_empty() { "" } else { " " }, PLAIN);
        note.push(format!("The subagent \"{}\" wants to do it.", reveal(agent)), DIM);
    }
    note
}

/// A rule in words that everybody understands.
fn in_words(rule: &str, command: &str) -> String {
    let (tool, what) = match rule.split_once('(') {
        Some((tool, rest)) => (tool, rest.strip_suffix(')').unwrap_or(rest)),
        None => return format!("every use of {rule}"),
    };
    match tool {
        "Bash" => match what.strip_suffix(":*") {
            Some(start) => format!("commands like `{start} …`"),
            None if what == command.trim() => "exactly this command".to_owned(),
            None => format!("`{what}`"),
        },
        "Edit" if what == "./**" => "all changes to files in this folder".to_owned(),
        "Edit" => format!("all changes in {}", what.trim_end_matches("/**")),
        "Read" => format!("reading everything in {}", what.trim_end_matches("/**")),
        "WebFetch" => format!("all pages of {}", what.trim_start_matches("domain:")),
        _ => rule.to_owned(),
    }
}

/// What it is about: a title, and everything that matters for the decision.
fn subject(request: &ApprovalRequest, cwd: &Path) -> (Line, Option<Body>) {
    let (name, input) = (request.call.name.as_str(), &request.call.input);
    let title = |text: &str| Line::new(text, BOLD);
    let path = || {
        let path = paths::resolve(cwd, text_arg(input, "path"));
        reveal(&paths::display(&path, cwd))
    };
    match name {
        "bash" => {
            let place = if input["background"] == true { " in the background" } else { "" };
            let command = command(text_arg(input, "command"));
            (title(&format!("Run this command{place}?")), Some(fixed(command)))
        }
        "write" | "edit" => {
            let change = preview(name, input, cwd);
            let verb = match &change {
                Some(Ok(details)) if details["created"] == true => "Create",
                _ if name == "write" => "Replace",
                _ => "Change",
            };
            let title = title(&format!("{verb} {}?", path()));
            let body: Option<Body> = change.map(|change| match change {
                Ok(details) if details["added"] == 0 && details["removed"] == 0 => {
                    fixed(vec![Line::new("  Its content stays as it is.", DIM)])
                }
                Ok(details) => Box::new(move |width| diff(&details, width)) as Body,
                Err(error) => {
                    fixed(vec![Line::new(format!("This will not work: {}", tidy(&error)), BAD)])
                }
            });
            (title, body)
        }
        "web_fetch" => {
            let url = Line::new(format!("  {}", reveal(text_arg(input, "url"))), PLAIN);
            (title("Fetch this page?"), Some(fixed(vec![url])))
        }
        "read" => (title(&format!("Read {}?", path())), None),
        "mcp" => {
            let tool = reveal(text_arg(input, "tool"));
            (title(&format!("Call {tool}?")), arguments(&input["arguments"]))
        }
        "grep" | "glob" => {
            let mut line = call_title(name, &reveal(&request.title)).restyle(|_| BOLD);
            line.push("?", BOLD);
            (line, None)
        }
        _ => (title(&format!("Use {}?", reveal(name))), arguments(input)),
    }
}

/// A body that is the same at every width, apart from its line breaks.
fn fixed(lines: Vec<Line>) -> Body {
    let indent = Line::from("    ");
    Box::new(move |width| lines.iter().flat_map(|line| line.wrap(width, &indent)).collect())
}

fn command(text: &str) -> Vec<Line> {
    let mut shell = Highlighter::new("bash");
    let text = reveal(text.trim());
    let lines = text.lines().map(|line| {
        let mut indented = Line::from("  ");
        indented.append(shell.line(line));
        indented
    });
    lines.collect()
}

/// The arguments of a tool that the harness knows nothing about.
fn arguments(input: &Value) -> Option<Body> {
    let mut lines = Vec::new();
    for (name, value) in input.as_object()? {
        let mut line = Line::new(format!("  {}: ", reveal(name)), DIM);
        match value.as_str() {
            Some(text) if text.trim_end().contains('\n') => {
                lines.push(line);
                let text = reveal(text.trim_end());
                lines.extend(text.lines().map(|line| Line::from(format!("    {line}").as_str())));
            }
            Some(text) => {
                line.push(reveal(text.trim_end()), PLAIN);
                lines.push(line);
            }
            None => {
                line.push(reveal(&value.to_string()), PLAIN);
                lines.push(line);
            }
        }
    }
    (!lines.is_empty()).then(|| fixed(lines))
}

// Questions --------------------------------------------------------------------------------------

fn question(question: &Question) -> Menu {
    let text = tidy(question.question.trim());
    let (title, rest) = text.split_once('\n').unwrap_or((&text, ""));
    let mut choices: Vec<Choice> = question
        .options
        .iter()
        .map(|option| {
            Choice::new(option.label.as_str(), option.description.as_deref().unwrap_or_default())
        })
        .collect();
    let hint = match (choices.is_empty(), question.multiple) {
        (true, _) => "enter to answer · esc not to answer",
        (_, false) => "enter to choose · esc not to answer",
        (_, true) => "space to select · enter to answer · esc not to answer",
    };
    if !choices.is_empty() && !question.is_closed() {
        choices.push(Choice::with_text("Something else:"));
    }
    let labels: Vec<&str> = choices.iter().map(|choice| choice.label.as_str()).collect();
    let is_yes_or_no = labels == ["Yes", "No"];
    let mut menu = Menu::new(title.to_owned(), choices).hint(hint);
    if is_yes_or_no {
        menu = menu.confirms();
    }
    if question.multiple && !question.options.is_empty() {
        menu = menu.multiple();
    }
    if !rest.trim().is_empty() {
        let rest = rest.trim().to_owned();
        menu = menu.body(Box::new(move |width| markdown::lines(&rest, width)));
    }
    menu
}

fn answer_text(question: &Question, choices: &[usize], text: &str) -> String {
    let chosen = choices.iter().filter_map(|choice| question.options.get(*choice));
    let mut answers: Vec<&str> = chosen.map(|option| option.label.as_str()).collect();
    if !text.is_empty() {
        answers.push(text);
    }
    answers.join(", ")
}

// Plans ------------------------------------------------------------------------------------------

fn plan(modes: &[Mode]) -> Menu {
    let mut choices: Vec<Choice> = modes
        .iter()
        .map(|mode| match mode {
            Mode::AcceptEdits => Choice::new("Yes, and accept edits", ""),
            Mode::BypassPermissions => Choice::new("Yes, and never ask", ""),
            _ => Choice::new("Yes, and ask before edits", ""),
        })
        .collect();
    choices.push(Choice::with_text("No, change this in the plan:"));
    Menu::new("Carry out this plan?".to_owned(), choices)
        .confirms()
        .hint("enter to choose · esc to keep planning")
}

fn plan_answer(modes: &[Mode], answer: Option<(Vec<usize>, String)>) -> PlanReview {
    let Some((choices, text)) = answer else { return PlanReview::Decline { feedback: None } };
    match choices.first().and_then(|choice| modes.get(*choice)) {
        Some(mode) => PlanReview::Approve(*mode),
        None => PlanReview::Decline { feedback: (!text.is_empty()).then_some(text) },
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use crossterm::event::{KeyCode, KeyModifiers};
    use serde_json::json;

    use super::*;
    use crate::{agent, cli::tui::keys::Keys, types::ToolCall};

    impl Dialog {
        /// Types text, where a line end is the enter key and an escape character is esc.
        fn write(self, text: &str) -> Option<Self> {
            let (keys, _) = Keys::new(&BTreeMap::new());
            let mut dialog = self;
            for c in text.chars() {
                let code = match c {
                    '\n' => KeyCode::Enter,
                    '\x1b' => KeyCode::Esc,
                    c => KeyCode::Char(c),
                };
                let event = KeyEvent::new(code, KeyModifiers::NONE);
                dialog = dialog.key(&event, keys.action(&event))?;
            }
            Some(dialog)
        }

        fn shows(&mut self) -> Vec<String> {
            self.menu.view(90, 40).0.iter().map(Line::text).collect()
        }
    }

    fn request(name: &str, input: Value, reason: &str, rules: &[&str]) -> ApprovalRequest {
        ApprovalRequest {
            call: ToolCall { id: "1".into(), name: name.into(), input },
            title: String::new(),
            reason: reason.into(),
            suggestions: rules.iter().map(|rule| (*rule).to_owned()).collect(),
            agent: None,
        }
    }

    fn approve(request: ApprovalRequest, cwd: &Path) -> (Dialog, oneshot::Receiver<Approval>) {
        let (sender, answer) = oneshot::channel();
        (Dialog::new(Ask::Approval(request, sender), cwd, false), answer)
    }

    /// Nobody can agree to something that is not on the screen.
    #[test]
    fn a_long_script_leaves_room_for_the_question() {
        let script: Vec<String> = (1..=60).map(|line| format!("echo line {line} of it")).collect();
        let script = script.join("\n");
        let rule = format!("Bash({script})");
        let input = json!({"command": script});
        let asked = || request("bash", input.clone(), "is too complex to check", &[&rule]);
        for (width, height) in [(80, 23), (40, 20), (120, 39)] {
            for (at, choice) in ["", "2", "3", "4"].into_iter().enumerate() {
                let (dialog, _answer) = approve(asked(), Path::new("/p"));
                let dialog = dialog.write(choice).unwrap();
                let mut menu = dialog.menu;
                let lines: Vec<String> =
                    menu.view(width, height).0.iter().map(Line::text).collect();
                let screen = lines.join("\n");
                assert!(lines.len() <= height, "{width}x{height}: {}\n{screen}", lines.len());
                let current = format!("› {}. ", at + 1);
                for text in ["Run this command?", "echo line 1 of it", "1. Yes", "4. No", &current]
                {
                    assert!(screen.contains(text), "{width}x{height}, no {text}:\n{screen}");
                }
            }
        }
    }

    #[test]
    fn a_command_is_shown_in_full() {
        let input =
            json!({"command": "npm test -- --watch\necho \u{202e}done", "background": true});
        let asked = || request("bash", input.clone(), "runs a command", &["Bash(npm test:*)"]);
        let (mut dialog, mut answer) = approve(asked(), Path::new("."));
        assert_eq!(
            dialog.shows(),
            [
                "Run this command in the background?",
                "",
                "  npm test -- --watch",
                "  echo <U+202E>done",
                "",
                "› 1. Yes",
                "  2. Yes, and allow commands like `npm test …` in this session",
                "  3. Yes, and always allow commands like `npm test …` in this project",
                "     adds Bash(npm test:*) to .vocs-harness/settings.local.json",
                "  4. No, and tell the agent what to do instead",
                "",
                "enter to choose · esc to say no and stop the agent",
            ]
        );
        assert!(dialog.write("y\n").is_none());
        assert_eq!(answer.try_recv().unwrap(), Approval::Once);

        let answered = |keys: &str| {
            let (dialog, mut answer) = approve(asked(), Path::new("."));
            assert!(dialog.write(keys).is_none(), "{keys:?}");
            answer.try_recv().unwrap()
        };
        let rules = vec!["Bash(npm test:*)".to_owned()];
        let always = |scope| Approval::Always { rules: rules.clone(), scope };
        assert_eq!(answered("2\n"), always(Scope::Session));
        assert_eq!(answered("3\n"), always(Scope::Project));
        for text in ["use yarn", "3 folders are enough, please stop", "why do you need this?"] {
            let feedback = Some(text.to_owned());
            let decline = Approval::Decline { feedback, stop: false };
            assert_eq!(answered(&format!("{text}\n")), decline);
        }
        for keys in ["4\n", "n\n", "\x1b"] {
            assert_eq!(answered(keys), Approval::Decline { feedback: None, stop: true });
        }
    }

    #[test]
    fn a_change_is_shown_as_a_diff() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.txt"), "one\ntwo\n").unwrap();
        let edit = |old: &str| {
            let input = json!({"path": "a.txt", "edits": [{"oldText": old, "newText": "2"}]});
            let mut asked = request("edit", input, "changes a.txt", &["Edit(./**)"]);
            asked.agent = Some("general".into());
            approve(asked, dir.path()).0.shows()
        };
        let shown = edit("two");
        assert_eq!(shown[0], "Change a.txt?");
        assert_eq!(shown[2..5], ["  1   one", "  2 - two", "  2 + 2"]);
        assert_eq!(shown[6], "The subagent \"general\" wants to do it.");
        assert_eq!(
            shown[9],
            "  2. Yes, and allow all changes to files in this folder in this session"
        );
        assert!(edit("three")[2].starts_with("This will not work: "));

        let write = |path: &str, reason: &str| {
            let asked = request("write", json!({"path": path, "content": "x\n"}), reason, &[]);
            approve(asked, dir.path()).0.shows()
        };
        assert_eq!(write("b.txt", "changes b.txt")[..3], ["Create b.txt?", "", "  1   x"]);
        let shown = write("a.txt", "changes a.txt, a protected file");
        assert_eq!(shown[0], "Replace a.txt?");
        assert!(shown.contains(&"This changes a.txt, a protected file.".to_owned()));
        assert!(shown.contains(&"  2. No, and tell the agent what to do instead".to_owned()));
    }

    #[test]
    fn other_tools_show_their_arguments() {
        let arguments = json!({"title": "Bug", "body": "a\nb\n", "labels": ["x"]});
        let input = json!({"tool": "github/create_issue", "arguments": arguments});
        let rule = "mcp__github__create_issue";
        let (mut dialog, _) = approve(request("mcp", input, "uses it", &[rule]), Path::new("."));
        let shown = dialog.shows();
        assert_eq!(shown[0], "Call github/create_issue?");
        let mut body = shown[2..7].to_vec();
        body.sort();
        assert_eq!(body, ["    a", "    b", "  body:", "  labels: [\"x\"]", "  title: Bug"]);
        assert!(shown[9].contains("every use of mcp__github__create_issue"));

        let (mut dialog, _) =
            approve(request("deploy", json!({}), "uses deploy", &[]), Path::new("."));
        assert_eq!(dialog.shows()[..3], ["Use deploy?", "", "› 1. Yes"]);
        assert_eq!(in_words("WebFetch(domain:x.org)", ""), "all pages of x.org");
        assert_eq!(in_words("Bash(a | b)", "a | b\n"), "exactly this command");
        assert_eq!(in_words("Read(/etc/**)", ""), "reading everything in /etc");
    }

    fn ask(labels: &[&str], multiple: bool) -> (Dialog, oneshot::Receiver<Option<String>>) {
        let options = labels.iter().map(|label| agent::Choice {
            label: (*label).to_owned(),
            description: (*label == "a").then(|| "the first".to_owned()),
        });
        let question = Question {
            question: "Which one?\nThis **matters**.".into(),
            options: options.collect(),
            multiple,
            closed: labels == ["Yes", "No"],
        };
        let (sender, answer) = oneshot::channel();
        (Dialog::new(Ask::Question(question, sender), Path::new("."), false), answer)
    }

    #[test]
    fn questions_take_choices_and_text() {
        let (mut dialog, _answer) = ask(&["a", "b"], false);
        assert_eq!(
            dialog.shows()[..8],
            [
                "Which one?",
                "",
                "This matters.",
                "",
                "› 1. a",
                "     the first",
                "  2. b",
                "  3. Something else:"
            ]
        );
        let answered = |options: &[&str], multiple, keys: &str| {
            let (dialog, mut answer) = ask(options, multiple);
            assert!(dialog.write(keys).is_none(), "{keys:?}");
            answer.try_recv().unwrap()
        };
        assert_eq!(answered(&["a", "b"], false, "2\n").as_deref(), Some("b"));
        assert_eq!(answered(&["a", "b"], false, "neither\n").as_deref(), Some("neither"));
        assert_eq!(answered(&["a", "b"], false, "2 of them\n").as_deref(), Some("2 of them"));
        assert_eq!(answered(&["a", "b"], false, "\x1b"), None);
        assert_eq!(answered(&["a", "b"], true, "12\n").as_deref(), Some("a, b"));
        assert_eq!(answered(&["a", "b"], true, "1and c\n").as_deref(), Some("a, and c"));
        assert_eq!(answered(&[], false, "\nyes\n").as_deref(), Some("yes"));
        let (mut dialog, _answer) = ask(&["Yes", "No"], false);
        assert_eq!(dialog.shows()[4..6], ["› 1. Yes", "  2. No"]);
        assert!(!dialog.shows().iter().any(|line| line.contains("else")));
        assert_eq!(answered(&["Yes", "No"], false, "y\n").as_deref(), Some("Yes"));
        assert_eq!(answered(&["Yes", "No"], false, "n\n").as_deref(), Some("No"));
        // Something else has to be said.
        assert!(ask(&["a"], false).0.write("2\n").is_some());
    }

    #[test]
    fn a_plan_is_approved_with_a_mode() {
        let answered = |bypass, keys: &str| {
            let (sender, mut answer) = oneshot::channel();
            let dialog = Dialog::new(Ask::Plan(sender), Path::new("."), bypass);
            assert!(dialog.write(keys).is_none(), "{keys:?}");
            answer.try_recv().unwrap()
        };
        assert_eq!(answered(false, "\n"), PlanReview::Approve(Mode::AcceptEdits));
        assert_eq!(answered(false, "2\n"), PlanReview::Approve(Mode::Default));
        assert_eq!(answered(true, "y\n"), PlanReview::Approve(Mode::BypassPermissions));
        assert_eq!(answered(false, "\x1b"), PlanReview::Decline { feedback: None });
        let feedback = Some("smaller steps".to_owned());
        assert_eq!(answered(false, "smaller steps\n"), PlanReview::Decline { feedback });
    }

    #[test]
    fn nobody_answers_a_question_that_was_taken_back() {
        let (dialog, answer) = ask(&["a"], false);
        assert!(!dialog.is_void());
        drop(answer);
        assert!(dialog.is_void());
        assert!(dialog.write("1\n").is_none());
    }
}
