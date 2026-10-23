//! The socket a normal program binds. The edge already accepted the connection.
//! The guest's `accept` receives that request as HTTP bytes, and the bytes it
//! writes back are the response. Outbound connections are classified by the
//! guest shim; this module runs the addon or fetch those bytes ask for.

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, SyncSender};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

use anyhow::{anyhow, bail, Result};
use lacho_addon_protocol::{decode_reply, encode_call, Call, Reply as AddonReply, Value};
use lacho_guest_io::abi;

use crate::ops::{self, OpEnv};

const CLASS_POSTGRES: i32 = 1;
const CLASS_VALKEY: i32 = 2;
const CLASS_HTTP: i32 = 3;

struct Queued {
    id: u32,
    bytes: Vec<u8>,
    done: SyncSender<Result<Vec<u8>, String>>,
}

struct HubInner {
    queue: VecDeque<Queued>,
    inflight: HashMap<u32, SyncSender<Result<Vec<u8>, String>>>,
    dial: HashMap<u32, Outbound>,
    jobs: HashMap<u32, Job>,
    /// An exchange finished. `wait` returns so the guest can pick it up.
    io_ready: bool,
    next_id: u32,
    closed: bool,
}

enum Job {
    Running,
    Done(Vec<u8>),
    Failed,
}

enum Outbound {
    Open,
    Running(Vec<u8>),
    Done { request: Vec<u8>, reply: Vec<u8> },
    Failed,
}

/// Result of a non-blocking exchange. The work runs on a host thread.
pub(crate) enum IoReply {
    Ready(Vec<u8>),
    Pending,
    Failed,
}

/// Milliseconds a WASI directory read spends on the blocking pool.
#[no_mangle]
pub static LACHO_WASI_BLOCK_MS: AtomicU64 = AtomicU64::new(0);

pub(crate) fn clear_wasi_block() {
    LACHO_WASI_BLOCK_MS.store(0, Ordering::Relaxed);
}

/// Shared by the guest thread, which blocks inside a host import, and the
/// request thread, which only touches this queue.
pub(crate) struct SockHub {
    inner: Mutex<HubInner>,
    cv: Condvar,
    memory: AtomicU64,
    ops: Option<Arc<OpEnv>>,
    files: std::path::PathBuf,
    delay_ms: AtomicU64,
}

impl SockHub {
    pub(crate) fn new(ops: Option<Arc<OpEnv>>, files: std::path::PathBuf) -> Arc<Self> {
        Arc::new(Self {
            inner: Mutex::new(HubInner {
                queue: VecDeque::new(),
                inflight: HashMap::new(),
                dial: HashMap::new(),
                jobs: HashMap::new(),
                io_ready: false,
                next_id: 0,
                closed: false,
            }),
            cv: Condvar::new(),
            memory: AtomicU64::new(0),
            ops,
            files,
            delay_ms: AtomicU64::new(0),
        })
    }

    pub(crate) fn set_delay(&self, delay: Duration) {
        let ms = delay.as_millis() as u64;
        self.delay_ms.store(ms, Ordering::Relaxed);
        LACHO_WASI_BLOCK_MS.store(ms, Ordering::Relaxed);
    }

    fn delay(&self) -> Duration {
        Duration::from_millis(self.delay_ms.load(Ordering::Relaxed))
    }

    /// Starts the query on `lacho-io` and returns a job id. The guest polls it.
    pub(crate) fn sqlite_start(self: &Arc<Self>, sql: &[u8], params: &[u8]) -> Result<u32, ()> {
        let ops = self.ops.clone();
        let sql = sql.to_vec();
        let params = params.to_vec();
        let delay = self.delay();
        self.start_job(move || {
            if !delay.is_zero() {
                std::thread::sleep(delay);
            }
            let Some(ops) = ops else {
                return Ok(error_frame("sqlite is not attached"));
            };
            match crate::sqlite_door::exec(&ops, &sql, &params) {
                Ok(frame) => Ok(frame),
                Err(err) => Ok(error_frame(&err.to_string())),
            }
        })
    }

    /// Starts a file operation on `lacho-io`.
    /// `op` is 1 read, 2 write, 3 pread, 4 pwrite, 5 stat, 6 list, 7 rename, 8 remove, 9 rmdir.
    pub(crate) fn file_start(
        self: &Arc<Self>,
        op: i32,
        path: &[u8],
        offset: i64,
        input: &[u8],
        read_len: usize,
    ) -> Result<u32, ()> {
        let allow_root = matches!(op, 5 | 6);
        let dest = guest_file(&self.files, path, allow_root).map_err(|_| ())?;
        let other = if op == 7 {
            Some(guest_file(&self.files, input, false).map_err(|_| ())?)
        } else {
            None
        };
        let input = if op == 7 { Vec::new() } else { input.to_vec() };
        let read_len = read_len.min(8 * 1024 * 1024);
        let delay = self.delay();
        self.start_job(move || {
            if !delay.is_zero() {
                std::thread::sleep(delay);
            }
            file_work(op, &dest, other.as_deref(), offset, &input, read_len)
        })
    }

    /// A sleep that finishes on `lacho-io` and wakes the guest through the job queue.
    pub(crate) fn timer_start(self: &Arc<Self>, ms: u64) -> Result<u32, ()> {
        let ms = ms.min(24 * 60 * 60 * 1000);
        self.start_job(move || {
            if ms > 0 {
                std::thread::sleep(Duration::from_millis(ms));
            }
            Ok(Vec::new())
        })
    }

    fn start_job(
        self: &Arc<Self>,
        work: impl FnOnce() -> Result<Vec<u8>, anyhow::Error> + Send + 'static,
    ) -> Result<u32, ()> {
        let id = {
            let mut g = self.inner.lock().expect("socket hub poisoned");
            if g.closed {
                return Err(());
            }
            g.next_id = g.next_id.wrapping_add(1).max(1);
            let id = g.next_id;
            g.jobs.insert(id, Job::Running);
            id
        };
        let hub = Arc::clone(self);
        if std::thread::Builder::new()
            .name("lacho-io".into())
            .spawn(move || hub.finish_job(id, work()))
            .is_err()
        {
            self.finish_job(id, Err(anyhow!("io thread failed")));
            return Err(());
        }
        Ok(id)
    }

    fn finish_job(&self, id: u32, result: Result<Vec<u8>, anyhow::Error>) {
        let mut g = self.inner.lock().expect("socket hub poisoned");
        if !matches!(g.jobs.get(&id), Some(Job::Running)) {
            return;
        }
        g.jobs.insert(
            id,
            match result {
                Ok(bytes) => Job::Done(bytes),
                Err(_) => Job::Failed,
            },
        );
        g.io_ready = true;
        drop(g);
        self.cv.notify_all();
    }

    /// `cap` is the guest buffer. A finished job that does not fit stays queued.
    pub(crate) fn poll_job(&self, id: u32, cap: Option<usize>) -> PollJob {
        let mut g = self.inner.lock().expect("socket hub poisoned");
        match g.jobs.get(&id) {
            Some(Job::Running) => PollJob::Pending,
            Some(Job::Failed) => {
                g.jobs.remove(&id);
                PollJob::Failed
            }
            Some(Job::Done(bytes)) => {
                if cap.is_some_and(|limit| bytes.len() > limit) {
                    PollJob::Need(bytes.len())
                } else {
                    let bytes = bytes.clone();
                    g.jobs.remove(&id);
                    PollJob::Ready(bytes)
                }
            }
            None => PollJob::Failed,
        }
    }

    pub(crate) fn memory_bytes(&self) -> u64 {
        self.memory.load(Ordering::Relaxed)
    }

    pub(crate) fn busy(&self) -> bool {
        let g = self.inner.lock().expect("socket hub poisoned");
        !g.queue.is_empty()
            || !g.inflight.is_empty()
            || g.jobs.values().any(|job| matches!(job, Job::Running))
    }

    pub(crate) fn set_memory(&self, bytes: u64) {
        self.memory.store(bytes, Ordering::Relaxed);
    }

    /// Queue one request. The receiver completes when the guest finishes the response.
    pub(crate) fn push(&self, bytes: Vec<u8>) -> Result<Receiver<Result<Vec<u8>, String>>> {
        let (done, rx) = mpsc::sync_channel(1);
        let mut g = self.inner.lock().expect("socket hub poisoned");
        if g.closed {
            bail!("app stopped");
        }
        g.next_id = g.next_id.wrapping_add(1).max(1);
        let id = g.next_id;
        g.queue.push_back(Queued { id, bytes, done });
        self.cv.notify_one();
        Ok(rx)
    }

    /// A WASI stream finished on the blocking pool. `wait` returns so the guest
    /// can poll it and run whatever else is ready.
    pub(crate) fn poke(&self) {
        let mut g = self.inner.lock().expect("socket hub poisoned");
        g.io_ready = true;
        self.cv.notify_all();
    }

    /// Block until a request is queued or the app stops. `true` when there is work.
    pub(crate) fn wait(&self) -> bool {
        let mut g = self.inner.lock().expect("socket hub poisoned");
        while g.queue.is_empty() && !g.closed && !g.io_ready {
            g = self.cv.wait(g).expect("socket hub poisoned");
        }
        g.io_ready = false;
        !g.closed
    }

    /// Copy the next request into `out` when it fits. `None` when nothing is queued.
    /// `Some(None)` when `out` is too small; the needed length is returned via the error size.
    pub(crate) fn take(&self, cap: usize) -> Take {
        let mut g = self.inner.lock().expect("socket hub poisoned");
        if g.closed {
            return Take::Closed;
        }
        let Some(front) = g.queue.front() else {
            return Take::Empty;
        };
        if front.bytes.len() > cap {
            return Take::Need(front.bytes.len());
        }
        let item = g.queue.pop_front().expect("front");
        let id = item.id;
        let bytes = item.bytes;
        g.inflight.insert(id, item.done);
        Take::Ready { id, bytes }
    }

    pub(crate) fn respond(&self, id: u32, bytes: Vec<u8>) {
        let done = self
            .inner
            .lock()
            .expect("socket hub poisoned")
            .inflight
            .remove(&id);
        if let Some(done) = done {
            let _ = done.send(Ok(bytes));
        }
    }

    pub(crate) fn dial(&self) -> Result<u32> {
        let mut g = self.inner.lock().expect("socket hub poisoned");
        if g.closed {
            bail!("app stopped");
        }
        g.next_id = g.next_id.wrapping_add(1).max(1);
        let id = g.next_id;
        g.dial.insert(id, Outbound::Open);
        Ok(id)
    }

    /// Start the addon or fetch on a host thread and return.
    /// A later call with the same bytes collects the reply.
    pub(crate) fn exchange(self: &Arc<Self>, id: u32, class: i32, request: &[u8]) -> IoReply {
        {
            let mut g = self.inner.lock().expect("socket hub poisoned");
            if g.closed {
                return IoReply::Failed;
            }
            match g.dial.get(&id) {
                // The guest polls by repeating the same bytes. Delivering the
                // reply consumes it, so the next message on this dial — even
                // the same bytes — runs again.
                Some(Outbound::Done {
                    request: prev,
                    reply,
                }) if prev.as_slice() == request => {
                    let reply = reply.clone();
                    g.dial.insert(id, Outbound::Open);
                    return IoReply::Ready(reply);
                }
                Some(Outbound::Running(prev)) if prev.as_slice() == request => {
                    return IoReply::Pending;
                }
                Some(Outbound::Running(_)) => return IoReply::Pending,
                Some(Outbound::Failed) => return IoReply::Failed,
                _ => {}
            }
            g.dial.insert(id, Outbound::Running(request.to_vec()));
        }
        let hub = Arc::clone(self);
        let owned = request.to_vec();
        let spawned = std::thread::Builder::new()
            .name("lacho-io".into())
            .spawn(move || hub.finish_exchange(id, class, owned));
        if spawned.is_err() {
            self.store_exchange(id, request.to_vec(), Err(anyhow!("io thread failed")));
            return IoReply::Failed;
        }
        IoReply::Pending
    }

    /// Block until `id`'s exchange has finished. `false` when the app has stopped.
    pub(crate) fn wait_dial(&self, id: u32) -> bool {
        let mut g = self.inner.lock().expect("socket hub poisoned");
        loop {
            if g.closed {
                return false;
            }
            match g.dial.get(&id) {
                Some(Outbound::Running(_)) => g = self.cv.wait(g).expect("socket hub poisoned"),
                _ => return true,
            }
        }
    }

    fn finish_exchange(self: Arc<Self>, id: u32, class: i32, request: Vec<u8>) {
        let result = match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            match self.ops.as_ref() {
                Some(ops) => dispatch(ops, class, &request),
                None => Err(anyhow!("this guest has no host calls")),
            }
        })) {
            Ok(result) => result,
            Err(_) => Err(anyhow!("exchange panicked")),
        };
        self.store_exchange(id, request, result);
    }

    fn store_exchange(&self, id: u32, request: Vec<u8>, result: Result<Vec<u8>>) {
        let mut g = self.inner.lock().expect("socket hub poisoned");
        if !matches!(g.dial.get(&id), Some(Outbound::Running(_))) {
            return;
        }
        g.dial.insert(
            id,
            match result {
                Ok(reply) => Outbound::Done { request, reply },
                Err(_) => Outbound::Failed,
            },
        );
        g.io_ready = true;
        drop(g);
        self.cv.notify_all();
    }

    pub(crate) fn shutdown(&self) {
        let mut g = self.inner.lock().expect("socket hub poisoned");
        if g.closed {
            return;
        }
        g.closed = true;
        for item in g.queue.drain(..) {
            let _ = item.done.send(Err("app stopped".into()));
        }
        for (_, done) in g.inflight.drain() {
            let _ = done.send(Err("app stopped".into()));
        }
        g.dial.clear();
        g.jobs.clear();
        self.cv.notify_all();
    }

    pub(crate) fn recv(
        rx: &Receiver<Result<Vec<u8>, String>>,
        timeout: Duration,
    ) -> Result<Vec<u8>, RecvTimeoutError> {
        match rx.recv_timeout(timeout) {
            Ok(Ok(bytes)) => Ok(bytes),
            Ok(Err(_)) => Err(RecvTimeoutError::Disconnected),
            Err(e) => Err(e),
        }
    }
}

fn error_frame(message: &str) -> Vec<u8> {
    let mut out = vec![1];
    out.extend_from_slice(&(message.len() as u32).to_le_bytes());
    out.extend_from_slice(message.as_bytes());
    out
}

pub(crate) enum PollJob {
    Pending,
    Failed,
    Ready(Vec<u8>),
    Need(usize),
}

fn guest_file(
    root: &std::path::Path,
    raw: &[u8],
    allow_root: bool,
) -> Result<std::path::PathBuf, String> {
    let text = std::str::from_utf8(raw).map_err(|_| "path is not utf-8".to_string())?;
    let text = if text == "/data" || text == "/data/" || text == "." || text == "./" {
        ""
    } else {
        text.trim_start_matches("/data/").trim_start_matches('/')
    };
    if text.is_empty() {
        if allow_root {
            return Ok(root.to_path_buf());
        }
        return Err("path is outside the app files".into());
    }
    if text.split('/').any(|part| part == ".." || part.is_empty()) {
        return Err("path is outside the app files".into());
    }
    Ok(root.join(text))
}

fn file_work(
    op: i32,
    dest: &std::path::Path,
    other: Option<&std::path::Path>,
    offset: i64,
    input: &[u8],
    read_len: usize,
) -> Result<Vec<u8>, anyhow::Error> {
    use std::io::{Read, Seek, SeekFrom, Write};
    match op {
        1 | 3 => {
            let mut file = std::fs::File::open(dest)?;
            if offset > 0 {
                file.seek(SeekFrom::Start(offset as u64))?;
            }
            let mut buf = vec![0u8; read_len];
            let n = file.read(&mut buf)?;
            buf.truncate(n);
            Ok(buf)
        }
        2 | 4 => {
            if let Some(parent) = dest.parent() {
                std::fs::create_dir_all(parent)?;
            }
            let mut file = std::fs::OpenOptions::new()
                .create(true)
                .write(true)
                .read(true)
                .open(dest)?;
            file.seek(SeekFrom::Start(offset.max(0) as u64))?;
            file.write_all(input)?;
            Ok(Vec::new())
        }
        5 => Ok(stat_bytes(dest)?),
        6 => Ok(list_bytes(dest)?),
        7 => {
            let Some(to) = other else {
                return Err(anyhow::anyhow!("rename needs a destination"));
            };
            if let Some(parent) = to.parent() {
                std::fs::create_dir_all(parent)?;
            }
            std::fs::rename(dest, to)?;
            Ok(Vec::new())
        }
        8 => {
            std::fs::remove_file(dest)?;
            Ok(Vec::new())
        }
        9 => {
            std::fs::remove_dir(dest)?;
            Ok(Vec::new())
        }
        _ => Err(anyhow::anyhow!("unknown file op")),
    }
}

fn stat_bytes(dest: &std::path::Path) -> Result<Vec<u8>, anyhow::Error> {
    let meta = std::fs::metadata(dest)?;
    let kind = if meta.is_dir() { 2u8 } else { 1u8 };
    let mtime = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    let mut out = vec![kind];
    out.extend_from_slice(&meta.len().to_le_bytes());
    out.extend_from_slice(&mtime.to_le_bytes());
    Ok(out)
}

fn list_bytes(dest: &std::path::Path) -> Result<Vec<u8>, anyhow::Error> {
    let mut out = Vec::new();
    for ent in std::fs::read_dir(dest)? {
        let ent = ent?;
        let name = ent.file_name();
        let name = name.to_string_lossy();
        let bytes = name.as_bytes();
        if bytes.len() > u16::MAX as usize {
            continue;
        }
        out.extend_from_slice(&(bytes.len() as u16).to_le_bytes());
        out.extend_from_slice(bytes);
        let kind = if ent.file_type().map(|t| t.is_dir()).unwrap_or(false) {
            2u8
        } else {
            1u8
        };
        out.push(kind);
    }
    Ok(out)
}

pub(crate) enum Take {
    Ready { id: u32, bytes: Vec<u8> },
    Empty,
    Need(usize),
    Closed,
}

fn dispatch(ops: &OpEnv, class: i32, request: &[u8]) -> Result<Vec<u8>> {
    match class {
        CLASS_POSTGRES => addon_wire(ops, "postgres", request),
        CLASS_VALKEY => addon_wire(ops, "valkey", request),
        CLASS_HTTP => http_exchange(ops, request),
        _ => bail!("unrecognized connection"),
    }
}

fn addon_wire(ops: &OpEnv, kind: &str, bytes: &[u8]) -> Result<Vec<u8>> {
    let packet = encode_call(&Call {
        method: "wire".into(),
        args: Value::Map(vec![("bytes".into(), Value::Bytes(bytes.to_vec()))]),
    })
    .map_err(|e| anyhow!("{e}"))?;
    let payload = abi::encode_addon_op(kind, &packet);
    let (status, reply) = ops::run(ops, abi::OP_ADDON, &payload);
    if status != abi::STATUS_OK {
        bail!("{}", String::from_utf8_lossy(&reply));
    }
    match decode_reply(&reply).map_err(|e| anyhow!("{e}"))? {
        AddonReply::Ok(Value::Bytes(b) | Value::Text(b)) => Ok(b),
        AddonReply::Ok(_) => Ok(reply),
        AddonReply::Err(e) => bail!("{e}"),
    }
}

fn http_exchange(ops: &OpEnv, raw: &[u8]) -> Result<Vec<u8>> {
    let (method, target, headers, body) = match parse_http_request(raw) {
        Ok(parsed) => parsed,
        Err(e) => return Ok(http_error(400, &e.to_string())),
    };
    let url = fetch_url(&target, &headers);
    let mut header_map = serde_json::Map::new();
    for (k, v) in &headers {
        if k.eq_ignore_ascii_case("host") || k.eq_ignore_ascii_case("content-length") {
            continue;
        }
        header_map.insert(k.clone(), serde_json::Value::String(v.clone()));
    }
    let headers_json = serde_json::to_string(&header_map)?;
    let payload = lacho_guest_io::encode_fetch_request(&url, &method, &headers_json, &body);
    let (status, reply) = ops::run(ops, abi::OP_FETCH, &payload);
    if status != abi::STATUS_OK {
        return Ok(http_error(502, &String::from_utf8_lossy(&reply)));
    }
    let (code, headers_json, body) = lacho_guest_io::parse_fetch_response(&reply)?;
    let map: serde_json::Map<String, serde_json::Value> =
        serde_json::from_str(&headers_json).unwrap_or_default();
    let header_pairs: Vec<(String, String)> = map
        .into_iter()
        .map(|(k, v)| {
            let text = match v {
                serde_json::Value::String(s) => s,
                other => other.to_string(),
            };
            (k, text)
        })
        .collect();
    Ok(encode_http_response(code, &header_pairs, &body))
}

/// Absolute-form (`GET http://host/path`) keeps the scheme the client wrote.
/// Origin-form uses the Host header and https.
fn fetch_url(target: &str, headers: &[(String, String)]) -> String {
    if target.starts_with("http://") || target.starts_with("https://") {
        return target.to_string();
    }
    let host = headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case("host"))
        .map(|(_, v)| v.as_str())
        .unwrap_or("localhost");
    if host.starts_with("http://") || host.starts_with("https://") {
        return format!("{host}{target}");
    }
    let path = if target.starts_with('/') {
        target.to_string()
    } else {
        format!("/{target}")
    };
    format!("https://{host}{path}")
}

fn http_error(status: u16, message: &str) -> Vec<u8> {
    let body = serde_json::json!({ "error": { "message": message } }).to_string();
    encode_http_response(
        status,
        &[("content-type".into(), "application/json".into())],
        body.as_bytes(),
    )
}

/// The request the edge handed us, as the HTTP/1.1 bytes `axum::serve` reads.
pub(crate) fn encode_http_request(
    method: &str,
    path: &str,
    query: &str,
    headers: &[(String, String)],
    body: &[u8],
) -> Vec<u8> {
    let target = if query.is_empty() {
        if path.is_empty() {
            "/".to_string()
        } else {
            path.to_string()
        }
    } else if path.is_empty() {
        format!("/?{query}")
    } else {
        format!("{path}?{query}")
    };
    let mut head = format!("{method} {target} HTTP/1.1\r\n");
    let mut saw_host = false;
    for (k, v) in headers {
        if k.eq_ignore_ascii_case("content-length") || k.eq_ignore_ascii_case("transfer-encoding") {
            continue;
        }
        if k.eq_ignore_ascii_case("host") {
            saw_host = true;
        }
        head.push_str(k);
        head.push_str(": ");
        head.push_str(v);
        head.push_str("\r\n");
    }
    if !saw_host {
        head.push_str("host: localhost\r\n");
    }
    head.push_str(&format!(
        "content-length: {}\r\nconnection: close\r\n\r\n",
        body.len()
    ));
    let mut out = head.into_bytes();
    out.extend_from_slice(body);
    out
}

pub(crate) fn encode_http_response(
    status: u16,
    headers: &[(String, String)],
    body: &[u8],
) -> Vec<u8> {
    let mut head = format!("HTTP/1.1 {status} OK\r\n");
    let mut saw_len = false;
    for (k, v) in headers {
        if k.eq_ignore_ascii_case("content-length") {
            saw_len = true;
        }
        head.push_str(k);
        head.push_str(": ");
        head.push_str(v);
        head.push_str("\r\n");
    }
    if !saw_len {
        head.push_str(&format!("content-length: {}\r\n", body.len()));
    }
    head.push_str("\r\n");
    let mut out = head.into_bytes();
    out.extend_from_slice(body);
    out
}

pub(crate) fn parse_http_response(bytes: &[u8]) -> Result<(u16, Vec<(String, String)>, Vec<u8>)> {
    let (status, headers, body) = split_http(bytes)?;
    let body = decode_body(&headers, body)?;
    Ok((status, headers, body))
}

fn parse_http_request(bytes: &[u8]) -> Result<(String, String, Vec<(String, String)>, Vec<u8>)> {
    let header_end = find_header_end(bytes).ok_or_else(|| anyhow!("truncated http request"))?;
    let head =
        std::str::from_utf8(&bytes[..header_end]).map_err(|_| anyhow!("http head is not utf-8"))?;
    let mut lines = head.split("\r\n");
    let request = lines.next().unwrap_or("");
    let mut parts = request.split_whitespace();
    let method = parts.next().unwrap_or("GET").to_string();
    let target = parts.next().unwrap_or("/").to_string();
    let mut headers = Vec::new();
    for line in lines {
        if line.is_empty() {
            continue;
        }
        let Some((k, v)) = line.split_once(':') else {
            continue;
        };
        headers.push((k.trim().to_string(), v.trim().to_string()));
    }
    let body = decode_body(&headers, &bytes[header_end + 4..])?;
    Ok((method, target, headers, body))
}

fn split_http(bytes: &[u8]) -> Result<(u16, Vec<(String, String)>, &[u8])> {
    let header_end = find_header_end(bytes).ok_or_else(|| anyhow!("truncated http response"))?;
    let head =
        std::str::from_utf8(&bytes[..header_end]).map_err(|_| anyhow!("http head is not utf-8"))?;
    let mut lines = head.split("\r\n");
    let status_line = lines.next().unwrap_or("");
    let status: u16 = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .ok_or_else(|| anyhow!("http status line: {status_line}"))?;
    let mut headers = Vec::new();
    for line in lines {
        if line.is_empty() {
            continue;
        }
        let Some((k, v)) = line.split_once(':') else {
            continue;
        };
        headers.push((k.trim().to_string(), v.trim().to_string()));
    }
    Ok((status, headers, &bytes[header_end + 4..]))
}

fn find_header_end(bytes: &[u8]) -> Option<usize> {
    bytes.windows(4).position(|w| w == b"\r\n\r\n")
}

fn decode_body(headers: &[(String, String)], body: &[u8]) -> Result<Vec<u8>> {
    let chunked = headers.iter().any(|(k, v)| {
        k.eq_ignore_ascii_case("transfer-encoding") && v.to_ascii_lowercase().contains("chunked")
    });
    if chunked {
        return decode_chunked(body);
    }
    if let Some((_, v)) = headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case("content-length"))
    {
        let n: usize = v.trim().parse().unwrap_or(body.len());
        let n = n.min(body.len());
        return Ok(body[..n].to_vec());
    }
    Ok(body.to_vec())
}

fn decode_chunked(mut body: &[u8]) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    while !body.is_empty() {
        let line_end = body
            .windows(2)
            .position(|w| w == b"\r\n")
            .ok_or_else(|| anyhow!("truncated chunk"))?;
        let line = std::str::from_utf8(&body[..line_end]).map_err(|_| anyhow!("chunk size"))?;
        let size = usize::from_str_radix(line.trim().split(';').next().unwrap_or("0"), 16)
            .map_err(|_| anyhow!("chunk size"))?;
        body = &body[line_end + 2..];
        if size == 0 {
            break;
        }
        if body.len() < size + 2 {
            bail!("truncated chunk");
        }
        out.extend_from_slice(&body[..size]);
        body = &body[size + 2..];
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn request_and_response_round_trip() {
        let raw = encode_http_request(
            "GET",
            "/hi",
            "x=1",
            &[("accept".into(), "text/plain".into())],
            b"",
        );
        let text = String::from_utf8(raw).unwrap();
        assert!(text.starts_with("GET /hi?x=1 HTTP/1.1\r\n"));
        assert!(text.contains("content-length: 0\r\n"));
        let resp = encode_http_response(
            201,
            &[("content-type".into(), "text/plain".into())],
            b"hello",
        );
        let (status, headers, body) = parse_http_response(&resp).unwrap();
        assert_eq!(status, 201);
        assert_eq!(body, b"hello");
        assert!(headers.iter().any(|(k, _)| k == "content-type"));
    }

    #[test]
    fn absolute_form_keeps_the_scheme() {
        let headers = vec![("host".into(), "localhost:8080".into())];
        assert_eq!(
            fetch_url("http://localhost:8080/v1/me", &headers),
            "http://localhost:8080/v1/me"
        );
        assert_eq!(
            fetch_url("/v1/me", &headers),
            "https://localhost:8080/v1/me"
        );
    }
}
