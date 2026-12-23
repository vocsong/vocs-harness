//! Commands that do not start an agent.

use std::{path::PathBuf, time::SystemTime};

use anyhow::{Context as _, bail};
use serde_json::{Value, json};

use super::{
    ConfigAction, confirms, has_terminal, say,
    tui::{Keys, text::reveal},
};
use crate::{
    agent::resources::{AgentKind, Resources, Sources},
    config::{self, Settings, Trust},
    paths::{self, Home},
    permissions::rules::{Base, Rule},
    proc::{Shell, ShellKind, which},
    provider::{
        Registry, anthropic,
        catalog::{DEFAULT_MODEL, Model},
    },
    read,
    session::list,
    util::{ellipsize, format_tokens, plural},
};

pub fn current_dir() -> anyhow::Result<PathBuf> {
    let dir = std::env::current_dir().context("cannot find the current folder")?;
    Ok(paths::real_path(&dir))
}

/// Lines up columns with two spaces between them.
pub fn table(rows: &[Vec<String>]) {
    let columns = rows.iter().map(Vec::len).max().unwrap_or(0);
    let width = |column: usize| {
        rows.iter().filter_map(|row| row.get(column)).map(|cell| cell.chars().count()).max()
    };
    let widths: Vec<usize> = (0..columns).map(|column| width(column).unwrap_or(0)).collect();
    for row in rows {
        let cells: Vec<String> =
            row.iter().zip(&widths).map(|(cell, width)| format!("{cell:width$}")).collect();
        say(cells.join("  ").trim_end());
    }
}

/// "just now", "5 min ago", "3 h ago" or "12 d ago".
pub fn age(time: SystemTime) -> String {
    let minutes = time.elapsed().unwrap_or_default().as_secs() / 60;
    match minutes {
        0 => "just now".into(),
        1..60 => format!("{minutes} min ago"),
        60..1440 => format!("{} h ago", minutes / 60),
        _ => format!("{} d ago", minutes / 1440),
    }
}

pub fn sessions(all: bool, as_json: bool) -> anyhow::Result<u8> {
    let home = Home::from_env();
    let cwd = current_dir()?;
    let sessions = if all { list::all(&home) } else { list::in_dir(&home.sessions_for(&cwd)) };
    if as_json {
        say(serde_json::to_string_pretty(&sessions)?);
        return Ok(0);
    }
    if sessions.is_empty() {
        say(if all {
            "There are no sessions yet."
        } else {
            "There are no sessions in this folder. Use --all for the others."
        });
        return Ok(0);
    }
    let rows: Vec<Vec<String>> = sessions
        .iter()
        .map(|session| {
            let mut row = vec![
                session.id[..12.min(session.id.len())].to_owned(),
                age(session.modified),
                plural(session.messages, "message"),
            ];
            if all {
                row.push(paths::tilde(&session.cwd));
            }
            row.push(ellipsize(session.title(), 80));
            row
        })
        .collect();
    table(&rows);
    Ok(0)
}

pub fn delete_sessions(queries: &[String]) -> anyhow::Result<u8> {
    let home = Home::from_env();
    let cwd = current_dir()?;
    for query in queries {
        let path = list::find(&home, &cwd, query)?;
        let summary = list::Summary::read(&path);
        list::delete(&path)?;
        let title = summary.as_ref().map_or(query.as_str(), list::Summary::title);
        say(format!("Deleted: {}", ellipsize(title, 80)));
    }
    Ok(0)
}

pub fn model_json(model: &Model, ready: bool) -> Value {
    json!({
        "model": model.full_name(),
        "name": model.name,
        "context": model.context,
        "maxOutput": model.max_output,
        "price": model.price.map(|price| json!({"input": price.input, "output": price.output})),
        "images": model.images,
        "efforts": model.efforts.iter().map(|(effort, _)| *effort).collect::<Vec<_>>(),
        "defaultEffort": model.default_effort,
        "ready": ready,
    })
}

pub fn models(search: Option<&str>, as_json: bool) -> anyhow::Result<u8> {
    let loaded = config::load(&Home::from_env(), &current_dir()?, None);
    let registry = Registry::new(&loaded.settings);
    let search = search.map(str::to_lowercase);
    let models: Vec<_> = registry
        .catalog
        .models()
        .iter()
        .filter(|model| match &search {
            Some(text) => {
                model.full_name().to_lowercase().contains(text)
                    || model.name.to_lowercase().contains(text)
            }
            None => model.provider == "anthropic" || registry.is_ready(&model.provider),
        })
        .collect();
    if as_json {
        let list: Vec<Value> = models
            .iter()
            .map(|model| model_json(model, registry.is_ready(&model.provider)))
            .collect();
        say(serde_json::to_string_pretty(&list)?);
        return Ok(0);
    }
    if models.is_empty() {
        bail!("no model matches \"{}\"", search.unwrap_or_default());
    }
    let mut rows =
        vec![["MODEL", "CONTEXT", "$/M IN", "$/M OUT", "EFFORT", ""].map(String::from).to_vec()];
    for model in &models {
        let price = |pick: fn(&crate::provider::catalog::Price) -> f64| match &model.price {
            Some(price) => format!("{:.2}", pick(price)),
            None => "?".into(),
        };
        let efforts = match (model.efforts.first(), model.efforts.last()) {
            (Some((low, _)), Some((high, _))) if low != high => format!("{low}-{high}"),
            (Some((only, _)), _) => only.to_string(),
            _ => "-".into(),
        };
        let ready = registry.is_ready(&model.provider);
        rows.push(vec![
            model.full_name(),
            format_tokens(model.context),
            price(|price| price.input),
            price(|price| price.output),
            efforts,
            if ready { String::new() } else { "no key".into() },
        ]);
    }
    table(&rows);
    if search.is_none() {
        say(
            "\nOther providers appear once they have a key. Search all models with: vh models NAME",
        );
    }
    Ok(0)
}

/// All answers so far.
pub fn trusted() -> anyhow::Result<u8> {
    let trust = Trust::load(&Home::from_env());
    if trust.folders.is_empty() {
        say("No folder has been trusted yet.");
    }
    for (folder, trusted) in trust.folders {
        let answer = if trusted { "trusted" } else { "not trusted" };
        say(format!("{answer:11}  {}", folder.display()));
    }
    Ok(0)
}

/// The folder that trust is about: this project, if nothing else is named.
fn folder(dir: Option<PathBuf>) -> anyhow::Result<PathBuf> {
    match dir {
        Some(dir) if !dir.is_dir() => bail!("{} is not a folder", dir.display()),
        Some(dir) => Ok(paths::real_path(&dir)),
        None => Ok(paths::project_root(&current_dir()?)),
    }
}

pub fn distrust(dir: Option<PathBuf>) -> anyhow::Result<u8> {
    let dir = folder(dir)?;
    Trust::set(&Home::from_env(), &dir, false)?;
    say(format!("No longer trusted: {}", dir.display()));
    Ok(0)
}

/// Shows what a project wants to do and trusts it, if the user agrees.
pub fn trust(yes: bool, dir: Option<PathBuf>) -> anyhow::Result<u8> {
    let home = Home::from_env();
    let dir = folder(dir)?;
    let shown = dir.display();
    if Trust::load(&home).covers(&dir) {
        say(format!("Trusted already: {shown}"));
        return Ok(0);
    }
    let risks = config::load(&home, &dir, Some(false)).risks;
    if risks.is_empty() {
        say("There is nothing in this folder yet that needs trust.");
    } else {
        say("This project:");
    }
    for risk in risks {
        say(format!("- {}", reveal(&risk).replace('\n', "\n  ")));
    }
    let question = format!("Trust {shown}, with everything in it and what may change there later?");
    if !yes && !has_terminal() {
        bail!(
            "nobody can be asked here, so {shown} is not trusted. Without a question: vh trust --yes"
        );
    }
    if !yes && !confirms(&question) {
        say(format!("Not trusted: {shown}"));
        return Ok(1);
    }
    Trust::set(&home, &dir, true)?;
    say(format!("Trusted: {shown}"));
    let project = paths::project_root(&dir);
    if !Trust::load(&home).covers(&project) {
        say(format!(
            "That is only a part of the project {}, which stays as it was.",
            project.display()
        ));
    }
    Ok(0)
}

/// Hides keys, so that the output can be shown to others.
fn mask(value: &mut Value) {
    match value {
        Value::Object(map) => {
            for (key, value) in map {
                let name = key.to_lowercase();
                let is_secret = ["key", "token", "secret", "password", "authorization"]
                    .iter()
                    .any(|word| name.contains(word));
                match value {
                    Value::String(text) if is_secret && !text.starts_with('$') => {
                        *text = "(hidden)".into();
                    }
                    value => mask(value),
                }
            }
        }
        Value::Array(items) => items.iter_mut().for_each(mask),
        _ => {}
    }
}

pub fn config(action: Option<ConfigAction>) -> anyhow::Result<u8> {
    let path = Home::from_env().join("settings.json");
    let read = || -> anyhow::Result<Value> {
        match read::text(&path) {
            Ok((text, _)) if !text.trim().is_empty() => serde_json::from_str(&text)
                .with_context(|| format!("{} is not valid JSON", path.display())),
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
                Err(error).with_context(|| format!("cannot read {}", path.display()))
            }
            _ => Ok(json!({})),
        }
    };
    match action {
        None => {
            let mut settings = read()?;
            mask(&mut settings);
            say(format!("{}\n{}", path.display(), serde_json::to_string_pretty(&settings)?));
        }
        Some(ConfigAction::Path) => say(path.display()),
        Some(ConfigAction::Get { key }) => {
            let settings = read()?;
            let value = key.split('.').try_fold(&settings, |value, part| value.get(part));
            match value {
                Some(Value::String(text)) => say(text),
                Some(value) => say(serde_json::to_string_pretty(value)?),
                None => bail!("{key} is not set"),
            }
        }
        Some(ConfigAction::Set { key, value }) => {
            let parts: Vec<&str> = key.split('.').collect();
            let candidates = match &value[..] {
                [value] => {
                    let plain = Value::String(value.clone());
                    [serde_json::from_str(value).unwrap_or(plain.clone()), plain]
                }
                several => [json!(several), json!(several)],
            };
            let own = Settings::parse(read()?).settings;
            let checked =
                candidates.map(|value| check_setting(&own, &parts, &value).map(|()| value));
            let value = match checked {
                [Ok(value), _] | [Err(_), Ok(value)] => value,
                [Err(error), _] => return Err(error),
            };
            config::update(&path, &parts, Some(value))?;
            say(format!("Saved to {}", path.display()));
        }
        Some(ConfigAction::Unset { key }) => {
            let settings = read()?;
            if key.split('.').try_fold(&settings, |value, part| value.get(part)).is_none() {
                bail!("{key} is not set");
            }
            config::update(&path, &key.split('.').collect::<Vec<_>>(), None)?;
            say(format!("Saved to {}", path.display()));
        }
    }
    Ok(0)
}

/// Fails if this value would have no effect. `own` are the settings that are there already.
fn check_setting(own: &Settings, key: &[&str], value: &Value) -> anyhow::Result<()> {
    let nested = key.iter().rev().fold(value.clone(), |value, part| json!({*part: value}));
    let parsed = Settings::parse(nested);
    let new = &parsed.settings;
    let mut problems: Vec<String> = parsed.wrong.into_iter().map(|(_, reason)| reason).collect();
    if let (true, Some(name)) = (problems.is_empty(), parsed.unknown.first()) {
        bail!("there is no setting \"{name}\"");
    }
    problems.extend(new.problems(true));
    problems.extend(Keys::new(&new.keys).1);
    let models = Registry::new(own);
    let names = new.model.iter().chain(&new.subagents.model);
    problems.extend(names.filter_map(|name| models.resolve(name).err()));
    let base = Base { cwd: PathBuf::new(), root: PathBuf::new() };
    let rules = new.permissions.allow.iter().chain(&new.permissions.ask);
    let rules = rules.chain(&new.permissions.deny);
    problems.extend(rules.filter_map(|rule| Rule::parse(rule, &base).err()));
    match problems.first() {
        Some(problem) => bail!("{} cannot have this value: {problem}", key.join(".")),
        None => Ok(()),
    }
}

pub fn doctor() -> anyhow::Result<u8> {
    let home = Home::from_env();
    let cwd = current_dir()?;
    let loaded = config::load(&home, &cwd, None);
    let settings = &loaded.settings;
    let mut problems = 0;
    let mut line = |good: bool, name: &str, text: String| {
        problems += u32::from(!good);
        say(format!("{} {name:12} {text}", if good { "ok " } else { "!! " }));
    };

    let system = format!("{} {}", std::env::consts::OS, std::env::consts::ARCH);
    line(true, "vh", format!("{} on {system}", env!("CARGO_PKG_VERSION")));
    let test = home.join(".write-test");
    let writable = crate::util::write_atomic(&test, b"").and_then(|()| std::fs::remove_file(&test));
    line(
        writable.is_ok(),
        "home",
        match &writable {
            Ok(()) => paths::tilde(&home.0),
            Err(error) => format!("cannot write to {}: {error}", home.0.display()),
        },
    );

    let shell = Shell::find(settings.shell.as_deref());
    let found = which(&shell.program.to_string_lossy()).is_some();
    line(
        found,
        "shell",
        match (found, shell.kind) {
            (true, ShellKind::Posix) => shell.program.display().to_string(),
            (true, _) if settings.shell.is_some() => format!(
                "{} (every command asks first, because vh only understands those for bash)",
                shell.program.display()
            ),
            (true, _) => {
                format!("{} (no bash found; Git for Windows has one)", shell.program.display())
            }
            (false, _) => format!("{} was not found", shell.program.display()),
        },
    );
    line(
        which("git").is_some(),
        "git",
        match which("git") {
            Some(path) => path.display().to_string(),
            None => {
                "not found. The agent works without it, but knows less about the project".into()
            }
        },
    );

    let registry = Registry::new(settings);
    let mut ready: Vec<String> = Vec::new();
    for endpoint in registry.endpoints().filter(|endpoint| registry.is_ready(&endpoint.name)) {
        // The presets for local servers are always there and say nothing about this machine.
        if endpoint.keyless && !settings.providers.contains_key(&endpoint.name) {
            continue;
        }
        let from = match (&endpoint.key, endpoint.key_env) {
            (Some(_), _) => "settings".to_owned(),
            (None, Some(name)) => name.to_owned(),
            (None, None) if endpoint.name == "anthropic" => {
                anthropic::describe_credentials().unwrap_or_else(|| "settings".into())
            }
            (None, None) => "no key needed".into(),
        };
        ready.push(format!("{} ({from})", endpoint.name));
    }
    line(
        !ready.is_empty(),
        "providers",
        if ready.is_empty() {
            format!("none has credentials. For Claude: {}", anthropic::LOGIN_HELP)
        } else {
            ready.join(", ")
        },
    );
    for name in settings.providers.keys().filter(|name| *name != "anthropic") {
        if let Some(missing) = registry.missing(name) {
            line(false, "providers", missing);
        }
    }
    let query = settings.model.as_deref().unwrap_or(DEFAULT_MODEL);
    match registry.resolve(query) {
        Ok((model, _)) => match registry.missing(&model.provider) {
            None => line(true, "model", format!("{} ({})", model.full_name(), model.name)),
            Some(missing) => line(false, "model", format!("{}. {missing}", model.full_name())),
        },
        Err(error) => line(false, "model", error),
    }

    for warning in &loaded.warnings {
        line(false, "settings", warning.clone());
    }
    for problem in Keys::new(&settings.keys).1 {
        line(false, "settings", problem);
    }
    let sources = Sources {
        claude: settings.compat.claude != Some(false),
        instructions: true,
        trusted: loaded.trusted,
    };
    let resources = Resources::load(&home, &cwd, sources);
    for warning in &resources.warnings {
        line(false, "resources", warning.clone());
    }
    for caveat in resources.agents.iter().filter_map(AgentKind::caveat) {
        line(true, "agents", caveat);
    }
    line(
        true,
        "resources",
        format!(
            "{}, {}, {}, {}",
            plural(resources.instructions.len(), "instruction file"),
            plural(resources.skills.len(), "skill"),
            plural(resources.commands.len(), "command"),
            plural(resources.agents.len(), "agent type"),
        ),
    );
    let servers = settings.mcp_servers.values().filter(|server| !server.disabled).count();
    if servers > 0 {
        line(true, "mcp", format!("{}. Check with: vh mcp", plural(servers, "server")));
    }
    line(
        true,
        "project",
        match (loaded.trusted, loaded.needs_trust) {
            (true, _) => "trusted".into(),
            (false, true) => {
                "has settings of its own, which are off until you run `vh trust`".into()
            }
            (false, false) => "has no settings that need trust".into(),
        },
    );
    Ok(u8::from(problems > 0))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn settings_are_checked_before_they_are_saved() {
        let own = json!({"providers": {"mine": {"models": [{"id": "own-model"}]}}});
        let own = Settings::parse(own).settings;
        let check = |key: &str, value: Value| {
            let key: Vec<&str> = key.split('.').collect();
            check_setting(&own, &key, &value).map_err(|error| error.to_string())
        };
        for (key, value) in [
            ("model", json!("opus:high")),
            ("model", json!("own-model")),
            ("model", json!("ollama/anything")),
            ("compaction.atTokens", json!(1000)),
            ("permissions.deny", json!("Read(.env)")),
            ("keys.send", json!(["ctrl+enter", "f2"])),
        ] {
            assert_eq!(check(key, value), Ok(()), "{key}");
        }
        for (key, value, problem) in [
            ("compaction.atTokens", json!("many"), "invalid type: string \"many\", expected u64"),
            ("permissionMode", json!("sometimes"), "unknown variant `sometimes`"),
            ("mcpServers.x.timeout", json!("1s"), "timeout: invalid type"),
            ("model", json!("nosuchmodel"), "no model matches \"nosuchmodel\""),
            ("subagents.model", json!("nosuchmodel"), "no model matches"),
            ("keys.send", json!("ctrl+entr"), "\"ctrl+entr\" is not a key"),
            ("keys.sent", json!("ctrl+enter"), "there is no key action \"sent\""),
            ("permissions.allow", json!(["Bash("]), "Bash("),
            ("hooks.Stop", json!([{"hooks": [{"type": "command"}]}]), "has no command"),
            ("hooks.Stopped", json!([]), "there is no hook event"),
            ("providers.x.api", json!("gemini"), "unknown api"),
        ] {
            let error = check(key, value).unwrap_err();
            assert!(error.starts_with(&format!("{key} cannot have this value: ")), "{error}");
            assert!(error.contains(problem), "{error}");
        }
        for (key, name) in [("modle", "modle"), ("compaction.at", "compaction.at")] {
            let error = check(key, json!("opus")).unwrap_err();
            assert_eq!(error, format!("there is no setting \"{name}\""));
        }
    }

    #[test]
    fn keys_are_hidden() {
        let mut value =
            json!({"providers": {"x": {"apiKey": "sk-1", "baseUrl": "u"}, "y": {"apiKey": "$Y"}}});
        mask(&mut value);
        assert_eq!(value["providers"]["x"], json!({"apiKey": "(hidden)", "baseUrl": "u"}));
        assert_eq!(value["providers"]["y"]["apiKey"], "$Y");
    }
}
