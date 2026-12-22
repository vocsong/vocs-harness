//! Finds saved sessions without loading them in full.

use std::{
    io::{BufRead, BufReader},
    path::{Path, PathBuf},
    time::SystemTime,
};

use anyhow::bail;
use serde::Serialize;

use super::{Entry, EntryKind, Header};
use crate::{
    paths::Home,
    types::{Message, Origin},
    util::first_line,
};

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

    fn read(path: &Path) -> Option<Self> {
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
                    if let Message::User { origin: Origin::Prompt, .. } = message {
                        summary.first_prompt = first_line(&message.text(), 200);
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::Session;

    #[test]
    fn lists_and_finds_sessions() {
        let dir = tempfile::tempdir().unwrap();
        let home = Home(dir.path().join("home"));
        let cwd = dir.path().join("project");
        let mut ids = Vec::new();
        for prompt in ["first task", "second task"] {
            let mut session = Session::create(Some(&home.sessions_for(&cwd)), &cwd, None);
            session.append_message(Message::user_from(Origin::Context, "facts")).unwrap();
            session.append_message(Message::user(prompt)).unwrap();
            ids.push(session.id().to_owned());
        }
        let mut session = Session::open(&find(&home, &cwd, &ids[0]).unwrap()).unwrap();
        session.append(EntryKind::Name { name: "renamed".into() }).unwrap();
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
    }
}
