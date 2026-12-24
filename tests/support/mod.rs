//! Shared by the integration tests. Each test file uses a different part of it.
#![allow(dead_code, unused_imports)]

use std::{
    path::Path,
    time::{Duration, Instant},
};

use tempfile::TempDir;

pub mod mcp_server;
pub mod mock_api;
pub mod program;
pub mod terminal;
pub mod world;

pub use mock_api::{Call, MockApi, Reply, call, text, web_search};

/// How long a test waits for something that usually comes at once. A busy computer can need a while.
pub const PATIENCE: Duration = Duration::from_secs(60);

/// A folder that goes away with the test. At its end, something can still be busy in there, such as
/// the thread that writes the manual, and then it cannot be deleted at once.
pub struct Folder(TempDir);

impl Folder {
    pub fn new() -> Self {
        Self(tempfile::tempdir().unwrap())
    }

    pub fn path(&self) -> &Path {
        self.0.path()
    }
}

impl Drop for Folder {
    fn drop(&mut self) {
        let began = Instant::now();
        while std::fs::remove_dir_all(self.path()).is_err()
            && self.path().exists()
            && began.elapsed() < Duration::from_secs(10)
        {
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

/// Waits until a command has written a file.
pub async fn appears(path: &Path) {
    let began = Instant::now();
    while !path.exists() {
        assert!(began.elapsed() < PATIENCE, "nobody writes {}", path.display());
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}
