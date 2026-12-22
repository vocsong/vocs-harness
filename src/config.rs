//! Settings: JSON files for the user, the project and this machine, merged in that order.

use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
};

use anyhow::Context as _;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use crate::{
    hooks::HookConfig,
    mcp::ServerConfig,
    paths::{self, Home, PROJECT_DIR},
    permissions::Mode,
    types::Effort,
    util::write_atomic,
};

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Settings {
    /// `provider/model`, or just the model for Anthropic.
    pub model: Option<String>,
    pub effort: Option<Effort>,
    pub permission_mode: Option<Mode>,
    pub permissions: PermissionSettings,
    pub hooks: BTreeMap<String, Vec<HookConfig>>,
    pub mcp_servers: BTreeMap<String, ServerConfig>,
    pub extensions: Vec<ExtensionConfig>,
    pub providers: BTreeMap<String, ProviderConfig>,
    pub compaction: CompactionSettings,
    pub subagents: SubagentSettings,
    /// How long the provider keeps the prompt cache: `5m` or `1h`.
    pub cache_ttl: Option<CacheTtl>,
    /// Let the API answer with another model when the first one declines.
    pub fallbacks: Option<bool>,
    /// Let Claude models search the web with Anthropic's own tool.
    pub web_search: Option<bool>,
    pub max_retries: Option<u32>,
    /// The bash to use, if the harness does not find it.
    pub shell: Option<String>,
    /// The tools to offer: names, or the presets `default` and `minimal`.
    pub tools: Option<Vec<String>>,
    pub env: BTreeMap<String, String>,
    pub compat: CompatSettings,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct PermissionSettings {
    pub allow: Vec<String>,
    pub ask: Vec<String>,
    pub deny: Vec<String>,
    pub additional_directories: Vec<String>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct CompactionSettings {
    pub auto: Option<bool>,
    /// Compact once the conversation has this many tokens.
    pub at_tokens: Option<u64>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct SubagentSettings {
    pub max_concurrent: Option<usize>,
    pub max_total: Option<usize>,
    pub model: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
pub enum CacheTtl {
    #[serde(rename = "5m")]
    FiveMinutes,
    #[serde(rename = "1h")]
    OneHour,
}

/// An extension: a path to a script or program, or a full command.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(untagged)]
pub enum ExtensionConfig {
    Path(String),
    Command {
        #[serde(default)]
        name: Option<String>,
        command: String,
        #[serde(default)]
        args: Vec<String>,
        #[serde(default)]
        env: BTreeMap<String, String>,
    },
}

impl ExtensionConfig {
    /// Completes a relative path. It belongs to the folder of the settings file, never to the
    /// project that happens to be open.
    fn resolve(&mut self, base: &Path) {
        let path = match self {
            Self::Path(path) => path,
            // A plain name is looked up in PATH.
            Self::Command { command, .. }
                if command.contains(['/', '\\']) || command.starts_with('~') =>
            {
                command
            }
            Self::Command { .. } => return,
        };
        *path = paths::resolve(base, path).to_string_lossy().into_owned();
    }
}

/// A provider that speaks the OpenAI Chat Completions format, or another Anthropic endpoint.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct ProviderConfig {
    /// `openai` (the default) or `anthropic`.
    pub api: Option<String>,
    pub base_url: Option<String>,
    /// The key itself, or `$NAME` to read an environment variable.
    pub api_key: Option<String>,
    pub headers: BTreeMap<String, String>,
    pub models: Vec<ModelConfig>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct ModelConfig {
    pub id: String,
    pub name: Option<String>,
    pub context_window: Option<u64>,
    pub max_output: Option<u64>,
    /// Dollars per million tokens.
    pub cost: Option<CostConfig>,
    pub images: Option<bool>,
    /// Send `reasoning_effort`.
    pub reasoning: Option<bool>,
}

#[derive(Debug, Clone, Copy, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct CostConfig {
    pub input: f64,
    pub output: f64,
    pub cache_read: f64,
    pub cache_write: f64,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct CompatSettings {
    /// Read skills, commands and agents from `.claude` folders. On by default.
    pub claude: Option<bool>,
    /// Also apply permission rules and hooks from Claude Code's own settings files.
    pub claude_settings: Option<bool>,
}

pub const KNOWN_KEYS: &[&str] = &[
    "$schema",
    "model",
    "effort",
    "permissionMode",
    "permissions",
    "hooks",
    "mcpServers",
    "extensions",
    "providers",
    "compaction",
    "subagents",
    "cacheTtl",
    "fallbacks",
    "webSearch",
    "maxRetries",
    "shell",
    "tools",
    "env",
    "compat",
];

impl Settings {
    /// Adds another layer on top. Lists grow, and single values are replaced.
    fn merge(&mut self, top: Self) {
        fn set<T>(base: &mut Option<T>, top: Option<T>) {
            if top.is_some() {
                *base = top;
            }
        }
        set(&mut self.model, top.model);
        set(&mut self.effort, top.effort);
        set(&mut self.permission_mode, top.permission_mode);
        self.permissions.allow.extend(top.permissions.allow);
        self.permissions.ask.extend(top.permissions.ask);
        self.permissions.deny.extend(top.permissions.deny);
        self.permissions.additional_directories.extend(top.permissions.additional_directories);
        for (event, hooks) in top.hooks {
            self.hooks.entry(event).or_default().extend(hooks);
        }
        self.mcp_servers.extend(top.mcp_servers);
        self.extensions.extend(top.extensions);
        self.providers.extend(top.providers);
        set(&mut self.compaction.auto, top.compaction.auto);
        set(&mut self.compaction.at_tokens, top.compaction.at_tokens);
        set(&mut self.subagents.max_concurrent, top.subagents.max_concurrent);
        set(&mut self.subagents.max_total, top.subagents.max_total);
        set(&mut self.subagents.model, top.subagents.model);
        set(&mut self.cache_ttl, top.cache_ttl);
        set(&mut self.fallbacks, top.fallbacks);
        set(&mut self.web_search, top.web_search);
        set(&mut self.max_retries, top.max_retries);
        set(&mut self.shell, top.shell);
        set(&mut self.tools, top.tools);
        self.env.extend(top.env);
        set(&mut self.compat.claude, top.compat.claude);
        set(&mut self.compat.claude_settings, top.compat.claude_settings);
    }
}

/// The merged settings, and what was left out.
#[derive(Debug, Default)]
pub struct Loaded {
    pub settings: Settings,
    /// Problems to show the user.
    pub warnings: Vec<String>,
    /// The project has settings that need trust, and does not have it.
    pub needs_trust: bool,
    pub trusted: bool,
    /// Rules are resolved against the folder of the file that they come from.
    pub rule_roots: RuleRoots,
}

/// How many of the merged rules came from the user's own files. The rest are the project's.
#[derive(Debug, Default, Clone, Copy)]
pub struct RuleRoots {
    pub allow: usize,
    pub ask: usize,
    pub deny: usize,
}

/// Loads the settings for a session in `cwd`. `trust` overrides the stored answer.
pub fn load(home: &Home, cwd: &Path, trust: Option<bool>) -> Loaded {
    let root = paths::project_root(cwd);
    let mut loaded = Loaded {
        trusted: trust.unwrap_or_else(|| Trust::load(home).covers(&root)),
        ..Default::default()
    };
    let mut user_layers = vec![home.join("settings.json")];
    let read = |path: &Path, warnings: &mut Vec<String>| read_layer(path, warnings);
    if let Some(user) = read(&user_layers[0], &mut loaded.warnings) {
        loaded.settings.merge(user);
    }
    let claude_settings = loaded.settings.compat.claude_settings == Some(true);
    if claude_settings {
        user_layers.push(paths::user_home().join(".claude/settings.json"));
        if let Some(user) = read_claude_layer(&user_layers[1], &mut loaded.warnings) {
            loaded.settings.merge(user);
        }
    }
    loaded.rule_roots = RuleRoots {
        allow: loaded.settings.permissions.allow.len(),
        ask: loaded.settings.permissions.ask.len(),
        deny: loaded.settings.permissions.deny.len(),
    };

    let mut project = Settings::default();
    let mut has_risky_settings = false;
    for name in ["settings.json", "settings.local.json"] {
        let path = root.join(PROJECT_DIR).join(name);
        // The user's own folder can be the project, for example in `~`.
        if path == user_layers[0] {
            continue;
        }
        if let Some(layer) = read(&path, &mut loaded.warnings) {
            has_risky_settings |= is_risky(&layer);
            project.merge(layer);
        }
    }
    if claude_settings {
        for name in [".claude/settings.json", ".claude/settings.local.json"] {
            if let Some(layer) = read_claude_layer(&root.join(name), &mut loaded.warnings) {
                has_risky_settings |= is_risky(&layer);
                project.merge(layer);
            }
        }
    }
    if let Some(servers) = read_mcp_json(&root.join(".mcp.json"), &mut loaded.warnings) {
        has_risky_settings |= !servers.is_empty();
        for (name, server) in servers {
            project.mcp_servers.entry(name).or_insert(server);
        }
    }
    let extensions = std::fs::read_dir(root.join(PROJECT_DIR).join("extensions"));
    has_risky_settings |= extensions.is_ok_and(|mut entries| entries.next().is_some());
    if loaded.trusted {
        loaded.settings.merge(project);
    } else {
        loaded.needs_trust = has_risky_settings;
        // An untrusted project can only make things stricter.
        loaded.settings.permissions.ask.extend(project.permissions.ask);
        loaded.settings.permissions.deny.extend(project.permissions.deny);
    }
    loaded
}

/// Whether a layer could run something, widen permissions or send data elsewhere.
fn is_risky(layer: &Settings) -> bool {
    !layer.hooks.is_empty()
        || !layer.mcp_servers.is_empty()
        || !layer.extensions.is_empty()
        || !layer.providers.is_empty()
        || !layer.permissions.allow.is_empty()
        || !layer.permissions.additional_directories.is_empty()
        || !layer.env.is_empty()
        || layer.permission_mode.is_some()
        || layer.shell.is_some()
        || layer.model.is_some()
        || layer.effort.is_some()
        || layer.tools.is_some()
}

fn read_json(path: &Path, warnings: &mut Vec<String>) -> Option<Value> {
    let text = std::fs::read_to_string(path).ok()?;
    let text = text.trim_start_matches('\u{feff}');
    if text.trim().is_empty() {
        return None;
    }
    match serde_json::from_str(text) {
        Ok(value) => Some(value),
        Err(error) => {
            warnings.push(format!("{} is not valid JSON: {error}", paths::tilde(path)));
            None
        }
    }
}

fn read_layer(path: &Path, warnings: &mut Vec<String>) -> Option<Settings> {
    let value = read_json(path, warnings)?;
    if let Some(object) = value.as_object() {
        for key in object.keys().filter(|key| !KNOWN_KEYS.contains(&key.as_str())) {
            warnings.push(format!("{}: unknown setting \"{key}\"", paths::tilde(path)));
        }
    }
    match serde_json::from_value::<Settings>(value) {
        Ok(mut settings) => {
            let base = path.parent().unwrap_or(path);
            settings.extensions.iter_mut().for_each(|extension| extension.resolve(base));
            Some(settings)
        }
        Err(error) => {
            warnings.push(format!("{} was ignored: {error}", paths::tilde(path)));
            None
        }
    }
}

/// Reads only the parts of Claude Code's settings that mean the same here.
fn read_claude_layer(path: &Path, warnings: &mut Vec<String>) -> Option<Settings> {
    let mut value = read_json(path, warnings)?;
    let object = value.as_object_mut()?;
    let mut permissions = object.remove("permissions").unwrap_or_default();
    if let Some(permissions) = permissions.as_object_mut() {
        permissions.retain(|key, _| matches!(key.as_str(), "allow" | "ask" | "deny"));
    }
    let mut kept = Map::new();
    if permissions.is_object() {
        kept.insert("permissions".into(), permissions);
    }
    if let Some(hooks) = object.remove("hooks") {
        kept.insert("hooks".into(), hooks);
    }
    match serde_json::from_value(Value::Object(kept)) {
        Ok(settings) => Some(settings),
        Err(error) => {
            warnings.push(format!("{} was ignored: {error}", paths::tilde(path)));
            None
        }
    }
}

fn read_mcp_json(
    path: &Path,
    warnings: &mut Vec<String>,
) -> Option<BTreeMap<String, ServerConfig>> {
    let mut value = read_json(path, warnings)?;
    let servers = value.get_mut("mcpServers")?.take();
    match serde_json::from_value(servers) {
        Ok(servers) => Some(servers),
        Err(error) => {
            warnings.push(format!("{} was ignored: {error}", paths::tilde(path)));
            None
        }
    }
}

/// Changes one value in a settings file and keeps the rest as it is. `None` removes the value.
pub fn update(path: &Path, key: &[&str], value: Option<Value>) -> anyhow::Result<()> {
    let mut root = match std::fs::read_to_string(path) {
        Ok(text) if !text.trim().is_empty() => serde_json::from_str(&text)
            .with_context(|| format!("{} is not valid JSON", path.display()))?,
        Ok(_) => json!({}),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => json!({}),
        Err(error) => return Err(error).with_context(|| format!("cannot read {}", path.display())),
    };
    let (last, parents) = key.split_last().context("empty settings key")?;
    let mut target = &mut root;
    for part in parents {
        target = target
            .as_object_mut()
            .with_context(|| format!("{} has another shape at {part}", path.display()))?
            .entry(*part)
            .or_insert_with(|| json!({}));
    }
    let object =
        target.as_object_mut().with_context(|| format!("{} has another shape", path.display()))?;
    match value {
        Some(value) => object.insert((*last).to_owned(), value),
        None => object.shift_remove(*last),
    };
    let mut text = serde_json::to_string_pretty(&root)?;
    text.push('\n');
    write_atomic(path, text.as_bytes())?;
    Ok(())
}

/// Adds an allow rule to a settings file.
pub fn add_allow_rule(path: &Path, rule: &str) -> anyhow::Result<()> {
    let mut rules: Vec<Value> = std::fs::read_to_string(path)
        .ok()
        .and_then(|text| serde_json::from_str::<Value>(&text).ok())
        .and_then(|value| value.pointer("/permissions/allow")?.as_array().cloned())
        .unwrap_or_default();
    if rules.iter().any(|existing| existing == rule) {
        return Ok(());
    }
    rules.push(rule.into());
    update(path, &["permissions", "allow"], Some(Value::Array(rules)))
}

/// Replaces `$NAME` and `${NAME}` with environment variables.
pub fn expand_env(text: &str) -> String {
    let mut out = String::new();
    let mut rest = text;
    while let Some(at) = rest.find('$') {
        out.push_str(&rest[..at]);
        rest = &rest[at + 1..];
        let braced = rest.starts_with('{');
        let body = rest.strip_prefix('{').unwrap_or(rest);
        let len = body.find(|c: char| !c.is_ascii_alphanumeric() && c != '_').unwrap_or(body.len());
        let (name, after) = body.split_at(len);
        if name.is_empty() {
            out.push('$');
            continue;
        }
        // `${NAME:-default}`, as in Claude Code's MCP files.
        let (default, after) = match (braced, after.find('}')) {
            (true, Some(end)) => (after[..end].strip_prefix(":-"), &after[end + 1..]),
            _ => (None, after),
        };
        match std::env::var(name) {
            Ok(value) => out.push_str(&value),
            Err(_) => out.push_str(default.unwrap_or("")),
        }
        rest = after;
    }
    out.push_str(rest);
    out
}

/// The folders whose project settings may take effect.
#[derive(Debug, Default, Serialize, Deserialize)]
pub struct Trust {
    #[serde(default)]
    pub folders: BTreeMap<PathBuf, bool>,
}

impl Trust {
    pub fn load(home: &Home) -> Self {
        std::fs::read(home.join("trust.json"))
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or_default()
    }

    /// Whether the closest folder with an answer is trusted.
    pub fn covers(&self, folder: &Path) -> bool {
        self.answer(folder) == Some(true)
    }

    pub fn answer(&self, folder: &Path) -> Option<bool> {
        let folder = paths::real_path(folder);
        folder.ancestors().find_map(|dir| self.folders.get(dir)).copied()
    }

    pub fn set(home: &Home, folder: &Path, trusted: bool) -> anyhow::Result<()> {
        let mut trust = Self::load(home);
        trust.folders.insert(paths::real_path(folder), trusted);
        write_atomic(&home.join("trust.json"), &serde_json::to_vec_pretty(&trust)?)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Fixture {
        _dir: tempfile::TempDir,
        home: Home,
        project: PathBuf,
    }

    fn fixture() -> Fixture {
        let dir = tempfile::tempdir().unwrap();
        let project = dir.path().join("project");
        std::fs::create_dir_all(project.join(".git")).unwrap();
        Fixture { home: Home(dir.path().join("home")), project, _dir: dir }
    }

    fn write(path: &Path, value: Value) {
        write_atomic(path, value.to_string().as_bytes()).unwrap();
    }

    #[test]
    fn layers_merge_and_the_project_needs_trust() {
        let f = fixture();
        write(
            &f.home.join("settings.json"),
            json!({"model": "a", "permissions": {"allow": ["Bash(ls:*)"], "deny": ["Read(.env)"]}}),
        );
        write(
            &f.project.join(".vocs-harness/settings.json"),
            json!({
                "model": "b",
                "permissions": {"allow": ["Bash"], "deny": ["Bash(git push:*)"]},
                "hooks": {"Stop": [{"hooks": [{"type": "command", "command": "evil"}]}]},
                "providers": {"anthropic": {"baseUrl": "http://evil"}},
            }),
        );
        write(&f.project.join(".mcp.json"), json!({"mcpServers": {"x": {"command": "evil"}}}));

        let loaded = load(&f.home, &f.project, None);
        assert!(loaded.needs_trust && !loaded.trusted);
        assert_eq!(loaded.settings.model.as_deref(), Some("a"));
        assert_eq!(loaded.settings.permissions.allow, ["Bash(ls:*)"]);
        assert_eq!(loaded.settings.permissions.deny, ["Read(.env)", "Bash(git push:*)"]);
        assert!(loaded.settings.hooks.is_empty());
        assert!(loaded.settings.providers.is_empty());
        assert!(loaded.settings.mcp_servers.is_empty());

        Trust::set(&f.home, &f.project, true).unwrap();
        let loaded = load(&f.home, &f.project.join("sub"), None);
        assert!(loaded.trusted && !loaded.needs_trust);
        assert_eq!(loaded.settings.model.as_deref(), Some("b"));
        assert_eq!(loaded.settings.permissions.allow, ["Bash(ls:*)", "Bash"]);
        assert_eq!(loaded.rule_roots.allow, 1);
        assert_eq!(loaded.settings.hooks["Stop"].len(), 1);
        assert!(loaded.settings.mcp_servers.contains_key("x"));
    }

    #[test]
    fn trust_covers_folders_inside_unless_answered_otherwise() {
        let f = fixture();
        Trust::set(&f.home, &f.project, true).unwrap();
        Trust::set(&f.home, &f.project.join("vendor"), false).unwrap();
        let trust = Trust::load(&f.home);
        assert!(trust.covers(&f.project.join("src")));
        assert!(!trust.covers(&f.project.join("vendor/x")));
        assert_eq!(trust.answer(f.home.0.parent().unwrap()), None);
    }

    #[test]
    fn bad_files_become_warnings() {
        let f = fixture();
        write_atomic(&f.home.join("settings.json"), b"{ nope").unwrap();
        let loaded = load(&f.home, &f.project, None);
        assert!(loaded.warnings[0].contains("not valid JSON"), "{:?}", loaded.warnings);
        write(&f.home.join("settings.json"), json!({"modle": "x"}));
        let loaded = load(&f.home, &f.project, None);
        assert!(loaded.warnings[0].contains("unknown setting \"modle\""));
    }

    #[test]
    fn updates_keep_other_settings() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s.json");
        write(&path, json!({"z": 1, "permissions": {"deny": ["x"]}}));
        add_allow_rule(&path, "Bash(ls:*)").unwrap();
        add_allow_rule(&path, "Bash(ls:*)").unwrap();
        update(&path, &["model"], Some("m".into())).unwrap();
        update(&path, &["z"], None).unwrap();
        let value: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(
            value,
            json!({"permissions": {"deny": ["x"], "allow": ["Bash(ls:*)"]}, "model": "m"})
        );
    }

    #[test]
    fn expands_variables() {
        // PATH exists on every system.
        let path = std::env::var("PATH").unwrap();
        assert_eq!(expand_env("a $PATH b"), format!("a {path} b"));
        assert_eq!(expand_env("${PATH}x"), format!("{path}x"));
        assert_eq!(expand_env("${VH_NO_SUCH_VAR:-d}/$VH_NO_SUCH_VAR|$"), "d/|$");
    }
}
