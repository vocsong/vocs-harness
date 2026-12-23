//! Looks into a shell command line just far enough to decide whether it may run unasked.
//!
//! The parser understands flat lists and pipelines of simple commands. Everything else, such as
//! substitutions, here-documents, subshells and control structures, makes the line *opaque*. An
//! opaque line is never allowed by a pattern or taken for harmless: when in doubt, ask.

use std::{collections::BTreeSet, ops::Deref};

use super::harmless;

/// A parsed command line.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Script {
    pub commands: Vec<Command>,
    /// The line has parts that this parser does not look into.
    pub opaque: bool,
}

/// One simple command: a program with its arguments.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Command {
    /// Leading `NAME=value` assignments.
    pub env: Vec<Word>,
    pub words: Vec<Word>,
    /// Files that a redirection writes to.
    pub writes: Vec<Word>,
    /// Files that a redirection reads from.
    pub reads: Vec<Word>,
    pub link: Link,
    /// It is part of a pipeline, so it runs in a shell of its own.
    pub piped: bool,
    /// It uses a variable that this line sets, so its words can be anything.
    pub rigged: bool,
    /// The variables that it uses, also behind `<<<`.
    pub variables: Vec<String>,
}

/// How a command follows on the one before it.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub enum Link {
    /// In any case: after `;`, `&` or a line break.
    #[default]
    Then,
    /// After `&&`, if the one before worked.
    And,
    /// After `||`, if the one before failed.
    Or,
    /// After `|`.
    Pipe,
}

/// A word without its quotes, and what the shell does with it before the program gets it.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Word {
    pub text: String,
    /// The variables in it.
    pub variables: Vec<String>,
    /// Its text is only known once the shell runs.
    pub open: bool,
    /// It has a variable that is not in quotes, so it stands for any number of words.
    pub splits: bool,
    /// `{a,b}` stands for several words.
    pub braces: bool,
    /// A pattern such as `*` stands for the files that match.
    pub pattern: bool,
}

impl Word {
    /// A word from a text that nobody has looked into.
    pub fn new(text: &str) -> Self {
        Self { text: text.into(), ..Self::default() }
    }

    /// Whether the program gets exactly this text.
    pub fn is_fixed(&self) -> bool {
        !(self.open || self.braces || self.pattern)
    }
}

impl Deref for Word {
    type Target = str;

    fn deref(&self) -> &str {
        &self.text
    }
}

impl PartialEq<&str> for Word {
    fn eq(&self, other: &&str) -> bool {
        self.text == *other
    }
}

/// Where a command leaves the shell.
#[derive(Debug, Clone, PartialEq)]
pub enum Move {
    Stays,
    To(String),
    Unknown,
}

/// Words that start a compound command. Their effect depends on what follows.
pub const RESERVED: &[&str] = &[
    "if", "then", "else", "elif", "fi", "for", "while", "until", "do", "done", "case", "esac",
    "select", "function", "coproc", "{", "}", "!", "[[", "]]", "in",
];

/// Variables that cannot change which program runs or what it does to the system.
const SAFE_ENV: &[&str] = &[
    "NODE_ENV",
    "RUST_LOG",
    "RUST_BACKTRACE",
    "CARGO_TERM_COLOR",
    "CI",
    "DEBUG",
    "FORCE_COLOR",
    "NO_COLOR",
    "CLICOLOR",
    "LANG",
    "LC_ALL",
    "TZ",
    "PYTHONUNBUFFERED",
    "PYTHONDONTWRITEBYTECODE",
    "TERM",
    "COLUMNS",
];

/// These would be harmful with other values.
const SAFE_VALUES: &[&str] =
    &["PAGER=cat", "GIT_PAGER=cat", "GIT_PAGER=", "GIT_OPTIONAL_LOCKS=0", "GIT_TERMINAL_PROMPT=0"];

impl Script {
    /// A command line that must be treated as unknown, for example in another shell's syntax.
    pub fn unknown(text: &str) -> Self {
        let words = text.split_whitespace().map(Word::new).collect();
        Self { commands: vec![Command { words, ..Default::default() }], opaque: true }
    }

    pub fn parse(text: &str) -> Self {
        Parser::new(text).run()
    }
}

impl Command {
    /// The command as one line, with single spaces and without quotes.
    pub fn line(&self) -> String {
        self.words.iter().map(|word| &**word).collect::<Vec<_>>().join(" ")
    }

    /// Whether the assignments before the command are known to be harmless.
    pub fn env_is_safe(&self) -> bool {
        self.env.iter().all(|assignment| {
            let (name, value) = assignment.split_once('=').unwrap_or((&**assignment, ""));
            // Programs open a time zone or a language that looks like a path.
            let is_path = value.starts_with(['/', ':', '~'])
                || value.contains('\\')
                || value.contains("..")
                || value.contains("//");
            SAFE_VALUES.contains(&&**assignment)
                || (SAFE_ENV.contains(&name) && !assignment.open && !is_path)
        })
    }

    /// The command inside harmless wrappers, as in `timeout 60 npm test`. Something like `./timeout`
    /// is none: whatever its name, it could be anything.
    pub fn unwrapped(&self) -> Self {
        let mut command = self.clone();
        loop {
            let word = |at: usize| {
                command.words.get(at).filter(|word| word.is_fixed()).map_or("", |word| &**word)
            };
            // Only the plain forms: other options could take values that hide the command.
            let skip = match word(0) {
                "time" if word(1) == "-p" => 2,
                "time" | "nohup" => 1,
                "timeout" if word(1).starts_with(|c: char| c.is_ascii_digit()) => 2,
                "nice" if !word(1).starts_with('-') => 1,
                _ => return command,
            };
            if command.words.len() <= skip {
                return command;
            }
            command.words.drain(..skip);
        }
    }

    /// Whether the next command runs in another folder.
    pub fn moves(&self) -> Move {
        let mut words = &self.words[..];
        // Other wrappers start a program of its own, and that cannot move the shell.
        while let [first, rest @ ..] = words
            && matches!(&**first, "time" | "builtin" | "command")
        {
            let options = rest.iter().take_while(|word| word.starts_with('-')).count();
            if rest[..options].iter().any(|word| word.contains(['v', 'V'])) {
                // It only says what the command would be.
                return Move::Stays;
            }
            words = &rest[options..];
        }
        let Some((program, args)) = words.split_first() else { return Move::Stays };
        match &**program {
            _ if !program.is_fixed() => Move::Unknown,
            "cd" => {
                let is_flag = |word: &&Word| matches!(&***word, "-L" | "-P" | "-e" | "--");
                let targets: Vec<&Word> = args.iter().skip_while(is_flag).collect();
                match targets[..] {
                    [] if self.env.is_empty() => Move::To("~".into()),
                    [target] if target.is_fixed() && &**target != "-" => {
                        Move::To(target.text.clone())
                    }
                    _ => Move::Unknown,
                }
            }
            // The last three run commands that are not visible here.
            "pushd" | "popd" | "eval" | "source" | "." => Move::Unknown,
            _ => Move::Stays,
        }
    }
}

/// The folders that git goes to first, one after the other, because of `-C`, and where its
/// subcommand is among the arguments.
pub fn git_options(args: &[Word]) -> (Vec<&Word>, usize) {
    let mut folders = Vec::new();
    let mut at = 0;
    while let Some(option) = args.get(at).filter(|word| word.starts_with('-')) {
        let takes_value = matches!(
            &**option,
            "-C" | "-c"
                | "--git-dir"
                | "--work-tree"
                | "--namespace"
                | "--config-env"
                | "--attr-source"
        );
        if &**option == "-C" {
            folders.extend(args.get(at + 1));
        }
        at += if takes_value { 2 } else { 1 };
    }
    (folders, at.min(args.len()))
}

/// Programs that can do anything, so that allowing them once must not allow them forever.
const NEVER_BY_PREFIX: &[&str] = &[
    "rm",
    "rmdir",
    "sudo",
    "su",
    "doas",
    "chmod",
    "chown",
    "dd",
    "mkfs",
    "curl",
    "wget",
    "ssh",
    "scp",
    "rsync",
    "eval",
    "exec",
    "source",
    ".",
    "bash",
    "sh",
    "zsh",
    "fish",
    "python",
    "python3",
    "node",
    "perl",
    "ruby",
    "php",
    "powershell",
    "pwsh",
    "cmd",
    "env",
    "xargs",
    "find",
    "kill",
    "pkill",
    "killall",
    "taskkill",
    "awk",
    "sed",
    "tee",
    "command",
    "timeout",
    "nohup",
];

/// Programs whose first argument decides what they do.
const HAS_SUBCOMMANDS: &[&str] = &[
    "git",
    "npm",
    "pnpm",
    "yarn",
    "bun",
    "deno",
    "npx",
    "cargo",
    "go",
    "docker",
    "docker-compose",
    "podman",
    "kubectl",
    "helm",
    "gh",
    "pip",
    "pip3",
    "uv",
    "poetry",
    "make",
    "just",
    "dotnet",
    "terraform",
    "aws",
    "gcloud",
    "az",
    "brew",
    "apt",
    "apt-get",
    "systemctl",
    "rustup",
    "mvn",
    "gradle",
    "composer",
    "bundle",
    "rails",
    "mix",
    "wrangler",
    "vercel",
    "nx",
    "turbo",
];

/// What a rule can say to allow this command and similar ones, for the "always allow" choice.
/// `None` if such a rule would not work, or would allow much more than this command.
pub fn suggest_rule(command: &Command) -> Option<String> {
    if !command.env_is_safe() {
        return None;
    }
    let command = command.unwrapped();
    let program = command.words.first()?.rsplit(['/', '\\']).next().unwrap_or_default();
    // In a rule, `*` stands for any text.
    let exactly = Some(command.line()).filter(|line| !line.contains('*'));
    // If some of its forms are harmless, this one is not like them.
    if NEVER_BY_PREFIX.contains(&program) || harmless::knows(&command) {
        return exactly;
    }
    if !HAS_SUBCOMMANDS.contains(&program) {
        return Some(format!("{}:*", &*command.words[0]));
    }
    let depth = match command.words.get(1).map(|word| &**word) {
        None => return exactly,
        Some(flag) if flag.starts_with('-') => return exactly,
        Some("run" | "exec" | "compose" | "x") => 3,
        Some(_) => 2,
    };
    if command.words.len() < depth {
        return exactly;
    }
    let start: Vec<&str> = command.words[..depth].iter().map(|word| &**word).collect();
    Some(format!("{}:*", start.join(" ")))
}

struct Parser<'a> {
    chars: std::iter::Peekable<std::str::Chars<'a>>,
    script: Script,
    command: Command,
    word: Word,
    /// Distinguishes an empty quoted word from no word.
    has_word: bool,
    /// The current word had quotes, so it is not an operator.
    quoted: bool,
    /// The current word starts like `NAME=`, without quotes up to there.
    assigns: bool,
    /// How many braces of the current word are open.
    depth: usize,
    /// How the next command follows on this one.
    link: Link,
    redirect: Option<Redirect>,
}

#[derive(Clone, Copy, PartialEq)]
enum Redirect {
    Read,
    Write,
    /// `>&2` copies a descriptor, but `>&file` writes a file.
    WriteOrCopy,
    /// `<<<` and `<&3`: the word is not a file.
    Ignore,
}

impl<'a> Parser<'a> {
    fn new(text: &'a str) -> Self {
        Self {
            chars: text.chars().peekable(),
            script: Script::default(),
            command: Command::default(),
            word: Word::default(),
            has_word: false,
            quoted: false,
            assigns: false,
            depth: 0,
            link: Link::Then,
            redirect: None,
        }
    }

    fn run(mut self) -> Script {
        while let Some(c) = self.chars.next() {
            match c {
                '\'' => self.single_quotes(),
                '"' => self.double_quotes(),
                '\\' => match self.chars.next() {
                    Some('\n') | None => {}
                    Some(escaped) => {
                        self.quoted = true;
                        self.push(escaped);
                    }
                },
                // For the shell, a carriage return is part of the word, which people do not see.
                '`' | '\r' => self.script.opaque = true,
                '$' => {
                    if matches!(self.chars.peek(), Some('\'' | '"')) {
                        self.script.opaque = true;
                    }
                    if self.dollar() {
                        self.word.splits = true;
                    }
                    self.push('$');
                }
                '#' if !self.has_word => while self.chars.next_if(|c| *c != '\n').is_some() {},
                ' ' | '\t' => self.end_word(),
                '\n' | ';' => self.end_command(Link::Then),
                '|' => {
                    let is_or = self.chars.next_if_eq(&'|').is_some();
                    if !is_or {
                        self.chars.next_if_eq(&'&');
                    }
                    self.end_command(if is_or { Link::Or } else { Link::Pipe });
                }
                '&' => {
                    if self.chars.next_if_eq(&'>').is_some() {
                        self.end_word();
                        self.chars.next_if_eq(&'>');
                        self.redirect = Some(Redirect::Write);
                    } else {
                        let is_and = self.chars.next_if_eq(&'&').is_some();
                        self.end_command(if is_and { Link::And } else { Link::Then });
                    }
                }
                '<' => self.less_than(),
                '>' => self.greater_than(),
                '(' | ')' => {
                    self.script.opaque = true;
                    self.end_command(Link::Then);
                }
                c => {
                    self.check_expansion(c);
                    self.push(c);
                }
            }
        }
        self.end_command(Link::Then);
        self.mark_rigged();
        self.script
    }

    /// Notices words with variables that the line itself sets. `$_` is the last word of the command
    /// before, `cd` sets `$PWD`, and in some variables bash has the line itself.
    fn mark_rigged(&mut self) {
        let commands = &mut self.script.commands;
        let moves = commands.iter().any(|command| {
            command.words.iter().any(|word| matches!(&**word, "cd" | "pushd" | "popd"))
        });
        let assigned = commands.iter().flat_map(|command| &command.env);
        let names: BTreeSet<String> = assigned
            .filter_map(|word| word.split_once('='))
            .map(|(name, _)| name.trim_end_matches('+').to_owned())
            .chain(["_", "BASH_COMMAND", "BASH_EXECUTION_STRING"].map(str::to_owned))
            .chain(["PWD", "OLDPWD"].into_iter().filter(|_| moves).map(str::to_owned))
            .collect();
        for command in commands {
            let mut words = [&command.env, &command.words, &command.writes, &command.reads]
                .into_iter()
                .flatten();
            command.rigged =
                words.any(|word| word.variables.iter().any(|name| names.contains(name)));
        }
    }

    /// Notices characters that let the shell put other words in the place of this one.
    fn check_expansion(&mut self, c: char) {
        let word = &mut self.word;
        match c {
            '=' if !self.quoted && is_name(word.strip_suffix('+').unwrap_or(word)) => {
                self.assigns = true;
            }
            '{' => self.depth += 1,
            '}' => self.depth = self.depth.saturating_sub(1),
            ',' if self.depth > 0 => word.braces = true,
            '.' if self.depth > 0 && word.ends_with('.') => word.braces = true,
            '*' | '?' | '[' => word.pattern = true,
            // `~+` and `~name` are other folders than `~`.
            '~' if word.is_empty() => {
                let next = self.chars.peek();
                word.open |=
                    next.is_some_and(|c| !matches!(c, '/' | ' ' | '\t' | '\n' | ';' | '&' | '|'));
            }
            _ => {}
        }
    }

    fn push(&mut self, c: char) {
        self.word.text.push(c);
        self.has_word = true;
    }

    /// Looks at what comes after a `$` and says whether that is a variable.
    ///
    /// `$(…)` and `$[…]` can run a command, and so can everything in `${…}` but a plain name:
    /// `${x@P}`, `${x[…]}`.
    fn dollar(&mut self) -> bool {
        let mut rest = self.chars.clone();
        let is_letter = |c: &char| c.is_ascii_alphanumeric() || *c == '_';
        let name: String = match rest.next() {
            Some('(' | '[') => {
                self.script.opaque = true;
                return true;
            }
            Some('{') => {
                let name: String = rest.take_while(|c| *c != '}').collect();
                if name.is_empty() || !name.chars().all(|c| is_letter(&c)) {
                    self.script.opaque = true;
                }
                name
            }
            Some(c) if c.is_ascii_digit() || "*@#?$!-".contains(c) => c.into(),
            Some(c) if is_letter(&c) => self.chars.clone().take_while(is_letter).collect(),
            // On its own it is a character like others.
            _ => return false,
        };
        self.word.variables.push(name);
        self.word.open = true;
        true
    }

    fn single_quotes(&mut self) {
        self.has_word = true;
        self.quoted = true;
        loop {
            match self.chars.next() {
                Some('\'') => return,
                Some(c) => self.word.text.push(c),
                None => {
                    self.script.opaque = true;
                    return;
                }
            }
        }
    }

    fn double_quotes(&mut self) {
        self.has_word = true;
        self.quoted = true;
        loop {
            match self.chars.next() {
                Some('"') => return,
                Some('\\') => match self.chars.next() {
                    Some(c @ ('"' | '\\' | '$' | '`')) => self.word.text.push(c),
                    Some('\n') => {}
                    Some(c) => self.word.text.extend(['\\', c]),
                    None => {
                        self.script.opaque = true;
                        return;
                    }
                },
                Some('`') => self.script.opaque = true,
                Some('$') => {
                    self.dollar();
                    self.word.text.push('$');
                }
                Some(c) => self.word.text.push(c),
                None => {
                    self.script.opaque = true;
                    return;
                }
            }
        }
    }

    fn less_than(&mut self) {
        self.take_descriptor();
        self.end_word();
        match self.chars.peek() {
            Some('(') => self.script.opaque = true,
            Some('<') => {
                self.chars.next();
                if self.chars.next_if_eq(&'<').is_some() {
                    self.redirect = Some(Redirect::Ignore);
                } else {
                    // The body of a here-document would be read as commands.
                    self.script.opaque = true;
                }
            }
            Some('&') => {
                self.chars.next();
                self.redirect = Some(Redirect::Ignore);
            }
            Some('>') => {
                self.chars.next();
                self.redirect = Some(Redirect::Write);
            }
            _ => self.redirect = Some(Redirect::Read),
        }
    }

    fn greater_than(&mut self) {
        self.take_descriptor();
        self.end_word();
        match self.chars.peek() {
            Some('(') => self.script.opaque = true,
            Some('&') => {
                self.chars.next();
                self.redirect = Some(Redirect::WriteOrCopy);
            }
            _ => {
                self.chars.next_if(|c| matches!(c, '>' | '|'));
                self.redirect = Some(Redirect::Write);
            }
        }
    }

    /// Drops the `2` of `2>file`. With `{NAME}>file`, bash puts a number into the variable, which can
    /// be `PATH`.
    fn take_descriptor(&mut self) {
        if self.quoted || self.word.is_empty() {
            return;
        }
        if self.word.starts_with('{') && self.word.ends_with('}') {
            self.script.opaque = true;
        }
        if self.word.chars().all(|c| c.is_ascii_digit()) {
            self.word = Word::default();
            self.has_word = false;
        }
    }

    fn end_word(&mut self) {
        if !self.has_word {
            return;
        }
        let mut word = std::mem::take(&mut self.word);
        let quoted = std::mem::take(&mut self.quoted);
        let assigns = std::mem::take(&mut self.assigns);
        self.has_word = false;
        self.depth = 0;
        self.command.variables.extend(word.variables.iter().cloned());
        if let Some(redirect) = self.redirect.take() {
            // The file behind `>` can come from braces and patterns as well.
            word.open |= word.braces || word.pattern;
            // In bash, these are connections to other computers.
            if word.starts_with("/dev/tcp/") || word.starts_with("/dev/udp/") {
                self.script.opaque = true;
            }
            let digits = word.strip_suffix('-').unwrap_or(&word);
            let copies =
                redirect == Redirect::WriteOrCopy && digits.chars().all(|c| c.is_ascii_digit());
            let is_device =
                matches!(&*word, "/dev/null" | "/dev/stdout" | "/dev/stderr" | "NUL" | "nul");
            match redirect {
                Redirect::Ignore => {}
                Redirect::Read => self.command.reads.push(word),
                _ if copies || is_device => {}
                _ => self.command.writes.push(word),
            }
            return;
        }
        if self.command.words.is_empty() {
            if assigns {
                // The shell looks for no files here.
                word.pattern = false;
                self.command.env.push(word);
                return;
            }
            if !quoted && RESERVED.contains(&&*word) {
                self.script.opaque = true;
            }
            // `[` is a program.
            word.pattern &= &*word != "[";
        }
        self.command.words.push(word);
    }

    fn end_command(&mut self, next: Link) {
        self.end_word();
        if self.redirect.take().is_some() {
            self.script.opaque = true;
        }
        let mut command = std::mem::take(&mut self.command);
        // A line break after `&&` changes nothing.
        if command != Command::default() {
            command.link = std::mem::replace(&mut self.link, next);
            command.piped = command.link == Link::Pipe || next == Link::Pipe;
            self.script.commands.push(command);
        }
    }
}

/// Whether a variable can have this name.
pub fn is_name(text: &str) -> bool {
    !text.is_empty()
        && !text.starts_with(|c: char| c.is_ascii_digit())
        && text.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lines(text: &str) -> Vec<String> {
        Script::parse(text).commands.iter().map(Command::line).collect()
    }

    /// The words of the first command for which something is true.
    fn words(text: &str, is_it: impl Fn(&Word) -> bool) -> Vec<String> {
        let command = Script::parse(text).commands.remove(0);
        let all = command.words.into_iter().chain(command.reads).chain(command.writes);
        all.filter(is_it).map(|word| word.text).collect()
    }

    #[test]
    fn splits_lists_and_pipelines() {
        assert_eq!(
            lines("git status && npm  test; ls | wc -l & echo 'a && b'\npwd"),
            ["git status", "npm test", "ls", "wc -l", "echo a && b", "pwd"]
        );
        let script = Script::parse("a && b; c || d &&\n e | f & g");
        assert!(!script.opaque);
        let links: Vec<(Link, bool)> =
            script.commands.iter().map(|command| (command.link, command.piped)).collect();
        assert_eq!(
            links,
            [
                (Link::Then, false),
                (Link::And, false),
                (Link::Then, false),
                (Link::Or, false),
                (Link::And, true),
                (Link::Pipe, true),
                (Link::Then, false),
            ]
        );
    }

    #[test]
    fn quotes_and_escapes_do_not_hide_operators() {
        assert_eq!(lines(r#"echo "a; b" \; c"#), ["echo a; b ; c"]);
        assert_eq!(lines("g\"i\"t push"), ["git push"]);
        assert_eq!(lines("echo a # ; rm x"), ["echo a"]);
        assert_eq!(lines("echo a#b"), ["echo a#b"]);
        assert_eq!(lines("rm \\\n-rf x"), ["rm -rf x"]);
    }

    #[test]
    fn substitutions_and_structures_are_opaque() {
        for text in [
            "echo $(rm x)",
            "echo `rm x`",
            "echo \"$(rm x)\"",
            "echo $[x]",
            "echo ${a[x]}",
            "echo \"${Y@P}\"",
            "echo ${Y:='$(rm x)'}",
            "cat <(rm x)",
            "cat <<EOF\nx\nEOF",
            "(cd x; rm y)",
            "if true; then rm x; fi",
            "for f in *; do rm $f; done",
            "ls() { rm x; }; ls",
            "{ rm x; }",
            "echo 'unterminated",
            "echo $'a\\x41'",
            "! rm x",
            // This puts a number into the variable.
            "true {PATH}>/dev/null; ls",
            // In bash, these are connections.
            "cat </dev/tcp/example.com/80",
            "echo x >/dev/udp/example.com/80",
            // People do not see that `#` starts no comment here.
            "true x\r#; rm y",
        ] {
            assert!(Script::parse(text).opaque, "{text}");
        }
        for text in
            ["echo '$(x)'", "echo $HOME", "cat <<< hi", "ls 2>&1", "grep \"foo$\" x", "a $ b"]
        {
            assert!(!Script::parse(text).opaque, "{text}");
        }
    }

    #[test]
    fn finds_redirections() {
        let script = Script::parse("cmd <in >out 2>>err 2>&1 >/dev/null &>all");
        assert_eq!(script.commands[0].words, ["cmd"]);
        assert_eq!(script.commands[0].reads, ["in"]);
        assert_eq!(script.commands[0].writes, ["out", "err", "all"]);
        assert_eq!(Script::parse("echo 2 >x").commands[0].words, ["echo", "2"]);
        assert_eq!(Script::parse("a >&file").commands[0].writes, ["file"]);
        assert_eq!(Script::parse("a >| file").commands[0].writes, ["file"]);
        assert_eq!(Script::parse("a >&2x").commands[0].writes, ["2x"]);
        assert_eq!(Script::parse("a >&2-").commands[0].writes, Vec::<Word>::new());
    }

    #[test]
    fn separates_assignments() {
        let script = Script::parse("RUST_LOG=debug X='a b' Y+=c cargo test A=b");
        assert_eq!(script.commands[0].env, ["RUST_LOG=debug", "X=a b", "Y+=c"]);
        assert_eq!(script.commands[0].line(), "cargo test A=b");
        assert_eq!(Script::parse("'A=b' c").commands[0].words, ["A=b", "c"]);
        let is_safe = |text: &str| Script::parse(text).commands[0].env_is_safe();
        for text in ["RUST_LOG=debug x", "CI=1", "TZ=Europe/Berlin date", "GIT_PAGER=cat git log"] {
            assert!(is_safe(text), "{text}");
        }
        for text in [
            "LD_PRELOAD=x ls",
            "PATH=. ls",
            "TZ=/etc/passwd date",
            "TZ=:/etc/passwd date",
            "LANG=../x ls",
            "CI=//server/x ls",
            "CI=$X ls",
            "GIT_PAGER=evil git log",
        ] {
            assert!(!is_safe(text), "{text}");
        }
    }

    #[test]
    fn knows_what_the_shell_makes_of_words() {
        let open = |text: &str| words(text, |word| word.open);
        assert_eq!(open("cat \"$X/a\" '$Y' \\$Z a$ <\"$V\" >$W"), ["$X/a", "$V", "$W"]);
        assert_eq!(open("x >a* >b[1] >{c..c} >~d/e >~/f >'g*'"), ["a*", "b[1]", "{c..c}", "~d/e"]);
        assert_eq!(open("ls *.rs {a,b} ~/x ~root/x ~+"), ["~root/x", "~+"]);
        assert_eq!(words("a $X \"$Y\" b$Z", |word| word.splits), ["$X", "b$Z"]);
        assert_eq!(
            words("a {b,c} d{1..3} @{u} '{e,f}' {g} stash@{0}", |word| word.braces),
            ["{b,c}", "d{1..3}"]
        );
        assert_eq!(words("a * b? '*' \\* [c]", |word| word.pattern), ["*", "b?", "[c]"]);
        assert_eq!(words("[ a ]", |word| word.pattern), Vec::<String>::new());
    }

    #[test]
    fn notices_variables_that_the_line_sets() {
        let rigged = |text: &str| Script::parse(text).commands.last().unwrap().rigged;
        for text in
            ["X=1; ls $X", "X=1 && ls \"$X\"", "ls $X; X=1", "true a; ls $_", "X+=1; ls ${X}"]
        {
            assert!(Script::parse(text).commands.iter().any(|command| command.rigged), "{text}");
        }
        assert!(!rigged("X=1; ls $Y") && !rigged("X=1; ls '$X'"));
        assert!(rigged("cd a && echo $PWD") && !rigged("ls a && echo $PWD"));
    }

    #[test]
    fn follows_changes_of_the_folder() {
        let moves = |text: &str| Script::parse(text).commands[0].moves();
        assert_eq!(moves("cd src"), Move::To("src".into()));
        assert_eq!(moves("builtin cd -P -- 'a b'"), Move::To("a b".into()));
        assert_eq!(moves("time cd a"), Move::To("a".into()));
        assert_eq!(moves("cd"), Move::To("~".into()));
        // A program of its own cannot move the shell.
        for text in ["ls src", "timeout 5 cd src", "nohup cd src", "command -v cd"] {
            assert_eq!(moves(text), Move::Stays, "{text}");
        }
        for text in
            ["cd -", "cd $X", "cd \"$X\"", "cd a b", "cd s*", "cd {a,b}", "pushd x", ". x", "$X y"]
        {
            assert_eq!(moves(text), Move::Unknown, "{text}");
        }
    }

    #[test]
    fn suggests_rules_that_are_not_too_broad() {
        let suggest = |text: &str| suggest_rule(&Script::parse(text).commands[0]);
        for (text, rule) in [
            ("npm test -- --watch", "npm test:*"),
            ("npm run build --prod", "npm run build:*"),
            ("npm run", "npm run"),
            ("eslint src/*", "eslint:*"),
            ("rm -rf build", "rm -rf build"),
            ("python x.py", "python x.py"),
            ("git -C x push", "git -C x push"),
            ("git diff --output=x", "git diff --output=x"),
            ("git branch new", "git branch new"),
            ("git push origin main", "git push:*"),
            ("sort -o a b", "sort -o a b"),
            ("timeout 60 cargo test -q", "cargo test:*"),
        ] {
            assert_eq!(suggest(text).as_deref(), Some(rule), "{text}");
        }
        // The first would not match, and the others would allow too much.
        for text in ["PATH=x npm test", "find . -name '*.tmp' -delete", "sort -o *"] {
            assert_eq!(suggest(text), None, "{text}");
        }
    }
}
