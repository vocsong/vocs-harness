//! The session tree: an append-only JSONL file whose entries form a tree.
//!
//! The first line is a [`Header`]. Every other line is an [`Entry`] with an id and the id of its
//! parent. The conversation is the path from the root to the current leaf, so going back to an
//! earlier point and continuing from there keeps both branches in one file.

pub mod list;

use std::{
    collections::HashMap,
    fs::{File, OpenOptions},
    io::{Read, Seek, SeekFrom, Write},
    ops::Range,
    path::{Path, PathBuf},
};

use anyhow::{Context as _, bail};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::{
    checkpoints::Cause,
    permissions::Mode,
    types::{Block, Effort, Message, Origin, ResultContent, ToolResult, ToolSpec, Usage},
    util::{now, random_id},
};

pub const VERSION: u32 = 1;

/// The beginning of the id of a session, for names of files. A session that comes from elsewhere can
/// have any id, also `../..`.
pub fn short_id(id: &str) -> String {
    let is_plain = |c: &char| c.is_ascii_alphanumeric() || matches!(c, '-' | '_');
    let short: String = id.chars().filter(is_plain).take(12).collect();
    if short.is_empty() { "unnamed".into() } else { short }
}

/// What a tool call gets as its result when the harness stopped before the tool finished.
pub const INTERRUPTED: &str = "The harness stopped before this call finished. It may have run in full, in part or not at all.";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Header {
    #[serde(rename = "type")]
    pub kind: String,
    pub version: u32,
    pub id: String,
    pub timestamp: String,
    pub cwd: PathBuf,
    /// The session this one was forked from, or that started it as a subagent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Entry {
    pub id: String,
    pub parent_id: Option<String>,
    pub timestamp: String,
    #[serde(flatten)]
    pub kind: EntryKind,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum EntryKind {
    /// The system prompt and tools, frozen until the next compaction.
    Prefix(Prefix),
    Message {
        message: Message,
    },
    Model {
        provider: String,
        model: String,
        /// Only until the agent is done, because a command wants it so.
        #[serde(default)]
        lent: bool,
    },
    Effort {
        level: Effort,
        #[serde(default)]
        lent: bool,
    },
    Mode {
        mode: Mode,
    },
    /// Starts a fresh context. The entries after it hold everything that the model still sees.
    Compaction {
        trigger: String,
        tokens_before: u64,
        #[serde(default)]
        usage: Usage,
    },
    /// A file that a tool changed. The values are content hashes in the checkpoint store, or `None`
    /// where the file did not exist.
    FileChange {
        path: PathBuf,
        before: Option<String>,
        after: Option<String>,
        #[serde(default)]
        cause: Cause,
    },
    /// A subagent, so that it can be resumed.
    Agent {
        agent: String,
        kind: String,
        description: String,
        session: Option<PathBuf>,
    },
    /// Tokens spent outside the conversation, by subagents.
    Spend {
        source: String,
        usage: Usage,
    },
    Label {
        target: String,
        label: Option<String>,
    },
    Name {
        name: String,
    },
    /// Moves the leaf without adding to the conversation.
    Head {
        target: Option<String>,
    },
    /// The provider refused the images of a message. From here on, a text stands in their place.
    NoImages {
        target: String,
        reason: String,
    },
    /// Data that an extension keeps with the session.
    Custom {
        name: String,
        data: Value,
    },
    /// An entry written by a newer version.
    #[serde(untagged)]
    Unknown(Value),
}

/// The part of a request that comes before the messages.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct Prefix {
    pub system: String,
    pub tools: Vec<ToolSpec>,
    /// Whether Claude models also get Anthropic's own web search.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub web_search: bool,
    /// The effort that the context started with. Later changes are messages.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<Effort>,
}

/// What the current path adds up to.
#[derive(Debug, Clone, Default)]
pub struct Context {
    pub prefix: Option<Prefix>,
    pub messages: Vec<Message>,
    /// What the user chose.
    pub model: Option<(String, String)>,
    pub effort: Option<Effort>,
    /// What was recorded last, which can also be only for a while.
    pub last_model: Option<(String, String)>,
    pub last_effort: Option<Effort>,
    pub mode: Option<Mode>,
}

#[derive(Debug)]
pub struct Session {
    pub header: Header,
    entries: Vec<Entry>,
    index: HashMap<String, usize>,
    leaf: Option<String>,
    /// `None` keeps the session in memory only.
    path: Option<PathBuf>,
    file: Option<File>,
    /// How many bytes and entries the file has for certain. The other entries come in with the next
    /// attempt to save them.
    saved_len: u64,
    saved: usize,
    /// The file ends in the middle of a line, after a crash.
    is_cut_off: bool,
    /// Why the last attempt to save failed.
    problem: Option<String>,
    _lock: Option<Lock>,
    /// Lines that could not be read, for example after a crash.
    pub damaged_lines: usize,
}

/// Keeps a second process from writing to the same session.
#[derive(Debug)]
struct Lock {
    path: PathBuf,
    _file: File,
}

impl Lock {
    fn take(session: &Path) -> anyhow::Result<Self> {
        let mut path = session.as_os_str().to_owned();
        path.push(".lock");
        let path = PathBuf::from(path);
        let file = OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(&path)
            .with_context(|| format!("cannot create {}", path.display()))?;
        match file.try_lock() {
            Ok(()) => Ok(Self { path, _file: file }),
            Err(std::fs::TryLockError::WouldBlock) => {
                bail!("this session is open in another process; use --fork to continue a copy")
            }
            // Some network file systems have no locks. Going on is better than refusing to work.
            Err(std::fs::TryLockError::Error(_)) => Ok(Self { path, _file: file }),
        }
    }
}

impl Drop for Lock {
    fn drop(&mut self) {
        let _ = self._file.unlock();
        let _ = std::fs::remove_file(&self.path);
    }
}

impl Session {
    /// Starts a session. With a folder, it is saved there once it has a message.
    pub fn create(dir: Option<&Path>, cwd: &Path, parent: Option<String>) -> Self {
        let id = random_id(32);
        let timestamp = now();
        let path = dir.map(|dir| {
            let stamp: String =
                timestamp.chars().take(19).map(|c| if c == ':' { '-' } else { c }).collect();
            dir.join(format!("{stamp}_{}.jsonl", &id[..12]))
        });
        let header = Header {
            kind: "session".into(),
            version: VERSION,
            id,
            timestamp,
            cwd: cwd.to_owned(),
            parent,
        };
        Self::new(header, path)
    }

    fn new(header: Header, path: Option<PathBuf>) -> Self {
        Self {
            header,
            entries: Vec::new(),
            index: HashMap::new(),
            leaf: None,
            path,
            file: None,
            saved_len: 0,
            saved: 0,
            is_cut_off: false,
            problem: None,
            _lock: None,
            damaged_lines: 0,
        }
    }

    /// Opens a saved session to continue it.
    pub fn open(path: &Path) -> anyhow::Result<Self> {
        let lock = Lock::take(path)?;
        let mut session = Self::read(path)?;
        let mut file = OpenOptions::new()
            .read(true)
            .append(true)
            .open(path)
            .with_context(|| format!("cannot open {}", path.display()))?;
        let mut last = [0];
        session.saved_len = file.seek(SeekFrom::End(-1))? + 1;
        file.read_exact(&mut last)?;
        session.is_cut_off = last[0] != b'\n';
        session.saved = session.entries.len();
        session.file = Some(file);
        session._lock = Some(lock);
        Ok(session)
    }

    /// Reads a saved session without locking it. Do not append to the result.
    pub fn read(path: &Path) -> anyhow::Result<Self> {
        let bytes =
            std::fs::read(path).with_context(|| format!("cannot read {}", path.display()))?;
        let text = String::from_utf8_lossy(&bytes);
        let mut lines = text.lines();
        let header: Header = lines
            .next()
            .and_then(|line| serde_json::from_str(line).ok())
            .filter(|header: &Header| header.kind == "session")
            .with_context(|| format!("{} is not a session file", path.display()))?;
        if header.version > VERSION {
            bail!("{} was written by a newer version (format {})", path.display(), header.version);
        }
        let mut session = Self::new(header, Some(path.to_owned()));
        for line in lines.filter(|line| !line.trim().is_empty()) {
            match serde_json::from_str::<Entry>(line) {
                Ok(entry) => session.insert(entry),
                Err(_) => session.damaged_lines += 1,
            }
        }
        Ok(session)
    }

    fn insert(&mut self, entry: Entry) {
        self.leaf = match &entry.kind {
            EntryKind::Head { target } => target.clone(),
            // These describe other entries, so they do not extend the conversation.
            EntryKind::Label { .. } | EntryKind::Name { .. } | EntryKind::Spend { .. } => {
                self.leaf.take()
            }
            _ => Some(entry.id.clone()),
        };
        self.index.insert(entry.id.clone(), self.entries.len());
        self.entries.push(entry);
    }

    pub fn id(&self) -> &str {
        &self.header.id
    }

    pub fn path(&self) -> Option<&Path> {
        self.path.as_deref()
    }

    pub fn leaf(&self) -> Option<&str> {
        self.leaf.as_deref()
    }

    pub fn entries(&self) -> &[Entry] {
        &self.entries
    }

    pub fn entry(&self, id: &str) -> Option<&Entry> {
        self.index.get(id).map(|&at| &self.entries[at])
    }

    /// Adds an entry after the current leaf and returns its id. The conversation goes on even if
    /// it cannot be saved: [`problem`](Self::problem) tells why, and the next call tries it again.
    pub fn append(&mut self, kind: EntryKind) -> String {
        self.append_all([kind]).pop().expect("one entry has one id")
    }

    /// Adds entries that only make sense together. They reach the file at once.
    pub fn append_all(&mut self, kinds: impl IntoIterator<Item = EntryKind>) -> Vec<String> {
        let mut ids = Vec::new();
        for kind in kinds {
            let mut id = random_id(8);
            while self.index.contains_key(&id) {
                id = random_id(8);
            }
            ids.push(id.clone());
            self.insert(Entry { id, parent_id: self.leaf.clone(), timestamp: now(), kind });
        }
        self.save();
        ids
    }

    pub fn append_message(&mut self, message: Message) -> String {
        self.append(EntryKind::Message { message })
    }

    /// Why the last entries are not in the file.
    pub fn problem(&self) -> Option<&str> {
        self.problem.as_deref()
    }

    /// Writes what is not in the file yet. An unused session leaves no file.
    pub fn save(&mut self) {
        let is_message = |entry: &Entry| matches!(entry.kind, EntryKind::Message { .. });
        let is_unused = self.file.is_none() && !self.entries.iter().any(is_message);
        if self.path.is_none() || is_unused || self.saved == self.entries.len() {
            return;
        }
        self.problem = self.write(self.saved..self.entries.len()).err().map(|e| format!("{e:#}"));
    }

    fn write(&mut self, entries: Range<usize>) -> anyhow::Result<()> {
        let path = self.path.as_deref().context("the session has no file")?;
        if self.file.is_none() {
            if let Some(dir) = path.parent() {
                std::fs::create_dir_all(dir)
                    .with_context(|| format!("cannot create {}", dir.display()))?;
            }
            if self._lock.is_none() {
                self._lock = Some(Lock::take(path)?);
            }
            let file = OpenOptions::new().create_new(true).append(true).open(path);
            self.file = Some(file.with_context(|| format!("cannot create {}", path.display()))?);
        }
        let mut text = String::new();
        if self.saved_len == 0 {
            text = serde_json::to_string(&self.header)? + "\n";
        } else if self.is_cut_off {
            text.push('\n');
        }
        let end = entries.end;
        for entry in &self.entries[entries] {
            text += &serde_json::to_string(entry)?;
            text.push('\n');
        }
        let cannot_write = || format!("cannot write {}", path.display());
        if self.problem.is_some() {
            // What the attempt before this one left there could end in the middle of a line.
            let file = OpenOptions::new().write(true).open(path).with_context(cannot_write)?;
            file.set_len(self.saved_len).with_context(cannot_write)?;
        }
        // One write, so that a crash cannot interleave or split entries.
        let file = self.file.as_mut().context("the file is not open")?;
        file.write_all(text.as_bytes()).with_context(cannot_write)?;
        self.saved_len += text.len() as u64;
        self.saved = end;
        self.is_cut_off = false;
        Ok(())
    }

    /// Moves the leaf, so that the next entry starts a new branch there. `None` is the very start.
    pub fn checkout(&mut self, target: Option<&str>) -> anyhow::Result<()> {
        if let Some(id) = target
            && !self.index.contains_key(id)
        {
            bail!("no entry {id} in this session");
        }
        if self.leaf.as_deref() != target {
            self.append(EntryKind::Head { target: target.map(str::to_owned) });
        }
        Ok(())
    }

    /// The entries from the root to `id`.
    pub fn path_to(&self, id: Option<&str>) -> Vec<&Entry> {
        let mut path = Vec::new();
        let mut next = id;
        while let Some(entry) = next.and_then(|id| self.entry(id)) {
            path.push(entry);
            // A damaged file could hold a loop.
            if path.len() > self.entries.len() {
                break;
            }
            next = entry.parent_id.as_deref();
        }
        path.reverse();
        path
    }

    pub fn current_path(&self) -> Vec<&Entry> {
        self.path_to(self.leaf())
    }

    pub fn context(&self) -> Context {
        let mut context = Context::default();
        // The entries that the messages come from.
        let mut ids = Vec::new();
        for entry in self.current_path() {
            match &entry.kind {
                EntryKind::Prefix(prefix) => context.prefix = Some(prefix.clone()),
                EntryKind::Message { message } => {
                    context.messages.push(message.clone());
                    ids.push(&entry.id);
                }
                EntryKind::Compaction { .. } => {
                    context.messages.clear();
                    ids.clear();
                    context.prefix = None;
                }
                EntryKind::NoImages { target, reason } => {
                    if let Some(at) = ids.iter().position(|id| *id == target) {
                        context.messages[at].leave_out_images(reason);
                    }
                }
                EntryKind::Model { provider, model, lent } => {
                    context.last_model = Some((provider.clone(), model.clone()));
                    if !lent {
                        context.model = context.last_model.clone();
                    }
                }
                EntryKind::Effort { level, lent } => {
                    context.last_effort = Some(*level);
                    if !lent {
                        context.effort = context.last_effort;
                    }
                }
                EntryKind::Mode { mode } => context.mode = Some(*mode),
                _ => {}
            }
        }
        context
    }

    /// The messages with images that no reply has come to yet.
    pub fn new_images(&self) -> Vec<String> {
        let mut found = Vec::new();
        let mut left_out = Vec::new();
        for entry in self.current_path().into_iter().rev() {
            match &entry.kind {
                EntryKind::Compaction { .. }
                | EntryKind::Message { message: Message::Assistant(_) } => break,
                EntryKind::NoImages { target, .. } => left_out.push(target),
                EntryKind::Message { message }
                    if message.has_images() && !left_out.contains(&&entry.id) =>
                {
                    found.push(entry.id.clone());
                }
                _ => {}
            }
        }
        found
    }

    /// Copies the path to `at` into a new session.
    pub fn fork(&self, dir: Option<&Path>, at: Option<&str>) -> Self {
        let mut fork = Self::create(dir, &self.header.cwd, Some(self.header.id.clone()));
        for entry in self.path_to(at) {
            fork.insert(entry.clone());
        }
        fork.save();
        fork
    }

    /// Answers tool calls that never got a result, for example after a crash. The API rejects a
    /// conversation with an open tool call.
    pub fn close_open_calls(&mut self) -> usize {
        let messages = self.context().messages;
        let Some(Message::Assistant(last)) = messages
            .iter()
            .rev()
            .find(|message| !matches!(message, Message::Note { .. } | Message::Effort { .. }))
        else {
            return 0;
        };
        let calls = last.tool_calls();
        if calls.is_empty() {
            return 0;
        }
        let results = calls
            .iter()
            .map(|call| ToolResult {
                tool_use_id: call.id.clone(),
                tool_name: call.name.clone(),
                content: vec![ResultContent::text(INTERRUPTED)],
                is_error: true,
                details: None,
            })
            .collect();
        self.append_message(Message::ToolResults { results });
        calls.len()
    }

    /// The name that the user gave the session.
    pub fn name(&self) -> Option<&str> {
        self.entries.iter().rev().find_map(|entry| match &entry.kind {
            EntryKind::Name { name } => Some(name.as_str()),
            _ => None,
        })
    }

    pub fn labels(&self) -> HashMap<&str, &str> {
        let mut labels = HashMap::new();
        for entry in &self.entries {
            if let EntryKind::Label { target, label } = &entry.kind {
                match label {
                    Some(label) => labels.insert(target.as_str(), label.as_str()),
                    None => labels.remove(target.as_str()),
                };
            }
        }
        labels
    }

    /// The messages that a person wrote on the current path, oldest first: entry id and text.
    pub fn prompts(&self) -> Vec<(String, String)> {
        self.current_path()
            .into_iter()
            .filter_map(|entry| match &entry.kind {
                EntryKind::Message { message: Message::User { content, origin } }
                    if origin.is_human() =>
                {
                    let text: Vec<&str> = content.iter().filter_map(Block::as_text).collect();
                    Some((entry.id.clone(), text.join("\n")))
                }
                _ => None,
            })
            .collect()
    }

    /// Everything spent in this session, on every branch.
    pub fn total_usage(&self) -> Usage {
        let mut total = Usage::default();
        for entry in &self.entries {
            match &entry.kind {
                EntryKind::Message { message: Message::Assistant(message) } => {
                    total.add(&message.usage)
                }
                EntryKind::Compaction { usage, .. } | EntryKind::Spend { usage, .. } => {
                    total.add(usage);
                }
                _ => {}
            }
        }
        total
    }

    /// The last reply on the current path that reported its size, unless a compaction came later.
    pub fn context_tokens(&self) -> Option<u64> {
        for entry in self.current_path().into_iter().rev() {
            match &entry.kind {
                EntryKind::Compaction { .. } => return None,
                EntryKind::Message { message: Message::Assistant(message) }
                    if message.usage.context_tokens() > 0 =>
                {
                    return Some(message.usage.context_tokens());
                }
                _ => {}
            }
        }
        None
    }
}

/// Whether a message starts an exchange that a person began.
pub fn is_prompt(kind: &EntryKind) -> bool {
    matches!(kind, EntryKind::Message { message: Message::User { origin, .. } }
        if matches!(origin, Origin::Prompt | Origin::Steer | Origin::FollowUp))
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::types::{AssistantMessage, ImageSource, StopReason};

    fn assistant(text: &str) -> Message {
        Message::Assistant(AssistantMessage {
            content: vec![Block::text(text)],
            ..Default::default()
        })
    }

    fn calls(ids: &[&str]) -> Message {
        Message::Assistant(AssistantMessage {
            content: ids
                .iter()
                .map(|id| Block::tool_use(*id, "bash", json!({"command": "x"})))
                .collect(),
            stop_reason: StopReason::ToolUse,
            ..Default::default()
        })
    }

    fn texts(session: &Session) -> Vec<String> {
        session.context().messages.iter().map(Message::text).collect()
    }

    #[test]
    fn an_unused_session_leaves_no_file() {
        let dir = tempfile::tempdir().unwrap();
        let mut session = Session::create(Some(dir.path()), dir.path(), None);
        session.append(EntryKind::Effort { level: Effort::High, lent: false });
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
        session.append_message(Message::user("hi"));
        let path = session.path().unwrap().to_owned();
        drop(session);
        let session = Session::open(&path).unwrap();
        assert_eq!(session.context().effort, Some(Effort::High));
        assert_eq!(texts(&session), ["hi"]);
    }

    #[test]
    fn branches_share_a_file_and_keep_their_own_path() {
        let dir = tempfile::tempdir().unwrap();
        let mut session = Session::create(Some(dir.path()), dir.path(), None);
        session.append_message(Message::user("a"));
        let fork_point = session.append_message(assistant("b"));
        session.append_message(Message::user("c"));
        let old_leaf = session.append_message(assistant("d"));
        session.checkout(Some(&fork_point)).unwrap();
        session.append_message(Message::user("e"));
        assert_eq!(texts(&session), ["a", "b", "e"]);

        let path = session.path().unwrap().to_owned();
        drop(session);
        let mut session = Session::open(&path).unwrap();
        assert_eq!(texts(&session), ["a", "b", "e"]);
        session.checkout(Some(&old_leaf)).unwrap();
        assert_eq!(texts(&session), ["a", "b", "c", "d"]);
        drop(session);
        // The leaf is remembered even if nothing was added after moving it.
        assert_eq!(texts(&Session::open(&path).unwrap()), ["a", "b", "c", "d"]);
    }

    #[test]
    fn a_compaction_starts_a_fresh_context() {
        let mut session = Session::create(None, Path::new("/w"), None);
        session.append(EntryKind::Prefix(Prefix { system: "old".into(), ..Default::default() }));
        session.append_message(Message::user("a"));
        session.append(EntryKind::Compaction {
            trigger: "manual".into(),
            tokens_before: 10,
            usage: Usage::default(),
        });
        assert!(session.context().prefix.is_none());
        session.append_message(Message::user_from(Origin::Summary, "summary"));
        assert_eq!(texts(&session), ["summary"]);
    }

    #[test]
    fn images_that_were_refused_are_left_out_from_there_on() {
        let mut session = Session::create(None, Path::new("/w"), None);
        let image = Block::Image { source: ImageSource::base64("image/png", "x") };
        let picture = || Message::User { content: vec![image.clone()], origin: Origin::Prompt };
        session.append_message(picture());
        session.append_message(Message::Assistant(AssistantMessage::default()));
        assert!(session.new_images().is_empty(), "the reply shows that this one is fine");
        let new = session.append_message(picture());
        assert_eq!(session.new_images(), [new.as_str()]);

        session.append(EntryKind::NoImages { target: new.clone(), reason: "too odd".into() });
        assert!(session.new_images().is_empty());
        let messages = session.context().messages;
        assert!(messages[0].has_images() && !messages[2].has_images());
        assert_eq!(messages[2].text(), "[An image was here, but it could not be sent: too odd]");
        session.checkout(Some(&new)).unwrap();
        assert!(session.context().messages[2].has_images());
    }

    #[test]
    fn labels_and_names_do_not_move_the_leaf() {
        let mut session = Session::create(None, Path::new("/w"), None);
        let id = session.append_message(Message::user("a"));
        session.append(EntryKind::Label { target: id.clone(), label: Some("start".into()) });
        session.append(EntryKind::Name { name: "work".into() });
        assert_eq!(session.leaf(), Some(id.as_str()));
        assert_eq!(session.name(), Some("work"));
        assert_eq!(session.labels()[id.as_str()], "start");
    }

    #[test]
    fn open_calls_get_a_result_once() {
        let mut session = Session::create(None, Path::new("/w"), None);
        session.append_message(Message::user("a"));
        session.append_message(calls(&["1", "2"]));
        assert_eq!(session.close_open_calls(), 2);
        assert_eq!(session.close_open_calls(), 0);
        let Some(Message::ToolResults { results }) = session.context().messages.pop() else {
            panic!("no results");
        };
        assert!(results.iter().all(|result| result.is_error));
    }

    #[test]
    fn survives_a_line_cut_off_by_a_crash() {
        let dir = tempfile::tempdir().unwrap();
        let mut session = Session::create(Some(dir.path()), dir.path(), None);
        session.append_message(Message::user("a"));
        let path = session.path().unwrap().to_owned();
        drop(session);
        let mut file = OpenOptions::new().append(true).open(&path).unwrap();
        file.write_all(br#"{"id":"x","parentId":"#).unwrap();
        drop(file);
        let mut session = Session::open(&path).unwrap();
        assert_eq!(session.damaged_lines, 1);
        session.append_message(assistant("b"));
        drop(session);
        assert_eq!(texts(&Session::open(&path).unwrap()), ["a", "b"]);
    }

    #[test]
    fn a_failed_save_is_made_up_for() {
        let dir = tempfile::tempdir().unwrap();
        // Something is in the way of the folder.
        let folder = dir.path().join("sessions");
        std::fs::write(&folder, "").unwrap();
        let mut session = Session::create(Some(&folder), dir.path(), None);
        session.append_message(Message::user("a"));
        assert!(session.problem().unwrap().contains("cannot create"), "{:?}", session.problem());
        std::fs::remove_file(&folder).unwrap();
        session.append_message(assistant("b"));
        assert_eq!(session.problem(), None);

        // The disk is full for a while, and part of a line gets through.
        let path = session.path().unwrap().to_owned();
        let working = session.file.replace(File::open(&path).unwrap());
        session.append_message(Message::user("c"));
        session.append_message(assistant("d"));
        assert!(session.problem().unwrap().contains("cannot write"), "{:?}", session.problem());
        assert_eq!(texts(&session), ["a", "b", "c", "d"]);
        let mut file = OpenOptions::new().append(true).open(&path).unwrap();
        file.write_all(br#"{"id":"#).unwrap();
        session.file = working;
        session.append_message(Message::user("e"));
        assert_eq!(session.problem(), None);
        drop(session);
        let session = Session::open(&path).unwrap();
        assert_eq!(texts(&session), ["a", "b", "c", "d", "e"]);
        assert_eq!((session.damaged_lines, session.entries().len()), (0, 5));
    }

    #[test]
    fn a_session_opens_only_once() {
        let dir = tempfile::tempdir().unwrap();
        let mut session = Session::create(Some(dir.path()), dir.path(), None);
        session.append_message(Message::user("a"));
        let path = session.path().unwrap().to_owned();
        let error = Session::open(&path).unwrap_err().to_string();
        assert!(error.contains("another process"), "{error}");
        assert!(Session::read(&path).is_ok());
        drop(session);
        assert!(Session::open(&path).is_ok());
    }

    #[test]
    fn forks_copy_the_path() {
        let dir = tempfile::tempdir().unwrap();
        let mut session = Session::create(Some(dir.path()), dir.path(), None);
        let first = session.append_message(Message::user("a"));
        session.append_message(assistant("b"));
        let fork = session.fork(Some(dir.path()), Some(&first));
        assert_eq!(texts(&fork), ["a"]);
        assert_eq!(fork.header.parent.as_deref(), Some(session.id()));
        assert_ne!(fork.path(), session.path());
    }

    #[test]
    fn a_file_from_elsewhere_can_have_a_short_id() {
        let session = Session::create(None, Path::new("/work"), None);
        assert_eq!(short_id(session.id()).len(), 12);
        for (id, short) in
            [("abc", "abc"), ("../../..", "unnamed"), ("../a/b", "ab"), ("", "unnamed")]
        {
            assert_eq!(short_id(id), short);
        }
    }

    #[test]
    fn keeps_entries_from_newer_versions() {
        let line = r#"{"id":"1","parentId":null,"timestamp":"t","type":"hologram","data":3}"#;
        let entry: Entry = serde_json::from_str(line).unwrap();
        assert!(matches!(entry.kind, EntryKind::Unknown(_)));
    }
}
