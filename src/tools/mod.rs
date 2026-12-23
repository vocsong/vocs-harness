//! The tools that the model can call.

pub mod bash;
pub mod edit;
pub mod files;
pub mod foreign;
pub mod jobs;
pub mod output;
pub mod schema;
pub mod search;
pub mod web;

use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    sync::Arc,
};

use async_trait::async_trait;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

use crate::{
    checkpoints::Files,
    paths,
    permissions::{Access, rules::canonical_tool},
    proc::Shell,
    read,
    types::{ResultContent, ToolSpec},
    util::{ellipsize, first_line},
};

#[async_trait]
pub trait Tool: Send + Sync {
    fn spec(&self) -> ToolSpec;

    /// Repairs input from models that are used to another harness. Runs before the schema check.
    fn prepare(&self, input: Value) -> Value {
        input
    }

    /// What the call touches, for the permission check.
    fn access(&self, input: &Value, cwd: &Path) -> Result<Access, String>;

    /// The name that permission rules know the call by.
    fn permission_name(&self, _input: &Value) -> String {
        self.spec().name
    }

    /// The call in a few words, for people: a path, a command, a pattern.
    fn title(&self, input: &Value, cwd: &Path) -> String;

    /// Whether the call has to run alone, for example because it asks the user something.
    fn runs_alone(&self) -> bool {
        false
    }

    async fn run(&self, input: Value, cx: &ToolContext) -> ToolOutput;
}

/// Says whether a search has to leave out a file. The second path is where the search starts.
pub type Hides = dyn Fn(&Path, &Path) -> bool + Send + Sync;

/// What a tool can use while it runs.
#[derive(Clone)]
pub struct ToolContext {
    pub call_id: String,
    pub cwd: PathBuf,
    pub shell: Arc<Shell>,
    pub env: Arc<BTreeMap<String, String>>,
    /// Where output goes that is too long for the model.
    pub logs: PathBuf,
    /// Whether the model can see images.
    pub images: bool,
    pub files: Arc<Files>,
    /// Knows the files that the user's rules hide.
    pub hidden: Arc<Hides>,
    pub jobs: Arc<jobs::Jobs>,
    /// Cancelled when the user stops the run. A tool that can report partial results should.
    pub cancel: CancellationToken,
    /// Shows output to the user while the tool still runs. The model does not get it.
    pub progress: Arc<dyn Fn(String) + Send + Sync>,
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct ToolOutput {
    pub content: Vec<ResultContent>,
    pub is_error: bool,
    /// For front ends only.
    pub details: Option<Value>,
    /// The run ends after this call, so that the user can say something.
    pub ends_run: bool,
}

impl ToolOutput {
    pub fn text(text: impl Into<String>) -> Self {
        Self { content: vec![ResultContent::text(text)], ..Self::default() }
    }

    pub fn error(text: impl Into<String>) -> Self {
        Self { is_error: true, ..Self::text(text) }
    }

    pub fn with_details(mut self, details: Value) -> Self {
        self.details = Some(details);
        self
    }

    /// Notes what the model has seen of a file; see [`Files::last_seen`](crate::checkpoints::Files).
    pub fn with_seen(mut self, seen: Option<Value>) -> Self {
        if let Some(seen) = seen {
            self.details.get_or_insert_with(|| json!({}))["seen"] = seen;
        }
        self
    }

    /// Says in a few words what came out, for people who do not look at all of it.
    pub fn with_summary(self, summary: impl Into<String>) -> Self {
        self.with_details(json!({"summary": summary.into()}))
    }
}

/// Reads a tool's arguments after the schema check.
pub fn parse<T: DeserializeOwned>(input: Value) -> Result<T, String> {
    serde_json::from_value(input).map_err(|error| error.to_string())
}

/// What to call a tool in front of the title of a call: "Read src/main.rs". The titles of some
/// tools say enough on their own.
pub fn label(name: &str) -> &str {
    match name {
        "read" => "Read",
        "write" => "Write",
        "edit" => "Edit",
        "grep" => "Search for",
        "glob" => "Find",
        "web_fetch" => "Fetch",
        "jobs" => "Background jobs:",
        "agent" => "Agent:",
        "ask_user" => "Question:",
        "exit_plan" => "Plan:",
        "mcp" => "",
        "bash" | "shell" => "",
        other => other,
    }
}

/// What a call would change in its file, in the shape of the details of its result. An error says
/// why the call would fail. `None` if the tool does not change files.
pub fn preview(name: &str, input: &Value, cwd: &Path) -> Option<Result<Value, String>> {
    if !matches!(name, "write" | "edit") {
        return None;
    }
    let path = paths::resolve(cwd, text_arg(input, "path"));
    if paths::is_foreign(&path, cwd) {
        // Nobody has agreed to contact another computer yet.
        return None;
    }
    let old = read::bytes(&path).ok();
    let before = String::from_utf8_lossy(old.as_deref().unwrap_or_default());
    let after = if name == "write" {
        Ok(text_arg(input, "content").to_owned())
    } else {
        parse(input["edits"].clone())
            .and_then(|edits: Vec<edit::Edit>| edit::apply(&before, &edits))
            .map(|edited| edited.text)
    };
    Some(after.map(|after| {
        let mut details = files::diff(&before, &after);
        details["path"] = path.to_string_lossy().into();
        details["created"] = old.is_none().into();
        details
    }))
}

/// The arguments of a tool that nothing is known about, as the title of a call.
pub fn in_brief(input: &Value) -> String {
    let show = |value: &Value| match value {
        Value::String(text) => first_line(text, 120),
        other => ellipsize(&other.to_string(), 120),
    };
    let arguments: Vec<(&String, &Value)> = input.as_object().into_iter().flatten().collect();
    if let [(_, value)] = arguments[..] {
        return show(value);
    }
    let pairs = arguments.iter().map(|(name, value)| format!("{name}: {}", show(value)));
    ellipsize(&pairs.collect::<Vec<_>>().join(", "), 200)
}

/// A string argument, for titles.
pub fn text_arg<'a>(input: &'a Value, name: &str) -> &'a str {
    input.get(name).and_then(Value::as_str).unwrap_or("")
}

/// The tools of a session, in the order in which the model sees them.
#[derive(Clone, Default)]
pub struct ToolBox {
    tools: Vec<Arc<dyn Tool>>,
}

impl ToolBox {
    /// The tools that need nothing but a [`ToolContext`].
    pub fn builtin(shell: &Shell) -> Self {
        let tools: Vec<Arc<dyn Tool>> = vec![
            Arc::new(files::Read),
            Arc::new(files::Write),
            Arc::new(edit::EditTool),
            Arc::new(bash::Bash::new(shell)),
            Arc::new(search::Grep),
            Arc::new(search::Glob),
            Arc::new(web::WebFetch),
            Arc::new(jobs::JobsTool),
        ];
        Self { tools }
    }

    /// Adds a tool, or replaces the one with the same name.
    pub fn add(&mut self, tool: Arc<dyn Tool>) {
        let name = tool.spec().name;
        match self.tools.iter_mut().find(|old| old.spec().name == name) {
            Some(old) => *old = tool,
            None => self.tools.push(tool),
        }
    }

    pub fn retain(&mut self, mut keep: impl FnMut(&str) -> bool) {
        self.tools.retain(|tool| keep(&tool.spec().name));
    }

    /// Finds a tool. Accepts Claude Code's names as well, such as `Bash`.
    pub fn get(&self, name: &str) -> Option<&Arc<dyn Tool>> {
        let find = |name: &str| self.tools.iter().find(|tool| tool.spec().name == name);
        find(name).or_else(|| find(&canonical_tool(name)))
    }

    pub fn specs(&self) -> Vec<ToolSpec> {
        self.tools.iter().map(|tool| tool.spec()).collect()
    }

    pub fn names(&self) -> Vec<String> {
        self.tools.iter().map(|tool| tool.spec().name).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::{testing::fixture, *};

    #[tokio::test]
    async fn a_preview_shows_what_the_call_will_do() {
        let f = fixture();
        f.write("a.txt", "one\ntwo\n");
        let calls: [(&dyn Tool, Value); 3] = [
            (
                &edit::EditTool,
                json!({"path": "a.txt", "edits": [{"oldText": "two", "newText": "2"}]}),
            ),
            (&files::Write, json!({"path": "a.txt", "content": "three\n"})),
            (&files::Write, json!({"path": "new.txt", "content": "four\n"})),
        ];
        for (tool, input) in calls {
            let shown = preview(&tool.spec().name, &input, &f.cx.cwd).unwrap().unwrap();
            let mut done = f.run(tool, input).await.details.unwrap();
            if done["created"].is_null() {
                done["created"] = false.into();
            }
            // What the model has seen by then.
            assert_eq!(done["seen"]["sha256"].as_str().map(str::len), Some(64));
            done.as_object_mut().unwrap().shift_remove("seen");
            assert_eq!(shown, done);
        }
        let wrong = json!({"path": "a.txt", "edits": [{"oldText": "nine", "newText": "9"}]});
        assert!(preview("edit", &wrong, &f.cx.cwd).unwrap().is_err());
        assert_eq!(preview("read", &wrong, &f.cx.cwd), None);
        if cfg!(windows) {
            let far = json!({"path": "//server/share/x", "content": "x"});
            assert_eq!(preview("write", &far, &f.cx.cwd), None);
        }
    }

    #[tokio::test]
    async fn people_get_a_summary() {
        let f = fixture();
        f.write("a.txt", "one\ntwo\n");
        f.write("b.txt", "one\n");
        let calls: [(&dyn Tool, Value, &str); 7] = [
            (&files::Read, json!({"path": "a.txt"}), "2 lines"),
            (&files::Read, json!({"path": "a.txt", "offset": 2}), "1 of 2 lines"),
            (&files::Read, json!({"path": "."}), "2 entries"),
            (&search::Grep, json!({"pattern": "one"}), "2 matches in 2 files"),
            (&search::Grep, json!({"pattern": "one", "filesOnly": true}), "2 files"),
            (&search::Grep, json!({"pattern": "six"}), "no matches"),
            (&search::Glob, json!({"pattern": "a*"}), "1 file"),
        ];
        for (tool, input, summary) in calls {
            let output = f.run(tool, input.clone()).await;
            assert_eq!(output.details.unwrap()["summary"], summary, "{input}");
        }
    }
}

#[cfg(test)]
pub(crate) mod testing {
    use super::*;

    pub struct Fixture {
        _dir: tempfile::TempDir,
        pub cx: ToolContext,
    }

    /// A context in an empty folder.
    pub fn fixture() -> Fixture {
        let dir = tempfile::tempdir().unwrap();
        let cwd = crate::paths::real_path(dir.path()).join("work");
        std::fs::create_dir(&cwd).unwrap();
        let logs = dir.path().join("logs");
        let cx = ToolContext {
            call_id: "call".into(),
            cwd,
            shell: Arc::new(Shell::find(None)),
            env: Arc::default(),
            logs: logs.clone(),
            images: true,
            files: Arc::new(Files::new(Some(dir.path().join("checkpoints")))),
            hidden: Arc::new(|_, _| false),
            jobs: Arc::new(jobs::Jobs::new(Box::new(|_| {}))),
            cancel: CancellationToken::new(),
            progress: Arc::new(|_| {}),
        };
        Fixture { _dir: dir, cx }
    }

    impl Fixture {
        pub fn write(&self, path: &str, content: impl AsRef<[u8]>) {
            let path = self.cx.cwd.join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, content).unwrap();
        }

        pub fn read(&self, path: &str) -> String {
            String::from_utf8(std::fs::read(self.cx.cwd.join(path)).unwrap()).unwrap()
        }

        /// Runs a tool the way the agent does: repaired and checked against its schema.
        pub async fn run(&self, tool: &dyn Tool, input: Value) -> ToolOutput {
            let schema = tool.spec().input_schema;
            let input = schema::coerce(&schema, tool.prepare(input));
            schema::check(&schema, &input).unwrap();
            tool.run(input, &self.cx).await
        }
    }

    impl ToolOutput {
        pub fn plain(&self) -> String {
            crate::types::join_text(&self.content)
        }
    }
}
