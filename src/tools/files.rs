//! `read` and `write`.

use std::path::{Path, PathBuf};

use async_trait::async_trait;
use base64::Engine as _;
use serde::Deserialize;
use serde_json::{Value, json};

use super::{
    Tool, ToolContext, ToolOutput, output,
    output::{MAX_BYTES, MAX_LINES, count_lines},
    parse, text_arg,
};
use crate::{
    paths,
    permissions::Access,
    read::{self, Encoding, decode},
    types::{ImageSource, ResultContent, ToolSpec},
    util::{format_size, plural},
};

/// The API takes images of up to 5 MB after base64 encoding, which adds a third.
const MAX_IMAGE: usize = 3_750_000;
/// Larger images are rejected, and the conversation with them.
const MAX_IMAGE_SIDE: u32 = 8000;

/// Accepts Claude Code's name for the argument.
pub(super) fn rename_path(mut input: Value) -> Value {
    if let Some(object) = input.as_object_mut()
        && !object.contains_key("path")
        && let Some(path) = object.shift_remove("file_path")
    {
        object.insert("path".into(), path);
    }
    input
}

pub(super) fn path_of(input: &Value, cwd: &Path) -> PathBuf {
    paths::resolve(cwd, text_arg(input, "path"))
}

pub(super) fn path_title(input: &Value, cwd: &Path) -> String {
    paths::display(&path_of(input, cwd), cwd)
}

pub(super) fn io_error(action: &str, path: &str, error: &std::io::Error) -> ToolOutput {
    let reason = match error.kind() {
        std::io::ErrorKind::NotFound => "it does not exist".to_owned(),
        std::io::ErrorKind::PermissionDenied => "permission denied".to_owned(),
        std::io::ErrorKind::FileTooLarge => format!(
            "{error}. Use a command for a part of it, such as `grep`, `tail` or `sed -n '1000,1200p'`"
        ),
        _ => error.to_string(),
    };
    ToolOutput::error(format!("Cannot {action} {path}: {reason}."))
}

/// Like [`io_error`], but if there is no such file, it names the one that the model may have meant.
pub(super) fn cannot_open(
    action: &str,
    shown: &str,
    cwd: &Path,
    error: &std::io::Error,
) -> ToolOutput {
    let mut output = io_error(action, shown, error);
    if error.kind() == std::io::ErrorKind::NotFound
        && let Some(other) =
            without_mark(shown, cwd).or_else(|| similar_name(&paths::resolve(cwd, shown)))
        && let Some(ResultContent::Text { text }) = output.content.first_mut()
    {
        text.push_str(&format!(" There is {}.", paths::display(&other, cwd)));
    }
    output
}

/// In a message, `@src/a.rs` stands for the file `src/a.rs`, and a model may copy the sign.
fn without_mark(shown: &str, cwd: &Path) -> Option<PathBuf> {
    let path = paths::resolve(cwd, shown.trim_start().strip_prefix('@')?);
    // Nobody has agreed to contact another computer.
    (!paths::is_foreign(&path, cwd) && path.is_file()).then_some(path)
}

/// A diff for people. Very long ones are cut, because they are stored with the session.
pub(crate) fn diff(before: &str, after: &str) -> Value {
    use similar::{ChangeTag, TextDiff};

    let diff = TextDiff::from_lines(before, after);
    let count = |tag| diff.iter_all_changes().filter(|change| change.tag() == tag).count();
    let text = diff.unified_diff().context_radius(3).to_string();
    let part = output::head(&text, 1000, 100_000);
    json!({
        "diff": part.text,
        "added": count(ChangeTag::Insert),
        "removed": count(ChangeTag::Delete),
        "cut": !part.is_whole(),
    })
}

pub struct Read;

#[derive(Deserialize)]
struct ReadArgs {
    path: String,
    #[serde(default)]
    offset: Option<usize>,
    #[serde(default)]
    limit: Option<usize>,
}

#[async_trait]
impl Tool for Read {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "read".into(),
            description: format!(
                "Reads a file and returns its text exactly as it is, without line numbers. Shows at most {MAX_LINES} lines or {} KB per call; if there is more, the result says which offset to continue from. Images (PNG, JPEG, GIF, WebP) are shown as images. For a folder, it lists the entries. Read a file in full unless you know which part you need, and use this instead of cat, head or sed.",
                MAX_BYTES / 1024
            ),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "path": {"type": "string", "description": "Absolute, or relative to the working directory"},
                    "offset": {"type": "integer", "minimum": 1, "description": "The line to start at, counted from 1"},
                    "limit": {"type": "integer", "minimum": 1, "description": "How many lines to read"},
                },
                "required": ["path"],
                "additionalProperties": false,
            }),
        }
    }

    fn prepare(&self, input: Value) -> Value {
        rename_path(input)
    }

    fn access(&self, input: &Value, cwd: &Path) -> Result<Access, String> {
        Ok(Access::Read(vec![path_of(input, cwd)]))
    }

    fn title(&self, input: &Value, cwd: &Path) -> String {
        let path = path_title(input, cwd);
        let number = |name: &str| input.get(name).and_then(Value::as_u64);
        match (number("offset"), number("limit")) {
            (None, None) => path,
            (offset, None) => format!("{path}:{}-", offset.unwrap_or(1)),
            (offset, Some(limit)) => {
                let from = offset.unwrap_or(1);
                format!("{path}:{from}-{}", from + limit.max(1) - 1)
            }
        }
    }

    async fn run(&self, input: Value, cx: &ToolContext) -> ToolOutput {
        let args: ReadArgs = match parse(input) {
            Ok(args) => args,
            Err(error) => return ToolOutput::error(error),
        };
        let path = paths::resolve(&cx.cwd, &args.path);
        if path.is_dir() {
            return list_dir(&path, &args.path);
        }
        let bytes = match cx.files.read(&path) {
            Ok(bytes) => bytes,
            Err(error) => return cannot_open("read", &args.path, &cx.cwd, &error),
        };
        let seen = cx.files.last_seen(&path);
        if let Some(kind) = image_type(&bytes) {
            return read_image(&bytes, kind, &args.path, cx.images).with_seen(seen);
        }
        let Some((text, encoding)) = decode(&bytes) else {
            return ToolOutput::error(format!(
                "{} is a binary file ({}), so it is not shown.",
                args.path,
                format_size(bytes.len() as u64)
            ));
        };
        match show_lines(&text, args.offset.unwrap_or(1), args.limit) {
            Ok((mut text, summary)) => {
                if let Some(note) = note(encoding) {
                    text.push_str(&format!("\n\n[{note}]"));
                }
                ToolOutput::text(text).with_summary(summary).with_seen(seen)
            }
            Err(error) => ToolOutput::error(error),
        }
    }
}

/// The requested lines, with what to do to see the rest, and how many they are.
fn show_lines(text: &str, offset: usize, limit: Option<usize>) -> Result<(String, String), String> {
    let total = count_lines(text);
    if total == 0 {
        return Ok(("[The file is empty.]".into(), "empty".into()));
    }
    if offset > total {
        return Err(format!("There is no line {offset}: the file has {}.", plural(total, "line")));
    }
    let start = text.split_inclusive('\n').take(offset - 1).map(str::len).sum();
    let wanted = limit.unwrap_or(usize::MAX);
    let part = output::head(&text[start..], wanted.min(MAX_LINES), MAX_BYTES);
    let last = offset + part.lines - 1;
    let summary = if part.lines == total {
        plural(total, "line")
    } else {
        format!("{} of {}", part.lines, plural(total, "line"))
    };
    let text = if part.cut_line {
        format!(
            "{}\n\n[Line {offset} is longer than {} KB, so only its start is shown.{}]",
            part.text,
            MAX_BYTES / 1024,
            if offset < total {
                format!(" Use offset={} for the next line.", offset + 1)
            } else {
                String::new()
            }
        )
    } else if last == total {
        part.text
    } else {
        format!(
            "{}\n\n[Showing lines {offset}-{last} of {total}. Use offset={} to continue.]",
            part.text,
            last + 1
        )
    };
    Ok((text, summary))
}

/// What a model should know about a file that is not UTF-8.
fn note(encoding: Encoding) -> Option<&'static str> {
    match encoding {
        Encoding::Utf8 => None,
        Encoding::Utf16 => Some("The file is UTF-16."),
        Encoding::Unknown => {
            Some("The file is not UTF-8. Characters that could not be read are shown as \u{fffd}.")
        }
    }
}

fn list_dir(path: &Path, shown: &str) -> ToolOutput {
    let entries = match std::fs::read_dir(path) {
        Ok(entries) => entries,
        Err(error) => return io_error("read", shown, &error),
    };
    let mut names: Vec<String> = entries
        .flatten()
        .map(|entry| {
            let name = entry.file_name().to_string_lossy().into_owned();
            if entry.path().is_dir() { format!("{name}/") } else { name }
        })
        .collect();
    if names.is_empty() {
        return ToolOutput::text(format!("[{shown} is an empty folder.]")).with_summary("empty");
    }
    names.sort();
    let total = names.len();
    names.truncate(1000);
    let mut text = names.join("\n");
    if total > names.len() {
        text.push_str(&format!("\n\n[Showing 1000 of {total} entries.]"));
    }
    ToolOutput::text(text).with_summary(plural(total, "entry"))
}

/// A file in the same folder whose name differs only in case or extension.
fn similar_name(path: &Path) -> Option<PathBuf> {
    let name = path.file_name()?.to_string_lossy().to_lowercase();
    let stem = path.file_stem()?.to_string_lossy().to_lowercase();
    let entries: Vec<PathBuf> =
        std::fs::read_dir(path.parent()?).ok()?.flatten().map(|entry| entry.path()).collect();
    let lower =
        |part: Option<&std::ffi::OsStr>| part.map(|part| part.to_string_lossy().to_lowercase());
    entries
        .iter()
        .find(|entry| lower(entry.file_name()).as_ref() == Some(&name))
        .or_else(|| entries.iter().find(|entry| lower(entry.file_stem()).as_ref() == Some(&stem)))
        .cloned()
}

// Images -----------------------------------------------------------------------------------------

pub fn image_type(bytes: &[u8]) -> Option<&'static str> {
    match bytes {
        [0x89, b'P', b'N', b'G', ..] => Some("image/png"),
        [0xff, 0xd8, 0xff, ..] => Some("image/jpeg"),
        [b'G', b'I', b'F', b'8', ..] => Some("image/gif"),
        [b'R', b'I', b'F', b'F', _, _, _, _, b'W', b'E', b'B', b'P', ..] => Some("image/webp"),
        _ => None,
    }
}

/// Turns image bytes into something a model takes, or says why that is not possible.
pub fn image(bytes: &[u8]) -> Result<ImageSource, String> {
    let kind = image_type(bytes).ok_or("not a PNG, JPEG, GIF or WebP image")?;
    if bytes.len() > MAX_IMAGE {
        return Err(format!(
            "the image has {}, and at most {} can be shown; scale it down first",
            format_size(bytes.len() as u64),
            format_size(MAX_IMAGE as u64)
        ));
    }
    let size = dimensions(bytes).filter(|(width, height)| *width > 0 && *height > 0);
    let (width, height) =
        size.filter(|_| is_whole(bytes)).ok_or("the image is damaged or not complete")?;
    if width.max(height) > MAX_IMAGE_SIDE {
        return Err(format!(
            "the image is {width}x{height} pixels, and at most {MAX_IMAGE_SIDE} per side can be shown; scale it down first"
        ));
    }
    Ok(ImageSource::base64(kind, base64::engine::general_purpose::STANDARD.encode(bytes)))
}

/// Like [`image`], for base64. A broken image makes the API reject the whole request, so everything
/// that comes from outside has to pass through here.
pub fn decode_image(data: &str) -> Result<ImageSource, String> {
    let bytes = base64::engine::general_purpose::STANDARD.decode(data);
    image(&bytes.map_err(|_| "the image is not valid base64")?)
}

fn read_image(bytes: &[u8], kind: &str, path: &str, can_see: bool) -> ToolOutput {
    if !can_see {
        return ToolOutput::error(format!("{path} is an image, and this model cannot see images."));
    }
    match image(bytes) {
        Ok(source) => ToolOutput {
            content: vec![
                ResultContent::text(format!(
                    "{path} ({kind}, {})",
                    format_size(bytes.len() as u64)
                )),
                ResultContent::Image { source },
            ],
            ..ToolOutput::default()
        }
        .with_summary(format!("image, {}", format_size(bytes.len() as u64))),
        Err(reason) => ToolOutput::error(format!("Cannot show {path}: {reason}.")),
    }
}

/// The width and height from an image's header.
fn dimensions(bytes: &[u8]) -> Option<(u32, u32)> {
    let be16 = |at: usize| Some(u32::from(u16::from_be_bytes(*bytes.get(at..)?.first_chunk()?)));
    let le16 = |at: usize| Some(u32::from(u16::from_le_bytes(*bytes.get(at..)?.first_chunk()?)));
    let be32 = |at: usize| Some(u32::from_be_bytes(*bytes.get(at..)?.first_chunk()?));
    match image_type(bytes)? {
        "image/png" => Some((be32(16)?, be32(20)?)),
        "image/gif" => Some((le16(6)?, le16(8)?)),
        "image/webp" => match bytes.get(12..16)? {
            b"VP8 " => Some((le16(26)? & 0x3fff, le16(28)? & 0x3fff)),
            b"VP8L" => {
                let bits = u32::from_le_bytes(*bytes.get(21..)?.first_chunk()?);
                Some(((bits & 0x3fff) + 1, (bits >> 14 & 0x3fff) + 1))
            }
            b"VP8X" => {
                let le24 = |at: usize| Some(le16(at)? | u32::from(*bytes.get(at + 2)?) << 16);
                Some((le24(24)? + 1, le24(27)? + 1))
            }
            _ => None,
        },
        _ => {
            let frame = jpeg_frame(bytes)?;
            Some((be16(frame + 7)?, be16(frame + 5)?))
        }
    }
}

/// Where the frame of a JPEG starts, behind what describes it. A preview in there is an image of
/// its own.
fn jpeg_frame(bytes: &[u8]) -> Option<usize> {
    let mut at = 2;
    loop {
        match *bytes.get(at..)?.first_chunk::<4>()? {
            // Any number of these can come before a marker.
            [0xff, 0xff, ..] => at += 1,
            [0xff, 0xc0..=0xc3 | 0xc5..=0xc7 | 0xc9..=0xcb | 0xcd..=0xcf, ..] => return Some(at),
            [0xff, _, high, low] => at += 2 + usize::from(u16::from_be_bytes([high, low])),
            _ => return None,
        }
    }
}

/// Whether an image is there to its end. If not, another program may still be writing it.
fn is_whole(bytes: &[u8]) -> bool {
    match image_type(bytes) {
        Some("image/png") => {
            // Each chunk has a length, a name, its data and a checksum.
            let mut at = 8;
            while let Some([a, b, c, d, name @ ..]) =
                bytes.get(at..).and_then(|rest| rest.first_chunk::<8>())
            {
                at += u32::from_be_bytes([*a, *b, *c, *d]) as usize + 12;
                if name == b"IEND" {
                    return at <= bytes.len();
                }
            }
            false
        }
        Some("image/jpeg") => jpeg_frame(bytes)
            .is_some_and(|frame| bytes[frame..].windows(2).any(|pair| pair == [0xff, 0xd9])),
        Some("image/webp") => bytes[4..]
            .first_chunk()
            .is_some_and(|size| u32::from_le_bytes(*size) as usize + 8 <= bytes.len()),
        _ => true,
    }
}

// Writing ----------------------------------------------------------------------------------------

pub struct Write;

#[derive(Deserialize)]
struct WriteArgs {
    path: String,
    content: String,
}

#[async_trait]
impl Tool for Write {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "write".into(),
            description: "Creates a file, or replaces everything in an existing one. Missing folders are created. Use edit to change part of a file.".into(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "path": {"type": "string", "description": "Absolute, or relative to the working directory"},
                    "content": {"type": "string", "description": "The complete content of the file"},
                },
                "required": ["path", "content"],
                "additionalProperties": false,
            }),
        }
    }

    fn prepare(&self, input: Value) -> Value {
        rename_path(input)
    }

    fn access(&self, input: &Value, cwd: &Path) -> Result<Access, String> {
        Ok(Access::Edit(vec![path_of(input, cwd)]))
    }

    fn title(&self, input: &Value, cwd: &Path) -> String {
        path_title(input, cwd)
    }

    async fn run(&self, input: Value, cx: &ToolContext) -> ToolOutput {
        let args: WriteArgs = match parse(input) {
            Ok(args) => args,
            Err(error) => return ToolOutput::error(error),
        };
        let path = paths::resolve(&cx.cwd, &args.path);
        if path.is_dir() {
            return ToolOutput::error(format!("{} is a folder.", args.path));
        }
        let _lock = cx.files.lock(&path).await;
        let before = match read::bytes(&path) {
            Ok(bytes) => Some(bytes),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
            Err(error) => return io_error("replace", &args.path, &error),
        };
        if let Some(bytes) = &before
            && cx.files.changed_since_seen(&path, bytes)
        {
            return ToolOutput::error(format!(
                "{} changed on disk since you last saw it, so it was not replaced. Read it again first, so that nobody's changes are lost.",
                args.path
            ));
        }
        if let Err(error) = cx.files.write(&path, before.as_deref(), args.content.as_bytes()) {
            return io_error("write", &args.path, &error);
        }
        let lines = plural(count_lines(&args.content), "line");
        let old = before.as_deref().map(String::from_utf8_lossy);
        let text = match &old {
            None => {
                let other = without_mark(&args.path, &cx.cwd)
                    .map(|other| format!(" There is also {}.", paths::display(&other, &cx.cwd)));
                format!("Created {} ({lines}).{}", args.path, other.unwrap_or_default())
            }
            Some(old) => {
                format!("Replaced {} ({lines}, before that {}).", args.path, count_lines(old))
            }
        };
        let mut details = diff(old.as_deref().unwrap_or(""), &args.content);
        details["path"] = path.to_string_lossy().into();
        details["created"] = before.is_none().into();
        ToolOutput::text(text).with_details(details).with_seen(cx.files.last_seen(&path))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tools::testing::fixture;

    #[tokio::test]
    async fn reads_a_file_as_it_is() {
        let f = fixture();
        f.write("a.txt", "one\r\n\ttwo\n");
        let output = f.run(&Read, json!({"path": "a.txt"})).await;
        assert_eq!((output.plain().as_str(), output.is_error), ("one\r\n\ttwo\n", false));
        // Claude Code's argument name works too.
        assert_eq!(f.run(&Read, json!({"file_path": "a.txt"})).await.plain(), "one\r\n\ttwo\n");
    }

    #[tokio::test]
    async fn long_files_come_in_parts() {
        let f = fixture();
        let lines: Vec<String> = (1..=2500).map(|number| format!("line {number}")).collect();
        f.write("a.txt", lines.join("\n"));
        let first = f.run(&Read, json!({"path": "a.txt"})).await.plain();
        assert!(first.ends_with(
            "line 2000\n\n[Showing lines 1-2000 of 2500. Use offset=2001 to continue.]"
        ));
        let rest = f.run(&Read, json!({"path": "a.txt", "offset": 2001})).await.plain();
        assert!(rest.starts_with("line 2001\n") && rest.ends_with("line 2500"));
        let some = f.run(&Read, json!({"path": "a.txt", "offset": 5, "limit": 2})).await.plain();
        assert_eq!(
            some,
            "line 5\nline 6\n\n[Showing lines 5-6 of 2500. Use offset=7 to continue.]"
        );
        let beyond = f.run(&Read, json!({"path": "a.txt", "offset": 9999})).await;
        assert!(beyond.is_error && beyond.plain().contains("has 2500 lines"));
    }

    /// Packages like `@types/node` have such names, so the sign is a part of the path.
    #[tokio::test]
    async fn a_sign_in_front_of_a_path_belongs_to_it() {
        let f = fixture();
        f.write("types/a.ts", "plain");
        let missing = f.run(&Read, json!({"path": "@types/a.ts"})).await.plain();
        assert_eq!(missing, "Cannot read @types/a.ts: it does not exist. There is types/a.ts.");
        let edits = json!([{"oldText": "plain", "newText": "x"}]);
        let edit = json!({"path": "@types/a.ts", "edits": edits});
        let missing = f.run(&crate::tools::edit::EditTool, edit).await.plain();
        assert_eq!(missing, "Cannot edit @types/a.ts: it does not exist. There is types/a.ts.");
        let created = f.run(&Write, json!({"path": "@types/a.ts", "content": "new"})).await;
        assert_eq!(created.plain(), "Created @types/a.ts (1 line). There is also types/a.ts.");
        assert_eq!((f.read("types/a.ts"), f.read("@types/a.ts")), ("plain".into(), "new".into()));
        let read = f.run(&Read, json!({"path": "@types/a.ts"})).await.plain();
        assert_eq!(read, "new");
        let missing = f.run(&Read, json!({"path": "@//server/share/x"})).await.plain();
        assert_eq!(missing, "Cannot read @//server/share/x: it does not exist.");
    }

    #[tokio::test]
    async fn explains_what_it_cannot_show() {
        let f = fixture();
        f.write("Main.rs", "x");
        f.write("empty", "");
        f.write("data.bin", b"ab\0cd");
        f.write("latin", b"caf\xe9");
        f.write("wide", b"\xff\xfeh\0i\0");
        let missing = f.run(&Read, json!({"path": "Main.txt"})).await;
        assert!(missing.is_error);
        assert_eq!(missing.plain(), "Cannot read Main.txt: it does not exist. There is Main.rs.");
        assert_eq!(f.run(&Read, json!({"path": "empty"})).await.plain(), "[The file is empty.]");
        let binary = f.run(&Read, json!({"path": "data.bin"})).await;
        assert_eq!(binary.plain(), "data.bin is a binary file (5 bytes), so it is not shown.");
        assert!(
            f.run(&Read, json!({"path": "latin"})).await.plain().starts_with("caf\u{fffd}\n\n[")
        );
        assert!(f.run(&Read, json!({"path": "wide"})).await.plain().starts_with("hi\n\n["));
        let listing = f.run(&Read, json!({"path": "."})).await.plain();
        assert_eq!(listing, "Main.rs\ndata.bin\nempty\nlatin\nwide");
    }

    /// Looks like a whole image from the outside.
    fn png(width: u32, height: u32) -> Vec<u8> {
        let mut bytes = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR".to_vec();
        bytes.extend(width.to_be_bytes());
        bytes.extend(height.to_be_bytes());
        bytes.extend([8, 0, 0, 0, 0, 0, 0, 0, 0]);
        bytes.extend(b"\0\0\0\x03IDATabc\0\0\0\0\0\0\0\0IEND\0\0\0\0");
        bytes
    }

    #[tokio::test]
    async fn images_are_shown_within_limits() {
        let mut f = fixture();
        f.write("small.png", png(20, 10));
        f.write("huge.png", png(9000, 10));
        let output = f.run(&Read, json!({"path": "small.png"})).await;
        assert!(
            matches!(&output.content[1], ResultContent::Image { source } if source.media_type == "image/png")
        );
        let huge = f.run(&Read, json!({"path": "huge.png"})).await;
        assert!(huge.is_error && huge.plain().contains("9000x10"), "{}", huge.plain());
        f.write("half.png", &png(20, 10)[..50]);
        let half = f.run(&Read, json!({"path": "half.png"})).await;
        assert!(half.is_error && half.plain().contains("not complete"), "{}", half.plain());
        f.cx.images = false;
        assert!(f.run(&Read, json!({"path": "small.png"})).await.is_error);
    }

    #[test]
    fn only_whole_images_are_sent() {
        let whole = png(7, 8);
        assert!(image(&whole).is_ok());
        assert!((0..whole.len()).all(|end| image(&whole[..end]).is_err()));
        assert!(image(&png(0, 8)).is_err());

        // The preview in the description has an end of its own.
        let mut jpeg = vec![0xff, 0xd8, 0xff, 0xe1, 0, 6, 0xff, 0xd8, 0xff, 0xd9];
        jpeg.extend([0xff, 0xff, 0xc2, 0, 11, 8, 0, 30, 0, 40, 1, 1, 0x11, 0]);
        jpeg.extend([0xff, 0xda, 0, 2, 1, 2, 3, 0xff, 0, 4]);
        assert_eq!(dimensions(&jpeg), Some((40, 30)));
        assert!(image(&jpeg).is_err());
        jpeg.extend([0xff, 0xd9, b'\n']);
        assert!(image(&jpeg).is_ok());

        let mut webp = b"RIFF\x16\0\0\0WEBPVP8X\x0a\0\0\0\0\0\0\0".to_vec();
        webp.extend([99, 0, 0, 49, 0]);
        assert!(image(&webp).is_err());
        webp.push(0);
        assert!(image(&webp).is_ok());
    }

    #[test]
    fn finds_image_sizes() {
        let mut jpeg = vec![0xff, 0xd8, 0xff, 0xe0, 0, 4, 1, 2, 0xff, 0xc0, 0, 17, 8];
        jpeg.extend([0, 30, 0, 40]);
        assert_eq!(dimensions(&jpeg), Some((40, 30)));
        assert_eq!(dimensions(b"GIF89a\x05\0\x06\0"), Some((5, 6)));
        assert_eq!(dimensions(&png(7, 8)), Some((7, 8)));
        assert_eq!(dimensions(&[0xff, 0xd8, 0xff]), None);
        let mut webp = b"RIFF\0\0\0\0WEBPVP8X\0\0\0\0\0\0\0\0".to_vec();
        webp.extend([99, 0, 0, 49, 0, 0]);
        assert_eq!(dimensions(&webp), Some((100, 50)));
    }

    #[tokio::test]
    async fn writes_new_and_existing_files() {
        let f = fixture();
        let output = f.run(&Write, json!({"path": "a/b.txt", "content": "x\ny\n"})).await;
        assert_eq!(output.plain(), "Created a/b.txt (2 lines).");
        let details = output.details.unwrap();
        assert_eq!((&details["added"], &details["created"]), (&json!(2), &json!(true)));
        let output = f.run(&Write, json!({"path": "a/b.txt", "content": "x\n"})).await;
        assert_eq!(output.plain(), "Replaced a/b.txt (1 line, before that 2).");
        assert_eq!(f.read("a/b.txt"), "x\n");
        assert_eq!(f.cx.files.take_changes().len(), 2);
    }

    #[tokio::test]
    async fn does_not_overwrite_changes_that_the_model_has_not_seen() {
        let f = fixture();
        f.write("a.txt", "1");
        f.run(&Read, json!({"path": "a.txt"})).await;
        f.write("a.txt", "someone else's");
        let output = f.run(&Write, json!({"path": "a.txt", "content": "2"})).await;
        assert!(output.is_error, "{}", output.plain());
        assert_eq!(f.read("a.txt"), "someone else's");
        f.run(&Read, json!({"path": "a.txt"})).await;
        assert!(!f.run(&Write, json!({"path": "a.txt", "content": "2"})).await.is_error);
    }
}
