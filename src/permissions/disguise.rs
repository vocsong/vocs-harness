//! Finds everything that a command line could run, for rules that forbid something or want to ask.
//!
//! [`super::harmless`] is strict, because it lets commands run unasked. This is the other way round:
//! it also looks behind `sudo`, into quotes and at what variables stand for, and in doubt a rule
//! applies. It is still a best effort. A script in a file shows nothing of what it runs.

use std::collections::BTreeMap;

use super::{
    rules::matches_line,
    shell::{Command, RESERVED, Script, Word, git_options, is_name},
};
use crate::paths;

/// How many values of a variable, and how many forms of a command, are looked at.
const MAX_FORMS: usize = 64;
/// More braces than this in one word are left alone.
const MAX_BRACES: usize = 16;
/// How deep commands inside of commands are looked at.
const MAX_DEPTH: usize = 8;
/// Stands for what a command inside of a word prints. Nobody gives a value to it.
const UNKNOWN: &str = "${__vh_unknown}";

/// Programs that start the command behind them, and how many words come before it.
const LAUNCHERS: &[(&str, usize)] = &[
    (
        "sudo doas env command exec xargs stdbuf nice nohup time builtin setsid ionice strace ltrace \
         watch busybox toybox winpty eval parallel caffeinate arch runuser start unbuffer npx bunx \
         powershell pwsh cmd sh bash zsh dash ksh",
        0,
    ),
    ("timeout flock chroot taskset", 1),
];

/// The same for programs that do so with one of their subcommands.
const RUNNERS: &[(&str, &str)] =
    &[("uv poetry pipenv pdm hatch", "run"), ("bundle npm pnpm yarn mise", "exec")];

/// Programs that surely open the files that they name.
const OPENERS: &str = "cat tac nl head tail less more bat rev wc cut paste join comm cmp diff column \
     fold expand od hexdump xxd strings base64 md5sum sha1sum sha256sum cksum stat ls du readlink \
     realpath cd sort uniq grep egrep fgrep rg jq sed awk find cp mv rm tee dd touch source .";

/// The values that a line gives to its variables. `None` is one that only the shell knows.
type Values = BTreeMap<String, Vec<Option<String>>>;

/// A command in a line, with everything that it could turn out to be.
#[derive(Debug, Clone)]
pub struct Suspect {
    pub command: Command,
    /// It is only a piece of the text, so it may be no command at all.
    pub is_guess: bool,
    /// The command with the values of its variables, and where in its words a command could start.
    forms: Vec<(Command, Vec<usize>)>,
}

/// The words of a command without its disguise: `/usr/bin/git.exe -C x push` is `git push`.
struct Plain<'a> {
    start: Vec<Word>,
    rest: &'a [Word],
}

/// All commands of a line in their order, and behind them what else the text could hide.
pub fn suspects(text: &str) -> Vec<Suspect> {
    let mut found = suspects_in(text);
    let mut todo = vec![(text.to_owned(), 0)];
    while let Some((text, depth)) = todo.pop() {
        let (folded, inner) = fold(&text);
        if folded != text || depth > 0 {
            let more = suspects_in(&folded);
            found.extend(more.into_iter().map(|suspect| Suspect { is_guess: true, ..suspect }));
        }
        if depth < MAX_DEPTH {
            todo.extend(inner.into_iter().map(|text| (text, depth + 1)));
        }
    }
    found
}

fn suspects_in(text: &str) -> Vec<Suspect> {
    let Script { commands, opaque } = Script::parse(text);
    let mut values = Values::new();
    commands.iter().for_each(|command| learn(command, &mut values));
    if opaque {
        // What looks like a value can be a part of something else.
        values.values_mut().for_each(|values| values.push(None));
    }
    values.insert("IFS".into(), vec![Some(" ".into())]);
    let mut found: Vec<Suspect> =
        commands.into_iter().map(|command| Suspect::new(command, false, &values)).collect();
    let guesses = pieces(text, &values);
    found.extend(guesses.into_iter().map(|command| Suspect::new(command, true, &values)));
    found
}

impl Suspect {
    fn new(command: Command, is_guess: bool, values: &Values) -> Self {
        let mut forms = vec![command.clone()];
        for (name, values) in values {
            let is_used = |word: &Word| word.variables.iter().any(|used| used == name);
            if [&command.words, &command.writes, &command.reads].into_iter().flatten().any(is_used)
            {
                let filled = forms.iter().flat_map(|form| {
                    values.iter().map(move |value| match value {
                        Some(value) => form.map(|word| fill_word(word, name, value)),
                        None => form.clone(),
                    })
                });
                forms = filled.take(MAX_FORMS).collect();
            }
        }
        let forms = forms.into_iter().map(|form| {
            let form = form.map(unfold_word);
            let starts = starts(&form.words);
            (form, starts)
        });
        Self { forms: forms.collect(), command, is_guess }
    }

    /// Whether a rule such as `git push:*` could be about this command.
    pub fn could_be(&self, rule: &str) -> bool {
        let plain_rule = plain_rule(rule);
        self.starts().any(|words| {
            could_be(rule, words.iter())
                || Plain::new(words).is_some_and(|plain| could_be(&plain_rule, plain.words()))
        })
    }

    /// The files that the command reads and changes, as far as its words tell.
    pub fn files(&self) -> (Vec<String>, Vec<String>) {
        let (mut reads, mut changes) = (Vec::new(), Vec::new());
        let texts = |words: &[Word]| words.iter().map(|word| word.text.clone()).collect::<Vec<_>>();
        for (form, _) in &self.forms {
            reads.extend(texts(&form.reads));
            changes.extend(texts(&form.writes));
        }
        for plain in self.starts().filter_map(Plain::new) {
            if !self.is_guess || is_in(OPENERS, &plain.start[0]) {
                plain.files(&mut reads, &mut changes);
            }
        }
        (reads, changes)
    }

    /// For every git that it could run, the folders that it goes to first because of `-C`.
    pub fn git_folders(&self) -> Vec<Vec<&Word>> {
        let gits = self.starts().filter_map(|words| {
            let name = plain_name(words.first()?);
            (name == "git" || name.starts_with("git-")).then(|| git_options(&words[1..]).0)
        });
        gits.collect()
    }

    /// The words from every place where a command could start.
    fn starts(&self) -> impl Iterator<Item = &[Word]> {
        self.forms
            .iter()
            .flat_map(|(form, starts)| starts.iter().map(|start| &form.words[*start..]))
    }
}

impl Command {
    /// The command with other words. One can become several, or none.
    fn map(&self, change: impl Fn(&Word) -> Vec<Word>) -> Self {
        let all = |words: &[Word]| words.iter().flat_map(&change).collect();
        Self {
            words: all(&self.words),
            reads: all(&self.reads),
            writes: all(&self.writes),
            ..self.clone()
        }
    }
}

impl<'a> Plain<'a> {
    fn new(words: &'a [Word]) -> Option<Self> {
        let (first, mut rest) = words.split_first()?;
        let name = plain_name(first);
        let as_word = |text: &str| Word { text: text.into(), ..first.clone() };
        if let Some(subcommand) = name.strip_prefix("git-") {
            return Some(Self { start: vec![Word::new("git"), as_word(subcommand)], rest });
        }
        let mut start = vec![as_word(&name)];
        if name == "git" {
            let (options, others) = rest.split_at(git_options(rest).1);
            rest = others;
            // An alias can be any subcommand.
            if options.iter().any(|word| word.contains("alias."))
                && let [_, others @ ..] = rest
            {
                start.push(Word { text: "$".into(), open: true, ..Word::default() });
                rest = others;
            }
        }
        Some(Self { start, rest })
    }

    fn words(&self) -> impl Iterator<Item = &Word> + Clone {
        self.start.iter().chain(self.rest)
    }

    fn files(&self, reads: &mut Vec<String>, changes: &mut Vec<String>) {
        let args = || self.words().skip(1).map(|word| &word.text);
        // `--file=x`, `if=x` and `HEAD:x` name files too.
        let values = args().filter_map(|arg| arg.split_once(['=', ':']));
        reads.extend(values.map(|(_, value)| value.to_owned()));
        reads.extend(args().cloned());
        // Many programs write to what follows these.
        let is_output = |arg: &str| is_in("-o -O --output --outfile", arg);
        let pairs = args().zip(args().skip(1));
        changes.extend(pairs.filter(|(arg, _)| is_output(arg)).map(|(_, file)| file.clone()));
        let has_flag = |start: &str| args().any(|arg| arg.starts_with(start));
        let operands = args().filter(|arg| !arg.starts_with('-')).cloned();
        match &*self.start[0] {
            "rm" | "rmdir" | "unlink" | "shred" | "mv" | "tee" | "touch" | "truncate" | "mkdir"
            | "chmod" | "chown" | "patch" => changes.extend(operands),
            "sed" | "perl" if has_flag("-i") || has_flag("--in-place") => changes.extend(operands),
            "cp" | "ln" | "install" | "rsync" => changes.extend(operands.last()),
            "dd" => {
                changes.extend(operands.filter_map(|arg| Some(arg.strip_prefix("of=")?.into())))
            }
            _ => {}
        }
    }
}

fn is_in(names: &str, name: &str) -> bool {
    names.split_ascii_whitespace().any(|known| known == name)
}

fn is_assignment(word: &str) -> bool {
    word.split_once('=').is_some_and(|(name, _)| is_name(name.strip_suffix('+').unwrap_or(name)))
}

/// The name of a program without its folder and its ending. Only on Linux, case matters.
fn plain_name(word: &str) -> String {
    let name = word.rsplit(['/', '\\']).next().filter(|name| !name.is_empty()).unwrap_or(word);
    let name = if cfg!(target_os = "linux") { name.to_owned() } else { name.to_lowercase() };
    let endings = [".exe", ".cmd", ".bat", ".com", ".ps1"];
    let plain = endings.iter().find_map(|ending| name.strip_suffix(ending));
    plain.filter(|plain| !plain.is_empty()).map(str::to_owned).unwrap_or(name)
}

/// A rule in the form that fits [`Plain`]. One for a path is about that path only.
fn plain_rule(rule: &str) -> String {
    let (name, rest) = rule.split_at(rule.find([' ', ':']).unwrap_or(rule.len()));
    if name.contains(['/', '\\']) { rule.to_owned() } else { plain_name(name) + rest }
}

/// Remembers the values that a command gives to variables, also in `for x in a b`.
fn learn(command: &Command, values: &mut Values) {
    let mut set = |name: &str, texts: Vec<String>| {
        let (name, adds) = name.strip_suffix('+').map_or((name, false), |name| (name, true));
        let mut found = values.get(name).cloned().unwrap_or_default();
        for text in texts {
            // It can come from other variables.
            let text = values.iter().fold(text, |text, (name, values)| match values.last() {
                Some(Some(value)) => fill(&text, name, value),
                _ => text,
            });
            let value = Some(text).filter(|text| !text.contains('$') && text.len() < 200);
            if adds && let Some(end) = &value {
                let known = found.clone().into_iter().flatten();
                found.extend(known.map(|start| Some(start + end)));
            }
            found.push(value);
        }
        found.truncate(MAX_FORMS);
        values.insert(name.to_owned(), found);
    };
    let mut words = &command.words[..];
    while let [first, rest @ ..] = words
        && RESERVED.contains(&&**first)
    {
        if let ("for" | "select", [name, _, list @ ..]) = (&**first, rest) {
            set(name, list.iter().flat_map(unfold_word).map(|word| word.text).collect());
        }
        words = rest;
    }
    let is_export =
        words.first().is_some_and(|word| is_in("export declare typeset local readonly", word));
    let assigned = words.iter().take_while(|word| is_export || is_assignment(word));
    for word in command.env.iter().chain(assigned) {
        if let Some((name, value)) = word.split_once('=').filter(|_| is_assignment(word)) {
            set(name, vec![value.to_owned()]);
        }
    }
}

/// Puts a value in the place of a variable, `$name` or `${name}`.
fn fill(text: &str, name: &str, value: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some((before, after)) = rest.split_once('$') {
        out.push_str(before);
        let tail = match after.strip_prefix('{') {
            Some(inner) => inner.strip_prefix(name).and_then(|tail| tail.strip_prefix('}')),
            None => after
                .strip_prefix(name)
                .filter(|tail| !tail.starts_with(|c: char| c.is_ascii_alphanumeric() || c == '_')),
        };
        out.push_str(if tail.is_some() { value } else { "$" });
        rest = tail.unwrap_or(after);
    }
    out + rest
}

fn fill_word(word: &Word, name: &str, value: &str) -> Vec<Word> {
    if !word.variables.iter().any(|used| used == name) {
        return vec![word.clone()];
    }
    let text = fill(&word.text, name, value);
    let variables: Vec<String> =
        word.variables.iter().filter(|used| *used != name).cloned().collect();
    let open = !variables.is_empty();
    let pattern = word.pattern || (word.splits && text.contains(['*', '?', '[']));
    let filled = Word { open, splits: word.splits && open, pattern, variables, ..word.clone() };
    let as_word = |text: &str| Word { text: text.into(), ..filled.clone() };
    // Without quotes, the shell splits the value.
    if word.splits { text.split_whitespace().map(as_word).collect() } else { vec![as_word(&text)] }
}

fn unfold_word(word: &Word) -> Vec<Word> {
    if !word.braces {
        return vec![word.clone()];
    }
    let texts = unfold(&word.text).into_iter().filter(|text| !text.is_empty());
    texts.map(|text| Word { text, braces: false, ..word.clone() }).collect()
}

/// What the shell makes of braces: `{a,b}c` is `ac bc`, and `{1..3}` is `1 2 3`.
fn unfold(text: &str) -> Vec<String> {
    let braces = text.match_indices('{').filter(|(at, _)| !text[..*at].ends_with('$'));
    if braces.clone().count() > MAX_BRACES {
        return vec![text.to_owned()];
    }
    for (start, _) in braces {
        let Some((parts, length)) = brace(&text[start..]) else { continue };
        let (before, tails) = (&text[..start], unfold(&text[start + length..]));
        let parts = parts.iter().flat_map(|part| unfold(part));
        let all = parts.flat_map(|part| {
            tails.iter().map(move |tail| format!("{before}{part}{tail}")).collect::<Vec<_>>()
        });
        return all.take(MAX_FORMS).collect();
    }
    vec![text.to_owned()]
}

/// The parts of `{…}` at the start of a text, and how long it is.
fn brace(text: &str) -> Option<(Vec<String>, usize)> {
    let (mut depth, mut start) = (0, 1);
    let mut parts = Vec::new();
    for (at, c) in text.char_indices() {
        match c {
            '{' => depth += 1,
            ',' if depth == 1 => {
                parts.push(text[start..at].to_owned());
                start = at + 1;
            }
            '}' if depth == 1 => {
                let last = &text[start..at];
                if parts.is_empty() {
                    parts = sequence(last)?;
                } else {
                    parts.push(last.to_owned());
                }
                return Some((parts, at + 1));
            }
            '}' => depth -= 1,
            _ => {}
        }
    }
    None
}

/// `a..e` or `1..5`, also with a step.
fn sequence(text: &str) -> Option<Vec<String>> {
    let mut ends = text.split("..");
    let (from, to) = (ends.next()?, ends.next()?);
    if let (Ok(from), Ok(to)) = (from.parse::<i64>(), to.parse::<i64>()) {
        let numbers = from.min(to)..=from.max(to);
        return Some(numbers.take(MAX_FORMS).map(|number| number.to_string()).collect());
    }
    let (from, to) = (from.parse::<char>().ok()?, to.parse::<char>().ok()?);
    Some((from.min(to)..=from.max(to)).take(MAX_FORMS).map(String::from).collect())
}

/// Puts something unknown in the place of `$(…)`, `<(…)` and `` `…` ``, so that the words around it
/// stay together, and returns what was in there. `$'…'` becomes a plain text in quotes.
fn fold(text: &str) -> (String, Vec<String>) {
    let (mut out, mut inner) = (String::with_capacity(text.len()), Vec::new());
    let mut rest = text;
    let mut in_quotes = false;
    while let Some(c) = rest.chars().next() {
        let after = &rest[c.len_utf8()..];
        let mut skip = 0;
        match (c, after.chars().next()) {
            ('\\', Some(next)) => skip = next.len_utf8(),
            ('\'', _) if !in_quotes => skip = after.find('\'').map_or(after.len(), |end| end + 1),
            ('"', _) => in_quotes = !in_quotes,
            ('$', Some('"')) if !in_quotes => {
                rest = after;
                continue;
            }
            ('$', Some('\'')) if !in_quotes => {
                let end = quoted_length(&after[1..]);
                let content = &after[1..=end];
                // An escape such as `\x70` can be any character.
                if content.contains('\\') {
                    out.push_str(UNKNOWN);
                } else {
                    out.push_str(&format!("'{content}'"));
                }
                rest = after.get(end + 2..).unwrap_or_default();
                continue;
            }
            ('$' | '<' | '>', Some('(')) if c == '$' || !in_quotes => {
                if let Some(end) = bracket_length(&after[1..]) {
                    inner.push(after[1..=end].to_owned());
                    out.push_str(UNKNOWN);
                    rest = &after[end + 2..];
                    continue;
                }
            }
            ('`', _) => {
                let mut end = after.char_indices().scan(false, |escaped, (at, c)| {
                    let ends = c == '`' && !*escaped;
                    *escaped = c == '\\' && !*escaped;
                    Some((at, ends))
                });
                if let Some((end, _)) = end.find(|(_, ends)| *ends) {
                    inner.push(after[..end].replace("\\`", "`"));
                    out.push_str(UNKNOWN);
                    rest = &after[end + 1..];
                    continue;
                }
            }
            _ => {}
        }
        out.push(c);
        out.push_str(&after[..skip]);
        rest = &after[skip..];
    }
    (out, inner)
}

/// How long the text in `$'…'` is, up to its end.
fn quoted_length(text: &str) -> usize {
    let mut escaped = false;
    let end = text.find(|c: char| {
        let ends = c == '\'' && !escaped;
        escaped = c == '\\' && !escaped;
        ends
    });
    end.unwrap_or(text.len())
}

/// How long the text in `(…)` is, up to its end. What is in quotes in there ends nothing.
fn bracket_length(text: &str) -> Option<usize> {
    // For every open bracket, whether there are open quotes in it.
    let mut open = vec![false];
    let mut chars = text.char_indices();
    while let Some((at, c)) = chars.next() {
        let in_quotes = open.last_mut()?;
        match c {
            '\\' => {
                chars.next();
            }
            '\'' if !*in_quotes => {
                chars.find(|(_, c)| *c == '\'')?;
            }
            '"' => *in_quotes = !*in_quotes,
            '$' if *in_quotes && text[at + 1..].starts_with('(') => {
                chars.next();
                open.push(false);
            }
            '(' if !*in_quotes => open.push(false),
            ')' if !*in_quotes => {
                open.pop();
                if open.is_empty() {
                    return Some(at);
                }
            }
            _ => {}
        }
    }
    None
}

/// Everything in a text that could be a command, also in quotes and in structures that the parser
/// does not know.
fn pieces(text: &str, values: &Values) -> Vec<Command> {
    let mut texts = vec![text.to_owned()];
    for (name, values) in values.iter().filter(|_| text.contains('$')) {
        let filled = texts.iter().flat_map(|text| {
            values.iter().map(move |value| match value {
                Some(value) => fill(text, name, value),
                None => text.clone(),
            })
        });
        texts = filled.take(8).collect();
    }
    let mut found: Vec<Command> = Vec::new();
    for text in &texts {
        // `{rm,-rf,x}` is a command as well.
        let has_braces = text.contains('{');
        let pieces = text.split(|c: char| {
            matches!(c, ';' | '&' | '|' | '\n' | '(' | ')' | '`' | '{' | '}' | '"' | '\'')
                || (c == ',' && has_braces)
        });
        for piece in pieces {
            let words: Vec<Word> = piece.split_whitespace().map(Word::new).collect();
            if !words.is_empty() && !found.iter().any(|command| command.words == words) {
                found.push(Command { words, ..Command::default() });
            }
        }
    }
    found
}

/// Where in these words a command could start: at the front, and behind everything that only starts
/// the next one.
fn starts(words: &[Word]) -> Vec<usize> {
    let mut is_start = vec![false; words.len()];
    let mut todo = vec![0];
    while let Some(at) = todo.pop() {
        let Some(word) = words.get(at).filter(|_| !is_start[at]) else { continue };
        is_start[at] = true;
        // A variable can be empty.
        if word.splits || is_assignment(word) || RESERVED.contains(&&**word) || &**word == "$" {
            todo.push(at + 1);
        }
        let name = plain_name(word);
        let next = words.get(at + 1).map_or("", |word| &**word);
        let launcher = LAUNCHERS.iter().find(|(names, _)| is_in(names, &name));
        let runs = RUNNERS.iter().any(|(names, with)| is_in(names, &name) && next == *with);
        if let Some((_, operands)) = launcher
            // `command -v` only says what the command would be.
            && !(name == "command" && next.starts_with('-') && next.contains(['v', 'V']))
        {
            behind(words, at + 1, *operands, &name, &mut todo);
        } else if runs {
            behind(words, at + 2, 0, &name, &mut todo);
        } else if is_in("find fd fdfind", &name) {
            let runs =
                |word: &str| is_in("-exec -execdir -ok -okdir -x -X --exec --exec-batch", word);
            todo.extend((at + 1..words.len()).filter(|at| runs(&words[at - 1])));
        }
    }
    (0..words.len()).filter(|at| is_start[*at]).collect()
}

/// Where a command could start behind the options of its launcher. Nobody knows here which options
/// take a value, so both ways count.
fn behind(words: &[Word], start: usize, operands: usize, launcher: &str, found: &mut Vec<usize>) {
    let mut seen = vec![[false; 2]; words.len()];
    let mut todo = vec![(start, operands)];
    while let Some((at, left)) = todo.pop() {
        let Some(word) = words.get(at).filter(|_| !seen[at][left]) else { continue };
        seen[at][left] = true;
        if word.starts_with('-') || (launcher == "cmd" && word.starts_with('/')) {
            todo.extend([(at + 1, left), (at + 2, left)]);
        } else if is_assignment(word) {
            todo.push((at + 1, left));
        } else if left > 0 {
            todo.push((at + 1, left - 1));
        } else {
            found.push(at);
        }
    }
}

/// A part of a text of which not everything is known.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Part {
    Text(char),
    One,
    Any,
}

/// Whether a rule could be about these words once the shell has put in what is not known yet.
fn could_be<'a>(rule: &str, words: impl Iterator<Item = &'a Word> + Clone) -> bool {
    if words.clone().all(|word| !word.open && !word.pattern) {
        let words: Vec<&str> = words.map(|word| &**word).collect();
        return matches_line(rule, &words.join(" "));
    }
    let line = parts(words);
    let as_parts = |text: &str| -> Vec<Part> {
        text.chars().map(|c| if c == '*' { Part::Any } else { Part::Text(c) }).collect()
    };
    let rules = match rule.strip_suffix(":*").or_else(|| rule.strip_suffix(" *")) {
        Some(start) => vec![as_parts(start), as_parts(&format!("{start} *"))],
        None => vec![as_parts(rule)],
    };
    // Something has to be there in plain text. Otherwise, a rule would be about every `$X`.
    rules.iter().any(|rule| shared(rule, &line).is_some_and(|count| count > 0))
}

fn parts<'a>(words: impl Iterator<Item = &'a Word>) -> Vec<Part> {
    let mut parts = Vec::new();
    for word in words {
        // Without quotes, a variable can also be nothing at all.
        if !parts.is_empty() && !(word.splits && word.starts_with('$')) {
            parts.push(Part::Text(' '));
        }
        let mut rest = &**word;
        while let Some(c) = rest.chars().next() {
            let after = &rest[c.len_utf8()..];
            let (part, length) = match c {
                '$' if word.open => (Part::Any, variable(after)),
                '*' if word.pattern => (Part::Any, 0),
                '?' if word.pattern => (Part::One, 0),
                '[' if word.pattern => match paths::brackets_length(rest) {
                    Some(length) => (Part::One, length - 1),
                    None => (Part::Text(c), 0),
                },
                c => (Part::Text(c), 0),
            };
            parts.push(part);
            rest = &after[length..];
        }
    }
    parts
}

/// How long the name of a variable is, behind the `$`.
fn variable(text: &str) -> usize {
    match text.chars().next() {
        Some('{') => text.find('}').map_or(text.len(), |end| end + 1),
        Some(c) if c.is_ascii_alphabetic() || c == '_' => {
            text.find(|c: char| !(c.is_ascii_alphanumeric() || c == '_')).unwrap_or(text.len())
        }
        Some(c) if c.is_ascii_digit() || "*@#?$!-".contains(c) => 1,
        _ => 0,
    }
}

/// If one text could fit both, how many characters they have in common. Spaces do not count.
fn shared(rule: &[Part], line: &[Part]) -> Option<usize> {
    // The best from every place in the rule on, for what is left of the line.
    let mut best = vec![None; rule.len() + 1];
    best[rule.len()] = Some(0);
    for at in (0..rule.len()).rev() {
        best[at] = best[at + 1].filter(|_| rule[at] == Part::Any);
    }
    for part in line.iter().rev() {
        let mut now = vec![None; rule.len() + 1];
        now[rule.len()] = best[rule.len()].filter(|_| *part == Part::Any);
        for at in (0..rule.len()).rev() {
            now[at] = match (rule[at], *part) {
                // It is either over here, or it takes the next part of the other one.
                (Part::Any, _) | (_, Part::Any) => now[at + 1].max(best[at]),
                (Part::Text(a), Part::Text(b)) if a == b => {
                    best[at + 1].map(|count| count + usize::from(a != ' '))
                }
                (Part::Text(a), Part::One) if a != '/' && a != ' ' => best[at + 1],
                _ => None,
            };
        }
        best = now;
    }
    best[0]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn could_be(rule: &str, text: &str) -> bool {
        suspects(text).iter().any(|suspect| suspect.could_be(rule))
    }

    #[test]
    fn looks_behind_every_disguise() {
        for (rule, texts) in [
            (
                "rm:*",
                &[
                    "rm x",
                    "ls && rm x",
                    "A=b rm x",
                    "\\rm x",
                    "r\"\"m x",
                    "/bin/rm x",
                    "echo $(rm x)",
                    "echo `rm x`",
                    "bash -c 'rm x'",
                    "bash -c \"cd a; rm x\"",
                    "if true; then rm x; fi",
                    "while true; do rm x; done",
                    "{rm,-rf,x}",
                    "rm$IFS-rf${IFS}x",
                    "X=rm; $X x",
                    "export X=rm; \"$X\" x",
                    "X='rm -rf'; $X x",
                    "X=r; X+=m; $X x",
                    "X=ls; X=rm; $X x",
                    "Y=rm; X=$Y; $X x",
                    "for c in ls rm; do $c x; done",
                    "bash -c \"$X x\"; X=rm",
                    "$SUDO rm x",
                    "sudo rm -rf x",
                    "sudo /bin/rm x",
                    "env A=1 rm x",
                    "nohup nice rm x",
                    "find . | xargs rm",
                    "timeout 5 xargs -0 rm",
                    "r? x",
                    "/bin/[r]m x",
                ][..],
            ),
            (
                "git push:*",
                &[
                    "git -C . push",
                    "git -C a -c b=c --no-pager push -f",
                    "echo $(ls); if true; then git push; fi; dd$IFS-x",
                    "git -c alias.p=push p",
                    "git-push",
                    "/usr/libexec/git-core/git-push origin",
                    "git {push,}",
                    "git p{u..u}sh",
                    "git p?sh",
                    "X=git; $X push",
                    "X=push; git $X",
                    "git $X",
                    "$GIT push",
                    "${GIT:-git} push",
                    "$HOME/bin/git push",
                    "sudo git push",
                    "sudo -u me git push",
                    "sudo -u me -E X=1 git push",
                    "nice -n 5 git push",
                    "env -i A=1 git push",
                    "timeout -k 5 5 git push",
                    "timeout 5 nohup git push",
                    "git -C $(pwd) push",
                    "git -C \"$(pwd)\" push -u origin HEAD",
                    "git --git-dir=$(git rev-parse --git-dir) push",
                    "git -C `pwd` push",
                    "git -C ${X:-$(pwd)} push",
                    "git $(echo push)",
                    "$(which git) push",
                    "X=$(git -C $(cd \"a (b\" && pwd) push); echo $X",
                    "echo \"$(git -C \"$(pwd)\" push)\"",
                    "cat <(git -C $(pwd) push)",
                    "git $'push'",
                    "git $\"push\"",
                    "git $'\\x70ush'",
                    "bash -c $'cd a; git push'",
                    "find . -exec git push ;",
                    "echo x | xargs -n 1 git push",
                    "npm exec -- git push",
                    "g() { git \"$@\"; }; g push",
                    "cmd /c git push",
                ],
            ),
            ("npm run deploy:*", &["npm run $X", "for s in a deploy; do npm run $s; done"]),
            ("*--force*", &["git push --force", "$GIT push --force"]),
            ("git * main", &["git push origin main", "git $X origin main"]),
            ("./x:*", &["./x a"]),
            ("git", &["git", "$A git"]),
        ] {
            for text in texts {
                assert!(could_be(rule, text), "{rule}: {text}");
            }
        }
        if !cfg!(target_os = "linux") {
            for text in ["GIT push", "git.EXE push", "'C:\\Program Files\\Git\\cmd\\git.exe' push"]
            {
                assert!(could_be("git push:*", text) && could_be("Git.exe push:*", text), "{text}");
            }
        }
    }

    #[test]
    fn leaves_other_commands_alone() {
        for (rule, texts) in [
            (
                "rm:*",
                &[
                    "ls && echo warm",
                    "$EDITOR a",
                    "\"$PYTHON\" -m x",
                    "command -v rm",
                    "grep rm a",
                    "docker run --rm x",
                    "npm run rm",
                    "ls *",
                    "* x",
                    "./rm-old.sh",
                    "X=ls; $X rm",
                ][..],
            ),
            (
                "git push:*",
                &[
                    "git log $X",
                    "git commit -m \"$X\"",
                    "git commit -m 'Run git push later'",
                    "echo \"$COUNT push events\"",
                    "git stash push",
                    "$X x",
                    "git pull",
                    "$(which git) status",
                    "git log $(git describe)..HEAD",
                    "git -C $(pwd) pull",
                    "git commit -m \"$(cat <<'EOF'\nStop the push: it's (too) early\nEOF\n)\"",
                    "echo $(date) push",
                ],
            ),
            ("git", &["git status", "git $X x"]),
            ("./x:*", &["x a", "../x a"]),
        ] {
            for text in texts {
                assert!(!could_be(rule, text), "{rule}: {text}");
            }
        }
    }

    #[test]
    fn names_the_files_that_a_command_opens() {
        let files = |text: &str| {
            let (mut reads, mut changes) = (Vec::new(), Vec::new());
            for suspect in suspects(text) {
                let (more_reads, more_changes) = suspect.files();
                reads.extend(more_reads);
                changes.extend(more_changes);
            }
            changes.sort();
            changes.dedup();
            (reads, changes)
        };
        for text in [
            "sudo cat .env",
            "docker run --env-file=.env x",
            "git show HEAD:.env",
            "wc <.env",
            "cat {.env,x}",
            "X=.env; cat \"$X\"",
            "for f in x .env; do cat <$f; done",
            "bash -c 'cat .env'",
        ] {
            assert!(files(text).0.contains(&".env".into()), "{text}");
        }
        assert!(!files("git commit -m 'read .env first'").0.contains(&".env".into()));
        for (text, changes) in [
            ("rm -rf a b", &["a", "b"][..]),
            ("cp a b/", &["b/"]),
            ("sed -i s/x/y/ a", &["a", "s/x/y/"]),
            ("dd if=a of=b", &["b"]),
            ("echo x | tee a", &["a"]),
            ("cat a > b", &["b"]),
            ("F=b; echo x > $F", &["b"]),
            ("cat a", &[]),
        ] {
            assert_eq!(files(text).1, changes, "{text}");
        }
    }

    #[test]
    fn finds_where_git_goes() {
        let folders = |text: &str| -> Vec<Vec<String>> {
            let found = suspects(text);
            let gits =
                found.iter().filter(|suspect| !suspect.is_guess).flat_map(Suspect::git_folders);
            gits.map(|words| words.iter().map(|word| word.text.clone()).collect()).collect()
        };
        assert_eq!(folders("timeout 5 git -C a -C b status"), [["a", "b"]]);
        assert_eq!(folders("git status"), [Vec::<String>::new()]);
        assert!(folders("ls git").is_empty());
    }

    #[test]
    fn folds_what_only_the_shell_knows() {
        let plain = |text: &str| {
            let (folded, inner) = fold(text);
            (folded.replace(UNKNOWN, "?"), inner)
        };
        for (text, folded, inner) in [
            ("a $(b \"$(c ')')\" (d)) e", "a ? e", &["b \"$(c ')')\" (d)"][..]),
            ("a \"x $(b) y\" '$(c)' \\$(d)", "a \"x ? y\" '$(c)' \\$(d)", &["b"]),
            ("a `b \\`c\\`` \"`d`\" <(e) >(f)", "a ? \"?\" ? ?", &["b `c`", "d", "e", "f"]),
            ("a $'b' $'c\\'d' $\"e\" \"$'f'\"", "a 'b' ? \"e\" \"$'f'\"", &[]),
            ("a $(b", "a $(b", &[]),
            ("a `b", "a `b", &[]),
            ("a $'b", "a 'b'", &[]),
            ("$", "$", &[]),
        ] {
            let inner: Vec<String> = inner.iter().map(|text| text.to_string()).collect();
            assert_eq!(plain(text), (folded.to_owned(), inner), "{text}");
        }
    }

    #[test]
    fn unfolds_braces() {
        for (text, parts) in [
            ("a{b,c}d", &["abd", "acd"][..]),
            ("{a,{b,c}d}", &["a", "bd", "cd"]),
            ("{a,b}{1..2}", &["a1", "a2", "b1", "b2"]),
            ("{c..a}", &["a", "b", "c"]),
            ("{push,}", &["push", ""]),
            ("@{u}", &["@{u}"]),
            ("${a,b}", &["${a,b}"]),
            ("{a{b,c}", &["{ab", "{ac"]),
        ] {
            assert_eq!(unfold(text), parts, "{text}");
        }
        // Tricks do not take long, and do no harm.
        assert!(unfold(&"{a,b}".repeat(16)).len() <= MAX_FORMS);
        assert_eq!(unfold(&"{a,b}".repeat(5000)).len(), 1);
        assert!(could_be("rm:*", &format!("sudo {} rm x", "-a b ".repeat(500))));
        assert!(!could_be("rm:*", &format!("X=a; {}$X", "X=$X$X$X; ".repeat(500))));
    }
}
