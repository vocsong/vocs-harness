//! The session as a tree, to go to any point of it.

use std::{
    collections::{BTreeSet, HashMap, HashSet},
    path::PathBuf,
};

use super::text::tidy;
use crate::{
    cli::input::attached,
    session::{Entry, EntryKind, Session, is_prompt},
    types::{Block, ImageSource, Message},
    util::{first_line, format_tokens, plural},
};

/// An entry that the user can go to.
#[derive(Debug, PartialEq)]
pub struct Row {
    pub id: String,
    /// How far it is indented: one more after every place where the conversation splits.
    pub depth: usize,
    pub text: String,
    /// It belongs to the conversation as it is now.
    pub current: bool,
}

/// What the user wrote in a message, as it was in the field.
pub fn draft(content: &[Block]) -> (String, Vec<ImageSource>) {
    let mut text = String::new();
    let mut images = Vec::new();
    for block in content {
        match (attached(block), block) {
            (Some(name), _) => text.push_str(&format!("{} ", super::complete::mentioned(name))),
            (None, Block::Text { text: written, .. }) => text.push_str(written),
            (None, Block::Image { source }) => images.push(source.clone()),
            _ => {}
        }
    }
    (text, images)
}

/// How an entry looks in a list, if it is worth showing.
fn describe(entry: &Entry) -> Option<String> {
    let line = |text: &str| Some(first_line(&tidy(text), 200)).filter(|line| !line.is_empty());
    match &entry.kind {
        EntryKind::Message { message: Message::User { content, .. } } if is_prompt(&entry.kind) => {
            let (text, images) = draft(content);
            let text = line(&text).unwrap_or_else(|| plural(images.len(), "image"));
            Some(format!("> {text}"))
        }
        EntryKind::Message { message: message @ Message::Assistant(_) } => line(&message.text()),
        EntryKind::Compaction { tokens_before, .. } => {
            Some(format!("── summarized {} tokens ──", format_tokens(*tokens_before)))
        }
        _ => None,
    }
}

/// All branches of a session. The parts that lead on from the same point stand below each other.
pub fn rows(session: &Session) -> Vec<Row> {
    let current: HashSet<&str> =
        session.current_path().iter().map(|entry| entry.id.as_str()).collect();
    let labels = session.labels();
    let mut nodes: Vec<(&Entry, String)> = Vec::new();
    let mut children: Vec<Vec<usize>> = Vec::new();
    let mut roots = Vec::new();
    // For every entry the closest one that is shown, starting with itself.
    let mut closest: HashMap<&str, usize> = HashMap::new();
    for entry in session.entries() {
        let above = entry.parent_id.as_deref().and_then(|parent| closest.get(parent)).copied();
        let label = labels.get(entry.id.as_str());
        let text = match (describe(entry), label) {
            (Some(text), Some(label)) => Some(format!("[{}] {text}", tidy(label))),
            (None, Some(label)) => Some(format!("[{}]", tidy(label))),
            (text, None) => text,
        };
        match text {
            Some(text) => {
                closest.insert(&entry.id, nodes.len());
                match above {
                    Some(above) => children[above].push(nodes.len()),
                    None => roots.push(nodes.len()),
                }
                nodes.push((entry, text));
                children.push(Vec::new());
            }
            None => {
                closest.extend(above.map(|above| (entry.id.as_str(), above)));
            }
        }
    }

    let mut rows = Vec::with_capacity(nodes.len());
    let mut open: Vec<(usize, usize)> = Vec::new();
    let add = |found: &[usize], depth: usize, open: &mut Vec<(usize, usize)>| {
        let depth = depth + usize::from(found.len() > 1);
        open.extend(found.iter().rev().map(|node| (*node, depth)));
    };
    add(&roots, 0, &mut open);
    while let Some((node, depth)) = open.pop() {
        let (entry, text) = &nodes[node];
        rows.push(Row {
            id: entry.id.clone(),
            depth,
            text: text.clone(),
            current: current.contains(entry.id.as_str()),
        });
        add(&children[node], depth, &mut open);
    }
    rows
}

/// The files that would change on the way to an entry.
pub fn changed_files(session: &Session, entry: &str) -> BTreeSet<PathBuf> {
    let Some(target) = session.entry(entry) else { return BTreeSet::new() };
    let leaf = if is_prompt(&target.kind) { target.parent_id.as_deref() } else { Some(entry) };
    let (old, new) = (session.current_path(), session.path_to(leaf));
    let shared = old.iter().zip(&new).take_while(|(a, b)| a.id == b.id).count();
    let changes = old[shared..].iter().chain(&new[shared..]);
    let files = changes.filter_map(|entry| match &entry.kind {
        EntryKind::FileChange { path, .. } => Some(path.clone()),
        _ => None,
    });
    files.collect()
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::*;
    use crate::{cli::input::file, types::AssistantMessage};

    fn reply(text: &str) -> Message {
        let content = vec![Block::text(text)];
        Message::Assistant(AssistantMessage { content, ..AssistantMessage::default() })
    }

    fn change(path: &str) -> EntryKind {
        EntryKind::FileChange { path: path.into(), before: None, after: None }
    }

    #[test]
    fn branches_are_shown_below_each_other() {
        let mut session = Session::create(None, Path::new("."), None);
        let first = session.append_message(Message::user("first\nmore")).unwrap();
        let answer = session.append_message(reply("answer 1")).unwrap();
        session.append(change("a.txt")).unwrap();
        session.append_message(Message::user("second")).unwrap();
        let old = session.append_message(reply("answer 2")).unwrap();
        session.checkout(Some(&answer)).unwrap();
        session.append(change("b.txt")).unwrap();
        let other = session.append_message(Message::user("another way")).unwrap();
        let label = EntryKind::Label { target: other.clone(), label: Some("best".into()) };
        session.append(label).unwrap();

        let shown: Vec<String> = rows(&session)
            .iter()
            .map(|row| {
                let mark = if row.current { "*" } else { " " };
                format!("{mark}{}{}", "  ".repeat(row.depth), row.text)
            })
            .collect();
        assert_eq!(
            shown,
            ["*> first", "*answer 1", "   > second", "   answer 2", "*  [best] > another way",]
        );

        let files = |entry: &str| -> Vec<String> {
            let files = changed_files(&session, entry);
            files.iter().map(|path| path.display().to_string()).collect()
        };
        assert_eq!(files(&first), ["b.txt"]);
        assert_eq!(files(&old), ["a.txt", "b.txt"]);
        assert_eq!(files(&other), Vec::<String>::new());
    }

    #[test]
    fn a_message_becomes_what_was_written() {
        let image = ImageSource::base64("image/png", "x");
        let content = [
            file("text", "my notes.md"),
            Block::Image { source: image.clone() },
            Block::text("look at [Image #1]"),
        ];
        let (text, images) = draft(&content);
        assert_eq!(text, "@\"my notes.md\" look at [Image #1]");
        assert_eq!(images, [image]);
    }
}
