//! Builds a prompt from arguments, attached files and piped input.

use std::{
    io::{IsTerminal, Read},
    path::Path,
    sync::mpsc,
    time::Duration,
};

use anyhow::{Context as _, bail};

use crate::{
    agent::UserInput,
    paths, read,
    tools::{
        files::{image, image_type},
        output::{MAX_BYTES, MAX_LINES, clean, head},
    },
    types::{Block, Origin},
};

/// How long piped input may take to begin when there is a prompt without it.
const PATIENCE: Duration = Duration::from_secs(3);

/// Reads piped input, if there is any. Some programs start others with a pipe that they never
/// write to and never close, so input that is not `needed` has to begin soon.
pub fn piped(needed: bool) -> anyhow::Result<Option<String>> {
    let mut stdin = std::io::stdin();
    if stdin.is_terminal() {
        return Ok(None);
    }
    let (sender, begins) = mpsc::channel();
    let reader = std::thread::spawn(move || -> std::io::Result<Vec<u8>> {
        let mut bytes = vec![0; 8192];
        let count = stdin.read(&mut bytes);
        let _ = sender.send(());
        bytes.truncate(count?);
        stdin.read_to_end(&mut bytes)?;
        Ok(bytes)
    });
    if !needed && begins.recv_timeout(PATIENCE) == Err(mpsc::RecvTimeoutError::Timeout) {
        let seconds = PATIENCE.as_secs();
        eprintln!(
            "vh: Nothing came from the pipe on stdin within {seconds} seconds, so it is ignored. `< /dev/null` avoids the wait."
        );
        return Ok(None);
    }
    let bytes = reader.join().map_err(|_| anyhow::anyhow!("cannot read the piped input"))?;
    let bytes = bytes.context("cannot read the piped input")?;
    let text = String::from_utf8_lossy(&bytes).trim_end().to_owned();
    Ok(Some(text).filter(|text| !text.is_empty()))
}

/// Attaches a file: an image as such, and anything else as text.
pub fn attach(path: &Path, shown: &str) -> anyhow::Result<Block> {
    let bytes = read::bytes(path).with_context(|| format!("cannot read {shown}"))?;
    if image_type(&bytes).is_some() {
        let source = image(&bytes).map_err(|error| anyhow::anyhow!("{shown}: {error}"))?;
        return Ok(Block::Image { source });
    }
    let Some((text, _)) = read::decode(&bytes) else {
        bail!("{shown} is neither text nor an image");
    };
    Ok(file(&text, shown))
}

/// The text of a file as a part of a prompt.
pub fn file(text: &str, shown: &str) -> Block {
    let text = clean(text);
    let part = head(text.trim_end_matches('\n'), MAX_LINES, MAX_BYTES);
    let note = if part.is_whole() {
        String::new()
    } else {
        format!("\n[Cut after line {} of {}]", part.lines, part.total_lines)
    };
    Block::text(format!("<file path=\"{shown}\">\n{}{note}\n</file>", part.text))
}

/// The name of the file if a block is one that [`file`] made.
pub fn attached(block: &Block) -> Option<&str> {
    block.as_text()?.strip_prefix("<file path=\"")?.split_once("\">\n").map(|(name, _)| name)
}

/// A prompt that is not put together yet.
pub struct Draft {
    files: Vec<Block>,
    pub text: String,
    piped: Option<String>,
}

impl Draft {
    /// Sorts the arguments. Those like `@file` name files, relative to `base`.
    pub fn new(arguments: &[String], piped: Option<String>, base: &Path) -> anyhow::Result<Self> {
        let mut files = Vec::new();
        let mut words = Vec::new();
        for argument in arguments {
            match argument.strip_prefix('@') {
                Some(path) if !path.is_empty() => {
                    files.push(attach(&paths::resolve(base, path), path)?);
                }
                _ => words.push(argument.as_str()),
            }
        }
        Ok(Self { files, text: words.join(" "), piped })
    }

    pub fn is_empty(&self) -> bool {
        self.files.is_empty() && self.text.trim().is_empty() && self.piped.is_none()
    }

    /// Puts the prompt together, unless there is nothing to say. The files come first.
    pub fn finish(self) -> Option<UserInput> {
        let Self { files: mut content, mut text, piped } = self;
        match piped {
            Some(piped) if text.trim().is_empty() => text = piped,
            Some(piped) => text = format!("{text}\n\n<piped_input>\n{piped}\n</piped_input>"),
            None => {}
        }
        if !text.trim().is_empty() {
            content.push(Block::text(text));
        }
        (!content.is_empty()).then_some(UserInput { content, origin: Origin::Prompt })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn arguments_files_and_pipes_become_one_prompt() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.txt"), "alpha\n").unwrap();
        std::fs::write(dir.path().join("b.bin"), [1, 0, 2]).unwrap();
        let build = |arguments: &[&str], piped: Option<&str>| {
            let arguments: Vec<String> = arguments.iter().map(|text| (*text).to_owned()).collect();
            Draft::new(&arguments, piped.map(str::to_owned), dir.path()).map(Draft::finish)
        };
        let input = build(&["fix", "@a.txt", "this"], Some("log")).unwrap().unwrap();
        assert_eq!(
            input.text(),
            "<file path=\"a.txt\">\nalpha\n</file>\nfix this\n\n<piped_input>\nlog\n</piped_input>"
        );
        assert_eq!(attached(&input.content[0]), Some("a.txt"));
        assert_eq!(attached(&input.content[1]), None);
        assert_eq!(build(&[], Some("only this")).unwrap().unwrap().text(), "only this");
        assert_eq!(build(&[], None).unwrap(), None);
        assert!(build(&["@missing"], None).is_err());
        assert!(build(&["@b.bin"], None).unwrap_err().to_string().contains("neither"));
    }
}
