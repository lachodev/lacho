//! Per-app runtime log ring: console + exceptions, bounded by size and age.
//!
//! Stored as NDJSON under `{durable}/{app_id}/logs.ndjson`.
//! Hard caps prevent unbounded growth; 24h age keeps the UI relevant.

use std::fs::{self, OpenOptions};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

const MAX_BYTES: u64 = 256 * 1024;
const MAX_LINES: usize = 1000;
const MAX_AGE_SECS: u64 = 24 * 60 * 60;
const MAX_CHUNK_BYTES: usize = 64 * 1024;

// App requests and the control logs endpoint run concurrently. Serialize the
// append/read/trim sequence so rewrites cannot race over `logs.ndjson.tmp` or
// replace a file while another thread is appending to it.
static LOG_IO_LOCK: Mutex<()> = Mutex::new(());

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LogLine {
    pub ts: u64,
    pub level: String,
    pub source: String,
    pub msg: String,
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

pub fn logs_path(durable_dir: &Path) -> PathBuf {
    durable_dir.join("logs.ndjson")
}

fn encoded_len(line: &LogLine) -> usize {
    serde_json::to_string(line)
        .map(|text| text.len() + 1)
        .unwrap_or(line.msg.len().saturating_add(96))
}

fn trim_lines(mut lines: Vec<LogLine>) -> Vec<LogLine> {
    let cutoff = now_secs().saturating_sub(MAX_AGE_SECS);
    lines.retain(|l| l.ts >= cutoff);
    if lines.len() > MAX_LINES {
        let skip = lines.len() - MAX_LINES;
        lines = lines.split_off(skip);
    }
    // Leave headroom under the cap. The old estimate (`msg.len() + 64`) was
    // smaller than the JSON on disk, so a full file stayed over the cap and
    // every later line rewrote it.
    let target = (MAX_BYTES as usize) * 3 / 4;
    let mut bytes: usize = lines.iter().map(encoded_len).sum();
    while bytes > target && !lines.is_empty() {
        bytes = bytes.saturating_sub(encoded_len(&lines[0]));
        lines.remove(0);
    }
    lines
}

fn read_all(path: &Path) -> Result<Vec<LogLine>> {
    if !path.exists() {
        return Ok(Vec::new());
    }
    let file = fs::File::open(path).with_context(|| format!("open {}", path.display()))?;
    let mut out = Vec::new();
    for line in BufReader::new(file).lines() {
        let line = line?;
        if line.trim().is_empty() {
            continue;
        }
        if let Ok(parsed) = serde_json::from_str::<LogLine>(&line) {
            out.push(parsed);
        }
    }
    Ok(trim_lines(out))
}

fn rewrite(path: &Path, lines: &[LogLine]) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let tmp = path.with_extension("ndjson.tmp");
    {
        let mut f = fs::File::create(&tmp).with_context(|| format!("create {}", tmp.display()))?;
        for line in lines {
            serde_json::to_writer(&mut f, line)?;
            f.write_all(b"\n")?;
        }
        f.flush()?;
    }
    fs::rename(&tmp, path).with_context(|| format!("rename {}", path.display()))?;
    Ok(())
}

fn append_locked(durable_dir: &Path, level: &str, source: &str, msg: &str) -> Result<()> {
    let msg = if msg.len() > MAX_CHUNK_BYTES {
        let mut end = MAX_CHUNK_BYTES;
        while !msg.is_char_boundary(end) {
            end -= 1;
        }
        format!("{}…(truncated)", &msg[..end])
    } else {
        msg.to_string()
    };
    if msg.trim().is_empty() {
        return Ok(());
    }
    let path = logs_path(durable_dir);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }

    let entry = LogLine {
        ts: now_secs(),
        level: level.to_string(),
        source: source.to_string(),
        msg,
    };

    // Fast path: append if file still small; otherwise full trim rewrite.
    let size = fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
    if size < MAX_BYTES {
        let mut f = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
            .with_context(|| format!("append {}", path.display()))?;
        serde_json::to_writer(&mut f, &entry)?;
        f.write_all(b"\n")?;
        // Stay on this append until the cap. A rewrite here runs on the guest
        // thread, before the next accept, and once the file is past half the
        // cap it never gets back under it.
        return Ok(());
    }

    let mut lines = read_all(&path)?;
    lines.push(entry);
    let lines = trim_lines(lines);
    rewrite(&path, &lines)
}

pub fn append(durable_dir: &Path, level: &str, source: &str, msg: &str) -> Result<()> {
    let _guard = LOG_IO_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    append_locked(durable_dir, level, source, msg)
}

/// Platform boot/dispatch chatter — not app logs. Keep errors (handler/boot traps).
fn is_runtime_noise(line: &str) -> bool {
    let t = line.trim_start();
    t.starts_with("[lacho-js:init]")
        || t.starts_with("[lacho-js:require] loading")
        || t.starts_with("[lacho-js:require] loaded")
        || t.starts_with("[lacho-js:http] runHandler start")
        || t.starts_with("[lacho-js:http] handler returned")
        || t.starts_with("[lacho-js:http] runHandler drained")
        || t.starts_with("[lacho-js] runHandler ")
}

/// Split multi-line guest stdout into individual log lines.
/// Queue console text and return. File IO stays off the guest thread: a trim
/// rewrite of the log is hundreds of milliseconds, and it used to run inside
/// `respond` before the next accept.
pub fn append_text_later(durable_dir: PathBuf, source: &str, text: String) {
    let source = source.to_string();
    let _ = log_worker().send(LogJob {
        durable_dir,
        source,
        text,
    });
}

struct LogJob {
    durable_dir: PathBuf,
    source: String,
    text: String,
}

fn log_worker() -> &'static std::sync::mpsc::Sender<LogJob> {
    static TX: std::sync::OnceLock<std::sync::mpsc::Sender<LogJob>> = std::sync::OnceLock::new();
    TX.get_or_init(|| {
        let (tx, rx) = std::sync::mpsc::channel::<LogJob>();
        std::thread::Builder::new()
            .name("lacho-applog".into())
            .spawn(move || {
                while let Ok(job) = rx.recv() {
                    if let Err(e) = append_text(&job.durable_dir, &job.source, &job.text) {
                        tracing::warn!("app log write failed: {e:#}");
                    }
                }
            })
            .expect("spawn app log worker");
        tx
    })
}

pub fn append_text(durable_dir: &Path, source: &str, text: &str) -> Result<()> {
    let _guard = LOG_IO_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    for line in text.lines() {
        let line = line.trim_end();
        if line.is_empty() || is_runtime_noise(line) {
            continue;
        }
        let level = if line.contains("error") || line.contains("Error") || line.contains("ERROR") {
            "error"
        } else if line.contains("warn") || line.contains("WARN") {
            "warn"
        } else {
            "info"
        };
        append_locked(durable_dir, level, source, line)?;
    }
    Ok(())
}

pub fn read_logs(durable_dir: &Path, limit: usize) -> Result<Vec<LogLine>> {
    let _guard = LOG_IO_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let path = logs_path(durable_dir);
    let mut lines = read_all(&path)?;
    // Persist trim so age/size stay honest on disk.
    let _ = rewrite(&path, &lines);
    if lines.len() > limit {
        let skip = lines.len() - limit;
        lines = lines.split_off(skip);
    }
    Ok(lines)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::thread;

    fn test_dir(name: &str) -> PathBuf {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "lacho-app-logs-{name}-{}-{nonce}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn concurrent_appends_and_reads_do_not_race_rewrites() {
        let dir = Arc::new(test_dir("concurrent"));
        let mut workers = Vec::new();

        for worker in 0..8 {
            let dir = Arc::clone(&dir);
            workers.push(thread::spawn(move || {
                for line in 0..100 {
                    let msg = format!("{worker}:{line}:{}", "x".repeat(180));
                    append(&dir, "info", "test", &msg).unwrap();
                }
            }));
        }

        let reader_dir = Arc::clone(&dir);
        let reader = thread::spawn(move || {
            for _ in 0..100 {
                read_logs(&reader_dir, MAX_LINES).unwrap();
            }
        });

        for worker in workers {
            worker.join().unwrap();
        }
        reader.join().unwrap();

        let lines = read_logs(&dir, MAX_LINES).unwrap();
        assert_eq!(lines.len(), 800);
        assert!(!logs_path(&dir).with_extension("ndjson.tmp").exists());
        fs::remove_dir_all(&*dir).unwrap();
    }

    #[test]
    fn truncation_preserves_utf8_boundaries() {
        let dir = test_dir("utf8");
        let msg = "🦀".repeat(MAX_CHUNK_BYTES);
        append(&dir, "info", "test", &msg).unwrap();

        let lines = read_logs(&dir, 1).unwrap();
        assert_eq!(lines.len(), 1);
        assert!(lines[0].msg.ends_with("…(truncated)"));
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn append_below_cap_does_not_rewrite() {
        let dir = test_dir("norewrite");
        let path = logs_path(&dir);
        let line = format!(
            "{{\"ts\": 1, \"level\": \"info\", \"source\": \"t\", \"msg\": \"{}\"}}\n",
            "x".repeat(200)
        );
        let mut body = String::new();
        while body.len() <= (MAX_BYTES / 2) as usize {
            body.push_str(&line);
        }
        assert!(body.len() < MAX_BYTES as usize);
        fs::write(&path, &body).unwrap();
        append(&dir, "info", "test", "new").unwrap();
        let after = fs::read_to_string(&path).unwrap();
        assert!(after.starts_with(&body));
        assert!(after.contains("\"msg\":\"new\""));
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn trim_leaves_room_under_the_cap() {
        let dir = test_dir("cap");
        let big = "x".repeat(400);
        for i in 0..700 {
            append(&dir, "info", "test", &format!("{i}:{big}")).unwrap();
        }
        let len = fs::metadata(logs_path(&dir)).unwrap().len();
        assert!(
            len < MAX_BYTES,
            "log file stayed at {len} bytes, over the {MAX_BYTES} cap"
        );
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn append_text_drops_runtime_shim_noise() {
        let dir = test_dir("noise");
        append_text(
            &dir,
            "console",
            "[lacho-js:init] shims/vfs.js\nhello from app\n[lacho-js] runHandler GET /\n",
        )
        .unwrap();
        let lines = read_logs(&dir, 10).unwrap();
        assert_eq!(lines.len(), 1);
        assert_eq!(lines[0].msg, "hello from app");
        fs::remove_dir_all(dir).unwrap();
    }
}
