//! The clipboard, through the programs that the systems have for it.

use std::{process::Stdio, time::Duration};

use base64::{Engine as _, engine::general_purpose::STANDARD};
use tokio::{io::AsyncWriteExt, process::Command};

use crate::{
    proc::{Rest, capture, which},
    tools::files::decode_image,
    types::ImageSource,
};

const TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Debug, PartialEq)]
pub enum Content {
    Image(ImageSource),
    Files(Vec<String>),
    Text(String),
}

/// Copies through the terminal, which also works from another machine.
pub fn sequence(text: &str) -> String {
    format!("\x1b]52;c;{}\x07", STANDARD.encode(text))
}

fn is_remote() -> bool {
    ["SSH_CONNECTION", "SSH_TTY"].iter().any(|name| std::env::var_os(name).is_some())
}

/// Copies a text. Returns false if only the terminal could do it.
pub async fn copy(text: &str) -> bool {
    if is_remote() {
        return false;
    }
    let programs: &[&[&str]] = if cfg!(windows) {
        &[&["powershell", "-NoProfile", "-NonInteractive", "-Command", COPY_ON_WINDOWS]]
    } else if cfg!(target_os = "macos") {
        &[&["pbcopy"]]
    } else {
        &[&["wl-copy"], &["xclip", "-selection", "clipboard"], &["xsel", "-ib"]]
    };
    for program in programs {
        let Some(path) = which(program[0]) else { continue };
        // Some of these stay behind to hand out the text, so they must not be stopped.
        let child = Command::new(path)
            .args(&program[1..])
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn();
        let Ok(mut child) = child else { continue };
        let work = async {
            let mut stdin = child.stdin.take()?;
            stdin.write_all(text.as_bytes()).await.ok()?;
            drop(stdin);
            child.wait().await.ok()
        };
        if let Ok(Some(status)) = tokio::time::timeout(TIMEOUT, work).await
            && status.success()
        {
            return true;
        }
    }
    false
}

const COPY_ON_WINDOWS: &str = "$in = New-Object IO.StreamReader([Console]::OpenStandardInput(), [Text.Encoding]::UTF8); Set-Clipboard -Value $in.ReadToEnd()";

const PASTE_ON_WINDOWS: &str = "
$ErrorActionPreference = 'Stop'
Add-Type -AssemblyName System.Windows.Forms, System.Drawing
$board = [System.Windows.Forms.Clipboard]
function Out-Text($kind, $text) {
  $kind + ' ' + [Convert]::ToBase64String([Text.Encoding]::UTF8.GetBytes($text))
}
if ($board::ContainsFileDropList()) {
  Out-Text 'files' (@($board::GetFileDropList()) -join [char]10)
} elseif ($board::ContainsImage()) {
  $stream = New-Object System.IO.MemoryStream
  $board::GetImage().Save($stream, [System.Drawing.Imaging.ImageFormat]::Png)
  'image ' + [Convert]::ToBase64String($stream.ToArray())
} elseif ($board::ContainsText()) {
  Out-Text 'text' $board::GetText()
}";

const PASTE_ON_MACOS: &str = r#"
file=$(mktemp) || exit 1
trap 'rm -f "$file"' EXIT
if osascript -e 'on run argv' \
  -e 'set picture to the clipboard as «class PNGf»' \
  -e 'set target to open for access POSIX file (item 1 of argv) with write permission' \
  -e 'write picture to target' -e 'close access target' -e 'end run' "$file" >/dev/null 2>&1 &&
  [ -s "$file" ]; then
  printf 'image '; base64 <"$file" | tr -d '\n'
else
  printf 'text '; pbpaste | base64 | tr -d '\n'
fi"#;

const PASTE_ON_LINUX: &str = r#"
if [ -n "$WAYLAND_DISPLAY" ] && command -v wl-paste >/dev/null; then
  if wl-paste --list-types | grep -qx image/png; then
    printf 'image '; wl-paste --type image/png | base64 | tr -d '\n'
  else
    printf 'text '; wl-paste --no-newline | base64 | tr -d '\n'
  fi
elif command -v xclip >/dev/null; then
  if xclip -selection clipboard -t TARGETS -o 2>/dev/null | grep -qx image/png; then
    printf 'image '; xclip -selection clipboard -t image/png -o | base64 | tr -d '\n'
  else
    printf 'text '; xclip -selection clipboard -o 2>/dev/null | base64 | tr -d '\n'
  fi
else
  exit 127
fi"#;

/// Reads the clipboard. `None` if it is empty.
pub async fn paste() -> Result<Option<Content>, String> {
    if is_remote() {
        return Err("The clipboard of your own computer cannot be read from here. Paste with your terminal, or write @ and the path of an image.".into());
    }
    let mut command = if cfg!(windows) {
        let mut command = Command::new("powershell");
        command.args(["-NoProfile", "-NonInteractive", "-STA", "-Command", PASTE_ON_WINDOWS]);
        command
    } else {
        let mut command = Command::new("sh");
        let script = if cfg!(target_os = "macos") { PASTE_ON_MACOS } else { PASTE_ON_LINUX };
        command.args(["-c", script]);
        command
    };
    command.env_remove("PSModulePath");
    let output = capture(command, None, TIMEOUT, Rest::Stop).await;
    let output = output.map_err(|error| error.to_string())?;
    if output.code == Some(127) {
        return Err("Install wl-clipboard or xclip to paste images.".into());
    }
    parse(output.stdout.trim())
}

/// Reads what the scripts print: the kind and the content.
fn parse(output: &str) -> Result<Option<Content>, String> {
    let Some((kind, data)) = output.split_once(' ') else { return Ok(None) };
    if kind == "image" {
        return decode_image(data).map(|image| Some(Content::Image(image)));
    }
    let bytes = STANDARD.decode(data).map_err(|_| "the clipboard could not be read")?;
    let text = String::from_utf8_lossy(&bytes).into_owned();
    Ok(match kind {
        _ if text.is_empty() => None,
        "files" => Some(Content::Files(text.lines().map(str::to_owned).collect())),
        _ => Some(Content::Text(text)),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_output_of_the_scripts_is_read() {
        let text = |kind: &str, text: &str| parse(&format!("{kind} {}", STANDARD.encode(text)));
        assert_eq!(text("text", "ä b\n"), Ok(Some(Content::Text("ä b\n".into()))));
        let files = Content::Files(vec![r"C:\a b.png".into(), "c".into()]);
        assert_eq!(text("files", "C:\\a b.png\nc"), Ok(Some(files)));
        assert_eq!(text("text", ""), Ok(None));
        assert_eq!(parse(""), Ok(None));
        assert!(text("image", "not an image").is_err());
        let png = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8DwHwAFBQIAX8jx0gAAAABJRU5ErkJggg==";
        assert!(matches!(parse(&format!("image {png}")), Ok(Some(Content::Image(_)))));
        assert!(parse(&format!("image {}", &png[..80])).is_err());
        assert_eq!(sequence("hi"), "\x1b]52;c;aGk=\x07");
    }
}
