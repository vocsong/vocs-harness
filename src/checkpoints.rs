//! Remembers what files looked like, for three purposes: to notice that a file changed since the
//! model saw it, to undo the agent's changes when the user rewinds, and to redo them.
//!
//! Only files that the agent wrote are tracked. What a shell command does elsewhere is not undone.

use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::{Duration, SystemTime},
};

use tokio::sync::OwnedMutexGuard;

use crate::{
    paths,
    util::{lock, sha256_hex, write_atomic},
};

/// File contents, stored under their hash.
#[derive(Debug, Clone)]
pub struct Store {
    dir: PathBuf,
}

impl Store {
    pub fn new(dir: PathBuf) -> Self {
        Self { dir }
    }

    fn path(&self, hash: &str) -> PathBuf {
        self.dir.join(&hash[..2]).join(hash)
    }

    pub fn save(&self, bytes: &[u8]) -> std::io::Result<String> {
        let hash = sha256_hex(bytes);
        let path = self.path(&hash);
        match std::fs::File::options().append(true).open(&path) {
            // Still in use, so it must outlive the next cleanup.
            Ok(file) => file.set_modified(SystemTime::now())?,
            Err(_) => write_atomic(&path, bytes)?,
        }
        Ok(hash)
    }

    pub fn load(&self, hash: &str) -> std::io::Result<Vec<u8>> {
        std::fs::read(self.path(hash))
    }
}

/// Deletes files in `dir` that nobody has touched for a while, and folders that end up empty.
pub fn prune(dir: &Path, max_age: Duration) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let Ok(kind) = entry.file_type() else { continue };
        if kind.is_dir() {
            prune(&entry.path(), max_age);
            // Fails unless it is empty, as intended.
            let _ = std::fs::remove_dir(entry.path());
        } else if kind.is_file() {
            let modified = entry.metadata().and_then(|data| data.modified());
            let age = modified.ok().and_then(|time| time.elapsed().ok());
            if age.is_some_and(|age| age > max_age) {
                let _ = std::fs::remove_file(entry.path());
            }
        }
    }
}

/// A change that the agent made to a file. `None` means that the file does not exist.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Change {
    pub path: PathBuf,
    pub before: Option<String>,
    pub after: Option<String>,
}

/// What a rewind did.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Restored {
    pub restored: Vec<PathBuf>,
    /// Files that were left alone, and why.
    pub skipped: Vec<(PathBuf, String)>,
}

#[derive(Debug, Default)]
struct State {
    /// The hash of what the model last saw of a file.
    seen: HashMap<PathBuf, String>,
    /// The files that the agent changed, with their last known content.
    tracked: HashMap<PathBuf, Option<String>>,
    changes: Vec<Change>,
    locks: HashMap<PathBuf, Arc<tokio::sync::Mutex<()>>>,
}

#[derive(Debug)]
pub struct Files {
    store: Option<Store>,
    state: Mutex<State>,
}

fn read_if_exists(path: &Path) -> std::io::Result<Option<Vec<u8>>> {
    match std::fs::read(path) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

impl Files {
    /// Without a folder, changes are noticed but cannot be undone.
    pub fn new(store: Option<PathBuf>) -> Self {
        Self { store: store.map(Store::new), state: Mutex::default() }
    }

    /// Continues with the files that an earlier run of the session changed.
    pub fn track<'a>(&self, changes: impl IntoIterator<Item = &'a Change>) {
        let mut state = lock(&self.state);
        for change in changes {
            state.tracked.insert(change.path.clone(), change.after.clone());
        }
    }

    /// Waits until no other tool call writes to the file.
    pub async fn lock(&self, path: &Path) -> OwnedMutexGuard<()> {
        let mutex = lock(&self.state).locks.entry(paths::real_path(path)).or_default().clone();
        mutex.lock_owned().await
    }

    /// Reads a file for the model.
    pub fn read(&self, path: &Path) -> std::io::Result<Vec<u8>> {
        let bytes = std::fs::read(path)?;
        lock(&self.state).seen.insert(paths::real_path(path), sha256_hex(&bytes));
        Ok(bytes)
    }

    /// Whether the content differs from what the model last saw. A file that it never saw does not
    /// count as changed.
    pub fn changed_since_seen(&self, path: &Path, bytes: &[u8]) -> bool {
        let state = lock(&self.state);
        state.seen.get(&paths::real_path(path)).is_some_and(|seen| *seen != sha256_hex(bytes))
    }

    /// Writes a file and records the change. `before` is the content that it replaces.
    pub fn write(&self, path: &Path, before: Option<&[u8]>, after: &[u8]) -> std::io::Result<()> {
        let real = paths::real_path(path);
        if let Some(dir) = real.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let save = |bytes: &[u8]| match &self.store {
            Some(store) => store.save(bytes),
            None => Ok(sha256_hex(bytes)),
        };
        let before = before.map(save).transpose()?;
        // Written in place, which keeps permissions, hard links and symlinks.
        std::fs::write(&real, after)?;
        let after = Some(save(after)?);
        let mut state = lock(&self.state);
        state.seen.extend(after.clone().map(|hash| (real.clone(), hash)));
        state.tracked.insert(real.clone(), after.clone());
        state.changes.push(Change { path: real, before, after });
        Ok(())
    }

    /// Records what a shell command did to files that the agent had changed before, for example a
    /// formatter.
    pub fn after_shell(&self) {
        self.sync(true);
    }

    /// Accepts changes that were made while the agent was idle. They are the user's own, so a
    /// rewind must not undo them.
    pub fn before_prompt(&self) {
        self.sync(false);
    }

    fn sync(&self, record: bool) {
        let mut state = lock(&self.state);
        let state = &mut *state;
        for (path, known) in &mut state.tracked {
            let Ok(bytes) = read_if_exists(path) else { continue };
            let hash = bytes.as_deref().map(sha256_hex);
            if hash == *known {
                continue;
            }
            let before = std::mem::replace(known, hash.clone());
            if record {
                if let (Some(store), Some(bytes)) = (&self.store, &bytes) {
                    let _ = store.save(bytes);
                }
                state.changes.push(Change { path: path.clone(), before, after: hash });
            }
        }
    }

    /// The changes since the last call.
    pub fn take_changes(&self) -> Vec<Change> {
        std::mem::take(&mut lock(&self.state).changes)
    }

    /// Undoes changes, given newest first, and then redoes others, given oldest first. A file that
    /// does not look as the agent left it is skipped.
    pub fn switch(&self, undo: &[Change], redo: &[Change]) -> Restored {
        let mut plans: Vec<(PathBuf, Option<String>, Option<String>)> = Vec::new();
        let steps = undo
            .iter()
            .map(|change| (&change.path, &change.after, &change.before))
            .chain(redo.iter().map(|change| (&change.path, &change.before, &change.after)));
        for (path, from, to) in steps {
            match plans.iter_mut().find(|plan| plan.0 == *path) {
                Some(plan) => plan.2 = to.clone(),
                None => plans.push((path.clone(), from.clone(), to.clone())),
            }
        }
        let mut result = Restored::default();
        for (path, expected, wanted) in plans {
            match self.restore(&path, expected.as_ref(), wanted.as_ref()) {
                Ok(true) => result.restored.push(path),
                Ok(false) => {}
                Err(reason) => result.skipped.push((path, reason)),
            }
        }
        result
    }

    /// Returns whether the file had to be changed.
    fn restore(
        &self,
        path: &Path,
        expected: Option<&String>,
        wanted: Option<&String>,
    ) -> Result<bool, String> {
        let current = read_if_exists(path).map_err(|error| error.to_string())?;
        let current = current.as_deref().map(sha256_hex);
        let changed = current.as_ref() != wanted;
        if changed && current.as_ref() != expected {
            return Err("it was changed by someone else since".into());
        }
        if changed {
            let store = self.store.as_ref().ok_or("no earlier version was saved")?;
            match wanted {
                Some(hash) => {
                    let bytes =
                        store.load(hash).map_err(|_| "the earlier version is no longer stored")?;
                    if let Some(dir) = path.parent() {
                        std::fs::create_dir_all(dir).map_err(|error| error.to_string())?;
                    }
                    std::fs::write(path, bytes).map_err(|error| error.to_string())?;
                }
                None => std::fs::remove_file(path).map_err(|error| error.to_string())?,
            }
        }
        let mut state = lock(&self.state);
        state.tracked.insert(path.to_owned(), wanted.cloned());
        match wanted {
            Some(hash) => state.seen.insert(path.to_owned(), hash.clone()),
            None => state.seen.remove(path),
        };
        Ok(changed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Fixture {
        dir: tempfile::TempDir,
        files: Files,
    }

    fn fixture() -> Fixture {
        let dir = tempfile::tempdir().unwrap();
        let files = Files::new(Some(dir.path().join("store")));
        Fixture { dir, files }
    }

    impl Fixture {
        fn path(&self, name: &str) -> PathBuf {
            paths::real_path(self.dir.path()).join(name)
        }

        fn write(&self, name: &str, content: &str) -> Vec<Change> {
            let before = read_if_exists(&self.path(name)).unwrap();
            self.files.write(&self.path(name), before.as_deref(), content.as_bytes()).unwrap();
            self.files.take_changes()
        }

        fn content(&self, name: &str) -> Option<String> {
            std::fs::read_to_string(self.path(name)).ok()
        }
    }

    fn reversed(changes: &[Change]) -> Vec<Change> {
        changes.iter().rev().cloned().collect()
    }

    #[test]
    fn changes_can_be_undone_and_redone() {
        let f = fixture();
        std::fs::write(f.path("old"), "1").unwrap();
        let mut changes = f.write("old", "2");
        changes.extend(f.write("old", "3"));
        changes.extend(f.write("sub/new", "x"));

        let result = f.files.switch(&reversed(&changes), &[]);
        assert_eq!(result.restored.len(), 2);
        assert_eq!((f.content("old").as_deref(), f.content("sub/new")), (Some("1"), None));

        f.files.switch(&[], &changes[..1]);
        assert_eq!(f.content("old").as_deref(), Some("2"));
        f.files.switch(&[], &changes[1..]);
        assert_eq!(f.content("old").as_deref(), Some("3"));
        assert_eq!(f.content("sub/new").as_deref(), Some("x"));
    }

    #[test]
    fn files_changed_by_someone_else_are_left_alone() {
        let f = fixture();
        std::fs::write(f.path("a"), "1").unwrap();
        let mut changes = f.write("a", "2");
        changes.extend(f.write("b", "2"));
        std::fs::write(f.path("a"), "mine").unwrap();
        f.files.before_prompt();
        assert!(f.files.take_changes().is_empty());
        let result = f.files.switch(&reversed(&changes), &[]);
        assert_eq!(result.restored, [f.path("b")]);
        assert_eq!(result.skipped[0].0, f.path("a"));
        assert_eq!(f.content("a").as_deref(), Some("mine"));
    }

    #[test]
    fn what_a_formatter_does_can_be_undone_too() {
        let f = fixture();
        std::fs::write(f.path("a"), "1").unwrap();
        let mut changes = f.write("a", "x  =  1");
        std::fs::write(f.path("a"), "x = 1").unwrap();
        f.files.after_shell();
        changes.extend(f.files.take_changes());
        assert_eq!(changes.len(), 2);
        f.files.switch(&reversed(&changes), &[]);
        assert_eq!(f.content("a").as_deref(), Some("1"));
    }

    #[test]
    fn notices_that_a_file_changed_since_it_was_read() {
        let f = fixture();
        let path = f.path("a");
        std::fs::write(&path, "1").unwrap();
        assert!(!f.files.changed_since_seen(&path, b"other"));
        f.files.read(&path).unwrap();
        assert!(!f.files.changed_since_seen(&path, b"1"));
        assert!(f.files.changed_since_seen(&path, b"2"));
        f.write("a", "2");
        assert!(!f.files.changed_since_seen(&path, b"2"));
    }

    #[test]
    fn old_files_are_pruned() {
        let f = fixture();
        f.write("a", "1");
        let store = f.dir.path().join("store");
        prune(&store, Duration::from_secs(60));
        assert_eq!(std::fs::read_dir(&store).unwrap().count(), 1);
        std::thread::sleep(Duration::from_millis(20));
        prune(&store, Duration::ZERO);
        assert_eq!(std::fs::read_dir(&store).unwrap().count(), 0);
    }
}
