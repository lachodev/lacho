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
    dial: HashMap<u32, Vec<u8>>,
    next_id: u32,
    closed: bool,
}

/// Shared by the guest thread, which blocks inside a host import, and the
/// request thread, which only touches this queue.
pub(crate) struct SockHub {
    inner: Mutex<HubInner>,
    cv: Condvar,
    memory: AtomicU64,
    ops: Option<Arc<OpEnv>>,
    /// Last sqlite reply that did not fit in the guest buffer. The retry
    /// reads it instead of running the statement again.
    sqlite_hold: Mutex<Option<(Vec<u8>, Vec<u8>, Vec<u8>)>>,
}

impl SockHub {
    pub(crate) fn new(ops: Option<Arc<OpEnv>>) -> Arc<Self> {
        Arc::new(Self {
            inner: Mutex::new(HubInner {
                queue: VecDeque::new(),
                inflight: HashMap::new(),
                dial: HashMap::new(),
                next_id: 0,
                closed: false,
            }),
            cv: Condvar::new(),
            memory: AtomicU64::new(0),
            ops,
            sqlite_hold: Mutex::new(None),
        })
    }

    /// Run one sqlite `exec` and return the reply frame the shim understands.
    pub(crate) fn sqlite_exec(&self, sql: &[u8], params: &[u8]) -> Result<Vec<u8>> {
        if let Some((held_sql, held_params, reply)) = self
            .sqlite_hold
            .lock()
            .expect("sqlite hold poisoned")
            .take()
        {
            if held_sql == sql && held_params == params {
                return Ok(reply);
            }
        }
        let ops = self
            .ops
            .as_ref()
            .ok_or_else(|| anyhow!("this guest has no host calls"))?;
        crate::sqlite_door::exec(ops, sql, params)
    }

    pub(crate) fn hold_sqlite(&self, sql: Vec<u8>, params: Vec<u8>, reply: Vec<u8>) {
        *self.sqlite_hold.lock().expect("sqlite hold poisoned") = Some((sql, params, reply));
    }

    pub(crate) fn memory_bytes(&self) -> u64 {
        self.memory.load(Ordering::Relaxed)
    }

    pub(crate) fn busy(&self) -> bool {
        let g = self.inner.lock().expect("socket hub poisoned");
        !g.queue.is_empty() || !g.inflight.is_empty()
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

    /// Block until a request is queued or the app stops. `true` when there is work.
    pub(crate) fn wait(&self) -> bool {
        let mut g = self.inner.lock().expect("socket hub poisoned");
        while g.queue.is_empty() && !g.closed {
            g = self.cv.wait(g).expect("socket hub poisoned");
        }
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
        g.dial.insert(id, Vec::new());
        Ok(id)
    }

    /// Run a classified outbound write once and remember the bytes for a short buffer.
    pub(crate) fn exchange(&self, id: u32, class: i32, request: &[u8]) -> Result<Vec<u8>> {
        {
            let g = self.inner.lock().expect("socket hub poisoned");
            if g.closed {
                bail!("app stopped");
            }
            if let Some(cached) = g.dial.get(&id) {
                if !cached.is_empty() {
                    return Ok(cached.clone());
                }
            }
        }
        let ops = self
            .ops
            .as_ref()
            .ok_or_else(|| anyhow!("this guest has no host calls"))?;
        let bytes = dispatch(ops, class, request)?;
        self.inner
            .lock()
            .expect("socket hub poisoned")
            .dial
            .insert(id, bytes.clone());
        Ok(bytes)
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
