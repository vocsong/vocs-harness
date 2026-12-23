//! Shared by the integration tests. Each test file uses a different part of it.
#![allow(dead_code, unused_imports)]

use std::{
    path::Path,
    time::{Duration, Instant},
};

pub mod mcp_server;
pub mod mock_api;
pub mod program;
pub mod terminal;
pub mod world;

pub use mock_api::{Call, MockApi, Reply, call, text, web_search};

/// How long a test waits for something that usually comes at once. A busy computer can need a while.
pub const PATIENCE: Duration = Duration::from_secs(60);

/// Waits until a command has written a file.
pub async fn appears(path: &Path) {
    let began = Instant::now();
    while !path.exists() {
        assert!(began.elapsed() < PATIENCE, "nobody writes {}", path.display());
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}
