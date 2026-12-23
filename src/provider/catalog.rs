//! What is known about each model: limits, prices and which request features it accepts.

use std::{collections::BTreeMap, sync::Arc};

use serde::Deserialize;

use crate::{
    config::{ModelConfig, Settings},
    types::{Effort, Usage},
};

/// Dollars per million tokens.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct Price {
    pub input: f64,
    pub output: f64,
    pub cache_read: f64,
    /// For the provider's normal cache lifetime.
    pub cache_write: f64,
    /// For a lifetime of one hour.
    pub cache_write_long: f64,
}

/// How a model is told to think.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Thinking {
    None,
    /// Nobody has said whether it does.
    Unknown,
    /// Claude 4.6 and later decide for themselves, guided by the effort.
    Adaptive,
    /// Older Claude models take a token budget.
    Budget,
    /// Other providers' reasoning models. The effort may or may not be adjustable.
    Reasoning,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Model {
    pub provider: String,
    pub id: String,
    pub name: String,
    /// The context window in tokens.
    pub context: u64,
    pub max_output: u64,
    /// `None` if the price is not known.
    pub price: Option<Price>,
    /// Another price for prompts above this many tokens.
    pub long_price: Option<(u64, Price)>,
    pub images: bool,
    pub thinking: Thinking,
    /// The efforts it accepts, lowest first, with the provider's name for each.
    pub efforts: Vec<(Effort, String)>,
    pub default_effort: Option<Effort>,
    /// Accepts `role: "system"` messages in the middle of a conversation.
    pub notes: bool,
    /// Accepts effort changes as messages, which keeps the prompt cache.
    pub inline_effort: bool,
    /// The API can answer with another model when this one declines.
    pub fallbacks: bool,
}

impl Model {
    /// A model that nothing is known about.
    pub fn unknown(provider: &str, id: &str) -> Self {
        Self {
            provider: provider.into(),
            id: id.into(),
            name: id.into(),
            context: 128_000,
            max_output: 16_384,
            price: None,
            long_price: None,
            images: false,
            thinking: Thinking::Unknown,
            efforts: Vec::new(),
            default_effort: None,
            notes: false,
            inline_effort: false,
            fallbacks: false,
        }
    }

    /// `provider/id`, which finds this model again.
    pub fn full_name(&self) -> String {
        format!("{}/{}", self.provider, self.id)
    }

    /// The highest effort that the model accepts and that is not above `effort`.
    pub fn clamp_effort(&self, effort: Effort) -> Option<Effort> {
        let accepted = || self.efforts.iter().map(|(effort, _)| *effort);
        accepted().rfind(|level| *level <= effort).or_else(|| accepted().next())
    }

    /// The provider's name for an effort.
    pub fn effort_name(&self, effort: Effort) -> Option<&str> {
        let clamped = self.clamp_effort(effort)?;
        self.efforts.iter().find(|(level, _)| *level == clamped).map(|(_, name)| name.as_str())
    }

    /// The price of a request. `long_writes` is the part of the cache writes that was kept for an
    /// hour.
    pub fn cost(&self, usage: &Usage, long_writes: u64) -> f64 {
        let price = match self.long_price {
            Some((above, price)) if usage.prompt_tokens() > above => price,
            _ => self.price.unwrap_or_default(),
        };
        let long_writes = long_writes.min(usage.cache_write);
        (usage.input as f64 * price.input
            + usage.output as f64 * price.output
            + usage.cache_read as f64 * price.cache_read
            + (usage.cache_write - long_writes) as f64 * price.cache_write
            + long_writes as f64 * price.cache_write_long)
            / 1e6
    }
}

/// The model that is used when nothing else is configured.
pub const DEFAULT_MODEL: &str = "claude-opus-5-6";

/// Id, name, input price, output price, cache-read price, default effort, and which message features
/// the model accepts.
type ClaudeRow = (&'static str, &'static str, f64, f64, f64, Option<Effort>, Features);

#[rustfmt::skip]
const CLAUDE: &[ClaudeRow] = &[
    ("claude-fable-5-2", "Claude Fable 5.2", 8.0, 40.0, 0.20, Some(Effort::High), Features::ALL),
    ("claude-opus-5-6", "Claude Opus 5.6", 4.0, 20.0, 0.20, Some(Effort::Medium), Features::ALL),
    ("claude-sonnet-5-6", "Claude Sonnet 5.6", 2.0, 10.0, 0.10, Some(Effort::Medium), Features::ALL),
    ("claude-haiku-5-5", "Claude Haiku 5.5", 0.10, 0.50, 0.01, Some(Effort::Medium), Features { fallbacks: false, ..Features::ALL }),
    ("claude-fable-5-1", "Claude Fable 5.1", 10.0, 50.0, 0.25, Some(Effort::High), Features::ALL),
    ("claude-fable-5", "Claude Fable 5", 10.0, 50.0, 1.0, Some(Effort::High), Features { inline_effort: false, ..Features::ALL }),
    ("claude-opus-5-5", "Claude Opus 5.5", 4.0, 20.0, 0.20, Some(Effort::Medium), Features::ALL),
    ("claude-opus-5", "Claude Opus 5", 5.0, 25.0, 0.50, Some(Effort::High), Features::ALL),
    ("claude-opus-4-8", "Claude Opus 4.8", 5.0, 25.0, 0.50, Some(Effort::High), Features { notes: true, ..Features::NONE }),
    ("claude-opus-4-7", "Claude Opus 4.7", 5.0, 25.0, 0.50, Some(Effort::High), Features::NONE),
    ("claude-opus-4-6", "Claude Opus 4.6", 5.0, 25.0, 0.50, Some(Effort::High), Features { xhigh: false, ..Features::NONE }),
    ("claude-sonnet-5-5", "Claude Sonnet 5.5", 2.0, 10.0, 0.10, Some(Effort::High), Features::ALL),
    ("claude-sonnet-5", "Claude Sonnet 5", 2.0, 10.0, 0.20, Some(Effort::High), Features::NONE),
    ("claude-sonnet-4-6", "Claude Sonnet 4.6", 3.0, 15.0, 0.30, Some(Effort::High), Features { xhigh: false, ..Features::NONE }),
    ("claude-haiku-4-5", "Claude Haiku 4.5", 1.0, 5.0, 0.10, None, Features::NONE),
];

#[derive(Clone, Copy)]
struct Features {
    notes: bool,
    inline_effort: bool,
    fallbacks: bool,
    xhigh: bool,
}

impl Features {
    const ALL: Self = Self { notes: true, inline_effort: true, fallbacks: true, xhigh: true };
    const NONE: Self = Self { notes: false, inline_effort: false, fallbacks: false, xhigh: true };
}

fn claude_price(input: f64, output: f64, cache_read: f64) -> Price {
    Price { input, output, cache_read, cache_write: input * 1.25, cache_write_long: input * 2.0 }
}

fn claude_models(provider: &str) -> Vec<Model> {
    CLAUDE
        .iter()
        .map(|&(id, name, input, output, read, default_effort, features)| {
            let old = id == "claude-haiku-4-5";
            let efforts = Effort::ALL
                .into_iter()
                .filter(|effort| {
                    default_effort.is_some() && (features.xhigh || *effort != Effort::Xhigh)
                })
                .map(|effort| (effort, effort.as_str().to_owned()))
                .collect();
            Model {
                provider: provider.into(),
                id: id.into(),
                name: name.into(),
                context: if old { 200_000 } else { 1_000_000 },
                max_output: if old { 64_000 } else { 128_000 },
                price: Some(claude_price(input, output, read)),
                long_price: (id == "claude-haiku-5-5")
                    .then(|| (100_000, claude_price(0.50, 2.50, 0.05))),
                images: true,
                thinking: if old { Thinking::Budget } else { Thinking::Adaptive },
                efforts,
                default_effort,
                notes: features.notes,
                inline_effort: features.inline_effort,
                fallbacks: features.fallbacks,
            }
        })
        .collect()
}

/// A known Claude model, for the price of a reply that another model than the requested one gave.
pub(super) fn claude(id: &str) -> Option<Model> {
    claude_models("anthropic").into_iter().find(|model| model.id == id)
}

/// A Claude model that this version does not know. A newer one most likely takes the same requests
/// as the newest known model of its family.
fn guess_claude(provider: &str, id: &str) -> Model {
    // Models before 4.6 take a thinking budget and no effort.
    let old = ["-3-", "-4-0", "-4-1", "-4-2025", "-4-5"].iter().any(|part| id.contains(part));
    let family = if old {
        "haiku-4-5"
    } else if id.contains("mythos") {
        "fable"
    } else {
        ["fable", "sonnet", "haiku"]
            .into_iter()
            .find(|family| id.contains(family))
            .unwrap_or("opus")
    };
    let mut model = claude_models(provider)
        .into_iter()
        .find(|model| model.id.contains(family))
        .expect("every family is listed");
    model.id = id.into();
    model.name = id.into();
    model.price = None;
    model.long_price = None;
    model
}

#[derive(Deserialize)]
struct Row {
    name: String,
    context: u64,
    output: u64,
    cost: [f64; 4],
    long: Option<[f64; 5]>,
    #[serde(default)]
    images: bool,
    #[serde(default)]
    reasoning: bool,
    #[serde(default)]
    efforts: BTreeMap<Effort, String>,
}

/// Models of other providers, from `scripts/update-models.mjs`.
const OTHERS: &str = include_str!("models.json");

fn other_models() -> Vec<Model> {
    let table: BTreeMap<String, serde_json::Map<String, serde_json::Value>> =
        serde_json::from_str(OTHERS).expect("models.json is valid");
    let price = |cost: &[f64]| Price {
        input: cost[0],
        output: cost[1],
        cache_read: cost[2],
        cache_write: cost[3],
        cache_write_long: cost[3],
    };
    let mut models = Vec::new();
    for (provider, rows) in table {
        for (id, row) in rows {
            let row: Row = serde_json::from_value(row).expect("models.json is valid");
            let efforts: Vec<(Effort, String)> = row.efforts.into_iter().collect();
            let has = |wanted: Effort| efforts.iter().any(|(effort, _)| *effort == wanted);
            models.push(Model {
                default_effort: [Effort::Medium, Effort::High]
                    .into_iter()
                    .find(|effort| has(*effort))
                    .or_else(|| efforts.first().map(|(effort, _)| *effort)),
                // A price of zero in the source means that it is not known.
                price: (row.cost[0] > 0.0).then(|| price(&row.cost)),
                long_price: row.long.map(|long| (long[0] as u64, price(&long[1..]))),
                context: row.context,
                max_output: row.output,
                images: row.images,
                thinking: if row.reasoning { Thinking::Reasoning } else { Thinking::None },
                efforts,
                name: row.name,
                ..Model::unknown(&provider, &id)
            });
        }
    }
    models
}

fn configured_model(provider: &str, config: &ModelConfig, base: Option<&Model>) -> Model {
    let mut model = base.cloned().unwrap_or_else(|| Model::unknown(provider, &config.id));
    if let Some(name) = &config.name {
        model.name.clone_from(name);
    }
    if let Some(context) = config.context_window {
        model.context = context;
    }
    if let Some(output) = config.max_output {
        model.max_output = output;
    }
    if let Some(cost) = config.cost {
        model.price = Some(Price {
            input: cost.input,
            output: cost.output,
            cache_read: cost.cache_read,
            cache_write: cost.cache_write,
            cache_write_long: cost.cache_write,
        });
        model.long_price = None;
    }
    if let Some(images) = config.images {
        model.images = images;
    }
    match config.reasoning {
        Some(true) if model.efforts.is_empty() => {
            model.thinking = Thinking::Reasoning;
            model.efforts = [Effort::Low, Effort::Medium, Effort::High]
                .map(|effort| (effort, effort.as_str().to_owned()))
                .into();
            model.default_effort = Some(Effort::Medium);
        }
        Some(false) => {
            model.thinking = Thinking::None;
            model.efforts.clear();
            model.default_effort = None;
        }
        _ => {}
    }
    model
}

/// All known models.
#[derive(Debug, Clone)]
pub struct Catalog {
    models: Vec<Arc<Model>>,
    /// Providers whose models are Claude models.
    claude: Vec<String>,
}

impl Catalog {
    pub fn new(settings: &Settings) -> Self {
        let mut models = claude_models("anthropic");
        models.extend(other_models());
        let mut claude = vec!["anthropic".to_owned()];
        for (provider, config) in &settings.providers {
            if config.api.as_deref() == Some("anthropic") && provider != "anthropic" {
                claude.push(provider.clone());
                if config.models.is_empty() {
                    models.extend(claude_models(provider));
                }
            }
            for configured in &config.models {
                let known =
                    |model: &Model| model.provider == *provider && model.id == configured.id;
                match models.iter_mut().find(|model| known(model)) {
                    Some(model) => *model = configured_model(provider, configured, Some(model)),
                    None => {
                        let base = claude
                            .contains(provider)
                            .then(|| guess_claude(provider, &configured.id));
                        models.push(configured_model(provider, configured, base.as_ref()));
                    }
                }
            }
        }
        Self { models: models.into_iter().map(Arc::new).collect(), claude }
    }

    pub fn models(&self) -> &[Arc<Model>] {
        &self.models
    }

    pub fn find(&self, provider: &str, id: &str) -> Option<Arc<Model>> {
        self.models.iter().find(|model| model.provider == provider && model.id == id).cloned()
    }

    /// A model by its exact name, known or not. For names that were saved in a session.
    pub fn get(&self, provider: &str, id: &str) -> Arc<Model> {
        self.find(provider, id).unwrap_or_else(|| {
            Arc::new(if self.claude.iter().any(|name| name == provider) {
                guess_claude(provider, id)
            } else {
                Model::unknown(provider, id)
            })
        })
    }

    /// Finds a model from what a person typed: `opus`, `gpt-5.5:high`, `openrouter/some/model`.
    ///
    /// `is_ready` says whether a provider has credentials, and decides between providers that offer
    /// the same model.
    pub fn resolve(
        &self,
        query: &str,
        is_provider: impl Fn(&str) -> bool,
        is_ready: impl Fn(&str) -> bool,
    ) -> Result<(Arc<Model>, Option<Effort>), String> {
        let query = query.trim();
        let (name, effort) = match query.rsplit_once(':') {
            Some((name, suffix)) => match suffix.parse::<Effort>() {
                Ok(effort) => (name, Some(effort)),
                Err(_) => (query, None),
            },
            None => (query, None),
        };
        // Claude Code marks the long context like this. Models that have it always use it here.
        let name = name.strip_suffix("[1m]").unwrap_or(name);
        if name.is_empty() {
            return Err("no model given".into());
        }
        if let Some((provider, id)) = name.split_once('/')
            && is_provider(provider)
        {
            // It can be a model that is not in the list.
            let model = self.find(provider, id).or_else(|| self.newest_claude(provider, id));
            return Ok((model.unwrap_or_else(|| self.get(provider, id)), effort));
        }
        let mut same_id: Vec<_> =
            self.models.iter().filter(|model| model.id.eq_ignore_ascii_case(name)).collect();
        same_id.sort_by_key(|model| !is_ready(&model.provider));
        if let Some(model) = same_id.first() {
            return Ok(((*model).clone(), effort));
        }
        if let Some(model) = self.newest_claude("anthropic", name) {
            return Ok((model, effort));
        }
        // People write the versions of Claude with a dot, as in its name.
        let dashed = name.to_lowercase().replace('.', "-");
        let is_it = |model: &&Arc<Model>| model.provider == "anthropic" && model.id == dashed;
        if let Some(model) = self.models.iter().find(is_it) {
            return Ok((model.clone(), effort));
        }
        if name.starts_with("claude-") {
            return Ok((self.get("anthropic", name), effort));
        }
        let mut found = self.search(name, |model| is_ready(&model.provider));
        if found.is_empty() {
            found = self.search(name, |_| true);
        }
        match found.as_slice() {
            [] => Err(format!("no model matches \"{name}\"; `vh models` lists them")),
            [model] => Ok(((*model).clone(), effort)),
            several => {
                const SHOWN: usize = 5;
                let names = several.iter().take(SHOWN).map(|model| model.full_name());
                let mut names = names.collect::<Vec<_>>().join(", ");
                if several.len() > SHOWN {
                    names.push_str(&format!(" and {} more", several.len() - SHOWN));
                }
                Err(format!("\"{name}\" fits several models: {names}"))
            }
        }
    }

    /// `opus` means the newest one, which is listed first. `opus-5` is a model of its own.
    fn newest_claude(&self, provider: &str, name: &str) -> Option<Arc<Model>> {
        let name = name.to_lowercase();
        // `claude-opus` is no model, but `claude-opus-7` can be one that is not in the list.
        let family = name.strip_prefix("claude-").filter(|rest| !rest.contains(char::is_numeric));
        let start = format!("claude-{}", family.unwrap_or(&name));
        let mut own = self.models.iter().filter(|model| model.provider == provider);
        let is_newest = |model: &&Arc<Model>| {
            model.id.strip_prefix(&start).is_some_and(|rest| rest.starts_with('-'))
        };
        own.clone().find(|model| model.id == start).or_else(|| own.find(is_newest)).cloned()
    }

    /// The models whose names have a certain part. If it is the end of some, only those are meant.
    fn search(&self, part: &str, include: impl Fn(&Model) -> bool) -> Vec<&Arc<Model>> {
        let part = part.to_lowercase();
        let mut found: Vec<(bool, &Arc<Model>)> = self
            .models
            .iter()
            .filter(|model| include(model))
            .filter_map(|model| {
                let (id, name) = (model.id.to_lowercase(), model.name.to_lowercase());
                let is_whole = name == part || ends_with_words(&id, &part);
                (is_whole || id.contains(&part) || name.contains(&part))
                    .then_some((is_whole, model))
            })
            .collect();
        if found.iter().any(|(is_whole, _)| *is_whole) {
            found.retain(|(is_whole, _)| *is_whole);
        }
        found.sort_by_key(|(_, model)| model.id.len());
        found.into_iter().map(|(_, model)| model).collect()
    }
}

/// Whether `end` is the end of a name, without beginning in the middle of a word.
pub fn ends_with_words(name: &str, end: &str) -> bool {
    let start = name.strip_suffix(end).filter(|_| !end.is_empty());
    start.is_some_and(|start| !start.ends_with(char::is_alphanumeric))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn catalog() -> Catalog {
        Catalog::new(&Settings::default())
    }

    fn resolve(query: &str) -> Result<(String, Option<Effort>), String> {
        let is_provider =
            |name: &str| ["anthropic", "openai", "openrouter", "ollama"].contains(&name);
        catalog()
            .resolve(query, is_provider, |name| name == "anthropic")
            .map(|(model, effort)| (model.full_name(), effort))
    }

    #[test]
    fn resolves_what_people_type() {
        let name = |query| resolve(query).unwrap().0;
        assert_eq!(name("opus"), "anthropic/claude-opus-5-6");
        assert_eq!(name("sonnet"), "anthropic/claude-sonnet-5-6");
        assert_eq!(name("haiku"), "anthropic/claude-haiku-5-5");
        assert_eq!(name("sonnet[1m]"), "anthropic/claude-sonnet-5-6");
        assert_eq!(name("fable"), "anthropic/claude-fable-5-2");
        assert_eq!(name("opus-4-8"), "anthropic/claude-opus-4-8");
        assert_eq!(name("opus-4"), "anthropic/claude-opus-4-8");
        assert_eq!(name("opus-5"), "anthropic/claude-opus-5");
        assert_eq!(name("Claude Opus 5"), "anthropic/claude-opus-5");
        assert_eq!(name("claude-opus"), "anthropic/claude-opus-5-6");
        assert_eq!(name("claude-opus-5"), "anthropic/claude-opus-5");
        assert_eq!(name("claude-opus-9"), "anthropic/claude-opus-9");
        assert_eq!(name("anthropic/sonnet"), "anthropic/claude-sonnet-5-6");
        assert_eq!(name("openai/gpt-5.5"), "openai/gpt-5.5");
        assert_eq!(name("gpt-5.5"), "openai/gpt-5.5");
        assert_eq!(name("GPT-5.5"), "openai/gpt-5.5");
        assert_eq!(name("ollama/llama3:8b"), "ollama/llama3:8b");
        assert_eq!(name("openrouter/new/thing"), "openrouter/new/thing");
        assert_eq!(resolve("opus:high").unwrap().1, Some(Effort::High));
        assert!(resolve("nothing-like-this").is_err());
        assert!(resolve("").is_err());
    }

    #[test]
    fn a_name_that_fits_several_models_stands_for_none() {
        let error = resolve("gpt").unwrap_err();
        assert!(error.starts_with("\"gpt\" fits several models: openai/gpt-"), "{error}");
        assert!(error.contains(" and ") && error.ends_with(" more"), "{error}");
        // Only the models of a provider with credentials count, if there are any.
        let error = resolve("son").unwrap_err();
        assert!(error.contains("anthropic/claude-sonnet-5-6, "), "{error}");
        assert!(!error.contains("openrouter"), "{error}");
        // Nobody can know whether this is a part of a name, or a model that is new.
        assert_eq!(resolve("openai/gpt").unwrap().0, "openai/gpt");

        assert!(ends_with_words("gpt-5-mini", "mini") && ends_with_words("mini", "mini"));
        assert!(ends_with_words("claude-opus-5", "opus-5"));
        assert!(!ends_with_words("gemini", "mini") && !ends_with_words("gpt-5.5", ""));
    }

    #[test]
    fn unknown_claude_models_get_the_requests_of_their_generation() {
        let catalog = catalog();
        let newer = catalog.get("anthropic", "claude-opus-7");
        assert!(
            newer.inline_effort && newer.thinking == Thinking::Adaptive && newer.price.is_none()
        );
        let older = catalog.get("anthropic", "claude-opus-4-5-20251101");
        assert!(!older.notes && older.thinking == Thinking::Budget && older.efforts.is_empty());
    }

    #[test]
    fn every_listed_model_is_usable() {
        let catalog = catalog();
        assert!(catalog.models().len() > 300);
        for model in catalog.models() {
            assert!(model.context >= 1000 && model.max_output > 0, "{model:?}");
            assert_eq!(model.default_effort.is_some(), !model.efforts.is_empty(), "{model:?}");
            assert!(model.efforts.is_sorted_by_key(|(effort, _)| *effort), "{model:?}");
        }
    }

    #[test]
    fn an_unsupported_effort_becomes_the_next_lower_one() {
        let catalog = catalog();
        let model = catalog.get("anthropic", "claude-opus-4-6");
        assert_eq!(model.clamp_effort(Effort::Xhigh), Some(Effort::High));
        assert_eq!(model.clamp_effort(Effort::Max), Some(Effort::Max));
        assert_eq!(catalog.get("anthropic", "claude-haiku-4-5").clamp_effort(Effort::Low), None);
        // Its lowest effort is high.
        let model = catalog.get("deepseek", "deepseek-v4-pro");
        assert_eq!(model.clamp_effort(Effort::Low), Some(Effort::High));
    }

    #[test]
    fn costs_follow_the_price_list() {
        let catalog = catalog();
        let usage = Usage {
            input: 1_000_000,
            output: 100_000,
            cache_read: 1_000_000,
            cache_write: 200_000,
            ..Usage::default()
        };
        let opus = catalog.get("anthropic", "claude-opus-5-6");
        // 4 + 2 + 0.2 + 0.1 * 5 + 0.1 * 8
        assert!((opus.cost(&usage, 100_000) - 7.5).abs() < 1e-9);
        let haiku = catalog.get("anthropic", "claude-haiku-5-5");
        let small = Usage { input: 100_000, ..Usage::default() };
        let large = Usage { input: 200_000, ..Usage::default() };
        assert!((haiku.cost(&small, 0) - 0.01).abs() < 1e-9);
        assert!((haiku.cost(&large, 0) - 0.1).abs() < 1e-9);
        assert_eq!(Model::unknown("x", "y").cost(&usage, 0), 0.0);
    }

    #[test]
    fn settings_add_and_change_models() {
        let settings: Settings = serde_json::from_value(serde_json::json!({
            "providers": {
                "local": {"baseUrl": "http://x", "models": [{"id": "m", "contextWindow": 9000, "reasoning": true}]},
                "proxy": {"api": "anthropic", "baseUrl": "http://y"},
                "openai": {"models": [{"id": "gpt-5.5", "contextWindow": 1000}]},
            }
        }))
        .unwrap();
        let catalog = Catalog::new(&settings);
        let local = catalog.get("local", "m");
        assert_eq!(local.context, 9000);
        assert_eq!(local.default_effort, Some(Effort::Medium));
        assert!(catalog.find("proxy", "claude-opus-5-6").is_some());
        let changed = catalog.get("openai", "gpt-5.5");
        assert_eq!(changed.context, 1000);
        assert!(changed.price.is_some());
    }
}
