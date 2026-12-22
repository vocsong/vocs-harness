//! A stand-in for the Claude API, to try the harness without a key:
//!
//! ```sh
//! cargo run --example mock_api            # prints the settings that vh needs
//! ```
//!
//! It does not think. It follows simple orders: `run <command>`, `read <file>`, `write <file>
//! <text>`, `ask <question>`, `plan <text>`, `agent <order>`, `mcp <server/tool> <JSON>`, `tool
//! <name> <JSON>`, `long` for a long answer, `refuse` for a refusal and `fail` for an error of the
//! API. Several orders can stand on separate lines. Everything else gets a short answer.

#[path = "../tests/support/mock_api.rs"]
#[allow(dead_code)]
mod mock_api;

use std::time::Duration;

use mock_api::{Call, MockApi, Reply, call, text};
use serde_json::{Value, json};

fn order(line: &str) -> Option<Value> {
    let (word, rest) = line.trim().split_once(' ')?;
    Some(match word {
        "run" => call("bash", json!({"command": rest})),
        "background" => call("bash", json!({"command": rest, "background": true})),
        "read" => call("read", json!({"path": rest})),
        "write" => {
            let (path, content) = rest.split_once(' ')?;
            call("write", json!({"path": path, "content": content.replace("\\n", "\n")}))
        }
        "ask" => {
            let options = json!([{"label": "Yes", "description": "Do it"}, {"label": "No"}]);
            call("ask_user", json!({"question": rest, "options": options}))
        }
        "plan" => call("exit_plan", json!({"plan": rest.replace("\\n", "\n")})),
        "agent" => call("agent", json!({"description": rest, "prompt": rest, "type": "general"})),
        "mcp" => {
            let (tool, input) = rest.split_once(' ').unwrap_or((rest, "{}"));
            let input: Value = serde_json::from_str(input).unwrap_or(json!({}));
            call("mcp", json!({"tool": tool, "arguments": input}))
        }
        "tool" => {
            let (tool, input) = rest.split_once(' ').unwrap_or((rest, "{}"));
            call(tool, serde_json::from_str(input).unwrap_or(json!({})))
        }
        _ => return None,
    })
}

const LONG: &str = "## A longer answer\n\nThis one has **several** parts, so that streaming can be seen:\n\n1. A list with `code`\n2. A second point\n   - and one inside it\n\n```rust\nfn main() {\n    // A comment\n    println!(\"Hello, {}!\", 42);\n}\n```\n\n| Name | Value |\n| --- | ---: |\n| one | 1 |\n| two | 22 |\n\n> A quote at the end.\n";

fn answer(request: &Call) -> Reply {
    let last = request.messages().iter().rfind(|message| message["role"] == "user");
    let finished_tools = last.is_some_and(|message| message["content"][0]["type"] == "tool_result");
    let input = request.last_input();
    if input.starts_with("Summarize this session") {
        return Reply::text("The user tried the mock API. Nothing is open.");
    }
    if finished_tools {
        let first = input.lines().next().unwrap_or("nothing");
        return Reply::text(&format!("Done. The result starts with: `{first}`"));
    }
    let calls: Vec<Value> = input.lines().filter_map(order).collect();
    if !calls.is_empty() {
        return Reply::new([text("I'll do that.")].into_iter().chain(calls));
    }
    match input.trim() {
        "long" => Reply::text(LONG),
        "refuse" => Reply::refusal(Vec::new()),
        "fail" => Reply::overloaded(),
        other => Reply::text(&format!("You said: {other}")),
    }
}

#[tokio::main]
async fn main() {
    let address = std::env::args().nth(1).unwrap_or_else(|| "127.0.0.1:47811".into());
    let api =
        MockApi::start_on(&address, |request| answer(request).slowly(Duration::from_millis(30)))
            .await;
    println!("Listening on {}. Put this into ~/.vocs-harness/settings.json:", api.url);
    println!("{}", serde_json::to_string_pretty(&api.settings()).unwrap());
    let mut shown = 0;
    loop {
        tokio::time::sleep(Duration::from_millis(500)).await;
        for problem in api.problems().iter().skip(shown) {
            println!("Problem: {problem}");
            shown += 1;
        }
    }
}
