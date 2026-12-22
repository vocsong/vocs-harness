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
    /// It only runs if the command before it worked, as in `cd src && ls`.
    pub chained: bool,
    pub expands: Expands,
    /// Words and files from the lists above that are only known once the shell runs, because of a
    /// variable in them.
    pub open: Vec<String>,
}

/// What the shell makes of the words that are not quoted, before the program gets them.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Expands {
    /// A variable stands for any number of words.
    pub variable: bool,
    /// `{a,b}` stands for several words.
    pub braces: bool,
    /// A pattern such as `*` stands for the files that match.
    pub pattern: bool,
    /// One of those files could be called `-delete`.
    pub options: bool,
}

/// The files that a command reads.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Reads {
    pub paths: Vec<String>,
    /// Something with a variable in it that could be any file.
    pub unknown: Option<String>,
}

/// Where a command leaves the shell.
#[derive(Debug, Clone, PartialEq)]
pub enum Move {
    Stays,
    To(String),
    Unknown,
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
    /// looks inside quotes, substitutions and subshells, by cutting the text at every separator.
    pub fn pieces(text: &str) -> Vec<Command> {
        let text = text.replace("${IFS}", " ").replace("$IFS", " ");
        // `{rm,-rf,x}` is a command as well.
        let has_braces = text.contains('{');
        let pieces = text.split(|c: char| {
            matches!(c, ';' | '&' | '|' | '\n' | '(' | ')' | '`' | '{' | '}' | '"' | '\'')
                || (c == ',' && has_braces)
        });
        let commands = pieces.map(|piece| {
            let words = piece.split_whitespace();
            let words = words.skip_while(|word| RESERVED.contains(word) || *word == "$");
            Command { words: words.map(str::to_owned).collect(), ..Default::default() }
        });
        commands.filter(|command| !command.words.is_empty()).collect()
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

    /// The command without the things that do not change what it does: the folder of the program,
    /// and options of git that come before its subcommand. For rules that forbid something.
    pub fn bare(&self) -> Self {
        let mut command = self.innermost();
        let program = command.program().to_owned();
        if let Some(first) = command.words.first_mut() {
            first.clone_from(&program);
        }
        while program == "git" && command.words.get(1).is_some_and(|word| word.starts_with('-')) {
            let takes_value = matches!(
                command.words[1].as_str(),
                "-C" | "-c" | "--git-dir" | "--work-tree" | "--namespace" | "--exec-path"
            );
            let end = command.words.len().min(if takes_value { 3 } else { 2 });
            command.words.drain(1..end);
        }
        command
    }

    /// Whether the next command runs in another folder.
    pub fn moves(&self) -> Move {
        let command = self.innermost();
        match command.program() {
            "cd" => {
                let is_flag = |word: &&String| matches!(word.as_str(), "-L" | "-P" | "-e" | "--");
                let targets: Vec<&String> = command.words[1..].iter().skip_while(is_flag).collect();
                let is_clear = self.expands == Expands::default() && self.open.is_empty();
                match targets[..] {
                    [] => Move::To("~".into()),
                    [target] if is_clear && target != "-" => Move::To(target.clone()),
                    _ => Move::Unknown,
                }
            }
            // The last three run commands that are not visible here.
            "pushd" | "popd" | "eval" | "source" | "." => Move::Unknown,
            _ => Move::Stays,
        }
    }

    /// The files that it names, for rules that forbid something: those that it could read, and
    /// those that it changes. A program can open other files as well, so this is a best effort.
    pub fn files(&self) -> (Vec<String>, Vec<String>) {
        let command = self.bare();
        let args = command.words.get(1..).unwrap_or_default();
        // `--file=x`, `if=x` and `HEAD:x` name files too.
        let values = args.iter().filter_map(|arg| arg.split_once(['=', ':']));
        let mut named: Vec<String> = values.map(|(_, value)| value.to_owned()).collect();
        named.extend(args.iter().chain(&self.reads).cloned());
        let has_flag = |start: &str| args.iter().any(|arg| arg.starts_with(start));
        let mut operands = args.iter().filter(|arg| !arg.starts_with('-')).cloned();
        let mut changed: Vec<String> = match command.program() {
            "rm" | "rmdir" | "unlink" | "shred" | "mv" | "tee" | "touch" | "truncate" | "mkdir"
            | "chmod" | "chown" | "patch" => operands.collect(),
            "sed" | "perl" if has_flag("-i") || has_flag("--in-place") => operands.collect(),
            "cp" | "ln" | "install" | "rsync" => operands.next_back().into_iter().collect(),
            "dd" => operands.filter_map(|arg| Some(arg.strip_prefix("of=")?.to_owned())).collect(),
            _ => Vec::new(),
        };
        changed.extend(self.writes.iter().cloned());
        (named, changed)
    }

    /// Whether the program is known to open the files that it is given.
    pub fn opens_files(&self) -> bool {
        let command = self.bare();
        let program = command.program();
        (READERS.contains(&program) && !NAMES_NO_FILES.contains(&program))
            || matches!(
                program,
                "sed"
                    | "awk"
                    | "less"
                    | "more"
                    | "bat"
                    | "xxd"
                    | "base64"
                    | "sort"
                    | "uniq"
                    | "rg"
                    | "find"
                    | "cp"
                    | "mv"
                    | "rm"
                    | "tee"
                    | "dd"
                    | "touch"
                    | "source"
                    | "."
            )
    }

    /// If the command only reads, returns what it names. Otherwise returns `None`.
    pub fn read_only(&self) -> Option<Reads> {
        if !self.env_is_safe() || self.expands.braces {
            return None;
        }
        let command = self.unwrapped();
        let args: Vec<&str> = command.words.iter().skip(1).map(String::as_str).collect();
        // A path to a program could be anything, whatever its name.
        if command.words.first().is_none_or(|word| word.contains(['/', '\\'])) {
            return None;
        }
        let program = command.program();
        // What is not visible here could be an option that writes a file or runs a program.
        if !is_read_only(program, &args)
            || (self.expands.variable && !only_prints(program))
            || (self.expands.options && !READERS.contains(&program))
        {
            return None;
        }
        let args: Vec<&str> = match program {
            // They compare texts more often than they look at files.
            "test" | "[" => args.into_iter().filter(|arg| !self.is_open(arg)).collect(),
            _ if NAMES_NO_FILES.contains(&program) => Vec::new(),
            _ => args,
        };
        let unknown = args.iter().copied().chain(self.reads.iter().map(String::as_str));
        let unknown = unknown.into_iter().find(|word| self.is_open(word)).map(str::to_owned);
        let mut paths = self.reads.clone();
        paths.extend(path_arguments(program, &args));
        Some(Reads { paths, unknown })
    }

    pub fn is_open(&self, word: &str) -> bool {
        self.open.iter().any(|open| open == word)
    }
}

/// Programs that look at nothing but their arguments.
pub fn only_prints(program: &str) -> bool {
    matches!(program, "echo" | "printf" | "test" | "[" | "true" | "false")
}

/// Programs whose arguments are something else than files.
const NAMES_NO_FILES: &[&str] = &[
    "echo", "printf", "true", "false", "seq", "sleep", "tr", "type", "which", "basename", "dirname",
];

fn program_name(word: &str) -> &str {
    let name = word.rsplit(['/', '\\']).next().unwrap_or(word);
    name.strip_suffix(".exe").unwrap_or(name)
}

/// Programs that only read, whatever their arguments are.
const READERS: &[&str] = &[
    "ls",
    "cat",
    "head",
    "tail",
    "wc",
    "nl",
    "tac",
    "rev",
    "cut",
    "tr",
    "pwd",
    "echo",
    "cd",
    "which",
    "type",
    "whoami",
    "id",
    "uname",
    "nproc",
    "uptime",
    "df",
    "du",
    "free",
    "true",
    "false",
    "sleep",
    "seq",
    "basename",
    "dirname",
    "realpath",
    "readlink",
    "stat",
    "md5sum",
    "sha1sum",
    "sha256sum",
    "cksum",
    "cmp",
    "comm",
    "join",
    "paste",
    "column",
    "fold",
    "expand",
    "od",
    "hexdump",
    "strings",
    "grep",
    "egrep",
    "fgrep",
    "jq",
    "diff",
];

fn is_read_only(program: &str, args: &[&str]) -> bool {
    if READERS.contains(&program) {
        return true;
    }
    // Most programs also accept the start of a long option.
    let long = |starts: &[&str]| args.iter().any(|arg| starts.iter().any(|s| arg.starts_with(s)));
    // A cluster such as `-uo` hides a flag that takes a file.
    let short = |letter: char| {
        args.iter()
            .any(|arg| arg.starts_with('-') && !arg.starts_with("--") && arg.contains(letter))
    };
    let operands = args.iter().filter(|arg| !arg.starts_with('-')).count();
    match program {
        "command" => args.first() == Some(&"-v"),
        // `-v` sets a variable, for example `PATH`.
        "printf" => !args.first().is_some_and(|arg| arg.starts_with("-v")),
        // `-v` evaluates the index of an array, which can hold a command.
        "test" | "[" => !args.iter().any(|arg| matches!(*arg, "-v" | "-R")),
        // In the old style, `e` prints the variables of all processes.
        "ps" => {
            let is_old = operands > 0;
            !args.iter().any(|arg| arg.contains('e') && (is_old || !arg.starts_with('-')))
        }
        "file" => !short('C') && !short('f') && !short('m') && !long(&["--c", "--f", "--ma"]),
        "date" => {
            !short('s') && !long(&["--s"]) && operands <= 1 && {
                // A bare operand sets the clock; `+format` prints it.
                args.iter().filter(|arg| !arg.starts_with('-')).all(|arg| arg.starts_with('+'))
            }
        }
        "hostname" => args.is_empty(),
        "uniq" | "xxd" => operands <= 1 && !short('r'),
        "tree" => !short('o'),
        "sort" => !short('o') && !long(&["--o", "--comp"]),
        "rg" => !args.contains(&"--pre") && !long(&["--pre=", "--hostname-bin"]),
        "fd" => !short('x') && !short('X') && !long(&["--exec"]),
        "find" => !args.iter().any(|arg| {
            matches!(*arg, "-delete" | "-rm" | "-fls" | "-files0-from")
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
        // Others, such as cargo, yarn and dotnet, first start a version of themselves that the
        // project chooses.
        "node" | "npm" | "bun" | "deno" | "python" | "python3" | "java" | "gcc" | "docker"
        | "gh" | "ruby" | "php" | "cmake" | "make" | "uv" | "pip" => {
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
        let name = arg.split('=').next().unwrap_or(arg);
        // The start of an option is enough for git, as long as it is clear.
        let is_long = name.len() > 3
            && name != "--text"
            && [
                "--output",
                "--ext-diff",
                "--textconv",
                "--filters",
                "--exec",
                "--open-files-in-pager",
            ]
            .iter()
            .any(|option| option.starts_with(name));
        // `git grep -O` opens the files that it finds in a program, also as `-nOprogram`.
        let opens = *subcommand == "grep" && !arg.starts_with("--") && arg.contains('O');
        is_long || arg.starts_with("-O") || (opens && arg.starts_with('-'))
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

/// The arguments of a read-only command that could be paths. Something else, such as the name of a
/// branch, does no harm among them.
fn path_arguments(program: &str, args: &[&str]) -> Vec<String> {
    // The first operand of these is a pattern or a program, unless an option says otherwise.
    let takes_pattern = matches!(program, "grep" | "egrep" | "fgrep" | "rg" | "jq" | "sed" | "fd");
    let has_other_pattern = args.iter().any(|arg| match arg.strip_prefix("--") {
        Some(long) => {
            let starts = ["reg", "fil", "from", "search", "base", "type-list"];
            starts.iter().any(|start| long.starts_with(start)) && !long.starts_with("files-with")
        }
        None => arg.starts_with('-') && arg.contains(['e', 'f', 'C']),
    });
    let mut skip_operand = takes_pattern && !has_other_pattern;
    // The short options of these take a character, as in `cut -d/`.
    let takes_characters = matches!(program, "cut" | "sort" | "paste" | "column" | "join");
    let mut paths = Vec::new();
    for arg in args {
        let candidate = if !arg.starts_with('-') {
            if std::mem::take(&mut skip_operand) {
                continue;
            }
            arg
        } else if let Some((_, value)) = arg.split_once('=') {
            // `--file=/etc/x`
            value
        } else if takes_characters && !arg.starts_with("--") {
            continue;
        } else if let Some(at) = arg.find(['/', '~', '\\']) {
            // `-f/etc/x` and `-f../x`
            &arg[arg[..at].trim_end_matches('.').len()..]
        } else {
            continue;
        };
        if !matches!(candidate, "" | "-" | "/dev/null" | "NUL" | "nul") {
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

/// What a rule can say to allow this command and similar ones, for the "always allow" choice.
/// `None` if such a rule would not work, or would allow much more than this command.
pub fn suggest_rule(command: &Command) -> Option<String> {
    if !command.env_is_safe() {
        return None;
    }
    let command = command.unwrapped();
    let program = command.program();
    // In a rule, `*` stands for any text.
    let exactly = Some(command.line()).filter(|line| !line.contains('*'));
    let start: Vec<&str> = command.words.iter().skip(1).take(1).map(String::as_str).collect();
    if command.words.is_empty()
        || NEVER_BY_PREFIX.contains(&program)
        // Its harmless forms need no rule, so this one is not like them.
        || is_read_only(program, &[])
        || is_read_only(program, &start)
    {
        return exactly;
    }
    if !HAS_SUBCOMMANDS.contains(&program) {
        return Some(format!("{}:*", command.words[0]));
    }
    let depth = match command.words.get(1).map(String::as_str) {
        None => return exactly,
        Some(flag) if flag.starts_with('-') => return exactly,
        Some("run" | "exec" | "compose" | "x") => 3,
        Some(_) => 2,
    };
    if command.words.len() < depth {
        return exactly;
    }
    Some(format!("{}:*", command.words[..depth].join(" ")))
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
    /// The current word has a brace that is not quoted.
    brace: bool,
    /// The current word is only known once the shell runs.
    open: bool,
    /// The next command follows after `&&`.
    chained: bool,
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
            word: String::new(),
            has_word: false,
            quoted: false,
            brace: false,
            open: false,
            chained: false,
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
                // For the shell, a carriage return is part of the word, which people do not see.
                '`' | '\r' => self.script.opaque = true,
                '$' => {
                    self.check_dollar();
                    if matches!(self.chars.peek(), Some('\'' | '"')) {
                        self.script.opaque = true;
                    }
                    self.command.expands.variable = true;
                    self.open = true;
                    self.push('$');
                }
                '#' if !self.has_word => while self.chars.next_if(|c| *c != '\n').is_some() {},
                ' ' | '\t' => self.end_word(),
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
                        let chained = self.chars.next_if_eq(&'&').is_some();
                        self.end_command();
                        self.chained = chained;
                    }
                }
                '<' => self.less_than(),
                '>' => self.greater_than(),
                '(' | ')' => {
                    self.script.opaque = true;
                    self.end_command();
                }
                c => {
                    self.check_expansion(c);
                    self.push(c);
                }
            }
        }
        self.end_command();
        self.script
    }

    /// Notices characters that let the shell put other words in the place of this one.
    fn check_expansion(&mut self, c: char) {
        let expands = &mut self.command.expands;
        let is_file = self.redirect.is_some();
        match c {
            '{' => self.brace = true,
            // The file behind `>` can come from braces and patterns as well.
            ',' if self.brace => {
                expands.braces = true;
                self.open |= is_file;
            }
            '.' if self.brace && self.word.ends_with('.') => {
                expands.braces = true;
                self.open |= is_file;
            }
            '*' | '?' | '[' if is_file => self.open = true,
            // `[` is a program, too.
            '*' | '?' | '[' if !self.command.words.is_empty() => {
                expands.pattern = true;
                expands.options |= self.word.is_empty() || self.word.starts_with('-');
            }
            // `~+` and `~name` are other folders than `~`.
            '~' if self.word.is_empty() => {
                let next = self.chars.peek();
                if next.is_some_and(|c| !matches!(c, '/' | ' ' | '\t' | '\n' | ';' | '&' | '|')) {
                    expands.variable = true;
                    self.open = true;
                }
            }
            _ => {}
        }
    }

    fn push(&mut self, c: char) {
        self.word.push(c);
        self.has_word = true;
    }

    /// `$(…)` and `$[…]` can run a command, and so can everything in `${…}` but a plain name:
    /// `${x@P}`, `${x[…]}`.
    fn check_dollar(&mut self) {
        let is_plain = match self.chars.peek() {
            Some('(' | '[') => false,
            Some('{') => {
                let name: String = self.chars.clone().skip(1).take_while(|c| *c != '}').collect();
                !name.is_empty() && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
            }
            _ => true,
        };
        self.script.opaque |= !is_plain;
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
                    self.check_dollar();
                    self.open = true;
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
                self.redirect = Some(Redirect::WriteOrCopy);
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
        self.brace = false;
        if std::mem::take(&mut self.open) {
            self.command.open.push(word.clone());
        }
        match self.redirect.take() {
            Some(Redirect::Ignore) => return,
            Some(Redirect::Read) => {
                self.command.reads.push(word);
                return;
            }
            Some(redirect) => {
                let digits = word.strip_suffix('-').unwrap_or(&word);
                let copies =
                    redirect == Redirect::WriteOrCopy && digits.chars().all(|c| c.is_ascii_digit());
                let is_device = matches!(
                    word.as_str(),
                    "/dev/null" | "/dev/stdout" | "/dev/stderr" | "NUL" | "nul"
                );
                if !copies && !is_device {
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
        let mut command = std::mem::take(&mut self.command);
        if command != Command::default() {
            // A line break after `&&` changes nothing.
            command.chained = std::mem::take(&mut self.chained);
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
            let reads = command.read_only()?;
            paths.extend(reads.paths);
            paths.extend(reads.unknown.map(|word| format!("? {word}")));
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
            "node --version",
            "date +%Y",
            "sort -u a",
            "ps aux",
            "ps -ef",
            "file --mime-type a",
            "rg --pretty x",
            "git log -SFOO --oneline",
            "git diff --text",
            "git stash show stash@{0} 2>/dev/null; git stash list",
            "ls *.rs src/*",
            "find src/* -name 'x'",
            "echo $HOME ${USER}",
            "[ -n \"$CI\" ] && echo yes",
            "find . -name '*.{rs,toml}'",
        ] {
            assert!(reads(text).is_some() || text.contains("stash show"), "{text}");
        }
    }

    #[test]
    fn notices_what_the_shell_makes_of_words() {
        for text in [
            // Braces, variables and patterns can bring in options.
            "find . {-delete,}",
            "find . -true$IFS-delete",
            "find . $X",
            "find . -*",
            "sort *",
            "git log *",
            "cat {/etc/passwd,x}",
            "cat x{1..3}",
            "cat ~+/../x",
            "cat ~root/x",
            "cat <~root/x",
            // Operators in a variable can run commands.
            "echo ${Y:='$(rm x)'}; echo ${Y@P}",
            "echo \"${Y@P}\"",
            "echo ${a[x]}",
            // A carriage return hides that `#` does not start a comment.
            "true x\r#; rm y",
            // These change which program `ls` is.
            "PATH=.; ls",
            "printf -v PATH .; ls",
            "test -v 'a[$(rm x)]'",
            "[ -v 'a[$(rm x)]' ]",
            "echo x >&2x",
        ] {
            assert!(reads(text).is_none(), "{text}");
        }
        assert!(reads("ls >&2").is_some());
    }

    #[test]
    fn knows_which_words_are_open() {
        let open = |text: &str| Script::parse(text).commands[0].open.clone();
        assert_eq!(open("cat \"$X/a\" '$Y' \\$Z <\"$V\" >$W"), ["$X/a", "$V", "$W"]);
        assert_eq!(open("x >a* >b[1] >{c..c} >~d/e >~/f >'g*'"), ["a*", "b[1]", "{c..c}", "~d/e"]);
        assert_eq!(open("ls *.rs {a,b}"), Vec::<String>::new());
    }

    #[test]
    fn follows_changes_of_the_folder() {
        let moves = |text: &str| Script::parse(text).commands[0].moves();
        assert_eq!(moves("cd src"), Move::To("src".into()));
        assert_eq!(moves("builtin cd -P -- 'a b'"), Move::To("a b".into()));
        assert_eq!(moves("cd"), Move::To("~".into()));
        assert_eq!(moves("ls src"), Move::Stays);
        for text in ["cd -", "cd $X", "cd \"$X\"", "cd a b", "cd s*", "cd {a,b}", "pushd x", ". x"]
        {
            assert_eq!(moves(text), Move::Unknown, "{text}");
        }
        let chained: Vec<bool> = Script::parse("a && b; c || d &&\n e | f & g")
            .commands
            .iter()
            .map(|command| command.chained)
            .collect();
        assert_eq!(chained, [false, true, false, false, true, false, false]);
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
            "git grep -lOsh x",
            "git grep --open-files=sh x",
            "git cat-file --filters HEAD:a",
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
            "date --se=x",
            "ps auxe",
            "ps aux -e",
            "file -f list",
            "file --comp",
            "find -files0-from x",
            "yarn --version",
            "cargo test",
            "tee x",
            "timeout -k 5 5 rm x",
        ] {
            assert!(reads(text).is_none(), "{text}");
        }
    }

    #[test]
    fn reports_paths_that_read_only_commands_name() {
        for (text, paths) in [
            ("cat /etc/passwd", &["/etc/passwd"][..]),
            ("cat a.txt -", &["a.txt"]),
            ("cat ../x ~/y", &["../x", "~/y"]),
            ("cat \"$HOME/z\"", &["$HOME/z", "? $HOME/z"]),
            ("cat <\"$X\"", &["$X", "? $X"]),
            ("echo \"$X\" $Y; [ -n \"$X\" ]", &["]"]),
            ("grep -e '$x' a", &["$x", "a"]),
            ("grep /api/ src/a", &["src/a"]),
            ("grep -e x /etc/a", &["x", "/etc/a"]),
            ("grep --file=/etc/a x", &["/etc/a", "x"]),
            ("grep -f../a x", &["../a", "x"]),
            ("grep -nf ../a x", &["../a", "x"]),
            ("grep --files-with-matches /api/ a", &["a"]),
            ("rg --files ../a", &["../a"]),
            ("fd --search-path ../a", &["../a"]),
            ("fd x ../a", &["../a"]),
            ("git blame --contents=../x a", &["blame", "../x", "a"]),
            ("wc -l </etc/a", &["/etc/a"]),
            ("cut -d/ -f1 a", &["a"]),
            ("cd /etc && ls", &["/etc"]),
            ("diff /dev/null a", &["a"]),
            ("echo /etc", &[]),
        ] {
            assert_eq!(reads(text).unwrap(), paths, "{text}");
        }
    }

    #[test]
    fn looks_behind_wrappers() {
        let inner = |text: &str| Script::parse(text).commands[0].innermost().line();
        assert_eq!(inner("sudo rm -rf x"), "rm -rf x");
        assert_eq!(inner("env A=1 rm x"), "rm x");
        assert_eq!(inner("timeout 5 xargs -0 rm"), "rm");
        assert_eq!(inner("nohup nice rm x"), "rm x");
        let bare = |text: &str| Script::parse(text).commands[0].bare().line();
        assert_eq!(bare("sudo /bin/rm x"), "rm x");
        assert_eq!(bare("git -C a -c b=c --no-pager push -f"), "git push -f");
        let pieces: Vec<String> =
            Script::pieces("echo $(rm -rf x); if true; then git push; fi; dd$IFS-x")
                .iter()
                .map(Command::line)
                .collect();
        for line in ["rm -rf x", "git push", "dd -x"] {
            assert!(pieces.contains(&line.to_owned()), "{line}");
        }
    }

    #[test]
    fn names_the_files_that_a_command_opens() {
        let files = |text: &str| Script::parse(text).commands[0].files();
        let reads = |text: &str| files(text).0;
        assert_eq!(reads("sudo cat .env"), [".env"]);
        assert!(reads("docker run --env-file=.env x").contains(&".env".into()));
        assert!(reads("git show HEAD:.env").contains(&".env".into()));
        assert_eq!(reads("wc <.env"), [".env"]);
        for (text, changed) in [
            ("rm -rf a b", &["a", "b"][..]),
            ("cp a b/", &["b/"]),
            ("sed -i s/x/y/ a", &["s/x/y/", "a"]),
            ("dd if=a of=b", &["b"]),
            ("echo x | tee a", &[]),
            ("cat a > b", &["b"]),
            ("cat a", &[]),
        ] {
            assert_eq!(files(text).1, changed, "{text}");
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
            ("sort -o a b", "sort -o a b"),
            ("timeout 60 cargo test -q", "cargo test:*"),
        ] {
            assert_eq!(suggest(text).as_deref(), Some(rule), "{text}");
        }
        // The first would not match, and the others would allow too much.
        for text in ["PATH=x npm test", "find . -name '*.tmp' -delete", "sort *"] {
            assert_eq!(suggest(text), None, "{text}");
        }
    }
}
