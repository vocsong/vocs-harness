//! Background jobs, and the `jobs` tool that looks after them.

use std::{
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};

use async_trait::async_trait;
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

use super::{Tool, ToolContext, ToolOutput, output::Collector, parse, text_arg};
use crate::{
    permissions::Access,
    types::ToolSpec,
    util::{format_duration, lock},
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Status {
    Running,
    Ended { ok: bool, how: String, took: Duration },
}

/// A shell command or subagent that runs beside the conversation.
#[derive(Debug)]
pub struct Job {
    pub id: String,
    /// What it does, in one line.
    pub title: String,
    pub started: Instant,
    /// Stops the job.
    pub cancel: CancellationToken,
    status: watch::Sender<Status>,
    output: Mutex<Collector>,
    /// The model already knows that the job ended.
    end_seen: AtomicBool,
}

impl Job {
    pub fn push(&self, chunk: &[u8]) {
        lock(&self.output).push(chunk);
    }

    pub fn status(&self) -> Status {
        self.status.borrow().clone()
    }

    pub fn is_running(&self) -> bool {
        self.status() == Status::Running
    }

    pub fn log(&self) -> Option<PathBuf> {
        lock(&self.output).log().map(Path::to_owned)
    }

    /// The end of the output.
    pub fn text(&self) -> String {
        let (text, note) = lock(&self.output).text();
        match note {
            Some(note) => format!("{text}\n\n{note}"),
            None if text.is_empty() => "(no output yet)".into(),
            None => text,
        }
    }

    pub fn end_seen(&self) -> bool {
        self.end_seen.load(Ordering::Relaxed)
    }

    pub fn mark_end_seen(&self) {
        self.end_seen.store(true, Ordering::Relaxed);
    }

    /// One line about the state, such as "job_1 ended after 3 s with exit code 0".
    pub fn describe(&self) -> String {
        match self.status() {
            Status::Running => {
                format!(
                    "{} has been running for {}",
                    self.id,
                    format_duration(self.started.elapsed())
                )
            }
            Status::Ended { how, took, .. } => {
                format!("{} ended after {} ({how})", self.id, format_duration(took))
            }
        }
    }

    async fn ended(&self) {
        let _ = self.status.subscribe().wait_for(|status| *status != Status::Running).await;
    }

    /// What the model gets to see. It then needs no separate notice about the end.
    fn report(&self) -> String {
        if !self.is_running() {
            self.mark_end_seen();
        }
        format!("{}: {}\n\n{}", self.describe(), self.title, self.text())
    }
}

type OnChange = Box<dyn Fn(&Arc<Job>) + Send + Sync>;

pub struct Jobs {
    list: Mutex<Vec<Arc<Job>>>,
    next: AtomicUsize,
    /// Called when a job starts and when it ends.
    on_change: OnChange,
}

impl Jobs {
    pub fn new(on_change: OnChange) -> Self {
        Self { list: Mutex::default(), next: AtomicUsize::new(1), on_change }
    }

    pub fn start(&self, title: String, output: Collector) -> Arc<Job> {
        let number = self.next.fetch_add(1, Ordering::Relaxed);
        let job = Arc::new(Job {
            id: format!("job_{number}"),
            title,
            started: Instant::now(),
            cancel: CancellationToken::new(),
            status: watch::Sender::new(Status::Running),
            output: Mutex::new(output),
            end_seen: AtomicBool::new(false),
        });
        lock(&self.list).push(job.clone());
        (self.on_change)(&job);
        job
    }

    pub fn end(&self, job: &Arc<Job>, ok: bool, how: String) {
        let took = job.started.elapsed();
        job.status.send_replace(Status::Ended { ok, how, took });
        (self.on_change)(job);
    }

    pub fn list(&self) -> Vec<Arc<Job>> {
        lock(&self.list).clone()
    }

    pub fn running(&self) -> usize {
        lock(&self.list).iter().filter(|job| job.is_running()).count()
    }

    pub fn find(&self, id: &str) -> Option<Arc<Job>> {
        lock(&self.list).iter().find(|job| job.id == id).cloned()
    }

    /// Stops all jobs and waits a moment for them to end.
    pub async fn stop_all(&self) {
        let running: Vec<Arc<Job>> =
            self.list().into_iter().filter(|job| job.is_running()).collect();
        for job in &running {
            job.cancel.cancel();
        }
        let all = futures_util::future::join_all(running.iter().map(|job| job.ended()));
        let _ = tokio::time::timeout(Duration::from_secs(3), all).await;
    }
}

pub struct JobsTool;

#[derive(Deserialize)]
struct Args {
    action: String,
    #[serde(default)]
    id: Option<String>,
    #[serde(default)]
    timeout: Option<u64>,
}

#[async_trait]
impl Tool for JobsTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "jobs".into(),
            description: "Looks after background jobs, which bash and agent start with background set. You are told when a job ends, so do not check on it again and again; use wait only if you cannot go on without the result.\n- list: all jobs and their state\n- output: the latest output of a job\n- wait: returns when the job ends or the timeout passes\n- kill: stops a job".into(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "action": {"type": "string", "enum": ["list", "output", "wait", "kill"]},
                    "id": {"type": "string", "description": "The job, for example job_1. Needed for all actions except list."},
                    "timeout": {"type": "integer", "minimum": 1, "maximum": 3600, "description": "How many seconds to wait at most, 300 by default"},
                },
                "required": ["action"],
                "additionalProperties": false,
            }),
        }
    }

    fn access(&self, _: &Value, _: &Path) -> Result<Access, String> {
        Ok(Access::None)
    }

    fn title(&self, input: &Value, _: &Path) -> String {
        format!("{} {}", text_arg(input, "action"), text_arg(input, "id")).trim_end().to_owned()
    }

    async fn run(&self, input: Value, cx: &ToolContext) -> ToolOutput {
        let args: Args = match parse(input) {
            Ok(args) => args,
            Err(error) => return ToolOutput::error(error),
        };
        let list = || {
            let jobs = cx.jobs.list();
            let lines: Vec<String> =
                jobs.iter().map(|job| format!("{}: {}", job.describe(), job.title)).collect();
            if lines.is_empty() {
                "There are no background jobs.".to_owned()
            } else {
                lines.join("\n")
            }
        };
        if args.action == "list" {
            return ToolOutput::text(list());
        }
        let Some(job) = args.id.as_deref().and_then(|id| cx.jobs.find(id)) else {
            let id = args.id.unwrap_or_default();
            return ToolOutput::error(format!("There is no job \"{id}\".\n{}", list()));
        };
        match args.action.as_str() {
            "wait" => {
                let timeout = Duration::from_secs(args.timeout.unwrap_or(300));
                tokio::select! {
                    () = job.ended() => {}
                    () = tokio::time::sleep(timeout) => {}
                    () = cx.cancel.cancelled() => {}
                }
            }
            "kill" if job.is_running() => {
                job.cancel.cancel();
                let _ = tokio::time::timeout(Duration::from_secs(5), job.ended()).await;
            }
            _ => {}
        }
        ToolOutput::text(job.report())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tools::{bash::Bash, testing::fixture};

    #[tokio::test]
    async fn a_background_command_reports_its_end() {
        let mut f = fixture();
        let (sender, mut ended) = tokio::sync::mpsc::unbounded_channel();
        f.cx.jobs = Arc::new(Jobs::new(Box::new(move |job| {
            if !job.is_running() {
                let _ = sender.send(job.describe());
            }
        })));
        let bash = Bash::new(&f.cx.shell);
        let input = json!({"command": "echo one; sleep 1; echo two; exit 4", "background": true});
        let started = f.run(&bash, input).await;
        assert!(started.plain().starts_with("Started as job_1."), "{}", started.plain());
        assert_eq!(f.cx.jobs.running(), 1);

        let waited = f.run(&JobsTool, json!({"action": "wait", "id": "job_1"})).await.plain();
        assert!(waited.contains("(exit code 4)") && waited.ends_with("one\ntwo"), "{waited}");
        assert!(ended.recv().await.unwrap().starts_with("job_1 ended after"));
        assert!(f.cx.jobs.find("job_1").unwrap().end_seen());
        let log = f.cx.jobs.find("job_1").unwrap().log().unwrap();
        assert_eq!(std::fs::read_to_string(log).unwrap().replace('\r', ""), "one\ntwo\n");
    }

    #[tokio::test]
    async fn jobs_can_be_stopped() {
        let f = fixture();
        let bash = Bash::new(&f.cx.shell);
        f.run(&bash, json!({"command": "echo up; sleep 60", "background": true})).await;
        let mut output = String::new();
        for _ in 0..400 {
            output = f.run(&JobsTool, json!({"action": "output", "id": "job_1"})).await.plain();
            if output.ends_with("up") {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(output.contains("has been running for") && output.ends_with("up"), "{output}");
        let killed = f.run(&JobsTool, json!({"action": "kill", "id": "job_1"})).await.plain();
        assert!(killed.contains("(stopped)"), "{killed}");
        let unknown = f.run(&JobsTool, json!({"action": "kill", "id": "job_9"})).await;
        assert!(unknown.is_error && unknown.plain().contains("job_1 ended"));
    }

    #[tokio::test]
    async fn all_jobs_stop_together() {
        let f = fixture();
        let bash = Bash::new(&f.cx.shell);
        for _ in 0..3 {
            f.run(&bash, json!({"command": "sleep 60", "background": true})).await;
        }
        f.cx.jobs.stop_all().await;
        assert_eq!(f.cx.jobs.running(), 0);
    }
}
