//! Binary host↔guest request/response wire format. HTTP terminates at the host edge.
use std::collections::HashMap;

use anyhow::{anyhow, bail, Result};

/// The event-driven guest ABI.
///
/// The host starts tasks with `lacho_start(task, kind, ptr, len)`. While a
/// task runs, the guest asks the host for work with
/// `lacho_host::submit(op_kind, ptr, len) -> op`. The call returns at once;
/// the host runs the operation off the guest and later delivers the result
/// with `lacho_wake(op, status, ptr, len)`. A task ends with
/// `lacho_host::finish(task, status, ptr, len)`. Many tasks can be in flight
/// in one instance; the guest only runs inside one of these calls.
///
/// The host never calls back into the guest from inside an import, and it
/// writes `ptr..len` into a buffer it reuses, so the guest copies inputs
/// before returning.
pub mod abi {
    /// `lacho_start` kinds.
    pub const TASK_INIT: i32 = 0;
    pub const TASK_REQUEST: i32 = 1;
    pub const TASK_COMMAND: i32 = 2;

    /// `lacho_host::submit` kinds.
    pub const OP_FETCH: i32 = 1;
    pub const OP_ADDON: i32 = 2;
    pub const OP_VFS: i32 = 3;
    pub const OP_SLEEP: i32 = 4;

    /// Status of a finished task or a completed operation.
    pub const STATUS_OK: i32 = 0;
    /// The payload is a UTF-8 error message.
    pub const STATUS_ERROR: i32 = 1;
    pub const STATUS_NOT_FOUND: i32 = 2;

    /// First byte of an `OP_VFS` payload; the rest is the path.
    pub const VFS_READ: u8 = 0;
    pub const VFS_LIST: u8 = 1;
    pub const VFS_EXISTS: u8 = 2;

    /// `OP_ADDON` payload: addon kind, then one addon-protocol packet.
    pub fn encode_addon_op(kind: &str, packet: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(4 + kind.len() + packet.len());
        out.extend_from_slice(&(kind.len() as u32).to_le_bytes());
        out.extend_from_slice(kind.as_bytes());
        out.extend_from_slice(packet);
        out
    }

    pub fn parse_addon_op(bytes: &[u8]) -> Option<(&str, &[u8])> {
        let len = u32::from_le_bytes(bytes.get(..4)?.try_into().ok()?) as usize;
        let kind = std::str::from_utf8(bytes.get(4..4 + len)?).ok()?;
        Some((kind, &bytes[4 + len..]))
    }
}

pub const REQ_MAGIC: u32 = 0x005A_4F30; // "0OZ\0"
pub const RESP_MAGIC: u32 = 0x015A_4F30; // "1OZ\0"
pub const FETCH_REQ_MAGIC: u32 = 0x025A_4F30; // "2OZ\0"
pub const FETCH_RESP_MAGIC: u32 = 0x035A_4F30; // "3OZ\0"
pub const VERSION: u32 = 1;

/// Reserved: the host strips it from inbound requests.
pub const REQUEST_ID_HEADER: &str = "x-lacho-request-id";

fn read_u32(bytes: &[u8], off: &mut usize) -> Result<u32> {
    let end = off
        .checked_add(4)
        .ok_or_else(|| anyhow!("truncated header"))?;
    if end > bytes.len() {
        bail!("truncated u32");
    }
    let v = u32::from_le_bytes(bytes[*off..end].try_into()?);
    *off = end;
    Ok(v)
}

fn read_bytes<'a>(bytes: &'a [u8], off: &mut usize, len: usize) -> Result<&'a [u8]> {
    let end = off
        .checked_add(len)
        .ok_or_else(|| anyhow!("truncated payload"))?;
    if end > bytes.len() {
        bail!("truncated payload");
    }
    let slice = &bytes[*off..end];
    *off = end;
    Ok(slice)
}

fn read_str(bytes: &[u8], off: &mut usize, len: usize) -> Result<String> {
    let slice = read_bytes(bytes, off, len)?;
    Ok(String::from_utf8_lossy(slice).into_owned())
}

fn decode_query_component(s: &str) -> String {
    percent_decode(&s.replace('+', " "))
}

fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hex = &bytes[i + 1..i + 3];
            if hex.iter().all(|b| b.is_ascii_hexdigit()) {
                if let Ok(v) = u8::from_str_radix(std::str::from_utf8(hex).unwrap_or(""), 16) {
                    out.push(v);
                    i += 3;
                    continue;
                }
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

pub fn parse_query_map(raw: &str) -> HashMap<String, String> {
    let mut map = HashMap::new();
    if raw.is_empty() {
        return map;
    }
    for pair in raw.split('&') {
        if pair.is_empty() {
            continue;
        }
        if let Some((k, v)) = pair.split_once('=') {
            map.insert(decode_query_component(k), decode_query_component(v));
        } else {
            map.insert(decode_query_component(pair), String::new());
        }
    }
    map
}

#[derive(Debug)]
pub struct ParsedRequest {
    pub method: String,
    pub path: String,
    pub query_raw: String,
    /// Wire form is a list of pairs, same as Node `rawHeaders`.
    /// Joining Cookie / collecting Set-Cookie is IncomingMessage's job.
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

pub fn parse_request(bytes: &[u8]) -> Result<ParsedRequest> {
    let mut off = 0;
    if read_u32(bytes, &mut off)? != REQ_MAGIC {
        bail!("bad request magic");
    }
    if read_u32(bytes, &mut off)? != VERSION {
        bail!("unsupported request version");
    }
    let method_len = read_u32(bytes, &mut off)? as usize;
    let path_len = read_u32(bytes, &mut off)? as usize;
    let query_len = read_u32(bytes, &mut off)? as usize;
    let header_count = read_u32(bytes, &mut off)? as usize;
    let body_len = read_u32(bytes, &mut off)? as usize;

    let method = read_str(bytes, &mut off, method_len)?;
    let path = read_str(bytes, &mut off, path_len)?;
    let query_raw = read_str(bytes, &mut off, query_len)?;

    let mut headers = Vec::with_capacity(header_count);
    for _ in 0..header_count {
        let name_len = read_u32(bytes, &mut off)? as usize;
        let name = read_str(bytes, &mut off, name_len)?;
        let value_len = read_u32(bytes, &mut off)? as usize;
        let value = read_str(bytes, &mut off, value_len)?;
        headers.push((name, value));
    }

    let body = read_bytes(bytes, &mut off, body_len)?.to_vec();
    Ok(ParsedRequest {
        method,
        path,
        query_raw,
        headers,
        body,
    })
}

pub fn encode_request(
    method: &str,
    path: &str,
    query: &str,
    headers: &[(String, String)],
    body: &[u8],
) -> Vec<u8> {
    let mut out = Vec::with_capacity(28 + method.len() + path.len() + query.len() + body.len());
    out.extend_from_slice(&REQ_MAGIC.to_le_bytes());
    out.extend_from_slice(&VERSION.to_le_bytes());
    out.extend_from_slice(&(method.len() as u32).to_le_bytes());
    out.extend_from_slice(&(path.len() as u32).to_le_bytes());
    out.extend_from_slice(&(query.len() as u32).to_le_bytes());
    out.extend_from_slice(&(headers.len() as u32).to_le_bytes());
    out.extend_from_slice(&(body.len() as u32).to_le_bytes());
    out.extend_from_slice(method.as_bytes());
    out.extend_from_slice(path.as_bytes());
    out.extend_from_slice(query.as_bytes());
    for (name, value) in headers {
        out.extend_from_slice(&(name.len() as u32).to_le_bytes());
        out.extend_from_slice(name.as_bytes());
        out.extend_from_slice(&(value.len() as u32).to_le_bytes());
        out.extend_from_slice(value.as_bytes());
    }
    out.extend_from_slice(body);
    out
}

pub fn encode_response(
    status: u16,
    headers: &[(String, String)],
    body: &[u8],
    wal: &str,
) -> Vec<u8> {
    let mut out = Vec::new();
    encode_response_into(&mut out, status, headers, body, wal);
    out
}

pub fn encode_response_into(
    out: &mut Vec<u8>,
    status: u16,
    headers: &[(String, String)],
    body: &[u8],
    wal: &str,
) {
    let wal_bytes = wal.as_bytes();
    out.clear();
    out.reserve(20 + body.len() + wal_bytes.len());
    out.extend_from_slice(&RESP_MAGIC.to_le_bytes());
    out.extend_from_slice(&status.to_le_bytes());
    out.extend_from_slice(&(headers.len() as u32).to_le_bytes());
    out.extend_from_slice(&(body.len() as u32).to_le_bytes());
    out.extend_from_slice(&(wal_bytes.len() as u32).to_le_bytes());
    for (name, value) in headers {
        out.extend_from_slice(&(name.len() as u32).to_le_bytes());
        out.extend_from_slice(name.as_bytes());
        out.extend_from_slice(&(value.len() as u32).to_le_bytes());
        out.extend_from_slice(value.as_bytes());
    }
    out.extend_from_slice(body);
    out.extend_from_slice(wal_bytes);
}

pub fn parse_response(bytes: &[u8]) -> Result<(u16, Vec<(String, String)>, Vec<u8>, String)> {
    let mut off = 0;
    if read_u32(bytes, &mut off)? != RESP_MAGIC {
        bail!("bad response magic");
    }
    let status = u16::from_le_bytes(
        bytes
            .get(off..off + 2)
            .ok_or_else(|| anyhow!("truncated status"))?
            .try_into()?,
    );
    off += 2;
    let header_count = read_u32(bytes, &mut off)? as usize;
    let body_len = read_u32(bytes, &mut off)? as usize;
    let wal_len = read_u32(bytes, &mut off)? as usize;

    let mut headers = Vec::new();
    for _ in 0..header_count {
        let name_len = read_u32(bytes, &mut off)? as usize;
        let name = read_str(bytes, &mut off, name_len)?;
        let value_len = read_u32(bytes, &mut off)? as usize;
        let value = read_str(bytes, &mut off, value_len)?;
        headers.push((name, value));
    }

    let body = read_bytes(bytes, &mut off, body_len)?.to_vec();
    let wal = if wal_len == 0 {
        String::new()
    } else {
        read_str(bytes, &mut off, wal_len)?
    };
    Ok((status, headers, body, wal))
}

#[derive(Debug)]
pub struct ParsedFetchRequest {
    pub url: String,
    pub method: String,
    pub headers_json: String,
    pub body: Vec<u8>,
}

pub fn encode_fetch_request(url: &str, method: &str, headers_json: &str, body: &[u8]) -> Vec<u8> {
    let mut out =
        Vec::with_capacity(24 + url.len() + method.len() + headers_json.len() + body.len());
    out.extend_from_slice(&FETCH_REQ_MAGIC.to_le_bytes());
    out.extend_from_slice(&VERSION.to_le_bytes());
    out.extend_from_slice(&(url.len() as u32).to_le_bytes());
    out.extend_from_slice(&(method.len() as u32).to_le_bytes());
    out.extend_from_slice(&(headers_json.len() as u32).to_le_bytes());
    out.extend_from_slice(&(body.len() as u32).to_le_bytes());
    out.extend_from_slice(url.as_bytes());
    out.extend_from_slice(method.as_bytes());
    out.extend_from_slice(headers_json.as_bytes());
    out.extend_from_slice(body);
    out
}

pub fn parse_fetch_request(bytes: &[u8]) -> Result<ParsedFetchRequest> {
    let mut off = 0;
    if read_u32(bytes, &mut off)? != FETCH_REQ_MAGIC {
        bail!("bad fetch request magic");
    }
    if read_u32(bytes, &mut off)? != VERSION {
        bail!("unsupported fetch request version");
    }
    let url_len = read_u32(bytes, &mut off)? as usize;
    let method_len = read_u32(bytes, &mut off)? as usize;
    let headers_len = read_u32(bytes, &mut off)? as usize;
    let body_len = read_u32(bytes, &mut off)? as usize;
    Ok(ParsedFetchRequest {
        url: read_str(bytes, &mut off, url_len)?,
        method: read_str(bytes, &mut off, method_len)?,
        headers_json: read_str(bytes, &mut off, headers_len)?,
        body: read_bytes(bytes, &mut off, body_len)?.to_vec(),
    })
}

pub fn encode_fetch_response(status: u16, headers_json: &str, body: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(16 + headers_json.len() + body.len());
    out.extend_from_slice(&FETCH_RESP_MAGIC.to_le_bytes());
    out.extend_from_slice(&status.to_le_bytes());
    out.extend_from_slice(&(headers_json.len() as u32).to_le_bytes());
    out.extend_from_slice(&(body.len() as u32).to_le_bytes());
    out.extend_from_slice(headers_json.as_bytes());
    out.extend_from_slice(body);
    out
}

pub fn parse_fetch_response(bytes: &[u8]) -> Result<(u16, String, Vec<u8>)> {
    let mut off = 0;
    if read_u32(bytes, &mut off)? != FETCH_RESP_MAGIC {
        bail!("bad fetch response magic");
    }
    let status = u16::from_le_bytes(
        bytes
            .get(off..off + 2)
            .ok_or_else(|| anyhow!("truncated fetch status"))?
            .try_into()?,
    );
    off += 2;
    let headers_len = read_u32(bytes, &mut off)? as usize;
    let body_len = read_u32(bytes, &mut off)? as usize;
    let headers_json = read_str(bytes, &mut off, headers_len)?;
    let body = read_bytes(bytes, &mut off, body_len)?.to_vec();
    Ok((status, headers_json, body))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn query_percent_decode() {
        let q = parse_query_map("title=hello%20world&x=1%2B2");
        assert_eq!(q.get("title"), Some(&"hello world".to_string()));
        assert_eq!(q.get("x"), Some(&"1+2".to_string()));
    }

    #[test]
    fn roundtrip() {
        let req = encode_request("GET", "/todos", "", &[], b"");
        let parsed = parse_request(&req).unwrap();
        assert_eq!(parsed.method, "GET");
        assert_eq!(parsed.path, "/todos");
        let resp = encode_response(
            200,
            &[("content-type".into(), "application/json".into())],
            b"{}",
            "",
        );
        let (status, _, body, wal) = parse_response(&resp).unwrap();
        assert_eq!(status, 200);
        assert_eq!(body, b"{}");
        assert!(wal.is_empty());
    }

    #[test]
    fn parse_request_keeps_every_header_pair() {
        let req = encode_request(
            "GET",
            "/api/auth/callback/github",
            "state=s",
            &[
                ("cookie".into(), "a=1".into()),
                ("Cookie".into(), "b=2".into()),
                ("host".into(), "dashboard.lacho.dev".into()),
            ],
            b"",
        );
        let parsed = parse_request(&req).unwrap();
        assert_eq!(
            parsed.headers,
            vec![
                ("cookie".into(), "a=1".into()),
                ("Cookie".into(), "b=2".into()),
                ("host".into(), "dashboard.lacho.dev".into()),
            ]
        );
    }

    #[test]
    fn fetch_roundtrip() {
        let req = encode_fetch_request(
            "https://api.example.com/v1/x",
            "POST",
            r#"{"accept":"application/json"}"#,
            b"{}",
        );
        let parsed = parse_fetch_request(&req).unwrap();
        assert_eq!(parsed.url, "https://api.example.com/v1/x");
        assert_eq!(parsed.method, "POST");
        let resp = encode_fetch_response(200, r#"{"content-type":"text/plain"}"#, b"ok");
        let (status, headers, body) = parse_fetch_response(&resp).unwrap();
        assert_eq!(status, 200);
        assert!(headers.contains("text/plain"));
        assert_eq!(body, b"ok");
    }

    #[test]
    fn addon_op_roundtrip() {
        let op = abi::encode_addon_op("sqlite", b"LAC1...");
        assert_eq!(abi::parse_addon_op(&op), Some(("sqlite", b"LAC1...".as_slice())));
        assert_eq!(abi::parse_addon_op(&op[..6]), None);
    }

    #[test]
    fn response_roundtrip_keeps_relative_location_with_query() {
        let resp = encode_response(
            302,
            &[("location".into(), "/?error=invalid_code".into())],
            b"",
            "",
        );
        let (status, headers, body, _) = parse_response(&resp).unwrap();
        assert_eq!(status, 302);
        assert_eq!(
            headers,
            vec![("location".into(), "/?error=invalid_code".into())]
        );
        assert!(body.is_empty());
    }
}
