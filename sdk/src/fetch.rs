//! Outbound HTTP. Requests run on the host, metered against the app's egress
//! limits; private and blocked hosts are refused.

use serde::de::DeserializeOwned;
use serde::Serialize;

use lacho_guest_io::abi;

use crate::op::{self, HostOp};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FetchRequest {
    pub url: String,
    pub method: String,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl FetchRequest {
    pub fn new(method: &str, url: impl Into<String>) -> Self {
        Self {
            url: url.into(),
            method: method.to_ascii_uppercase(),
            headers: Vec::new(),
            body: Vec::new(),
        }
    }

    pub fn get(url: impl Into<String>) -> Self {
        Self::new("GET", url)
    }

    pub fn post(url: impl Into<String>) -> Self {
        Self::new("POST", url)
    }

    pub fn header(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
        self.headers.push((name.into(), value.into()));
        self
    }

    pub fn bearer(self, token: &str) -> Self {
        self.header("authorization", format!("Bearer {token}"))
    }

    pub fn body(mut self, body: impl Into<Vec<u8>>) -> Self {
        self.body = body.into();
        self
    }

    pub fn json<T: Serialize + ?Sized>(self, value: &T) -> serde_json::Result<Self> {
        let body = serde_json::to_vec(value)?;
        Ok(self.header("content-type", "application/json").body(body))
    }

    /// `application/x-www-form-urlencoded` body.
    pub fn form(self, fields: &[(&str, &str)]) -> Self {
        let body = fields
            .iter()
            .map(|(k, v)| format!("{}={}", form_encode(k), form_encode(v)))
            .collect::<Vec<_>>()
            .join("&");
        self.header("content-type", "application/x-www-form-urlencoded")
            .body(body)
    }

    /// Repeated header names are joined with `, ` (the host takes a JSON object).
    fn encode(&self) -> Vec<u8> {
        let mut map = serde_json::Map::new();
        for (k, v) in &self.headers {
            let key = k.to_ascii_lowercase();
            match map.get_mut(&key) {
                Some(serde_json::Value::String(prev)) => {
                    prev.push_str(", ");
                    prev.push_str(v);
                }
                _ => {
                    map.insert(key, serde_json::Value::String(v.clone()));
                }
            }
        }
        let headers = serde_json::Value::Object(map).to_string();
        lacho_guest_io::encode_fetch_request(&self.url, &self.method, &headers, &self.body)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FetchResponse {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl FetchResponse {
    pub fn ok(&self) -> bool {
        (200..300).contains(&self.status)
    }

    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }

    pub fn text(&self) -> String {
        String::from_utf8_lossy(&self.body).into_owned()
    }

    pub fn json<T: DeserializeOwned>(&self) -> serde_json::Result<T> {
        serde_json::from_slice(&self.body)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FetchError {
    /// The host did not send the request (blocked, rate limited, timeout, DNS).
    Refused(String),
    /// The host's reply could not be read.
    Protocol(String),
}

impl std::fmt::Display for FetchError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            FetchError::Refused(m) => write!(f, "fetch refused: {m}"),
            FetchError::Protocol(m) => write!(f, "fetch failed: {m}"),
        }
    }
}

impl std::error::Error for FetchError {}

fn decode(bytes: &[u8]) -> Result<FetchResponse, FetchError> {
    let (status, headers_json, body) = lacho_guest_io::parse_fetch_response(bytes)
        .map_err(|e| FetchError::Protocol(e.to_string()))?;
    let headers: Vec<(String, String)> = if headers_json.is_empty() {
        Vec::new()
    } else {
        serde_json::from_str::<serde_json::Map<String, serde_json::Value>>(&headers_json)
            .map_err(|e| FetchError::Protocol(format!("response headers: {e}")))?
            .into_iter()
            .map(|(k, v)| match v {
                serde_json::Value::String(s) => (k, s),
                other => (k, other.to_string()),
            })
            .collect()
    };
    Ok(FetchResponse {
        status,
        headers,
        body,
    })
}

async fn finish(pending: HostOp) -> Result<FetchResponse, FetchError> {
    let (status, bytes) = pending.await;
    if status != abi::STATUS_OK {
        return Err(FetchError::Refused(String::from_utf8_lossy(&bytes).into_owned()));
    }
    decode(&bytes)
}

/// Send one request and wait for the response. Other requests to the app
/// run while this one waits.
pub async fn fetch(req: FetchRequest) -> Result<FetchResponse, FetchError> {
    finish(op::submit(abi::OP_FETCH, &req.encode())).await
}

/// Send requests concurrently. Results keep the input order.
pub async fn fetch_all(reqs: Vec<FetchRequest>) -> Vec<Result<FetchResponse, FetchError>> {
    let pending: Vec<HostOp> = reqs.iter().map(|r| op::submit(abi::OP_FETCH, &r.encode())).collect();
    let mut out = Vec::with_capacity(pending.len());
    for p in pending {
        out.push(finish(p).await);
    }
    out
}

fn form_encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => out.push(b as char),
            b' ' => out.push('+'),
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn request_encodes_headers_as_one_object() {
        let req = FetchRequest::post("https://api.example.com/x")
            .header("Accept", "a")
            .header("accept", "b")
            .bearer("t")
            .form(&[("q", "a b&c")]);
        let parsed = lacho_guest_io::parse_fetch_request(&req.encode()).unwrap();
        assert_eq!(parsed.method, "POST");
        let headers: serde_json::Value = serde_json::from_str(&parsed.headers_json).unwrap();
        assert_eq!(headers["accept"], "a, b");
        assert_eq!(headers["authorization"], "Bearer t");
        assert_eq!(parsed.body, b"q=a+b%26c");
    }

    #[test]
    fn upstream_errors_are_responses() {
        let upstream = lacho_guest_io::encode_fetch_response(502, r#"{"server":"x"}"#, b"bad gateway");
        let resp = decode(&upstream).unwrap();
        assert_eq!(resp.status, 502);
        assert_eq!(resp.header("Server"), Some("x"));
    }

    #[test]
    fn off_host_fetch_is_refused() {
        assert!(matches!(
            op::poll_now(fetch(FetchRequest::get("https://example.com"))),
            Err(FetchError::Refused(_))
        ));
    }
}
