//! `edit`: replaces exact pieces of text in a file and leaves everything else as it is, line ends
//! and byte order mark included.

use std::{ops::Range, path::Path};

use async_trait::async_trait;
use serde::Deserialize;
use serde_json::{Value, json};
use similar::{Algorithm, DiffTag, capture_diff_slices};
use unicode_normalization::UnicodeNormalization;

use super::{
    Tool, ToolContext, ToolOutput,
    files::{cannot_open, diff, io_error, path_of, path_title, rename_path},
    parse,
};
use crate::{paths, permissions::Access, read, types::ToolSpec, util::plural};

pub struct EditTool;

#[derive(Debug, Deserialize)]
struct Args {
    path: String,
    edits: Vec<Edit>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Edit {
    pub old_text: String,
    pub new_text: String,
    #[serde(default)]
    pub all: bool,
}

#[async_trait]
impl Tool for EditTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "edit".into(),
            description: "Changes parts of a file by replacing exact text. Each oldText must occur exactly once in the file, unless all is set, so include enough surrounding lines to make it unique, but no more than that. Put several changes to one file into one call: every oldText is matched against the file as it was before the call, and either all edits are made or none.".into(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "path": {"type": "string", "description": "Absolute, or relative to the working directory"},
                    "edits": {
                        "type": "array",
                        "minItems": 1,
                        "items": {
                            "type": "object",
                            "properties": {
                                "oldText": {"type": "string", "description": "The text to replace, with its exact whitespace and line breaks"},
                                "newText": {"type": "string", "description": "The text to put there. Empty deletes oldText."},
                                "all": {"type": "boolean", "description": "Replace every occurrence"},
                            },
                            "required": ["oldText", "newText"],
                            "additionalProperties": false,
                        },
                    },
                },
                "required": ["path", "edits"],
                "additionalProperties": false,
            }),
        }
    }

    fn prepare(&self, input: Value) -> Value {
        let mut input = rename_path(input);
        let Some(object) = input.as_object_mut() else {
            return input;
        };
        rename_edit(object);
        // One edit written directly into the call.
        if !object.contains_key("edits") && object.contains_key("oldText") {
            let mut edit = serde_json::Map::new();
            for name in ["oldText", "newText", "all"] {
                edit.extend(object.shift_remove(name).map(|value| (name.to_owned(), value)));
            }
            object.insert("edits".into(), json!([edit]));
        }
        if let Some(edits) = object.get_mut("edits") {
            if let Some(parsed) = edits.as_str().and_then(|text| serde_json::from_str(text).ok()) {
                *edits = parsed;
            }
            match edits {
                Value::Array(edits) => {
                    edits.iter_mut().filter_map(Value::as_object_mut).for_each(rename_edit);
                }
                Value::Object(edit) => rename_edit(edit),
                _ => {}
            }
        }
        input
    }

    fn access(&self, input: &Value, cwd: &Path) -> Result<Access, String> {
        Ok(Access::Edit(vec![path_of(input, cwd)]))
    }

    fn title(&self, input: &Value, cwd: &Path) -> String {
        path_title(input, cwd)
    }

    async fn run(&self, input: Value, cx: &ToolContext) -> ToolOutput {
        let args: Args = match parse(input) {
            Ok(args) => args,
            Err(error) => return ToolOutput::error(error),
        };
        let path = paths::resolve(&cx.cwd, &args.path);
        let _lock = cx.files.lock(&path).await;
        let bytes = match read::bytes(&path) {
            Ok(bytes) => bytes,
            Err(error) => return cannot_open("edit", &args.path, &cx.cwd, &error),
        };
        let Ok(text) = std::str::from_utf8(&bytes) else {
            return ToolOutput::error(format!(
                "{} is not UTF-8 text, so editing it here would damage it. Change it with a script instead.",
                args.path
            ));
        };
        let stale = cx.files.changed_since_seen(&path, &bytes);
        let edited = match apply(text, &args.edits) {
            Ok(edited) => edited,
            Err(problem) => {
                let stale = if stale {
                    " The file changed on disk since you last read it, so read it again."
                } else {
                    ""
                };
                return ToolOutput::error(format!(
                    "Nothing was changed in {}: {problem}{stale}",
                    args.path
                ));
            }
        };
        if let Err(error) = cx.files.write(&path, Some(&bytes), edited.text.as_bytes()) {
            return io_error("write", &args.path, &error);
        }
        let mut message = format!("Edited {}: {}.", args.path, plural(edited.count, "replacement"));
        if edited.loose {
            message.push_str(
                " Some oldText only matched after ignoring differences in quotes, dashes or spaces. What the edit leaves unchanged kept its own.",
            );
        }
        if stale {
            message.push_str(
                " The file had changed on disk since you last read it; the edit was made to its current version.",
            );
        }
        let mut details = diff(text, &edited.text);
        details["path"] = path.to_string_lossy().into();
        ToolOutput::text(message).with_details(details).with_seen(cx.files.last_seen(&path))
    }
}

fn rename_edit(edit: &mut serde_json::Map<String, Value>) {
    for (theirs, ours) in
        [("old_string", "oldText"), ("new_string", "newText"), ("replace_all", "all")]
    {
        if let Some(value) = edit.shift_remove(theirs) {
            edit.entry(ours).or_insert(value);
        }
    }
}

#[derive(Debug, PartialEq)]
pub struct Edited {
    pub text: String,
    pub count: usize,
    /// An edit matched only after ignoring differences in typography.
    pub loose: bool,
}

/// A rewritten text that knows where each of its bytes came from.
struct View {
    text: String,
    /// For every byte of `text`, and for its end, the position in the original.
    origin: Vec<usize>,
}

impl View {
    /// Line ends become `\n`.
    fn exact(original: &str) -> Self {
        let mut view = Self { text: String::with_capacity(original.len()), origin: Vec::new() };
        for (at, c) in original.char_indices() {
            if c == '\r' && original[at + 1..].starts_with('\n') {
                continue;
            }
            // A `\n` after a `\r` stands for both.
            let at = if c == '\n' && original[..at].ends_with('\r') { at - 1 } else { at };
            view.push(c, at);
        }
        view.origin.push(original.len());
        view
    }

    /// In addition, typographic variants become plain, and spaces at line ends disappear.
    fn loose(original: &str) -> Self {
        let exact = Self::exact(original);
        let mut view = Self { text: String::new(), origin: Vec::new() };
        for (at, c) in exact.text.char_indices() {
            if c == '\n' {
                let kept = view.text.trim_end_matches([' ', '\t']).len();
                view.text.truncate(kept);
                view.origin.truncate(kept);
            }
            for plain in plain(c) {
                view.push(plain, exact.origin[at]);
            }
        }
        let kept = view.text.trim_end_matches([' ', '\t']).len();
        view.text.truncate(kept);
        view.origin.truncate(kept);
        view.origin.push(original.len());
        view
    }

    fn push(&mut self, c: char, at: usize) {
        self.text.push(c);
        self.origin.extend(std::iter::repeat_n(at, c.len_utf8()));
    }

    fn find(&self, needle: &str) -> Vec<Range<usize>> {
        if needle.is_empty() {
            return Vec::new();
        }
        let matches = self.text.match_indices(needle);
        matches.map(|(at, found)| self.origin[at]..self.origin[at + found.len()]).collect()
    }
}

/// The plain form of a character that people and models often swap for a typographic one.
fn plain(c: char) -> impl Iterator<Item = char> {
    let c = match c {
        '\u{2018}'..='\u{201b}' => '\'',
        '\u{201c}'..='\u{201f}' => '"',
        '\u{2010}'..='\u{2015}' | '\u{2212}' => '-',
        '\u{a0}' | '\u{2002}'..='\u{200a}' | '\u{202f}' | '\u{205f}' | '\u{3000}' => ' ',
        c => c,
    };
    std::iter::once(c).nfkc()
}

/// In longer pieces, an edit is only compared line by line.
const MAX_INSIDE: usize = 4_000;

/// Words with the signs at them, and the spaces between them.
fn tokens(text: &str) -> Vec<&str> {
    let mut tokens = Vec::new();
    let mut start = 0;
    let mut chars = text.char_indices().peekable();
    while let Some((at, c)) = chars.next() {
        let end = at + c.len_utf8();
        if chars.peek().is_none_or(|(_, next)| next.is_whitespace() != c.is_whitespace()) {
            tokens.push(&text[start..end]);
            start = end;
        }
    }
    tokens
}

fn is_word(token: &str) -> bool {
    token.contains(char::is_alphanumeric)
}

/// The signs in front of a word and behind it.
fn signs(token: &str) -> (&str, &str) {
    let front = token.trim_start_matches(|c: char| !c.is_alphanumeric());
    let back = token.trim_end_matches(|c: char| !c.is_alphanumeric());
    (&token[..token.len() - front.len()], &token[back.len()..])
}

/// What comments begin with. Behind it, quotes mean nothing.
const COMMENTS: &[&str] = &["#", "//", "/*", "{/*", "<!--", "--", ";", "%"];

/// For every token, whether it is in a comment.
fn in_comments(tokens: &[&str]) -> Vec<bool> {
    let (mut inside, mut is_first) = (false, true);
    let tokens = tokens.iter().map(|token| {
        // In a longer comment, lines can begin with a star.
        inside |= COMMENTS.iter().any(|sign| token.starts_with(sign))
            || (is_first && token.starts_with('*'));
        let is_inside = inside;
        if token.contains('\n') {
            (inside, is_first) = (false, true);
        } else if !token.trim().is_empty() {
            is_first = false;
        }
        is_inside
    });
    tokens.collect()
}

/// Whether two forms of a token differ only in apostrophes inside of words, as in `don't`. They are
/// never a part of the code around them.
fn differs_in_apostrophes(one: &str, plain: &str) -> bool {
    let (one, plain): (Vec<char>, Vec<char>) = (one.chars().collect(), plain.chars().collect());
    let is_letter =
        |at: Option<usize>| at.and_then(|at| one.get(at)).is_some_and(|c| c.is_alphanumeric());
    one.len() == plain.len()
        && (0..one.len()).all(|at| {
            let is_inside = is_letter(at.checked_sub(1)) && is_letter(Some(at + 1));
            one[at] == plain[at] || (plain[at] == '\'' && is_inside)
        })
}

/// The new text of an edit for a place in the file that differs from the old text in typography.
/// What the edit leaves as it was stays as the file has it. `None` if there is no telling which part
/// belongs to which.
fn in_style(found: &str, old: &str, new: &str, ends: impl Fn(&str) -> String) -> Option<String> {
    let (here, there) = (View::loose(found), View::loose(old));
    if here.text != there.text {
        return None;
    }
    let at = |offset: usize| there.origin.partition_point(|origin| *origin < offset);
    // The same part as the file has it.
    let own = |part: Range<usize>| {
        let (start, end) = (at(part.start), at(part.end));
        if start >= end {
            return "";
        }
        let last = here.origin[end - 1];
        let rest = &found[last..];
        let length = if rest.starts_with("\r\n") {
            2
        } else {
            rest.chars().next().map_or(0, char::len_utf8)
        };
        &found[here.origin[start]..last + length]
    };

    let mut text = String::with_capacity(new.len());
    let mut from = 0;
    let (was, is): (Vec<&str>, Vec<&str>) =
        (old.split_inclusive('\n').collect(), new.split_inclusive('\n').collect());
    for op in capture_diff_slices(Algorithm::Myers, &was, &is) {
        let (tag, was_lines, is_lines) = op.as_tag_tuple();
        let (before, after) = (was[was_lines].concat(), is[is_lines].concat());
        let end = from + before.len();
        match tag {
            // With the spaces at the end of the last line.
            DiffTag::Equal if end == old.len() => text.push_str(&found[here.origin[at(from)]..]),
            DiffTag::Equal => text.push_str(own(from..end)),
            DiffTag::Replace if before.len().max(after.len()) <= MAX_INSIDE => {
                let own = |part: Range<usize>| own(from + part.start..from + part.end);
                let words = changed_words(&before, &after, own, &ends);
                text.push_str(&words.unwrap_or_else(|| ends(&after)));
            }
            _ => text.push_str(&ends(&after)),
        }
        from = end;
    }
    (View::loose(&text).text == View::loose(new).text).then_some(text)
}

/// The new text of an edit whose old text is in the file, apart from the line ends. Lines that stay
/// as they were keep theirs.
fn with_own_ends(found: &str, old: &str, new: &str, ends: impl Fn(&str) -> String) -> String {
    fn lines(text: &str) -> Vec<&str> {
        text.split_inclusive('\n').collect()
    }
    let (own, was, is) = (lines(found), lines(old), lines(new));
    let ops = capture_diff_slices(Algorithm::Myers, &was, &is);
    let parts = ops.iter().map(|op| match op.tag() {
        DiffTag::Equal => own[op.old_range()].concat(),
        _ => ends(&is[op.new_range()].concat()),
    });
    parts.collect()
}

/// A changed piece of text in which the words that are the same are as the file has them, which is
/// what `own` returns for a part of `before`. What is new gets the line ends of the file with `ends`.
/// `None` if it is about something else than before: a quote in new code has nothing to do with the
/// apostrophe that was in a text there.
fn changed_words<'a>(
    before: &str,
    after: &str,
    own: impl Fn(Range<usize>) -> &'a str,
    ends: impl Fn(&str) -> String,
) -> Option<String> {
    let (was, is) = (tokens(before), tokens(after));
    let place = |token: usize| was[..token].iter().map(|token| token.len()).sum::<usize>();
    // A comment can become code, and there quotes do mean something.
    let (was_comment, is_comment) = (in_comments(&was), in_comments(&is));
    let becomes_code = |old: usize, new: usize| was_comment[old] && !is_comment[new];
    let count = |tokens: &[&str]| tokens.iter().filter(|token| is_word(token)).count();
    let ops = capture_diff_slices(Algorithm::Myers, &was, &is);
    let same = ops.iter().filter(|op| op.tag() == DiffTag::Equal);
    let same: usize = same.map(|op| count(&was[op.old_range()])).sum();
    let is_one_word = count(&was) == 1 && count(&is) == 1;
    if same * 2 < count(&was).max(count(&is)) && !is_one_word {
        return None;
    }
    let mut text = String::new();
    for op in ops {
        let (tag, old, new) = op.as_tag_tuple();
        match tag {
            DiffTag::Equal => {
                // A sign next to a change can have another meaning now, like a dash that is a minus.
                let words: Vec<usize> = old.clone().filter(|at| is_word(was[*at])).collect();
                let first = if old.start == 0 { Some(0) } else { words.first().copied() };
                let last = match old.end == was.len() {
                    true => Some(old.end - 1),
                    false => words.last().copied(),
                };
                let (Some(first), Some(last)) = (first, last) else {
                    text.push_str(&ends(&is[new].concat()));
                    continue;
                };
                text.push_str(&ends(&was[old.start..first].concat()));
                let is_new = |at: &usize| {
                    becomes_code(*at, new.start + at - old.start)
                        && !differs_in_apostrophes(own(place(*at)..place(at + 1)), was[*at])
                };
                let all: Vec<usize> = (first..=last).collect();
                for part in all.chunk_by(|one, next| is_new(one) == is_new(next)) {
                    let (from, to) = (part[0], part[part.len() - 1] + 1);
                    if is_new(&from) {
                        text.push_str(&ends(&was[from..to].concat()));
                    } else {
                        text.push_str(own(place(from)..place(to)));
                    }
                }
                text.push_str(&ends(&was[last + 1..old.end].concat()));
            }
            DiffTag::Replace if old.len() == new.len() => {
                for (at, to) in old.zip(new) {
                    let ((front, back), start, token) = (signs(was[at]), place(at), is[to]);
                    let stays = is_word(was[at]) && is_word(token) && !becomes_code(at, to);
                    if stays && signs(token) == (front, back) {
                        let end = start + was[at].len();
                        text.push_str(own(start..start + front.len()));
                        text.push_str(&token[front.len()..token.len() - back.len()]);
                        text.push_str(own(end - back.len()..end));
                    } else {
                        text.push_str(&ends(token));
                    }
                }
            }
            _ => text.push_str(&ends(&is[new].concat())),
        }
    }
    Some(text)
}

/// Makes all edits, or none of them.
pub fn apply(original: &str, edits: &[Edit]) -> Result<Edited, String> {
    let exact = View::exact(original);
    let mut loose_view = None;
    // Which edits only match without typography.
    let mut loose = vec![false; edits.len()];
    let mut replacements: Vec<(Range<usize>, usize)> = Vec::new();
    for (index, edit) in edits.iter().enumerate() {
        let name = || {
            if edits.len() == 1 { "oldText".to_owned() } else { format!("edits[{index}].oldText") }
        };
        let old = edit.old_text.replace("\r\n", "\n");
        if old.is_empty() {
            return Err(format!("{} is empty. Use write to fill or replace a whole file.", name()));
        }
        if old == edit.new_text.replace("\r\n", "\n") {
            return Err(format!("{} and newText are the same.", name()));
        }
        let mut found = exact.find(&old);
        if found.is_empty() {
            let view = loose_view.get_or_insert_with(|| View::loose(original));
            found = view.find(&View::loose(&old).text);
            loose[index] = !found.is_empty();
        }
        match found.len() {
            0 => return Err(format!("{} was not found. {}", name(), hint(&exact.text, &old))),
            1 => {}
            _ if edit.all => {}
            count => {
                let lines: Vec<String> = found
                    .iter()
                    .take(5)
                    .map(|range| line_of(original, range.start).to_string())
                    .collect();
                let more = if count > 5 { ", ..." } else { "" };
                return Err(format!(
                    "{} occurs {count} times, at lines {}{more}. Include more of the surrounding text, or set all to replace every one.",
                    name(),
                    lines.join(", ")
                ));
            }
        }
        replacements.extend(found.into_iter().map(|range| (range, index)));
    }
    replacements.sort_by_key(|(range, _)| (range.start, range.end));
    for pair in replacements.windows(2) {
        if pair[1].0.start < pair[0].0.end {
            return Err(format!(
                "edits[{}] and edits[{}] overlap. Merge them into one edit.",
                pair[0].1.min(pair[1].1),
                pair[0].1.max(pair[1].1)
            ));
        }
    }
    let windows_lines = original.find('\n').is_some_and(|at| original[..at].ends_with('\r'));
    let ends = |new: &str| if windows_lines { new.replace('\n', "\r\n") } else { new.to_owned() };
    let both = original.matches("\r\n").count();
    let is_mixed = both > 0 && both < original.matches('\n').count();
    let mut text = String::with_capacity(original.len());
    let mut done = 0;
    for (range, index) in &replacements {
        text.push_str(&original[done..range.start]);
        let Edit { old_text, new_text, .. } = &edits[*index];
        let (old, new) = (old_text.replace("\r\n", "\n"), new_text.replace("\r\n", "\n"));
        let found = &original[range.clone()];
        let styled = match loose[*index] {
            true => in_style(found, &old, &new, ends),
            false => is_mixed.then(|| with_own_ends(found, &old, &new, ends)),
        };
        text.push_str(&styled.unwrap_or_else(|| ends(&new)));
        done = range.end;
    }
    text.push_str(&original[done..]);
    Ok(Edited { text, count: replacements.len(), loose: loose.contains(&true) })
}

fn line_of(text: &str, at: usize) -> usize {
    text[..at].matches('\n').count() + 1
}

/// Says where a text that was not found starts to differ from the closest place in the file.
fn hint(text: &str, old: &str) -> String {
    let lines: Vec<&str> = text.lines().collect();
    let wanted: Vec<&str> = old.trim_matches('\n').lines().collect();
    let same = |a: &str, b: &str| a.trim() == b.trim();
    let first = wanted.iter().position(|line| !line.trim().is_empty()).unwrap_or(0);
    let best = (0..lines.len())
        .filter(|at| wanted.get(first).is_some_and(|line| same(lines[*at], line)))
        .map(|at| {
            let pairs = lines[at..].iter().zip(&wanted[first..]);
            (at, pairs.take_while(|(a, b)| same(a, b)).count())
        })
        .max_by_key(|(at, matching)| (*matching, std::cmp::Reverse(*at)));
    let Some((at, matching)) = best else {
        return "No line in the file matches its first line. Read the file again.".into();
    };
    let start = at + 1;
    match (lines.get(at + matching), wanted.get(first + matching)) {
        (_, None) => format!(
            "The text at line {start} is the same except for whitespace. Copy its exact indentation."
        ),
        (Some(line), Some(wanted)) => format!(
            "It matches from line {start}, but line {} is `{}`, not `{}`.",
            start + matching,
            crate::util::ellipsize(line, 200),
            crate::util::ellipsize(wanted, 200)
        ),
        (None, Some(_)) => {
            format!("It matches from line {start}, but the file ends before it does.")
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tools::testing::fixture;

    fn edit(old: &str, new: &str) -> Edit {
        Edit { old_text: old.into(), new_text: new.into(), all: false }
    }

    fn edited(original: &str, edits: &[Edit]) -> String {
        apply(original, edits).unwrap().text
    }

    #[test]
    fn keeps_line_ends_and_the_byte_order_mark() {
        assert_eq!(
            edited("\u{feff}a\r\nb\r\nc\r\n", &[edit("a\nb", "x\ny\nz")]),
            "\u{feff}x\r\ny\r\nz\r\nc\r\n"
        );
        assert_eq!(edited("a\r\nb\r\n", &[edit("a\r\nb\r\n", "c\n")]), "c\r\n");
        // Lines that stay keep their ends, even if the file mixes them.
        let mixed = "a\r\nb\nc\r\nd";
        assert_eq!(edited(mixed, &[edit("d", "e\nf")]), "a\r\nb\nc\r\ne\r\nf");
        assert_eq!(edited(mixed, &[edit("a\nb\nc", "a\nb\nx\ny")]), "a\r\nb\nx\r\ny\r\nd");
        assert_eq!(edited(mixed, &[edit("\nb\nc\n", "\nb\nx\n")]), "a\r\nb\nx\r\nd");
        assert_eq!(edited("a\nb\r\nc", &[edit("a", "x")]), "x\nb\r\nc");
    }

    #[test]
    fn matches_typographic_variants_without_touching_other_lines() {
        let original = "say \u{201c}hi\u{201d} \u{2014} ok  \nkeep \u{201c}this\u{201d}  \n";
        let result = apply(original, &[edit("say \"hi\" - ok\n", "bye\n")]).unwrap();
        assert!(result.loose);
        assert_eq!(result.text, "bye\nkeep \u{201c}this\u{201d}  \n");
        // An exact match wins over a loose one.
        assert_eq!(edited("'a' \u{2018}a\u{2019}", &[edit("'a'", "b")]), "b \u{2018}a\u{2019}");
    }

    #[test]
    fn what_a_loose_edit_leaves_alone_keeps_its_typography() {
        // Whole lines stay, and so do the unchanged words of a changed line and the quotes around
        // changed ones. A dash next to a change could be a minus now.
        let original = "# \u{201c}One\u{201d}  \r\nIt\u{2019}s \u{201c}good\u{201d} \u{2014} ok\u{2026}\r\n\r\nlast \u{2018}line\u{2019}  \r\nend\r\n";
        let old = "# \"One\"\nIt's \"good\" - ok...\n\nlast 'line'";
        let new = "# \"One\"\nIt's \"great\" - ok...\n\"new\"\n\nlast 'line'";
        assert_eq!(
            edited(original, &[edit(old, new)]),
            "# \u{201c}One\u{201d}  \r\nIt\u{2019}s \u{201c}great\u{201d} - ok\u{2026}\r\n\"new\"\r\n\r\nlast \u{2018}line\u{2019}  \r\nend\r\n"
        );
        // Also at the start and the end, and where the text gets shorter.
        let quoted = "a \u{201c}b\u{201d}  c";
        assert_eq!(edited(quoted, &[edit("\"b\"  c", "\"b\"")]), "a \u{201c}b\u{201d}");
        assert_eq!(edited(quoted, &[edit("a \"b", "a \"xb")]), "a \u{201c}xb\u{201d}  c");
        let spaced = "x\u{a0}y = 1  \nz";
        assert_eq!(edited(spaced, &[edit("x y = 1", "x y = 12")]), "x\u{a0}y = 12\nz");
        // A sign that stands for several others cannot be split, so the new text wins.
        assert_eq!(edited("wait\u{2026}", &[edit("wait...", "wait..")]), "wait..");
        let everywhere = Edit { all: true, ..edit("\"a\"", "\"b\"") };
        let result = apply("\u{201c}a\u{201d}, \u{201c}a\u{201d}", &[everywhere]).unwrap();
        assert_eq!(
            (result.text.as_str(), result.count),
            ("\u{201c}b\u{201d}, \u{201c}b\u{201d}", 2)
        );
    }

    /// The model writes a plain quote for the apostrophe in a text. A quote in new code is another
    /// one.
    #[test]
    fn typography_does_not_get_into_code() {
        for (file, new) in [
            ("const a = 'It\u{2019}s on';", "let msg = 'On';"),
            ("title: 'Don\u{2019}t save',", "title: t('dont_save'),"),
            ("// Say \u{201c}hello\u{201d} first\n", "print(\"hi\");\n"),
            ("error: 'Can\u{2019}t open the file',", "error: i18n('open', 'file'),"),
            ("<p>You\u{2019}re offline</p>", "<p>{t('offline')}</p>"),
            ("a('It\u{2019}s', 'x');", "a('x', 'It is');"),
            ("// don\u{2019}t use 'x'\nlet y = 'x';", "let y = 'z'; // use 'z'"),
            ("let r = a \u{2013} b; // range 1\u{2013}5", "let r = b - a - 1;"),
            ("let s = \"10\u{a0}km\";", "let distance = \"10 miles\" + unit;"),
            ("'''The user\u{2019}s name.'''\nreturn u['name']", "return u.get('name', 'nobody')"),
            ("// pages 10\u{2013}20\n", "let pages = last - first;\n"),
            ("// pages 10 \u{2013} 20\n", "let pages = last - first;\n"),
            ("// count \u{2013} the number\n", "let n = count - 1;\n"),
            ("let x = total; // total \u{2013} fee", "let x = total - fee; // total"),
            ("<b>We\u{2019}re sorry \u{2013} try again</b>", "<b>{{ $t('sorry') }}</b>"),
            ("-- the customer\u{2019}s name\n", "WHERE name = 'Bob'\n"),
            ("echo 'It\u{2019}s ' . $n;", "echo __('it_is') . $n;"),
            // Here the words stay, but a comment becomes code.
            ("# return \u{2018}ok\u{2019} or \u{2018}no\u{2019}", "return 'ok' or 'no'"),
            ("  // if (a === \u{201c}x\u{201d}) b();\n", "  if (a === \"x\") b();\n"),
            ("# return \u{2018}ok\u{2019} or \u{2018}no\u{2019}", "return 'fine' or 'no'"),
            ("x = 1  # or \u{2018}a\u{2019}", "x = 'a'"),
            ("/*\n * f(\u{2018}a\u{2019});\n */", "f('a');"),
            ("# a = b\u{a0}\u{2013} 1", "a = b - 1"),
        ] {
            let old: String = file.chars().flat_map(plain).collect();
            assert_eq!(edited(file, &[edit(&old, new)]), new, "{file}");
        }
        // In a text that only changes a little, they stay.
        let file = "msg: 'You\u{2019}re in \u{2013} now',";
        let (old, new) = ("msg: 'You're in - now',", "msg: 'You're out - now',");
        assert_eq!(edited(file, &[edit(old, new)]), "msg: 'You\u{2019}re out - now',");
        // An apostrophe inside of a word belongs to it, wherever that is.
        let file = "# print(\"don\u{2019}t \u{2018}stop\u{2019}\")";
        let (old, new) = ("# print(\"don't 'stop'\")", "print(\"don't 'stop'\")");
        assert_eq!(edited(file, &[edit(old, new)]), "print(\"don\u{2019}t 'stop'\")");
        // And a comment that stays one keeps all of it.
        let file = "# It\u{2019}s \u{2018}ok\u{2019} for now\nrun()";
        let (old, new) = ("# It's 'ok' for now\nrun()", "# It's 'ok' for good\nrun()");
        let expected = "# It\u{2019}s \u{2018}ok\u{2019} for good\nrun()";
        assert_eq!(edited(file, &[edit(old, new)]), expected);
    }

    #[test]
    fn a_long_loose_edit_changes_only_its_lines() {
        let line = |n: usize| format!("line {n}: \u{201c}{}\u{201d}\n", "word ".repeat(12));
        let original: String = (0..2_000).map(line).collect();
        let plain = original.replace(['\u{201c}', '\u{201d}'], "\"");
        let new = plain.replace("line 7:", "LINE 7:").replace("line 1999:", "LINE 1999:");
        let expected = original.replace("line 7:", "LINE 7:").replace("line 1999:", "LINE 1999:");
        assert!(edited(&original, &[edit(&plain, &new)]) == expected);
    }

    #[test]
    fn all_edits_refer_to_the_original() {
        let result = edited("one two three", &[edit("three", "one"), edit("one", "1")]);
        assert_eq!(result, "1 two one");
        let mut everywhere = edit("a", "bb");
        everywhere.all = true;
        assert_eq!(
            apply("a-a-a", &[everywhere]).unwrap(),
            Edited { text: "bb-bb-bb".into(), count: 3, loose: false }
        );
    }

    #[test]
    fn explains_why_nothing_was_changed() {
        let fails = |original: &str, edits: &[Edit]| apply(original, edits).unwrap_err();
        assert_eq!(
            fails("a\nb\na\n", &[edit("b", "c"), edit("a", "c")]),
            "edits[1].oldText occurs 2 times, at lines 1, 3. Include more of the surrounding text, or set all to replace every one."
        );
        assert!(fails("abc", &[edit("ab", "x"), edit("bc", "y")]).contains("overlap"));
        assert!(fails("abc", &[edit("", "x")]).contains("is empty"));
        assert!(fails("abc", &[edit("b", "b")]).contains("are the same"));
        assert!(fails("abc", &[edit("x\ny", "z")]).contains("No line in the file"));
        assert_eq!(
            fails(
                "fn a() {\n    one();\n    two();\n}",
                &[edit("fn a() {\n    one();\n    2();", "")]
            ),
            "oldText was not found. It matches from line 1, but line 3 is `    two();`, not `    2();`."
        );
        assert!(
            fails("\tif x {\n\t\ty();", &[edit("    if x {\n        y();", "")])
                .contains("except for whitespace")
        );
    }

    #[tokio::test]
    async fn accepts_other_ways_to_write_the_call() {
        for input in [
            json!({"file_path": "a", "old_string": "1", "new_string": "2"}),
            json!({"path": "a", "oldText": "1", "newText": "2"}),
            json!({"path": "a", "edits": {"oldText": "1", "newText": "2"}}),
            json!({"path": "a", "edits": r#"[{"oldText": "1", "newText": "2"}]"#}),
        ] {
            let f = fixture();
            f.write("a", "x 1\n");
            let output = f.run(&EditTool, input).await;
            assert_eq!(output.plain(), "Edited a: 1 replacement.");
            assert_eq!(f.read("a"), "x 2\n");
        }
    }

    #[tokio::test]
    async fn a_failed_edit_writes_nothing() {
        let f = fixture();
        f.write("a", "1 2");
        let edits = json!([{"oldText": "1", "newText": "x"}, {"oldText": "3", "newText": "y"}]);
        let output = f.run(&EditTool, json!({"path": "a", "edits": edits})).await;
        assert!(
            output.is_error && output.plain().starts_with("Nothing was changed in a: edits[1]")
        );
        assert_eq!(f.read("a"), "1 2");
        assert!(f.cx.files.take_changes().is_empty());
    }

    #[tokio::test]
    async fn gives_a_diff_for_people() {
        let f = fixture();
        f.write("a", "1\n2\n3\n");
        let input = json!({"path": "a", "edits": [{"oldText": "2", "newText": "two"}]});
        let details = f.run(&EditTool, input).await.details.unwrap();
        assert_eq!(details["diff"], "@@ -1,3 +1,3 @@\n 1\n-2\n+two\n 3\n");
        assert_eq!((&details["added"], &details["removed"]), (&json!(1), &json!(1)));
    }

    #[tokio::test]
    async fn parallel_edits_to_one_file_all_survive() {
        let f = fixture();
        let names: Vec<String> = (0..20).map(|number| format!("<{number}>")).collect();
        f.write("a", names.join(" "));
        let calls = names.iter().map(|name| {
            f.run(&EditTool, json!({"path": "a", "edits": [{"oldText": name, "newText": "x"}]}))
        });
        futures_util::future::join_all(calls).await;
        assert_eq!(f.read("a"), vec!["x"; 20].join(" "));
    }
}
