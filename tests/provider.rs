//! The Claude provider against the mock API: history, retries, refusals and cut-off replies.

mod support;

use std::{sync::Arc, time::Duration};

use serde_json::json;
use support::{MockApi, Reply, call, text, web_search};
use vocs_harness::{
    config::Settings,
    provider::{
        Delta, ErrorKind, Provider, ProviderError, Registry, Request, RetryPolicy, StreamEvent,
        stream_with_retries,
    },
    session::Prefix,
    types::{AssistantMessage, Effort, Message, ResultContent, StopReason, ToolResult, ToolSpec},
};

struct Chat {
    provider: Arc<dyn Provider>,
    request: Request,
    events: Vec<StreamEvent>,
}

impl Chat {
    fn new(api: &MockApi, model: &str) -> Self {
        let settings: Settings = serde_json::from_value(api.settings()).unwrap();
        let registry = Registry::new(&settings);
        let (model, _) = registry.resolve(model).unwrap();
        let tool = ToolSpec {
            name: "read".into(),
            description: "Reads a file.".into(),
            input_schema: json!({"type": "object", "properties": {"path": {"type": "string"}}}),
        };
        Self {
            provider: registry.provider("anthropic").unwrap(),
            request: Request {
                model,
                prefix: Arc::new(Prefix {
                    system: "You help.".into(),
                    tools: vec![tool],
                    effort: Some(Effort::Medium),
                    ..Default::default()
                }),
                messages: vec![Message::user("start")],
                effort: Some(Effort::Medium),
                conversation: "c".into(),
            },
            events: Vec::new(),
        }
    }

    async fn turn(&mut self) -> Result<AssistantMessage, ProviderError> {
        let policy = RetryPolicy {
            max: 3,
            first_delay: Duration::from_millis(5),
            max_delay: Duration::from_millis(20),
            ..Default::default()
        };
        let mut collect = |event| self.events.push(event);
        let result =
            stream_with_retries(&*self.provider, &self.request, &policy, &mut collect).await;
        if let Ok(message) = &result {
            self.request.messages.push(Message::Assistant(message.clone()));
            let results: Vec<ToolResult> = message
                .tool_calls()
                .into_iter()
                .map(|call| ToolResult {
                    tool_use_id: call.id,
                    tool_name: call.name,
                    content: vec![ResultContent::text("contents")],
                    is_error: false,
                    details: None,
                })
                .collect();
            if !results.is_empty() {
                self.request.messages.push(Message::ToolResults { results });
            }
        }
        result
    }

    /// The text that a front end shows: retries make what came before them void.
    fn shown(&self) -> String {
        let mut shown = String::new();
        for event in &self.events {
            match event {
                StreamEvent::Delta(Delta::Text(text)) => shown.push_str(text),
                StreamEvent::Retry { .. } => shown.clear(),
                _ => {}
            }
        }
        shown
    }

    fn notices(&self) -> Vec<String> {
        let notices = self.events.iter().filter_map(|event| match event {
            StreamEvent::Delta(Delta::Notice(notice)) => Some(notice.clone()),
            _ => None,
        });
        notices.collect()
    }
}

#[tokio::test]
async fn history_is_replayed_unchanged_and_cached() {
    let api = MockApi::scripted([
        Reply::call("read", json!({"path": "a", "limit": 2.50})),
        Reply::new([text("Reading more."), call("read", json!({"z": 1, "a": {"b": null}}))]),
        Reply::text("done"),
        Reply::text("again"),
        Reply::text("last"),
    ])
    .await;
    let mut chat = Chat::new(&api, "opus");
    assert_eq!(chat.turn().await.unwrap().stop_reason, StopReason::ToolUse);
    chat.request.messages.push(Message::note("A background job ended."));
    chat.turn().await.unwrap();
    chat.turn().await.unwrap();
    chat.request.messages.push(Message::Effort { level: Effort::High });
    chat.request.effort = Some(Effort::High);
    chat.request.messages.push(Message::user("more"));
    chat.request.messages.push(Message::note("The mode changed."));
    chat.turn().await.unwrap();
    chat.request.messages.push(Message::user("and more"));
    let last = chat.turn().await.unwrap();

    assert_eq!(api.problems(), Vec::<String>::new());
    let calls = api.calls();
    assert!(calls[1].transcript().contains("system: The app you run in reports"));
    assert!(calls[3].body.to_string().contains(r#""output_config":{"effort":"high"}"#));
    // Everything but the newest message came from the cache.
    assert!(last.usage.cache_read > last.usage.cache_write, "{:?}", last.usage);
    assert!(last.usage.cost > 0.0);
}

#[tokio::test]
async fn temporary_failures_are_retried_and_partial_output_is_void() {
    let api = MockApi::scripted([
        Reply::overloaded(),
        Reply::CutOff(vec![text("half an answer that never"), text("ends")]),
        Reply::Error {
            status: 429,
            kind: "rate_limit_error",
            message: "Slow down".into(),
            retry_after: Some(0),
        },
        Reply::text("the answer"),
    ])
    .await;
    let mut chat = Chat::new(&api, "opus");
    let message = chat.turn().await.unwrap();
    assert_eq!(message.text(), "the answer");
    assert_eq!(chat.shown(), "the answer");
    assert_eq!(api.calls().len(), 4);
    let retries = chat.events.iter().filter(|event| matches!(event, StreamEvent::Retry { .. }));
    assert_eq!(retries.count(), 3);
}

#[tokio::test]
async fn permanent_failures_are_reported_at_once() {
    let api = MockApi::scripted([Reply::error(401, "authentication_error", "invalid key")]).await;
    let error = Chat::new(&api, "opus").turn().await.unwrap_err();
    assert_eq!(error.kind, ErrorKind::Auth);
    assert!(error.message.contains("invalid key"), "{error}");
    assert!(error.request_id.is_some());

    let api = MockApi::scripted([Reply::too_long()]).await;
    let error = Chat::new(&api, "opus").turn().await.unwrap_err();
    assert_eq!(error.kind, ErrorKind::ContextTooLong);
}

#[tokio::test]
async fn a_refusal_gives_its_reason() {
    let api = MockApi::scripted([Reply::refusal(vec![])]).await;
    let message = Chat::new(&api, "opus").turn().await.unwrap();
    assert_eq!(message.stop_reason, StopReason::Refusal);
    assert_eq!(message.detail.as_deref(), Some("This looks risky (category: cyber)"));
}

#[tokio::test]
async fn broken_tool_input_is_marked() {
    let broken = json!(r#"{"path": "a"#);
    let api = MockApi::scripted([Reply::ending(vec![call("read", broken)], "max_tokens")]).await;
    let message = Chat::new(&api, "opus").turn().await.unwrap();
    assert_eq!(message.stop_reason, StopReason::MaxTokens);
    assert_eq!(message.tool_calls()[0].input, json!({"INVALID_JSON": r#"{"path": "a"#}));
}

#[tokio::test]
async fn features_that_a_gateway_rejects_are_switched_off() {
    let mut first = true;
    let api = MockApi::start(move |call| {
        if std::mem::take(&mut first) {
            assert_eq!(call.body["fallbacks"], "default");
            return Reply::error(
                400,
                "invalid_request_error",
                "fallbacks: Extra inputs are not permitted",
            );
        }
        assert!(call.body.get("fallbacks").is_none());
        Reply::text("ok")
    })
    .await;
    let mut chat = Chat::new(&api, "opus");
    assert_eq!(chat.turn().await.unwrap().text(), "ok");
    assert_eq!(chat.notices().len(), 1, "{:?}", chat.notices());
}

#[tokio::test]
async fn a_container_is_used_as_long_as_it_exists() {
    let paused = |id: &str, hours| {
        let [search, found] = web_search("serde");
        let first = Reply::ending(vec![search], "pause_turn").in_container(id, hours);
        [first, Reply::new([found, text("done")])]
    };
    let gone = "container: Container `c_1` was not found.";
    let [a, b] = paused("c_1", 1);
    let [c, d] = paused("c_2", -1);
    let error = Reply::error(400, "invalid_request_error", gone);
    let api = MockApi::scripted([a, error, b, Reply::text("more"), c, d]).await;
    let mut chat = Chat::new(&api, "opus");
    chat.turn().await.unwrap();
    assert_eq!(chat.turn().await.unwrap().text(), "done");
    for prompt in ["go on", "search again"] {
        chat.request.messages.push(Message::user(prompt));
        chat.turn().await.unwrap();
    }
    chat.turn().await.unwrap();
    let sent: Vec<_> = api.calls().iter().map(|call| call.body["container"].clone()).collect();
    // The second one was over before it could be used again.
    assert_eq!(json!(sent), json!([null, "c_1", null, null, null, null]));
    assert_eq!(api.problems(), Vec::<String>::new());
}

#[tokio::test]
async fn a_changed_history_is_noticed() {
    let api =
        MockApi::scripted([Reply::text("one"), Reply::text("two"), Reply::text("three")]).await;
    let mut chat = Chat::new(&api, "opus");
    chat.turn().await.unwrap();
    chat.request.messages[0] = Message::user("something else");
    chat.request.messages.push(Message::user("go on"));
    assert_eq!(chat.turn().await.unwrap().text(), "two");
    assert_eq!(api.problems(), ["request 2 changed its history"]);
    assert!(chat.notices()[0].contains("no longer matches"), "{:?}", chat.notices());
}

#[tokio::test]
async fn another_model_can_continue_the_conversation() {
    let api =
        MockApi::scripted([Reply::call("read", json!({"path": "a"})), Reply::text("two")]).await;
    let mut chat = Chat::new(&api, "opus");
    chat.turn().await.unwrap();
    chat.request.model = Chat::new(&api, "sonnet").request.model;
    assert_eq!(chat.turn().await.unwrap().text(), "two");
    assert_eq!(api.problems(), Vec::<String>::new());
    assert!(chat.notices().is_empty(), "{:?}", chat.notices());
}

/// Waits for something that takes a moment.
async fn until(is_so: impl Fn() -> bool, problem: &str) {
    for _ in 0..1000 {
        if is_so() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("{problem}");
}

#[tokio::test]
async fn dropping_the_future_ends_the_request() {
    let api = MockApi::scripted([Reply::Hang(vec![text("thinking about it")])]).await;
    let mut chat = Chat::new(&api, "opus");
    tokio::select! {
        _ = chat.turn() => panic!("it ended by itself"),
        () = until(|| api.calls().len() == 1, "no request came") => {}
    }
    until(|| api.disconnects() == 1, "the connection is still open").await;
}
