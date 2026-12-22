//! Colors for code. It knows words, strings, comments and numbers, which is enough to find one's
//! way around, and it never needs to see more than one line at a time.

use super::text::{Color, DIM, GOOD, Line, PLAIN, Style};

const WORD: Style = PLAIN.color(Color::Magenta);
const NUMBER: Style = PLAIN.color(Color::Cyan);
const KEY: Style = PLAIN.color(Color::Cyan);

struct Language {
    /// The names and file endings that it goes by.
    names: &'static str,
    words: &'static str,
    /// What begins a comment up to the end of the line.
    comments: &'static [&'static str],
    /// What begins and ends a comment over several lines.
    block: Option<(&'static str, &'static str)>,
    /// The characters that begin and end a string within a line.
    quotes: &'static [char],
    /// What begins and ends a string over several lines.
    long: &'static [&'static str],
    kind: Kind,
}

#[derive(Clone, Copy, PartialEq)]
enum Kind {
    Code,
    /// An apostrophe can also begin a lifetime.
    Rust,
    /// Words do not depend on upper and lower case.
    Caseless,
    /// Names in front of a colon or an equals sign.
    Data,
    Markup,
    Diff,
}

const C_WORDS: &str = "abstract alignas alignof and as assert async auto await base bool boolean break byte case catch char class concept const constexpr continue data decltype default defer delegate delete do double else enum event explicit export extends extern false final finally fixed float fn for foreach friend from fun func function get go goto guard if implements import in init inline instanceof int interface internal is lateinit let lock long match mutable namespace native new nil noexcept null nullptr object of open operator or out override package params private protected protocol public readonly record ref register reified repeat requires return sealed select self set short signed sizeof static string struct super suspend switch synchronized template this throw throws trait transient true try type typedef typename typeof uint ulong union unowned unsafe unsigned use using val var virtual void volatile weak when where while with yield";

const LANGUAGES: &[Language] = &[
    Language {
        names: "rust rs",
        words: "Err None Ok Self Some as async await break const continue crate dyn else enum extern false fn for if impl in let loop match mod move mut pub ref return self static struct super trait true type unsafe use where while",
        comments: &["//"],
        block: Some(("/*", "*/")),
        quotes: &['"', '\''],
        long: &[],
        kind: Kind::Rust,
    },
    Language {
        names: "javascript js jsx mjs cjs typescript ts tsx mts cts",
        words: "abstract any as async await boolean break case catch class const continue debugger declare default delete do else enum export extends false finally for from function get if implements import in infer instanceof interface is keyof let namespace never new null number of private protected public readonly return satisfies set static string super switch this throw true try type typeof undefined unknown var void while with yield",
        comments: &["//"],
        block: Some(("/*", "*/")),
        quotes: &['"', '\''],
        long: &["`"],
        kind: Kind::Code,
    },
    Language {
        names: "python py pyi python3",
        words: "False None True and as assert async await break case class continue def del elif else except finally for from global if import in is lambda match nonlocal not or pass raise return self try while with yield",
        comments: &["#"],
        block: None,
        quotes: &['"', '\''],
        long: &["\"\"\"", "'''"],
        kind: Kind::Code,
    },
    Language {
        names: "go golang",
        words: "break case chan const continue default defer else fallthrough false for func go goto if import interface map nil package range return select struct switch true type var",
        comments: &["//"],
        block: Some(("/*", "*/")),
        quotes: &['"', '\''],
        long: &["`"],
        kind: Kind::Code,
    },
    Language {
        names: "c h cc cpp cxx c++ hpp hh cs csharp c# java kotlin kt kts swift scala dart php groovy gradle objc m proto zig glsl hlsl wgsl solidity sol",
        words: C_WORDS,
        comments: &["//"],
        block: Some(("/*", "*/")),
        quotes: &['"', '\''],
        long: &["\"\"\""],
        kind: Kind::Code,
    },
    Language {
        names: "bash sh shell zsh console fish ksh dockerfile docker makefile make mk",
        words: "ADD ARG CMD COPY ENTRYPOINT ENV EXPOSE FROM RUN USER WORKDIR case cd do done echo elif else esac exit export fi for function if in local return set shift source then unset until while",
        comments: &["#"],
        block: None,
        quotes: &['"', '\''],
        long: &[],
        kind: Kind::Code,
    },
    Language {
        names: "powershell ps1 pwsh psm1",
        words: "begin break catch class continue do dynamicparam else elseif end exit filter finally for foreach function if in param process return switch throw trap try until using while",
        comments: &["#"],
        block: Some(("<#", "#>")),
        quotes: &['"', '\''],
        long: &[],
        kind: Kind::Caseless,
    },
    Language {
        names: "sql psql mysql sqlite",
        words: "add all alter and as asc begin between by case cast check column commit constraint create cross default delete desc distinct drop else end exists false foreign from full group having if in index inner insert into is join key left like limit not null offset on or order outer over partition primary references returning right rollback select set table then transaction true union unique update using values view when where window with",
        comments: &["--"],
        block: Some(("/*", "*/")),
        quotes: &['"', '\''],
        long: &[],
        kind: Kind::Caseless,
    },
    Language {
        names: "ruby rb elixir ex exs crystal cr",
        words: "alias and begin break case class def defmodule defp do else elsif end ensure false fn for if import in module next nil not or raise redo require rescue retry return self super then true undef unless until use when while with yield",
        comments: &["#"],
        block: None,
        quotes: &['"', '\''],
        long: &["\"\"\""],
        kind: Kind::Code,
    },
    Language {
        names: "lua haskell hs elm",
        words: "and as break case class data deriving do else elseif end false for function goto if import in infixl infixr instance let local module newtype nil not of or qualified repeat return then true type until where while",
        comments: &["--"],
        block: None,
        quotes: &['"'],
        long: &[],
        kind: Kind::Code,
    },
    Language {
        names: "json jsonc json5 jsonl",
        words: "false null true",
        comments: &["//"],
        block: Some(("/*", "*/")),
        quotes: &['"'],
        long: &[],
        kind: Kind::Data,
    },
    Language {
        names: "yaml yml toml ini cfg conf properties env dotenv editorconfig",
        words: "false no null off on true yes",
        comments: &["#"],
        block: None,
        quotes: &['"', '\''],
        long: &["\"\"\""],
        kind: Kind::Data,
    },
    Language {
        names: "css scss sass less",
        words: "import include media mixin important",
        comments: &[],
        block: Some(("/*", "*/")),
        quotes: &['"', '\''],
        long: &[],
        kind: Kind::Data,
    },
    Language {
        names: "html htm xml svg vue svelte xhtml xaml plist csproj",
        words: "",
        comments: &[],
        block: Some(("<!--", "-->")),
        quotes: &['"'],
        long: &[],
        kind: Kind::Markup,
    },
    Language {
        names: "diff patch",
        words: "",
        comments: &[],
        block: None,
        quotes: &[],
        long: &[],
        kind: Kind::Diff,
    },
];

/// Colors the lines of one file or code block, from the top.
pub struct Highlighter {
    language: Option<&'static Language>,
    /// What ends the comment or string that began on an earlier line.
    open: Option<(&'static str, Style)>,
}

impl Highlighter {
    /// `name` is what follows the fence of a code block, or a file name.
    pub fn new(name: &str) -> Self {
        let name = name.trim().split([' ', ',', '{']).next().unwrap_or_default();
        let end = name.rsplit(['.', '/', '\\']).next().unwrap_or_default().to_lowercase();
        let known = |language: &&Language| language.names.split(' ').any(|name| name == end);
        Self { language: LANGUAGES.iter().find(known), open: None }
    }

    pub fn line(&mut self, text: &str) -> Line {
        let Some(language) = self.language else { return Line::from(text) };
        if language.kind == Kind::Diff {
            return Line::new(text, diff_style(text));
        }
        let mut line = Line::default();
        let mut rest = text;
        // The last character, because some things only count at the start of a word.
        let mut before = ' ';
        while !rest.is_empty() {
            let (length, style) = match self.open {
                Some((end, style)) => match rest.find(end) {
                    Some(at) => {
                        self.open = None;
                        (at + end.len(), style)
                    }
                    None => (rest.len(), style),
                },
                None => self.next(language, rest, before),
            };
            let (part, others) = rest.split_at(length);
            line.push(part, style);
            before = part.chars().next_back().unwrap_or(' ');
            rest = others;
        }
        line
    }

    /// The length and style of what comes next.
    fn next(&mut self, language: &'static Language, rest: &str, before: char) -> (usize, Style) {
        let starts_word = !before.is_alphanumeric() && before != '_';
        if let Some((begin, end)) = language.block
            && rest.starts_with(begin)
        {
            return self.begin(rest, begin, end, DIM);
        }
        // `$#` and `a#b` are no comments, and neither is `https://`.
        let comments = |mark: &&str| {
            rest.starts_with(*mark) && !(before.is_alphanumeric() || matches!(before, '$' | ':'))
        };
        if language.comments.iter().any(comments) {
            return (rest.len(), DIM);
        }
        if let Some(mark) = language.long.iter().find(|mark| rest.starts_with(**mark)) {
            return self.begin(rest, mark, mark, GOOD);
        }
        let first = rest.chars().next().unwrap_or(' ');
        if language.quotes.contains(&first) {
            let lifetime = language.kind == Kind::Rust
                && first == '\''
                && !rest.starts_with("'\\")
                && rest.chars().nth(2) != Some('\'');
            if lifetime {
                let name = |c: char| c.is_alphanumeric() || c == '_';
                let end = rest[1..].find(|c| !name(c)).map_or(rest.len(), |at| at + 1);
                return (end, PLAIN);
            }
            return match closing(rest, first) {
                Some(end) if language.kind == Kind::Data && is_key(&rest[end..]) => (end, KEY),
                Some(end) => (end, GOOD),
                None => (first.len_utf8(), PLAIN),
            };
        }
        if first.is_ascii_digit() && starts_word {
            let number = |c: char| c.is_ascii_alphanumeric() || matches!(c, '_' | '.');
            return (rest.find(|c| !number(c)).unwrap_or(rest.len()), NUMBER);
        }
        if language.kind == Kind::Markup {
            if first == '<' {
                let tag = |c: char| c.is_alphanumeric() || matches!(c, '/' | '-' | ':' | '!' | '?');
                let end = rest[1..].find(|c| !tag(c)).map_or(rest.len(), |at| at + 1);
                return (end, WORD);
            }
            return (first.len_utf8(), if first == '>' { WORD } else { PLAIN });
        }
        if first.is_alphabetic() || first == '_' {
            let dashes = language.kind == Kind::Data;
            let word =
                |c: char| c.is_alphanumeric() || c == '_' || (dashes && matches!(c, '-' | '.'));
            let end = rest.find(|c| !word(c)).unwrap_or(rest.len());
            let style = match &rest[..end] {
                _ if language.kind == Kind::Data && is_key(&rest[end..]) => KEY,
                word if starts_word && is_word(language, word) => WORD,
                _ => PLAIN,
            };
            return (end, style);
        }
        (first.len_utf8(), PLAIN)
    }

    /// Something that can end on a later line.
    fn begin(
        &mut self,
        rest: &str,
        begin: &str,
        end: &'static str,
        style: Style,
    ) -> (usize, Style) {
        match rest[begin.len()..].find(end) {
            Some(at) => (begin.len() + at + end.len(), style),
            None => {
                self.open = Some((end, style));
                (rest.len(), style)
            }
        }
    }
}

fn is_word(language: &Language, word: &str) -> bool {
    match language.kind {
        Kind::Caseless => {
            let word = word.to_lowercase();
            language.words.split(' ').any(|known| known == word)
        }
        _ => language.words.split(' ').any(|known| known == word),
    }
}

/// Whether what follows makes the thing in front of it a name.
fn is_key(rest: &str) -> bool {
    let rest = rest.trim_start();
    rest.starts_with(':') || (rest.starts_with('=') && !rest.starts_with("=="))
}

/// Where a string ends, including its quotes.
fn closing(text: &str, quote: char) -> Option<usize> {
    let mut escaped = false;
    for (at, c) in text.char_indices().skip(1) {
        match c {
            _ if escaped => escaped = false,
            '\\' => escaped = true,
            c if c == quote => return Some(at + c.len_utf8()),
            _ => {}
        }
    }
    None
}

/// The style of a line in a diff.
pub fn diff_style(line: &str) -> Style {
    match line.as_bytes().first() {
        Some(b'+') => GOOD,
        Some(b'-') => PLAIN.color(Color::Red),
        Some(b'@') => PLAIN.color(Color::Cyan),
        _ => PLAIN,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The parts of the lines that have a certain style.
    fn styled(name: &str, text: &str, style: Style) -> Vec<String> {
        let mut highlighter = Highlighter::new(name);
        let lines = text.lines().map(|line| highlighter.line(line));
        let spans = lines.flat_map(|line| line.spans);
        spans.filter(|span| span.style == style).map(|span| span.text).collect()
    }

    #[test]
    fn code_keeps_its_text() {
        let code =
            "fn main() {\n    let a: &'static str = \"b\\\"c\"; // d\n    /* e\n f */ 0x1f\n}";
        for name in ["rust", "src/main.rs", "ts", "python", "yaml", "html", "sql", "nothing"] {
            let mut highlighter = Highlighter::new(name);
            let lines: Vec<String> =
                code.lines().map(|line| highlighter.line(line).text()).collect();
            assert_eq!(lines.join("\n"), code, "{name}");
        }
        assert_eq!(styled("rust", code, WORD), ["fn", "let"]);
        assert_eq!(styled("rust", code, GOOD), ["\"b\\\"c\""]);
        assert_eq!(styled("rust", code, DIM), ["// d", "/* e", " f */"]);
        assert_eq!(styled("rust", code, NUMBER), ["0x1f"]);
    }

    #[test]
    fn languages_differ() {
        assert_eq!(styled("sh", "echo $# 'a' # b", DIM), ["# b"]);
        assert_eq!(styled("js", "fetch(`http://x\n${y}`) // z", GOOD), ["`http://x", "${y}`"]);
        assert_eq!(styled("json", "{\"a\": \"b\", \"c\": true}", KEY), ["\"a\"", "\"c\""]);
        assert_eq!(styled("yaml", "some-key: 1 # x\n- a.b: no", KEY), ["some-key", "1", "a.b"]);
        assert_eq!(styled("SQL", "SELECT a from b", WORD), ["SELECT", "from"]);
        assert_eq!(styled("html", "<a href=\"b\">c</a>", WORD), ["<a", ">", "</a>"]);
        assert_eq!(styled("diff", "+a\n b\n-c", GOOD), ["+a"]);
        assert_eq!(styled("rust,ignore", "fn", WORD), ["fn"]);
        let lifetimes = "f<'a>(x: &'a str, y: '\"', z: '\\'')";
        assert_eq!(styled("rs", lifetimes, GOOD), ["'\"'", "'\\''"]);
    }
}
