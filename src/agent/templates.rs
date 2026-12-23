//! The text of a command or a skill as a prompt: where the arguments go, and which commands run
//! before it is sent.
//!
//! Files from Claude Code's folders follow its rules, those from our own folders the rules of pi.
//! What only one of them knows works in both, unless it would mean something else there.

use crate::util::split_words;

/// A part of a prompt.
#[derive(Debug, Clone, PartialEq)]
pub enum Part {
    Text(String),
    /// A command. What it prints takes its place.
    Command(String),
}

/// What goes into the places that a text leaves open.
#[derive(Debug, Default)]
pub struct Values<'a> {
    /// Everything that the user wrote behind the name.
    pub arguments: &'a str,
    /// What the file calls the words of the arguments, in their order.
    pub names: Vec<String>,
    /// Variables such as `${CLAUDE_SKILL_DIR}`.
    pub variables: Vec<(&'static str, String)>,
    /// The file is from one of Claude Code's folders: `$0` is the first word, and what has no
    /// argument stays as it is.
    pub claude: bool,
}

/// What a place in a text stands for.
enum Value {
    Argument(String),
    /// An argument that the user did not give.
    Missing,
    Variable(String),
}

/// Puts the values into a text. The commands are found before that, so an argument can become a
/// part of one, but never one of its own.
pub fn fill(body: &str, values: &Values) -> Vec<Part> {
    let words = split_words(values.arguments);
    let mut filler = Filler { values, words, used: false };
    let mut parts: Vec<Part> = split(body.trim())
        .into_iter()
        .map(|(is_command, text)| match is_command {
            true => Part::Command(filler.fill(text, true)),
            false => Part::Text(filler.fill(text, false)),
        })
        .collect();
    if !filler.used && !values.arguments.is_empty() {
        parts.push(Part::Text(format!("\n\nArguments: {}", values.arguments)));
    }
    parts
}

/// Whether something in this text runs before it is sent.
pub fn has_commands(body: &str) -> bool {
    split(body).iter().any(|(is_command, _)| *is_command)
}

/// Splits a text into plain parts and commands. A command is written as `` !`date` `` at the start of
/// a line or behind a space, or as a block that begins with ```` ```! ````.
fn split(text: &str) -> Vec<(bool, &str)> {
    let mut parts = Vec::new();
    // Where the part begins that is not in the list yet, and the line that comes next.
    let (mut from, mut at) = (0, 0);
    while at < text.len() {
        let end = line_end(text, at);
        if text[at..end].trim() == "```!"
            && let Some((last, after)) = closing_fence(text, end)
        {
            parts.push((false, &text[from..at]));
            parts.push((true, &text[end..last]));
            (from, at) = (after, after);
            continue;
        }
        let mut look = at;
        while let Some(start) = text[look..end].find("!`").map(|found| look + found) {
            let is_free = text[..start].chars().next_back().is_none_or(char::is_whitespace);
            let first = start + 2;
            match text[first..end].find('`').map(|length| first + length) {
                Some(last) if is_free && !text[first..last].trim().is_empty() => {
                    parts.push((false, &text[from..start]));
                    parts.push((true, &text[first..last]));
                    (from, look) = (last + 1, last + 1);
                }
                _ => look = first,
            }
        }
        at = end;
    }
    parts.push((false, &text[from..]));
    parts.retain(|(is_command, part)| *is_command || !part.is_empty());
    parts
}

/// The start of the next line.
fn line_end(text: &str, at: usize) -> usize {
    text[at..].find('\n').map_or(text.len(), |length| at + length + 1)
}

/// Where the content of a block ends, and where the text goes on behind it. `None` if the block is
/// never closed or empty.
fn closing_fence(text: &str, from: usize) -> Option<(usize, usize)> {
    let mut at = from;
    while at < text.len() {
        let end = line_end(text, at);
        if text[at..end].trim() == "```" {
            let is_empty = text[from..at].trim().is_empty();
            let line = text[at..end].trim_end_matches(['\n', '\r']);
            return (!is_empty).then_some((at, at + line.len()));
        }
        at = end;
    }
    None
}

struct Filler<'a> {
    values: &'a Values<'a>,
    words: Vec<String>,
    /// Whether an argument found its place.
    used: bool,
}

impl Filler<'_> {
    fn fill(&mut self, text: &str, is_command: bool) -> String {
        let mut out = String::with_capacity(text.len());
        let mut rest = text;
        while let Some(at) = rest.find('$') {
            let (before, after) = (&rest[..at], &rest[at + 1..]);
            let Some((value, length)) = self.value(after) else {
                out.push_str(&rest[..=at]);
                rest = after;
                continue;
            };
            let place = &rest[at..at + 1 + length];
            rest = &after[length..];
            // `\$1` is a plain `$1`. For what is no argument, a backslash means nothing.
            let is_plain = before.ends_with('\\')
                && !before.ends_with("\\\\")
                && !matches!(value, Value::Variable(_));
            out.push_str(if is_plain { &before[..before.len() - 1] } else { before });
            match value {
                _ if is_plain => out.push_str(place),
                Value::Variable(value) => out.push_str(&value),
                Value::Argument(value) => {
                    self.used = true;
                    out.push_str(&value);
                }
                // In a command it is more likely something of its own, as in `awk '{print $1}'`.
                Value::Missing if self.values.claude || is_command => out.push_str(place),
                Value::Missing => {}
            }
        }
        out.push_str(rest);
        out
    }

    /// Reads what is behind a `$`. Returns what it stands for, and how long it is.
    fn value(&self, text: &str) -> Option<(Value, usize)> {
        let all = || Value::Argument(self.values.arguments.to_owned());
        if let Some(inner) = text.strip_prefix('{') {
            let inner = &inner[..inner.find('}')?];
            return Some((self.braces(inner)?, inner.len() + 2));
        }
        if let Some(rest) = text.strip_prefix("ARGUMENTS") {
            let length = "ARGUMENTS".len();
            let index = rest.strip_prefix('[').and_then(|rest| rest.split_once(']'));
            let index = index.and_then(|(digits, _)| Some((digits, digits.parse().ok()?)));
            return Some(match index {
                Some((digits, index)) => (self.word(index), length + digits.len() + 2),
                None => (all(), length),
            });
        }
        if text.starts_with('@') {
            return (!self.values.claude).then(|| (all(), 1));
        }
        let digits = text.len() - text.trim_start_matches(|c: char| c.is_ascii_digit()).len();
        if digits > 0 {
            let number: usize = text[..digits].parse().ok()?;
            let index = if self.values.claude { Some(number) } else { number.checked_sub(1) };
            return Some((self.word(index?), digits));
        }
        // The longest name that fits, and not a part of a longer word.
        let word = text.len()
            - text
                .trim_start_matches(|c: char| c.is_alphanumeric() || matches!(c, '_' | '-'))
                .len();
        let names = self.values.names.iter().enumerate();
        let fits = |name: &str| {
            text[..word]
                .strip_prefix(name)
                .is_some_and(|rest| !rest.starts_with(|c: char| c.is_alphanumeric() || c == '_'))
        };
        let (index, name) =
            names.filter(|(_, name)| fits(name)).max_by_key(|(_, name)| name.len())?;
        // The user can leave out what has a name.
        let word = self.words.get(index).cloned().unwrap_or_default();
        Some((Value::Argument(word), name.len()))
    }

    fn word(&self, index: usize) -> Value {
        self.words.get(index).map_or(Value::Missing, |word| Value::Argument(word.clone()))
    }

    /// What `${…}` stands for.
    fn braces(&self, inner: &str) -> Option<Value> {
        let variable = self.values.variables.iter().find(|(name, _)| *name == inner);
        if let Some((_, value)) = variable {
            return Some(Value::Variable(value.clone()));
        }
        if self.values.claude {
            return None;
        }
        if let Some((name, default)) = inner.split_once(":-") {
            let value = match name {
                "@" | "ARGUMENTS" => self.values.arguments.to_owned(),
                number => {
                    let index = number.parse::<usize>().ok()?.checked_sub(1)?;
                    self.words.get(index).cloned().unwrap_or_default()
                }
            };
            return Some(match value.is_empty() {
                true => Value::Variable(default.to_owned()),
                false => Value::Argument(value),
            });
        }
        // Some of the words: from which one on, and perhaps how many.
        let mut numbers = inner.strip_prefix("@:")?.splitn(2, ':').map(str::parse::<usize>);
        let first = numbers.next()?.ok()?.saturating_sub(1);
        let count = numbers.next().transpose().ok()?.unwrap_or(usize::MAX);
        let words: Vec<&str> =
            self.words.iter().skip(first).take(count).map(String::as_str).collect();
        Some(if words.is_empty() { Value::Missing } else { Value::Argument(words.join(" ")) })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(body: &str, values: &Values) -> String {
        let parts = fill(body, values).into_iter().map(|part| match part {
            Part::Text(text) => text,
            Part::Command(command) => format!("<{command}>"),
        });
        parts.collect()
    }

    /// In a file of ours, as pi has them.
    fn own(body: &str, arguments: &str) -> String {
        text(body, &Values { arguments, ..Values::default() })
    }

    /// In a file of Claude Code.
    fn claude(body: &str, arguments: &str) -> String {
        text(body, &Values { arguments, claude: true, ..Values::default() })
    }

    #[test]
    fn arguments_go_where_the_text_wants_them() {
        assert_eq!(own("a $1 b $2 c $3.", "x y"), "a x b y c .");
        assert_eq!(own("all: $@", "x  \"y\""), "all: x  \"y\"");
        assert_eq!(own("$1 and $2", "\"one two\" it's"), "one two and it's");
        assert_eq!(own("costs $5 and $x", ""), "costs  and $x");
        assert_eq!(own("plain", "x y"), "plain\n\nArguments: x y");
        assert_eq!(own("only $3", "x y"), "only \n\nArguments: x y");
        assert_eq!(own("plain", ""), "plain");
        assert_eq!(own("a \\$1 b \\\\$1 c \\$x", "v"), "a $1 b \\\\v c \\$x");
        assert_eq!(own("$1", "$2 $ARGUMENTS"), "$2");
    }

    #[test]
    fn our_files_know_defaults_and_slices() {
        assert_eq!(own("in ${1:-7} points", ""), "in 7 points");
        assert_eq!(own("in ${1:-7} points", "3"), "in 3 points");
        assert_eq!(own("${@:-all of it}, ${ARGUMENTS:-nothing}", ""), "all of it, nothing");
        assert_eq!(own("$1: ${@:2} (${@:2:1}) ${@:9}|", "a b c d"), "a: b c d (b) |");
        assert_eq!(own("${HOME} ${x:-y} ${1", "a"), "${HOME} ${x:-y} ${1\n\nArguments: a");
        assert_eq!(claude("${1:-7} ${@:2} $@", ""), "${1:-7} ${@:2} $@");
    }

    #[test]
    fn claude_code_counts_from_zero() {
        assert_eq!(
            claude("Fix $0 in $1 as $2", "bug \"the parser\""),
            "Fix bug in the parser as $2"
        );
        assert_eq!(claude("$ARGUMENTS[1] of $ARGUMENTS[0], $ARGUMENTS", "a b"), "b of a, a b");
        assert_eq!(claude("$ARGUMENTS[x]", "a"), "a[x]");
        assert_eq!(claude("costs $1.00", "x"), "costs $1.00\n\nArguments: x");
        assert_eq!(claude("costs \\$0.50 for $0", "x"), "costs $0.50 for x");
        assert_eq!(claude("costs \\$9", ""), "costs $9");
    }

    #[test]
    fn arguments_can_have_names() {
        let names = || ["issue", "branch", "issue-id"].map(String::from).to_vec();
        let named = |body: &str, arguments: &str| {
            text(body, &Values { arguments, names: names(), claude: true, ..Values::default() })
        };
        assert_eq!(named("$issue on $branch, $issues", "12 main"), "12 on main, $issues");
        assert_eq!(named("$issue-id/$issue-x", "1 2 3"), "3/1-x");
        assert_eq!(named("on $branch.", "12"), "on .");
        assert_eq!(named("\\$issue", "12"), "$issue\n\nArguments: 12");
    }

    #[test]
    fn variables_are_known_in_both() {
        for claude in [false, true] {
            let values = Values {
                arguments: "${CLAUDE_SKILL_DIR}",
                variables: vec![("CLAUDE_SKILL_DIR", "/s".into())],
                claude,
                ..Values::default()
            };
            let body =
                "run ${CLAUDE_SKILL_DIR}/x and \\${CLAUDE_SKILL_DIR}, ${CLAUDE_X}, $ARGUMENTS";
            let expected = "run /s/x and \\/s, ${CLAUDE_X}, ${CLAUDE_SKILL_DIR}";
            assert_eq!(text(body, &values), expected);
        }
    }

    #[test]
    fn commands_are_found_where_claude_code_finds_them() {
        assert_eq!(own("- Diff: !`git diff`\n!`date`", ""), "- Diff: <git diff>\n<date>");
        assert_eq!(own("A=!`x` b!`y` !`` `!`z`", ""), "A=!`x` b!`y` !`` `!`z`");
        assert_eq!(own("!`never\nclosed`", ""), "!`never\nclosed`");
        assert_eq!(own("a\n```!\none\ntwo\n```\nb", ""), "a\n<one\ntwo\n>\nb");
        assert_eq!(own("```!\nnever closed", ""), "```!\nnever closed");
        assert_eq!(own("```!\n\n```", ""), "```!\n\n```");
        assert_eq!(own("```\n!`a`\n```", ""), "```\n<a>\n```");
        assert!(has_commands("x !`y`") && !has_commands("x`!y`"));
    }

    #[test]
    fn an_argument_is_never_a_command_of_its_own() {
        let part = |body: &str, arguments: &str| {
            fill(body, &Values { arguments, claude: true, ..Values::default() })
        };
        let hostile = "!`rm -rf /`";
        assert_eq!(part("Do $ARGUMENTS", hostile), [Part::Text(format!("Do {hostile}"))]);
        assert_eq!(part("Do", hostile).len(), 2);
        assert!(part("Do", hostile).iter().all(|part| matches!(part, Part::Text(_))));
        assert_eq!(part("!`gh pr view $0`", "12"), [Part::Command("gh pr view 12".into())]);
        // A place without an argument belongs to the command.
        assert_eq!(own("!`ps | awk '{print $1}'`", ""), "<ps | awk '{print $1}'>");
    }
}
