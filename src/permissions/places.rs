//! Follows the folders that a command line goes through, because `cd .git && echo x > config`
//! changes another file than `echo x > config` does.

use std::path::{Path, PathBuf};

use super::shell::{Command, Move};
use crate::paths;

/// More folders than this mean that somebody is playing tricks.
const MAX_FOLDERS: usize = 32;

/// The folders that a command could run in.
#[derive(Debug, Clone, PartialEq)]
pub struct Folders {
    pub known: Vec<PathBuf>,
    /// It could also be any other folder.
    pub lost: bool,
}

impl Folders {
    /// Whether nobody can say which file `path` is.
    pub fn hide(&self, path: &str) -> bool {
        self.lost && paths::is_relative(path)
    }

    /// Everywhere that `path` can lead.
    pub fn targets(&self, path: &str) -> Vec<PathBuf> {
        self.known.iter().flat_map(|dir| paths::targets(dir, path)).collect()
    }

    fn add(&mut self, other: &Self) {
        self.lost |= other.lost;
        for dir in &other.known {
            if self.known.len() >= MAX_FOLDERS {
                self.lost = true;
            } else if !self.known.contains(dir) {
                self.known.push(dir.clone());
            }
        }
    }
}

/// Where the commands of a line run, one after the other.
#[derive(Debug)]
pub struct Places {
    now: Folders,
    /// All folders so far. After `cd x; ls` that is both, because `cd` may have failed.
    all: Folders,
}

impl Places {
    pub fn new(cwd: &Path) -> Self {
        let start = Folders { known: vec![cwd.to_owned()], lost: false };
        Self { now: start.clone(), all: start }
    }

    /// Goes on to the next command and returns where it runs.
    pub fn enter(&mut self, command: &Command) -> Folders {
        if !command.chained {
            self.now = self.all.clone();
        }
        let here = self.now.clone();
        match command.moves() {
            Move::Stays => return here,
            Move::To(path) => {
                let lost = here.hide(&path);
                self.now = Folders { known: Vec::new(), lost };
                self.now.add(&Folders { known: here.targets(&path), lost });
            }
            Move::Unknown => self.now.lost = true,
        }
        self.all.add(&self.now);
        here
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::permissions::shell::Script;

    /// The folders of the last command, relative to where the line starts. `?` if there are more.
    fn last(text: &str) -> Vec<String> {
        let cwd = Path::new(if cfg!(windows) { r"C:\w" } else { "/w" });
        let mut places = Places::new(cwd);
        let folders = Script::parse(text).commands.iter().map(|c| places.enter(c)).last().unwrap();
        let mut names: Vec<String> =
            folders.known.iter().map(|dir| paths::display(dir, cwd)).collect();
        names.extend(folders.lost.then(|| "?".into()));
        names
    }

    #[test]
    fn follows_a_line_through_folders() {
        for (text, folders) in [
            ("ls", &["."][..]),
            ("cd a && ls", &["a"]),
            ("cd a && cd b && ls", &["a/b"]),
            ("cd a; ls", &[".", "a"]),
            ("cd a || ls", &[".", "a"]),
            ("cd a && ls; pwd", &[".", "a"]),
            ("cd a/b && cd .. && ls | wc", &[".", "a/b", "a"]),
            ("cd a && ls &&\nwc", &["a"]),
            ("cd \"$X\" && ls", &[".", "?"]),
            ("cd - && cd a && ls", &["a", "?"]),
            ("eval x; ls", &[".", "?"]),
        ] {
            assert_eq!(last(text), folders, "{text}");
        }
        let home = paths::display(&paths::user_home(), Path::new("/w"));
        for text in ["cd && ls", "cd - && cd ~ && ls"] {
            assert_eq!(last(text), [&*home], "{text}");
        }
    }

    #[test]
    fn too_many_folders_are_not_followed() {
        let text: String = (0..50).map(|n| format!("cd {n}; ")).collect();
        assert_eq!(last(&format!("{text}ls")).last().unwrap(), "?");
    }
}
