//! Remembers what files looked like, for three purposes: to notice that a file changed since the
//! model saw it, to undo the agent's changes when the user rewinds, and to redo them.
//!
//! Only files that the agent wrote are tracked. What a shell command does elsewhere is not undone.

use std::{
    collections::HashMap,
    io,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::{Duration, SystemTime},
};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::sync::OwnedMutexGuard;

use crate::{
    paths, read,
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

    pub fn save(&self, bytes: &[u8]) -> io::Result<String> {
        let hash = sha256_hex(bytes);
        let path = self.path(&hash);
        match std::fs::File::options().append(true).open(&path) {
            // Still in use, so it must outlive the next cleanup.
            Ok(file) => file.set_modified(SystemTime::now())?,
            Err(_) => write_atomic(&path, bytes)?,
        }
        Ok(hash)
    }

    pub fn load(&self, hash: &str) -> io::Result<Vec<u8>> {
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
            // Somebody could be about to put something into a new one.
            let modified = entry.metadata().and_then(|data| data.modified());
            let age = modified.ok().and_then(|time| time.elapsed().ok());
            prune(&entry.path(), max_age);
            if age.is_some_and(|age| age > max_age) {
                // Fails unless it is empty, as intended.
                let _ = std::fs::remove_dir(entry.path());
            }
        } else if kind.is_file() {
            let modified = entry.metadata().and_then(|data| data.modified());
            let age = modified.ok().and_then(|time| time.elapsed().ok());
            if age.is_some_and(|age| age > max_age) {
                let _ = std::fs::remove_file(entry.path());
            }
        }
    }
}

/// How a file came to have another content.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Cause {
    /// A tool of the agent wrote it.
    #[default]
    Tool,
    /// It changed while a command or a hook ran. That was probably their work, for example that of
    /// a formatter, but the user can have saved the file just then.
    Command,
    /// The user took back what the agent had done.
    Undo,
}

/// A change to a file that the agent works on. `None` means that the file does not exist.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Change {
    pub path: PathBuf,
    pub before: Option<String>,
    pub after: Option<String>,
    pub cause: Cause,
}

/// What a rewind did.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Restored {
    pub restored: Vec<PathBuf>,
    /// Files that were left alone, and why.
    pub skipped: Vec<(PathBuf, String)>,
    /// For restored files, where the version is that could be the user's.
    pub copies: Vec<(PathBuf, PathBuf)>,
}

#[derive(Debug, Default)]
struct State {
    /// The hash of what the model last saw of a file.
    seen: HashMap<PathBuf, String>,
    /// The files that the agent changed, with their last known content.
    tracked: HashMap<PathBuf, Option<String>>,
    changes: Vec<Change>,
    locks: HashMap<PathBuf, Arc<tokio::sync::Mutex<()>>>,
    /// How many commands of the agent run that could change files.
    commands: usize,
}

#[derive(Debug)]
pub struct Files {
    store: Option<Store>,
    state: Mutex<State>,
    /// Puts content into a file. Tests let it fail.
    put: fn(&Path, &[u8]) -> io::Result<()>,
}

/// While it exists, what happens to the agent's files counts as its work.
#[derive(Debug)]
pub struct Watch<'a>(&'a Files);

impl Drop for Watch<'_> {
    fn drop(&mut self) {
        let mut state = lock(&self.0.state);
        self.0.sync(&mut state, true);
        state.commands -= 1;
    }
}

fn read_if_exists(path: &Path) -> io::Result<Option<Vec<u8>>> {
    match read::bytes(path) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

/// Whether the agent made one version of a file from another, in one or more steps.
fn leads_to(own: &[&Change], from: &Option<String>, to: &Option<String>) -> bool {
    let mut reached = vec![from];
    let mut at = 0;
    while let Some(version) = reached.get(at).copied() {
        if version == to {
            return true;
        }
        for change in own.iter().filter(|change| change.before == *version) {
            if !reached.contains(&&change.after) {
                reached.push(&change.after);
            }
        }
        at += 1;
    }
    false
}

impl Files {
    /// Without a folder, changes are noticed but cannot be undone.
    pub fn new(store: Option<PathBuf>) -> Self {
        let put = |path: &Path, bytes: &[u8]| std::fs::write(path, bytes);
        Self { store: store.map(Store::new), state: Mutex::default(), put }
    }

    /// Begins with another session. `seen` is what its model saw of files, oldest first.
    pub fn start_over(&self, seen: impl IntoIterator<Item = (PathBuf, String)>) {
        let mut state = lock(&self.state);
        state.seen = seen.into_iter().collect();
        state.tracked.clear();
        state.changes.clear();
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
    pub fn read(&self, path: &Path) -> io::Result<Vec<u8>> {
        let bytes = read::bytes(path)?;
        lock(&self.state).seen.insert(paths::real_path(path), sha256_hex(&bytes));
        Ok(bytes)
    }

    /// What the model last saw of a file, for the details of a result. From there, the session still
    /// knows it when it goes on another day.
    pub fn last_seen(&self, path: &Path) -> Option<Value> {
        let real = paths::real_path(path);
        let hash = lock(&self.state).seen.get(&real)?.clone();
        Some(json!({"path": real.to_str()?, "sha256": hash}))
    }

    /// Whether the content differs from what the model last saw. A file that it never saw does not
    /// count as changed.
    pub fn changed_since_seen(&self, path: &Path, bytes: &[u8]) -> bool {
        let state = lock(&self.state);
        state.seen.get(&paths::real_path(path)).is_some_and(|seen| *seen != sha256_hex(bytes))
    }

    /// Writes a file and records the change. `before` is the content that it replaces.
    pub fn write(&self, path: &Path, before: Option<&[u8]>, after: &[u8]) -> io::Result<()> {
        let real = paths::real_path(path);
        if let Some(dir) = real.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let save = |bytes: &[u8]| match &self.store {
            Some(store) => store.save(bytes),
            None => Ok(sha256_hex(bytes)),
        };
        // Both are safe before the file is touched, so whatever happens to it can be undone.
        let old = before.map(save).transpose()?;
        let new = save(after)?;
        // A command that ends just now must not take this for its own work.
        let mut state = lock(&self.state);
        self.replace(&real, before, Some(after))?;
        state.seen.insert(real.clone(), new.clone());
        state.tracked.insert(real.clone(), Some(new.clone()));
        let (before, after) = (old, Some(new));
        state.changes.push(Change { path: real, before, after, cause: Cause::Tool });
        Ok(())
    }

    /// Gives a file other content, or removes it. It is written in place, which keeps permissions,
    /// hard links and symlinks. If that fails halfway, for example because the disk is full, the
    /// file gets its old content back.
    fn replace(&self, path: &Path, old: Option<&[u8]>, new: Option<&[u8]>) -> io::Result<()> {
        let put = |content: Option<&[u8]>| match content {
            Some(bytes) => (self.put)(path, bytes),
            None => std::fs::remove_file(path),
        };
        let Err(error) = put(new) else { return Ok(()) };
        let is_as_before = || read_if_exists(path).is_ok_and(|now| now.as_deref() == old);
        if is_as_before() || (put(old).is_ok() && is_as_before()) {
            return Err(error);
        }
        let mut text = format!("{error}. The file is damaged now");
        if let (Some(store), Some(old)) = (&self.store, old) {
            let saved = store.path(&sha256_hex(old));
            text.push_str(&format!(", but what was in it before is in {}", saved.display()));
        }
        Err(io::Error::other(text))
    }

    /// Records what the agent's commands and hooks do to files that it has changed before, for
    /// example with a formatter. Everything that happened to them until now was somebody else.
    pub fn watch(&self) -> Watch<'_> {
        let mut state = lock(&self.state);
        if state.commands == 0 {
            self.sync(&mut state, false);
        }
        state.commands += 1;
        Watch(self)
    }

    /// Accepts changes that were made while the agent was idle. They are the user's own, so a
    /// rewind must not undo them.
    pub fn before_prompt(&self) {
        self.sync(&mut lock(&self.state), false);
    }

    fn sync(&self, state: &mut State, record: bool) {
        for (path, known) in &mut state.tracked {
            let Ok(bytes) = read_if_exists(path) else { continue };
            let hash = bytes.as_deref().map(sha256_hex);
            if hash == *known {
                continue;
            }
            // Also what somebody else wrote: the agent's next change may have to go back to it.
            if let (Some(store), Some(bytes)) = (&self.store, &bytes) {
                let _ = store.save(bytes);
            }
            let before = std::mem::replace(known, hash.clone());
            if record {
                let (path, after) = (path.clone(), hash);
                state.changes.push(Change { path, before, after, cause: Cause::Command });
            }
        }
    }

    /// The changes since the last call.
    pub fn take_changes(&self) -> Vec<Change> {
        std::mem::take(&mut lock(&self.state).changes)
    }

    /// Undoes changes, given newest first, and then redoes others, given oldest first. `all` are
    /// the changes on every branch. A file is skipped if that would lose what somebody else wrote.
    pub fn switch(&self, undo: &[Change], redo: &[Change], all: &[Change]) -> Restored {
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
            let own: Vec<&Change> = all.iter().filter(|change| change.path == path).collect();
            // A version that the agent found, but had not written, must live on in the result. It
            // is not the agent's either if the user went back to it.
            let is_own = |version: &Option<String>| {
                own.iter().any(|change| change.cause != Cause::Undo && change.after == *version)
            };
            let is_lost =
                |version: &Option<String>| !is_own(version) && !leads_to(&own, version, &wanted);
            let undone = || undo.iter().filter(|change| change.path == path);
            let loses_work = undone().any(|change| is_lost(&change.before));
            match self.restore(&path, expected.as_ref(), wanted.as_ref(), loses_work) {
                Ok(true) => {
                    let unsure = undone().find(|change| change.cause == Cause::Command);
                    let version = unsure.and_then(|change| change.after.as_deref());
                    if let (Some(version), Some(store)) = (version, &self.store) {
                        result.copies.push((path.clone(), store.path(version)));
                    }
                    result.restored.push(path);
                }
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
        loses_work: bool,
    ) -> Result<bool, String> {
        let bytes = read_if_exists(path).map_err(|error| error.to_string())?;
        let current = bytes.as_deref().map(sha256_hex);
        let changed = current.as_ref() != wanted;
        if changed && current.as_ref() != expected {
            return Err("it was changed by someone else since".into());
        }
        if changed && loses_work {
            return Err("someone else changed it between the changes of the agent".into());
        }
        if changed {
            let store = self.store.as_ref().ok_or("no earlier version was saved")?;
            let load = |hash: &String| store.load(hash);
            let earlier = wanted
                .map(load)
                .transpose()
                .map_err(|_| "the earlier version is no longer stored")?;
            if let (Some(_), Some(dir)) = (&earlier, path.parent()) {
                std::fs::create_dir_all(dir).map_err(|error| error.to_string())?;
            }
            self.replace(path, bytes.as_deref(), earlier.as_deref())
                .map_err(|error| error.to_string())?;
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

        let result = f.files.switch(&reversed(&changes), &[], &changes);
        assert_eq!(result.restored.len(), 2);
        assert_eq!((f.content("old").as_deref(), f.content("sub/new")), (Some("1"), None));

        f.files.switch(&[], &changes[..1], &changes);
        assert_eq!(f.content("old").as_deref(), Some("2"));
        f.files.switch(&[], &changes[1..], &changes);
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
        let result = f.files.switch(&reversed(&changes), &[], &changes);
        assert_eq!(result.restored, [f.path("b")]);
        assert_eq!(result.skipped[0].0, f.path("a"));
        assert_eq!(f.content("a").as_deref(), Some("mine"));
    }

    #[test]
    fn work_between_two_changes_is_not_lost() {
        let f = fixture();
        std::fs::write(f.path("a"), "1").unwrap();
        let mut changes = f.write("a", "2");
        std::fs::write(f.path("a"), "2, mine").unwrap();
        changes.extend(f.write("a", "3, mine"));
        let undo = reversed(&changes);
        let result = f.files.switch(&undo, &[], &changes);
        let reason = "someone else changed it between the changes of the agent";
        assert_eq!(result.skipped, [(f.path("a"), reason.to_owned())]);
        assert_eq!(f.content("a").as_deref(), Some("3, mine"));

        // Only the last change can go, and it can come back.
        assert_eq!(f.files.switch(&undo[..1], &[], &changes).restored.len(), 1);
        assert_eq!(f.content("a").as_deref(), Some("2, mine"));
        assert_eq!(f.files.switch(&[], &changes[1..], &changes).restored.len(), 1);
        assert_eq!(f.content("a").as_deref(), Some("3, mine"));
        // There is nothing to say about a file that is as it should be.
        std::fs::write(f.path("a"), "1").unwrap();
        assert_eq!(f.files.switch(&undo, &[], &changes), Restored::default());
    }

    #[test]
    fn branches_that_kept_the_files_do_not_count_as_somebody_else() {
        let f = fixture();
        std::fs::write(f.path("a"), "1").unwrap();
        let first = f.write("a", "2");
        // The user went back in the conversation, but not with the files.
        let second = f.write("a", "3");
        let all = [first.clone(), second.clone()].concat();
        assert_eq!(f.files.switch(&second, &first, &all).skipped, []);
        assert_eq!(f.content("a").as_deref(), Some("2"));
        assert_eq!(f.files.switch(&first, &second, &all).skipped, []);
        assert_eq!(f.content("a").as_deref(), Some("3"));

        // Work of the user on one branch does not reach the other one.
        f.files.switch(&second, &[], &all);
        f.files.switch(&first, &[], &all);
        std::fs::write(f.path("a"), "1, mine").unwrap();
        let third = f.write("a", "4, mine");
        let all = [all, third.clone()].concat();
        assert_eq!(f.files.switch(&third, &first, &all).skipped.len(), 1);
        assert_eq!(f.content("a").as_deref(), Some("4, mine"));
    }

    #[test]
    fn a_write_that_fails_halfway_is_undone() {
        fn full_disk(path: &Path, bytes: &[u8]) -> io::Result<()> {
            let fits = &bytes[..bytes.len().min(10)];
            std::fs::write(path, fits)?;
            if fits == bytes { Ok(()) } else { Err(io::ErrorKind::StorageFull.into()) }
        }
        fn broken_disk(path: &Path, bytes: &[u8]) -> io::Result<()> {
            std::fs::write(path, &bytes[..bytes.len() / 2])?;
            Err(io::ErrorKind::StorageFull.into())
        }
        let mut f = fixture();
        std::fs::write(f.path("a"), "short").unwrap();
        f.files.put = full_disk;
        let write = |f: &Fixture, name: &str, old: Option<&str>| {
            let new = b"longer than the disk";
            f.files.write(&f.path(name), old.map(str::as_bytes), new).unwrap_err().to_string()
        };
        let plain = io::Error::from(io::ErrorKind::StorageFull).to_string();
        assert_eq!(write(&f, "a", Some("short")), plain);
        assert_eq!(f.content("a").as_deref(), Some("short"));
        assert_eq!(write(&f, "new", None), plain);
        assert_eq!(f.content("new"), None);
        assert!(f.files.take_changes().is_empty());

        // Even then, nothing is gone for good.
        f.files.put = broken_disk;
        let error = write(&f, "a", Some("short"));
        let (_, place) = error.split_once("what was in it before is in ").unwrap();
        assert_eq!(std::fs::read_to_string(place).unwrap(), "short");
    }

    #[test]
    fn what_a_formatter_does_can_be_undone_too() {
        let f = fixture();
        std::fs::write(f.path("a"), "1").unwrap();
        let mut changes = f.write("a", "x  =  1");
        let watch = f.files.watch();
        std::fs::write(f.path("a"), "x = 1").unwrap();
        drop(watch);
        changes.extend(f.files.take_changes());
        assert_eq!(changes.len(), 2);
        f.files.switch(&reversed(&changes), &[], &changes);
        assert_eq!(f.content("a").as_deref(), Some("1"));

        // What happened before the command began was not its doing.
        let mut changes = f.write("a", "x  =  2");
        std::fs::write(f.path("a"), "x  =  2, mine").unwrap();
        let (first, second) = (f.files.watch(), f.files.watch());
        std::fs::write(f.path("a"), "x = 2, mine").unwrap();
        drop(first);
        drop(second);
        changes.extend(f.files.take_changes());
        assert_eq!(changes.len(), 2);
        assert_eq!(f.files.switch(&reversed(&changes), &[], &changes).skipped.len(), 1);
        assert_eq!(f.content("a").as_deref(), Some("x = 2, mine"));
        assert_eq!(f.files.switch(&changes[1..], &[], &changes).restored.len(), 1);
        assert_eq!(f.content("a").as_deref(), Some("x  =  2, mine"));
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
