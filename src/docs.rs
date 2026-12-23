//! The manual, for the agent: with it, the user can ask how the harness works or have it set up.

use std::path::PathBuf;

use crate::{paths::Home, util::write_atomic};

macro_rules! pages {
    ($($name:literal),* $(,)?) => {
        &[$(($name, include_str!(concat!("../docs/", $name)))),*]
    };
}

const PAGES: &[(&str, &str)] = pages![
    "acp.md",
    "customizing.md",
    "extensions.md",
    "hooks.md",
    "mcp.md",
    "models.md",
    "permissions.md",
    "rpc.md",
    "sessions.md",
    "settings.md",
    "usage.md",
];

pub fn names() -> Vec<&'static str> {
    PAGES.iter().map(|(name, _)| *name).collect()
}

pub fn folder(home: &Home) -> PathBuf {
    home.join("docs")
}

/// Writes the pages that are missing or from another version.
pub fn install(home: &Home) -> std::io::Result<()> {
    for (name, text) in PAGES {
        let path = folder(home).join(name);
        if std::fs::read(&path).ok().as_deref() != Some(text.as_bytes()) {
            write_atomic(&path, text.as_bytes())?;
        }
    }
    Ok(())
}

/// What the pages say has to be true, and nothing may be missing.
#[cfg(test)]
mod tests {
    use std::path::Path;

    use clap::CommandFactory;
    use regex::Regex;
    use serde::{
        Deserialize, Deserializer,
        de::{Error, Visitor, value},
    };
    use serde_json::Value;

    use super::*;
    use crate::{
        cli::{
            Cli,
            tui::{ACTIONS, BUILT_IN},
        },
        config::{
            CompactionSettings, CompatSettings, CostConfig, ModelConfig, PermissionSettings,
            ProviderConfig, Settings, SubagentSettings,
        },
        hooks::{Event, HookCommand},
        mcp::ServerConfig,
        permissions::Mode,
    };

    const README: &str = include_str!("../README.md");

    fn page(name: &str) -> &'static str {
        PAGES.iter().find(|(other, _)| *other == name).expect("the page exists").1
    }

    /// Finds what is not on a page as code: `` `name` ``, `` `name …` `` or `"name"`.
    #[track_caller]
    fn check<'a>(name: &str, terms: impl IntoIterator<Item = &'a str>) {
        let text = page(name);
        let is_there = |term: &str| {
            let term = regex::escape(term);
            Regex::new(&format!("[`\"]{term}[`\" :=]")).unwrap().is_match(text)
        };
        let missing: Vec<&str> = terms.into_iter().filter(|term| !is_there(term)).collect();
        assert!(missing.is_empty(), "{name} does not say anything about {missing:?}");
    }

    /// The names of the fields of a struct, as they are in JSON.
    fn fields<T: for<'de> Deserialize<'de>>() -> Vec<&'static str> {
        struct Fields<'a>(&'a mut Vec<&'static str>);
        impl<'de> Deserializer<'de> for Fields<'_> {
            type Error = value::Error;

            fn deserialize_any<V: Visitor<'de>>(self, _: V) -> Result<V::Value, Self::Error> {
                Err(Error::custom("not a struct"))
            }

            fn deserialize_struct<V: Visitor<'de>>(
                self,
                _: &'static str,
                fields: &'static [&'static str],
                _: V,
            ) -> Result<V::Value, Self::Error> {
                self.0.extend(fields);
                Err(Error::custom("that is all"))
            }

            serde::forward_to_deserialize_any! {
                bool i8 i16 i32 i64 i128 u8 u16 u32 u64 u128 f32 f64 char str string bytes byte_buf
                option unit unit_struct newtype_struct seq tuple tuple_struct map enum identifier
                ignored_any
            }
        }
        let mut names = Vec::new();
        assert!(T::deserialize(Fields(&mut names)).is_err() && !names.is_empty());
        names
    }

    #[test]
    fn every_setting_is_described() {
        for names in [
            fields::<Settings>(),
            fields::<PermissionSettings>(),
            fields::<CompactionSettings>(),
            fields::<SubagentSettings>(),
        ] {
            check("settings.md", names);
        }
        let compat = fields::<CompatSettings>();
        let compat: Vec<String> = compat.iter().map(|name| format!("compat.{name}")).collect();
        check("settings.md", compat.iter().map(String::as_str));
        check("models.md", fields::<ProviderConfig>());
        check("models.md", fields::<ModelConfig>());
        check("models.md", fields::<CostConfig>());
        check("mcp.md", fields::<ServerConfig>());
        check("hooks.md", fields::<HookCommand>());
        check("hooks.md", Event::ALL.map(Event::name).iter().map(String::as_str));
        check("permissions.md", Mode::ALL.map(Mode::as_str));
    }

    #[test]
    fn every_command_key_and_option_is_described() {
        for command in BUILT_IN {
            let names = std::iter::once(&command.name).chain(command.aliases);
            let names: Vec<String> = names.map(|name| format!("/{name}")).collect();
            check("usage.md", names.iter().map(String::as_str));
        }
        check("usage.md", ACTIONS.iter().map(|(_, name, ..)| *name));
        // The keys are written as people know them: `Ctrl+Left`.
        let usage = page("usage.md").to_lowercase();
        for (_, name, keys, _) in ACTIONS {
            for key in keys.split_whitespace() {
                let key = key.replace("escape", "esc");
                assert!(usage.contains(&key), "usage.md does not name {key} for {name}");
            }
        }

        let mut commands = vec![("vh".to_owned(), Cli::command())];
        while let Some((name, command)) = commands.pop() {
            // Some commands have a page of their own.
            let own = match name.split(' ').nth(1) {
                Some("config") => "settings.md",
                Some("mcp") => "mcp.md",
                _ => "usage.md",
            };
            assert!(page("usage.md").contains(&name) || page(own).contains(&name), "{own}: {name}");
            let options = command.get_arguments().filter(|arg| !arg.is_hide_set());
            let options: Vec<String> = options
                .filter_map(clap::Arg::get_long)
                .filter(|option| !matches!(*option, "help" | "version"))
                .map(|option| format!("--{option}"))
                .collect();
            check(own, options.iter().map(String::as_str));
            commands.extend(
                command
                    .get_subcommands()
                    .map(|one| (format!("{name} {}", one.get_name()), one.clone())),
            );
        }
    }

    #[test]
    fn the_whole_protocol_is_described() {
        let source = include_str!("cli/rpc.rs");
        let commands = Regex::new(r#"(?m)^        "([a-z_]+)" =>"#).unwrap();
        let commands: Vec<&str> =
            commands.captures_iter(source).map(|found| found.extract::<1>().1[0]).collect();
        assert!(commands.len() > 20);
        check("rpc.md", commands);

        let source = include_str!("agent/events.rs");
        let start = source.find("pub enum AgentEvent {").unwrap();
        let source = &source[start..start + source[start..].find("\n}").unwrap()];
        let events = Regex::new(r"(?m)^    ([A-Z]\w+)").unwrap();
        let word = Regex::new("([a-z])([A-Z])").unwrap();
        let events: Vec<String> = events
            .captures_iter(source)
            .map(|found| word.replace_all(&found[1], "${1}_$2").to_lowercase())
            .collect();
        assert!(events.len() > 25);
        check("rpc.md", events.iter().map(String::as_str));
    }

    #[test]
    fn every_field_of_a_file_is_described() {
        let source = include_str!("agent/resources.rs");
        let source = &source[..source.find("#[cfg(test)]").unwrap()];
        let field =
            Regex::new(r#"\b(?:text|word|flag|rules|contains_key)\("([a-zA-Z_-]+)"\)"#).unwrap();
        let fields: std::collections::BTreeSet<&str> =
            field.captures_iter(source).map(|found| found.extract::<1>().1[0]).collect();
        assert!(fields.len() > 20, "{fields:?}");
        check("customizing.md", fields);
    }

    /// The name of a heading in links to it, as GitHub makes it.
    fn anchor(heading: &str) -> String {
        let letters = heading.trim().to_lowercase();
        let kept = letters.chars().filter(|c| c.is_alphanumeric() || " -_".contains(*c));
        kept.map(|c| if c == ' ' { '-' } else { c }).collect()
    }

    #[test]
    fn links_lead_somewhere() {
        let link = Regex::new(r"\]\(([^)\s]+)\)").unwrap();
        let root = Path::new(env!("CARGO_MANIFEST_DIR"));
        let docs = root.join("docs");
        let pages = PAGES.iter().map(|(name, _)| docs.join(name));
        let mut count = 0;
        for page in pages.chain([root.join("README.md")]) {
            let text = std::fs::read_to_string(&page).unwrap();
            for target in link.captures_iter(&text).map(|found| found.extract::<1>().1[0]) {
                if target.starts_with("https://") {
                    continue;
                }
                count += 1;
                let (file, heading) = target.split_once('#').unwrap_or((target, ""));
                let other = if file.is_empty() { page.clone() } else { page.with_file_name(file) };
                let other = std::fs::read_to_string(other).unwrap_or_else(|error| {
                    panic!("{} links to {target}: {error}", page.display())
                });
                let headings = other.lines().filter_map(|line| line.strip_prefix('#'));
                let mut headings = headings.map(|line| anchor(line.trim_start_matches('#')));
                assert!(
                    heading.is_empty() || headings.any(|other| other == heading),
                    "{} links to {target}",
                    page.display()
                );
            }
        }
        assert!(count > 60);
    }

    #[test]
    fn examples_are_valid() {
        let known = fields::<Settings>();
        let block = Regex::new(r"(?s)```json\n(.*?)```").unwrap();
        let mut settings = 0;
        for (name, text) in PAGES.iter().chain([&("README.md", README)]) {
            for example in block.captures_iter(text).map(|found| found.extract::<1>().1[0]) {
                let value: Value = serde_json::from_str(example)
                    .unwrap_or_else(|error| panic!("{name}: {error} in\n{example}"));
                let object = value.as_object().unwrap();
                if !object.keys().all(|key| key == "$schema" || known.contains(&key.as_str())) {
                    continue;
                }
                settings += 1;
                let dir = tempfile::tempdir().unwrap();
                let home = Home(dir.path().join("home"));
                write_atomic(&home.join("settings.json"), example.as_bytes()).unwrap();
                let loaded = crate::config::load(&home, dir.path(), None);
                assert_eq!(loaded.warnings, Vec::<String>::new(), "{name}:\n{example}");
            }
        }
        assert!(settings >= 10, "{settings}");
    }

    #[test]
    fn pages_are_installed_once() {
        let dir = tempfile::tempdir().unwrap();
        let home = Home(dir.path().to_owned());
        install(&home).unwrap();
        let path = folder(&home).join("usage.md");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), page("usage.md"));
        let before = std::fs::metadata(&path).unwrap().modified().unwrap();
        std::fs::write(folder(&home).join("mcp.md"), "old").unwrap();
        install(&home).unwrap();
        assert_eq!(std::fs::metadata(&path).unwrap().modified().unwrap(), before);
        assert_eq!(std::fs::read_to_string(folder(&home).join("mcp.md")).unwrap(), page("mcp.md"));
    }
}
