//! Where things live, and how a path from a model or a shell becomes a real one.

use std::{
    ffi::OsStr,
    path::{Component, Path, PathBuf, Prefix},
};

use globset::GlobBuilder;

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

/// Resolves a path that a model, a user or a shell wrote.
///
/// Expands `~`, drops a leading `@`, and on Windows also accepts Git Bash paths such as `/c/dir`.
pub fn resolve(cwd: &Path, path: &str) -> PathBuf {
    normalize(&cwd.join(expand(path)))
}

/// Whether the folder that a path is used in decides where it leads.
pub fn is_relative(path: &str) -> bool {
    !expand(path).has_root()
}

/// Everywhere that a path in a command can lead: usually one place. But `link/..` is another folder
/// for the system than for a shell, which only looks at the names, and `*` stands for many files.
pub fn targets(dir: &Path, path: &str) -> Vec<PathBuf> {
    let full = dir.join(expand(path));
    let mut found = vec![normalize(&full)];
    if is_foreign(&full, dir) {
        return found;
    }
    if full.components().any(|part| part == Component::ParentDir) {
        let mut place = PathBuf::new();
        for part in full.components() {
            match part {
                Component::ParentDir => {
                    place = real_path(&place);
                    place.pop();
                }
                part => place.push(part),
            }
        }
        found.push(place);
    }
    if path.contains(['*', '?', '[']) {
        let matches: Vec<PathBuf> = found.iter().flat_map(|path| expand_pattern(path)).collect();
        found.extend(matches);
    }
    found.dedup();
    found
}

/// The files that match a path with `*`, `?` or `[…]` in it, as a shell sees it. Not more than a
/// thousand.
fn expand_pattern(path: &Path) -> Vec<PathBuf> {
    let mut found = vec![PathBuf::new()];
    for part in path.components() {
        let name = part.as_os_str().to_string_lossy();
        let is_pattern = matches!(part, Component::Normal(_)) && name.contains(['*', '?', '[']);
        let glob = GlobBuilder::new(&name).case_insensitive(cfg!(windows)).build();
        let Some(glob) = glob.ok().filter(|_| is_pattern).map(|glob| glob.compile_matcher()) else {
            found.iter_mut().for_each(|path| path.push(part));
            continue;
        };
        found = found
            .iter()
            .flat_map(|dir| std::fs::read_dir(dir).into_iter().flatten().flatten())
            .filter(|entry| {
                let file = entry.file_name();
                // Patterns leave hidden files out, unless they start with a dot themselves.
                let is_hidden = file.to_string_lossy().starts_with('.');
                (!is_hidden || name.starts_with('.')) && glob.is_match(&file)
            })
            .map(|entry| entry.path())
            .take(1000)
            .collect();
    }
    found
}

fn expand(path: &str) -> PathBuf {
    let path = path.trim();
    let path = path.strip_prefix('@').unwrap_or(path);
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

/// Converts `/c/dir` to `C:\dir` on Windows.
fn from_msys(path: &str) -> Option<PathBuf> {
    if !cfg!(windows) {
        return None;
    }
    let rest = path.strip_prefix('/')?;
    let mut chars = rest.chars();
    let drive = chars.next().filter(char::is_ascii_alphabetic)?;
    let tail = chars.as_str();
    if !(tail.is_empty() || tail.starts_with('/')) {
        return None;
    }
    let tail = tail.trim_start_matches('/').replace('/', r"\");
    Some(PathBuf::from(format!(r"{}:\{tail}", drive.to_ascii_uppercase())))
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
    fn resolves_home_and_at_paths() {
        let cwd = std::env::temp_dir();
        assert_eq!(resolve(&cwd, "~/x"), user_home().join("x"));
        assert_eq!(resolve(&cwd, "@src/a.rs"), normalize(&cwd.join("src/a.rs")));
    }

    #[cfg(windows)]
    #[test]
    fn accepts_git_bash_paths() {
        let cwd = Path::new(r"D:\work");
        assert_eq!(resolve(cwd, "/c/Users/me"), Path::new(r"C:\Users\me"));
        assert_eq!(resolve(cwd, "/c"), Path::new(r"C:\"));
        assert_eq!(resolve(cwd, "/cat/x"), Path::new(r"D:\cat\x"));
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
            "@//server/share",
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
        for name in ["a/x.rs", "a/y.rs", "b/x.rs", "b/.env"] {
            std::fs::create_dir_all(root.join(name).parent().unwrap()).unwrap();
            std::fs::write(root.join(name), "").unwrap();
        }
        let names = |path: &str| {
            let mut found: Vec<String> =
                targets(&root, path)[1..].iter().map(|path| display(path, &root)).collect();
            found.sort();
            found
        };
        assert_eq!(names("*/x.rs"), ["a/x.rs", "b/x.rs"]);
        assert_eq!(names("[!b]/*"), ["a/x.rs", "a/y.rs"]);
        assert_eq!(names("b/*"), ["b/x.rs"]);
        assert_eq!(names("b/.e*"), ["b/.env"]);
        assert_eq!(names("a/x.rs"), Vec::<String>::new());
    }

    #[cfg(unix)]
    #[test]
    fn a_link_makes_two_dots_ambiguous() {
        let dir = tempfile::tempdir().unwrap();
        let root = real_path(dir.path());
        std::fs::create_dir_all(root.join("elsewhere/deep")).unwrap();
        std::fs::create_dir(root.join("work")).unwrap();
        std::os::unix::fs::symlink(root.join("elsewhere/deep"), root.join("work/link")).unwrap();
        let found = targets(&root.join("work"), "link/../x");
        assert_eq!(found, [root.join("work/x"), root.join("elsewhere/x")]);
        assert_eq!(targets(&root.join("work"), "a/../x"), [root.join("work/x")]);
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
