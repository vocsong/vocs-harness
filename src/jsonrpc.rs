//! JSON-RPC 2.0 with one message per line. ACP clients, MCP servers and extensions speak it.

use std::{
    collections::HashMap,
    future::{Future, poll_fn},
    io::Write as _,
    panic::AssertUnwindSafe,
    pin::Pin,
    process::Stdio,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    task::{Context, Poll, Waker},
    time::Duration,
};

use async_trait::async_trait;
use futures_util::FutureExt;
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::{Value, json};
use tokio::{
    io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader},
    process::Command,
    sync::{mpsc, oneshot},
    task::AbortHandle,
};
use tokio_util::sync::CancellationToken;

use crate::{
    proc::Tree,
    util::{first_line, lock},
};

pub const PARSE_ERROR: i64 = -32700;
pub const METHOD_NOT_FOUND: i64 = -32601;
pub const INVALID_PARAMS: i64 = -32602;
pub const INTERNAL_ERROR: i64 = -32603;
const CANCELLED: i64 = -32800;
/// How long requests may take after the end of the input.
const FINISH: Duration = Duration::from_secs(2);
/// Never sent: the other side went away before it answered.
const CLOSED: i64 = 0;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, thiserror::Error)]
#[error("{message}")]
pub struct RpcError {
    pub code: i64,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data: Option<Value>,
}

impl RpcError {
    pub fn new(code: i64, message: impl Into<String>) -> Self {
        Self { code, message: message.into(), data: None }
    }

    pub fn internal(message: impl Into<String>) -> Self {
        Self::new(INTERNAL_ERROR, message)
    }

    pub fn invalid(message: impl Into<String>) -> Self {
        Self::new(INVALID_PARAMS, message)
    }

    pub fn unknown_method(method: &str) -> Self {
        Self::new(METHOD_NOT_FOUND, format!("Method not found: {method}"))
    }

    fn closed() -> Self {
        Self::new(CLOSED, "the connection was closed")
    }

    pub fn is_closed(&self) -> bool {
        self.code == CLOSED
    }

    /// Reads the `error` member of a response. Some servers get its shape wrong.
    pub fn read(error: Value) -> Self {
        serde_json::from_value(error.clone())
            .unwrap_or_else(|_| Self::new(INTERNAL_ERROR, error.to_string()))
    }
}

/// Reads the parameters of a request.
pub fn params<T: DeserializeOwned>(params: Value) -> Result<T, RpcError> {
    let params = if params.is_null() { json!({}) } else { params };
    serde_json::from_value(params).map_err(|error| RpcError::invalid(error.to_string()))
}

/// Ends once the answer to a request is on its way, or when there will be none. Whatever is sent
/// after that arrives after the answer.
pub type Answered = oneshot::Receiver<()>;

/// Answers what the other side asks for.
#[async_trait]
pub trait Handler: Send + Sync + 'static {
    /// Requests start in the order in which they arrive and then run at the same time.
    async fn request(
        self: Arc<Self>,
        method: String,
        _params: Value,
        _answered: Answered,
    ) -> Result<Value, RpcError> {
        Err(RpcError::unknown_method(&method))
    }

    fn notification(&self, _method: &str, _params: Value) {}

    /// Whether to finish a request that is still in work when the other side has nothing more to
    /// say. It gets [`FINISH`] for that.
    fn finishes(&self, _method: &str) -> bool {
        false
    }

    /// A line that is not JSON.
    fn unreadable(&self, _line: &str) {}
}

struct State {
    /// Our requests that have no answer yet.
    calls: HashMap<u64, oneshot::Sender<Result<Value, RpcError>>>,
    /// Requests from the other side that we work on.
    served: HashMap<String, Served>,
    closed: bool,
}

type Work = Pin<Box<dyn Future<Output = Result<Value, RpcError>> + Send>>;

struct Served {
    /// Missing once the request was taken back.
    work: Arc<Mutex<Option<Work>>>,
    task: AbortHandle,
    finishes: bool,
}

impl Served {
    /// Stops the work here and now and not some time later, so that it cannot get in the way of
    /// what comes next.
    fn stop(self) {
        drop(lock(&self.work).take());
        self.task.abort();
    }
}

/// One end of a connection.
pub struct Peer {
    out: mpsc::UnboundedSender<String>,
    next: AtomicU64,
    state: Mutex<State>,
    /// The notification that takes a request back.
    cancel_method: &'static str,
    closing: CancellationToken,
    /// Everything that was queued has been written, or cannot be.
    written: CancellationToken,
}

impl Peer {
    /// Starts to read and write. The handler lives as long as the connection.
    pub fn start(
        reader: impl AsyncRead + Unpin + Send + 'static,
        mut writer: impl AsyncWrite + Unpin + Send + 'static,
        cancel_method: &'static str,
        handler: impl FnOnce(&Arc<Self>) -> Arc<dyn Handler>,
    ) -> Arc<Self> {
        let (out, mut lines) = mpsc::unbounded_channel::<String>();
        let closing = CancellationToken::new();
        let written = CancellationToken::new();
        let peer = Arc::new(Self {
            out,
            next: AtomicU64::new(1),
            state: Mutex::new(State {
                calls: HashMap::new(),
                served: HashMap::new(),
                closed: false,
            }),
            cancel_method,
            closing: closing.clone(),
            written: written.clone(),
        });
        let handler = handler(&peer);

        tokio::spawn(async move {
            loop {
                // What is queued still goes out after `close`.
                let line = tokio::select! {
                    biased;
                    line = lines.recv() => line,
                    () = closing.cancelled() => None,
                };
                let Some(line) = line else { break };
                if writer.write_all(line.as_bytes()).await.is_err() || writer.flush().await.is_err()
                {
                    closing.cancel();
                    break;
                }
            }
            let _ = writer.shutdown().await;
            written.cancel();
        });

        let reading = peer.clone();
        tokio::spawn(async move {
            let mut reader = BufReader::new(reader);
            loop {
                let mut line = Vec::new();
                let read = tokio::select! {
                    read = reader.read_until(b'\n', &mut line) => read,
                    () = reading.closing.cancelled() => break,
                };
                if !matches!(read, Ok(1..)) {
                    break;
                }
                let line = line.trim_ascii();
                if line.is_empty() {
                    continue;
                }
                match serde_json::from_slice(line) {
                    Ok(Value::Array(batch)) => {
                        for message in batch {
                            reading.receive(message, &handler);
                        }
                    }
                    Ok(message) => reading.receive(message, &handler),
                    Err(_) => handler.unreadable(&String::from_utf8_lossy(line)),
                }
            }
            tokio::select! {
                () = reading.finish() => {}
                () = reading.closing.cancelled() => {}
            }
            reading.shut();
        });
        peer
    }

    /// Waits a moment for the requests that are worth it. A script can send everything at once, and
    /// still wants the answers.
    async fn finish(&self) {
        let waits = || lock(&self.state).served.values().any(|served| served.finishes);
        let wait = async {
            while waits() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        };
        let _ = tokio::time::timeout(FINISH, wait).await;
    }

    /// Sends a request. Dropping the answer before it arrives takes the request back.
    pub fn call(self: &Arc<Self>, method: &str, params: Value) -> Call {
        let id = self.next.fetch_add(1, Ordering::Relaxed);
        let (sender, answer) = oneshot::channel();
        {
            let mut state = lock(&self.state);
            if !state.closed {
                state.calls.insert(id, sender);
            }
        }
        let mut message = json!({"jsonrpc": "2.0", "id": id, "method": method});
        // `null` is not a valid value for the parameters.
        if !params.is_null() {
            message["params"] = params;
        }
        self.send(&message);
        Call { peer: self.clone(), id, answer, done: false }
    }

    pub fn notify(&self, method: &str, params: Value) {
        let mut message = json!({"jsonrpc": "2.0", "method": method});
        if !params.is_null() {
            message["params"] = params;
        }
        self.send(&message);
    }

    /// Reports an error that belongs to no request.
    pub fn complain(&self, error: &RpcError) {
        self.send(&json!({"jsonrpc": "2.0", "id": null, "error": error}));
    }

    /// Ends the connection after everything that is queued was sent.
    pub fn close(&self) {
        self.closing.cancel();
    }

    /// Waits until the connection has ended.
    pub async fn closed(&self) {
        self.closing.cancelled().await;
    }

    pub fn is_closed(&self) -> bool {
        self.closing.is_cancelled()
    }

    /// Waits until everything is written that was queued before the end of the connection.
    pub async fn written(&self) {
        self.written.cancelled().await;
    }

    fn send(&self, message: &Value) {
        let _ = self.out.send(format!("{message}\n"));
    }

    fn receive(self: &Arc<Self>, message: Value, handler: &Arc<dyn Handler>) {
        let Value::Object(mut message) = message else {
            return;
        };
        let id = message.shift_remove("id");
        let params = message.shift_remove("params").unwrap_or_default();
        let method = message.get("method").and_then(Value::as_str).map(str::to_owned);
        match (method, id) {
            (Some(method), None) if method == self.cancel_method => {
                self.cancel(&params["requestId"]);
            }
            (Some(method), None) => handler.notification(&method, params),
            (Some(method), Some(id)) => self.serve(id, method, params, handler),
            (None, Some(id)) => {
                let id = id.as_u64().or_else(|| id.as_str()?.parse().ok());
                let waiting = id.and_then(|id| lock(&self.state).calls.remove(&id));
                if let Some(waiting) = waiting {
                    let _ = waiting.send(match message.shift_remove("error") {
                        Some(error) => Err(RpcError::read(error)),
                        None => Ok(message.shift_remove("result").unwrap_or_default()),
                    });
                }
            }
            (None, None) => {}
        }
    }

    fn serve(
        self: &Arc<Self>,
        id: Value,
        method: String,
        params: Value,
        handler: &Arc<dyn Handler>,
    ) {
        let (sent, answered) = oneshot::channel();
        let finishes = handler.finishes(&method);
        let work = handler.clone().request(method, params, answered);
        let work = AssertUnwindSafe(work).catch_unwind();
        let mut work: Work = Box::pin(
            work.map(|result| result.unwrap_or_else(|_| Err(RpcError::internal("it crashed")))),
        );
        // The first step happens here, so that a request and a notification right after it take
        // effect in that order.
        if let Poll::Ready(result) = work.as_mut().poll(&mut Context::from_waker(Waker::noop())) {
            self.respond(&id, result);
            let _ = sent.send(());
            return;
        }
        let peer = self.clone();
        let key = id.to_string();
        let work = Arc::new(Mutex::new(Some(work)));
        // The task cannot end before it is listed, because it needs the same lock for that.
        let mut state = lock(&self.state);
        let task = tokio::spawn({
            let (work, key) = (work.clone(), key.clone());
            async move {
                let result = poll_fn(|cx| match lock(&work).as_mut() {
                    Some(work) => work.as_mut().poll(cx),
                    None => Poll::Pending,
                });
                let result = result.await;
                {
                    // In one step: once nothing is listed any more, the connection may end.
                    let mut state = lock(&peer.state);
                    if state.served.remove(&key).is_some() {
                        peer.respond(&id, result);
                    }
                }
                let _ = sent.send(());
            }
        });
        state.served.insert(key, Served { work, task: task.abort_handle(), finishes });
    }

    fn cancel(&self, id: &Value) {
        let served = lock(&self.state).served.remove(&id.to_string());
        if let Some(served) = served {
            served.stop();
            self.respond(id, Err(RpcError::new(CANCELLED, "Request cancelled")));
        }
    }

    fn respond(&self, id: &Value, result: Result<Value, RpcError>) {
        self.send(&match result {
            Ok(result) => json!({"jsonrpc": "2.0", "id": id, "result": result}),
            Err(error) => json!({"jsonrpc": "2.0", "id": id, "error": error}),
        });
    }

    fn shut(&self) {
        let (calls, served) = {
            let mut state = lock(&self.state);
            state.closed = true;
            (std::mem::take(&mut state.calls), std::mem::take(&mut state.served))
        };
        self.closing.cancel();
        // Dropping the senders tells the callers.
        drop(calls);
        served.into_values().for_each(Served::stop);
    }
}

/// A child process at the other end of a connection.
pub struct Process {
    pub peer: Arc<Peer>,
    /// Dropping it stops the program and everything that it started.
    tree: Mutex<Option<Tree>>,
    /// The end of what the program wrote to stderr.
    stderr: Arc<Mutex<Vec<u8>>>,
}

impl Process {
    /// Starts a program that speaks JSON-RPC on stdin and stdout. What it writes to stderr also
    /// goes to the log.
    pub fn spawn(
        mut command: Command,
        cancel_method: &'static str,
        mut log: Option<std::fs::File>,
        handler: impl FnOnce(&Arc<Peer>) -> Arc<dyn Handler>,
    ) -> std::io::Result<Self> {
        command.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped());
        let mut tree = Tree::spawn(command)?;
        let stdin = tree.child().stdin().take().expect("piped");
        let stdout = tree.child().stdout().take().expect("piped");
        let mut errors = tree.child().stderr().take().expect("piped");
        let stderr = Arc::new(Mutex::new(Vec::new()));
        let kept = stderr.clone();
        tokio::spawn(async move {
            let mut chunk = [0; 4096];
            while let Ok(read @ 1..) = errors.read(&mut chunk).await {
                if let Some(log) = &mut log {
                    let _ = log.write_all(&chunk[..read]);
                }
                let mut kept = lock(&kept);
                kept.extend_from_slice(&chunk[..read]);
                let extra = kept.len().saturating_sub(4096);
                kept.drain(..extra);
            }
        });
        let peer = Peer::start(stdout, stdin, cancel_method, handler);
        Ok(Self { peer, tree: Mutex::new(Some(tree)), stderr })
    }

    /// The last line on stderr, which usually says why a program ended.
    pub async fn last_words(&self) -> Option<String> {
        // It can arrive a moment after the end of stdout.
        tokio::time::sleep(Duration::from_millis(50)).await;
        let stderr = String::from_utf8_lossy(&lock(&self.stderr)).into_owned();
        let last = stderr.lines().rfind(|line| !line.trim().is_empty());
        last.map(|line| first_line(line, 300))
    }

    /// Closes stdin, which asks the program to end, and stops it after `patience`.
    pub async fn close(&self, patience: Duration) {
        self.peer.close();
        let tree = lock(&self.tree).take();
        if let Some(mut tree) = tree {
            let _ = tokio::time::timeout(patience, tree.wait()).await;
        }
    }
}

/// The answer to a request, once it arrives.
pub struct Call {
    peer: Arc<Peer>,
    id: u64,
    answer: oneshot::Receiver<Result<Value, RpcError>>,
    done: bool,
}

impl Future for Call {
    type Output = Result<Value, RpcError>;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        self.answer.poll_unpin(cx).map(|answer| {
            self.done = true;
            answer.unwrap_or_else(|_| Err(RpcError::closed()))
        })
    }
}

impl Drop for Call {
    fn drop(&mut self) {
        if !self.done && lock(&self.peer.state).calls.remove(&self.id).is_some() {
            self.peer.notify(self.peer.cancel_method, json!({"requestId": self.id}));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const CANCEL: &str = "$/cancel";

    #[derive(Default)]
    struct Echo {
        seen: Mutex<Vec<String>>,
        peer: Mutex<Option<Arc<Peer>>>,
    }

    /// Notes when it goes away.
    struct Gone(Arc<Echo>);

    impl Drop for Gone {
        fn drop(&mut self) {
            lock(&self.0.seen).push("gone".into());
        }
    }

    #[async_trait]
    impl Handler for Echo {
        async fn request(
            self: Arc<Self>,
            method: String,
            params: Value,
            answered: Answered,
        ) -> Result<Value, RpcError> {
            lock(&self.seen).push(method.clone());
            match method.as_str() {
                "echo" => Ok(params),
                "news" => {
                    if params == true {
                        tokio::task::yield_now().await;
                    }
                    let peer = lock(&self.peer).clone().unwrap();
                    tokio::spawn(async move {
                        let _ = answered.await;
                        peer.notify("news", Value::Null);
                    });
                    tokio::task::yield_now().await;
                    Ok(json!("news"))
                }
                "long" => {
                    tokio::task::yield_now().await;
                    Ok(json!("x".repeat(1 << 20)))
                }
                "later" => {
                    tokio::time::sleep(Duration::from_millis(30)).await;
                    Ok(json!("later"))
                }
                "forever" => {
                    let _gone = Gone(self.clone());
                    std::future::pending().await
                }
                "crash" => panic!("on purpose"),
                other => Err(RpcError::unknown_method(other)),
            }
        }

        fn notification(&self, method: &str, _: Value) {
            lock(&self.seen).push(method.to_owned());
        }

        fn finishes(&self, method: &str) -> bool {
            matches!(method, "later" | "long")
        }

        fn unreadable(&self, line: &str) {
            lock(&self.seen).push(format!("? {line}"));
        }
    }

    fn pair() -> (Arc<Peer>, Arc<Peer>, Arc<Echo>) {
        let (ours, theirs) = tokio::io::duplex(1024);
        let echo = Arc::new(Echo::default());
        let (reader, writer) = tokio::io::split(ours);
        let client = Peer::start(reader, writer, CANCEL, |_| Arc::new(Echo::default()));
        let (reader, writer) = tokio::io::split(theirs);
        let server = Peer::start(reader, writer, CANCEL, |_| echo.clone());
        (client, server, echo)
    }

    async fn until(echo: &Echo, what: &str) {
        for _ in 0..200 {
            if lock(&echo.seen).iter().any(|seen| seen == what) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("no {what} in {:?}", lock(&echo.seen));
    }

    #[tokio::test]
    async fn answers_reach_the_right_request() {
        let (client, _server, echo) = pair();
        let later = client.call("later", Value::Null);
        let text = "one\ntwo".repeat(1000);
        assert_eq!(client.call("echo", json!({"text": text})).await, Ok(json!({"text": text})));
        assert_eq!(later.await, Ok(json!("later")));
        let error = client.call("nope", Value::Null).await.unwrap_err();
        assert_eq!(error.code, METHOD_NOT_FOUND);
        assert_eq!(client.call("crash", Value::Null).await.unwrap_err().code, INTERNAL_ERROR);
        client.notify("after", Value::Null);
        until(&echo, "after").await;
    }

    #[tokio::test]
    async fn a_request_starts_before_what_follows_it() {
        let (client, _server, echo) = pair();
        for _ in 0..50 {
            lock(&echo.seen).clear();
            let _call = client.call("forever", Value::Null);
            client.notify("stop", Value::Null);
            until(&echo, "stop").await;
            // The call from the round before was taken back. It ends before the next one starts.
            let seen = lock(&echo.seen).clone();
            let seen = seen.strip_prefix(&["gone".to_owned()]).unwrap_or(&seen);
            assert_eq!(seen, ["forever", "stop"]);
        }
    }

    #[tokio::test]
    async fn a_dropped_call_stops_the_work() {
        let (client, _server, echo) = pair();
        let call = client.call("forever", Value::Null);
        until(&echo, "forever").await;
        drop(call);
        until(&echo, "gone").await;
        assert!(lock(&client.state).calls.is_empty());
    }

    #[tokio::test]
    async fn closing_ends_open_calls_on_both_sides() {
        let (client, server, echo) = pair();
        let call = client.call("forever", Value::Null);
        until(&echo, "forever").await;
        server.notify("bye", Value::Null);
        server.close();
        assert!(call.await.unwrap_err().is_closed());
        until(&echo, "gone").await;
        tokio::time::timeout(Duration::from_secs(5), client.closed()).await.unwrap();
        assert!(client.call("echo", Value::Null).await.unwrap_err().is_closed());
    }

    /// A script can write all of its requests and close the input at once.
    #[tokio::test(flavor = "multi_thread")]
    async fn requests_are_finished_after_the_end_of_the_input() {
        // An answer must not get lost between the end of the work and the end of the connection. It
        // takes longer to put together if it is long.
        for round in 0..30 {
            let (mut ours, theirs) = tokio::io::duplex(1 << 20);
            let long = "{\"id\":1,\"method\":\"long\"}\n";
            let _server =
                Peer::start(long.as_bytes(), theirs, CANCEL, |_| Arc::new(Echo::default()));
            let mut output = String::new();
            let reading = ours.read_to_string(&mut output);
            tokio::time::timeout(Duration::from_secs(60), reading).await.unwrap().unwrap();
            assert!(output.ends_with("x\"}\n"), "round {round}: {} bytes", output.len());
        }
        let echo = Arc::new(Echo::default());
        let input = "{\"id\":1,\"method\":\"later\"}\n{\"id\":2,\"method\":\"forever\"}\n";
        let (mut ours, theirs) = tokio::io::duplex(1024);
        let _server = Peer::start(input.as_bytes(), theirs, CANCEL, |_| echo.clone());
        let mut output = String::new();
        let reading = ours.read_to_string(&mut output);
        tokio::time::timeout(Duration::from_secs(60), reading).await.unwrap().unwrap();
        assert_eq!(output, "{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":\"later\"}\n");
        until(&echo, "gone").await;
    }

    #[tokio::test]
    async fn other_lines_do_no_harm() {
        let (mut ours, theirs) = tokio::io::duplex(1024);
        let echo = Arc::new(Echo::default());
        let (reader, writer) = tokio::io::split(theirs);
        let _server = Peer::start(reader, writer, CANCEL, |_| echo.clone());
        let input = "starting up...\n\n7\n[{\"jsonrpc\":\"2.0\",\"method\":\"a\"},{\"method\":\"b\"}]\r\n{\"id\":\"x\",\"method\":\"echo\",\"params\":[1]}\n";
        ours.write_all(input.as_bytes()).await.unwrap();
        let mut line = String::new();
        BufReader::new(&mut ours).read_line(&mut line).await.unwrap();
        assert_eq!(line, "{\"jsonrpc\":\"2.0\",\"id\":\"x\",\"result\":[1]}\n");
        assert_eq!(*lock(&echo.seen), ["? starting up...", "a", "b", "echo"]);
    }

    #[tokio::test]
    async fn news_can_wait_for_the_answer() {
        let (mut ours, theirs) = tokio::io::duplex(1024);
        let echo = Arc::new(Echo::default());
        let (reader, writer) = tokio::io::split(theirs);
        let server = Peer::start(reader, writer, CANCEL, |_| echo.clone());
        *lock(&echo.peer) = Some(server);
        let mut lines = BufReader::new(&mut ours);
        for at_once in [true, false].repeat(20) {
            let request = json!({"id": 1, "method": "news", "params": !at_once});
            lines.get_mut().write_all(format!("{request}\n").as_bytes()).await.unwrap();
            for expected in ["result", "method"] {
                let mut line = String::new();
                lines.read_line(&mut line).await.unwrap();
                let message: Value = serde_json::from_str(&line).unwrap();
                assert_eq!(message[expected], "news", "{line}");
            }
        }
    }
}
