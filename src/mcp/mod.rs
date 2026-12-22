//! A client for Model Context Protocol servers.

use std::collections::BTreeMap;

use serde::Deserialize;

/// How to reach an MCP server. The shape is the same as in Claude Code's `.mcp.json`.
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(default)]
pub struct ServerConfig {
    /// `stdio`, `http` or `sse`. By default it follows from `command` and `url`.
    #[serde(rename = "type")]
    pub kind: Option<String>,
    pub command: Option<String>,
    pub args: Vec<String>,
    pub env: BTreeMap<String, String>,
    pub url: Option<String>,
    pub headers: BTreeMap<String, String>,
    pub disabled: bool,
    /// Seconds to wait for a tool call.
    pub timeout: Option<u64>,
}
