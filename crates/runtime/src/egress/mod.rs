//! Host-mediated outbound HTTP for guests (`OP_FETCH`).

mod blocklist;
mod ssrf;
mod stream;

pub(crate) use stream::StreamTarget;

use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{anyhow, bail, Context, Result};
use lacho_guest_io::{encode_fetch_response, parse_fetch_request, ParsedFetchRequest};
use reqwest::blocking::Client;
use reqwest::header::{HeaderMap, HeaderName, HeaderValue, CONTENT_LENGTH, USER_AGENT};
use reqwest::redirect::{Attempt, Policy};
use reqwest::Url;

use blocklist::{BlocklistConfig, SharedBlocklist};
use ssrf::validate_egress_url;

use crate::limits::EffectiveLimits;
use crate::now_ms;
use crate::orgs::OrgTable;

pub use blocklist::BlocklistConfig as EgressBlocklistConfig;

#[derive(Clone, Default)]
pub struct EgressConfig {
    pub blocklist: BlocklistConfig,
    /// `host:port` origins guests may reach even though they are private or
    /// blocked (services on the operator's network).
    pub allow: Vec<String>,
}

/// In-process origin: the host answers this fetch without opening a socket.
pub type LocalOrigin =
    Arc<dyn Fn(&ParsedFetchRequest) -> Result<(u16, String, Vec<u8>), String> + Send + Sync>;

pub struct EgressGate {
    client: OffThreadDrop<Client>,
    blocklist: Arc<SharedBlocklist>,
    allow: Arc<Vec<String>>,
    origins: Mutex<HashMap<String, LocalOrigin>>,
    streams: stream::StreamOrigins,
    per_app: Mutex<HashMap<String, RateWindow>>,
}

fn allowed(allow: &[String], url: &Url) -> bool {
    let (Some(host), Some(port)) = (url.host_str(), url.port_or_known_default()) else {
        return false;
    };
    let origin = format!("{}:{port}", host.to_ascii_lowercase());
    allow.iter().any(|a| a.eq_ignore_ascii_case(&origin))
}

struct RateWindow {
    window_start_ms: u64,
    count: u32,
}

pub struct FetchCallContext {
    pub app_id: String,
    pub durable_dir: PathBuf,
    pub limits: EffectiveLimits,
    pub last_used_ms: Arc<AtomicU64>,
    pub gate: Arc<EgressGate>,
    /// Usage meter. `None` in unit tests.
    pub orgs: Option<Arc<OrgTable>>,
}

impl Clone for FetchCallContext {
    fn clone(&self) -> Self {
        Self {
            app_id: self.app_id.clone(),
            durable_dir: self.durable_dir.clone(),
            limits: self.limits.clone(),
            last_used_ms: Arc::clone(&self.last_used_ms),
            gate: Arc::clone(&self.gate),
            orgs: self.orgs.clone(),
        }
    }
}

/// Run one `OP_FETCH` payload. `Err` is the reason the request was refused
/// or failed; it is also written to the app logs.
pub(crate) fn run_fetch(ctx: &FetchCallContext, payload: &[u8]) -> Result<Vec<u8>, String> {
    ctx.last_used_ms.store(now_ms(), Ordering::Relaxed);
    let req = match parse_fetch_request(payload) {
        Ok(r) => r,
        Err(e) => {
            report_fetch_error(ctx, &format!("{e:#}"), None, None);
            return Err(e.to_string());
        }
    };
    let (method, url) = (req.method.clone(), req.url.clone());
    match ctx.gate.execute(ctx, req) {
        Ok((status, headers, body)) => Ok(encode_fetch_response(status, &headers, &body)),
        Err(e) => {
            report_fetch_error(ctx, &format!("{e:#}"), Some(&method), Some(&url));
            Err(format!("{e:#}"))
        }
    }
}

fn report_fetch_error(
    ctx: &FetchCallContext,
    detail: &str,
    method: Option<&str>,
    url: Option<&str>,
) {
    let line = match (method, url) {
        (Some(method), Some(url)) => {
            format!("{} {} {} failed: {detail}", ctx.app_id, method, url)
        }
        _ => format!("{} fetch failed: {detail}", ctx.app_id),
    };
    tracing::info!("{line}");
    if !ctx.durable_dir.as_os_str().is_empty() {
        if let Err(e) = crate::app_logs::append(&ctx.durable_dir, "error", "host", &line) {
            tracing::warn!("{} fetch error log write failed: {e:#}", ctx.app_id);
        }
    }
}

/// `reqwest::blocking::Client` owns a tokio runtime that panics when dropped
/// on an async worker, so the last handle is always released on its own thread.
struct OffThreadDrop<T: Send + 'static>(Option<T>);

impl<T: Send + 'static> std::ops::Deref for OffThreadDrop<T> {
    type Target = T;
    fn deref(&self) -> &T {
        self.0.as_ref().expect("value present until drop")
    }
}

impl<T: Send + 'static> Drop for OffThreadDrop<T> {
    fn drop(&mut self) {
        if let Some(value) = self.0.take() {
            let _ = std::thread::spawn(move || drop(value)).join();
        }
    }
}

impl EgressGate {
    /// Safe to call from inside an async runtime.
    pub fn new(config: &EgressConfig) -> Result<Self> {
        std::thread::scope(|s| {
            s.spawn(|| Self::build(config))
                .join()
                .map_err(|_| anyhow!("egress client build panicked"))?
        })
    }

    fn build(config: &EgressConfig) -> Result<Self> {
        let blocklist = SharedBlocklist::new(&config.blocklist, &Self::feed_client()?)?;
        blocklist.spawn_refresh(config.blocklist.clone(), Self::feed_client()?);

        let blocklist_for_redirect = Arc::clone(&blocklist);
        let allow = Arc::new(config.allow.clone());
        let allow_for_redirect = Arc::clone(&allow);
        // native-tls: OS CA bundle via OpenSSL (curl works; rustls webpki does not
        // for GitHub's Sep 2026 Sectigo E46 chain).
        // Bind IPv4: api.github.com often has AAAA; a blackholed v6 path burns the
        // 5s egress cap and OAuth clients map that to a failed profile fetch.
        // gzip/deflate: GitHub (and others) may send Content-Encoding without us
        // asking. Without decode, GET /user is HTTP 200 of binary.
        let client = Client::builder()
            .local_address(IpAddr::V4(Ipv4Addr::UNSPECIFIED))
            .redirect(Policy::custom(move |attempt: Attempt| {
                if attempt.previous().len() >= 3 {
                    return attempt.error("egress redirect limit exceeded");
                }
                let url = attempt.url();
                if allowed(&allow_for_redirect, url) {
                    return attempt.follow();
                }
                if let Err(e) = validate_egress_url(url) {
                    return attempt.error(format!("egress redirect blocked: {e}"));
                }
                let host = url.host_str().unwrap_or_default().to_string();
                if blocklist_for_redirect.is_blocked(&host) {
                    return attempt.error(format!("egress redirect host blocked: {host}"));
                }
                attempt.follow()
            }))
            .build()
            .context("build egress HTTP client")?;

        Ok(Self {
            client: OffThreadDrop(Some(client)),
            blocklist,
            allow,
            origins: Mutex::new(HashMap::new()),
            streams: stream::StreamOrigins::default(),
            per_app: Mutex::new(HashMap::new()),
        })
    }

    /// Route fetches for these hostnames to `handler` instead of the network.
    /// Hosts are matched case-insensitively, any port.
    pub fn register_origin(
        &self,
        hosts: impl IntoIterator<Item = impl Into<String>>,
        handler: LocalOrigin,
    ) {
        let mut origins = self.origins.lock().expect("origins poisoned");
        for host in hosts {
            let host = host
                .into()
                .trim()
                .trim_end_matches('.')
                .to_ascii_lowercase();
            if !host.is_empty() {
                origins.insert(host, Arc::clone(&handler));
            }
        }
    }

    fn local(&self, url: &Url) -> Option<LocalOrigin> {
        let host = url.host_str()?.trim_end_matches('.').to_ascii_lowercase();
        self.origins.lock().ok()?.get(&host).cloned()
    }

    fn feed_client() -> Result<Client> {
        Client::builder()
            .timeout(Duration::from_secs(120))
            .build()
            .context("build egress blocklist HTTP client")
    }

    fn check_rate(&self, app_id: &str, limit: Option<u32>) -> Result<()> {
        let Some(limit) = limit else {
            return Ok(());
        };
        if limit == 0 {
            bail!("egress rate limit is 0 requests/min");
        }
        let now = now_ms();
        let mut map = self
            .per_app
            .lock()
            .map_err(|_| anyhow!("egress rate lock poisoned"))?;
        let window = map.entry(app_id.to_string()).or_insert(RateWindow {
            window_start_ms: now,
            count: 0,
        });
        if now.saturating_sub(window.window_start_ms) >= 60_000 {
            window.window_start_ms = now;
            window.count = 0;
        }
        if window.count >= limit {
            bail!("egress rate limit exceeded ({limit}/min)");
        }
        window.count += 1;
        Ok(())
    }

    fn app_blocked(&self, host: &str, limits: &EffectiveLimits) -> bool {
        let host = host.to_ascii_lowercase();
        limits.egress_blocked_hosts.iter().any(|b| {
            let b = b.to_ascii_lowercase();
            host == b || host.ends_with(&format!(".{b}"))
        })
    }

    fn execute(
        &self,
        ctx: &FetchCallContext,
        req: ParsedFetchRequest,
    ) -> Result<(u16, String, Vec<u8>)> {
        let url = Url::parse(&req.url).with_context(|| format!("invalid url: {}", req.url))?;
        if let Some(handler) = self.local(&url) {
            return handler(&req).map_err(|e| anyhow!("{e}"));
        }

        if !ctx.limits.egress_enabled {
            bail!("egress disabled for this app");
        }

        self.check_rate(&ctx.app_id, ctx.limits.egress_requests_per_minute)?;
        if let Some(orgs) = &ctx.orgs {
            orgs.admit_egress(&ctx.app_id).map_err(|d| anyhow!("{d}"))?;
        }
        let host = url.host_str().unwrap_or_default();
        if self.app_blocked(host, &ctx.limits) {
            bail!("egress host blocked: {host}");
        }
        if !allowed(&self.allow, &url) {
            validate_egress_url(&url)?;
            if self.blocklist.is_blocked(host) {
                bail!("egress host blocked: {host}");
            }
        }

        let timeout = Duration::from_millis(ctx.limits.egress_timeout_ms.max(1));
        let mut headers = HeaderMap::new();
        if !req.headers_json.is_empty() && req.headers_json != "{}" {
            let map: serde_json::Map<String, serde_json::Value> =
                serde_json::from_str(&req.headers_json).context("headers must be JSON object")?;
            for (k, v) in map {
                if k.eq_ignore_ascii_case("host") || k.eq_ignore_ascii_case("content-length") {
                    continue;
                }
                let name = HeaderName::from_bytes(k.as_bytes())
                    .with_context(|| format!("invalid header name: {k}"))?;
                let value = HeaderValue::from_str(&json_header_value(&v))
                    .with_context(|| format!("invalid header value for {k}"))?;
                headers.insert(name, value);
            }
        }
        if !headers.contains_key(USER_AGENT) {
            headers.insert(USER_AGENT, HeaderValue::from_static("lacho"));
        }

        let method = req.method.to_ascii_uppercase();
        let mut builder = self.client.request(
            reqwest::Method::from_bytes(method.as_bytes())
                .with_context(|| format!("invalid method: {method}"))?,
            url,
        );
        builder = builder.timeout(timeout).headers(headers);
        if !req.body.is_empty() || method != "GET" && method != "HEAD" {
            builder = builder.body(req.body.clone());
        }

        let resp = builder.send().context("egress request failed")?;
        let status = resp.status().as_u16();
        let mut out_headers = serde_json::Map::new();
        for (name, value) in resp.headers().iter() {
            if name == CONTENT_LENGTH {
                continue;
            }
            out_headers.insert(
                name.as_str().to_string(),
                serde_json::Value::String(value.to_str().unwrap_or("").to_string()),
            );
        }
        let body = resp.bytes().context("read egress response body")?.to_vec();
        if let Some(orgs) = &ctx.orgs {
            orgs.record_egress(&ctx.app_id, body.len() as u64);
        }
        if body.len() as u64 > ctx.limits.egress_max_response {
            bail!(
                "egress response too large: {} bytes (max {})",
                body.len(),
                ctx.limits.egress_max_response
            );
        }
        if status >= 400 {
            let preview = String::from_utf8_lossy(&body);
            let preview = preview.chars().take(300).collect::<String>();
            tracing::info!("{} {method} {} {status}: {preview}", ctx.app_id, req.url);
        }
        let headers_json = serde_json::to_string(&out_headers)?;
        Ok((status, headers_json, body))
    }
}

fn json_header_value(v: &serde_json::Value) -> String {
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::limits::EffectiveLimits;

    fn gate() -> EgressGate {
        EgressGate::new(&EgressConfig {
            blocklist: BlocklistConfig {
                config_base: std::path::PathBuf::from("."),
                static_hosts: vec!["127.0.0.1".into(), "localhost".into()],
                files: vec![],
                urls: vec![],
                refresh_ms: 0,
            },
            allow: vec!["127.0.0.1:3002".into()],
        })
        .unwrap()
    }

    fn ctx(gate: Arc<EgressGate>) -> FetchCallContext {
        let mut limits = EffectiveLimits::builtin_defaults();
        limits.egress_requests_per_minute = Some(1);
        FetchCallContext {
            app_id: "api".into(),
            durable_dir: PathBuf::new(),
            limits,
            last_used_ms: Arc::new(AtomicU64::new(0)),
            gate,
            orgs: None,
        }
    }

    fn get(url: &str) -> ParsedFetchRequest {
        ParsedFetchRequest {
            method: "GET".into(),
            url: url.into(),
            headers_json: "{}".into(),
            body: vec![],
        }
    }

    #[test]
    fn json_header_value_keeps_bearer_and_joins_arrays() {
        assert_eq!(
            json_header_value(&serde_json::json!("Bearer ghu_x")),
            "Bearer ghu_x"
        );
        assert_eq!(
            json_header_value(&serde_json::json!(["Bearer ghu_x"])),
            "Bearer ghu_x"
        );
        assert_eq!(json_header_value(&serde_json::json!(true)), "true");
        assert_eq!(json_header_value(&serde_json::Value::Null), "");
    }

    #[test]
    fn allowed_origins_skip_the_private_address_check() {
        let g = Arc::new(gate());
        let url = |s: &str| Url::parse(s).unwrap();
        assert!(allowed(&g.allow, &url("http://127.0.0.1:3002/x")));
        assert!(!allowed(&g.allow, &url("http://127.0.0.1:3001/x")));
        assert!(!allowed(&g.allow, &url("https://127.0.0.1/x")));
    }

    #[test]
    fn local_origin_answers_without_the_network() {
        let g = Arc::new(gate());
        g.register_origin(
            ["api.lacho.test", "localhost"],
            Arc::new(|req| {
                assert_eq!(req.method, "GET");
                Ok((
                    200,
                    r#"{"content-type":"text/plain"}"#.into(),
                    b"local".to_vec(),
                ))
            }),
        );
        let ctx = ctx(Arc::clone(&g));
        let (status, _, body) = g
            .execute(&ctx, get("http://api.lacho.test:8080/v1/status"))
            .unwrap();
        assert_eq!(status, 200);
        assert_eq!(body, b"local");
        let (status, _, body) = g.execute(&ctx, get("https://localhost/v1/me")).unwrap();
        assert_eq!((status, body.as_slice()), (200, b"local".as_slice()));
    }

    #[test]
    fn loopback_is_blocked() {
        let g = Arc::new(gate());
        let err = g
            .execute(&ctx(Arc::clone(&g)), get("http://127.0.0.1:3001/health"))
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("blocked") || err.contains("SSRF"),
            "expected block, got: {err}"
        );
    }

    #[test]
    fn per_app_rate_limit() {
        let g = Arc::new(gate());
        let ctx = ctx(Arc::clone(&g));
        g.check_rate(&ctx.app_id, Some(1)).unwrap();
        let err = g
            .execute(&ctx, get("https://example.com/"))
            .unwrap_err()
            .to_string();
        assert!(err.contains("rate limit"), "{err}");
    }

    #[test]
    fn no_rate_limit_by_default() {
        let g = gate();
        assert_eq!(EffectiveLimits::builtin_defaults().egress_requests_per_minute, None);
        for _ in 0..1_000 {
            g.check_rate("api", None).unwrap();
        }
    }

    #[test]
    fn org_egress_limit_denies_before_network() {
        let root = std::env::temp_dir().join(format!(
            "lacho-egress-org-{}-{}",
            std::process::id(),
            now_ms()
        ));
        let orgs = Arc::new(OrgTable::new(root.clone(), None));
        orgs.bind_app("api", "org-1").unwrap();
        orgs.set_org_limits(
            "org-1",
            crate::limits::UsageLimits {
                egress_per_minute: Some(0),
                ..Default::default()
            },
        )
        .unwrap();
        let g = Arc::new(gate());
        let mut c = ctx(Arc::clone(&g));
        c.limits.egress_requests_per_minute = Some(100);
        c.orgs = Some(orgs);
        let err = g
            .execute(&c, get("https://example.com/"))
            .unwrap_err()
            .to_string();
        assert!(err.contains("rate limit"), "{err}");
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn tls_connections_follow_the_fetch_rules() {
        let gate = Arc::new(gate());
        let admit = |host: &str, port: u16| {
            let mut ctx = ctx(Arc::clone(&gate));
            ctx.limits.egress_requests_per_minute = Some(100);
            gate.admit_stream(&ctx, host, port)
        };
        let err = admit("localhost", 443).err().expect("blocklisted");
        assert!(format!("{err:#}").contains("blocked"), "{err:#}");
        let err = admit("10.0.0.1", 443).err().expect("private literal");
        assert!(format!("{err:#}").contains("SSRF"), "{err:#}");
        // The allow list lets the operator's own service through.
        assert!(matches!(
            admit("127.0.0.1", 3002).unwrap(),
            StreamTarget::Public { private_ok: true, .. }
        ));
        // A registered origin is the address given.
        let addr: std::net::SocketAddr = "127.0.0.1:9".parse().unwrap();
        gate.register_stream_origin(["svc.test"], addr);
        assert!(matches!(admit("SVC.test", 443).unwrap(), StreamTarget::Registered(a) if a == addr));
    }

    #[test]
    fn a_name_with_only_private_addresses_is_refused() {
        let target = StreamTarget::Public {
            host: "127.0.0.1".into(),
            port: 443,
            private_ok: false,
        };
        let err = target.connect(Duration::from_millis(200)).err().expect("private");
        assert!(format!("{err:#}").contains("no public address"), "{err:#}");
    }
}
