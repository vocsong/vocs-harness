//! Child processes: finding a shell, and stopping a process together with everything it started.

use std::{
    ffi::{OsStr, OsString},
    io::Read,
    path::{Path, PathBuf},
    process::{ExitStatus, Stdio},
    time::Duration,
};

use process_wrap::tokio::{ChildWrapper, CommandWrap, KillOnDrop};
use tokio::{process::Command, sync::mpsc};

use crate::util::random_id;

/// Holds a script on its way to bash.
const SCRIPT: &str = "VH_SCRIPT";

/// How long to wait for the rest of the output after a process has ended.
const DRAIN: Duration = Duration::from_secs(2);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Shell {
    pub program: PathBuf,
    pub kind: ShellKind,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShellKind {
    /// bash, or a plain `sh`.
    Posix,
    PowerShell,
    /// Another one that takes a script with `-c`, such as zsh or fish.
    Other,
}

impl Shell {
    /// Uses the configured shell, or looks for one.
    pub fn find(configured: Option<&str>) -> Self {
        if let Some(program) = configured {
            let shell = Self { program: program.into(), kind: ShellKind::Other };
            let name = shell.file_stem();
            let kind = match &*name {
                "sh" | "dash" | "ash" => ShellKind::Posix,
                name if name.starts_with("bash") => ShellKind::Posix,
                name if name.contains("powershell") || name.contains("pwsh") => {
                    ShellKind::PowerShell
                }
                _ => ShellKind::Other,
            };
            return Self { kind, ..shell };
        }
        let posix = |program: PathBuf| Self { program, kind: ShellKind::Posix };
        if !cfg!(windows) {
            let bash = Path::new("/bin/bash");
            return posix(if bash.exists() {
                bash.into()
            } else {
                which("bash").unwrap_or_else(|| "sh".into())
            });
        }
        let installed = ["ProgramFiles", "ProgramFiles(x86)", "LocalAppData"]
            .iter()
            .filter_map(std::env::var_os)
            .flat_map(|dir| {
                let dir = PathBuf::from(dir);
                [dir.join(r"Git\bin\bash.exe"), dir.join(r"Programs\Git\bin\bash.exe")]
            })
            .find(|path| path.exists());
        // `System32\bash.exe` starts WSL, where the paths of this system do not work.
        let on_path = || {
            which("bash")
                .filter(|path| !path.to_string_lossy().to_lowercase().contains(r"\windows\"))
        };
        match installed.or_else(on_path) {
            Some(bash) => posix(bash),
            None => Self::powershell(),
        }
    }

    pub fn powershell() -> Self {
        let old = if cfg!(windows) { "powershell.exe" } else { "pwsh" };
        Self { program: which("pwsh").unwrap_or_else(|| old.into()), kind: ShellKind::PowerShell }
    }

    pub fn is_posix(&self) -> bool {
        self.kind == ShellKind::Posix
    }

    fn file_stem(&self) -> String {
        let stem = self.program.file_stem().unwrap_or(self.program.as_os_str());
        stem.to_string_lossy().to_ascii_lowercase()
    }

    /// What people call it.
    pub fn name(&self) -> String {
        match self.kind {
            ShellKind::Posix => "bash".into(),
            ShellKind::PowerShell => "PowerShell".into(),
            ShellKind::Other => self.file_stem(),
        }
    }

    /// A command that runs `script` in this shell.
    pub fn command(&self, script: &str) -> std::io::Result<Command> {
        let mut command = Command::new(&self.program);
        match self.kind {
            // On Windows, bash takes its command line apart by its own rules: of two backslashes it
            // makes one, and without quotes around it, a script ends with its first line.
            ShellKind::Posix if cfg!(windows) => {
                // One variable has room for 32 KiB.
                if script.len() > 16_000 {
                    let path = std::env::temp_dir().join(format!("vh-{}.sh", random_id(12)));
                    // The script removes itself: bash has read it in full by the time it runs `rm`.
                    let name = path.to_string_lossy().replace('\\', "/");
                    std::fs::write(&path, format!("{{ rm -f '{name}'\n{script}\n}}\n"))?;
                    command.arg(path);
                } else {
                    command.env(SCRIPT, script);
                    command.arg("-c").arg(format!("eval \"unset {SCRIPT}; ${SCRIPT}\""));
                }
            }
            ShellKind::Posix | ShellKind::Other => {
                command.arg("-c").arg(script);
            }
            ShellKind::PowerShell => {
                command.args(["-NoLogo", "-NoProfile", "-NonInteractive", "-Command"]);
                command.arg(format!("[Console]::OutputEncoding=[Text.Encoding]::UTF8; {script}"));
            }
        }
        Ok(command)
    }
}

/// Finds a program on `PATH`. On Windows this includes `.cmd` files, which is how npm installs them.
/// Relative folders do not count, because a project could have a program of its own there.
pub fn which(name: &str) -> Option<PathBuf> {
    let has_dir = name.contains(['/', '\\']);
    let extensions: &[&str] = if !cfg!(windows) || Path::new(name).extension().is_some() {
        &[""]
    } else {
        &[".exe", ".cmd", ".bat", ".com"]
    };
    let dirs = if has_dir {
        vec![PathBuf::new()]
    } else {
        std::env::split_paths(&std::env::var_os("PATH")?).filter(|dir| dir.is_absolute()).collect()
    };
    dirs.iter()
        .flat_map(|dir| extensions.iter().map(move |ext| dir.join(format!("{name}{ext}"))))
        .find(|path| path.is_file())
}

/// `PATH` without the folders that depend on where a program runs, if there are any. Shells know
/// what `~` means there.
pub fn fixed_path(path: &str) -> Option<OsString> {
    let is_fixed = |dir: &PathBuf| dir.is_absolute() || dir.starts_with("~");
    let dirs: Vec<PathBuf> = std::env::split_paths(path).collect();
    let fixed: Vec<&PathBuf> = dirs.iter().filter(|dir| is_fixed(dir)).collect();
    if fixed.len() == dirs.len() { None } else { std::env::join_paths(fixed).ok() }
}

/// A command for a program that may be a script, such as `npx` on Windows.
pub fn program(name: &str) -> Command {
    Command::new(which(name).unwrap_or_else(|| name.into()))
}

/// What becomes of the processes that a process leaves behind when it ends.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Rest {
    Stop,
    Keep,
}

/// A process and everything it started. Dropping it stops all of them, unless it has ended by
/// itself and the rest may go on.
#[derive(Debug)]
pub struct Tree {
    child: Box<dyn ChildWrapper>,
    ended: bool,
}

impl Tree {
    pub fn spawn(command: Command) -> std::io::Result<Self> {
        Self::spawn_with(command, Rest::Stop)
    }

    fn spawn_with(command: Command, rest: Rest) -> std::io::Result<Self> {
        let mut wrap = CommandWrap::from(command);
        if rest == Rest::Stop {
            // On Windows, this also stops the rest once nobody has a handle any more.
            wrap.wrap(KillOnDrop);
        }
        #[cfg(unix)]
        wrap.wrap(process_wrap::tokio::ProcessGroup::leader());
        #[cfg(windows)]
        {
            use process_wrap::tokio::{CreationFlags, JobObject};
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            wrap.wrap(CreationFlags(CREATE_NO_WINDOW));
            wrap.wrap(JobObject);
        }
        Ok(Self { child: wrap.spawn()?, ended: false })
    }

    pub fn id(&self) -> Option<u32> {
        self.child.id()
    }

    pub fn child(&mut self) -> &mut dyn ChildWrapper {
        &mut *self.child
    }

    /// Waits for the process itself, not for what it started.
    pub async fn wait(&mut self) -> std::io::Result<ExitStatus> {
        self.child.inner_mut().wait().await
    }

    /// Stops the process and everything it started.
    pub fn kill(&mut self) {
        let _ = self.child.start_kill();
    }
}

impl Drop for Tree {
    fn drop(&mut self) {
        if !self.ended {
            self.kill();
        }
    }
}

/// A process whose stdout and stderr arrive as one stream, in the order they were written.
#[derive(Debug)]
pub struct Merged {
    pub tree: Tree,
    chunks: mpsc::UnboundedReceiver<Vec<u8>>,
}

impl Merged {
    pub fn spawn(mut command: Command) -> std::io::Result<Self> {
        let (mut reader, writer) = std::io::pipe()?;
        command.stdin(Stdio::null()).stdout(writer.try_clone()?).stderr(writer);
        // Spawning consumes the command, which closes our ends of the pipe.
        let tree = Tree::spawn(command)?;
        let (sender, chunks) = mpsc::unbounded_channel();
        // Windows cannot read an anonymous pipe asynchronously.
        std::thread::spawn(move || {
            let mut buffer = [0; 16 * 1024];
            while let Ok(read @ 1..) = reader.read(&mut buffer) {
                if sender.send(buffer[..read].to_vec()).is_err() {
                    break;
                }
            }
        });
        Ok(Self { tree, chunks })
    }

    /// Runs until the process ends and passes each piece of output to `sink`. Processes that it
    /// left behind are stopped.
    pub async fn finish(&mut self, mut sink: impl FnMut(&[u8])) -> std::io::Result<ExitStatus> {
        let mut open = true;
        let status = loop {
            tokio::select! {
                chunk = self.chunks.recv(), if open => match chunk {
                    Some(chunk) => sink(&chunk),
                    None => open = false,
                },
                status = self.tree.wait() => break status?,
            }
        };
        self.tree.kill();
        self.drain(sink).await;
        Ok(status)
    }

    /// Passes on what is still in the pipe after the process has ended or was killed.
    pub async fn drain(&mut self, mut sink: impl FnMut(&[u8])) {
        let rest = async {
            while let Some(chunk) = self.chunks.recv().await {
                sink(&chunk);
            }
        };
        let _ = tokio::time::timeout(DRAIN, rest).await;
    }
}

/// The result of a short helper process.
#[derive(Debug)]
pub struct Captured {
    /// `None` if it was stopped by a signal.
    pub code: Option<i32>,
    pub stdout: String,
    pub stderr: String,
}

/// Runs a process with `input` on stdin and collects its output. Fails if it takes too long, and
/// stops it together with everything it started then.
pub async fn capture(
    mut command: Command,
    input: Option<&str>,
    timeout: Duration,
    rest: Rest,
) -> std::io::Result<Captured> {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    command
        .stdin(if input.is_some() { Stdio::piped() } else { Stdio::null() })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut tree = Tree::spawn_with(command, rest)?;
    let stdin = tree.child().stdin().take();
    let mut stdout = tree.child().stdout().take().expect("piped");
    let mut stderr = tree.child().stderr().take().expect("piped");
    let write = async {
        if let (Some(mut stdin), Some(input)) = (stdin, input) {
            // A process that does not read its input closes the pipe early.
            let _ = stdin.write_all(input.as_bytes()).await;
            let _ = stdin.shutdown().await;
        }
    };
    let (mut out, mut err) = (Vec::new(), Vec::new());
    let work = async {
        let mut talk = std::pin::pin!(async {
            tokio::join!(write, stdout.read_to_end(&mut out), stderr.read_to_end(&mut err))
        });
        let mut open = true;
        let status = loop {
            tokio::select! {
                _ = &mut talk, if open => open = false,
                status = tree.wait() => break status?,
            }
        };
        match rest {
            Rest::Stop => tree.kill(),
            Rest::Keep => tree.ended = true,
        }
        if open {
            // What is left behind can hold the pipes open for as long as it runs.
            let _ = tokio::time::timeout(DRAIN, talk).await;
        }
        std::io::Result::Ok(status)
    };
    let status = tokio::time::timeout(timeout, work).await.map_err(|_| {
        std::io::Error::new(
            std::io::ErrorKind::TimedOut,
            format!("no answer after {} s", timeout.as_secs_f32()),
        )
    })??;
    Ok(Captured {
        code: status.code(),
        stdout: String::from_utf8_lossy(&out).into_owned(),
        stderr: String::from_utf8_lossy(&err).into_owned(),
    })
}

/// Starts the system's program for a file or address, such as the browser.
pub fn open_with_system(target: impl AsRef<OsStr>) -> std::io::Result<()> {
    let mut command = if cfg!(windows) {
        let mut command = std::process::Command::new("rundll32");
        command.arg("url.dll,FileProtocolHandler");
        command
    } else if cfg!(target_os = "macos") {
        std::process::Command::new("open")
    } else {
        std::process::Command::new("xdg-open")
    };
    command
        .arg(target)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map(drop)
}

#[cfg(test)]
mod tests {
    use std::time::Instant;

    use super::*;

    fn shell() -> Shell {
        Shell::find(None)
    }

    #[test]
    fn programs_come_from_fixed_folders() {
        let root = std::env::temp_dir();
        let join = |dirs: &[&Path]| std::env::join_paths(dirs).unwrap().into_string().unwrap();
        let fixed = join(&[&root, Path::new("~/bin")]);
        assert_eq!(fixed_path(&fixed), None);
        let dirs = [Path::new("."), &root, Path::new(""), Path::new("~/bin"), Path::new("a/b")];
        assert_eq!(fixed_path(&join(&dirs)), Some(fixed.into()));
    }

    async fn run(script: &str) -> (Option<i32>, String) {
        let mut merged = Merged::spawn(shell().command(script).unwrap()).unwrap();
        let mut out = Vec::new();
        let status = merged.finish(|chunk| out.extend_from_slice(chunk)).await.unwrap();
        (status.code(), String::from_utf8_lossy(&out).replace("\r\n", "\n"))
    }

    #[tokio::test]
    async fn merges_both_streams_in_order() {
        let (code, out) = run("echo a; echo b >&2; echo c; exit 3").await;
        assert_eq!((code, out.as_str()), (Some(3), "a\nb\nc\n"));
    }

    #[tokio::test]
    async fn long_scripts_work() {
        let script = format!("x='{}'; echo ${{#x}}; exit 4", "y".repeat(40_000));
        let (code, out) = run(&script).await;
        assert_eq!((code, out.as_str()), (Some(4), "40000\n"));
    }

    /// What is checked has to be what runs.
    #[tokio::test]
    async fn scripts_arrive_as_they_are() {
        for (script, expected) in [
            ("echo${IFS}a\necho${IFS}b", "a\nb\n"),
            ("echo${IFS}'*' '~' '{a,b}' '@x'", "* ~ {a,b} @x\n"),
            (r"echo \\\; echo b", "\\; echo b\n"),
            (r#"echo '\\' '\"' '\\\\server'"#, "\\\\ \\\" \\\\\\\\server\n"),
            ("echo ä漢 '\"\"' \"a\nb\"", "ä漢 \"\" a\nb\n"),
            ("# only a comment\necho \"[$VH_SCRIPT]\"; env | grep -c VH_SCRIPT", "[]\n0\n"),
            ("cat <<'X'\n$a \\\\ `b`\nX", "$a \\\\ `b`\n"),
        ] {
            assert_eq!(run(script).await.1, expected, "{script}");
        }
        // A few hundred lines from the characters that somebody gives a meaning to, in one go.
        let mut seed = 7_u32;
        let mut random = |limit: usize| {
            seed = seed.wrapping_mul(1_103_515_245).wrapping_add(12345);
            (seed >> 16) as usize % limit
        };
        let signs: Vec<char> =
            r#"\\\""'*?[]{}~@$`^%!&|<>()# ab"#.chars().chain(['\t', 'ß']).collect();
        let lines: Vec<String> = (0..300)
            .map(|_| (0..1 + random(14)).map(|_| signs[random(signs.len())]).collect())
            .collect();
        for part in lines.chunks(60) {
            let quoted = part.iter().map(|line| format!("'{}'", line.replace('\'', r"'\''")));
            let script = format!("printf '%s\\n' {}", quoted.collect::<Vec<_>>().join(" "));
            assert_eq!(run(&script).await.1, part.join("\n") + "\n");
        }
    }

    #[test]
    fn knows_shells_by_their_names() {
        for (program, kind, name) in [
            ("/usr/local/bin/bash", ShellKind::Posix, "bash"),
            ("bash-5.2", ShellKind::Posix, "bash"),
            ("C:/msys64/usr/bin/Bash.EXE", ShellKind::Posix, "bash"),
            ("/bin/sh", ShellKind::Posix, "bash"),
            ("pwsh", ShellKind::PowerShell, "PowerShell"),
            ("powershell.exe", ShellKind::PowerShell, "PowerShell"),
            ("/bin/zsh", ShellKind::Other, "zsh"),
            ("/home/bash/bin/fish", ShellKind::Other, "fish"),
        ] {
            let shell = Shell::find(Some(program));
            assert_eq!((shell.kind, &*shell.name()), (kind, name), "{program}");
        }
    }

    #[tokio::test]
    async fn does_not_wait_for_processes_left_behind() {
        let start = Instant::now();
        let (code, out) = run("sleep 90 & echo done").await;
        assert_eq!((code, out.as_str()), (Some(0), "done\n"));
        assert!(start.elapsed() < Duration::from_secs(60), "{:?}", start.elapsed());
    }

    #[tokio::test]
    async fn killing_a_tree_stops_its_grandchildren() {
        let dir = tempfile::tempdir().unwrap();
        let mark = dir.path().join("mark");
        let name = mark.to_string_lossy().replace('\\', "/");
        let script = format!("(sleep 2; echo alive > '{name}') & sleep 30");
        let mut merged = Merged::spawn(shell().command(&script).unwrap()).unwrap();
        tokio::time::sleep(Duration::from_millis(500)).await;
        merged.tree.kill();
        merged.tree.wait().await.unwrap();
        tokio::time::sleep(Duration::from_millis(2500)).await;
        assert!(!mark.exists(), "the grandchild kept running");
    }

    #[tokio::test]
    async fn the_rest_can_go_on() {
        for (rest, goes_on) in [(Rest::Keep, true), (Rest::Stop, false)] {
            let dir = tempfile::tempdir().unwrap();
            let late = dir.path().join("late");
            let wait = "for i in $(seq 200); do [ -e go ] && break; sleep 0.1; done";
            let script = format!("({wait}; echo x > late) > /dev/null 2>&1 & echo now");
            let mut command = Shell::find(None).command(&script).unwrap();
            command.current_dir(dir.path());
            let got = capture(command, None, Duration::from_secs(60), rest).await.unwrap();
            assert_eq!(got.stdout.trim(), "now");
            assert!(!late.exists(), "it waited for the rest");
            std::fs::write(dir.path().join("go"), "").unwrap();
            let started = Instant::now();
            let patience = Duration::from_secs(if goes_on { 60 } else { 1 });
            while !late.exists() && started.elapsed() < patience {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            assert_eq!(late.exists(), goes_on);
        }
    }

    #[tokio::test]
    async fn captures_output_and_passes_input() {
        let command = shell().command("cat; echo err >&2; exit 2").unwrap();
        let got =
            capture(command, Some("hello"), Duration::from_secs(20), Rest::Stop).await.unwrap();
        assert_eq!(got.code, Some(2));
        assert_eq!(got.stdout, "hello");
        assert_eq!(got.stderr.trim(), "err");
        let command = shell().command("sleep 30").unwrap();
        let error =
            capture(command, None, Duration::from_millis(300), Rest::Stop).await.unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::TimedOut);
    }
}
