//! Finds saved sessions without loading them in full.

use std::{
    io::{BufRead, BufReader},
    path::{Path, PathBuf},
    time::SystemTime,
};

use anyhow::{Context as _, bail};
use serde::Serialize;

use super::{Entry, EntryKind, Header, Session, is_prompt};
use crate::{paths::Home, util::first_line};

#[derive(Debug, Clone, Serialize)]
pub struct Summary {
    pub id: String,
    pub path: PathBuf,
    pub cwd: PathBuf,
    pub created: String,
    #[serde(skip)]
    pub modified: SystemTime,
    pub name: Option<String>,
    pub first_prompt: String,
    pub messages: usize,
}

impl Summary {
    pub fn title(&self) -> &str {
        self.name.as_deref().unwrap_or(&self.first_prompt)
    }

    pub fn read(path: &Path) -> Option<Self> {
        let file = std::fs::File::open(path).ok()?;
        let modified = file.metadata().and_then(|meta| meta.modified()).ok()?;
        let mut lines = BufReader::new(file).split(b'\n');
        let header: Header = serde_json::from_slice(&lines.next()?.ok()?).ok()?;
        if header.kind != "session" {
            return None;
        }
        let mut summary = Self {
            id: header.id,
            path: path.to_owned(),
            cwd: header.cwd,
            created: header.timestamp,
            modified,
            name: None,
            first_prompt: String::new(),
            messages: 0,
        };
        for line in lines {
            let line = line.ok()?;
            let line = String::from_utf8_lossy(&line);
            // Parsing every line of a long session is slow, so look before parsing.
            let is_message = line.contains(r#""type":"message""#);
            summary.messages += usize::from(is_message);
            let wanted = (is_message
                && summary.first_prompt.is_empty()
                && line.contains(r#""role":"user""#))
                || line.contains(r#""type":"name""#);
            if !wanted {
                continue;
            }
            match serde_json::from_str::<Entry>(&line).map(|entry| entry.kind) {
                Ok(EntryKind::Message { message }) => {
                    let text = message.text();
                    if is_prompt(&EntryKind::Message { message }) {
                        summary.first_prompt = first_line(&text, 200);
                    }
                }
                Ok(EntryKind::Name { name }) => summary.name = Some(name),
                _ => {}
            }
        }
        Some(summary)
    }
}

/// The sessions in one folder, newest first.
pub fn in_dir(dir: &Path) -> Vec<Summary> {
    let Ok(files) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut sessions: Vec<Summary> = files
        .filter_map(|file| Some(file.ok()?.path()))
        .filter(|path| path.extension().is_some_and(|ext| ext == "jsonl"))
        .filter_map(|path| Summary::read(&path))
        .collect();
    sessions.sort_by(|a, b| b.modified.cmp(&a.modified).then(b.path.cmp(&a.path)));
    sessions
}

/// The sessions of every project, newest first.
pub fn all(home: &Home) -> Vec<Summary> {
    let Ok(dirs) = std::fs::read_dir(home.join("sessions")) else {
        return Vec::new();
    };
    let mut sessions: Vec<Summary> =
        dirs.filter_map(|dir| Some(dir.ok()?.path())).flat_map(|dir| in_dir(&dir)).collect();
    sessions.sort_by_key(|session| std::cmp::Reverse(session.modified));
    sessions
}

/// Finds a session by path, or by the start of its id. Looks in `cwd` first.
pub fn find(home: &Home, cwd: &Path, query: &str) -> anyhow::Result<PathBuf> {
    let as_path = crate::paths::resolve(cwd, query);
    if as_path.is_file() {
        return Ok(as_path);
    }
    if query.is_empty() {
        bail!("no session given");
    }
    for sessions in [in_dir(&home.sessions_for(cwd)), all(home)] {
        let mut matches = sessions.iter().filter(|session| {
            session.id.starts_with(query) || session.name.as_deref() == Some(query)
        });
        match (matches.next(), matches.next()) {
            (Some(session), None) => return Ok(session.path.clone()),
            (Some(_), Some(_)) => bail!("several sessions match \"{query}\"; give more of the id"),
            _ => {}
        }
    }
    bail!("no session matches \"{query}\"")
}

/// Finds a session by its full id. The names of the files hold the start of it.
pub fn by_id(home: &Home, id: &str) -> Option<PathBuf> {
    let end = format!("_{}.jsonl", id.get(..12)?);
    let folders = std::fs::read_dir(home.join("sessions")).ok()?;
    let files = folders.filter_map(|dir| std::fs::read_dir(dir.ok()?.path()).ok()).flatten();
    let mut paths = files.filter_map(|file| Some(file.ok()?.path()));
    paths.find(|path| {
        path.to_string_lossy().ends_with(&end)
            && Summary::read(path).is_some_and(|summary| summary.id == id)
    })
}

/// Deletes a session and those of its subagents. Fails if another process has it open.
pub fn delete(path: &Path) -> anyhow::Result<()> {
    let session = Session::open(path)?;
    let agents = path.with_file_name("agents");
    let subagents = session.entries().iter().filter_map(|entry| match &entry.kind {
        EntryKind::Agent { session: Some(path), .. } => Some(path.clone()),
        _ => None,
    });
    let subagents: Vec<PathBuf> = subagents.filter(|path| path.parent() == Some(&agents)).collect();
    drop(session);
    for path in subagents {
        let _ = std::fs::remove_file(path);
    }
    std::fs::remove_file(path).with_context(|| format!("cannot delete {}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{Message, Origin};

    #[test]
    fn lists_and_finds_sessions() {
        let dir = tempfile::tempdir().unwrap();
        let home = Home(dir.path().join("home"));
        let cwd = dir.path().join("project");
        let mut ids = Vec::new();
        for prompt in ["first task", "second task"] {
            let mut session = Session::create(Some(&home.sessions_for(&cwd)), &cwd, None);
            session.append_message(Message::user_from(Origin::Context, "facts"));
            session.append_message(Message::user(prompt));
            ids.push(session.id().to_owned());
        }
        let mut session = Session::open(&find(&home, &cwd, &ids[0]).unwrap()).unwrap();
        session.append(EntryKind::Name { name: "renamed".into() });
        drop(session);

        let sessions = in_dir(&home.sessions_for(&cwd));
        assert_eq!(sessions.len(), 2);
        let first = sessions.iter().find(|s| s.id == ids[0]).unwrap();
        assert_eq!(first.title(), "renamed");
        assert_eq!(first.first_prompt, "first task");
        assert_eq!(first.messages, 2);
        assert_eq!(all(&home).len(), 2);
        assert!(find(&home, &cwd, &ids[1][..10]).is_ok());
        assert!(find(&home, &cwd, "renamed").is_ok());
        assert!(find(&home, &cwd, "nope").is_err());
        assert!(find(&home, &cwd, "").is_err());

        assert_eq!(by_id(&home, &ids[0]).as_ref(), Some(&first.path));
        assert_eq!(by_id(&home, &ids[0][..12]), None);
        assert_eq!(by_id(&home, "é"), None);
        delete(&first.path).unwrap();
        assert_eq!(by_id(&home, &ids[0]), None);
        assert_eq!(all(&home).len(), 1);
    }
}
