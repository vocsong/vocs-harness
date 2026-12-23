//! Completion of commands and file names in the field.

use std::{
    ops::Range,
    path::Path,
    time::{Duration, Instant},
};

use super::text::{ACCENT, DIM, Line, PLAIN, tidy, width as width_of};
use crate::{paths, provider::catalog::ends_with_words};

/// How many entries are visible at once, and how many there can be.
const ROWS: usize = 8;
const MAX: usize = 50;

/// Limits for looking at the files of a folder, which can be somebody's whole home.
const MAX_FILES: usize = 50_000;
const MAX_TIME: Duration = Duration::from_secs(3);

#[derive(Debug, Clone, PartialEq)]
pub struct Item {
    /// What takes the place of what was written.
    pub text: String,
    pub label: String,
    pub detail: String,
}

impl Item {
    pub fn new(text: impl Into<String>, detail: impl Into<String>) -> Self {
        let text = text.into();
        Self { label: text.clone(), text, detail: detail.into() }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Kind {
    Command,
    /// What follows after a command.
    Argument,
    File,
}

pub struct Popup {
    pub kind: Kind,
    /// The part of the text that a choice replaces.
    pub range: Range<usize>,
    pub items: Vec<Item>,
    pub at: usize,
}

impl Popup {
    fn new(kind: Kind, range: Range<usize>, items: Vec<Item>) -> Option<Self> {
        (!items.is_empty()).then_some(Self { kind, range, items, at: 0 })
    }

    pub fn move_by(&mut self, by: isize) {
        self.at = (self.at as isize + by).rem_euclid(self.items.len() as isize) as usize;
    }

    pub fn current(&self) -> &Item {
        &self.items[self.at]
    }

    pub fn view(&self, width: usize) -> Vec<Line> {
        let label = |item: &Item| tidy(&item.label);
        let widest = self.items.iter().map(|item| width_of(&label(item))).max().unwrap_or(0);
        let column = widest.min(width * 2 / 3);
        let room = ROWS.min(self.items.len());
        let first = self.at.saturating_sub(room / 2).min(self.items.len() - room);
        let rows = self.items.iter().enumerate().skip(first).take(room);
        rows.map(|(place, item)| {
            let is_current = place == self.at;
            let mut line = Line::new(if is_current { "› " } else { "  " }, ACCENT.bold());
            let name = Line::new(label(item), if is_current { ACCENT } else { PLAIN }).cut(column);
            let gap = column.saturating_sub(name.width()) + 2;
            line.append(name);
            if !item.detail.is_empty() {
                line.push(" ".repeat(gap), PLAIN);
                line.push(tidy(&item.detail).replace('\n', " "), DIM);
            }
            line.cut(width)
        })
        .collect()
    }
}

// Commands ---------------------------------------------------------------------------------------

/// A command that can be completed, with other names for it.
pub struct Command {
    pub name: String,
    pub aliases: Vec<&'static str>,
    pub hint: String,
    pub about: String,
}

/// Completes the name of a command, if the cursor is in one.
pub fn command(text: &str, cursor: usize, commands: &[Command]) -> Option<Popup> {
    let name = text.strip_prefix('/')?;
    let end = 1 + name.find(char::is_whitespace).unwrap_or(name.len());
    if cursor == 0 || cursor > end || text[1..end].contains('/') {
        return None;
    }
    let query = text[1..cursor].to_lowercase();
    let mut found: Vec<(u8, usize)> = commands
        .iter()
        .enumerate()
        .filter_map(|(index, command)| {
            let names =
                std::iter::once(command.name.as_str()).chain(command.aliases.iter().copied());
            let rank = names.filter_map(|name| rank_name(&name.to_lowercase(), &query)).min();
            let mentioned =
                query.len() >= 3 && command.about.to_lowercase().contains(query.as_str());
            rank.or(mentioned.then_some(9)).map(|rank| (rank, index))
        })
        .collect();
    found.sort_unstable();
    let items = found.iter().take(MAX).map(|(_, index)| {
        let command = &commands[*index];
        let mut label = format!("/{}", command.name);
        if !command.hint.is_empty() {
            label.push_str(&format!(" {}", command.hint));
        }
        Item { text: format!("/{}", command.name), label, detail: command.about.clone() }
    });
    Popup::new(Kind::Command, 0..end, items.collect())
}

/// How well a name matches. Less is better.
fn rank_name(name: &str, query: &str) -> Option<u8> {
    let starts_a_word =
        || name.split(['-', '_', ':', '.', '/']).skip(1).any(|word| word.starts_with(query));
    match () {
        () if name == query => Some(0),
        // `claude-opus-5` in `anthropic/claude-opus-5` is more than in `anthropic/claude-opus-5-6`.
        () if ends_with_words(name, query) => Some(1),
        () if name.starts_with(query) => Some(2),
        () if starts_a_word() => Some(3),
        () if name.contains(query) => Some(4),
        () if is_part(name, query) => Some(5),
        () => None,
    }
}

/// Whether all characters of `query` are in `text`, in this order.
fn is_part(text: &str, query: &str) -> bool {
    let mut chars = text.chars();
    query.chars().all(|wanted| chars.any(|c| c == wanted))
}

/// Completes what follows after a command, from a list of possible values.
pub fn argument(text: &str, cursor: usize, values: Vec<Item>) -> Option<Popup> {
    let start = text.find(char::is_whitespace)? + 1;
    let query = text.get(start..cursor)?.trim_start().to_lowercase();
    let mut found: Vec<(u8, usize)> = values
        .iter()
        .enumerate()
        .filter_map(|(index, item)| {
            let detail = item.detail.to_lowercase();
            let rank = rank_name(&item.label.to_lowercase(), &query);
            let is_other_name = !query.is_empty() && detail == query;
            let mentioned = detail.contains(query.as_str()).then_some(9);
            let rank = if is_other_name { Some(0) } else { rank.or(mentioned) };
            rank.map(|rank| (rank, index))
        })
        .collect();
    found.sort_unstable();
    let items = found.iter().take(MAX).map(|(_, index)| values[*index].clone()).collect();
    Popup::new(Kind::Argument, start..text.len(), items)
}

// Files ------------------------------------------------------------------------------------------

/// The files and folders below the working folder, each as it is written and in lower case.
#[derive(Default)]
pub struct Files {
    paths: Vec<(String, String)>,
}

impl Files {
    /// Looks for files, except those that Git ignores.
    pub fn read(cwd: &Path) -> Self {
        let began = Instant::now();
        let mut found = Vec::new();
        let walk = ignore::WalkBuilder::new(cwd)
            .hidden(false)
            .require_git(false)
            .filter_entry(|entry| entry.file_name() != ".git")
            .build();
        for entry in walk.skip(1).flatten() {
            let Ok(path) = entry.path().strip_prefix(cwd) else { continue };
            let mut text = path.to_string_lossy().replace('\\', "/");
            if entry.file_type().is_some_and(|kind| kind.is_dir()) {
                text.push('/');
            }
            found.push(text);
            if found.len() >= MAX_FILES || began.elapsed() > MAX_TIME {
                break;
            }
        }
        // What is at the top comes first.
        let depth = |path: &String| path.trim_end_matches('/').matches('/').count();
        found.sort_by(|a, b| depth(a).cmp(&depth(b)).then_with(|| a.cmp(b)));
        let paths = found.into_iter().map(|path| (path.to_lowercase(), path));
        Self { paths: paths.map(|(lower, path)| (path, lower)).collect() }
    }

    fn search(&self, query: &str) -> Vec<String> {
        let query = query.to_lowercase();
        if query.is_empty() {
            return self.paths.iter().take(MAX).map(|(path, _)| path.clone()).collect();
        }
        let mut found: Vec<(u8, usize, usize)> = self
            .paths
            .iter()
            .enumerate()
            // After a folder, what is in it is meant.
            .filter(|(_, (_, path))| *path != query || !query.ends_with('/'))
            .filter_map(|(index, (_, path))| Some((rank_path(path, &query)?, path.len(), index)))
            .collect();
        let count = found.len().min(MAX);
        if count < found.len() {
            found.select_nth_unstable(count);
        }
        found.truncate(count);
        found.sort_unstable();
        found.into_iter().map(|(.., index)| self.paths[index].0.clone()).collect()
    }
}

fn rank_path(path: &str, query: &str) -> Option<u8> {
    let whole = path.trim_end_matches('/');
    let name = &whole[whole.rfind('/').map_or(0, |at| at + 1)..];
    match () {
        () if name == query || path == query => Some(0),
        () if name.starts_with(query) => Some(1),
        () if path.starts_with(query) => Some(2),
        () if name.contains(query) => Some(3),
        () if path.contains(query) => Some(4),
        () if is_part(name, query) => Some(5),
        () if is_part(path, query) => Some(6),
        () => None,
    }
}

/// The mention `@path` that the cursor is in: where it begins, and the path so far.
pub fn mention(text: &str, cursor: usize) -> Option<(usize, &str)> {
    let before = &text[..cursor];
    let line = before.rfind('\n').map_or(0, |end| end + 1);
    // A quoted path can have spaces.
    if let Some(at) = before[line..].rfind("@\"").map(|at| line + at)
        && !before[at + 2..].contains('"')
    {
        return Some((at, &before[at + 2..]));
    }
    let word = before
        .rfind(char::is_whitespace)
        .map_or(0, |at| at + before[at..].chars().next().map_or(1, char::len_utf8));
    let at = word + before[word..].rfind('@')?;
    // An address like name@example.org is something else.
    let is_mention = before[word..at].chars().all(|c| !c.is_alphanumeric());
    is_mention.then(|| (at, &before[at + 1..]))
}

/// All paths that a text mentions.
pub fn mentions(text: &str) -> Vec<String> {
    let mut found = Vec::new();
    for (at, _) in text.match_indices('@') {
        let before = text[..at].chars().next_back();
        if before.is_some_and(char::is_alphanumeric) {
            continue;
        }
        let rest = &text[at + 1..];
        let path = match rest.strip_prefix('"') {
            Some(rest) => rest.split_once('"').map_or("", |(path, _)| path),
            None => {
                let end = rest.find(char::is_whitespace).unwrap_or(rest.len());
                rest[..end].trim_end_matches([',', '.', ';', ':', '!', '?', ')', ']'])
            }
        };
        if !path.is_empty() {
            found.push(path.to_owned());
        }
    }
    found
}

/// How a path is written in a prompt.
pub fn mentioned(path: &str) -> String {
    if path.contains(char::is_whitespace) { format!("@\"{path}\"") } else { format!("@{path}") }
}

/// Completes a mention.
pub fn file(text: &str, cursor: usize, files: &Files, cwd: &Path) -> Option<Popup> {
    let (start, query) = mention(text, cursor)?;
    let found = if is_place(query) { entries(query, cwd) } else { files.search(query) };
    let items = found.into_iter().map(|path| {
        // After a folder there is more to come.
        let end = if path.ends_with('/') { "" } else { " " };
        let mut written = mentioned(&path);
        if path.ends_with('/') && written.ends_with('"') {
            written.pop();
        }
        Item { text: format!("{written}{end}"), label: path, detail: String::new() }
    });
    let quote = usize::from(text[cursor..].starts_with('"'));
    Popup::new(Kind::File, start..cursor + quote, items.collect())
}

/// Whether a path says itself where it begins, so that it can lead out of the working folder.
fn is_place(query: &str) -> bool {
    let has_drive = query.as_bytes().get(1) == Some(&b':');
    query.starts_with(['/', '\\', '~', '.']) || (cfg!(windows) && has_drive)
}

/// The entries of the folder that a path leads to.
fn entries(query: &str, cwd: &Path) -> Vec<String> {
    let query = query.replace('\\', "/");
    let Some(end) = query.rfind('/') else {
        // Hidden files of the working folder are found like that, too.
        let starts = |name: &String| name.starts_with(&query);
        let up = [".".to_owned(), "..".to_owned(), "~".to_owned()].into_iter();
        let mut found: Vec<String> = up.filter(starts).map(|name| format!("{name}/")).collect();
        found.extend(list(cwd, "", &query));
        return found;
    };
    let (folder, name) = query.split_at(end + 1);
    list(&paths::resolve(cwd, folder), folder, name)
}

fn list(folder: &Path, shown: &str, name: &str) -> Vec<String> {
    let name = name.to_lowercase();
    let mut found: Vec<String> = std::fs::read_dir(folder)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|entry| {
            let own = entry.file_name().to_string_lossy().into_owned();
            let matches = own.to_lowercase().starts_with(&name) && own != ".git";
            let end = if entry.path().is_dir() { "/" } else { "" };
            matches.then(|| format!("{shown}{own}{end}"))
        })
        .collect();
    found.sort_by_key(|path| (!path.ends_with('/'), path.to_lowercase()));
    found.truncate(MAX);
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    fn commands() -> Vec<Command> {
        let command = |name: &str, aliases: &[_], hint: &str, about: &str| Command {
            name: name.into(),
            aliases: aliases.to_vec(),
            hint: hint.into(),
            about: about.into(),
        };
        vec![
            command("model", &[], "[name]", "choose the model"),
            command("mode", &[], "", "choose the permission mode"),
            command("new", &["clear"], "", "start again"),
            command("git:commit", &[], "", "write a commit message"),
        ]
    }

    fn names(popup: Option<Popup>) -> Vec<String> {
        popup.map_or_else(Vec::new, |popup| popup.items.into_iter().map(|item| item.text).collect())
    }

    #[test]
    fn commands_are_found_by_name_and_purpose() {
        let find = |text: &str| names(command(text, text.len(), &commands()));
        assert_eq!(find("/").len(), 4);
        assert_eq!(find("/mod"), ["/model", "/mode"]);
        assert_eq!(find("/mode"), ["/mode", "/model"]);
        assert_eq!(find("/clear"), ["/new"]);
        assert_eq!(find("/com"), ["/git:commit"]);
        assert_eq!(find("/permission"), ["/mode"]);
        assert_eq!(find("/xyz"), Vec::<String>::new());
        assert_eq!(find("/model opus"), Vec::<String>::new());
        assert_eq!(find("/usr/bin"), Vec::<String>::new());
        assert_eq!(find("a /mod"), Vec::<String>::new());
        let popup = command("/mo rest", 2, &commands()).unwrap();
        assert_eq!(popup.range, 0..3);
        let shown: Vec<String> = popup.view(60).iter().map(Line::text).collect();
        assert_eq!(shown[0], "› /model [name]  choose the model");
        assert_eq!(shown[1], "  /mode          choose the permission mode");
    }

    #[test]
    fn values_are_completed_after_a_command() {
        let values = || vec![Item::new("anthropic/claude-opus", "Opus"), Item::new("b/x", "")];
        let popup = argument("/model op", 9, values()).unwrap();
        assert_eq!((popup.range.clone(), popup.items.len()), (7..9, 1));
        assert_eq!(names(argument("/model ", 7, values())).len(), 2);
        // A whole name stays what it is.
        let versions = || {
            let item = |id: &str, name: &str| Item::new(format!("anthropic/claude-{id}"), name);
            vec![item("opus-5-6", "Claude Opus 5.6"), item("opus-5", "Claude Opus 5")]
        };
        for query in ["claude-opus-5", "opus-5", "Claude Opus 5", "anthropic/claude-opus-5"] {
            let text = format!("/model {query}");
            let popup = argument(&text, text.len(), versions()).unwrap();
            assert_eq!(popup.current().text, "anthropic/claude-opus-5", "{query}");
        }
        assert_eq!(
            argument("/model opus", 11, versions()).unwrap().current().text,
            "anthropic/claude-opus-5-6"
        );
        assert!(argument("/model", 6, values()).is_none());
        assert!(argument("/model zz", 9, values()).is_none());
    }

    #[test]
    fn mentions_are_recognized() {
        let find = |text: &str| mention(text, text.len()).map(|(at, path)| (at, path.to_owned()));
        assert_eq!(find("see @src/ma"), Some((4, "src/ma".into())));
        assert_eq!(find("@"), Some((0, String::new())));
        assert_eq!(find("(@a"), Some((1, "a".into())));
        assert_eq!(find("me@example.org"), None);
        assert_eq!(find("@a b"), None);
        assert_eq!(find("x @\"a b"), Some((2, "a b".into())));
        assert_eq!(find("x @\"a b\" c"), None);
        assert_eq!(find("line\n@b"), Some((5, "b".into())));
        assert_eq!(mentioned("a b.txt"), "@\"a b.txt\"");
        assert_eq!(
            mentions("@a.png, (@\"b c.png\") me@x.org @ and @d.png."),
            ["a.png", "b c.png", "d.png"]
        );
    }

    #[test]
    fn files_are_ranked_and_ignored_ones_left_out() {
        let dir = tempfile::tempdir().unwrap();
        for path in ["src/main.rs", "src/domain.rs", "docs/a main.md", "target/main.o", ".env"] {
            let path = dir.path().join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, "").unwrap();
        }
        std::fs::write(dir.path().join(".gitignore"), "target\n").unwrap();
        let files = Files::read(dir.path());
        assert_eq!(files.search("")[..4], [".env", ".gitignore", "docs/", "src/"]);
        assert_eq!(files.search("main"), ["src/main.rs", "src/domain.rs", "docs/a main.md"]);
        assert_eq!(files.search("srdo"), ["src/domain.rs"]);
        assert_eq!(files.search("src/"), ["src/main.rs", "src/domain.rs"]);

        let complete = |text: &str| file(text, text.len(), &files, dir.path());
        assert_eq!(names(complete("see @a main")), Vec::<String>::new());
        assert_eq!(names(complete("see @\"a main")), ["@\"docs/a main.md\" "]);
        assert_eq!(names(complete("@./s")), ["@./src/"]);
        assert_eq!(names(complete("@./src/")), ["@./src/domain.rs ", "@./src/main.rs "]);
        assert_eq!(names(complete("@..")), ["@../"]);
        let popup = file("@\"a m\" b", 5, &files, dir.path()).unwrap();
        assert_eq!(popup.range, 0..6);
    }

    #[test]
    fn a_long_list_moves_with_the_choice() {
        let items = (1..=20).map(|number| Item::new(format!("item {number}"), "")).collect();
        let mut popup = Popup::new(Kind::File, 0..1, items).unwrap();
        popup.move_by(-1);
        let shown: Vec<String> = popup.view(40).iter().map(Line::text).collect();
        assert_eq!((shown.len(), shown[7].as_str()), (8, "› item 20"));
        popup.move_by(1);
        assert_eq!(popup.current().text, "item 1");
    }
}
