//! Where things live, and how a path from a model or a shell becomes a real one.

use std::{
    ffi::OsStr,
    path::{Component, Path, PathBuf, Prefix},
};

/// The folder with the user's settings, sessions and extensions.
#[derive(Debug, Clone)]
pub struct Home(pub PathBuf);

impl Home {
    /// `VH_HOME`, or `~/.vocs-harness`.
    pub fn from_env() -> Self {
        let dir = std::env::var_os("VH_HOME").filter(|dir| !dir.is_empty()).map(PathBuf::from);
        let dir = dir.map(|dir| std::path::absolute(&dir).unwrap_or(dir));
        Self(dir.unwrap_or_else(|| user_home().join(".vocs-harness")))
    }

    pub fn join(&self, path: impl AsRef<Path>) -> PathBuf {
        self.0.join(path)
    }

    /// The folder for the sessions that started in `cwd`.
    pub fn sessions_for(&self, cwd: &Path) -> PathBuf {
        self.join("sessions").join(encode_path(cwd))
    }
}

/// The name of the folder with a project's own settings.
pub const PROJECT_DIR: &str = ".vocs-harness";

pub fn user_home() -> PathBuf {
    std::env::home_dir().unwrap_or_else(|| PathBuf::from("."))
}

/// Turns a path into a single folder name.
pub fn encode_path(path: &Path) -> String {
    let text = path.to_string_lossy();
    let name: String = text
        .trim_start_matches(r"\\?\")
        .chars()
        .map(|c| if c.is_alphanumeric() || c == '.' { c } else { '-' })
        .collect();
    let name = name.trim_matches('-');
    // Long paths would exceed the file-name limit; a hash keeps them distinct.
    if name.chars().count() > 120 {
        let hash = &crate::util::sha256_hex(text.as_bytes())[..12];
        let tail: String =
            name.chars().rev().take(100).collect::<Vec<_>>().into_iter().rev().collect();
        return format!("{hash}-{tail}");
    }
    name.to_owned()
}

/// More files than this for one pattern are not looked at.
const MAX_MATCHES: usize = 1000;

/// Resolves a path that a model or a user wrote.
///
/// Expands `~`, and on Windows also accepts Git Bash paths such as `/c/dir`.
pub fn resolve(cwd: &Path, path: &str) -> PathBuf {
    normalize(&cwd.join(expand(path.trim())))
}

/// Whether the folder that a path is used in decides where it leads.
pub fn is_relative(path: &str) -> bool {
    !expand(path).has_root()
}

/// Whether only the shell knows where a path leads. On Windows, bash has folders of its own, such as
/// `/etc` and `/proc`.
pub fn is_only_for_shells(path: &str) -> bool {
    cfg!(windows) && path.starts_with('/') && !path.starts_with("//") && from_msys(path).is_none()
}

/// Where a path in a command can lead.
#[derive(Debug, Default, PartialEq)]
pub struct Targets {
    pub paths: Vec<PathBuf>,
    /// There are more than these.
    pub is_cut: bool,
}

/// Everywhere that a path in a command can lead: usually one place. But `link/..` is another folder
/// for the system than for a shell, which only looks at the names, and `*` stands for many files.
/// Other computers than that of `home` are not contacted.
pub fn targets(dir: &Path, path: &str, home: &Path) -> Targets {
    let full = dir.join(expand(path));
    let mut found = Targets { paths: vec![normalize(&full)], is_cut: false };
    if is_foreign(&full, home) {
        return found;
    }
    if full.components().any(|part| part == Component::ParentDir) {
        let mut place = PathBuf::new();
        for part in full.components() {
            step(&mut place, part);
        }
        if !found.paths.contains(&place) {
            found.paths.push(place);
        }
    }
    if path.contains(['*', '?', '[']) {
        expand_pattern(&full, &mut found);
    }
    found
}

/// Goes on to the next part of a path, the way the system does: `..` is the folder above the one
/// that a link leads to.
fn step(place: &mut PathBuf, part: Component) {
    if part == Component::ParentDir {
        *place = real_path(place);
        place.pop();
    } else {
        place.push(part);
    }
}

/// Adds the files that match a path with `*`, `?` or `[…]` in it, as a shell sees it.
fn expand_pattern(path: &Path, found: &mut Targets) {
    let mut places = vec![PathBuf::new()];
    for part in path.components() {
        let name = part.as_os_str().to_string_lossy();
        if !matches!(part, Component::Normal(_)) || !name.contains(['*', '?', '[']) {
            places.iter_mut().for_each(|place| step(place, part));
            continue;
        }
        let mut next = Vec::new();
        for place in &places {
            // Patterns leave hidden files out, unless they start with a dot themselves. Then they can
            // even stand for the folder above.
            if name.starts_with('.') && fits(&name, "..") {
                let mut above = place.clone();
                step(&mut above, Component::ParentDir);
                next.push(above);
            }
            for entry in std::fs::read_dir(place).into_iter().flatten().flatten() {
                let file = entry.file_name();
                let file = file.to_string_lossy();
                if (!file.starts_with('.') || name.starts_with('.')) && fits(&name, &file) {
                    next.push(entry.path());
                }
                if next.len() > MAX_MATCHES {
                    found.is_cut = true;
                    break;
                }
            }
        }
        places = next;
    }
    found.paths.append(&mut places);
}

/// Whether a file name fits a pattern of a shell. In doubt it does: how `[a-z]` works depends on the
/// language, and whether case matters on the system.
pub fn fits(pattern: &str, name: &str) -> bool {
    let (pattern, name): (Vec<char>, Vec<char>) =
        (pattern.chars().collect(), name.chars().collect());
    let (mut at, mut to) = (0, 0);
    // Where the last `*` was, and how much of the name it stands for so far.
    let mut star = None;
    while to < name.len() {
        let length = match pattern.get(at) {
            Some('*') => {
                star = Some((at, to));
                at += 1;
                continue;
            }
            Some('?') => Some(1),
            Some('[') => match brackets(&pattern[at..]) {
                Some((length, set)) => set.has(name[to]).then_some(length),
                None => (name[to] == '[').then_some(1),
            },
            Some(c) => is_same(*c, name[to]).then_some(1),
            None => None,
        };
        match (length, star) {
            (Some(length), _) => {
                at += length;
                to += 1;
            }
            (None, Some((place, end))) => {
                star = Some((place, end + 1));
                at = place + 1;
                to = end + 1;
            }
            (None, None) => return false,
        }
    }
    pattern[at..].iter().all(|c| *c == '*')
}

fn is_same(a: char, b: char) -> bool {
    a == b || (!cfg!(target_os = "linux") && a.to_lowercase().eq(b.to_lowercase()))
}

/// The characters in `[…]`.
#[derive(Default)]
struct Set {
    ranges: Vec<(char, char)>,
    is_not: bool,
    /// It has a class such as `[:alpha:]`, so it can be any.
    is_open: bool,
}

impl Set {
    fn has(&self, c: char) -> bool {
        let has = |c: char| self.ranges.iter().any(|(from, to)| (*from..=*to).contains(&c));
        if self.is_open {
            return true;
        }
        if self.is_not {
            return !has(c);
        }
        let is_range = self.ranges.iter().any(|(from, to)| from != to);
        has(c)
            || (is_range && !c.is_ascii())
            || ((is_range || !cfg!(target_os = "linux"))
                && (has(c.to_ascii_lowercase()) || has(c.to_ascii_uppercase())))
    }
}

/// How long `[…]` at the start of a pattern is, in bytes.
pub fn brackets_length(pattern: &str) -> Option<usize> {
    let chars: Vec<char> = pattern.chars().collect();
    let (length, _) = brackets(&chars)?;
    Some(chars[..length].iter().map(|c| c.len_utf8()).sum())
}

/// Reads `[…]` at the start of a pattern, and says how long it is.
fn brackets(pattern: &[char]) -> Option<(usize, Set)> {
    let mut set = Set::default();
    let mut at = 1;
    if matches!(pattern.get(at), Some('!' | '^')) {
        set.is_not = true;
        at += 1;
    }
    let first = at;
    loop {
        match *pattern.get(at)? {
            ']' if at > first => return Some((at + 1, set)),
            '[' if matches!(pattern.get(at + 1), Some(':' | '=' | '.')) => {
                let kind = pattern[at + 1];
                let end = pattern[at + 2..].windows(2).position(|end| end == [kind, ']'])?;
                set.is_open = true;
                at += end + 4;
            }
            from => match (pattern.get(at + 1), pattern.get(at + 2)) {
                (Some('-'), Some(to)) if *to != ']' => {
                    set.ranges.push((from, *to));
                    at += 3;
                }
                _ => {
                    set.ranges.push((from, from));
                    at += 1;
                }
            },
        }
    }
}

fn expand(path: &str) -> PathBuf {
    if path == "~" {
        return user_home();
    }
    if let Some(rest) = path.strip_prefix("~/").or_else(|| path.strip_prefix(r"~\")) {
        return user_home().join(rest);
    }
    if cfg!(windows)
        && let Some(rest) = path.strip_prefix(r"\??\").or_else(|| path.strip_prefix("/??/"))
    {
        // Another way to write `\\?\`.
        return PathBuf::from(format!(r"\\?\{rest}"));
    }
    from_msys(path).unwrap_or_else(|| PathBuf::from(path))
}

/// Converts `/c/dir` to `C:\dir` on Windows. `/tmp` is the folder that Git Bash uses for it.
fn from_msys(path: &str) -> Option<PathBuf> {
    if !cfg!(windows) {
        return None;
    }
    let rest = path.strip_prefix('/')?;
    let (first, tail) = rest.split_once('/').unwrap_or((rest, ""));
    let tail = tail.trim_start_matches('/').replace('/', r"\");
    let mut root = match first.as_bytes() {
        b"tmp" => std::env::temp_dir(),
        [drive] if drive.is_ascii_alphabetic() => {
            PathBuf::from(format!(r"{}:\", char::from(drive.to_ascii_uppercase())))
        }
        _ => return None,
    };
    if !tail.is_empty() {
        root.push(tail);
    }
    Some(root)
}

/// Removes `.` and `..` without touching the file system, and what Windows ignores in names.
pub fn normalize(path: &Path) -> PathBuf {
    let is_literal = matches!(
        path.components().next(),
        Some(Component::Prefix(prefix)) if prefix.kind().is_verbatim()
    );
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                if matches!(out.components().next_back(), Some(Component::Normal(_))) {
                    out.pop();
                } else if !out.has_root() {
                    out.push("..");
                }
            }
            Component::Normal(name) if cfg!(windows) && !is_literal => out.push(plain_name(name)),
            other => out.push(other),
        }
    }
    out
}

/// For Windows, `a.txt.`, `a.txt ` and `a.txt::$DATA` are all names of `a.txt`.
fn plain_name(name: &OsStr) -> &OsStr {
    let plain = name.to_str().and_then(|text| text.split(':').next());
    let plain = plain.map(|text| text.trim_end_matches(['.', ' ']));
    plain.filter(|text| !text.is_empty()).map_or(name, OsStr::new)
}

/// Whether a path leads to another computer or to a device, seen from the folder `from`. Only
/// Windows has such paths. Merely looking at one signs in there with the user's password hash.
pub fn is_foreign(path: &Path, from: &Path) -> bool {
    let place = |path: &Path| match path.components().next() {
        Some(Component::Prefix(prefix)) => match prefix.kind() {
            Prefix::Disk(_) | Prefix::VerbatimDisk(_) => None,
            Prefix::UNC(server, share) | Prefix::VerbatimUNC(server, share) => {
                Some(Path::new(server).join(share).to_string_lossy().to_lowercase())
            }
            _ => Some(prefix.as_os_str().to_string_lossy().to_lowercase()),
        },
        _ => None,
    };
    let there = place(path);
    there.is_some() && there != place(from)
}

/// Resolves symlinks in the part of `path` that exists, so a link cannot hide where a write goes.
pub fn real_path(path: &Path) -> PathBuf {
    let path = normalize(path);
    let mut missing = Vec::new();
    let mut existing = path.as_path();
    loop {
        if let Ok(real) = existing.canonicalize() {
            let mut real = strip_verbatim(&real);
            real.extend(missing.iter().rev());
            return real;
        }
        match (existing.parent(), existing.file_name()) {
            (Some(parent), Some(name)) => {
                missing.push(name.to_owned());
                existing = parent;
            }
            _ => return path,
        }
    }
}

/// Drops the `\\?\` prefix that Windows adds when it canonicalizes a path.
pub fn strip_verbatim(path: &Path) -> PathBuf {
    let text = path.to_string_lossy();
    match text.strip_prefix(r"\\?\") {
        Some(rest) if rest.as_bytes().get(1) == Some(&b':') => PathBuf::from(rest),
        Some(rest) if rest.starts_with(r"UNC\") => PathBuf::from(format!(r"\{}", &rest[3..])),
        _ => path.to_owned(),
    }
}

/// Whether `path` is `root` or inside it. Ignores case on Windows, as its file system does.
pub fn is_inside(path: &Path, root: &Path) -> bool {
    if cfg!(windows) {
        let lower = |path: &Path| PathBuf::from(path.to_string_lossy().to_lowercase());
        lower(path).starts_with(lower(root))
    } else {
        path.starts_with(root)
    }
}

/// A path for people and models: relative to `cwd` where possible, always with `/`.
pub fn display(path: &Path, cwd: &Path) -> String {
    let shown = path.strip_prefix(cwd).unwrap_or(path);
    let text = shown.to_string_lossy().replace('\\', "/");
    if text.is_empty() { ".".into() } else { text }
}

/// Shortens a path under the user's home folder to `~/…`.
pub fn tilde(path: &Path) -> String {
    match path.strip_prefix(user_home()) {
        Ok(rest) if rest.as_os_str().is_empty() => "~".into(),
        Ok(rest) => format!("~/{}", rest.to_string_lossy().replace('\\', "/")),
        Err(_) => path.to_string_lossy().replace('\\', "/"),
    }
}

/// A path as a `file:` address.
pub fn to_uri(path: &Path) -> String {
    match reqwest::Url::from_file_path(path) {
        Ok(url) => url.into(),
        Err(()) => format!("file://{}", path.to_string_lossy().replace('\\', "/")),
    }
}

/// The path that a `file:` address stands for.
pub fn from_uri(uri: &str) -> Option<PathBuf> {
    let url = reqwest::Url::parse(uri).ok().filter(|url| url.scheme() == "file")?;
    url.to_file_path().ok()
}

/// The top of the git checkout that holds `cwd`, or `cwd` itself.
pub fn project_root(cwd: &Path) -> PathBuf {
    cwd.ancestors().find(|dir| dir.join(".git").exists()).unwrap_or(cwd).to_owned()
}

/// `cwd` and its parents up to the project root, outermost first.
pub fn dirs_from_root(cwd: &Path) -> Vec<PathBuf> {
    let root = project_root(cwd);
    let mut dirs: Vec<PathBuf> =
        cwd.ancestors().take_while(|dir| dir.starts_with(&root)).map(Path::to_owned).collect();
    dirs.reverse();
    dirs
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_without_the_file_system() {
        assert_eq!(normalize(Path::new("a/./b/../c")), Path::new("a/c"));
        assert_eq!(normalize(Path::new("../a")), Path::new("../a"));
        assert_eq!(normalize(Path::new("a/../../b")), Path::new("../b"));
        assert_eq!(normalize(Path::new("/../a")), Path::new("/a"));
    }

    #[test]
    fn resolves_paths_as_they_are_written() {
        let cwd = std::env::temp_dir();
        assert_eq!(resolve(&cwd, "~/x"), user_home().join("x"));
        // This is another file than `src/a.rs`.
        assert_eq!(resolve(&cwd, "@src/a.rs"), normalize(&cwd.join("@src/a.rs")));
        assert_eq!(resolve(&cwd, " a.rs\n"), normalize(&cwd.join("a.rs")));
    }

    #[cfg(windows)]
    #[test]
    fn accepts_git_bash_paths() {
        let cwd = Path::new(r"D:\work");
        assert_eq!(resolve(cwd, "/c/Users/me"), Path::new(r"C:\Users\me"));
        assert_eq!(resolve(cwd, "/c"), Path::new(r"C:\"));
        assert_eq!(resolve(cwd, "/cat/x"), Path::new(r"D:\cat\x"));
        assert_eq!(resolve(cwd, "/tmp/a/x"), normalize(&std::env::temp_dir().join(r"a\x")));
        for (path, expected) in
            [("/etc/hosts", true), ("/", true), ("/c/x", false), ("/tmp", false), ("//s/x", false)]
        {
            assert_eq!(is_only_for_shells(path), expected, "{path}");
        }
        assert!(is_inside(Path::new(r"c:\Users\Me\a"), Path::new(r"C:\users\me")));
    }

    #[cfg(windows)]
    #[test]
    fn knows_the_other_names_of_a_file_on_windows() {
        let cwd = Path::new(r"D:\work");
        for name in [".env.", ".env ", ".env. .", ".env::$DATA", ".env:x", "./.env", "a:b/../.env"]
        {
            assert_eq!(
                resolve(cwd, &format!("x/../{name}/.")),
                Path::new(r"D:\work\.env"),
                "{name}"
            );
        }
        assert_eq!(resolve(cwd, ".git./config"), Path::new(r"D:\work\.git\config"));
        assert_eq!(resolve(cwd, r"\\?\D:\work\a."), Path::new(r"\\?\D:\work\a."));
        assert_eq!(resolve(cwd, "..."), Path::new(r"D:\work\..."));
    }

    #[cfg(windows)]
    #[test]
    fn recognises_other_computers_and_devices() {
        let cwd = Path::new(r"D:\work");
        for path in [
            "//server/share/x",
            r"\\server\share\x",
            r"\\?\UNC\server\share\x",
            r"\??\UNC\server\share\x",
            r"\\.\pipe\x",
            r"\\?\GLOBALROOT\x",
        ] {
            assert!(is_foreign(&resolve(cwd, path), cwd), "{path}");
        }
        for path in ["x", "/c/x", r"C:\x", r"\\?\C:\x", "/x"] {
            assert!(!is_foreign(&resolve(cwd, path), cwd), "{path}");
        }
        let share = Path::new(r"\\Server\share\work");
        assert!(!is_foreign(&resolve(share, "../x"), share));
        assert!(!is_foreign(Path::new(r"\\?\UNC\server\Share\x"), share));
        assert!(is_foreign(Path::new(r"\\server\other\x"), share));
        assert_eq!(
            strip_verbatim(Path::new(r"\\?\UNC\server\share\x")),
            Path::new(r"\\server\share\x")
        );
    }

    #[test]
    fn a_pattern_stands_for_the_files_that_match() {
        let dir = tempfile::tempdir().unwrap();
        let root = real_path(dir.path());
        for name in ["w/a/x.rs", "w/a/y.rs", "w/b/x.rs", "w/b/.env", "w/{c}/z"] {
            std::fs::create_dir_all(root.join(name).parent().unwrap()).unwrap();
            std::fs::write(root.join(name), "").unwrap();
        }
        let root = root.join("w");
        let names = |path: &str| {
            let found = targets(&root, path, &root);
            assert!(!found.is_cut);
            let mut found: Vec<String> =
                found.paths[1..].iter().map(|path| display(path, &root)).collect();
            found.sort();
            found
        };
        assert_eq!(names("*/x.rs"), ["a/x.rs", "b/x.rs", "{c}/x.rs"]);
        assert_eq!(names("[!b{]/*"), ["a/x.rs", "a/y.rs"]);
        assert_eq!(names("[[:alpha:]]/*.rs"), ["a/x.rs", "a/y.rs", "b/x.rs"]);
        assert_eq!(names("b/*"), ["b/x.rs"]);
        assert_eq!(names("b/.e[[:lower:]]*"), ["b/.env"]);
        assert_eq!(names("{c}*/*"), ["{c}/z"]);
        assert_eq!(names("a/x.rs"), Vec::<String>::new());
        // Some shells take this for `..` as well.
        let above = targets(&root, ".*/secret", &root).paths;
        assert!(above.contains(&root.parent().unwrap().join("secret")), "{above:?}");
        for n in 0..=MAX_MATCHES {
            std::fs::write(root.join(format!("a/{n}")), "").unwrap();
        }
        assert!(targets(&root, "a/*", &root).is_cut);
    }

    #[test]
    fn names_fit_patterns_as_in_a_shell() {
        for (pattern, name) in [
            ("*", "a"),
            ("a*c*e", "abcde"),
            ("*.rs", "a.b.rs"),
            ("?b", "ab"),
            ("[ab]x", "bx"),
            ("[]a]", "]"),
            ("[!a]", "b"),
            ("[^a-c]", "d"),
            ("[a-", "[a-"),
            ("[[:alpha:]]n", "1n"),
            ("[[=e=]]", "é"),
            ("[[.hyphen.]]", "-"),
            ("[a-z]", "B"),
            ("{a,b}*", "{a,b}c"),
        ] {
            assert!(fits(pattern, name), "{pattern} {name}");
        }
        for (pattern, name) in [
            ("a", "b"),
            ("a*c", "ab"),
            ("?", ""),
            ("?", "ab"),
            ("[!a]", "a"),
            ("{a}*", "a"),
            ("", "a"),
        ] {
            assert!(!fits(pattern, name), "{pattern} {name}");
        }
        assert_eq!(fits("A*", "ab"), !cfg!(target_os = "linux"));
    }

    #[cfg(unix)]
    #[test]
    fn a_link_makes_two_dots_ambiguous() {
        let dir = tempfile::tempdir().unwrap();
        let root = real_path(dir.path());
        std::fs::create_dir_all(root.join("elsewhere/deep")).unwrap();
        std::fs::create_dir(root.join("work")).unwrap();
        std::os::unix::fs::symlink(root.join("elsewhere/deep"), root.join("work/link")).unwrap();
        let work = root.join("work");
        let found = |path: &str| targets(&work, path, &work).paths;
        assert_eq!(found("link/../x"), [root.join("work/x"), root.join("elsewhere/x")]);
        assert_eq!(found("a/../x"), [root.join("work/x")]);
        assert!(found("li*/../x").contains(&root.join("elsewhere/x")));
    }

    #[test]
    fn a_sibling_with_the_same_prefix_is_outside() {
        assert!(!is_inside(Path::new("/work/app-2/x"), Path::new("/work/app")));
        assert!(is_inside(Path::new("/work/app/x"), Path::new("/work/app")));
    }

    #[test]
    fn real_path_handles_missing_files() {
        let dir = tempfile::tempdir().unwrap();
        let root = strip_verbatim(&dir.path().canonicalize().unwrap());
        assert_eq!(real_path(&dir.path().join("new/file.txt")), root.join("new/file.txt"));
    }

    #[test]
    fn encodes_paths_as_one_folder_name() {
        let name = encode_path(Path::new("/home/me/My App"));
        assert_eq!(name, "home-me-My-App");
        let long = "x".repeat(300);
        assert!(encode_path(Path::new(&long)).len() < 130);
    }
}
