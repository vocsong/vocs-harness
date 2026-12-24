//! Small helpers with no better home.

use std::{
    io::Write,
    path::Path,
    sync::{Mutex, MutexGuard, PoisonError},
};

use sha2::{Digest, Sha256};

/// Locks a mutex, and keeps going if another thread panicked while holding it.
pub fn lock<T: ?Sized>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Returns a random id of `len` lowercase hex digits.
pub fn random_id(len: usize) -> String {
    let mut id = String::with_capacity(len + 16);
    while id.len() < len {
        id.push_str(&format!("{:016x}", rand::random::<u64>()));
    }
    id.truncate(len);
    id
}

/// The current time in RFC 3339, in UTC with milliseconds.
pub fn now() -> String {
    format_timestamp(jiff::Timestamp::now())
}

pub fn format_timestamp(time: jiff::Timestamp) -> String {
    time.strftime("%Y-%m-%dT%H:%M:%S%.3fZ").to_string()
}

pub fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    digest.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// Writes a file through a temporary neighbour, so a crash never leaves half of it. A link stays a
/// link, and who may read the file stays the same.
pub fn write_atomic(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let path = &std::fs::canonicalize(path).unwrap_or_else(|_| path.to_owned());
    let mut name = path.file_name().unwrap_or_default().to_os_string();
    name.push(format!(".{}.tmp", random_id(8)));
    let temp = path.with_file_name(name);
    let create = || match path.parent() {
        Some(parent) => std::fs::create_dir_all(parent).and_then(|()| std::fs::File::create(&temp)),
        None => std::fs::File::create(&temp),
    };
    // A cleanup, also that of another `vh`, can remove the folder as long as it is empty. Then it
    // is there one moment and gone the next. While Windows does that, it lets nobody in, and macOS
    // says that something is invalid.
    let create = || {
        use std::io::ErrorKind::{AlreadyExists, InvalidInput, NotFound, PermissionDenied};
        let is_passing = |error: &std::io::Error| {
            matches!(error.kind(), NotFound | AlreadyExists)
                || (cfg!(windows) && error.kind() == PermissionDenied)
                || (cfg!(target_os = "macos") && error.kind() == InvalidInput)
        };
        let mut tries = 0;
        loop {
            match create() {
                Err(error) if is_passing(&error) && tries < 100 => tries += 1,
                result => return result,
            }
            std::thread::sleep(std::time::Duration::from_micros(50 * tries));
        }
    };
    let write = |mut file: std::fs::File| {
        #[cfg(unix)]
        if let Ok(about) = std::fs::metadata(path) {
            file.set_permissions(about.permissions())?;
        }
        file.write_all(bytes)?;
        file.sync_all()
    };
    let result = create().and_then(write).and_then(|()| std::fs::rename(&temp, path));
    if result.is_err() {
        let _ = std::fs::remove_file(&temp);
    }
    result
}

/// Cuts text to at most `max` characters, and ends it with `…` if anything was cut.
pub fn ellipsize(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_owned();
    }
    let mut cut: String = text.chars().take(max.saturating_sub(1)).collect();
    cut.push('…');
    cut
}

/// The first non-blank line, cut to `max` characters.
pub fn first_line(text: &str, max: usize) -> String {
    let line = text.lines().find(|line| !line.trim().is_empty());
    ellipsize(line.unwrap_or("").trim(), max)
}

/// Splits a text at its spaces. Quotes keep words together. They count at the start of a word and
/// behind `=`, so that the one in "it's" is a part of its word.
pub fn split_words(text: &str) -> Vec<String> {
    let mut words = Vec::new();
    let mut word = None::<String>;
    let mut rest = text;
    while let Some(c) = rest.chars().next() {
        rest = &rest[c.len_utf8()..];
        let can_open = word.as_ref().is_none_or(|word| word.ends_with('='));
        let end = (can_open && matches!(c, '"' | '\'')).then(|| rest.find(c)).flatten();
        match end {
            Some(end) => {
                word.get_or_insert_default().push_str(&rest[..end]);
                rest = &rest[end + 1..];
            }
            None if c.is_whitespace() => words.extend(word.take()),
            None => word.get_or_insert_default().push(c),
        }
    }
    words.extend(word);
    words
}

/// Creates a folder that only this user can look into, unless it exists already.
pub fn create_private_dir(path: &Path) -> std::io::Result<()> {
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    builder.create(path)
}

/// Formats a file size: `12 bytes`, `3.4 KB`, `1.2 GB`.
pub fn format_size(bytes: u64) -> String {
    match bytes {
        0..1024 => plural(bytes as usize, "byte"),
        1024..1_048_576 => format!("{:.1} KB", bytes as f64 / 1024.0),
        1_048_576..1_073_741_824 => format!("{:.1} MB", bytes as f64 / 1_048_576.0),
        _ => format!("{:.1} GB", bytes as f64 / 1_073_741_824.0),
    }
}

/// Formats a token count: `950`, `12.3k`, `1.2M`.
pub fn format_tokens(tokens: u64) -> String {
    match tokens {
        0..=999 => tokens.to_string(),
        1_000..=9_999 => format!("{:.1}k", tokens as f64 / 1e3),
        10_000..=999_499 => format!("{:.0}k", tokens as f64 / 1e3),
        _ => format!("{:.1}M", tokens as f64 / 1e6),
    }
}

/// Formats a dollar amount with enough digits to be useful when it is small.
pub fn format_cost(cost: f64) -> String {
    if cost < 0.1 { format!("${cost:.4}") } else { format!("${cost:.2}") }
}

/// Formats a duration: `850ms`, `4.2s`, `3m 05s`, `1h 02m`.
pub fn format_duration(duration: std::time::Duration) -> String {
    let seconds = duration.as_secs();
    if duration.as_millis() < 1000 {
        format!("{}ms", duration.as_millis())
    } else if seconds < 60 {
        format!("{:.1}s", duration.as_secs_f64())
    } else if seconds < 3600 {
        format!("{}m {:02}s", seconds / 60, seconds % 60)
    } else {
        format!("{}h {:02}m", seconds / 3600, seconds % 3600 / 60)
    }
}

/// A number with its noun: "1 file", "2 matches", "3 entries".
pub fn plural(count: usize, one: &str) -> String {
    if count == 1 {
        return format!("1 {one}");
    }
    let hisses = ["s", "x", "ch", "sh"].iter().any(|end| one.ends_with(end));
    match one.strip_suffix('y') {
        Some(stem) if !stem.ends_with(['a', 'e', 'o', 'u']) => format!("{count} {stem}ies"),
        _ if hisses => format!("{count} {one}es"),
        _ => format!("{count} {one}s"),
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    #[test]
    fn formats() {
        assert_eq!(plural(1, "match"), "1 match");
        assert_eq!(plural(2, "match"), "2 matches");
        assert_eq!(plural(0, "entry"), "0 entries");
        assert_eq!(plural(3, "key"), "3 keys");
        assert_eq!(format_tokens(999), "999");
        assert_eq!(format_tokens(1_234), "1.2k");
        assert_eq!(format_tokens(45_600), "46k");
        assert_eq!(format_tokens(1_200_000), "1.2M");
        assert_eq!(format_duration(Duration::from_millis(850)), "850ms");
        assert_eq!(format_duration(Duration::from_secs(185)), "3m 05s");
        assert_eq!(format_duration(Duration::from_secs(3720)), "1h 02m");
        assert_eq!(ellipsize("héllo", 4), "hél…");
        assert_eq!(first_line("\n  one\ntwo", 10), "one");
        assert_eq!(plural(2, "file"), "2 files");
        assert_eq!(format_size(1), "1 byte");
        assert_eq!(format_size(1536), "1.5 KB");
        assert_eq!(format_size(5 << 20), "5.0 MB");
        assert_eq!(format_size(3 << 30), "3.0 GB");
    }

    #[test]
    fn quotes_keep_words_together() {
        assert_eq!(split_words("code --wait"), ["code", "--wait"]);
        assert_eq!(
            split_words(r#""C:\Program Files\x\e.exe" -n '' "#),
            [r"C:\Program Files\x\e.exe", "-n", ""]
        );
        assert_eq!(split_words("it's broken, isn't it"), ["it's", "broken,", "isn't", "it"]);
        assert_eq!(split_words("--name=\"a b\" 'open"), ["--name=a b", "'open"]);
        assert_eq!(split_words("  "), Vec::<String>::new());
    }

    #[test]
    fn ids_and_times_have_the_right_shape() {
        assert_eq!(random_id(8).len(), 8);
        assert_eq!(random_id(40).len(), 40);
        let now = now();
        assert!(now.ends_with('Z') && now.len() == 24, "{now}");
        assert!(now.parse::<jiff::Timestamp>().is_ok());
    }

    #[test]
    fn a_cleanup_does_not_get_in_the_way_of_a_write() {
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().join("ab");
        let is_over = std::sync::atomic::AtomicBool::new(false);
        std::thread::scope(|scope| {
            scope.spawn(|| {
                while !is_over.load(std::sync::atomic::Ordering::Relaxed) {
                    let _ = std::fs::remove_dir(&folder);
                    std::thread::sleep(std::time::Duration::from_millis(1));
                }
            });
            let results: Vec<_> = (0..300)
                .map(|_| {
                    write_atomic(&folder.join("x"), b"x")
                        .and_then(|()| std::fs::remove_file(folder.join("x")))
                })
                .collect();
            is_over.store(true, std::sync::atomic::Ordering::Relaxed);
            let failed = results.iter().find(|result| result.is_err());
            assert!(failed.is_none(), "{failed:?}");
        });
    }

    #[test]
    fn atomic_writes_replace_and_leave_no_temporary_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a/b.txt");
        write_atomic(&path, b"one").unwrap();
        write_atomic(&path, b"two").unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"two");
        assert_eq!(std::fs::read_dir(path.parent().unwrap()).unwrap().count(), 1);
    }

    #[cfg(unix)]
    #[test]
    fn atomic_writes_keep_links_and_permissions() {
        use std::os::unix::fs::PermissionsExt as _;

        let dir = tempfile::tempdir().unwrap();
        let mode = |path: &Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
        let home = dir.path().join("home/deep");
        create_private_dir(&home).unwrap();
        assert_eq!(mode(&home), 0o700);

        // As with dotfiles that are kept in a repository.
        let real = dir.path().join("dotfiles.json");
        std::fs::write(&real, "one").unwrap();
        std::fs::set_permissions(&real, std::fs::Permissions::from_mode(0o600)).unwrap();
        let link = home.join("settings.json");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        write_atomic(&link, b"two").unwrap();
        assert_eq!(std::fs::read(&real).unwrap(), b"two");
        assert_eq!(std::fs::read_link(&link).unwrap(), real);
        assert_eq!(mode(&real), 0o600);
    }
}
