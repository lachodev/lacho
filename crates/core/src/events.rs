//! In-process job events. Deploys and runs publish status changes and build
//! output; the API streams them and long-polls on them.

use serde::Serialize;
use tokio::sync::broadcast;

#[derive(Clone, Copy, Debug, Serialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum JobKind {
    Deploy,
    Run,
}

impl JobKind {
    pub fn as_str(self) -> &'static str {
        match self {
            JobKind::Deploy => "deploy",
            JobKind::Run => "run",
        }
    }
}

#[derive(Clone, Debug, Serialize)]
pub struct JobEvent {
    pub job_id: String,
    pub kind: JobKind,
    pub app_id: String,
    /// `status` or `log`.
    pub event: &'static str,
    pub status: Option<String>,
    pub line: Option<String>,
    pub ts_ms: u64,
}

impl JobEvent {
    pub fn is_terminal(&self) -> bool {
        self.status.as_deref().is_some_and(is_terminal)
    }
}

pub fn is_terminal(status: &str) -> bool {
    matches!(status, "live" | "failed" | "succeeded" | "cancelled")
}

#[derive(Clone)]
pub struct Events {
    tx: broadcast::Sender<JobEvent>,
}

impl Default for Events {
    fn default() -> Self {
        Self::new()
    }
}

impl Events {
    pub fn new() -> Self {
        let (tx, _) = broadcast::channel(1024);
        Self { tx }
    }

    pub fn subscribe(&self) -> broadcast::Receiver<JobEvent> {
        self.tx.subscribe()
    }

    pub fn status(&self, kind: JobKind, job_id: &str, app_id: &str, status: &str) {
        self.send(kind, job_id, app_id, "status", Some(status), None);
    }

    pub fn log(&self, kind: JobKind, job_id: &str, app_id: &str, line: &str) {
        self.send(kind, job_id, app_id, "log", None, Some(line));
    }

    fn send(
        &self,
        kind: JobKind,
        job_id: &str,
        app_id: &str,
        event: &'static str,
        status: Option<&str>,
        line: Option<&str>,
    ) {
        let _ = self.tx.send(JobEvent {
            job_id: job_id.to_string(),
            kind,
            app_id: app_id.to_string(),
            event,
            status: status.map(str::to_string),
            line: line.map(str::to_string),
            ts_ms: chrono::Utc::now().timestamp_millis().max(0) as u64,
        });
    }
}
