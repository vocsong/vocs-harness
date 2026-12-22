//! What the user wrote before, kept for the next time in the same folder.

use std::{
    io::{Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
};

use serde::{Deserialize, Serialize};

use crate::paths::Home;

/// How much of the end of the file is read, and how many prompts of it are used.
const MAX_BYTES: u64 = 1024 * 1024;
const MAX_PROMPTS: usize = 500;

/// Longer texts were pasted, and nobody looks for them here.
const MAX_LENGTH: usize = 20_000;

#[derive(Serialize, Deserialize)]
struct Prompt {
    cwd: PathBuf,
    text: String,
}

fn file(home: &Home) -> PathBuf {
    home.join("history.jsonl")
}

/// The prompts from a folder, oldest first.
pub fn load(home: &Home, cwd: &Path) -> Vec<String> {
    let read = || -> std::io::Result<Vec<u8>> {
        let mut file = std::fs::File::open(file(home))?;
        let length = file.metadata()?.len();
        file.seek(SeekFrom::Start(length.saturating_sub(MAX_BYTES)))?;
        let mut bytes = Vec::new();
        file.read_to_end(&mut bytes)?;
        Ok(bytes)
    };
    let bytes = read().unwrap_or_default();
    let mut prompts: Vec<String> = Vec::new();
    // The first line may be cut, and is then not valid.
    for line in bytes.split(|byte| *byte == b'\n') {
        let Ok(prompt) = serde_json::from_slice::<Prompt>(line) else { continue };
        if prompt.cwd == cwd && prompts.last() != Some(&prompt.text) {
            prompts.push(prompt.text);
        }
    }
    prompts.split_off(prompts.len().saturating_sub(MAX_PROMPTS))
}

/// Adds a prompt. If that fails, it is just not there the next time.
pub fn save(home: &Home, cwd: &Path, text: &str) {
    if text.trim().is_empty() || text.len() > MAX_LENGTH {
        return;
    }
    let prompt = Prompt { cwd: cwd.to_owned(), text: text.to_owned() };
    let write = || -> std::io::Result<()> {
        let mut line = serde_json::to_vec(&prompt)?;
        line.push(b'\n');
        std::fs::create_dir_all(&home.0)?;
        let mut options = std::fs::OpenOptions::new();
        options.create(true).append(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        options.open(file(home))?.write_all(&line)
    };
    let _ = write();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prompts_come_back_in_their_folder() {
        let dir = tempfile::tempdir().unwrap();
        let home = Home(dir.path().join("home"));
        let (a, b) = (Path::new("/a"), Path::new("/b"));
        assert!(load(&home, a).is_empty());
        for (cwd, text) in
            [(a, "one"), (b, "other"), (a, "two\nlines"), (a, "two\nlines"), (a, " ")]
        {
            save(&home, cwd, text);
        }
        save(&home, a, &"x".repeat(MAX_LENGTH + 1));
        assert_eq!(load(&home, a), ["one", "two\nlines"]);
        for number in 0..MAX_PROMPTS {
            save(&home, a, &format!("{number}"));
        }
        let prompts = load(&home, a);
        assert_eq!((prompts.len(), prompts[0].as_str()), (MAX_PROMPTS, "0"));
    }
}
