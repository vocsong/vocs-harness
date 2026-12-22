//! Looks into a shell command line just far enough to decide whether it may run unasked.
//!
//! The parser understands flat lists and pipelines of simple commands. Everything else, such as
//! substitutions, here-documents, subshells and control structures, makes the line *opaque*. An
//! opaque line is never allowed by a pattern or treated as read-only: when in doubt, ask.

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
    pub env: Vec<String>,
    pub words: Vec<String>,
    /// Files that a redirection writes to.
    pub writes: Vec<String>,
    /// Files that a redirection reads from.
    pub reads: Vec<String>,
}

/// Words that start a compound command. Their effect depends on what follows.
const RESERVED: &[&str] = &[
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

impl Script {
    /// A command line that must be treated as unknown, for example in another shell's syntax.
    pub fn unknown(text: &str) -> Self {
        Self {
            commands: vec![Command {
                words: text.split_whitespace().map(str::to_owned).collect(),
                ..Default::default()
            }],
            opaque: true,
        }
    }

    pub fn parse(text: &str) -> Self {
        Parser::new(text).run()
    }

    /// Every piece of the line that could be a command, for rules that forbid something. This also
    /// looks inside substitutions and subshells, by cutting the text at every separator.
    pub fn fragments(text: &str) -> Vec<Command> {
        let mut commands = Self::parse(text).commands;
        let pieces = text.split([';', '&', '|', '\n', '(', ')', '`', '{', '}', '"', '\'']);
        for piece in pieces {
            let mut words = piece.split_whitespace().peekable();
            while words.next_if(|word| RESERVED.contains(word) || *word == "$").is_some() {}
            let words: Vec<String> = words.map(str::to_owned).collect();
            if !words.is_empty() {
                commands.push(Command { words, ..Default::default() });
            }
        }
        commands
    }
}

impl Command {
    /// The command as one line, with single spaces and without quotes.
    pub fn line(&self) -> String {
        self.words.join(" ")
    }

    pub fn program(&self) -> &str {
        self.words.first().map_or("", |word| program_name(word))
    }

    /// Whether the assignments before the command are known to be harmless.
    pub fn env_is_safe(&self) -> bool {
        self.env.iter().all(|assignment| {
            let name = assignment.split('=').next().unwrap_or("");
            SAFE_ENV.contains(&name)
        })
    }

    /// The command inside harmless wrappers, as in `timeout 60 npm test`.
    pub fn unwrapped(&self) -> Self {
        let mut command = self.clone();
        loop {
            let skip = match command.program() {
                "time" | "nohup" => 1,
                "timeout" => {
                    // Only the plain form: flags could take values that hide the command.
                    let is_duration = command
                        .words
                        .get(1)
                        .is_some_and(|word| word.starts_with(|c: char| c.is_ascii_digit()));
                    if !is_duration {
                        return command;
                    }
                    2
                }
                "nice" if command.words.get(1).is_some_and(|word| !word.starts_with('-')) => 1,
                _ => return command,
            };
            if command.words.len() <= skip {
                return command;
            }
            command.words.drain(..skip);
        }
    }

    /// Like [`unwrapped`](Self::unwrapped), but also looks behind programs that run another
    /// program. For rules that forbid something.
    pub fn innermost(&self) -> Self {
        let mut command = self.unwrapped();
        while matches!(
            command.program(),
            "sudo"
                | "doas"
                | "env"
                | "command"
                | "exec"
                | "xargs"
                | "stdbuf"
                | "nice"
                | "timeout"
                | "builtin"
        ) {
            let mut rest = command.words[1..].iter();
            let start = rest.position(|word| !word.starts_with('-') && !word.contains('='));
            let Some(start) = start else { break };
            command.words.drain(..=start);
            command = command.unwrapped();
        }
        command
    }

    /// If the command only reads, returns the paths that it names. Otherwise returns `None`.
    pub fn read_only_paths(&self) -> Option<Vec<String>> {
        if !self.env_is_safe() {
            return None;
        }
        let command = self.unwrapped();
        let args: Vec<&str> = command.words.iter().skip(1).map(String::as_str).collect();
        // A path to a program could be anything, whatever its name.
        if command.words.first().is_some_and(|word| word.contains(['/', '\\'])) {
            return None;
        }
        let mut paths = self.reads.clone();
        if !is_read_only(command.program(), &args) {
            return None;
        }
        paths.extend(path_arguments(command.program(), &args));
        Some(paths)
    }
}

fn program_name(word: &str) -> &str {
    let name = word.rsplit(['/', '\\']).next().unwrap_or(word);
    name.strip_suffix(".exe").unwrap_or(name)
}

fn is_read_only(program: &str, args: &[&str]) -> bool {
    let flag = |names: &[&str]| {
        args.iter().any(|arg| {
            names.iter().any(|name| {
                *arg == *name || (name.starts_with("--") && arg.starts_with(&format!("{name}=")))
            })
        })
    };
    // A cluster such as `-uo` hides a flag that takes a file.
    let short = |letter: char| {
        args.iter()
            .any(|arg| arg.starts_with('-') && !arg.starts_with("--") && arg.contains(letter))
    };
    let operands = args.iter().filter(|arg| !arg.starts_with('-')).count();
    match program {
        "ls" | "cat" | "head" | "tail" | "wc" | "nl" | "tac" | "rev" | "cut" | "tr" | "pwd"
        | "echo" | "printf" | "cd" | "which" | "type" | "whoami" | "id" | "uname" | "nproc"
        | "uptime" | "df" | "du" | "free" | "ps" | "test" | "[" | "true" | "false" | "sleep"
        | "seq" | "basename" | "dirname" | "realpath" | "readlink" | "stat" | "md5sum"
        | "sha1sum" | "sha256sum" | "cksum" | "cmp" | "comm" | "join" | "paste" | "column"
        | "fold" | "expand" | "od" | "hexdump" | "strings" | "grep" | "egrep" | "fgrep" | "jq"
        | "diff" => true,
        "command" => args.first() == Some(&"-v"),
        "file" => !short('C') && !flag(&["--compile"]),
        "date" => {
            !short('s') && !flag(&["--set"]) && operands <= 1 && {
                // A bare operand sets the clock; `+format` prints it.
                args.iter().filter(|arg| !arg.starts_with('-')).all(|arg| arg.starts_with('+'))
            }
        }
        "hostname" => args.is_empty(),
        "uniq" | "xxd" => operands <= 1 && !short('r'),
        "tree" => !short('o'),
        "sort" => {
            !short('o')
                && !args.iter().any(|arg| arg.starts_with("--o") || arg.starts_with("--comp"))
        }
        "rg" => {
            !args.iter().any(|arg| arg.starts_with("--pre") || arg.starts_with("--hostname-bin"))
        }
        "fd" => !short('x') && !short('X') && !flag(&["--exec", "--exec-batch"]),
        "find" => !args.iter().any(|arg| {
            matches!(*arg, "-delete" | "-fls")
                || arg.starts_with("-exec")
                || arg.starts_with("-ok")
                || arg.starts_with("-fprint")
        }),
        // Only printing line ranges: sed scripts can also write files and run programs.
        "sed" => {
            args.first() == Some(&"-n")
                && args.get(1).is_some_and(|script| {
                    script.strip_suffix('p').is_some_and(|range| {
                        !range.is_empty()
                            && range.chars().all(|c| c.is_ascii_digit() || matches!(c, ',' | '$'))
                    })
                })
                && args[2..].iter().all(|arg| !arg.starts_with('-'))
        }
        "git" => git_is_read_only(args),
        "cargo" | "rustc" | "node" | "npm" | "pnpm" | "yarn" | "bun" | "deno" | "python"
        | "python3" | "go" | "java" | "gcc" | "docker" | "gh" | "ruby" | "php" | "dotnet"
        | "cmake" | "make" | "uv" | "pip" => {
            args.len() == 1 && matches!(args[0], "--version" | "-V" | "version")
        }
        _ => false,
    }
}

fn git_is_read_only(args: &[&str]) -> bool {
    // Options before the subcommand, such as `-c`, can run programs.
    let Some((subcommand, rest)) = args.split_first() else {
        return false;
    };
    let harmful = rest.iter().any(|arg| {
        arg.starts_with("--output")
            || arg.starts_with("--ext-diff")
            || arg.starts_with("--textconv")
            || arg.starts_with("--exec")
            || arg.starts_with("--open-files")
            || arg.starts_with("-O")
    });
    if harmful {
        return false;
    }
    let only = |allowed: &[&str]| {
        rest.iter().all(|arg| {
            allowed.contains(arg) || arg.starts_with("--format=") || arg.starts_with("--sort=")
        })
    };
    match *subcommand {
        "status" | "log" | "diff" | "show" | "blame" | "shortlog" | "describe" | "rev-parse"
        | "ls-files" | "ls-tree" | "cat-file" | "rev-list" | "name-rev" | "merge-base"
        | "for-each-ref" | "grep" | "diff-tree" | "--version" | "version" => true,
        "branch" => {
            only(&["-a", "-r", "-v", "-vv", "--all", "--remotes", "--list", "--show-current"])
        }
        "tag" => only(&["-l", "--list", "-n"]),
        "remote" => match rest.first() {
            None => true,
            Some(&"get-url") => true,
            _ => only(&["-v", "--verbose"]),
        },
        "stash" | "worktree" => rest.first() == Some(&"list"),
        "submodule" => rest.first() == Some(&"status"),
        "reflog" => matches!(rest.first(), None | Some(&"show")),
        "config" => matches!(rest.first(), Some(&("--get" | "--get-all" | "--list" | "-l"))),
        _ => false,
    }
}

/// The arguments of a read-only command that could be paths outside the working folder.
fn path_arguments(program: &str, args: &[&str]) -> Vec<String> {
    if matches!(program, "echo" | "printf" | "seq" | "sleep" | "tr" | "type" | "which") {
        return Vec::new();
    }
    // The first operand of these is a pattern or a program, not a path.
    let mut skip_operand =
        matches!(program, "grep" | "egrep" | "fgrep" | "rg" | "jq" | "sed" | "fd")
            && !args.iter().any(|arg| {
                matches!(*arg, "-e" | "-f")
                    || arg.starts_with("--regexp")
                    || arg.starts_with("--file")
            });
    let mut paths = Vec::new();
    for arg in args {
        let candidate = if arg.starts_with('-') {
            // `--file=/etc/x` and `-f/etc/x`
            match arg.find(['/', '~', '\\']) {
                Some(at) => &arg[at..],
                None => match arg.split_once('=') {
                    Some((_, value)) => value,
                    None => continue,
                },
            }
        } else if std::mem::take(&mut skip_operand) {
            continue;
        } else {
            arg
        };
        let is_path = candidate.contains(['/', '\\', '~', '$'])
            || candidate.contains("..")
            || candidate.as_bytes().get(1) == Some(&b':');
        if is_path {
            paths.push(candidate.to_owned());
        }
    }
    paths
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

/// A rule that would allow this command and similar ones, for the "always allow" choice.
pub fn suggest_rule(command: &Command) -> String {
    let command = if command.env_is_safe() {
        command.unwrapped()
    } else {
        return command.line();
    };
    let program = command.program();
    let line = command.line();
    if command.words.is_empty() || NEVER_BY_PREFIX.contains(&program) {
        return line;
    }
    if !HAS_SUBCOMMANDS.contains(&program) {
        return format!("{}:*", command.words[0]);
    }
    let depth = match command.words.get(1).map(String::as_str) {
        None => return line,
        Some(flag) if flag.starts_with('-') => return line,
        Some("run" | "exec" | "compose" | "x") => 3,
        Some(_) => 2,
    };
    if command.words.len() < depth {
        return line;
    }
    format!("{}:*", command.words[..depth].join(" "))
}

struct Parser<'a> {
    chars: std::iter::Peekable<std::str::Chars<'a>>,
    script: Script,
    command: Command,
    word: String,
    /// Distinguishes an empty quoted word from no word.
    has_word: bool,
    /// The current word had quotes, so it is not an operator or an assignment.
    quoted: bool,
    redirect: Option<Redirect>,
}

#[derive(Clone, Copy, PartialEq)]
enum Redirect {
    Read,
    Write,
    /// `<<<` and `2>&1`: the word is not a file.
    Ignore,
}

impl<'a> Parser<'a> {
    fn new(text: &'a str) -> Self {
        Self {
            chars: text.chars().peekable(),
            script: Script::default(),
            command: Command::default(),
            word: String::new(),
            has_word: false,
            quoted: false,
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
                    Some(escaped) => self.push(escaped),
                },
                '`' => self.script.opaque = true,
                '$' => {
                    self.check_dollar();
                    self.push('$');
                }
                '#' if !self.has_word => while self.chars.next_if(|c| *c != '\n').is_some() {},
                ' ' | '\t' | '\r' => self.end_word(),
                '\n' | ';' => self.end_command(),
                '|' => {
                    self.chars.next_if(|c| matches!(c, '|' | '&'));
                    self.end_command();
                }
                '&' => {
                    if self.chars.next_if_eq(&'>').is_some() {
                        self.end_word();
                        self.chars.next_if_eq(&'>');
                        self.redirect = Some(Redirect::Write);
                    } else {
                        self.chars.next_if_eq(&'&');
                        self.end_command();
                    }
                }
                '<' => self.less_than(),
                '>' => self.greater_than(),
                '(' | ')' => {
                    self.script.opaque = true;
                    self.end_command();
                }
                c => self.push(c),
            }
        }
        self.end_command();
        self.script
    }

    fn push(&mut self, c: char) {
        self.word.push(c);
        self.has_word = true;
    }

    /// `$(…)` runs a command, and `$'…'` has its own escapes.
    fn check_dollar(&mut self) {
        if matches!(self.chars.peek(), Some('(' | '\'' | '"' | '[')) {
            self.script.opaque = true;
        }
    }

    fn single_quotes(&mut self) {
        self.has_word = true;
        self.quoted = true;
        loop {
            match self.chars.next() {
                Some('\'') => return,
                Some(c) => self.word.push(c),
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
                    Some(c @ ('"' | '\\' | '$' | '`')) => self.word.push(c),
                    Some('\n') => {}
                    Some(c) => {
                        self.word.push('\\');
                        self.word.push(c);
                    }
                    None => {
                        self.script.opaque = true;
                        return;
                    }
                },
                Some('`') => self.script.opaque = true,
                Some('$') => {
                    if self.chars.peek() == Some(&'(') {
                        self.script.opaque = true;
                    }
                    self.word.push('$');
                }
                Some(c) => self.word.push(c),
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
                // `>&2` copies a descriptor, but `>&file` writes a file.
                let copies =
                    matches!(self.chars.peek(), Some(c) if c.is_ascii_digit() || *c == '-');
                self.redirect = Some(if copies { Redirect::Ignore } else { Redirect::Write });
            }
            _ => {
                self.chars.next_if(|c| matches!(c, '>' | '|'));
                self.redirect = Some(Redirect::Write);
            }
        }
    }

    /// Drops the `2` of `2>file`.
    fn take_descriptor(&mut self) {
        if !self.quoted && !self.word.is_empty() && self.word.chars().all(|c| c.is_ascii_digit()) {
            self.word.clear();
            self.has_word = false;
        }
    }

    fn end_word(&mut self) {
        if !self.has_word {
            return;
        }
        let word = std::mem::take(&mut self.word);
        let quoted = std::mem::take(&mut self.quoted);
        self.has_word = false;
        match self.redirect.take() {
            Some(Redirect::Ignore) => return,
            Some(Redirect::Read) => {
                self.command.reads.push(word);
                return;
            }
            Some(Redirect::Write) => {
                if !matches!(word.as_str(), "/dev/null" | "NUL" | "nul") {
                    self.command.writes.push(word);
                }
                return;
            }
            None => {}
        }
        if self.command.words.is_empty() && !quoted {
            if is_assignment(&word) {
                self.command.env.push(word);
                return;
            }
            if RESERVED.contains(&word.as_str()) {
                self.script.opaque = true;
            }
        }
        self.command.words.push(word);
    }

    fn end_command(&mut self) {
        self.end_word();
        if self.redirect.take().is_some() {
            self.script.opaque = true;
        }
        let command = std::mem::take(&mut self.command);
        if command != Command::default() {
            self.script.commands.push(command);
        }
    }
}

fn is_assignment(word: &str) -> bool {
    word.split_once('=').is_some_and(|(name, _)| {
        let name = name.strip_suffix('+').unwrap_or(name);
        !name.is_empty()
            && !name.starts_with(|c: char| c.is_ascii_digit())
            && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lines(text: &str) -> Vec<String> {
        Script::parse(text).commands.iter().map(Command::line).collect()
    }

    /// Whether the whole line only reads, and the paths it names.
    fn reads(text: &str) -> Option<Vec<String>> {
        let script = Script::parse(text);
        if script.opaque || script.commands.is_empty() {
            return None;
        }
        let mut paths = Vec::new();
        for command in &script.commands {
            if !command.writes.is_empty() {
                return None;
            }
            paths.extend(command.read_only_paths()?);
        }
        Some(paths)
    }

    #[test]
    fn splits_lists_and_pipelines() {
        assert_eq!(
            lines("git status && npm  test; ls | wc -l & echo 'a && b'\npwd"),
            ["git status", "npm test", "ls", "wc -l", "echo a && b", "pwd"]
        );
        assert!(!Script::parse("a && b | c").opaque);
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
        ] {
            assert!(Script::parse(text).opaque, "{text}");
        }
        for text in ["echo '$(x)'", "echo $HOME", "cat <<< hi", "ls 2>&1"] {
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
    }

    #[test]
    fn separates_assignments() {
        let script = Script::parse("RUST_LOG=debug cargo test A=b");
        assert_eq!(script.commands[0].env, ["RUST_LOG=debug"]);
        assert_eq!(script.commands[0].line(), "cargo test A=b");
        assert!(script.commands[0].env_is_safe());
        assert!(!Script::parse("LD_PRELOAD=x ls").commands[0].env_is_safe());
    }

    #[test]
    fn recognises_commands_that_only_read() {
        for text in [
            "ls -la",
            "cat a.txt | grep -n foo | head -5",
            "git log --oneline -5",
            "git diff HEAD~1 -- src",
            "git branch -a",
            "find . -name '*.rs'",
            "sed -n '10,20p' a.rs",
            "timeout 5 ls",
            "NO_COLOR=1 ls 2>/dev/null",
            "cargo --version",
            "date +%Y",
            "sort -u a",
        ] {
            assert!(reads(text).is_some(), "{text}");
        }
    }

    #[test]
    fn does_not_trust_commands_that_can_write_or_run() {
        for text in [
            "rm x",
            "ls > out",
            "find . -delete",
            "find . -exec rm {} +",
            "find . -fprint x",
            "sort -o out in",
            "sort -uo out in",
            "sort --output=x in",
            "sort --compress-program=sh in",
            "uniq in out",
            "rg --pre sh x",
            "fd -x rm",
            "git -c core.pager=sh log",
            "git diff --output=x",
            "git grep -Osh x",
            "git branch new",
            "git tag v1",
            "git push",
            "git config user.name x",
            "sed -i s/a/b/ x",
            "sed -n 'w out' x",
            "sed -n 1p -i x",
            "awk '{system(\"x\")}'",
            "env ls",
            "xargs rm",
            "./ls",
            "/tmp/cat x",
            "PATH=. ls",
            "date -s 1",
            "date 01010101",
            "hostname evil",
            "cargo test",
            "tee x",
            "timeout -k 5 5 rm x",
        ] {
            assert!(reads(text).is_none(), "{text}");
        }
    }

    #[test]
    fn reports_paths_that_read_only_commands_name() {
        assert_eq!(reads("cat /etc/passwd").unwrap(), ["/etc/passwd"]);
        assert_eq!(reads("cat a.txt").unwrap(), Vec::<String>::new());
        assert_eq!(reads("cat ../x ~/y $HOME/z").unwrap(), ["../x", "~/y", "$HOME/z"]);
        assert_eq!(reads("grep /api/ src/a").unwrap(), ["src/a"]);
        assert_eq!(reads("grep -e x /etc/a").unwrap(), ["/etc/a"]);
        assert_eq!(reads("grep --file=/etc/a x").unwrap(), ["/etc/a"]);
        assert_eq!(reads("wc -l </etc/a").unwrap(), ["/etc/a"]);
        assert_eq!(reads("cd /etc && ls").unwrap(), ["/etc"]);
        assert_eq!(reads("echo /etc").unwrap(), Vec::<String>::new());
    }

    #[test]
    fn looks_behind_wrappers() {
        let inner = |text: &str| Script::parse(text).commands[0].innermost().line();
        assert_eq!(inner("sudo rm -rf x"), "rm -rf x");
        assert_eq!(inner("env A=1 rm x"), "rm x");
        assert_eq!(inner("timeout 5 xargs -0 rm"), "rm");
        assert_eq!(inner("nohup nice rm x"), "rm x");
        let fragments: Vec<String> =
            Script::fragments("echo $(rm -rf x); if true; then git push; fi")
                .iter()
                .map(Command::line)
                .collect();
        assert!(fragments.contains(&"rm -rf x".to_owned()));
        assert!(fragments.contains(&"git push".to_owned()));
    }

    #[test]
    fn suggests_rules_that_are_not_too_broad() {
        let suggest = |text: &str| suggest_rule(&Script::parse(text).commands[0]);
        assert_eq!(suggest("npm test -- --watch"), "npm test:*");
        assert_eq!(suggest("npm run build --prod"), "npm run build:*");
        assert_eq!(suggest("npm run"), "npm run");
        assert_eq!(suggest("eslint src"), "eslint:*");
        assert_eq!(suggest("rm -rf build"), "rm -rf build");
        assert_eq!(suggest("python x.py"), "python x.py");
        assert_eq!(suggest("git -C x push"), "git -C x push");
        assert_eq!(suggest("timeout 60 cargo test -q"), "cargo test:*");
        assert_eq!(suggest("PATH=x npm test"), "npm test");
    }
}
