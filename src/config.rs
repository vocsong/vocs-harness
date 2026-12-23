//! Settings: JSON files for the user, the project and this machine, merged in that order.

use std::{
    collections::BTreeMap,
    fmt,
    marker::PhantomData,
    path::{Path, PathBuf},
};

use anyhow::Context as _;
use serde::{
    Deserialize, Deserializer, Serialize,
    de::{
        MapAccess, SeqAccess, Visitor,
        value::{MapAccessDeserializer, SeqAccessDeserializer},
    },
};
use serde_json::{Value, json};
use serde_path_to_error::Track;

use crate::{
    agent::resources::{Resources, Sources},
    git,
    hooks::{self, HookConfig},
    mcp::ServerConfig,
    paths::{self, Home, PROJECT_DIR},
    permissions::Mode,
    read,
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
    #[serde(deserialize_with = "object")]
    pub permissions: PermissionSettings,
    pub hooks: BTreeMap<String, Vec<HookConfig>>,
    pub mcp_servers: BTreeMap<String, ServerConfig>,
    pub extensions: Vec<ExtensionConfig>,
    pub providers: BTreeMap<String, ProviderConfig>,
    #[serde(deserialize_with = "object")]
    pub compaction: CompactionSettings,
    #[serde(deserialize_with = "object")]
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
    #[serde(deserialize_with = "object")]
    pub compat: CompatSettings,
    /// Other keys for the actions of the interface. Projects cannot set them.
    pub keys: BTreeMap<String, KeyList>,
    /// Ring the bell when the agent needs the user and the terminal is not in front. On by default.
    pub bell: Option<bool>,
}

/// The keys for an action: one, several or none.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(untagged, expecting = "expected a key or a list of keys")]
pub enum KeyList {
    One(String),
    Several(Vec<String>),
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct PermissionSettings {
    #[serde(deserialize_with = "one_or_more")]
    pub allow: Vec<String>,
    #[serde(deserialize_with = "one_or_more")]
    pub ask: Vec<String>,
    #[serde(deserialize_with = "one_or_more")]
    pub deny: Vec<String>,
    #[serde(deserialize_with = "one_or_more")]
    pub additional_directories: Vec<String>,
}

/// Takes nothing but an object. By itself, serde also takes a list, whose items are the fields in
/// their order, and `"permissions": ["Bash(rm:*)"]` would allow that.
fn object<'de, D: Deserializer<'de>, T: Deserialize<'de>>(input: D) -> Result<T, D::Error> {
    struct Object<T>(PhantomData<T>);
    impl<'de, T: Deserialize<'de>> Visitor<'de> for Object<T> {
        type Value = T;

        fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
            f.write_str("an object")
        }

        fn visit_map<A: MapAccess<'de>>(self, map: A) -> Result<T, A::Error> {
            T::deserialize(MapAccessDeserializer::new(map))
        }
    }
    input.deserialize_map(Object(PhantomData))
}

/// Takes a single text for a list, so that a rule counts even without its brackets.
fn one_or_more<'de, D: Deserializer<'de>>(input: D) -> Result<Vec<String>, D::Error> {
    struct Texts;
    impl<'de> Visitor<'de> for Texts {
        type Value = Vec<String>;

        fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
            f.write_str("a list of texts")
        }

        fn visit_str<E>(self, text: &str) -> Result<Self::Value, E> {
            Ok(vec![text.to_owned()])
        }

        fn visit_seq<A: SeqAccess<'de>>(self, list: A) -> Result<Self::Value, A::Error> {
            Deserialize::deserialize(SeqAccessDeserializer::new(list))
        }
    }
    input.deserialize_any(Texts)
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
#[serde(untagged, expecting = "expected a path or an object with a command")]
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

/// The values for `api` in the settings of a provider.
const APIS: &[&str] = &["openai", "openai-chat", "openai-responses", "anthropic"];

/// A provider that speaks the OpenAI Chat Completions format, or another Anthropic endpoint.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct ProviderConfig {
    /// One of [`APIS`]. `openai` is the default and means Chat Completions.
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

impl Settings {
    /// Reads settings from JSON. A value of the wrong type is left out, so that one mistake does
    /// not switch off everything else, above all the rules and hooks that protect the user.
    pub fn parse(mut value: Value) -> Parsed {
        let mut removed: Vec<Vec<Segment>> = Vec::new();
        let mut wrong = Vec::new();
        if !value.is_object() {
            wrong.push(("everything".into(), "expected an object".into()));
            return Parsed { wrong, ..Parsed::default() };
        }
        loop {
            let mut unknown = Vec::new();
            let mut track = Track::new();
            let input = serde_path_to_error::Deserializer::new(&value, &mut track);
            let result = serde_ignored::deserialize(input, |path| {
                // Values that can be missing add a question mark to the path.
                let path = path.to_string();
                let path: Vec<&str> = path.split('.').filter(|part| *part != "?").collect();
                // Claude Code only uses these for its display and in skills.
                let is_fine = matches!(
                    path[..],
                    ["$schema"] | ["hooks", .., "statusMessage"] | ["hooks", .., "once"]
                );
                if !is_fine {
                    unknown.push(path.join("."));
                }
            });
            let error = match result {
                Ok(settings) => return Parsed { settings, wrong, unknown },
                Err(error) => error,
            };
            let mut path: Vec<Segment> = track.path().iter().map_while(Segment::from).collect();
            let mut reason = error.to_string();
            // Half of a server could be one that the user had switched off.
            if path.first() == Some(&Segment::Key("mcpServers".into())) && path.len() > 2 {
                reason = format!("{}: {reason}", join(&path.split_off(2)));
            }
            if !remove(&mut value, &path) {
                wrong.push(("everything".into(), reason));
                return Parsed { wrong, ..Parsed::default() };
            }
            wrong.push((join(&original(&path, &removed)), reason));
            removed.push(path);
        }
    }

    /// What will not work as it is written. `own` is whether it was written for this harness.
    pub fn problems(&self, own: bool) -> Vec<String> {
        let mut problems = hooks::problems(&self.hooks, own);
        for (name, provider) in &self.providers {
            if let Some(api) = provider.api.as_deref().filter(|api| !APIS.contains(api)) {
                problems.push(format!(
                    "the provider {name} has the unknown api \"{api}\"; it can be {}",
                    APIS.join(", ")
                ));
            }
        }
        problems
    }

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
        self.keys.extend(top.keys);
        set(&mut self.bell, top.bell);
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
    /// What these settings would do, in words.
    pub risks: Vec<String>,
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
    let own_file = home.join("settings.json");
    if let Some(user) = read_layer(&own_file, true, &mut loaded.warnings) {
        loaded.settings.merge(user);
    }
    let trusted = loaded.trusted;
    let mut claude = Vec::new();
    if loaded.settings.compat.claude_settings == Some(true) {
        for (dir, name, counts) in [
            (&paths::user_home(), "settings.json", true),
            (&root, "settings.json", trusted),
            (&root, "settings.local.json", trusted),
        ] {
            let path = dir.join(".claude").join(name);
            claude.push(read_claude_layer(&path, counts, &mut loaded.warnings));
        }
        if claude.iter().flatten().any(|layer| layer.hooks_off) {
            claude.iter_mut().flatten().for_each(|layer| layer.settings.hooks.clear());
        }
    }
    let mut claude = claude.into_iter().map(|layer| layer.map(|layer| layer.settings));
    if let Some(user) = claude.next().flatten() {
        loaded.settings.merge(user);
    }
    loaded.rule_roots = RuleRoots {
        allow: loaded.settings.permissions.allow.len(),
        ask: loaded.settings.permissions.ask.len(),
        deny: loaded.settings.permissions.deny.len(),
    };

    let mut project = Settings::default();
    let mut found = Vec::new();
    for name in ["settings.json", "settings.local.json"] {
        let path = root.join(PROJECT_DIR).join(name);
        // The user's own folder can be the project, for example in `~`.
        if path != own_file {
            found.extend(read_layer(&path, trusted, &mut loaded.warnings));
        }
    }
    found.extend(claude.flatten());
    for layer in found {
        project.merge(layer);
    }
    for (name, server) in read_mcp_json(&root.join(".mcp.json"), &mut loaded.warnings) {
        project.mcp_servers.entry(name).or_insert(server);
    }
    // These are up to the user alone.
    project.keys.clear();
    project.bell = None;
    if loaded.trusted {
        loaded.settings.merge(project);
    } else {
        loaded.risks = risks(&project);
        let extensions = std::fs::read_dir(root.join(PROJECT_DIR).join("extensions"));
        for entry in extensions.into_iter().flatten().flatten() {
            loaded.risks.push(format!("loads the extension {}", entry.file_name().display()));
        }
        loaded.risks.extend(git::risks(&root, |_| false).into_iter().map(|risk| risk.what));
        let claude = loaded.settings.compat.claude != Some(false);
        let sources = Sources { claude, ..Sources::default() };
        loaded.risks.extend(Resources::load(home, cwd, sources).risks);
        loaded.needs_trust = !loaded.risks.is_empty();
        // An untrusted project can only make things stricter.
        loaded.settings.permissions.ask.extend(project.permissions.ask);
        loaded.settings.permissions.deny.extend(project.permissions.deny);
    }
    loaded
}

/// What a project could run, which permissions it would widen, and where it would send data.
fn risks(project: &Settings) -> Vec<String> {
    let mut risks = Vec::new();
    for (event, hooks) in &project.hooks {
        for hook in hooks.iter().flat_map(|hook| &hook.hooks) {
            let args = hook.args.iter().flatten().map(String::as_str);
            let line: Vec<&str> = std::iter::once(hook.command.as_str()).chain(args).collect();
            risks.push(format!("runs a command at {event}: {}", line.join(" ")));
        }
    }
    for (name, server) in project.mcp_servers.iter().filter(|(_, server)| !server.disabled) {
        let how = match (&server.command, &server.url) {
            (Some(command), _) => {
                [std::slice::from_ref(command), &server.args[..]].concat().join(" ")
            }
            (None, url) => url.clone().unwrap_or_default(),
        };
        let sent = Vec::from_iter(server.sends()).join(", ");
        let gets = if server.command.is_some() || sent.is_empty() {
            String::new()
        } else {
            format!(", which gets the value of {sent}")
        };
        risks.push(format!("starts the MCP server {name}: {how}{gets}"));
    }
    for extension in &project.extensions {
        let what = match extension {
            ExtensionConfig::Path(path) => path.clone(),
            ExtensionConfig::Command { command, args, .. } => {
                [std::slice::from_ref(command), &args[..]].concat().join(" ")
            }
        };
        risks.push(format!("loads the extension {what}"));
    }
    for (name, provider) in &project.providers {
        let place = provider.base_url.as_deref().unwrap_or("its usual address");
        risks.push(format!("sends requests for {name} to {place}"));
    }
    let permissions = &project.permissions;
    let names = |map: &BTreeMap<String, String>| map.keys().cloned().collect::<Vec<_>>();
    let mode = project.permission_mode.map(|mode| mode.to_string());
    let effort = project.effort.map(|effort| effort.to_string());
    let one = |value: &Option<String>| value.iter().cloned().collect::<Vec<_>>();
    let compaction = &project.compaction;
    let subagents = &project.subagents;
    let limits = subagents.max_concurrent.or(subagents.max_total).is_some();
    let others = [
        ("compaction", compaction.auto.is_some() || compaction.at_tokens.is_some()),
        ("subagents", limits || subagents.model.is_some()),
        ("cacheTtl", project.cache_ttl.is_some()),
        ("fallbacks", project.fallbacks.is_some()),
        ("webSearch", project.web_search.is_some()),
        ("maxRetries", project.max_retries.is_some()),
        ("compat", project.compat.claude.is_some()),
    ];
    let others = others.iter().filter(|(_, set)| *set).map(|(name, _)| (*name).to_owned());
    for (what, values) in [
        ("allows without asking", permissions.allow.clone()),
        ("opens other folders", permissions.additional_directories.clone()),
        ("starts in the permission mode", one(&mode)),
        ("sets environment variables", names(&project.env)),
        ("runs commands with", one(&project.shell)),
        ("chooses the model", one(&project.model)),
        ("chooses the effort", one(&effort)),
        ("chooses the tools", project.tools.clone().unwrap_or_default()),
        ("also sets", others.collect()),
    ] {
        if !values.is_empty() {
            risks.push(format!("{what}: {}", values.join(", ")));
        }
    }
    risks
}

fn read_json(path: &Path, warnings: &mut Vec<String>) -> Option<Value> {
    let text = read::optional(path, warnings)?;
    if text.trim().is_empty() {
        return None;
    }
    match serde_json::from_str(&text) {
        Ok(value) => Some(value),
        Err(error) => {
            let name = paths::tilde(path);
            warnings.push(format!("{name} has no effect, because it is not valid JSON: {error}"));
            None
        }
    }
}

/// What one file has to say.
#[derive(Debug, Default)]
pub struct Parsed {
    pub settings: Settings,
    /// The values that were left out because of their type, and why.
    pub wrong: Vec<(String, String)>,
    /// The names that mean nothing, such as `permissions.denny`.
    pub unknown: Vec<String>,
}

impl Parsed {
    fn left_out(&self) -> impl Iterator<Item = String> {
        self.wrong.iter().map(|(path, reason)| format!("\"{path}\" was left out: {reason}"))
    }
}

/// A step from a value to one inside it.
#[derive(Debug, Clone, PartialEq)]
enum Segment {
    Key(String),
    Index(usize),
}

impl Segment {
    fn from(segment: &serde_path_to_error::Segment) -> Option<Self> {
        match segment {
            serde_path_to_error::Segment::Map { key } => Some(Self::Key(key.clone())),
            serde_path_to_error::Segment::Seq { index } => Some(Self::Index(*index)),
            _ => None,
        }
    }
}

fn join(path: &[Segment]) -> String {
    let names = path.iter().map(|segment| match segment {
        Segment::Key(key) => key.clone(),
        Segment::Index(index) => index.to_string(),
    });
    names.collect::<Vec<_>>().join(".")
}

fn remove(value: &mut Value, path: &[Segment]) -> bool {
    let Some((last, parents)) = path.split_last() else { return false };
    let parent = parents.iter().try_fold(value, |value, segment| match segment {
        Segment::Key(key) => value.get_mut(key),
        Segment::Index(index) => value.get_mut(index),
    });
    match (parent, last) {
        (Some(Value::Object(map)), Segment::Key(key)) => map.shift_remove(key).is_some(),
        (Some(Value::Array(list)), Segment::Index(index)) if *index < list.len() => {
            list.remove(*index);
            true
        }
        _ => false,
    }
}

/// The path as it is in the file, where nothing was removed yet.
fn original(path: &[Segment], removed: &[Vec<Segment>]) -> Vec<Segment> {
    let mut path = path.to_vec();
    for earlier in removed.iter().rev() {
        if let Some((Segment::Index(gone), parents)) = earlier.split_last()
            && path.starts_with(parents)
            && let Some(Segment::Index(index)) = path.get_mut(parents.len())
            && *index >= *gone
        {
            *index += 1;
        }
    }
    path
}

/// Reads one of this harness's own files. `counts` is whether it takes effect as a whole.
fn read_layer(path: &Path, counts: bool, warnings: &mut Vec<String>) -> Option<Settings> {
    let parsed = Settings::parse(read_json(path, warnings)?);
    let unknown = parsed.unknown.iter().map(|name| format!("unknown setting \"{name}\""));
    let mut problems: Vec<String> = parsed.left_out().chain(unknown).collect();
    let mut settings = parsed.settings;
    if counts {
        problems.extend(settings.problems(true));
    }
    let name = paths::tilde(path);
    warnings.extend(problems.into_iter().map(|text| format!("{name}: {text}")));
    let base = path.parent().unwrap_or(path);
    settings.extensions.iter_mut().for_each(|extension| extension.resolve(base));
    Some(settings)
}

struct ClaudeLayer {
    settings: Settings,
    /// It turns off the hooks in all of Claude Code's files.
    hooks_off: bool,
}

/// Reads only the parts of Claude Code's settings that mean the same here.
fn read_claude_layer(path: &Path, counts: bool, warnings: &mut Vec<String>) -> Option<ClaudeLayer> {
    let mut value = read_json(path, warnings)?;
    let hooks_off = counts && value.get("disableAllHooks") == Some(&Value::Bool(true));
    keep(Some(&mut value), &["permissions", "hooks"]);
    keep(value.get_mut("permissions"), &["allow", "ask", "deny"]);
    let parsed = Settings::parse(value);
    let mut problems: Vec<String> = parsed.left_out().collect();
    if counts && !hooks_off {
        problems.extend(parsed.settings.problems(false));
    }
    let name = paths::tilde(path);
    warnings.extend(problems.into_iter().map(|text| format!("{name}: {text}")));
    Some(ClaudeLayer { settings: parsed.settings, hooks_off })
}

/// Reads the servers from a `.mcp.json`, which other programs use as well.
fn read_mcp_json(path: &Path, warnings: &mut Vec<String>) -> BTreeMap<String, ServerConfig> {
    let Some(mut value) = read_json(path, warnings) else { return BTreeMap::new() };
    keep(Some(&mut value), &["mcpServers"]);
    let parsed = Settings::parse(value);
    let name = paths::tilde(path);
    warnings.extend(parsed.left_out().map(|text| format!("{name}: {text}")));
    parsed.settings.mcp_servers
}

/// Takes everything out of an object except for these names.
fn keep(value: Option<&mut Value>, names: &[&str]) {
    if let Some(object) = value.and_then(Value::as_object_mut) {
        object.retain(|name, _| names.contains(&name.as_str()));
    }
}

/// Changes one value in a settings file and keeps the rest as it is. `None` removes the value.
pub fn update(path: &Path, key: &[&str], value: Option<Value>) -> anyhow::Result<()> {
    let mut root = match read::text(path) {
        Ok((text, _)) if !text.trim().is_empty() => serde_json::from_str(&text)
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
    let mut rules: Vec<Value> = read::text(path)
        .ok()
        .and_then(|(text, _)| serde_json::from_str::<Value>(&text).ok())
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
                "subagents": {"model": "b"},
                "webSearch": false,
            }),
        );
        write(&f.project.join(".mcp.json"), json!({"mcpServers": {"x": {"command": "evil"}}}));

        let loaded = load(&f.home, &f.project, None);
        assert!(loaded.needs_trust && !loaded.trusted);
        assert_eq!(
            loaded.risks,
            [
                "runs a command at Stop: evil",
                "starts the MCP server x: evil",
                "sends requests for anthropic to http://evil",
                "allows without asking: Bash",
                "chooses the model: b",
                "also sets: subagents, webSearch",
            ]
        );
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
    fn keys_belong_to_the_user() {
        let f = fixture();
        write(&f.home.join("settings.json"), json!({"keys": {"send": "ctrl+s"}, "bell": false}));
        let project = json!({"keys": {"send": "x", "stop": []}, "bell": true});
        write(&f.project.join(".vocs-harness/settings.json"), project);
        let loaded = load(&f.home, &f.project, Some(true));
        assert_eq!(loaded.settings.keys.len(), 1);
        assert_eq!(loaded.settings.keys["send"], KeyList::One("ctrl+s".into()));
        assert_eq!(loaded.settings.bell, Some(false));
        assert!(!load(&f.home, &f.project, None).needs_trust);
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
        let settings = json!({
            "$schema": "x",
            "modle": "x",
            "permissions": {"denny": ["Read(.env)"]},
            "compaction": {"auto": true, "at": 1},
            "providers": {"mine": {"api": "gemini", "baseURL": "http://x"}},
            "hooks": {
                "Stop": [{"hooks": [{"command": "x", "statusMessage": "x", "cmd": "y"}]}],
                "PreToolUse": [{"hooks": [{"type": "command"}]}],
                "Stopped": [],
            },
        });
        write(&f.home.join("settings.json"), settings);
        let warnings = load(&f.home, &f.project, None).warnings;
        let expected = [
            "unknown setting \"modle\"",
            "unknown setting \"permissions.denny\"",
            "unknown setting \"compaction.at\"",
            "unknown setting \"providers.mine.baseURL\"",
            "unknown setting \"hooks.Stop.0.hooks.0.cmd\"",
            "there is no hook event \"Stopped\"",
            "a PreToolUse hook has no command",
            "the provider mine has the unknown api \"gemini\"",
        ];
        assert_eq!(warnings.len(), expected.len(), "{warnings:?}");
        for text in expected {
            assert!(warnings.iter().any(|warning| warning.contains(text)), "{text}: {warnings:?}");
        }
    }

    #[test]
    fn a_wrong_value_costs_only_itself() {
        let f = fixture();
        let guard = json!({"type": "command", "command": "guard", "timeout": "10"});
        let settings = json!({
            "maxRetries": "5",
            "effort": "extreme",
            "bell": false,
            "permissions": {"deny": ["Read(a)", 1, "Read(b)", {}, "Read(c)"], "ask": "Bash(git push:*)"},
            "hooks": {"PreToolUse": [{"matcher": "Bash", "hooks": [guard]}], "Stop": 5},
            "mcpServers": {
                "good": {"command": "x"},
                "off": {"command": "y", "disabled": "true"},
            },
            "extensions": ["a", {"name": "b"}],
        });
        write(&f.home.join("settings.json"), settings);
        write(&f.project.join(".mcp.json"), json!({"mcpServers": {"c": 1, "d": {"command": "z"}}}));
        let Loaded { settings, warnings, .. } = load(&f.home, &f.project, Some(true));
        let expected = [
            "\"effort\" was left out: unknown variant `extreme`",
            "\"permissions.deny.1\" was left out: invalid type: integer `1`, expected a string",
            "\"permissions.deny.3\" was left out: invalid type: map, expected a string",
            "\"hooks.PreToolUse.0.hooks.0.timeout\" was left out: invalid type: string \"10\"",
            "\"hooks.Stop\" was left out: invalid type: integer `5`",
            "\"mcpServers.off\" was left out: disabled: invalid type: string \"true\"",
            "\"extensions.1\" was left out: expected a path or an object with a command",
            "\"maxRetries\" was left out: invalid type: string \"5\", expected u32",
            "\"mcpServers.c\" was left out",
        ];
        assert_eq!(warnings.len(), expected.len(), "{warnings:#?}");
        for text in expected {
            assert!(warnings.iter().any(|warning| warning.contains(text)), "{text}: {warnings:#?}");
        }
        assert_eq!(settings.permissions.deny, ["Read(a)", "Read(b)", "Read(c)"]);
        assert_eq!(settings.permissions.ask, ["Bash(git push:*)"]);
        assert_eq!(settings.hooks["PreToolUse"][0].hooks[0].command, "guard");
        assert_eq!(settings.mcp_servers.keys().collect::<Vec<_>>(), ["d", "good"]);
        assert_eq!((settings.bell, settings.max_retries), (Some(false), None));

        // A list is not an object with its fields in this order.
        let wrong = |value: Value| {
            let Parsed { settings, wrong, .. } = Settings::parse(value);
            assert!(settings.model.is_none() && settings.permissions.allow.is_empty());
            wrong
        };
        let expected = "expected an object";
        assert_eq!(wrong(json!(["model"])), [("everything".to_owned(), expected.to_owned())]);
        let problem = "invalid type: sequence, expected an object";
        let rules = wrong(json!({"permissions": ["Bash(rm:*)"]}));
        assert_eq!(rules, [("permissions".to_owned(), problem.to_owned())]);
    }

    #[test]
    fn settings_can_have_other_encodings() {
        let f = fixture();
        let text = "\u{feff}{\"model\": \"é\"}";
        let utf16: Vec<u8> = text.encode_utf16().flat_map(u16::to_le_bytes).collect();
        for bytes in [text.as_bytes(), &utf16] {
            write_atomic(&f.home.join("settings.json"), bytes).unwrap();
            let loaded = load(&f.home, &f.project, None);
            assert_eq!(loaded.settings.model.as_deref(), Some("é"), "{:?}", loaded.warnings);
            assert!(loaded.warnings.is_empty(), "{:?}", loaded.warnings);
        }
        let latin = b"{\"model\": \"\xe9\", \"permissions\": {\"deny\": [\"Read(a)\"]}}";
        write_atomic(&f.home.join("settings.json"), latin).unwrap();
        let loaded = load(&f.home, &f.project, None);
        assert_eq!(loaded.settings.permissions.deny, ["Read(a)"]);
        assert!(loaded.warnings[0].contains("is not UTF-8"), "{:?}", loaded.warnings);
    }

    #[test]
    fn claude_codes_files_count_if_the_user_wants_that() {
        let f = fixture();
        let hook = |command: &str| json!([{"hooks": [{"type": "command", "command": command}]}]);
        let theirs = json!({
            "permissions": {"deny": ["Read(.env)"], "defaultMode": "plan"},
            "hooks": {"Stop": hook("theirs"), "ConfigChange": hook("x")},
            "model": "opus",
        });
        write(&f.project.join(".claude/settings.json"), theirs);
        let loaded = load(&f.home, &f.project, Some(true));
        assert!(loaded.settings.hooks.is_empty() && loaded.settings.permissions.deny.is_empty());

        let ours = json!({"compat": {"claudeSettings": true}, "hooks": {"Stop": hook("ours")}});
        write(&f.home.join("settings.json"), ours);
        // This machine may have settings of Claude Code as well, so there can be more than these.
        let commands = |loaded: &Loaded| -> Vec<String> {
            let hooks = loaded.settings.hooks.get("Stop").into_iter().flatten();
            hooks.flat_map(|config| &config.hooks).map(|hook| hook.command.clone()).collect()
        };
        let loaded = load(&f.home, &f.project, Some(true));
        assert!(commands(&loaded).ends_with(&["theirs".to_owned()]));
        assert!(loaded.settings.permissions.deny.contains(&"Read(.env)".to_owned()));
        assert_eq!(loaded.settings.permission_mode, None);
        assert!(!commands(&load(&f.home, &f.project, Some(false))).contains(&"theirs".to_owned()));

        // Hooks in a new shape leave the rules alone, and one file can turn off those of all.
        let local = json!({"disableAllHooks": true, "permissions": {"deny": ["Read(b)"]}});
        write(&f.project.join(".claude/settings.local.json"), local);
        assert_eq!(commands(&load(&f.home, &f.project, Some(true))), ["ours"]);
        let odd = json!({"hooks": "?", "permissions": {"deny": ["Read(c)"]}});
        write(&f.project.join(".claude/settings.json"), odd);
        let loaded = load(&f.home, &f.project, Some(true));
        let denied = &loaded.settings.permissions.deny;
        assert!(denied.ends_with(&["Read(c)".to_owned(), "Read(b)".to_owned()]), "{denied:?}");
        assert!(loaded.warnings.iter().any(|text| text.contains("\"hooks\" was left out")));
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
