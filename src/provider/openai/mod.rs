//! OpenAI and the many providers that copy its API: Chat Completions and Responses.

mod chat;
mod responses;

use std::{sync::Mutex, time::Duration};

use async_trait::async_trait;
use serde_json::{Value, json};

use super::{
    Endpoint, ErrorKind, Provider, ProviderError, Request, Sink, SseDecoder,
    anthropic::INVALID_JSON, says_too_long,
};
use crate::{
    types::{Api, AssistantMessage},
    util::{ellipsize, lock},
};

/// What a request may contain. A field that a provider rejects is left out from then on.
#[derive(Debug, Clone, Copy)]
struct Features {
    reasoning: bool,
    usage_in_stream: bool,
}

pub struct OpenAi {
    endpoint: Endpoint,
    http: Mutex<Option<reqwest::Client>>,
    features: Mutex<Features>,
}

impl OpenAi {
    pub fn new(endpoint: Endpoint) -> Self {
        Self {
            endpoint,
            http: Mutex::default(),
            features: Mutex::new(Features { reasoning: true, usage_in_stream: true }),
        }
    }

    fn http(&self) -> Result<reqwest::Client, ProviderError> {
        let mut http = lock(&self.http);
        if let Some(client) = &*http {
            return Ok(client.clone());
        }
        let client = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(15))
            // Some providers send nothing at all while the model thinks.
            .read_timeout(Duration::from_secs(600))
            .build()
            .map_err(|error| network_error(&error))?;
        *http = Some(client.clone());
        Ok(client)
    }

    async fn send(
        &self,
        path: &str,
        body: &Value,
        reply: &mut (dyn Assemble + Send),
        sink: Sink<'_>,
    ) -> Result<(), ProviderError> {
        let endpoint = &self.endpoint;
        let mut call = self.http()?.post(format!("{}/{path}", endpoint.base_url)).json(body);
        match endpoint.api_key() {
            Some(key) => call = call.bearer_auth(key),
            None if !endpoint.is_ready() => {
                let name = &endpoint.name;
                let fix = endpoint.key_env.map_or_else(
                    || format!("Set providers.{name}.apiKey in the settings."),
                    |variable| {
                        format!("Set {variable}, or providers.{name}.apiKey in the settings.")
                    },
                );
                return Err(ProviderError::new(
                    ErrorKind::Auth,
                    format!("There is no API key for {name}. {fix}"),
                ));
            }
            None => {}
        }
        for (name, value) in &endpoint.headers {
            call = call.header(name, value);
        }
        let mut response = call.send().await.map_err(|error| network_error(&error))?;
        if !response.status().is_success() {
            return Err(status_error(response).await);
        }
        let mut decoder = SseDecoder::default();
        while let Some(chunk) = response.chunk().await.map_err(|error| network_error(&error))? {
            for data in decoder.push(&chunk) {
                reply.event(&data, sink)?;
            }
        }
        if let Some(data) = decoder.finish() {
            reply.event(&data, sink)?;
        }
        if reply.is_complete() {
            Ok(())
        } else {
            Err(ProviderError::new(
                ErrorKind::Network,
                "the connection closed in the middle of the reply",
            ))
        }
    }
}

/// Puts a reply together from the events of a stream.
trait Assemble {
    fn event(&mut self, data: &str, sink: Sink<'_>) -> Result<(), ProviderError>;
    fn is_complete(&self) -> bool;
}

#[async_trait]
impl Provider for OpenAi {
    async fn stream(
        &self,
        request: &Request,
        sink: Sink<'_>,
    ) -> Result<AssistantMessage, ProviderError> {
        loop {
            let features = *lock(&self.features);
            let result = if self.endpoint.api == Api::Responses {
                let body = responses::render(request, &self.endpoint, features);
                let mut reply = responses::Reply::default();
                self.send("responses", &body, &mut reply, sink)
                    .await
                    .map(|()| reply.finish(request))
            } else {
                let body = chat::render(request, &self.endpoint, features);
                let mut reply = chat::Reply::default();
                self.send("chat/completions", &body, &mut reply, sink)
                    .await
                    .map(|()| reply.finish(request))
            };
            let error = match result {
                Ok(message) => return Ok(message),
                Err(error) => error,
            };
            if error.kind != ErrorKind::Invalid {
                return Err(error);
            }
            // Each round leaves one more field out, so this ends.
            let text = error.message.to_lowercase();
            if features.usage_in_stream && text.contains("stream_options") {
                lock(&self.features).usage_in_stream = false;
            } else if features.reasoning
                && (text.contains("reasoning") || text.contains("thinking"))
            {
                lock(&self.features).reasoning = false;
                sink(super::Delta::Notice(format!(
                    "{} does not accept the reasoning setting, so it is left out. ({})",
                    self.endpoint.name, error.message
                )));
            } else {
                return Err(error);
            }
        }
    }
}

/// Parses the input of a tool call. Text that is not a JSON object is kept, so that the model can
/// be told what was wrong.
fn parse_input(text: &str) -> Value {
    if text.trim().is_empty() {
        return json!({});
    }
    match serde_json::from_str::<Value>(text) {
        Ok(input) if input.is_object() => input,
        _ => json!({ INVALID_JSON: text }),
    }
}

/// The JSON text of a call's input for the wire.
fn input_text(input: &Value) -> String {
    match input.get(INVALID_JSON).and_then(Value::as_str) {
        Some(text) => json!({ INVALID_JSON: text }).to_string(),
        None => input.to_string(),
    }
}

fn data_url(source: &crate::types::ImageSource) -> String {
    format!("data:{};base64,{}", source.media_type, source.data)
}

fn network_error(error: &reqwest::Error) -> ProviderError {
    let kind = if error.is_timeout() {
        ErrorKind::Timeout
    } else if error.is_builder() {
        ErrorKind::Invalid
    } else {
        ErrorKind::Network
    };
    let mut text = error.to_string();
    let mut cause = std::error::Error::source(error);
    while let Some(error) = cause {
        text = format!("{text}: {error}");
        cause = error.source();
    }
    ProviderError::new(kind, text)
}

async fn status_error(response: reqwest::Response) -> ProviderError {
    let status = response.status().as_u16();
    let header = |name: &str| response.headers().get(name)?.to_str().ok().map(str::to_owned);
    let request_id = header("x-request-id");
    let seconds = |name: &str, unit: f64| {
        let value: f64 = header(name)?.parse().ok()?;
        (value.is_finite() && value >= 0.0)
            .then(|| Duration::from_secs_f64((value * unit).min(1e6)))
    };
    let retry_after = seconds("retry-after-ms", 0.001).or_else(|| seconds("retry-after", 1.0));
    let body = response.text().await.unwrap_or_default();
    let mut error = body_error(status, &body);
    error.retry_after = retry_after;
    error.request_id = request_id;
    error
}

/// Reads the error out of a response body or a stream event.
fn body_error(status: u16, body: &str) -> ProviderError {
    let json: Value = serde_json::from_str(body).unwrap_or_default();
    // Google wraps it in a list.
    let json = json.get(0).cloned().unwrap_or(json);
    let error = json.get("error").unwrap_or(&json);
    let code = ["code", "type", "status"]
        .iter()
        .find_map(|key| error.get(*key).and_then(Value::as_str))
        .unwrap_or("");
    let message = error
        .get("message")
        .and_then(Value::as_str)
        .or_else(|| error.as_str())
        .map_or_else(|| ellipsize(body.trim(), 500), str::to_owned);
    let mut kind = classify(status, code, &message);
    // OpenRouter passes on what the actual provider said.
    let detail = error.pointer("/metadata/raw").and_then(Value::as_str);
    let message = match detail {
        Some(detail) => {
            if says_too_long(detail) {
                kind = ErrorKind::ContextTooLong;
            }
            format!("{message}: {}", ellipsize(detail, 500))
        }
        None if message.is_empty() => format!("HTTP status {status}"),
        None => message,
    };
    ProviderError::new(kind, message)
}

fn classify(status: u16, code: &str, message: &str) -> ErrorKind {
    if matches!(code, "insufficient_quota" | "billing_hard_limit_reached") {
        return ErrorKind::Billing;
    }
    if status != 429 && (says_too_long(message) || code == "context_length_exceeded") {
        return ErrorKind::ContextTooLong;
    }
    match status {
        401 | 403 => ErrorKind::Auth,
        402 => ErrorKind::Billing,
        404 => ErrorKind::NotFound,
        408 | 504 => ErrorKind::Timeout,
        413 => ErrorKind::ContextTooLong,
        429 => ErrorKind::RateLimit,
        503 | 529 => ErrorKind::Overloaded,
        409 | 500..=599 => ErrorKind::Server,
        400..=499 => ErrorKind::Invalid,
        // An error inside a stream has no status.
        _ => match code {
            "rate_limit_exceeded" | "rate_limit_error" => ErrorKind::RateLimit,
            "invalid_request_error" | "invalid_prompt" | "invalid_image" => ErrorKind::Invalid,
            code if code.contains("overloaded") => ErrorKind::Overloaded,
            _ => ErrorKind::Server,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn errors_are_classified() {
        let kind = |status, body: &str| body_error(status, body).kind;
        let openai = r#"{"error":{"message":"You exceeded your current quota","code":"insufficient_quota"}}"#;
        assert_eq!(kind(429, openai), ErrorKind::Billing);
        assert_eq!(kind(429, r#"{"error":{"message":"slow down"}}"#), ErrorKind::RateLimit);
        assert_eq!(
            kind(
                400,
                r#"{"error":{"message":"maximum context length is 1000 tokens","code":"x"}}"#
            ),
            ErrorKind::ContextTooLong
        );
        let google =
            r#"[{"error":{"code":400,"message":"API key not valid","status":"INVALID_ARGUMENT"}}]"#;
        assert_eq!(body_error(400, google).message, "API key not valid");
        assert_eq!(kind(502, "<html>"), ErrorKind::Server);
        assert_eq!(body_error(500, "").message, "HTTP status 500");
        assert_eq!(body_error(400, r#"{"error":"plain"}"#).message, "plain");
        let stream = r#"{"error":{"code":"rate_limit_exceeded","message":"x"}}"#;
        assert_eq!(kind(0, stream), ErrorKind::RateLimit);
    }

    #[test]
    fn input_that_is_not_json_is_kept() {
        assert_eq!(parse_input(""), json!({}));
        assert_eq!(parse_input(r#"{"a":1}"#), json!({"a": 1}));
        assert_eq!(parse_input(r#"{"a":"#), json!({"INVALID_JSON": "{\"a\":"}));
        assert_eq!(parse_input("[1]"), json!({"INVALID_JSON": "[1]"}));
    }
}
