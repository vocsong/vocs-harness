//! `grep` and `glob`, built on ripgrep's libraries. Both respect ignore files.

use std::{
    fs::Metadata,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    time::SystemTime,
};

use async_trait::async_trait;
use grep_matcher::LineTerminator;
use grep_regex::RegexMatcherBuilder;
use grep_searcher::{
    BinaryDetection, Searcher, SearcherBuilder, Sink, SinkContext, SinkContextKind, SinkMatch,
};
use ignore::{WalkBuilder, WalkState, overrides::OverrideBuilder};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

use super::{
    Tool, ToolContext, ToolOutput,
    output::{MAX_BYTES, head},
    parse, text_arg,
};
use crate::{
    paths,
    permissions::Access,
    types::ToolSpec,
    util::{ellipsize, lock, plural},
};

const MAX_LINE: usize = 500;
/// Stops a search that finds far more than anyone could use.
const ENOUGH: usize = 20_000;

type Hidden = Arc<dyn Fn(&Path, &Path) -> bool + Send + Sync>;

/// The folder to search and the pattern below it. A pattern can start with a path of its own.
fn split_glob(cwd: &Path, path: Option<&str>, pattern: &str) -> (PathBuf, String) {
    let base = path.map_or_else(|| cwd.to_owned(), |path| paths::resolve(cwd, path));
    let pattern = pattern.replace('\\', "/");
    let pattern = pattern.strip_prefix("./").unwrap_or(&pattern);
    let has_root = pattern.starts_with(['/', '~'])
        || pattern.starts_with("../")
        || pattern.as_bytes().get(1) == Some(&b':');
    if !has_root {
        return (base, pattern.to_owned());
    }
    let special = pattern.find(['*', '?', '[', '{']).unwrap_or(pattern.len());
    let cut = pattern[..special].rfind('/').map_or(0, |at| at + 1);
    (paths::resolve(&base, &pattern[..cut]), pattern[cut..].to_owned())
}

/// Visits every file below `root` that is not ignored, on several threads, and also links, pipes
/// and the like. Returns how many the rules of the user keep out of it: about these, nothing is
/// said but that they are there.
fn walk(
    root: &Path,
    pattern: Option<&str>,
    cancel: &CancellationToken,
    hidden: &Hidden,
    visit: impl Fn(&Path, &Metadata) -> bool + Send + Sync,
) -> Result<usize, String> {
    let mut builder = WalkBuilder::new(root);
    builder
        .hidden(false)
        .require_git(false)
        .filter_entry(|entry| entry.depth() == 0 || entry.file_name() != ".git");
    if let Some(pattern) = pattern {
        let mut overrides = OverrideBuilder::new(root);
        // Names on Windows and macOS do not depend on case.
        let _ = overrides.case_insensitive(!cfg!(target_os = "linux"));
        overrides.add(pattern).map_err(|error| error.to_string())?;
        builder.overrides(overrides.build().map_err(|error| error.to_string())?);
    }
    // A rule for a folder counts as well if somebody comes there through a link.
    let real = paths::real_path(root);
    let is_hidden = |path: &Path| {
        let target =
            path.strip_prefix(root).map_or_else(|_| path.to_owned(), |rest| real.join(rest));
        hidden(path, root) || (real != root && hidden(&target, &real))
    };
    let left_out = AtomicUsize::new(0);
    builder.build_parallel().run(|| {
        Box::new(|entry| {
            if cancel.is_cancelled() {
                return WalkState::Quit;
            }
            let Ok(entry) = entry else { return WalkState::Continue };
            let path = entry.path();
            // Whoever names a link means what is behind it. Others are not followed.
            let data =
                if entry.depth() == 0 { path.metadata().ok() } else { entry.metadata().ok() };
            let Some(data) = data.filter(|data| !data.is_dir()) else { return WalkState::Continue };
            if is_hidden(path) {
                left_out.fetch_add(1, Ordering::Relaxed);
                return WalkState::Continue;
            }
            if visit(path, &data) { WalkState::Continue } else { WalkState::Quit }
        })
    });
    Ok(left_out.into_inner())
}

fn missing(path: &Path, cwd: &Path) -> Option<ToolOutput> {
    (!path.exists())
        .then(|| ToolOutput::error(format!("{} does not exist.", paths::display(path, cwd))))
}

/// Runs a search on a thread of its own, because it can take a while.
async fn in_background(work: impl FnOnce() -> Result<Hits, String> + Send + 'static) -> ToolOutput {
    match tokio::task::spawn_blocking(work).await {
        Ok(Ok(hits)) => ToolOutput::text(hits.text).with_summary(hits.summary),
        Ok(Err(error)) => ToolOutput::error(error),
        Err(error) => ToolOutput::error(format!("The search failed: {error}")),
    }
}

/// What a search found, for the model and in a few words for people.
struct Hits {
    text: String,
    summary: String,
}

/// "12 files", or "more than 10000 files" if the search ended early.
fn count(found: usize, unit: &str) -> String {
    let at_least = if found >= ENOUGH { "more than " } else { "" };
    format!("{at_least}{}", plural(found, unit))
}

/// Adds what is missing to a list that was cut to `limit`.
fn finish(lines: Vec<String>, shown: usize, found: usize, unit: &str, advice: &str) -> String {
    let part = head(&lines.join("\n"), usize::MAX, MAX_BYTES);
    let count = count(found, unit);
    if !part.is_whole() {
        let limit = MAX_BYTES / 1024;
        return format!("{}\n\n[Cut at {limit} KB. There are {count}. {advice}]", part.text);
    }
    if shown < found {
        return format!("{}\n\n[Showing {shown} of {count}. {advice}]", part.text);
    }
    part.text
}

/// Says that there is more, but not where.
fn left_out_note(count: usize) -> String {
    match count {
        0 => String::new(),
        count => format!(
            "\n\n[{} left out, because the user's permission rules cover {}.]",
            plural(count, "more file"),
            if count == 1 { "it" } else { "them" }
        ),
    }
}

// grep -------------------------------------------------------------------------------------------

pub struct Grep;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", default)]
#[derive(Default)]
struct GrepArgs {
    pattern: String,
    path: Option<String>,
    glob: Option<String>,
    ignore_case: bool,
    literal: bool,
    multiline: bool,
    context: usize,
    files_only: bool,
    limit: Option<usize>,
}

#[async_trait]
impl Tool for Grep {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "grep".into(),
            description: "Searches the contents of files with a regular expression (Rust syntax, as in ripgrep). Skips links, binary files and what .gitignore excludes. Each match is a line `path:number: text`. Use this instead of grep or rg in the shell.".into(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "pattern": {"type": "string"},
                    "path": {"type": "string", "description": "The file or folder to search, by default the working directory"},
                    "glob": {"type": "string", "description": "Only search files that match, for example *.ts or src/**/*.rs"},
                    "ignoreCase": {"type": "boolean"},
                    "literal": {"type": "boolean", "description": "Take the pattern as plain text"},
                    "multiline": {"type": "boolean", "description": "Let the pattern match across lines"},
                    "context": {"type": "integer", "minimum": 0, "maximum": 50, "description": "How many lines to show around each match"},
                    "filesOnly": {"type": "boolean", "description": "Only list the files that match"},
                    "limit": {"type": "integer", "minimum": 1, "description": "The most matches to show, 100 by default"},
                },
                "required": ["pattern"],
                "additionalProperties": false,
            }),
        }
    }

    fn access(&self, input: &Value, cwd: &Path) -> Result<Access, String> {
        Ok(Access::Read(vec![search_root(input, cwd)]))
    }

    fn title(&self, input: &Value, cwd: &Path) -> String {
        let mut title = text_arg(input, "pattern").to_owned();
        for (name, word) in [("path", "in"), ("glob", "in")] {
            let value = text_arg(input, name);
            if !value.is_empty() {
                let value = if name == "path" {
                    paths::display(&paths::resolve(cwd, value), cwd)
                } else {
                    value.to_owned()
                };
                title.push_str(&format!(" {word} {value}"));
            }
        }
        title
    }

    async fn run(&self, input: Value, cx: &ToolContext) -> ToolOutput {
        let root = search_root(&input, &cx.cwd);
        let args: GrepArgs = match parse(input) {
            Ok(args) => args,
            Err(error) => return ToolOutput::error(error),
        };
        if let Some(error) = missing(&root, &cx.cwd) {
            return error;
        }
        let (cwd, cancel, hidden) = (cx.cwd.clone(), cx.cancel.clone(), cx.hidden.clone());
        in_background(move || grep(&args, &root, &cwd, &cancel, &hidden)).await
    }
}

fn search_root(input: &Value, cwd: &Path) -> PathBuf {
    match text_arg(input, "path") {
        "" => cwd.to_owned(),
        path => paths::resolve(cwd, path),
    }
}

struct FileHits {
    path: PathBuf,
    matches: usize,
    /// Each match with its context, ready to print.
    chunks: Vec<Vec<String>>,
}

fn grep(
    args: &GrepArgs,
    root: &Path,
    cwd: &Path,
    cancel: &CancellationToken,
    hidden: &Hidden,
) -> Result<Hits, String> {
    let matcher = RegexMatcherBuilder::new()
        .case_insensitive(args.ignore_case)
        .fixed_strings(args.literal)
        .multi_line(true)
        .dot_matches_new_line(args.multiline)
        .crlf(true)
        .line_terminator(if args.multiline { None } else { Some(b'\n') })
        .build(&args.pattern)
        .map_err(|error| format!("The pattern is not valid: {error}"))?;
    let limit = args.limit.unwrap_or(100);
    let hits: Mutex<Vec<FileHits>> = Mutex::default();
    let total = AtomicUsize::new(0);
    let unreadable = AtomicUsize::new(0);
    let left_out = walk(root, args.glob.as_deref(), cancel, hidden, |path, data| {
        // A pipe would wait for somebody to write.
        if !data.is_file() {
            return true;
        }
        let mut searcher = SearcherBuilder::new()
            .binary_detection(BinaryDetection::quit(b'\0'))
            .line_number(true)
            .line_terminator(LineTerminator::byte(b'\n'))
            .multi_line(args.multiline)
            .before_context(args.context)
            .after_context(args.context)
            .build();
        let mut found = Found {
            name: paths::display(path, cwd),
            limit,
            quit_early: args.files_only,
            matches: 0,
            chunks: Vec::new(),
            open: false,
        };
        if searcher.search_path(&matcher, path, &mut found).is_err() {
            unreadable.fetch_add(1, Ordering::Relaxed);
        }
        if found.matches == 0 {
            return true;
        }
        let count = if args.files_only { 1 } else { found.matches };
        lock(&hits).push(FileHits { path: path.to_owned(), matches: count, chunks: found.chunks });
        total.fetch_add(count, Ordering::Relaxed) + count < ENOUGH
    })?;
    let mut hits = hits.into_inner().unwrap_or_default();
    let note = left_out_note(left_out);
    if hits.is_empty() {
        let mut text = match unreadable.into_inner() {
            0 => "No matches.".into(),
            count => format!("No matches. {} could not be read.", plural(count, "file")),
        };
        text.push_str(&note);
        return Ok(Hits { text, summary: "no matches".into() });
    }
    hits.sort_by(|a, b| a.path.cmp(&b.path));
    let found = hits.iter().map(|hit| hit.matches).sum();
    if args.files_only {
        let lines: Vec<String> =
            hits.iter().take(limit).map(|hit| paths::display(&hit.path, cwd)).collect();
        let shown = lines.len();
        let text = finish(lines, shown, found, "file", "Narrow the search or raise limit.");
        return Ok(Hits { text: text + &note, summary: count(found, "file") });
    }
    let summary = format!("{} in {}", count(found, "match"), plural(hits.len(), "file"));
    let chunks: Vec<Vec<String>> =
        hits.into_iter().flat_map(|hit| hit.chunks).take(limit).collect();
    let shown = chunks.len();
    let separator = if args.context > 0 { "\n--\n" } else { "\n" };
    let text: Vec<String> = chunks.into_iter().map(|chunk| chunk.join("\n")).collect();
    let text = vec![text.join(separator)];
    let text = finish(text, shown, found, "match", "Narrow the search or raise limit.");
    Ok(Hits { text: text + &note, summary })
}

/// Collects the matches in one file.
struct Found {
    name: String,
    limit: usize,
    quit_early: bool,
    matches: usize,
    chunks: Vec<Vec<String>>,
    /// The last chunk can still get more lines.
    open: bool,
}

impl Found {
    fn add(&mut self, separator: char, number: Option<u64>, bytes: &[u8], is_match: bool) {
        if self.chunks.len() > self.limit {
            return;
        }
        let text = String::from_utf8_lossy(bytes);
        let first = number.unwrap_or(0);
        let lines: Vec<String> = text
            .lines()
            .zip(first..)
            .map(|(line, number)| {
                format!("{}{separator}{number}{separator} {}", self.name, ellipsize(line, MAX_LINE))
            })
            .collect();
        // With context, matches that are close together share one chunk.
        match self.chunks.last_mut() {
            Some(chunk) if self.open => chunk.extend(lines),
            _ => self.chunks.push(lines),
        }
        self.open |= !is_match || self.open;
    }
}

impl Sink for Found {
    type Error = std::io::Error;

    fn matched(&mut self, searcher: &Searcher, found: &SinkMatch<'_>) -> std::io::Result<bool> {
        self.matches += 1;
        if self.quit_early {
            return Ok(false);
        }
        self.add(':', found.line_number(), found.bytes(), true);
        self.open = searcher.after_context() > 0;
        Ok(true)
    }

    fn context(&mut self, _: &Searcher, context: &SinkContext<'_>) -> std::io::Result<bool> {
        if *context.kind() == SinkContextKind::Other {
            return Ok(true);
        }
        self.add('-', context.line_number(), context.bytes(), false);
        self.open = true;
        Ok(true)
    }

    fn context_break(&mut self, _: &Searcher) -> std::io::Result<bool> {
        self.open = false;
        Ok(true)
    }

    fn binary_data(&mut self, _: &Searcher, _: u64) -> std::io::Result<bool> {
        self.matches = 0;
        self.chunks.clear();
        Ok(false)
    }
}

// glob -------------------------------------------------------------------------------------------

pub struct Glob;

#[derive(Deserialize)]
struct GlobArgs {
    pattern: String,
    #[serde(default)]
    path: Option<String>,
    #[serde(default)]
    limit: Option<usize>,
}

#[async_trait]
impl Tool for Glob {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "glob".into(),
            description: "Finds files by name, most recently changed first. A pattern without a slash, such as *.md, matches in every folder; src/**/*.ts matches below src. Skips what .gitignore excludes. Use this instead of find or ls -R in the shell.".into(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "pattern": {"type": "string"},
                    "path": {"type": "string", "description": "The folder to search, by default the working directory"},
                    "limit": {"type": "integer", "minimum": 1, "description": "The most files to list, 300 by default"},
                },
                "required": ["pattern"],
                "additionalProperties": false,
            }),
        }
    }

    fn access(&self, input: &Value, cwd: &Path) -> Result<Access, String> {
        let path = input.get("path").and_then(Value::as_str);
        Ok(Access::Read(vec![split_glob(cwd, path, text_arg(input, "pattern")).0]))
    }

    fn title(&self, input: &Value, _: &Path) -> String {
        match text_arg(input, "path") {
            "" => text_arg(input, "pattern").to_owned(),
            path => format!("{} in {path}", text_arg(input, "pattern")),
        }
    }

    async fn run(&self, input: Value, cx: &ToolContext) -> ToolOutput {
        let args: GlobArgs = match parse(input) {
            Ok(args) => args,
            Err(error) => return ToolOutput::error(error),
        };
        let (root, pattern) = split_glob(&cx.cwd, args.path.as_deref(), &args.pattern);
        if let Some(error) = missing(&root, &cx.cwd) {
            return error;
        }
        let limit = args.limit.unwrap_or(300);
        let (cwd, cancel, hidden) = (cx.cwd.clone(), cx.cancel.clone(), cx.hidden.clone());
        in_background(move || {
            let files: Mutex<Vec<(SystemTime, PathBuf)>> = Mutex::default();
            let left_out = walk(&root, Some(&pattern), &cancel, &hidden, |path, data| {
                let modified = data.modified().unwrap_or(SystemTime::UNIX_EPOCH);
                let mut files = lock(&files);
                files.push((modified, path.to_owned()));
                files.len() < ENOUGH
            })?;
            let mut files = files.into_inner().unwrap_or_default();
            let note = left_out_note(left_out);
            if files.is_empty() {
                let text = format!("No files match.{note}");
                return Ok(Hits { text, summary: "no files".into() });
            }
            files.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
            let lines: Vec<String> =
                files.iter().take(limit).map(|(_, path)| paths::display(path, &cwd)).collect();
            let (shown, found) = (lines.len(), files.len());
            let advice = "Use a narrower pattern or raise limit.";
            let text = finish(lines, shown, found, "file", advice);
            Ok(Hits { text: text + &note, summary: count(found, "file") })
        })
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tools::testing::{Fixture, fixture};

    fn project() -> Fixture {
        let f = fixture();
        f.write("src/a.rs", "fn one() {}\nfn two() {}\n// end\n");
        f.write("src/deep/b.rs", "fn one() {}\r\n");
        f.write("notes.md", "one\n");
        f.write("target/c.rs", "fn one() {}\n");
        f.write(".gitignore", "target/\n");
        f.write(".git/config", "one");
        f.write("data.bin", b"one\0two");
        f
    }

    #[tokio::test]
    async fn grep_finds_lines_in_a_stable_order() {
        let f = project();
        let output = f.run(&Grep, json!({"pattern": "one"})).await.plain();
        assert_eq!(
            output,
            "notes.md:1: one\nsrc/a.rs:1: fn one() {}\nsrc/deep/b.rs:1: fn one() {}"
        );
        let output = f.run(&Grep, json!({"pattern": "ONE", "ignoreCase": true, "glob": "*.md"}));
        assert_eq!(output.await.plain(), "notes.md:1: one");
        let output =
            f.run(&Grep, json!({"pattern": "one() {", "literal": true, "path": "src/deep"}));
        assert_eq!(output.await.plain(), "src/deep/b.rs:1: fn one() {}");
        let output = f.run(&Grep, json!({"pattern": "one", "filesOnly": true, "path": "src"}));
        assert_eq!(output.await.plain(), "src/a.rs\nsrc/deep/b.rs");
        assert_eq!(f.run(&Grep, json!({"pattern": "zzz"})).await.plain(), "No matches.");
        assert!(f.run(&Grep, json!({"pattern": "("})).await.is_error);
        assert!(f.run(&Grep, json!({"pattern": "x", "path": "nope"})).await.is_error);
    }

    #[tokio::test]
    async fn grep_shows_context_and_multiline_matches() {
        let f = project();
        let input = json!({"pattern": "two", "context": 1, "path": "src/a.rs"});
        assert_eq!(
            f.run(&Grep, input).await.plain(),
            "src/a.rs-1- fn one() {}\nsrc/a.rs:2: fn two() {}\nsrc/a.rs-3- // end"
        );
        let input = json!({"pattern": "one.*two", "multiline": true, "path": "src/a.rs"});
        assert_eq!(
            f.run(&Grep, input).await.plain(),
            "src/a.rs:1: fn one() {}\nsrc/a.rs:2: fn two() {}"
        );
    }

    #[tokio::test]
    async fn grep_says_when_it_leaves_something_out() {
        let f = fixture();
        f.write("a", "x\n".repeat(150));
        f.write("b", format!("y{}\n", "z".repeat(1000)));
        let output = f.run(&Grep, json!({"pattern": "x"})).await.plain();
        assert!(
            output.ends_with(
                "a:100: x\n\n[Showing 100 of 150 matches. Narrow the search or raise limit.]"
            ),
            "{output}"
        );
        let long = f.run(&Grep, json!({"pattern": "^y"})).await.plain();
        assert!(long.chars().count() < 520, "{long}");
    }

    #[tokio::test]
    async fn files_that_a_rule_covers_are_left_out() {
        let mut f = project();
        let cwd = f.cx.cwd.clone();
        f.cx.hidden = Arc::new(move |path, root| root == cwd && path.ends_with("notes.md"));
        let note = "[1 more file left out, because the user's permission rules cover it.]";
        let output = f.run(&Grep, json!({"pattern": "one"})).await.plain();
        assert!(!output.contains("notes.md") && output.ends_with(note), "{output}");
        let output = f.run(&Glob, json!({"pattern": "*.md"})).await.plain();
        assert_eq!(output, format!("No files match.\n\n{note}"));
        // The same without a match in it, so that the note does not tell what is in there.
        let output = f.run(&Grep, json!({"pattern": "two"})).await.plain();
        assert_eq!(output, format!("src/a.rs:2: fn two() {{}}\n\n{note}"));
        let output = f.run(&Grep, json!({"pattern": "two", "glob": "*.rs"})).await.plain();
        assert_eq!(output, "src/a.rs:2: fn two() {}");
        let output = f.run(&Grep, json!({"pattern": "one", "path": "notes.md"})).await.plain();
        assert_eq!(output, "notes.md:1: one");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn links_and_pipes_are_not_searched() {
        use std::os::unix::fs::symlink;

        let mut f = fixture();
        let outside = tempfile::tempdir().unwrap();
        std::fs::write(outside.path().join("x"), "secret\n").unwrap();
        f.write("data/x", "secret\n");
        f.write("a", "secret\n");
        let cwd = f.cx.cwd.clone();
        symlink(outside.path().join("x"), cwd.join("out")).unwrap();
        symlink(outside.path(), cwd.join("outside")).unwrap();
        symlink("data/x", cwd.join("in")).unwrap();
        symlink("data", cwd.join("folder")).unwrap();
        let pipe = std::ffi::CString::new(cwd.join("pipe").to_str().unwrap()).unwrap();
        // SAFETY: the path is a string that ends with a zero.
        assert_eq!(unsafe { libc::mkfifo(pipe.as_ptr(), 0o600) }, 0);
        let output = f.run(&Grep, json!({"pattern": "secret"})).await.plain();
        assert_eq!(output, "a:1: secret\ndata/x:1: secret");
        let output = f.run(&Grep, json!({"pattern": "secret", "path": "pipe"})).await.plain();
        assert_eq!(output, "No matches.");
        // Whoever names a link means what is behind it.
        let output = f.run(&Grep, json!({"pattern": "secret", "path": "in"})).await.plain();
        assert_eq!(output, "in:1: secret");

        // A rule for the folder also counts there.
        let covered = paths::real_path(&cwd).join("data/x");
        f.cx.hidden = Arc::new(move |path, _| path == covered);
        let output = f.run(&Grep, json!({"pattern": "secret", "path": "folder"})).await.plain();
        assert!(output.starts_with("No matches.\n\n[1 more file left out"), "{output}");
    }

    #[tokio::test]
    async fn glob_lists_the_newest_first() {
        let f = project();
        let old = SystemTime::now() - std::time::Duration::from_secs(1000);
        let file = std::fs::File::options().append(true).open(f.cx.cwd.join("src/a.rs")).unwrap();
        file.set_modified(old).unwrap();
        let output = f.run(&Glob, json!({"pattern": "*.rs"})).await.plain();
        assert_eq!(output, "src/deep/b.rs\nsrc/a.rs");
        let output = f.run(&Glob, json!({"pattern": "src/*.rs"})).await.plain();
        assert_eq!(output, "src/a.rs");
        let absolute = format!("{}/src/**/*.rs", f.cx.cwd.display());
        assert_eq!(f.run(&Glob, json!({"pattern": absolute})).await.plain().lines().count(), 2);
        let output = f.run(&Glob, json!({"pattern": "*.rs", "limit": 1})).await.plain();
        assert!(output.contains("[Showing 1 of 2 files."), "{output}");
    }
}
