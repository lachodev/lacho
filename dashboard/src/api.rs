use lacho_sdk::fetch::{fetch, FetchError, FetchRequest};
use serde_json::{json, Value};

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

    async fn call(&self, method: &str, path: &str, body: Option<Value>) -> Result<Value, ApiError> {
        let mut req = FetchRequest::new(method, format!("{}{path}", self.origin));
        if let Some(token) = &self.token {
            req = req.bearer(token);
        }
        if let Some(body) = &body {
            req = req.json(body).map_err(|e| ApiError {
                status: 500,
                message: e.to_string(),
            })?;
        }
        let resp = fetch(req).await.map_err(|e| match e {
            FetchError::Refused(m) => ApiError {
                status: 502,
                message: m,
            },
            FetchError::Protocol(m) => ApiError {
                status: 502,
                message: m,
            },
        })?;
        if resp.status == 204 {
            return Ok(json!({ "ok": true }));
        }
        let value = if resp.body.is_empty() {
            Value::Null
        } else {
            resp.json()
                .unwrap_or_else(|_| json!({ "raw": resp.text() }))
        };
        if resp.ok() {
            Ok(value)
        } else {
            Err(ApiError {
                status: resp.status,
                message: value
                    .pointer("/error/message")
                    .and_then(Value::as_str)
                    .unwrap_or("request failed")
                    .to_string(),
            })
        }
    }
}
