//! Reads whole files. A pipe could block forever, and a huge file would take all the memory, so
//! both are errors. Text can have any of the usual encodings.

use std::{
    fs::File,
    io::{self, ErrorKind, Read as _},
    path::Path,
};

use crate::{paths, util::format_size};

/// The largest file that is read as a whole.
pub const MAX_SIZE: usize = 64 * 1024 * 1024;

pub fn bytes(path: &Path) -> io::Result<Vec<u8>> {
    let about = std::fs::metadata(path)?;
    if !about.is_file() && !about.is_dir() {
        return Err(io::Error::new(ErrorKind::InvalidInput, "it is not a regular file"));
    }
    let too_large = |size: u64| {
        let text = format!("it has {}, which is too much at once", format_size(size));
        io::Error::new(ErrorKind::FileTooLarge, text)
    };
    if about.len() > MAX_SIZE as u64 {
        return Err(too_large(about.len()));
    }
    let mut bytes = Vec::with_capacity(about.len() as usize);
    File::open(path)?.take(MAX_SIZE as u64 + 1).read_to_end(&mut bytes)?;
    if bytes.len() > MAX_SIZE {
        // It has grown, or its size was not true.
        return Err(too_large(bytes.len() as u64));
    }
    Ok(bytes)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Encoding {
    Utf8,
    Utf16,
    /// Every character that is not ASCII was lost.
    Unknown,
}

/// Decodes text without the mark at its start. Returns `None` for binary data.
pub fn decode(bytes: &[u8]) -> Option<(String, Encoding)> {
    let utf16 = |bytes: &[u8], read: fn([u8; 2]) -> u16| {
        let units = bytes.as_chunks::<2>().0.iter().map(|pair| read(*pair));
        let chars = char::decode_utf16(units).map(|c| c.unwrap_or(char::REPLACEMENT_CHARACTER));
        Some((chars.collect(), Encoding::Utf16))
    };
    match bytes {
        [0xff, 0xfe, rest @ ..] => return utf16(rest, u16::from_le_bytes),
        [0xfe, 0xff, rest @ ..] => return utf16(rest, u16::from_be_bytes),
        _ => {}
    }
    if bytes[..bytes.len().min(8192)].contains(&0) {
        return None;
    }
    let bytes = bytes.strip_prefix(b"\xef\xbb\xbf").unwrap_or(bytes);
    Some(match std::str::from_utf8(bytes) {
        Ok(text) => (text.to_owned(), Encoding::Utf8),
        Err(_) => (String::from_utf8_lossy(bytes).into_owned(), Encoding::Unknown),
    })
}

pub fn text(path: &Path) -> io::Result<(String, Encoding)> {
    let binary = || io::Error::new(ErrorKind::InvalidData, "it is not a text file");
    decode(&bytes(path)?).ok_or_else(binary)
}

/// Reads a file that does not have to be there. Any other problem with it becomes a warning,
/// because the user would not notice that the file has no effect.
pub fn optional(path: &Path, warnings: &mut Vec<String>) -> Option<String> {
    let name = || paths::tilde(path);
    match text(path) {
        Ok((text, encoding)) => {
            if encoding == Encoding::Unknown {
                warnings.push(format!(
                    "{} is not UTF-8, so its special characters are lost. Save it as UTF-8.",
                    name()
                ));
            }
            Some(text)
        }
        Err(error)
            if matches!(error.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory)
                || path.is_dir() =>
        {
            None
        }
        Err(error) => {
            warnings.push(format!("{} cannot be read: {error}", name()));
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn text_has_many_encodings() {
        let utf16 = |to_bytes: fn(u16) -> [u8; 2]| -> Vec<u8> {
            "\u{feff}né 漢😀".encode_utf16().flat_map(to_bytes).collect()
        };
        let expected = |encoding| Some(("né 漢😀".to_owned(), encoding));
        assert_eq!(decode(&utf16(u16::to_le_bytes)), expected(Encoding::Utf16));
        assert_eq!(decode(&utf16(u16::to_be_bytes)), expected(Encoding::Utf16));
        assert_eq!(decode("né 漢😀".as_bytes()), expected(Encoding::Utf8));
        assert_eq!(decode("\u{feff}né 漢😀".as_bytes()), expected(Encoding::Utf8));
        assert_eq!(decode(b"n\xe9"), Some(("n\u{fffd}".into(), Encoding::Unknown)));
        assert_eq!(decode(b"PK\x03\x04\0\0"), None);
    }

    #[test]
    fn only_a_missing_file_is_nothing_to_report() {
        let dir = tempfile::tempdir().unwrap();
        let mut warnings = Vec::new();
        for (name, content) in [("latin", &b"n\xe9"[..]), ("binary", b"a\0b"), ("good", b"x")] {
            std::fs::write(dir.path().join(name), content).unwrap();
        }
        let mut read = |name: &str| optional(&dir.path().join(name), &mut warnings);
        assert_eq!(read("latin").as_deref(), Some("n\u{fffd}"));
        assert_eq!(read("good").as_deref(), Some("x"));
        for name in ["binary", "missing", "good/missing", "."] {
            assert_eq!(read(name), None, "{name}");
        }
        assert_eq!(warnings.len(), 2, "{warnings:?}");
        assert!(warnings[0].contains("latin is not UTF-8"), "{warnings:?}");
        assert!(warnings[1].contains("binary cannot be read: it is not a text file"));
    }

    #[test]
    fn a_huge_file_is_refused() {
        let file = tempfile::NamedTempFile::new().unwrap();
        file.as_file().set_len(MAX_SIZE as u64 + 1).unwrap();
        let error = bytes(file.path()).unwrap_err();
        assert_eq!(error.kind(), ErrorKind::FileTooLarge);
        assert_eq!(error.to_string(), "it has 64.0 MB, which is too much at once");
    }

    #[cfg(unix)]
    #[test]
    fn a_pipe_is_refused_at_once() {
        let dir = tempfile::tempdir().unwrap();
        let pipe = dir.path().join("pipe");
        assert!(std::process::Command::new("mkfifo").arg(&pipe).status().unwrap().success());
        assert_eq!(bytes(&pipe).unwrap_err().to_string(), "it is not a regular file");
    }
}
