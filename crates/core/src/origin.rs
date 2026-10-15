//! Guest fetches to the control-plane API run in-process.

use std::sync::Arc;

use axum::body::Body;
use http::header::{HeaderName, HeaderValue, CONTENT_LENGTH};
use http_body_util::BodyExt;
use lacho_guest_io::ParsedFetchRequest;
use tower::ServiceExt;

use crate::Core;

impl Core {
    /// Hostnames the dashboard (and any system app) uses to reach `/v1`.
    pub fn api_origin_hosts(&self) -> Vec<String> {
        let mut hosts = vec![format!("api.{}", self.config.public_base)];
        for app in &self.config.system_apps {
            hosts.push(self.config.public_host_for_app(&app.app_id));
            hosts.extend(app.hosts.iter().cloned());
        }
        hosts
    }

    /// Register the API as an in-process egress origin. Safe to call more than once.
    pub fn attach_api_origin(&self) {
        let Ok(handle) = tokio::runtime::Handle::try_current() else {
            tracing::warn!("no tokio runtime; system apps cannot fetch /v1 in-process");
            return;
        };
        let api = crate::api::router(self.clone());
        let hosts = self.api_origin_hosts();
        self.runtime.register_origin(
            hosts,
            Arc::new(move |req| handle.block_on(dispatch(api.clone(), req))),
        );
    }
}

async fn dispatch(
    api: axum::Router,
    req: &ParsedFetchRequest,
) -> Result<(u16, String, Vec<u8>), String> {
    let uri: http::Uri = req.url.parse().map_err(|e| format!("invalid url: {e}"))?;
    let path = uri.path_and_query().map(|p| p.as_str()).unwrap_or("/");
    let method = http::Method::from_bytes(req.method.as_bytes())
        .map_err(|e| format!("invalid method: {e}"))?;
    let mut builder = http::Request::builder().method(method).uri(path);
    if let Some(host) = uri.host() {
        builder = builder.header("host", host);
    }
    if !req.headers_json.is_empty() && req.headers_json != "{}" {
        let map: serde_json::Map<String, serde_json::Value> =
            serde_json::from_str(&req.headers_json)
                .map_err(|e| format!("headers must be JSON object: {e}"))?;
        for (k, v) in map {
            if k.eq_ignore_ascii_case("host") || k.eq_ignore_ascii_case("content-length") {
                continue;
            }
            let name = HeaderName::from_bytes(k.as_bytes())
                .map_err(|e| format!("invalid header name {k}: {e}"))?;
            let value = header_value(&v);
            let hv = HeaderValue::from_str(&value)
                .map_err(|e| format!("invalid header value for {k}: {e}"))?;
            builder = builder.header(name, hv);
        }
    }
    let request = builder
        .body(Body::from(req.body.clone()))
        .map_err(|e| format!("build request: {e}"))?;
    let response = match api.oneshot(request).await {
        Ok(r) => r,
        Err(e) => match e {},
    };
    let (parts, body) = response.into_parts();
    let bytes = body
        .collect()
        .await
        .map_err(|e| format!("read body: {e}"))?
        .to_bytes();
    let mut headers = serde_json::Map::new();
    for (name, value) in parts.headers.iter() {
        if name == CONTENT_LENGTH {
            continue;
        }
        headers.insert(
            name.as_str().to_string(),
            serde_json::Value::String(value.to_str().unwrap_or("").to_string()),
        );
    }
    let headers_json = serde_json::to_string(&headers).map_err(|e| e.to_string())?;
    Ok((parts.status.as_u16(), headers_json, bytes.to_vec()))
}

fn header_value(v: &serde_json::Value) -> String {
    match v {
        serde_json::Value::String(s) => s.clone(),
        serde_json::Value::Null => String::new(),
        serde_json::Value::Array(items) => items
            .iter()
            .filter_map(|item| item.as_str())
            .collect::<Vec<_>>()
            .join(", "),
        other => other.to_string(),
    }
}
