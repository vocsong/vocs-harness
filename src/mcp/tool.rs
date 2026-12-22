//! The `mcp` tool: one tool through which the model finds and calls those of all servers.

use std::{path::Path, sync::Arc};

use async_trait::async_trait;
use base64::{Engine as _, engine::general_purpose::STANDARD};
use futures_util::future::join_all;
use serde_json::{Value, json};

use super::{Client, Failure, Server, Servers, State, ToolInfo};
use crate::{
    jsonrpc::INVALID_PARAMS,
    permissions::{Access, rules::covers_name},
    tools::{
        Tool, ToolContext, ToolOutput,
        files::image,
        output::{clean, shorten},
        schema::coerce,
        text_arg,
    },
    types::{ResultContent, ToolSpec},
    util::{ellipsize, first_line, plural, random_id},
};

/// A search describes this many tools in full.
const FULL: usize = 8;
/// And names this many more.
const NAMED: usize = 150;
const MAX_DESCRIPTION: usize = 4000;
const MAX_SCHEMA: usize = 12_000;
/// How many tool names of one server the first message lists.
const LISTED: usize = 80;

pub struct McpTool {
    servers: Arc<Servers>,
    /// If set, only tools that match one of these names, for example `mcp__github`.
    only: Option<Vec<String>>,
}

enum Request {
    Search(String),
    Call { server: Arc<Server>, tool: String, arguments: Value },
}

impl McpTool {
    pub fn new(servers: Arc<Servers>, only: Option<Vec<String>>) -> Self {
        Self { servers, only }
    }

    fn allows(&self, server: &Server, tool: &str) -> bool {
        let name = rule_name(server, tool);
        self.only.as_ref().is_none_or(|only| only.iter().any(|rule| covers_name(rule, &name)))
    }

    fn read(&self, input: &Value) -> Result<Request, String> {
        let name = text_arg(input, "tool").trim();
        if name.is_empty() {
            return Ok(Request::Search(text_arg(input, "search").trim().to_owned()));
        }
        let (server, tool) = self.split(name)?;
        if !self.allows(&server, &tool) {
            return Err(format!("You may not use {}/{tool}.", server.name));
        }
        let arguments = match &input["arguments"] {
            Value::Null => json!({}),
            arguments => arguments.clone(),
        };
        Ok(Request::Call { server, tool, arguments })
    }

    /// Reads `server/tool`, or `mcp__server__tool` as Claude Code writes it.
    fn split(&self, name: &str) -> Result<(Arc<Server>, String), String> {
        let servers = &self.servers.list;
        let prefixed = name.strip_prefix("mcp__").and_then(|rest| {
            servers.iter().find_map(|server| {
                let tool = rest.strip_prefix(&server.rule_name())?.strip_prefix("__")?;
                Some((server.clone(), tool.to_owned()))
            })
        });
        let slashed = || {
            servers.iter().find_map(|server| {
                let tool = name.strip_prefix(&server.name)?.strip_prefix('/')?;
                Some((server.clone(), tool.to_owned()))
            })
        };
        // Only the name of a tool is enough if a single server has it.
        let alone = || {
            let mut having = servers
                .iter()
                .filter(|server| server.known_tools().iter().any(|tool| tool.name == name));
            let server = having.next()?;
            having.next().is_none().then(|| (server.clone(), name.to_owned()))
        };
        prefixed.or_else(slashed).or_else(alone).ok_or_else(|| {
            let names: Vec<&str> = servers.iter().map(|server| server.name.as_str()).collect();
            format!(
                "There is no MCP tool \"{name}\". Write it as server/tool. The servers are: {}.",
                names.join(", ")
            )
        })
    }

    async fn search(&self, query: &str) -> ToolOutput {
        let query = query.to_lowercase();
        let words: Vec<&str> =
            query.split(|c: char| !c.is_alphanumeric()).filter(|word| !word.is_empty()).collect();
        let servers = join_all(self.servers.list.iter().map(async |server| {
            // Asking for a server by name is also a reason to try it again.
            let client = if query == server.name.to_lowercase() {
                server.client().await
            } else {
                match server.settled().await {
                    State::Ready(client) => Ok(client),
                    State::Failed(problem) => Err(problem),
                    State::Waiting | State::Connecting => Err("it is starting".into()),
                }
            };
            match client {
                Ok(client) => (server, Ok(client.tools().await)),
                Err(problem) => (server, Err(problem)),
            }
        }))
        .await;

        let mut notes = Vec::new();
        let mut found: Vec<(usize, &Server, ToolInfo)> = Vec::new();
        for (server, tools) in &servers {
            match tools {
                Ok(tools) => {
                    let tools = tools.iter().filter(|tool| self.allows(server, &tool.name));
                    found.extend(tools.filter_map(|tool| {
                        let score = score(&words, &server.name, tool);
                        (score > 0 || words.is_empty()).then(|| (score, &***server, tool.clone()))
                    }));
                }
                Err(problem) => notes.push(format!("{} is not available: {problem}.", server.name)),
            }
        }
        // Equal ones stay in the order of the server.
        found.sort_by_key(|(score, ..)| std::cmp::Reverse(*score));

        let mut parts = Vec::new();
        if found.is_empty() {
            parts.push("No MCP tool matches. Search with other words, with the name of a server, or with nothing to see all tools.".to_owned());
        }
        for (_, server, tool) in found.iter().take(FULL) {
            parts.push(describe(server, tool));
        }
        if found.len() > FULL {
            let more: Vec<String> = found[FULL..]
                .iter()
                .take(NAMED)
                .map(|(_, server, tool)| {
                    format!(
                        "- {}/{}: {}",
                        server.name,
                        tool.name,
                        first_line(&tool.description, 120)
                    )
                })
                .collect();
            let left = found.len().saturating_sub(FULL + NAMED);
            let end = if left > 0 { format!("\n…and {left} more") } else { String::new() };
            parts.push(format!(
                "More tools, whose arguments a search for their name shows:\n{}{end}",
                more.join("\n")
            ));
        }
        parts.extend(notes);
        ToolOutput::text(parts.join("\n\n")).with_details(json!({"found": found.len()}))
    }

    async fn call(
        &self,
        server: &Arc<Server>,
        name: &str,
        arguments: Value,
        cx: &ToolContext,
    ) -> ToolOutput {
        let client = match server.client().await {
            Ok(client) => client,
            Err(problem) => {
                return ToolOutput::error(format!("{} is not available: {problem}.", server.name));
            }
        };
        let Some(tool) = client.find(name).await else {
            return ToolOutput::error(self.unknown(server, &client, name));
        };
        let arguments = coerce(&tool.schema, arguments);
        let result = client.call(&tool, &arguments, cx.progress.clone()).await;
        match result {
            Ok(result) => {
                let mut output = show(&result, cx);
                if output.is_error && looks_like_bad_arguments(&output) {
                    output.content.push(ResultContent::text(expects(&tool)));
                }
                output
            }
            Err(Failure::Rpc(error)) => {
                let mut text = format!("{} answered with an error: {error}", server.name);
                if error.code == INVALID_PARAMS {
                    text = format!("{text}\n\n{}", expects(&tool));
                }
                ToolOutput::error(text)
            }
            Err(failure) => ToolOutput::error(format!(
                "The call to {} failed: {failure}. It may or may not have taken effect.",
                server.name
            )),
        }
    }

    fn unknown(&self, server: &Server, client: &Client, name: &str) -> String {
        let tools = client.known_tools();
        let words: Vec<String> =
            name.to_lowercase().split(['_', '-', '.']).map(str::to_owned).collect();
        let words: Vec<&str> = words.iter().map(String::as_str).collect();
        let mut similar: Vec<(usize, &str)> = tools
            .iter()
            .filter(|tool| self.allows(server, &tool.name))
            .map(|tool| (score(&words, "", tool), tool.name.as_str()))
            .filter(|(score, _)| *score > 0)
            .collect();
        similar.sort_by_key(|(score, _)| std::cmp::Reverse(*score));
        let names: Vec<&str> = similar.iter().take(5).map(|(_, name)| *name).collect();
        let hint = if names.is_empty() {
            "Search for the name of the server to see what it has.".to_owned()
        } else {
            format!("Did you mean {}?", names.join(", "))
        };
        format!("{} has no tool \"{name}\". {hint}", server.name)
    }
}

/// The name that permission rules and hooks know a tool by.
fn rule_name(server: &Server, tool: &str) -> String {
    format!("mcp__{}__{tool}", server.rule_name())
}

/// How well a tool fits the words. A tool with all of them comes first.
fn score(words: &[&str], server: &str, tool: &ToolInfo) -> usize {
    let (server, name) = (server.to_lowercase(), tool.name.to_lowercase());
    let description = tool.description.to_lowercase();
    let mut total = 0;
    let mut hits = 0;
    for word in words {
        // "issues" should find "issue".
        let stem = word.strip_suffix('s').filter(|stem| stem.len() > 2).unwrap_or(word);
        let points = if name.contains(stem) {
            6
        } else if server.contains(word) {
            4
        } else if description.contains(stem) {
            2
        } else {
            0
        };
        total += points;
        hits += usize::from(points > 0);
    }
    if hits > 0 && hits == words.len() {
        total += 100;
    }
    if words.join("_") == name || words.join("") == name {
        total += 100;
    }
    total
}

fn describe(server: &Server, tool: &ToolInfo) -> String {
    let description = ellipsize(&tool.description, MAX_DESCRIPTION);
    format!("## {}/{}\n{description}\n{}", server.name, tool.name, expects(tool))
        .replace("\n\n\n", "\n\n")
}

fn expects(tool: &ToolInfo) -> String {
    format!("Arguments: {}", ellipsize(&tool.schema.to_string(), MAX_SCHEMA))
}

fn looks_like_bad_arguments(output: &ToolOutput) -> bool {
    let text = crate::types::join_text(&output.content).to_lowercase();
    text.contains("-32602")
        || text.contains("invalid argument")
        || text.contains("validation error")
}

/// Turns a server's result into one for the model.
fn show(result: &Value, cx: &ToolContext) -> ToolOutput {
    let mut texts: Vec<String> = Vec::new();
    let mut images = Vec::new();
    for part in result["content"].as_array().into_iter().flatten() {
        let text = |key: &str| part[key].as_str().unwrap_or_default();
        match text("type") {
            "text" => texts.push(clean(text("text"))),
            "image" => match STANDARD.decode(text("data")).map(|bytes| image(&bytes)) {
                Ok(Ok(source)) if cx.images => images.push(ResultContent::Image { source }),
                Ok(Ok(_)) => texts.push("[an image, which this model cannot see]".into()),
                _ => texts.push(save(text("data"), text("mimeType"), cx)),
            },
            "audio" => texts.push(save(text("data"), text("mimeType"), cx)),
            "resource" => {
                let resource = &part["resource"];
                let uri = resource["uri"].as_str().unwrap_or_default();
                match (resource["text"].as_str(), resource["blob"].as_str()) {
                    (Some(text), _) => texts.push(format!("{uri}:\n{}", clean(text))),
                    (None, Some(blob)) => {
                        let kind = resource["mimeType"].as_str().unwrap_or_default();
                        texts.push(format!("{uri}: {}", save(blob, kind, cx)));
                    }
                    (None, None) => texts.push(uri.to_owned()),
                }
            }
            "resource_link" => {
                let about = [text("name"), text("description")].join(" ");
                texts.push(format!("{} ({})", text("uri"), about.trim()));
            }
            other => texts.push(format!("[content of an unknown type: {other}]")),
        }
    }
    let structured = result.get("structuredContent").filter(|value| !value.is_null());
    if texts.iter().all(|text| text.trim().is_empty())
        && let Some(structured) = structured
    {
        texts = vec![serde_json::to_string_pretty(structured).unwrap_or_default()];
    }
    let text = shorten(texts.join("\n\n").trim(), &cx.logs, "mcp");
    let mut content = Vec::new();
    if !text.is_empty() || images.is_empty() {
        content.push(ResultContent::text(if text.is_empty() { "Done.".into() } else { text }));
    }
    content.extend(images);
    ToolOutput { content, is_error: result["isError"] == true, ..ToolOutput::default() }
}

/// Saves something that the model cannot read directly.
fn save(data: &str, kind: &str, cx: &ToolContext) -> String {
    let Ok(bytes) = STANDARD.decode(data) else {
        return format!("[{kind} that could not be decoded]");
    };
    let extension: String =
        kind.rsplit('/').next().unwrap_or("").chars().filter(char::is_ascii_alphanumeric).collect();
    let extension = if extension.is_empty() { "bin".to_owned() } else { extension };
    let path = cx.logs.join(format!("mcp-{}.{extension}", random_id(8)));
    match std::fs::create_dir_all(&cx.logs).and_then(|()| std::fs::write(&path, bytes)) {
        Ok(()) => format!("[{kind}, saved as {}]", path.display()),
        Err(error) => format!("[{kind} that could not be saved: {error}]"),
    }
}

impl Servers {
    /// What the model is told about the servers at the start.
    pub(crate) fn describe(&self) -> Option<String> {
        if self.list.is_empty() {
            return None;
        }
        let mut lines = vec![
            "Servers whose tools you can call with the mcp tool. Search there first to see which arguments a tool takes.".to_owned(),
        ];
        let mut notes = Vec::new();
        for server in &self.list {
            let state = match server.state() {
                State::Ready(client) => {
                    let tools = client.known_tools();
                    let names: Vec<&str> =
                        tools.iter().take(LISTED).map(|tool| tool.name.as_str()).collect();
                    if !client.instructions().is_empty() {
                        notes.push(format!(
                            "<server name=\"{}\">\n{}\n</server>",
                            server.name,
                            client.instructions()
                        ));
                    }
                    match tools.len() {
                        0 => "no tools".to_owned(),
                        count if count > LISTED => {
                            format!("{} and {} more", names.join(", "), count - LISTED)
                        }
                        _ => names.join(", "),
                    }
                }
                State::Failed(problem) => format!("not available ({problem})"),
                State::Waiting | State::Connecting => {
                    "still starting; a search waits for it".to_owned()
                }
            };
            lines.push(format!("- {}: {state}", server.name));
        }
        lines.extend(notes);
        Some(format!("<mcp_servers>\n{}\n</mcp_servers>", lines.join("\n")))
    }

    /// The state of each server in one line, for people.
    pub fn summary(&self) -> Vec<(String, bool, String)> {
        let line = |server: &Arc<Server>| {
            let (ready, text) = match server.state() {
                State::Ready(client) if client.is_closed() => (false, "ended".to_owned()),
                State::Ready(client) => {
                    let count = plural(client.known_tools().len(), "tool");
                    let mut text = format!("{count} ({})", client.about());
                    let rejected = client.rejected_tools();
                    if !rejected.is_empty() {
                        text += &format!(". Left out: {}", rejected.join("; "));
                    }
                    (true, text)
                }
                State::Failed(problem) => (false, problem),
                State::Waiting | State::Connecting => (false, "starting".to_owned()),
            };
            (server.name.clone(), ready, text)
        };
        self.list.iter().map(line).collect()
    }
}

#[async_trait]
impl Tool for McpTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "mcp".into(),
            description: "Finds and calls the tools of the MCP servers that the first message lists. With search, it returns matching tools with their descriptions and arguments. With tool, it calls one. Search before you call a tool for the first time, so that you know its arguments.".into(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "search": {"type": "string", "description": "Words that describe the tool, a tool name, or the name of a server for all of its tools"},
                    "tool": {"type": "string", "description": "The tool to call, as server/tool"},
                    "arguments": {"type": "object", "description": "The arguments for the tool"},
                },
                "additionalProperties": false,
            }),
        }
    }

    fn access(&self, input: &Value, _: &Path) -> Result<Access, String> {
        Ok(match self.read(input)? {
            Request::Search(_) => Access::None,
            Request::Call { server, tool, .. } => Access::External {
                read_only: server
                    .known_tools()
                    .iter()
                    .any(|info| info.name == tool && info.read_only),
                trusted: false,
            },
        })
    }

    fn permission_name(&self, input: &Value) -> String {
        match self.read(input) {
            Ok(Request::Call { server, tool, .. }) => rule_name(&server, &tool),
            _ => "mcp".into(),
        }
    }

    fn title(&self, input: &Value, _: &Path) -> String {
        let name = text_arg(input, "tool");
        if name.is_empty() {
            return format!("search: {}", text_arg(input, "search"));
        }
        match &input["arguments"] {
            Value::Object(arguments) if !arguments.is_empty() => {
                format!("{name} {}", ellipsize(&input["arguments"].to_string(), 200))
            }
            _ => name.to_owned(),
        }
    }

    async fn run(&self, input: Value, cx: &ToolContext) -> ToolOutput {
        let work = async {
            match self.read(&input) {
                Ok(Request::Search(query)) => self.search(&query).await,
                Ok(Request::Call { server, tool, arguments }) => {
                    self.call(&server, &tool, arguments, cx).await
                }
                Err(problem) => ToolOutput::error(problem),
            }
        };
        tokio::select! {
            output = work => output,
            () = cx.cancel.cancelled() => ToolOutput::error(
                "The user stopped this call before it finished. It may or may not have taken effect.",
            ),
        }
    }
}
