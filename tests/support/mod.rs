//! Shared by the integration tests. Each test file uses a different part of it.
#![allow(dead_code, unused_imports)]

pub mod mock_api;

pub use mock_api::{Call, MockApi, Reply, call, text};
