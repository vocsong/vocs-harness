//! Builds a prompt from arguments, attached files and piped input.

use std::{
    io::{IsTerminal, Read},
    path::Path,
};

use anyhow::{Context as _, bail};

use crate::{
    agent::{UserInput, resources::Resources},
    paths,
    tools::{
        files::{image, image_type},
        output::{MAX_BYTES, MAX_LINES, clean, head},
    },
    types::{Block, Origin},
};

/// Reads piped input, if there is any.
pub fn piped() -> anyhow::Result<Option<String>> {
    let mut stdin = std::io::stdin();
    if stdin.is_terminal() {
        return Ok(None);
    }
    let mut bytes = Vec::new();
    stdin.read_to_end(&mut bytes).context("cannot read the piped input")?;
    let text = String::from_utf8_lossy(&bytes).trim_end().to_owned();
    Ok(Some(text).filter(|text| !text.is_empty()))
}

/// Attaches a file: an image as such, and anything else as text.
pub fn attach(path: &Path, shown: &str) -> anyhow::Result<Block> {
    let bytes = std::fs::read(path).with_context(|| format!("cannot read {shown}"))?;
    if image_type(&bytes).is_some() {
        let source = image(&bytes).map_err(|error| anyhow::anyhow!("{shown}: {error}"))?;
        return Ok(Block::Image { source });
    }
    if bytes.contains(&0) {
        bail!("{shown} is neither text nor an image");
    }
    let text = clean(&String::from_utf8_lossy(&bytes));
    let part = head(text.trim_end_matches('\n'), MAX_LINES, MAX_BYTES);
    let note = if part.is_whole() {
        String::new()
    } else {
        format!("\n[Cut after line {} of {}]", part.lines, part.total_lines)
    };
    Ok(Block::text(format!("<file path=\"{shown}\">\n{}{note}\n</file>", part.text)))
}

/// Puts a prompt together. The attached files come first.
pub fn build(
    arguments: &[String],
    piped: Option<String>,
    cwd: &Path,
    resources: &Resources,
) -> anyhow::Result<Option<UserInput>> {
    let mut content = Vec::new();
    let mut words = Vec::new();
    for argument in arguments {
        match argument.strip_prefix('@') {
            Some(path) if !path.is_empty() => {
                content.push(attach(&paths::resolve(cwd, path), path)?);
            }
            _ => words.push(argument.as_str()),
        }
    }
    let mut text = words.join(" ");
    if let Some(expanded) = resources.expand(&text) {
        text = expanded.map_err(anyhow::Error::msg)?;
    }
    match piped {
        Some(piped) if text.trim().is_empty() => text = piped,
        Some(piped) => text = format!("{text}\n\n<piped_input>\n{piped}\n</piped_input>"),
        None => {}
    }
    if !text.trim().is_empty() {
        content.push(Block::text(text));
    }
    Ok((!content.is_empty()).then_some(UserInput { content, origin: Origin::Prompt }))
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
            build(&arguments, piped.map(str::to_owned), dir.path(), &Resources::default())
        };
        let input = build(&["fix", "@a.txt", "this"], Some("log")).unwrap().unwrap();
        assert_eq!(
            input.text(),
            "<file path=\"a.txt\">\nalpha\n</file>\nfix this\n\n<piped_input>\nlog\n</piped_input>"
        );
        assert_eq!(build(&[], Some("only this")).unwrap().unwrap().text(), "only this");
        assert_eq!(build(&[], None).unwrap(), None);
        assert!(build(&["@missing"], None).is_err());
        assert!(build(&["@b.bin"], None).unwrap_err().to_string().contains("neither"));
    }
}
