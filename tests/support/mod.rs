//! Shared by the integration tests. Each test file uses a different part of it.
#![allow(dead_code, unused_imports)]

pub mod mcp_server;
pub mod mock_api;
pub mod program;
pub mod terminal;
pub mod world;

pub use mock_api::{Call, MockApi, Reply, call, text, web_search};
