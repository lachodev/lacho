use serde_json::{json, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

const SESSION: &str = "lacho_session";
const ORG: &str = "lacho_org";

#[derive(Clone)]
pub struct Session {
    pub origin: String,
    pub token: Option<String>,
    pub org: Option<String>,
}

#[derive(Debug)]
pub struct ApiError {
    pub status: u16,
    pub message: String,
}

impl std::fmt::Display for ApiError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

pub fn session(headers: &axum::http::HeaderMap) -> Session {
    let host = header(headers, "host").unwrap_or_else(|| "localhost".into());
    let proto = header(headers, "x-forwarded-proto").unwrap_or_else(|| "http".into());
    Session {
        origin: format!("{proto}://{host}"),
        token: cookie(headers, SESSION),
        org: cookie(headers, ORG),
    }
}

pub fn header(headers: &axum::http::HeaderMap, name: &str) -> Option<String> {
    headers
        .get(name)
        .and_then(|v| v.to_str().ok())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

pub fn cookie(headers: &axum::http::HeaderMap, name: &str) -> Option<String> {
    headers
        .get_all(axum::http::header::COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(';'))
        .filter_map(|c| c.trim().split_once('='))
        .find(|(k, _)| *k == name)
        .map(|(_, v)| v.to_string())
        .filter(|s| !s.is_empty())
}

pub fn set_cookie(name: &str, value: &str, max_age: i64) -> String {
    format!("{name}={value}; Path=/; HttpOnly; SameSite=Lax; Max-Age={max_age}")
}

pub fn clear_cookie(name: &str) -> String {
    format!("{name}=; Path=/; HttpOnly; SameSite=Lax; Max-Age=0")
}

impl Session {
    pub async fn get(&self, path: &str) -> Result<Value, ApiError> {
        self.call("GET", path, None).await
    }

    pub async fn send(&self, method: &str, path: &str, body: Value) -> Result<Value, ApiError> {
        self.call(method, path, Some(body)).await
    }

    pub async fn delete(&self, path: &str) -> Result<Value, ApiError> {
        self.call("DELETE", path, None).await
    }

    /// Forward a raw body. Used for a project archive; JSON calls stay on `send`.
    pub async fn post_bytes(
        &self,
        path: &str,
        content_type: &str,
        body: Vec<u8>,
    ) -> Result<Value, ApiError> {
        self.exchange("POST", path, &[("content-type", content_type)], &body)
            .await
    }

    async fn call(&self, method: &str, path: &str, body: Option<Value>) -> Result<Value, ApiError> {
        match body {
            Some(body) => {
                let bytes = serde_json::to_vec(&body).map_err(|e| ApiError {
                    status: 500,
                    message: e.to_string(),
                })?;
                self.exchange(
                    method,
                    path,
                    &[("content-type", "application/json")],
                    &bytes,
                )
                .await
            }
            None => self.exchange(method, path, &[], &[]).await,
        }
    }

    /// One HTTP/1.1 request on a `TcpStream`. The address is unused: the host
    /// reads the bytes and fetches the absolute URL.
    async fn exchange(
        &self,
        method: &str,
        path: &str,
        headers: &[(&str, &str)],
        body: &[u8],
    ) -> Result<Value, ApiError> {
        let url = format!("{}{path}", self.origin);
        let mut extra = Vec::with_capacity(headers.len() + 1);
        if let Some(token) = &self.token {
            extra.push(("authorization", format!("Bearer {token}")));
        }
        for (k, v) in headers {
            extra.push((*k, (*v).to_string()));
        }
        let pairs: Vec<(&str, &str)> = extra.iter().map(|(k, v)| (*k, v.as_str())).collect();
        let request = encode_request(method, &url, &pairs, body);
        let mut stream = tokio::net::TcpStream::connect("0.0.0.0:0")
            .await
            .map_err(|e| ApiError {
                status: 502,
                message: e.to_string(),
            })?;
        stream.write_all(&request).await.map_err(io_err)?;
        stream.flush().await.map_err(io_err)?;
        let mut buf = Vec::new();
        stream.read_to_end(&mut buf).await.map_err(io_err)?;
        let (status, resp_body) = parse_response(&buf)?;
        outcome(status, &resp_body)
    }
}

fn encode_request(method: &str, url: &str, headers: &[(&str, &str)], body: &[u8]) -> Vec<u8> {
    let mut head = format!("{method} {url} HTTP/1.1\r\n");
    if let Some(host) = url
        .strip_prefix("https://")
        .or_else(|| url.strip_prefix("http://"))
        .and_then(|rest| rest.split('/').next())
    {
        head.push_str("host: ");
        head.push_str(host);
        head.push_str("\r\n");
    }
    for (k, v) in headers {
        head.push_str(k);
        head.push_str(": ");
        head.push_str(v);
        head.push_str("\r\n");
    }
    head.push_str(&format!(
        "content-length: {}\r\nconnection: close\r\n\r\n",
        body.len()
    ));
    let mut out = head.into_bytes();
    out.extend_from_slice(body);
    out
}

fn parse_response(bytes: &[u8]) -> Result<(u16, Vec<u8>), ApiError> {
    let end = bytes
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .ok_or_else(|| ApiError {
            status: 502,
            message: "truncated http response".into(),
        })?;
    let head = std::str::from_utf8(&bytes[..end]).map_err(|_| ApiError {
        status: 502,
        message: "http head is not utf-8".into(),
    })?;
    let mut lines = head.split("\r\n");
    let status = lines
        .next()
        .unwrap_or("")
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .unwrap_or(502);
    let mut len = None;
    for line in lines {
        let Some((k, v)) = line.split_once(':') else {
            continue;
        };
        if k.eq_ignore_ascii_case("content-length") {
            len = v.trim().parse().ok();
        }
    }
    let rest = &bytes[end + 4..];
    let body = match len {
        Some(n) => rest.get(..n).unwrap_or(rest).to_vec(),
        None => rest.to_vec(),
    };
    Ok((status, body))
}

fn io_err(e: std::io::Error) -> ApiError {
    ApiError {
        status: 502,
        message: e.to_string(),
    }
}

fn outcome(status: u16, body: &[u8]) -> Result<Value, ApiError> {
    if status == 204 {
        return Ok(json!({ "ok": true }));
    }
    let value = if body.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(body)
            .unwrap_or_else(|_| json!({ "raw": String::from_utf8_lossy(body) }))
    };
    if (200..300).contains(&status) {
        Ok(value)
    } else {
        Err(ApiError {
            status,
            message: value
                .pointer("/error/message")
                .and_then(Value::as_str)
                .unwrap_or("request failed")
                .to_string(),
        })
    }
}
