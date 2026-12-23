//! Model providers. One trait hides three wire formats.

pub mod anthropic;
pub mod catalog;
pub mod openai;
pub(crate) mod sse;

use std::{
    collections::{BTreeMap, HashMap, HashSet},
    fmt,
    sync::{Arc, Mutex},
    time::Duration,
};

use async_trait::async_trait;

use self::catalog::{Catalog, Model};
pub(crate) use self::sse::Decoder as SseDecoder;
use crate::{
    config::{CacheTtl, ProviderConfig, Settings, expand_env},
    session::Prefix,
    types::{Api, AssistantMessage, Effort, Message},
    util::{format_duration, lock},
};

/// One request to a model: the frozen start of the context, and the conversation so far.
#[derive(Debug, Clone)]
pub struct Request {
    pub model: Arc<Model>,
    pub prefix: Arc<Prefix>,
    pub messages: Vec<Message>,
    pub effort: Option<Effort>,
    /// A random id that is the same for all requests of a conversation. Some providers use it to
    /// find the prompt cache.
    pub conversation: String,
}

/// What arrives while a reply streams.
#[derive(Debug, Clone, PartialEq)]
pub enum Delta {
    /// The model began to think. Its summary, if any, can take a while.
    ThinkingStarted,
    Thinking(String),
    Text(String),
    ToolStarted {
        id: String,
        name: String,
    },
    /// A piece of the call's input, as JSON text.
    ToolInput {
        id: String,
        json: String,
    },
    /// The model searched the web, with these words.
    Searched(String),
    /// Something the user should know.
    Notice(String),
}

pub type Sink<'a> = &'a mut (dyn FnMut(Delta) + Send);

#[async_trait]
pub trait Provider: Send + Sync {
    /// Streams one reply. Dropping the future cancels the request.
    async fn stream(
        &self,
        request: &Request,
        sink: Sink<'_>,
    ) -> Result<AssistantMessage, ProviderError>;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ErrorKind {
    /// No credentials, or the provider does not accept them.
    Auth,
    /// Out of credit, or over a spending limit.
    Billing,
    RateLimit,
    Overloaded,
    /// The provider failed.
    Server,
    /// The connection failed or was cut off.
    Network,
    Timeout,
    /// The conversation does not fit into the model's context window.
    ContextTooLong,
    NotFound,
    /// The provider rejected the request.
    Invalid,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ProviderError {
    pub kind: ErrorKind,
    pub message: String,
    /// How long the provider asked to wait.
    pub retry_after: Option<Duration>,
    pub request_id: Option<String>,
}

impl ProviderError {
    pub fn new(kind: ErrorKind, message: impl Into<String>) -> Self {
        Self { kind, message: message.into(), retry_after: None, request_id: None }
    }

    pub fn is_retryable(&self) -> bool {
        matches!(
            self.kind,
            ErrorKind::RateLimit
                | ErrorKind::Overloaded
                | ErrorKind::Server
                | ErrorKind::Network
                | ErrorKind::Timeout
        )
    }
}

impl fmt::Display for ProviderError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)?;
        if let Some(id) = &self.request_id {
            write!(f, " (request {id})")?;
        }
        Ok(())
    }
}

impl std::error::Error for ProviderError {}

/// When and how often a failed request is sent again.
#[derive(Debug, Clone, Copy)]
pub struct RetryPolicy {
    pub max: u32,
    pub first_delay: Duration,
    pub max_delay: Duration,
    /// A provider that asks for a longer wait than this gets no retry.
    pub max_wait: Duration,
}

impl Default for RetryPolicy {
    fn default() -> Self {
        Self {
            max: 8,
            first_delay: Duration::from_secs(1),
            max_delay: Duration::from_secs(32),
            max_wait: Duration::from_secs(120),
        }
    }
}

impl RetryPolicy {
    fn delay(&self, attempt: u32, error: &ProviderError) -> Option<Duration> {
        if attempt >= self.max || !error.is_retryable() {
            return None;
        }
        let doubled = self.first_delay.saturating_mul(1 << attempt.min(16)).min(self.max_delay);
        // Up to a quarter less, so that several agents do not all come back at once.
        let backoff = doubled.mul_f64(1.0 - rand::random::<f64>() / 4.0);
        let delay = error.retry_after.map_or(backoff, |after| after.max(backoff));
        (delay <= self.max_wait.max(self.max_delay)).then_some(delay)
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum StreamEvent {
    Delta(Delta),
    /// The request failed and will be sent again. What arrived so far is void.
    Retry {
        attempt: u32,
        max: u32,
        delay: Duration,
        error: String,
    },
}

/// Streams a reply, and sends the request again after a temporary failure.
pub async fn stream_with_retries(
    provider: &dyn Provider,
    request: &Request,
    policy: &RetryPolicy,
    events: &mut (dyn FnMut(StreamEvent) + Send),
) -> Result<AssistantMessage, ProviderError> {
    let mut attempt = 0;
    loop {
        let mut sink = |delta| events(StreamEvent::Delta(delta));
        let mut error = match provider.stream(request, &mut sink).await {
            Ok(message) => return Ok(message),
            Err(error) => error,
        };
        let Some(delay) = policy.delay(attempt, &error) else {
            if let Some(wait) = error.retry_after.filter(|wait| *wait > policy.max_wait) {
                let wait = format_duration(wait);
                error.message.push_str(&format!(" The provider asks to wait {wait}."));
            }
            if error.kind == ErrorKind::NotFound {
                let Model { provider, .. } = &*request.model;
                let hint = format!(
                    " (asked for {}; `vh models {provider}` lists the models that vh knows)",
                    request.model.full_name()
                );
                error.message.push_str(&hint);
            }
            return Err(error);
        };
        attempt += 1;
        events(StreamEvent::Retry { attempt, max: policy.max, delay, error: error.to_string() });
        tokio::time::sleep(delay).await;
    }
}

/// How a provider differs from OpenAI's own API.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Quirks {
    /// Send the model's output limit in this field. Without it the provider's default applies,
    /// which some providers set too low for an agent.
    pub max_tokens_field: Option<&'static str>,
    pub reasoning: ReasoningStyle,
    /// Accepts `role: "developer"`.
    pub developer_role: bool,
}

/// How a Chat Completions request asks for reasoning.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ReasoningStyle {
    /// `reasoning_effort: "high"`
    #[default]
    Effort,
    /// `thinking: {type: "enabled"}`, plus the effort where there is one.
    Thinking,
    /// `reasoning: {effort: "high"}`
    Nested,
}

/// Where a provider is and how to talk to it.
#[derive(Debug, Clone)]
pub struct Endpoint {
    pub name: String,
    pub api: Api,
    pub base_url: String,
    /// The environment variable with the key.
    pub key_env: Option<&'static str>,
    pub key: Option<String>,
    pub headers: BTreeMap<String, String>,
    pub quirks: Quirks,
    /// Runs on this machine or takes no key.
    pub keyless: bool,
}

struct Preset {
    name: &'static str,
    api: Api,
    base_url: &'static str,
    key_env: Option<&'static str>,
    quirks: Quirks,
}

const PLAIN: Quirks =
    Quirks { max_tokens_field: None, reasoning: ReasoningStyle::Effort, developer_role: false };

const LIMITED: Quirks = Quirks {
    max_tokens_field: Some("max_tokens"),
    reasoning: ReasoningStyle::Thinking,
    developer_role: false,
};

#[rustfmt::skip]
const PRESETS: &[Preset] = &[
    Preset { name: "openai", api: Api::Responses, base_url: "https://api.openai.com/v1", key_env: Some("OPENAI_API_KEY"), quirks: Quirks { developer_role: true, ..PLAIN } },
    Preset { name: "xai", api: Api::Responses, base_url: "https://api.x.ai/v1", key_env: Some("XAI_API_KEY"), quirks: PLAIN },
    Preset { name: "openrouter", api: Api::Chat, base_url: "https://openrouter.ai/api/v1", key_env: Some("OPENROUTER_API_KEY"), quirks: Quirks { reasoning: ReasoningStyle::Nested, ..PLAIN } },
    Preset { name: "google", api: Api::Chat, base_url: "https://generativelanguage.googleapis.com/v1beta/openai", key_env: Some("GEMINI_API_KEY"), quirks: PLAIN },
    Preset { name: "deepseek", api: Api::Chat, base_url: "https://api.deepseek.com", key_env: Some("DEEPSEEK_API_KEY"), quirks: LIMITED },
    Preset { name: "mistral", api: Api::Chat, base_url: "https://api.mistral.ai/v1", key_env: Some("MISTRAL_API_KEY"), quirks: PLAIN },
    Preset { name: "groq", api: Api::Chat, base_url: "https://api.groq.com/openai/v1", key_env: Some("GROQ_API_KEY"), quirks: PLAIN },
    Preset { name: "cerebras", api: Api::Chat, base_url: "https://api.cerebras.ai/v1", key_env: Some("CEREBRAS_API_KEY"), quirks: PLAIN },
    Preset { name: "moonshotai", api: Api::Chat, base_url: "https://api.moonshot.ai/v1", key_env: Some("MOONSHOT_API_KEY"), quirks: LIMITED },
    Preset { name: "zai", api: Api::Chat, base_url: "https://api.z.ai/api/coding/paas/v4", key_env: Some("ZAI_API_KEY"), quirks: LIMITED },
    Preset { name: "ollama", api: Api::Chat, base_url: "http://localhost:11434/v1", key_env: None, quirks: PLAIN },
    Preset { name: "lmstudio", api: Api::Chat, base_url: "http://localhost:1234/v1", key_env: None, quirks: PLAIN },
    Preset { name: "llamacpp", api: Api::Chat, base_url: "http://localhost:8080/v1", key_env: None, quirks: PLAIN },
];

impl Endpoint {
    fn preset(preset: &Preset) -> Self {
        Self {
            name: preset.name.into(),
            api: preset.api,
            base_url: preset.base_url.into(),
            key_env: preset.key_env,
            key: None,
            headers: BTreeMap::new(),
            quirks: preset.quirks,
            keyless: preset.key_env.is_none(),
        }
    }

    fn apply(&mut self, config: &ProviderConfig) {
        match config.api.as_deref() {
            Some("anthropic") => self.api = Api::Anthropic,
            Some("openai" | "openai-chat") => self.api = Api::Chat,
            Some("openai-responses") => self.api = Api::Responses,
            _ => {}
        }
        if let Some(url) = &config.base_url {
            self.base_url = expand_env(url).trim_end_matches('/').to_owned();
        }
        if let Some(key) = &config.api_key {
            self.key = Some(expand_env(key)).filter(|key| !key.is_empty());
        }
        for (name, value) in &config.headers {
            self.headers.insert(name.clone(), expand_env(value));
        }
    }

    pub fn api_key(&self) -> Option<String> {
        self.key.clone().or_else(|| {
            let key = std::env::var(self.key_env?).ok()?;
            Some(key.trim().to_owned()).filter(|key| !key.is_empty())
        })
    }

    /// Whether a request has a chance: there is a key, or none is needed.
    pub fn is_ready(&self) -> bool {
        self.keyless || !self.headers.is_empty() || self.api_key().is_some()
    }
}

/// The providers and models that this run can use.
pub struct Registry {
    pub catalog: Catalog,
    endpoints: BTreeMap<String, Endpoint>,
    options: anthropic::Options,
    open: Mutex<HashMap<String, Arc<dyn Provider>>>,
    /// The names of those that did not come from the settings.
    given: Mutex<HashSet<String>>,
}

impl fmt::Debug for Registry {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Registry").field("endpoints", &self.endpoints.keys()).finish()
    }
}

impl Registry {
    pub fn new(settings: &Settings) -> Self {
        let mut endpoints: BTreeMap<String, Endpoint> = PRESETS
            .iter()
            .map(|preset| (preset.name.to_owned(), Endpoint::preset(preset)))
            .collect();
        endpoints.insert(
            "anthropic".into(),
            Endpoint {
                name: "anthropic".into(),
                api: Api::Anthropic,
                // The SDK knows its own address and environment variables.
                base_url: String::new(),
                key_env: None,
                key: None,
                headers: BTreeMap::new(),
                quirks: Quirks::default(),
                keyless: false,
            },
        );
        for (name, config) in &settings.providers {
            let endpoint = endpoints.entry(name.clone()).or_insert_with(|| Endpoint {
                name: name.clone(),
                api: Api::Chat,
                base_url: String::new(),
                key_env: None,
                key: None,
                headers: BTreeMap::new(),
                quirks: PLAIN,
                keyless: config.api_key.is_none(),
            });
            endpoint.apply(config);
        }
        Self {
            catalog: Catalog::new(settings),
            endpoints,
            options: anthropic::Options {
                long_cache: settings.cache_ttl == Some(CacheTtl::OneHour),
                fallbacks: settings.fallbacks.unwrap_or(true),
            },
            open: Mutex::default(),
            given: Mutex::default(),
        }
    }

    /// Uses `provider` under this name instead of a real one.
    pub fn insert(&self, name: &str, provider: Arc<dyn Provider>) {
        lock(&self.given).insert(name.to_owned());
        lock(&self.open).insert(name.to_owned(), provider);
    }

    pub fn endpoints(&self) -> impl Iterator<Item = &Endpoint> {
        self.endpoints.values()
    }

    pub fn is_provider(&self, name: &str) -> bool {
        self.endpoints.contains_key(name) || lock(&self.given).contains(name)
    }

    /// Whether the provider has credentials, as far as can be told without asking it.
    pub fn is_ready(&self, name: &str) -> bool {
        if lock(&self.given).contains(name) {
            return true;
        }
        match self.endpoints.get(name) {
            Some(endpoint) if name == "anthropic" => {
                endpoint.is_ready() || anthropic::has_credentials()
            }
            Some(endpoint) => endpoint.is_ready(),
            None => false,
        }
    }

    /// What a provider lacks and how to get it, or nothing if it is ready.
    pub fn missing(&self, name: &str) -> Option<String> {
        if self.is_ready(name) {
            return None;
        }
        let help = match self.endpoints.get(name).map(|endpoint| endpoint.key_env) {
            _ if name == "anthropic" => anthropic::LOGIN_HELP.to_owned(),
            Some(Some(variable)) => format!("Set {variable}."),
            Some(None) => format!(
                "The setting `providers.{name}.apiKey` is missing, or the variable in it is not set."
            ),
            None => "The settings do not describe it.".to_owned(),
        };
        let others = self.endpoints.values().filter(|endpoint| {
            !endpoint.keyless && endpoint.name != name && self.is_ready(&endpoint.name)
        });
        let others = others.map(|endpoint| endpoint.name.as_str()).collect::<Vec<_>>().join(", ");
        let others = match others.as_str() {
            "" => String::new(),
            names => format!(" The models of {names} would work; `vh models` lists them."),
        };
        Some(format!("There are no credentials for {name}. {help}{others}"))
    }

    pub fn resolve(&self, query: &str) -> Result<(Arc<Model>, Option<Effort>), String> {
        self.catalog.resolve(
            query,
            |provider| self.is_provider(provider),
            |provider| self.is_ready(provider),
        )
    }

    pub fn provider(&self, name: &str) -> Result<Arc<dyn Provider>, ProviderError> {
        let mut open = lock(&self.open);
        if let Some(provider) = open.get(name) {
            return Ok(provider.clone());
        }
        let endpoint = self.endpoints.get(name).ok_or_else(|| {
            ProviderError::new(
                ErrorKind::NotFound,
                format!("there is no provider \"{name}\" in the settings"),
            )
        })?;
        if endpoint.api != Api::Anthropic && endpoint.base_url.is_empty() {
            return Err(ProviderError::new(
                ErrorKind::NotFound,
                format!("the provider \"{name}\" has no baseUrl in the settings"),
            ));
        }
        let provider: Arc<dyn Provider> = match endpoint.api {
            Api::Anthropic => Arc::new(anthropic::Anthropic::new(endpoint.clone(), self.options)),
            Api::Chat | Api::Responses => Arc::new(openai::OpenAi::new(endpoint.clone())),
        };
        open.insert(name.to_owned(), provider.clone());
        Ok(provider)
    }
}

/// Whether an error message says that the conversation is too long. Every provider words it
/// differently, and most use a plain 400.
pub(crate) fn says_too_long(message: &str) -> bool {
    use std::sync::LazyLock;

    use regex::RegexSet;

    static TOO_LONG: LazyLock<RegexSet> = LazyLock::new(|| {
        RegexSet::new([
            r"(?i)prompt is too long",
            r"(?i)request_too_large",
            r"(?i)exceeds the (context window|available context size)",
            r"(?i)exceeds (the )?(model'?s )?maximum context length",
            r"(?i)input token count.*exceeds the maximum",
            r"(?i)maximum (prompt|context) length is \d+",
            r"(?i)reduce the length of the messages",
            r"(?i)exceeds (the )?maximum allowed input length",
            r"(?i)longer than the model'?s context length",
            r"(?i)greater than the context length",
            r"(?i)context window exceeds limit",
            r"(?i)exceeded model token limit",
            r"(?i)too large for model with \d+ maximum context length",
            r"(?i)prompt too long",
            r"(?i)context[_ ]length[_ ]exceeded",
        ])
        .expect("the patterns are valid")
    });
    TOO_LONG.is_match(message)
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicU32, Ordering};

    use super::*;

    fn error(kind: ErrorKind) -> ProviderError {
        ProviderError::new(kind, "no")
    }

    struct Flaky {
        failures: u32,
        kind: ErrorKind,
        calls: AtomicU32,
    }

    #[async_trait]
    impl Provider for Flaky {
        async fn stream(
            &self,
            _: &Request,
            sink: Sink<'_>,
        ) -> Result<AssistantMessage, ProviderError> {
            sink(Delta::Text("partial".into()));
            if self.calls.fetch_add(1, Ordering::Relaxed) < self.failures {
                return Err(error(self.kind));
            }
            Ok(AssistantMessage::default())
        }
    }

    async fn run(failures: u32, kind: ErrorKind) -> (bool, u32, usize) {
        let provider = Flaky { failures, kind, calls: AtomicU32::new(0) };
        let request = Request {
            model: Arc::new(Model::unknown("x", "y")),
            prefix: Arc::default(),
            messages: Vec::new(),
            effort: None,
            conversation: String::new(),
        };
        let policy =
            RetryPolicy { max: 3, first_delay: Duration::from_millis(1), ..RetryPolicy::default() };
        let mut retries = 0;
        let mut count = |event| retries += usize::from(matches!(event, StreamEvent::Retry { .. }));
        let result = stream_with_retries(&provider, &request, &policy, &mut count).await;
        (result.is_ok(), provider.calls.into_inner(), retries)
    }

    #[tokio::test]
    async fn retries_only_temporary_failures() {
        assert_eq!(run(2, ErrorKind::Overloaded).await, (true, 3, 2));
        assert_eq!(run(9, ErrorKind::Network).await, (false, 4, 3));
        assert_eq!(run(1, ErrorKind::Invalid).await, (false, 1, 0));
        assert_eq!(run(1, ErrorKind::Billing).await, (false, 1, 0));
    }

    #[test]
    fn waits_as_long_as_the_provider_asks_within_reason() {
        let policy = RetryPolicy::default();
        let mut limited = error(ErrorKind::RateLimit);
        let delay = policy.delay(0, &limited).unwrap();
        assert!(delay <= Duration::from_secs(1) && delay >= Duration::from_millis(750));
        assert!(policy.delay(7, &limited).unwrap() <= Duration::from_secs(32));
        limited.retry_after = Some(Duration::from_secs(20));
        assert_eq!(policy.delay(0, &limited), Some(Duration::from_secs(20)));
        limited.retry_after = Some(Duration::from_secs(3600));
        assert_eq!(policy.delay(0, &limited), None);
    }

    #[test]
    fn recognizes_a_full_context() {
        for text in [
            "prompt is too long: 213462 tokens > 200000 maximum",
            "Your input exceeds the context window of this model",
            "This endpoint's maximum context length is 131072 tokens. However, you requested",
            "This model's maximum prompt length is 131072 but the request contains 537812 tokens",
        ] {
            assert!(says_too_long(text), "{text}");
        }
        assert!(!says_too_long("max_tokens: 200000 > 128000"));
    }

    #[test]
    fn a_provider_without_a_key_stays_without_one() {
        let registry = Registry::new(&Settings::default());
        // Asking for it, for a request that then fails, changes nothing.
        let before = registry.is_ready("groq");
        assert!(registry.provider("groq").is_ok());
        assert_eq!(registry.is_ready("groq"), before);
        registry.insert(
            "fake",
            Arc::new(Flaky { failures: 0, kind: ErrorKind::Network, calls: AtomicU32::new(0) }),
        );
        assert!(registry.is_provider("fake") && registry.is_ready("fake"));
    }

    #[test]
    fn settings_configure_providers() {
        let settings: Settings = serde_json::from_value(serde_json::json!({"providers": {
            "mine": {"baseUrl": "http://localhost:9/v1/", "models": [{"id": "m"}]},
            "keyed": {"baseUrl": "http://x", "apiKey": "$VH_NO_SUCH_KEY"},
            "openai": {"apiKey": "k", "api": "openai-chat"},
        }}))
        .unwrap();
        let registry = Registry::new(&settings);
        assert!(
            registry.is_ready("mine") && !registry.is_ready("keyed") && registry.is_ready("openai")
        );
        assert_eq!(registry.endpoints["mine"].base_url, "http://localhost:9/v1");
        assert_eq!(registry.endpoints["openai"].api, Api::Chat);
        assert_eq!(registry.resolve("mine/m").unwrap().0.full_name(), "mine/m");
        assert!(registry.provider("mine").is_ok());
        assert!(registry.provider("nope").is_err());
    }
}
