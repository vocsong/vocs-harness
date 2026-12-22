//! The real program in a folder of its own, against the mock API.

use std::{
    path::PathBuf,
    process::{Output, Stdio},
    time::Duration,
};

use serde_json::Value;
use tempfile::TempDir;
use tokio::{io::AsyncWriteExt, process::Command};
use vocs_harness::paths::Home;

use super::{MockApi, Reply};

/// The names of the variables that hold keys of the person who runs the tests. No test may use them.
pub fn credentials() -> impl Iterator<Item = String> {
    std::env::vars_os().filter_map(|(name, _)| name.into_string().ok()).filter(|name| {
        name.starts_with("ANTHROPIC_") || name.ends_with("_API_KEY") || name.ends_with("_TOKEN")
    })
}

pub struct World {
    pub api: MockApi,
    /// The user's home folder. Ours is inside it.
    pub user: TempDir,
    pub work: TempDir,
}

impl World {
    pub async fn new(replies: impl IntoIterator<Item = Reply>) -> Self {
        let api = MockApi::scripted(replies).await;
        let world =
            Self { api, user: tempfile::tempdir().unwrap(), work: tempfile::tempdir().unwrap() };
        std::fs::create_dir_all(world.home().0).unwrap();
        std::fs::write(world.home().join("settings.json"), world.api.settings().to_string())
            .unwrap();
        world
    }

    pub fn home(&self) -> Home {
        Home(self.user.path().join(".vocs-harness"))
    }

    pub fn path(&self, name: &str) -> PathBuf {
        self.work.path().join(name)
    }

    pub fn command(&self, args: &[&str]) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_vh"));
        command
            .args(args)
            .current_dir(self.work.path())
            .env("HOME", self.user.path())
            .env("USERPROFILE", self.user.path())
            .env("VH_HOME", self.home().0)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        for name in credentials() {
            command.env_remove(name);
        }
        command
    }

    pub async fn run(&self, args: &[&str]) -> Output {
        let output = self.command(args).output();
        tokio::time::timeout(Duration::from_secs(60), output).await.expect("it ends").unwrap()
    }

    pub async fn run_with_input(&self, args: &[&str], input: &str) -> Output {
        let mut child = self.command(args).stdin(Stdio::piped()).spawn().unwrap();
        child.stdin.take().unwrap().write_all(input.as_bytes()).await.unwrap();
        child.wait_with_output().await.unwrap()
    }

    #[track_caller]
    pub fn check_history(&self) {
        assert_eq!(self.api.problems(), Vec::<String>::new());
    }

    pub fn session_files(&self) -> Vec<PathBuf> {
        let dir = self.home().sessions_for(&vocs_harness::paths::real_path(self.work.path()));
        let files = std::fs::read_dir(dir).into_iter().flatten().flatten().map(|file| file.path());
        files.filter(|path| path.extension().is_some_and(|ext| ext == "jsonl")).collect()
    }
}

pub fn stdout(output: &Output) -> String {
    String::from_utf8(output.stdout.clone()).unwrap().replace("\r\n", "\n")
}

pub fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).replace("\r\n", "\n")
}

pub fn json_lines(output: &Output) -> Vec<Value> {
    stdout(output).lines().map(|line| serde_json::from_str(line).unwrap()).collect()
}
