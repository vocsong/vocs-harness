//! Between the agent's types and those of the Agent Client Protocol.

use std::{collections::BTreeMap, path::Path};

use serde::Deserialize;
use serde_json::{Value, json};

use crate::{
    agent::{Agent, ApprovalRequest, Question, UserInput},
    cli::input::{attached, file},
    mcp::ServerConfig,
    paths,
    permissions::Mode,
    read,
    tools::{files::decode_image, label, text_arg},
    types::{Block, ResultContent, ToolResult, Usage},
    util::{ellipsize, format_tokens},
};

/// What a client can do beyond the basics.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Client {
    /// Shows short messages that are not part of the conversation.
    pub notices: bool,
    pub compaction: bool,
    /// Shows forms, for questions.
    pub forms: bool,
}

impl Client {
    pub fn new(capabilities: &Value) -> Self {
        let has = |group: &str, name: &str| capabilities[group][name].is_object();
        Self {
            notices: has("session", "notices"),
            compaction: has("session", "compaction"),
            forms: has("elicitation", "form"),
        }
    }
}

// From the client --------------------------------------------------------------------------------

#[derive(Deserialize)]
pub struct Pair {
    name: String,
    value: String,
}

/// An MCP server that the client hands over.
#[derive(Deserialize)]
pub struct McpServer {
    name: String,
    #[serde(default, rename = "type")]
    kind: Option<String>,
    #[serde(default)]
    command: Option<String>,
    #[serde(default)]
    args: Vec<String>,
    #[serde(default)]
    env: Vec<Pair>,
    #[serde(default)]
    url: Option<String>,
    #[serde(default)]
    headers: Vec<Pair>,
}

impl McpServer {
    pub fn into_config(self) -> (String, ServerConfig) {
        let map = |pairs: Vec<Pair>| -> BTreeMap<String, String> {
            pairs.into_iter().map(|pair| (pair.name, pair.value)).collect()
        };
        let config = ServerConfig {
            kind: self.kind,
            command: self.command,
            args: self.args,
            env: map(self.env),
            url: self.url,
            headers: map(self.headers),
            // The client has filled in all values already.
            literal: true,
            ..ServerConfig::default()
        };
        (self.name, config)
    }
}

/// Reads the content of a prompt. Files that come with it go in front of the text, which then
/// mentions them as `@path`.
pub fn prompt(blocks: &[Value], cwd: &Path) -> Result<UserInput, String> {
    let mut content = Vec::new();
    let mut text = String::new();
    for block in blocks {
        match block["type"].as_str().unwrap_or_default() {
            "text" => text.push_str(text_arg(block, "text")),
            "image" => {
                content.push(Block::Image { source: decode_image(text_arg(block, "data"))? });
            }
            "resource_link" => text.push_str(&mention(text_arg(block, "uri"), cwd)),
            "resource" => {
                let resource = &block["resource"];
                let uri = text_arg(resource, "uri");
                if let Some(written) = resource["text"].as_str() {
                    content.push(file(written, mention(uri, cwd).trim_start_matches('@')));
                } else if text_arg(resource, "mimeType").starts_with("image/") {
                    let source = decode_image(text_arg(resource, "blob"))?;
                    content.push(Block::Image { source });
                }
                text.push_str(&mention(uri, cwd));
            }
            "audio" => return Err("this agent cannot listen to audio".into()),
            other => return Err(format!("this agent cannot read content of the type \"{other}\"")),
        }
    }
    if !text.trim().is_empty() {
        content.push(Block::text(text));
    }
    if content.is_empty() {
        return Err("the prompt is empty".into());
    }
    Ok(UserInput { content, ..UserInput::default() })
}

/// `@src/main.rs#L10-20` for a file, and the address for anything else.
fn mention(uri: &str, cwd: &Path) -> String {
    match paths::from_uri(uri) {
        Some(mut path) => {
            // An editor can know the folder by another name: through a link, or a short one.
            if !path.starts_with(cwd) && !paths::is_foreign(&path, cwd) {
                let real = paths::real_path(&path);
                path = if real.starts_with(cwd) { real } else { path };
            }
            let part = uri.split_once('#').map(|(_, part)| format!("#{part}"));
            format!("@{}{}", paths::display(&path, cwd), part.unwrap_or_default())
        }
        None => uri.to_owned(),
    }
}

// To the client ----------------------------------------------------------------------------------

pub fn text_block(text: &str) -> Value {
    json!({"type": "text", "text": text})
}

/// Text as a part of a tool call.
pub fn text(text: &str) -> Value {
    json!({"type": "content", "content": text_block(text)})
}

/// The blocks of a message from the user.
pub fn user_blocks(content: &[Block], cwd: &Path) -> Vec<Value> {
    let blocks = content.iter().filter_map(|block| match (attached(block), block) {
        (Some(name), _) => {
            let uri = paths::to_uri(&paths::resolve(cwd, name));
            Some(json!({"type": "resource_link", "uri": uri, "name": name}))
        }
        (None, Block::Text { text, .. }) => Some(text_block(text)),
        (None, Block::Image { source }) => {
            Some(json!({"type": "image", "mimeType": source.media_type, "data": source.data}))
        }
        _ => None,
    });
    blocks.collect()
}

/// The kind of a tool, by which clients choose an icon and some decide what needs approval.
fn kind(tool: &str) -> &'static str {
    match tool {
        "read" => "read",
        "write" | "edit" => "edit",
        "bash" | "shell" => "execute",
        "grep" | "glob" => "search",
        "web_fetch" => "fetch",
        "agent" => "think",
        "exit_plan" => "switch_mode",
        _ => "other",
    }
}

pub fn title(name: &str, title: &str) -> String {
    let title = format!("{} {}", label(name), title.trim());
    match title.trim().trim_end_matches(':') {
        "" => name.to_owned(),
        title => title.to_owned(),
    }
}

/// The file or folder that a call is about.
fn locations(name: &str, input: &Value, cwd: &Path) -> Value {
    let path = text_arg(input, "path");
    if path.is_empty() || !matches!(name, "read" | "write" | "edit" | "grep" | "glob") {
        return json!([]);
    }
    let mut location = json!({"path": paths::resolve(cwd, path)});
    if let Some(line) = input["offset"].as_u64() {
        location["line"] = line.into();
    }
    json!([location])
}

/// A tool call without its state.
pub fn call(id: &str, name: &str, short: &str, input: &Value, cwd: &Path) -> Value {
    json!({
        "toolCallId": id,
        "name": name,
        "title": title(name, short),
        "kind": kind(name),
        "locations": locations(name, input, cwd),
        "rawInput": input,
    })
}

fn diff(path: &str, old: Option<&str>, new: &str) -> Value {
    json!({"type": "diff", "path": path, "oldText": old, "newText": new})
}

/// What a call would change, as far as its input says so.
fn proposed(name: &str, input: &Value, cwd: &Path) -> Vec<Value> {
    let path = paths::resolve(cwd, text_arg(input, "path"));
    let shown = path.to_string_lossy();
    match name {
        "write" => {
            // Nobody has agreed to contact another computer yet.
            let is_near = !paths::is_foreign(&path, cwd);
            let old = is_near.then(|| read::text(&path).ok()).flatten().map(|(text, _)| text);
            vec![diff(&shown, old.as_deref(), text_arg(input, "content"))]
        }
        "edit" => {
            let edits = input["edits"].as_array().into_iter().flatten();
            edits
                .map(|edit| {
                    diff(&shown, Some(text_arg(edit, "oldText")), text_arg(edit, "newText"))
                })
                .collect()
        }
        _ => Vec::new(),
    }
}

/// One passage of a unified diff.
#[derive(Debug, PartialEq)]
struct Hunk {
    /// The first changed line, counted from 1 in the new text.
    line: u64,
    old: String,
    new: String,
}

fn hunks(diff: &str) -> Vec<Hunk> {
    let mut hunks: Vec<Hunk> = Vec::new();
    let mut changed = false;
    // Whether the last line was in the old and in the new text.
    let mut last = (false, false);
    for line in diff.split_inclusive('\n') {
        if let Some(head) = line.strip_prefix("@@ ") {
            let start = head.split_once('+').and_then(|(_, new)| {
                new.split([',', ' ']).next().and_then(|start| start.parse().ok())
            });
            hunks.push(Hunk { line: start.unwrap_or(1), old: String::new(), new: String::new() });
            changed = false;
            continue;
        }
        let Some(hunk) = hunks.last_mut() else { continue };
        match line.split_at_checked(1) {
            Some((" ", rest)) => {
                last = (true, true);
                hunk.line += u64::from(!changed);
                hunk.old.push_str(rest);
                hunk.new.push_str(rest);
            }
            Some(("-", rest)) => {
                (last, changed) = ((true, false), true);
                hunk.old.push_str(rest);
            }
            Some(("+", rest)) => {
                (last, changed) = ((false, true), true);
                hunk.new.push_str(rest);
            }
            // "\ No newline at end of file"
            Some(("\\", _)) => {
                if last.0 {
                    hunk.old.pop();
                }
                if last.1 {
                    hunk.new.pop();
                }
            }
            _ => {}
        }
    }
    hunks
}

/// The changes to a file as diffs, and where the first one is.
fn changes(input: &Value, details: &Value) -> Option<(Vec<Value>, Value)> {
    let path = details["path"].as_str()?;
    if details["created"] == true {
        let content = vec![diff(path, None, text_arg(input, "content"))];
        return Some((content, json!([{"path": path}])));
    }
    let mut hunks = hunks(details["diff"].as_str()?);
    if details["cut"] == true && hunks.len() > 1 {
        // The last passage is not complete.
        hunks.pop();
    }
    let first = hunks.first()?.line;
    let content = hunks.iter().map(|hunk| diff(path, Some(&hunk.old), &hunk.new)).collect();
    Some((content, json!([{"path": path, "line": first}])))
}

/// The end of a call: its state and what came out of it.
pub fn call_end(id: &str, input: &Value, result: &ToolResult) -> Value {
    let status = if result.is_error { "failed" } else { "completed" };
    let mut update = json!({"toolCallId": id, "status": status});
    let details = result.details.as_ref().unwrap_or(&Value::Null);
    if let Some((content, locations)) = changes(input, details) {
        update["content"] = content.into();
        update["locations"] = locations;
        return update;
    }
    let content = result.content.iter().map(|part| match part {
        ResultContent::Text { text: written } => text(written),
        ResultContent::Image { source } => json!({
            "type": "content",
            "content": {"type": "image", "mimeType": source.media_type, "data": source.data},
        }),
    });
    update["content"] = content.collect();
    update
}

fn option(id: &str, name: &str, kind: &str) -> Value {
    json!({"optionId": id, "name": name, "kind": kind})
}

/// Asks for approval of a call. The answers are `once`, `session`, `project` and `decline`.
pub fn approval(request: &ApprovalRequest, cwd: &Path) -> Value {
    let ApprovalRequest { call: asked, title, reason, suggestions, agent } = request;
    let who = match agent {
        Some(agent) => format!(" The subagent \"{agent}\" wants to do it."),
        None => String::new(),
    };
    let mut content = vec![text(&format!("This {reason}.{who}"))];
    content.extend(proposed(&asked.name, &asked.input, cwd));
    let mut call = call(&asked.id, &asked.name, title, &asked.input, cwd);
    call["status"] = "pending".into();
    call["content"] = content.into();
    let mut options = vec![option("once", "Allow once", "allow_once")];
    if !suggestions.is_empty() {
        let rules = ellipsize(&suggestions.join(", "), 80);
        options.push(option("session", &format!("Allow {rules} in this session"), "allow_always"));
        options.push(option("project", &format!("Allow {rules} in this project"), "allow_always"));
    }
    options.push(option("decline", "Decline", "reject_once"));
    json!({"toolCall": call, "options": options})
}

/// Asks what to do with a plan. The answers are the ids of modes, and `decline`.
pub fn plan_review(call_id: &str, plan: &str) -> Value {
    json!({
        "toolCall": {
            "toolCallId": call_id,
            "title": "The plan is ready",
            "kind": "switch_mode",
            "status": "pending",
            "content": [text(plan)],
            "rawInput": {"plan": plan},
        },
        "options": [
            option(Mode::AcceptEdits.as_str(), "Yes, and accept edits", "allow_always"),
            option(Mode::Default.as_str(), "Yes, and ask before edits", "allow_once"),
            option("decline", "No, keep planning", "reject_once"),
        ],
    })
}

/// A question as a form with the field `answer`, and `answer_other` for the user's own words.
pub fn form(question: &Question) -> Value {
    let Question { question: words, options, multiple, .. } = question;
    let choices: Vec<Value> = options
        .iter()
        .map(|choice| {
            let mut option = json!({"const": choice.label, "title": choice.label});
            if let Some(description) = &choice.description {
                option["description"] = description.as_str().into();
            }
            option
        })
        .collect();
    let schema = if choices.is_empty() {
        json!({
            "type": "object",
            "properties": {"answer": {"type": "string", "title": words}},
            "required": ["answer"],
        })
    } else {
        let mut answer = json!({"type": "string", "title": words, "oneOf": choices});
        if *multiple {
            answer = json!({"type": "array", "title": words, "items": {"anyOf": choices}});
        }
        let mut properties = json!({"answer": answer});
        if !question.is_closed() {
            properties["answer_other"] = json!({"type": "string", "title": "Another answer"});
        }
        json!({"type": "object", "properties": properties})
    };
    json!({"mode": "form", "message": "The agent has a question.", "requestedSchema": schema})
}

/// The answer in a filled-in form.
pub fn form_answer(content: &Value, multiple: bool) -> Option<String> {
    let mut answers: Vec<&str> = match &content["answer"] {
        Value::String(answer) => vec![answer],
        Value::Array(answers) => answers.iter().filter_map(Value::as_str).collect(),
        _ => Vec::new(),
    };
    if let Some(other) = content["answer_other"].as_str().filter(|text| !text.trim().is_empty()) {
        if !multiple {
            answers.clear();
        }
        answers.push(other);
    }
    answers.retain(|answer| !answer.trim().is_empty());
    (!answers.is_empty()).then(|| answers.join(", "))
}

/// A question for clients that only know requests for permission.
pub fn choice(call_id: &str, question: &Question) -> Value {
    let choices = question.options.iter().enumerate();
    let mut options: Vec<Value> = choices
        .map(|(index, choice)| option(&index.to_string(), &choice.label, "allow_once"))
        .collect();
    options.push(option("decline", "None of these", "reject_once"));
    let details: Vec<String> = question
        .options
        .iter()
        .filter_map(|choice| Some(format!("- {}: {}", choice.label, choice.description.as_ref()?)))
        .collect();
    let content = if details.is_empty() { Vec::new() } else { vec![text(&details.join("\n"))] };
    json!({
        "toolCall": {
            "toolCallId": call_id,
            "title": question.question,
            "kind": "other",
            "status": "pending",
            "content": content,
        },
        "options": options,
    })
}

pub fn usage(usage: &Usage) -> Value {
    json!({
        "totalTokens": usage.context_tokens(),
        "inputTokens": usage.input,
        "outputTokens": usage.output,
        "thoughtTokens": usage.thinking,
        "cachedReadTokens": usage.cache_read,
        "cachedWriteTokens": usage.cache_write,
    })
}

/// The modes that a client offers. One that does not ask at all is there only while it is on.
fn offered_modes(current: Mode) -> impl Iterator<Item = Mode> {
    Mode::ALL.into_iter().filter(move |mode| *mode != Mode::DontAsk || current == Mode::DontAsk)
}

fn mode_name(mode: Mode) -> String {
    let label = mode.label();
    format!("{}{}", label[..1].to_uppercase(), &label[1..])
}

pub fn modes(current: Mode) -> Value {
    let modes: Vec<Value> = offered_modes(current)
        .map(|mode| json!({"id": mode, "name": mode_name(mode), "description": mode.description()}))
        .collect();
    json!({"currentModeId": current, "availableModes": modes})
}

/// The settings that a client can change: the mode, the model and its effort.
pub fn config_options(agent: &Agent) -> Value {
    let select = |id: &str, name: &str, category: &str, current: Value, options: Vec<Value>| {
        json!({
            "type": "select", "id": id, "name": name, "category": category,
            "currentValue": current, "options": options,
        })
    };
    let mode = agent.mode();
    let modes = offered_modes(mode).map(
        |mode| json!({"value": mode, "name": mode_name(mode), "description": mode.description()}),
    );
    let mut all = vec![select("mode", "Mode", "mode", json!(mode), modes.collect())];

    let (current, registry) = (agent.model(), agent.registry());
    let mut models: Vec<_> = registry
        .catalog
        .models()
        .iter()
        .filter(|model| registry.is_ready(&model.provider))
        .cloned()
        .collect();
    if !models.iter().any(|model| model.full_name() == current.full_name()) {
        models.insert(0, current.clone());
    }
    let several = models.iter().any(|model| model.provider != models[0].provider);
    let models = models.iter().map(|model| {
        let name = match several {
            true => format!("{} ({})", model.name, model.provider),
            false => model.name.clone(),
        };
        let mut description = format!("{} tokens of context", format_tokens(model.context));
        if let Some(price) = &model.price {
            description
                .push_str(&format!(", ${} in and ${} out per million", price.input, price.output));
        }
        json!({"value": model.full_name(), "name": name, "description": description})
    });
    all.push(select("model", "Model", "model", current.full_name().into(), models.collect()));

    if let Some(effort) = agent.effort().filter(|_| !current.efforts.is_empty()) {
        let levels = current.efforts.iter().map(|(level, _)| {
            let name = level.as_str();
            json!({"value": level, "name": format!("{}{}", name[..1].to_uppercase(), &name[1..])})
        });
        all.push(select("effort", "Effort", "thought_level", json!(effort), levels.collect()));
    }
    all.into()
}

/// The slash commands that a client offers.
pub fn commands(agent: &Agent) -> Value {
    let mut commands = vec![json!({
        "name": "compact",
        "description": "Summarize the conversation to make room",
        "input": {"hint": "what matters most"},
    })];
    for command in agent.commands().iter().filter(|command| command.name != "compact") {
        let mut offered = json!({
            "name": command.name,
            "description": ellipsize(&command.description, 300),
        });
        if !command.hint.is_empty() {
            offered["input"] = json!({"hint": command.hint});
        }
        commands.push(offered);
    }
    commands.into()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{agent::Choice, tools::ToolOutput, types::ToolCall};

    fn cwd() -> &'static Path {
        Path::new(if cfg!(windows) { r"C:\work" } else { "/work" })
    }

    fn uri(path: &str) -> String {
        paths::to_uri(&cwd().join(path))
    }

    #[test]
    fn prompts_are_read_with_their_files() {
        let blocks = [
            json!({"type": "text", "text": "Compare "}),
            json!({"type": "resource_link", "uri": uri("src/a.rs"), "name": "a.rs"}),
            json!({"type": "text", "text": " with "}),
            json!({"type": "resource", "resource": {"uri": format!("{}#L2-3", uri("b.rs")), "text": "x\ny\n"}}),
            json!({"type": "text", "text": " and "}),
            json!({"type": "resource_link", "uri": "https://example.com/c", "name": "c"}),
        ];
        let input = prompt(&blocks, cwd()).unwrap();
        assert_eq!(input.content.len(), 2);
        assert_eq!(
            input.text(),
            "<file path=\"b.rs#L2-3\">\nx\ny\n</file>\nCompare @src/a.rs with @b.rs#L2-3 and https://example.com/c"
        );
        let shown = user_blocks(&input.content, cwd());
        assert_eq!(shown[0]["type"], "resource_link");
        assert_eq!(shown[1]["type"], "text");

        assert!(prompt(&[], cwd()).is_err());
        assert!(prompt(&[json!({"type": "text", "text": " "})], cwd()).is_err());
        assert!(prompt(&[json!({"type": "audio", "data": "", "mimeType": ""})], cwd()).is_err());
        assert!(
            prompt(&[json!({"type": "image", "data": "eA==", "mimeType": ""})], cwd()).is_err()
        );
    }

    #[test]
    fn calls_have_titles_and_places() {
        let read = call("1", "read", "a.rs:5-", &json!({"path": "a.rs", "offset": 5}), cwd());
        assert_eq!((&read["title"], &read["kind"]), (&json!("Read a.rs:5-"), &json!("read")));
        assert_eq!(read["locations"], json!([{"path": cwd().join("a.rs"), "line": 5}]));
        let bash = call("2", "bash", "ls\nls", &json!({"command": "ls\nls"}), cwd());
        assert_eq!((&bash["title"], &bash["locations"]), (&json!("ls\nls"), &json!([])));
        assert_eq!(title("agent", ""), "Agent");
        assert_eq!(title("mcp", ""), "mcp");
        assert_eq!(title("deploy", "to prod"), "deploy to prod");
    }

    #[test]
    fn diffs_are_split_into_passages() {
        let old: String = (1..=30).map(|line| format!("{line}\n")).collect();
        let new = old.replace("\n5\n", "\nfive\nmore\n").replace("30\n", "thirty");
        let details = crate::tools::files::diff(&old, &new);
        let hunks = hunks(details["diff"].as_str().unwrap());
        assert_eq!(hunks.len(), 2);
        assert_eq!(hunks[0].line, 5);
        assert_eq!(hunks[0].old, "2\n3\n4\n5\n6\n7\n8\n");
        assert_eq!(hunks[0].new, "2\n3\n4\nfive\nmore\n6\n7\n8\n");
        assert_eq!((hunks[1].line, hunks[1].old.as_str()), (31, "27\n28\n29\n30\n"));
        assert_eq!(hunks[1].new, "27\n28\n29\nthirty");

        let details = crate::tools::files::diff("a\n\nb", "a\n\nb\n");
        let hunks = self::hunks(details["diff"].as_str().unwrap());
        assert_eq!((hunks[0].old.as_str(), hunks[0].new.as_str()), ("a\n\nb", "a\n\nb\n"));
    }

    #[test]
    fn results_show_changes_text_and_images() {
        let mut details = crate::tools::files::diff("a\nb\n", "a\nc\n");
        details["path"] = "f".into();
        let result = |output: ToolOutput| ToolResult {
            tool_use_id: "1".into(),
            tool_name: "edit".into(),
            content: output.content,
            is_error: output.is_error,
            details: output.details,
        };
        let end = call_end("1", &json!({}), &result(ToolOutput::text("ok").with_details(details)));
        assert_eq!(
            end["content"],
            json!([{"type": "diff", "path": "f", "oldText": "a\nb\n", "newText": "a\nc\n"}])
        );
        assert_eq!(end["locations"], json!([{"path": "f", "line": 2}]));

        let details = json!({"path": "f", "created": true, "diff": "@@ -0,0 +1 @@\n+x\n"});
        let input = json!({"path": "f", "content": "x\n"});
        let end = call_end("1", &input, &result(ToolOutput::text("ok").with_details(details)));
        assert_eq!(end["content"][0]["oldText"], Value::Null);
        assert_eq!(end["content"][0]["newText"], "x\n");

        let end = call_end("1", &input, &result(ToolOutput::error("no")));
        assert_eq!((&end["status"], &end["content"]), (&json!("failed"), &json!([text("no")])));
    }

    #[test]
    fn approvals_say_why_and_offer_rules() {
        let mut request = ApprovalRequest {
            call: ToolCall {
                id: "1".into(),
                name: "edit".into(),
                input: json!({"path": "a", "edits": [{"oldText": "x", "newText": "y"}]}),
            },
            title: "a".into(),
            reason: "changes a".into(),
            suggestions: vec!["Edit".into()],
            agent: None,
        };
        let asked = approval(&request, cwd());
        assert_eq!(asked["toolCall"]["title"], "Edit a");
        assert_eq!(asked["toolCall"]["content"][0], text("This changes a."));
        assert_eq!(asked["toolCall"]["content"][1]["oldText"], "x");
        let ids: Vec<_> =
            asked["options"].as_array().unwrap().iter().map(|o| &o["optionId"]).collect();
        assert_eq!(ids, ["once", "session", "project", "decline"]);
        request.suggestions.clear();
        request.agent = Some("general".into());
        let asked = approval(&request, cwd());
        assert_eq!(asked["options"].as_array().unwrap().len(), 2);
        assert!(asked["toolCall"]["content"][0].to_string().contains("general"));
    }

    #[test]
    fn questions_become_forms() {
        let choice = |label: &str| Choice { label: label.into(), description: None };
        let mut question = Question {
            question: "Which one?".into(),
            options: vec![choice("a"), choice("b")],
            ..Default::default()
        };
        let shown = form(&question);
        let field = &shown["requestedSchema"]["properties"]["answer"];
        assert_eq!((&field["type"], &field["oneOf"][1]["const"]), (&json!("string"), &json!("b")));
        assert!(shown["requestedSchema"]["properties"]["answer_other"].is_object());
        question.closed = true;
        assert!(form(&question)["requestedSchema"]["properties"]["answer_other"].is_null());
        question.multiple = true;
        let field = &form(&question)["requestedSchema"]["properties"]["answer"];
        assert_eq!(
            (&field["type"], &field["items"]["anyOf"][0]["const"]),
            (&json!("array"), &json!("a"))
        );
        question.options.clear();
        assert_eq!(form(&question)["requestedSchema"]["required"], json!(["answer"]));

        let answer = |content: Value, multiple| form_answer(&content, multiple);
        assert_eq!(answer(json!({"answer": "a"}), false).as_deref(), Some("a"));
        assert_eq!(
            answer(json!({"answer": "a", "answer_other": "c"}), false).as_deref(),
            Some("c")
        );
        assert_eq!(
            answer(json!({"answer": ["a", "b"], "answer_other": "c"}), true).as_deref(),
            Some("a, b, c")
        );
        assert_eq!(answer(json!({"answer": "", "answer_other": " "}), false), None);
        assert_eq!(answer(json!({}), true), None);
    }

    #[test]
    fn capabilities_and_servers_are_read() {
        let client =
            json!({"session": {"notices": {}, "compaction": null}, "elicitation": {"form": {}}});
        assert_eq!(Client::new(&client), Client { notices: true, compaction: false, forms: true });
        assert_eq!(Client::new(&Value::Null), Client::default());

        let server = json!({"name": "x", "command": "c", "args": ["$A"], "env": [{"name": "K", "value": "${V}"}]});
        let (name, config) = serde_json::from_value::<McpServer>(server).unwrap().into_config();
        assert_eq!((name.as_str(), config.command.as_deref()), ("x", Some("c")));
        assert_eq!(config.env["K"], "${V}");
        assert!(config.literal);
    }
}
