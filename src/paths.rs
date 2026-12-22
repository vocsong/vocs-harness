//! Where things live, and how a path from a model or a shell becomes a real one.

use std::path::{Component, Path, PathBuf};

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
    let path = path.trim();
    let path = path.strip_prefix('@').unwrap_or(path);
    let expanded = if path == "~" {
        user_home()
    } else if let Some(rest) = path.strip_prefix("~/").or_else(|| path.strip_prefix(r"~\")) {
        user_home().join(rest)
    } else {
        from_msys(path).unwrap_or_else(|| PathBuf::from(path))
    };
    normalize(&cwd.join(expanded))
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

/// Removes `.` and `..` without touching the file system.
pub fn normalize(path: &Path) -> PathBuf {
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
            other => out.push(other),
        }
    }
    out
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
