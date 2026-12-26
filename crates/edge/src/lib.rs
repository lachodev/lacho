//! The public door, on Pingora in-process: TLS with SNI, ACME HTTP-01, the
//! HTTPS redirect, then each request goes to the API, a static file, or the
//! app's guest. No upstream hops.

pub mod statics;
mod tls;

use std::net::SocketAddr;
use std::sync::Arc;

use anyhow::{Context, Result};
use async_trait::async_trait;
use bytes::Bytes;
use http::{HeaderMap, HeaderValue, Method, StatusCode};
use http_body_util::BodyExt;
use lacho_core::analytics;
use lacho_core::edge_state::Route;
use lacho_core::Core;
use pingora::apps::{HttpPersistentSettings, HttpServerApp, ReusedHttpStream};
use pingora::http::ResponseHeader;
use pingora::listeners::tls::TlsSettings;
use pingora::protocols::http::ServerSession;
use pingora::server::ShutdownWatch;
use pingora::services::listening::Service;
use tokio::io::AsyncReadExt;
use tower::ServiceExt;

const ACME_PREFIX: &str = "/.well-known/acme-challenge/";
const HOP_BY_HOP: &[&str] = &[
    "connection",
    "keep-alive",
    "proxy-connection",
    "transfer-encoding",
    "upgrade",
    "te",
    "trailer",
    "proxy-authorization",
    "proxy-authenticate",
];
const CHUNK: usize = 64 * 1024;

#[derive(Clone, Debug, Default)]
pub struct EdgeConfig {
    pub http: Option<SocketAddr>,
    pub https: Option<SocketAddr>,
    /// Plain HTTP answers 301 to HTTPS (ACME HTTP-01 still answers on HTTP).
    pub redirect_https: bool,
}

/// Serve until `shutdown` turns true.
pub async fn serve(core: Core, cfg: EdgeConfig, shutdown: ShutdownWatch) -> Result<()> {
    let api = lacho_core::api::router(core.clone());
    let mut services = Vec::new();
    if let Some(addr) = cfg.http {
        check_bind(addr)?;
        let app = EdgeApp {
            core: core.clone(),
            api: api.clone(),
            tls: false,
            redirect_https: cfg.redirect_https && cfg.https.is_some(),
        };
        let mut svc = Service::new("lacho-http".into(), app);
        svc.add_tcp(&addr.to_string());
        tracing::info!("edge http on {addr}");
        services.push(tokio::spawn(run_service(svc, shutdown.clone())));
    }
    if let Some(addr) = cfg.https {
        check_bind(addr)?;
        let app = EdgeApp {
            core: core.clone(),
            api,
            tls: true,
            redirect_https: false,
        };
        let mut settings =
            TlsSettings::with_callbacks(Box::new(tls::SniCerts::new(core.edge.clone())))
                .map_err(|e| anyhow::anyhow!("tls settings: {e}"))?;
        settings.enable_h2();
        let mut svc = Service::new("lacho-https".into(), app);
        svc.add_tls_with_settings(&addr.to_string(), None, settings);
        tracing::info!("edge https on {addr}");
        services.push(tokio::spawn(run_service(svc, shutdown.clone())));
    }
    for s in services {
        s.await.context("edge listener")?;
    }
    Ok(())
}

async fn run_service(mut svc: Service<EdgeApp>, shutdown: ShutdownWatch) {
    pingora::services::Service::start_service(&mut svc, None, shutdown, 1).await;
}

/// Pingora panics when a listener cannot bind; fail with an error first.
fn check_bind(addr: SocketAddr) -> Result<()> {
    std::net::TcpListener::bind(addr)
        .map(drop)
        .with_context(|| format!("bind {addr}"))
}

struct EdgeApp {
    core: Core,
    api: axum::Router,
    tls: bool,
    redirect_https: bool,
}

/// What one request resolved to.
enum Target {
    Api,
    Static {
        dir: std::path::PathBuf,
        route: String,
        status: u16,
    },
    Guest(String),
    NoApp,
    NotFound,
}

#[async_trait]
impl HttpServerApp for EdgeApp {
    async fn process_new_http(
        self: &Arc<Self>,
        mut session: ServerSession,
        shutdown: &ShutdownWatch,
    ) -> Option<ReusedHttpStream> {
        match session.read_request().await {
            Ok(true) => {}
            _ => return None,
        }
        session.set_keepalive(if *shutdown.borrow() { None } else { Some(60) });
        if let Err(e) = self.handle(&mut session).await {
            tracing::debug!("edge request failed: {e}");
            return None;
        }
        let settings = HttpPersistentSettings::for_session(&session);
        match session.finish().await {
            Ok(stream) => stream.map(|s| ReusedHttpStream::new(s, Some(settings))),
            Err(_) => None,
        }
    }
}

impl EdgeApp {
    async fn handle(&self, s: &mut ServerSession) -> pingora::Result<()> {
        let req = s.req_header();
        let host = request_host(req).unwrap_or_default();
        let path = req.uri.path().to_string();
        let path_and_query = req
            .uri
            .path_and_query()
            .map(|p| p.as_str().to_string())
            .unwrap_or_else(|| "/".into());

        if let Some(token) = path
            .strip_prefix(ACME_PREFIX)
            .filter(|t| !t.is_empty() && !t.contains('/'))
        {
            if let Some(body) = self.core.edge.acme_http01(token) {
                return respond(s, 200, &[("content-type", "text/plain")], Bytes::from(body)).await;
            }
        }
        if self.redirect_https {
            let location = format!("https://{host}{path_and_query}");
            return respond(s, 301, &[("location", &location)], Bytes::new()).await;
        }

        let analytics = self
            .core
            .edge
            .route(&host)
            .is_some_and(|r| r.site.analytics);
        if analytics && path.starts_with("/_lacho/") {
            if let Some(done) = self.analytics(s, &path, &host).await {
                return done;
            }
        }

        match self.target(&host, &path, s) {
            Target::Api => self.api(s, &host).await,
            Target::Static { dir, route, status } => {
                self.static_file(s, &dir, &route, status, analytics).await
            }
            Target::Guest(app) => self.guest(s, &app, &host, analytics).await,
            Target::NoApp => {
                page(
                    s,
                    404,
                    "No app here",
                    &format!("Nothing is deployed at {host}."),
                )
                .await
            }
            Target::NotFound => page(s, 404, "Not found", "This page does not exist.").await,
        }
    }

    fn target(&self, host: &str, path: &str, s: &ServerSession) -> Target {
        let config = &self.core.config;
        if host == format!("api.{}", config.public_base) {
            return Target::Api;
        }
        let Some(route) = self.core.edge.route(host) else {
            return Target::NoApp;
        };
        if config.is_system_app(&route.app_id) && is_api_path(path) {
            return Target::Api;
        }
        self.app_target(route, path, s)
    }

    fn app_target(&self, route: Route, path: &str, s: &ServerSession) -> Target {
        decide(
            &route,
            path,
            matches!(s.req_header().method, Method::GET | Method::HEAD),
        )
    }

    /// The tracker and its event endpoint. `None`: not ours, route as usual.
    async fn analytics(
        &self,
        s: &mut ServerSession,
        path: &str,
        host: &str,
    ) -> Option<pingora::Result<()>> {
        let method = s.req_header().method.clone();
        if path == analytics::SCRIPT_PATH && matches!(method, Method::GET | Method::HEAD) {
            return Some(
                respond(
                    s,
                    200,
                    &[
                        ("content-type", "text/javascript; charset=utf-8"),
                        ("cache-control", "public, max-age=3600"),
                    ],
                    Bytes::from_static(analytics::SCRIPT.as_bytes()),
                )
                .await,
            );
        }
        if path != analytics::EVENT_PATH || method != Method::POST {
            return None;
        }
        let route = self.core.edge.route(host)?;
        let body = match read_body(s, analytics::MAX_EVENT_BYTES).await {
            Ok(Some(b)) => b,
            Ok(None) => return Some(too_large(s).await),
            Err(e) => return Some(Err(e)),
        };
        self.core.analytics.record(analytics::Hit {
            app_id: route.app_id.clone(),
            host: host.to_string(),
            ip: s.client_addr().and_then(|a| a.as_inet()).map(|a| a.ip()),
            user_agent: header_str(s.req_header().headers.get("user-agent")).to_string(),
            body,
            ts: std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs() as i64)
                .unwrap_or(0),
        });
        Some(respond(s, 202, &[("cache-control", "no-store")], Bytes::new()).await)
    }

    async fn static_file(
        &self,
        s: &mut ServerSession,
        dir: &std::path::Path,
        route: &str,
        status: u16,
        analytics: bool,
    ) -> pingora::Result<()> {
        let accept = header_str(s.req_header().headers.get("accept-encoding")).to_string();
        let file = match statics::open(dir, route, &accept) {
            Ok(f) => f,
            Err(_) => return page(s, 404, "Not found", "This page does not exist.").await,
        };
        if analytics && file.content_type.starts_with("text/html") {
            return self.static_html_with_tracker(s, dir, route, status).await;
        }
        let vary = statics::has_variants(dir, route);
        let mut header = ResponseHeader::build(status, Some(6))?;
        header.insert_header("content-type", file.content_type)?;
        header.insert_header("cache-control", file.cache_control)?;
        header.insert_header("etag", &file.etag)?;
        if vary {
            header.insert_header("vary", "accept-encoding")?;
        }
        if let Some(enc) = file.encoding {
            header.insert_header("content-encoding", enc)?;
        }
        if status == 200
            && statics::not_modified(
                s.req_header()
                    .headers
                    .get("if-none-match")
                    .and_then(|v| v.to_str().ok()),
                &file.etag,
            )
        {
            header.set_status(304)?;
            s.write_response_header(Box::new(header)).await?;
            return s.finish_body().await;
        }
        header.insert_header("content-length", file.len.to_string())?;
        let head = s.req_header().method == Method::HEAD;
        s.write_response_header(Box::new(header)).await?;
        if head || file.len == 0 {
            return s.finish_body().await;
        }
        let mut f = match tokio::fs::File::open(&file.path).await {
            Ok(f) => f,
            Err(_) => return Err(pingora::Error::new_str("static file vanished")),
        };
        let mut left = file.len;
        let mut buf = vec![0u8; CHUNK.min(file.len as usize)];
        while left > 0 {
            let n = f
                .read(&mut buf)
                .await
                .map_err(|_| pingora::Error::new_str("read static file"))?;
            if n == 0 {
                break;
            }
            left = left.saturating_sub(n as u64);
            s.write_response_body(Bytes::copy_from_slice(&buf[..n]), left == 0)
                .await?;
        }
        if left > 0 {
            return Err(pingora::Error::new_str("static file shrank while serving"));
        }
        Ok(())
    }

    /// An HTML file with the tracker added. Read whole and sent uncompressed;
    /// pages are small.
    async fn static_html_with_tracker(
        &self,
        s: &mut ServerSession,
        dir: &std::path::Path,
        route: &str,
        status: u16,
    ) -> pingora::Result<()> {
        let file = match statics::open(dir, route, "") {
            Ok(f) => f,
            Err(_) => return page(s, 404, "Not found", "This page does not exist.").await,
        };
        let raw = match tokio::fs::read(&file.path).await {
            Ok(b) => b,
            Err(_) => return Err(pingora::Error::new_str("static file vanished")),
        };
        let body = analytics::inject(&raw).unwrap_or(raw);
        let etag = format!("{}-a\"", file.etag.trim_end_matches('"'));
        if status == 200
            && statics::not_modified(
                s.req_header()
                    .headers
                    .get("if-none-match")
                    .and_then(|v| v.to_str().ok()),
                &etag,
            )
        {
            let mut header = ResponseHeader::build(304, Some(3))?;
            header.insert_header("cache-control", file.cache_control)?;
            header.insert_header("etag", &etag)?;
            s.write_response_header(Box::new(header)).await?;
            return s.finish_body().await;
        }
        respond(
            s,
            status,
            &[
                ("content-type", file.content_type),
                ("cache-control", file.cache_control),
                ("etag", &etag),
            ],
            Bytes::from(body),
        )
        .await
    }

    async fn guest(
        &self,
        s: &mut ServerSession,
        app: &str,
        host: &str,
        analytics: bool,
    ) -> pingora::Result<()> {
        let body = match read_body(s, self.core.config.max_upload_bytes).await? {
            Some(b) => b,
            None => return too_large(s).await,
        };
        let req = s.req_header();
        let mut headers = Vec::with_capacity(req.headers.len() + 3);
        for (name, value) in req.headers.iter() {
            let name = name.as_str();
            if HOP_BY_HOP.contains(&name) || name == "host" || name.starts_with("x-forwarded-") {
                continue;
            }
            if let Ok(v) = value.to_str() {
                headers.push((name.to_string(), v.to_string()));
            }
        }
        headers.push(("host".into(), host.to_string()));
        headers.push(("x-forwarded-host".into(), host.to_string()));
        headers.push((
            "x-forwarded-proto".into(),
            if self.tls { "https" } else { "http" }.into(),
        ));
        if let Some(ip) = client_ip(s) {
            headers.push(("x-forwarded-for".into(), ip));
        }
        let request = lacho_runtime::Request {
            method: req.method.as_str().to_string(),
            path: req.uri.path().to_string(),
            query: req.uri.query().unwrap_or("").to_string(),
            headers,
            body,
        };
        let head = req.method == Method::HEAD;
        let rt = self.core.runtime.clone();
        let app_id = app.to_string();
        let reply = match rt.serve_async(&app_id, request).await {
            Ok(r) => r,
            Err(e) => {
                let status = e.status();
                tracing::debug!(app, "guest error: {e}");
                return page(s, status, reason(status), &e.to_string()).await;
            }
        };
        let mut reply = reply;
        if analytics && is_plain_html(&reply.headers) {
            if let Some(body) = analytics::inject(&reply.body) {
                reply.body = body;
                reply
                    .headers
                    .retain(|(n, _)| !n.eq_ignore_ascii_case("etag"));
            }
        }
        let mut header = ResponseHeader::build(reply.status, Some(reply.headers.len() + 1))?;
        for (name, value) in &reply.headers {
            let lower = name.to_ascii_lowercase();
            if HOP_BY_HOP.contains(&lower.as_str()) || lower == "content-length" {
                continue;
            }
            header.append_header(lower, value.as_str())?;
        }
        header.insert_header("content-length", reply.body.len().to_string())?;
        s.write_response_header(Box::new(header)).await?;
        if head || reply.body.is_empty() || matches!(reply.status, 204 | 304) {
            return s.finish_body().await;
        }
        s.write_response_body(Bytes::from(reply.body), true).await
    }

    async fn api(&self, s: &mut ServerSession, host: &str) -> pingora::Result<()> {
        let body = match read_body(s, self.core.config.max_upload_bytes).await? {
            Some(b) => b,
            None => return too_large(s).await,
        };
        let req = s.req_header();
        let mut builder = http::Request::builder()
            .method(req.method.clone())
            .uri(req.uri.path_and_query().map(|p| p.as_str()).unwrap_or("/"));
        let headers = builder.headers_mut().expect("fresh builder");
        for (name, value) in req.headers.iter() {
            if HOP_BY_HOP.contains(&name.as_str()) || name.as_str().starts_with("x-forwarded-") {
                continue;
            }
            headers.append(name.clone(), value.clone());
        }
        set(headers, "host", host);
        set(
            headers,
            "x-forwarded-proto",
            if self.tls { "https" } else { "http" },
        );
        if let Some(ip) = client_ip(s) {
            set(headers, "x-forwarded-for", &ip);
        }
        let head = req.method == Method::HEAD;
        let request = builder
            .body(axum::body::Body::from(body))
            .map_err(|_| pingora::Error::new_str("bad request"))?;
        let response = match self.api.clone().oneshot(request).await {
            Ok(r) => r,
            Err(e) => match e {},
        };
        let (parts, mut body) = response.into_parts();
        let mut header = ResponseHeader::build(parts.status, Some(parts.headers.len() + 1))?;
        for (name, value) in parts.headers.iter() {
            if HOP_BY_HOP.contains(&name.as_str()) {
                continue;
            }
            header.append_header(name.clone(), value.clone())?;
        }
        let no_body = head
            || matches!(
                parts.status,
                StatusCode::NO_CONTENT | StatusCode::NOT_MODIFIED
            );
        if !no_body && !parts.headers.contains_key(http::header::CONTENT_LENGTH) && !s.is_http2() {
            header.insert_header("transfer-encoding", "chunked")?;
        }
        s.write_response_header(Box::new(header)).await?;
        if no_body {
            return s.finish_body().await;
        }
        while let Some(frame) = body.frame().await {
            let Ok(frame) = frame else {
                return Err(pingora::Error::new_str("api body error"));
            };
            if let Ok(data) = frame.into_data() {
                if !data.is_empty() {
                    s.write_response_body(data, false).await?;
                }
            }
        }
        s.finish_body().await
    }
}

/// Static hit, then static-only prefixes, then the guest, then misses.
fn decide(route: &Route, path: &str, readable: bool) -> Target {
    let site = &route.site;
    if let (true, Some(dir)) = (readable, &site.static_dir) {
        if let Some(found) = statics::lookup(&site.files, path) {
            return Target::Static {
                dir: dir.clone(),
                route: found.to_string(),
                status: 200,
            };
        }
    }
    let static_only = site.static_prefixes.iter().any(|p| prefix_matches(path, p));
    let guest_prefix = site.guest_prefixes.iter().any(|p| prefix_matches(path, p));
    // A guest without `spa` owns every miss. With `spa`, page navigations are
    // the React app and only the declared prefixes wake the backend.
    if site.guest && !static_only && (!site.spa || guest_prefix) {
        return Target::Guest(route.app_id.clone());
    }
    let Some(dir) = &site.static_dir else {
        return if site.guest && !static_only {
            Target::Guest(route.app_id.clone())
        } else if site.guest {
            Target::NotFound
        } else {
            Target::NoApp
        };
    };
    if readable && site.spa && !static_only {
        if let Some(index) = statics::spa_fallback(&site.files, path) {
            return Target::Static {
                dir: dir.clone(),
                route: index.to_string(),
                status: 200,
            };
        }
    }
    if site.guest && !static_only {
        return Target::Guest(route.app_id.clone());
    }
    let not_found = site.not_found.clone().or_else(|| {
        site.files
            .contains("/404.html")
            .then(|| "/404.html".to_string())
    });
    match not_found.filter(|p| site.files.contains(p)) {
        Some(page) if readable => Target::Static {
            dir: dir.clone(),
            route: page,
            status: 404,
        },
        _ => Target::NotFound,
    }
}

/// An HTML reply the edge can safely edit: `text/html`, not compressed.
fn is_plain_html(headers: &[(String, String)]) -> bool {
    let get = |k: &str| {
        headers
            .iter()
            .find(|(n, _)| n.eq_ignore_ascii_case(k))
            .map(|(_, v)| v.to_ascii_lowercase())
    };
    get("content-type").is_some_and(|t| t.starts_with("text/html"))
        && get("content-encoding").is_none_or(|e| e.trim() == "identity")
}

fn prefix_matches(path: &str, prefix: &str) -> bool {
    let prefix = prefix.trim_end_matches('/');
    prefix.is_empty() || path == prefix || path.starts_with(&format!("{prefix}/"))
}

fn is_api_path(path: &str) -> bool {
    path == "/v1" || path.starts_with("/v1/") || path.starts_with("/hooks/") || path == "/health"
}

fn set(headers: &mut HeaderMap, name: &'static str, value: &str) {
    if let Ok(v) = HeaderValue::from_str(value) {
        headers.insert(name, v);
    }
}

/// Read and drop what is left of an oversized body (bounded in bytes and
/// time) so the client sees the 413 instead of a connection reset.
async fn too_large(s: &mut ServerSession) -> pingora::Result<()> {
    const DRAIN_BYTES: usize = 16 << 20;
    let mut drained = 0usize;
    let _ = tokio::time::timeout(std::time::Duration::from_secs(3), async {
        while let Ok(Some(chunk)) = s.read_request_body().await {
            drained += chunk.len();
            if drained > DRAIN_BYTES {
                break;
            }
        }
    })
    .await;
    s.set_keepalive(None);
    page(
        s,
        413,
        "Request too large",
        "The request body is over the limit.",
    )
    .await
}

/// `None` when the body is over `limit`.
async fn read_body(s: &mut ServerSession, limit: usize) -> pingora::Result<Option<Vec<u8>>> {
    if let Some(len) = s
        .req_header()
        .headers
        .get("content-length")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse::<usize>().ok())
    {
        if len > limit {
            return Ok(None);
        }
    }
    let mut body = Vec::new();
    while let Some(chunk) = s.read_request_body().await? {
        if body.len() + chunk.len() > limit {
            return Ok(None);
        }
        body.extend_from_slice(&chunk);
    }
    Ok(Some(body))
}

fn client_ip(s: &ServerSession) -> Option<String> {
    s.client_addr()
        .and_then(|a| a.as_inet())
        .map(|a| a.ip().to_string())
}

fn header_str(v: Option<&HeaderValue>) -> &str {
    v.and_then(|v| v.to_str().ok()).unwrap_or("")
}

fn request_host(req: &pingora::http::RequestHeader) -> Option<String> {
    let raw = req
        .headers
        .get("host")
        .and_then(|v| v.to_str().ok())
        .map(str::to_string)
        .or_else(|| req.uri.authority().map(|a| a.as_str().to_string()))?;
    let host = strip_port(raw.trim())
        .trim_end_matches('.')
        .to_ascii_lowercase();
    (!host.is_empty()).then_some(host)
}

fn strip_port(host: &str) -> &str {
    if let Some(rest) = host.strip_prefix('[') {
        return rest.split_once(']').map(|(h, _)| h).unwrap_or(host);
    }
    match host.rsplit_once(':') {
        Some((h, port)) if port.chars().all(|c| c.is_ascii_digit()) => h,
        _ => host,
    }
}

async fn respond(
    s: &mut ServerSession,
    status: u16,
    headers: &[(&str, &str)],
    body: Bytes,
) -> pingora::Result<()> {
    let mut header = ResponseHeader::build(status, Some(headers.len() + 1))?;
    for (k, v) in headers {
        header.insert_header(k.to_string(), *v)?;
    }
    header.insert_header("content-length", body.len().to_string())?;
    s.write_response_header(Box::new(header)).await?;
    if body.is_empty() || s.req_header().method == Method::HEAD {
        return s.finish_body().await;
    }
    s.write_response_body(body, true).await
}

async fn page(
    s: &mut ServerSession,
    status: u16,
    title: &str,
    message: &str,
) -> pingora::Result<()> {
    let html = format!(
        "<!doctype html><html><head><meta charset=\"utf-8\"><meta name=\"viewport\" content=\"width=device-width\"><title>{status} {t}</title>\
<style>body{{font:15px/1.5 system-ui,sans-serif;display:grid;place-items:center;min-height:100vh;margin:0;color:#111;background:#fafafa}}\
main{{text-align:center}}h1{{font-size:20px;margin:0 0 6px}}p{{margin:0;color:#666}}</style></head>\
<body><main><h1>{t}</h1><p>{m}</p></main></body></html>",
        t = escape(title),
        m = escape(message)
    );
    respond(
        s,
        status,
        &[
            ("content-type", "text/html; charset=utf-8"),
            ("cache-control", "no-store"),
        ],
        Bytes::from(html),
    )
    .await
}

fn reason(status: u16) -> &'static str {
    match status {
        404 => "Not deployed",
        429 => "Too many requests",
        503 => "Unavailable",
        504 => "Timed out",
        _ => "App error",
    }
}

fn escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ports_are_stripped() {
        assert_eq!(strip_port("a.test:8443"), "a.test");
        assert_eq!(strip_port("a.test"), "a.test");
        assert_eq!(strip_port("[::1]:80"), "::1");
        assert_eq!(strip_port("[::1]"), "::1");
    }

    fn site(files: &[&str], guest: bool, spa: bool, prefixes: &[&str]) -> Route {
        Route {
            app_id: "a".into(),
            site: Arc::new(lacho_core::edge_state::Site {
                static_dir: Some("/r/static".into()),
                files: files.iter().map(|s| s.to_string()).collect(),
                guest,
                spa,
                static_prefixes: prefixes.iter().map(|s| s.to_string()).collect(),
                guest_prefixes: Vec::new(),
                not_found: None,
                analytics: false,
            }),
        }
    }

    fn name(t: Target) -> String {
        match t {
            Target::Api => "api".into(),
            Target::Static { route, status, .. } => format!("{status} {route}"),
            Target::Guest(_) => "guest".into(),
            Target::NoApp => "noapp".into(),
            Target::NotFound => "404".into(),
        }
    }

    #[test]
    fn routing_decisions() {
        let spa = site(&["/index.html", "/a.js"], false, true, &[]);
        assert_eq!(name(decide(&spa, "/a.js", true)), "200 /a.js");
        assert_eq!(name(decide(&spa, "/deep/link", true)), "200 /index.html");
        assert_eq!(name(decide(&spa, "/gone.js", true)), "404");
        assert_eq!(name(decide(&spa, "/", false)), "404");

        let plain = site(&["/index.html", "/404.html"], false, false, &[]);
        assert_eq!(name(decide(&plain, "/deep/link", true)), "404 /404.html");

        let app = site(&["/logo.svg", "/assets/x.js"], true, false, &["/assets"]);
        assert_eq!(name(decide(&app, "/logo.svg", true)), "200 /logo.svg");
        assert_eq!(name(decide(&app, "/logo.svg", false)), "guest");
        assert_eq!(name(decide(&app, "/api/x", true)), "guest");
        assert_eq!(
            name(decide(&app, "/assets/missing.js", true)),
            "404",
            "static prefixes never wake the guest"
        );
        assert_eq!(name(decide(&app, "/assetsX", true)), "guest");

        let empty = Route {
            app_id: "a".into(),
            site: Arc::default(),
        };
        assert_eq!(name(decide(&empty, "/", true)), "noapp");

        let mut hybrid = site(&["/index.html", "/assets/app.js"], true, true, &["/assets"]);
        {
            let site = Arc::make_mut(&mut hybrid.site);
            site.guest_prefixes = vec!["/api".into()];
        }
        assert_eq!(name(decide(&hybrid, "/apps/web", true)), "200 /index.html");
        assert_eq!(name(decide(&hybrid, "/api/session", true)), "guest");
        assert_eq!(name(decide(&hybrid, "/apps/web", false)), "guest");
        assert_eq!(name(decide(&hybrid, "/assets/missing.js", true)), "404");

        // Inertia/Go: template index.html is not in `files`, so `/` is the guest.
        let inertia = site(&["/assets/app.js"], true, true, &["/assets"]);
        assert_eq!(name(decide(&inertia, "/", true)), "guest");
        assert_eq!(name(decide(&inertia, "/login", true)), "guest");
        assert_eq!(
            name(decide(&inertia, "/assets/app.js", true)),
            "200 /assets/app.js"
        );
    }

    #[test]
    fn api_paths() {
        assert!(is_api_path("/v1/orgs"));
        assert!(is_api_path("/v1"));
        assert!(is_api_path("/hooks/github"));
        assert!(!is_api_path("/v10"));
        assert!(!is_api_path("/login"));
    }
}
