//! In-process job events. Deploys and runs publish status changes and build
//! output; the API streams them and long-polls on them.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use serde::Serialize;
use tokio::sync::broadcast;

const LIVE_LOG_MAX: usize = 48_000;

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

/// Compiler output for a deploy that is still running. The deploy row
/// stores the log only after the build finishes.
#[derive(Clone, Default)]
pub struct LiveLogs {
    inner: Arc<Mutex<HashMap<String, String>>>,
}

impl LiveLogs {
    pub fn append(&self, job_id: &str, line: &str) {
        let line = line.trim_end();
        if line.is_empty() {
            return;
        }
        let mut guard = self.inner.lock().expect("live log");
        let buf = guard.entry(job_id.to_string()).or_default();
        if !buf.is_empty() {
            buf.push('\n');
        }
        buf.push_str(line);
        if buf.len() <= LIVE_LOG_MAX {
            return;
        }
        let mut cut = buf.len() - LIVE_LOG_MAX;
        while cut < buf.len() && !buf.is_char_boundary(cut) {
            cut += 1;
        }
        if let Some(i) = buf[cut..].find('\n') {
            cut += i + 1;
        }
        buf.drain(..cut);
    }

    pub fn get(&self, job_id: &str) -> Option<String> {
        self.inner
            .lock()
            .expect("live log")
            .get(job_id)
            .cloned()
            .filter(|s| !s.is_empty())
    }

    pub fn clear(&self, job_id: &str) {
        self.inner.lock().expect("live log").remove(job_id);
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
