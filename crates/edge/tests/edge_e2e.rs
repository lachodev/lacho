//! The edge on real sockets: routing by host, static files, SPA fallback,
//! guests, the API mount, ACME HTTP-01, the HTTPS redirect, SNI and ALPN,
//! and an axum app with addons under concurrent requests.

use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use lacho_core::certs::Http01Publisher;
use lacho_core::source::{SourceRegistry, SourcesConfig};
use lacho_core::{Config, Core, SystemApp};
use lacho_edge::EdgeConfig;
use lacho_runtime::{AddonSpec, AppLimits, EffectiveLimits, EgressConfig, Runtime, RuntimeConfig};
use openssl::ssl::{SslConnector, SslMethod, SslVerifyMode};
use reqwest::header::HeaderMap;
use serde_json::{json, Value};

const PLATFORM_KEY: &str = "platform-key-for-edge-tests-0123456789";
const BASE: &str = "lacho.test";

struct Edge {
    core: Core,
    http: SocketAddr,
    https: SocketAddr,
    root: PathBuf,
    stop: tokio::sync::watch::Sender<bool>,
    client: reqwest::Client,
}

impl Drop for Edge {
    fn drop(&mut self) {
        let _ = self.stop.send(true);
        let rt = self.core.runtime.clone();
        let _ = std::thread::spawn(move || rt.shutdown()).join();
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

fn engine_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn addon_wasm() -> HashMap<String, PathBuf> {
    ["sqlite", "valkey", "postgres"]
        .into_iter()
        .map(|kind| {
            (
                kind.to_string(),
                engine_dir().join(format!(".toolchain/lacho-{kind}.wasm")),
            )
        })
        .filter(|(_, p)| p.is_file())
        .collect()
}

/// `test/fixtures/axum-app`, a normal axum program, built by Lacho's Rust
/// builder as a deploy would build it.
async fn axum_wasm() -> &'static [u8] {
    static WASM: tokio::sync::OnceCell<Vec<u8>> = tokio::sync::OnceCell::const_new();
    WASM.get_or_init(|| async {
        use lacho_core::builder::{BuildRequest, Builder};
        let stage = std::env::temp_dir().join(format!("lacho-edge-axum-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&stage).unwrap();
        let cache = Path::new(env!("CARGO_TARGET_TMPDIR")).join("builder-axum-app");
        let builder = lacho_builder::SourceBuilder::new(cache).with_rust(lacho_builder::RustConfig::default());
        builder
            .build(BuildRequest {
                org_id: "o",
                app_id: "shop",
                deploy_id: "d",
                project_root: &engine_dir().join("test/fixtures/axum-app"),
                stage: &stage,
                env: &HashMap::new(),
                server: None,
                ui: None,
                on_log: None,
            })
            .await
            .expect("build the axum fixture");
        let wasm = std::fs::read(stage.join("guest.wasm")).unwrap();
        let _ = std::fs::remove_dir_all(&stage);
        wasm
    })
    .await
}

fn free_port() -> SocketAddr {
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    l.local_addr().unwrap()
}

async fn start(redirect_https: bool) -> Edge {
    let root = std::env::temp_dir().join(format!("lacho-edge-e2e-{}", uuid::Uuid::new_v4()));
    let projects = root.join("projects");
    std::fs::create_dir_all(&projects).unwrap();
    let sources: SourcesConfig = toml::from_str(&format!(
        "default = \"filesystem\"\n[entries.filesystem]\ntype = \"filesystem\"\nenabled = true\nroot = \"{}\"\n",
        projects.display()
    ))
    .unwrap();
    let config = Config {
        data_dir: root.join("state"),
        max_upload_bytes: 1 << 20,
        sources: SourceRegistry::from_config(&sources, &root).unwrap(),
        public_base: BASE.into(),
        public_url_scheme: "https".into(),
        public_port: None,
        dns_nameservers: vec![],
        tls_mode: "self_signed".into(),
        acme: None,
        acme_dns_listen: None,
        platform_key: PLATFORM_KEY.into(),
        org_creation: "open".into(),
        github_app: Default::default(),
        mail: None,
        cdn: None,
        backup: None,
        system_apps: vec![SystemApp {
            app_id: "dashboard".into(),
            name: "Dashboard".into(),
            hosts: vec![BASE.into()],
            source: None,
        }],
    };
    std::fs::create_dir_all(&config.data_dir).unwrap();
    lacho_core::migrate_db(&config.database_url())
        .await
        .unwrap();
    let runtime = Runtime::new(RuntimeConfig {
        data_root: root.join("apps"),
        max_instances: 16,
        warm_max: 8,
        host_memory_bytes: None,
        defaults: EffectiveLimits::builtin_defaults(),
        egress: EgressConfig::default(),
        addon_wasm: addon_wasm(),
        module_cache: Some(Path::new(env!("CARGO_TARGET_TMPDIR")).join("addon-modules")),
    })
    .unwrap();
    let core = Core::open(config, runtime).await.unwrap();
    core.spawn_background();
    for _ in 0..200 {
        if core.edge.cert_for("x.lacho.test").is_some() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert!(
        core.edge.cert_for("x.lacho.test").is_some(),
        "platform leaf issued"
    );

    let (http, https) = (free_port(), free_port());
    let (stop, rx) = tokio::sync::watch::channel(false);
    let cfg = EdgeConfig {
        http: Some(http),
        https: Some(https),
        redirect_https,
    };
    tokio::spawn(lacho_edge::serve(core.clone(), cfg, rx));
    for _ in 0..200 {
        if TcpStream::connect(http).is_ok() && TcpStream::connect(https).is_ok() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap();
    Edge {
        core,
        http,
        https,
        root,
        stop,
        client,
    }
}

struct Resp {
    status: u16,
    headers: HeaderMap,
    body: Vec<u8>,
}

impl Resp {
    fn text(&self) -> String {
        String::from_utf8_lossy(&self.body).into()
    }
    fn header(&self, name: &str) -> &str {
        self.headers
            .get(name)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
    }
    fn json(&self) -> Value {
        serde_json::from_slice(&self.body).unwrap_or(Value::Null)
    }
}

impl Edge {
    async fn get(&self, host: &str, path: &str, headers: &[(&str, &str)]) -> Resp {
        self.send(reqwest::Method::GET, host, path, headers, None)
            .await
    }

    async fn send(
        &self,
        method: reqwest::Method,
        host: &str,
        path: &str,
        headers: &[(&str, &str)],
        body: Option<Value>,
    ) -> Resp {
        let mut req = self
            .client
            .request(method, format!("http://{}{path}", self.http))
            .header("host", host);
        for (k, v) in headers {
            req = req.header(*k, *v);
        }
        if let Some(b) = body {
            req = req.json(&b);
        }
        let r = req.send().await.unwrap();
        let status = r.status().as_u16();
        let headers = r.headers().clone();
        let body = r.bytes().await.unwrap().to_vec();
        Resp {
            status,
            headers,
            body,
        }
    }

    async fn api(&self, method: reqwest::Method, path: &str, body: Option<Value>) -> Value {
        let auth = format!("Bearer {PLATFORM_KEY}");
        let r = self
            .send(
                method,
                &format!("api.{BASE}"),
                path,
                &[("authorization", &auth)],
                body,
            )
            .await;
        assert!(r.status < 300, "{path}: {} {}", r.status, r.text());
        r.json()
    }

    fn project(&self, name: &str, files: &[(&str, &[u8])]) -> String {
        let dir = self.root.join("projects").join(name);
        for (rel, data) in files {
            let p = dir.join(rel);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, data).unwrap();
        }
        dir.display().to_string()
    }

    async fn deploy(&self, org: &str, app: &str, dir: &str) {
        if self.core.runtime.current_release(app).is_none() {
            self.api(
                reqwest::Method::POST,
                &format!("/v1/orgs/{org}/apps"),
                Some(json!({ "id": app, "name": app })),
            )
            .await;
        }
        let started = self
            .api(
                reqwest::Method::POST,
                &format!("/v1/apps/{app}/deploys"),
                Some(json!({ "source": { "type": "path", "path": dir } })),
            )
            .await;
        let job = self
            .api(
                reqwest::Method::GET,
                &format!("/v1/jobs/{}?wait_ms=20000", started["id"].as_str().unwrap()),
                None,
            )
            .await;
        assert_eq!(job["deploy"]["status"], "live", "{job}");
    }

    async fn org(&self) -> String {
        let org = self
            .api(
                reqwest::Method::POST,
                "/v1/orgs",
                Some(json!({ "name": "Acme" })),
            )
            .await;
        org["id"].as_str().unwrap().to_string()
    }
}

/// Raw TLS handshake: (subject alt names, ALPN, response head).
fn tls_probe(addr: SocketAddr, sni: &str) -> (Vec<String>, Option<String>, String) {
    let mut b = SslConnector::builder(SslMethod::tls_client()).unwrap();
    b.set_verify(SslVerifyMode::NONE);
    b.set_alpn_protos(b"\x02h2\x08http/1.1").unwrap();
    let conn = b.build();
    let tcp = TcpStream::connect(addr).unwrap();
    tcp.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    let mut cfg = conn.configure().unwrap();
    cfg.set_verify_hostname(false);
    let mut stream = cfg.connect(sni, tcp).unwrap();
    let names = stream
        .ssl()
        .peer_certificate()
        .and_then(|c| c.subject_alt_names())
        .map(|s| {
            s.iter()
                .filter_map(|n| n.dnsname().map(str::to_string))
                .collect()
        })
        .unwrap_or_default();
    let alpn = stream
        .ssl()
        .selected_alpn_protocol()
        .map(|p| String::from_utf8_lossy(p).into_owned());
    let mut head = String::new();
    if alpn.as_deref() != Some("h2") {
        write!(
            stream,
            "GET / HTTP/1.1\r\nHost: {sni}\r\nConnection: close\r\n\r\n"
        )
        .unwrap();
        let mut buf = Vec::new();
        let _ = stream.read_to_end(&mut buf);
        head = String::from_utf8_lossy(&buf)
            .lines()
            .next()
            .unwrap_or("")
            .to_string();
    }
    (names, alpn, head)
}

fn tls_probe_h1(addr: SocketAddr, sni: &str) -> String {
    let conn = {
        let mut b = SslConnector::builder(SslMethod::tls_client()).unwrap();
        b.set_verify(SslVerifyMode::NONE);
        b.build()
    };
    let tcp = TcpStream::connect(addr).unwrap();
    tcp.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    let mut cfg = conn.configure().unwrap();
    cfg.set_verify_hostname(false);
    let mut stream = cfg.connect(sni, tcp).unwrap();
    write!(
        stream,
        "GET / HTTP/1.1\r\nHost: {sni}\r\nConnection: close\r\n\r\n"
    )
    .unwrap();
    let mut buf = Vec::new();
    let _ = stream.read_to_end(&mut buf);
    String::from_utf8_lossy(&buf).into_owned()
}

/// Answers every request with 200 `ok`, and exits 0 as a command.
fn ok_guest() -> Vec<u8> {
    wat::parse_file(engine_dir().join("test/fixtures/socket-ok.wat")).unwrap()
}

#[tokio::test(flavor = "multi_thread")]
async fn routes_static_guest_and_api() {
    let e = start(false).await;

    let r = e.get("nobody.lacho.test", "/", &[]).await;
    assert_eq!(r.status, 404);
    assert!(r.text().contains("Nothing is deployed"), "{}", r.text());

    let status = e.get(BASE, "/v1/status", &[]).await;
    assert_eq!(status.status, 200, "{}", status.text());
    assert_eq!(status.json()["public_base"], BASE);
    let r = e.get(&format!("api.{BASE}"), "/v1/status", &[]).await;
    assert_eq!(r.status, 200);
    let r = e.get(&format!("api.{BASE}"), "/v1/orgs", &[]).await;
    assert_eq!(r.status, 401, "API errors pass through");
    assert_eq!(r.json()["error"]["code"], "unauthorized");

    let org = e.org().await;
    let big = format!("console.log({:?});", "x".repeat(4096));
    let site = e.project(
        "site",
        &[
            ("dist/index.html", b"<h1>home</h1>"),
            ("dist/about.html", b"<h1>about</h1>"),
            ("dist/assets/app.js", big.as_bytes()),
            ("dist/assets/index-B3x9kQ2a.js", b"hashed"),
            ("lacho.json", br#"{"spa": true}"#),
        ],
    );
    e.deploy(&org, "site", &site).await;
    let host = "site.lacho.test";

    let r = e.get(host, "/", &[]).await;
    assert_eq!((r.status, r.text().as_str()), (200, "<h1>home</h1>"));
    assert_eq!(r.header("content-type"), "text/html; charset=utf-8");
    assert_eq!(r.header("cache-control"), "no-cache");
    assert_eq!(e.get(host, "/about", &[]).await.text(), "<h1>about</h1>");

    let r = e
        .get(host, "/assets/app.js", &[("accept-encoding", "br")])
        .await;
    assert_eq!(r.status, 200);
    assert_eq!(r.header("content-encoding"), "br");
    assert_eq!(r.header("vary"), "accept-encoding");
    assert!(r.body.len() < big.len());
    let plain = e
        .get(host, "/assets/app.js", &[("accept-encoding", "identity")])
        .await;
    assert_eq!(plain.text(), big);
    let etag = plain.header("etag").to_string();
    let r = e
        .get(
            host,
            "/assets/app.js",
            &[("accept-encoding", "identity"), ("if-none-match", &etag)],
        )
        .await;
    assert_eq!(r.status, 304);
    assert!(r.body.is_empty());

    let r = e.get(host, "/assets/index-B3x9kQ2a.js", &[]).await;
    assert_eq!(
        r.header("cache-control"),
        "public, max-age=31536000, immutable"
    );

    let r = e.get(host, "/dashboard/settings", &[]).await;
    assert_eq!(
        (r.status, r.text().as_str()),
        (200, "<h1>home</h1>"),
        "SPA fallback"
    );
    assert_eq!(e.get(host, "/missing.png", &[]).await.status, 404);
    let r = e
        .send(reqwest::Method::POST, host, "/", &[], Some(json!({})))
        .await;
    assert_eq!(r.status, 404, "static-only apps have nothing to POST to");

    let wasm = ok_guest();
    let api_dir = e.project(
        "svc",
        &[("guest.wasm", &wasm), ("public/logo.svg", b"<svg/>")],
    );
    e.deploy(&org, "svc", &api_dir).await;
    let r = e.get("svc.lacho.test", "/anything?x=1", &[]).await;
    assert_eq!((r.status, r.text().as_str()), (200, "ok"));
    assert_eq!(r.header("content-length"), "2");
    let r = e.get("svc.lacho.test", "/logo.svg", &[]).await;
    assert_eq!(
        (r.status, r.header("content-type")),
        (200, "image/svg+xml"),
        "static prefix skips the guest"
    );
    let r = e
        .send(
            reqwest::Method::POST,
            "svc.lacho.test",
            "/logo.svg",
            &[],
            Some(json!({})),
        )
        .await;
    assert_eq!(r.text(), "ok", "non-GET goes to the guest");

    let big_body = "x".repeat(2 << 20);
    let r = e
        .client
        .post(format!("http://{}/", e.http))
        .header("host", "svc.lacho.test")
        .body(big_body)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status().as_u16(), 413);

    let r = e.get("site.lacho.test", "/v1/status", &[]).await;
    assert_eq!(r.text(), "<h1>home</h1>", "only system apps mount the API");
}

#[tokio::test(flavor = "multi_thread")]
async fn acme_redirect_and_tls() {
    let e = start(true).await;
    e.core.edge.put("tok123", "tok123.thumb").await.unwrap();
    let r = e
        .get("www.shop.test", "/.well-known/acme-challenge/tok123", &[])
        .await;
    assert_eq!(
        (r.status, r.text().as_str()),
        (200, "tok123.thumb"),
        "HTTP-01 answers before the redirect"
    );
    let r = e.get("site.lacho.test", "/a?b=1", &[]).await;
    assert_eq!(r.status, 301);
    assert_eq!(r.header("location"), "https://site.lacho.test/a?b=1");

    let https = e.https;
    let (names, alpn, _) =
        tokio::task::spawn_blocking(move || tls_probe(https, "anything.lacho.test"))
            .await
            .unwrap();
    assert!(
        names.iter().any(|n| n == "*.lacho.test"),
        "platform leaf: {names:?}"
    );
    assert_eq!(alpn.as_deref(), Some("h2"));

    let issued = e.core.certs.issue("www.shop.test").await.unwrap();
    e.core.edge.upsert_cert("www.shop.test", &issued);
    let (names, _, _) = tokio::task::spawn_blocking(move || tls_probe(https, "www.shop.test"))
        .await
        .unwrap();
    assert_eq!(
        names,
        vec!["www.shop.test".to_string()],
        "custom domain cert by SNI"
    );

    let head = tokio::task::spawn_blocking(move || tls_probe_h1(https, "lacho.test"))
        .await
        .unwrap();
    assert!(head.starts_with("HTTP/1.1 "), "{head}");
    assert!(!head.starts_with("HTTP/1.1 301"), "HTTPS does not redirect");
}

#[tokio::test(flavor = "multi_thread")]
async fn axum_app_with_addons_serves_concurrent_requests() {
    let e = start(false).await;
    let org = e.org().await;
    let wasm = axum_wasm().await;
    let dir = e.project("shop", &[("guest.wasm", wasm)]);
    e.deploy(&org, "shop", &dir).await;
    let kinds: Vec<AddonSpec> = addon_wasm().keys().map(|k| AddonSpec::new(k)).collect();
    let has = |k: &str| kinds.iter().any(|s| s.kind == k);
    let rt = e.core.runtime.clone();
    let policy = AppLimits {
        addons: Some(kinds.clone()),
        ..Default::default()
    };
    tokio::task::spawn_blocking(move || rt.set_policy("shop", &policy))
        .await
        .unwrap()
        .unwrap();
    let host = "shop.lacho.test";
    let r = e.get(host, "/hits", &[]).await;
    assert_eq!(
        (r.status, r.json()["hits"].as_u64()),
        (200, Some(1)),
        "{}",
        r.text()
    );

    let url = format!("http://{}", e.http);
    let started = Instant::now();
    let mut slow = tokio::task::JoinSet::new();
    for _ in 0..16 {
        let (client, url) = (e.client.clone(), url.clone());
        slow.spawn(async move {
            let r = client
                .get(format!("{url}/slow?ms=400"))
                .header("host", host)
                .send()
                .await
                .unwrap();
            (r.status().as_u16(), r.text().await.unwrap())
        });
    }
    tokio::time::sleep(Duration::from_millis(50)).await;
    let fast = Instant::now();
    let r = e.get(host, "/hits", &[]).await;
    assert_eq!(r.json()["hits"].as_u64(), Some(2));
    assert!(
        fast.elapsed() < Duration::from_millis(250),
        "fast request waited {:?}",
        fast.elapsed()
    );
    while let Some(done) = slow.join_next().await {
        assert_eq!(done.unwrap(), (200, r#"{"slept":400}"#.to_string()));
    }
    let elapsed = started.elapsed();
    assert!(
        elapsed < Duration::from_millis(1500),
        "16 × 400ms through the edge took {elapsed:?}"
    );

    let post = |path: &'static str, body: &'static str| {
        let (client, url) = (e.client.clone(), url.clone());
        async move {
            let r = client
                .post(format!("{url}{path}"))
                .header("host", host)
                .body(body)
                .send()
                .await
                .unwrap();
            (r.status().as_u16(), r.text().await.unwrap())
        }
    };
    if has("sqlite") {
        assert_eq!(post("/notes", "first").await.0, 200);
        assert_eq!(post("/notes", "second").await.0, 200);
        assert_eq!(
            e.get(host, "/notes", &[]).await.text(),
            r#"["first","second"]"#
        );
    }
    if has("valkey") {
        assert_eq!(post("/kv/k", "v1").await, (200, "1".into()));
        assert_eq!(e.get(host, "/kv/k", &[]).await.text(), "v1");
    }
    let r = e
        .send(
            reqwest::Method::POST,
            host,
            "/echo",
            &[],
            Some(json!({ "a": 1 })),
        )
        .await;
    assert_eq!(r.json(), json!({ "echo": { "a": 1 } }));

    // 1000 requests in flight over 100 connections. More simultaneous
    // connects than the kernel listen queue (macOS caps it at 128) are reset
    // by the OS before the edge sees them.
    let client = reqwest::Client::builder()
        .pool_max_idle_per_host(100)
        .build()
        .unwrap();
    let limit = std::sync::Arc::new(tokio::sync::Semaphore::new(100));
    let started = Instant::now();
    let mut burst = tokio::task::JoinSet::new();
    for _ in 0..1000 {
        let (client, url, limit) = (client.clone(), url.clone(), limit.clone());
        burst.spawn(async move {
            let _slot = limit.acquire_owned().await.unwrap();
            let r = client
                .get(format!("{url}/hits"))
                .header("host", host)
                .send()
                .await;
            r.map(|r| r.status().as_u16()).map_err(|e| e.to_string())
        });
    }
    while let Some(done) = burst.join_next().await {
        assert_eq!(done.unwrap(), Ok(200));
    }
    eprintln!("1000 requests, 100 connections: {:?}", started.elapsed());
    let r = e.get(host, "/hits", &[]).await;
    assert_eq!(
        r.json()["boots"].as_u64(),
        Some(1),
        "one instance served them all"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn analytics_tracks_pages_without_cookies() {
    let e = start(false).await;
    let org = e.org().await;
    let site = e.project(
        "stats",
        &[
            ("dist/index.html", b"<html><head><title>x</title></head><body>home</body></html>"),
            ("dist/a.js", b"console.log(1)"),
            ("lacho.json", br#"{"spa": true}"#),
        ],
    );
    e.deploy(&org, "stats", &site).await;
    let host = "stats.lacho.test";

    // Off: pages are untouched and /_lacho/ belongs to the app.
    assert!(!e.get(host, "/", &[]).await.text().contains("/_lacho/a.js"));
    let r = e.send(reqwest::Method::POST, host, "/_lacho/e", &[], Some(json!({}))).await;
    assert_eq!(r.status, 404);

    let on = e
        .api(
            reqwest::Method::PATCH,
            "/v1/apps/stats/analytics",
            Some(json!({ "enabled": true })),
        )
        .await;
    assert_eq!(on["enabled"], true);

    let r = e.get(host, "/", &[("accept-encoding", "br, gzip")]).await;
    assert_eq!(r.status, 200);
    assert!(
        r.text().contains("<script defer src=\"/_lacho/a.js\"></script></head>"),
        "{}",
        r.text()
    );
    assert_eq!(r.header("content-encoding"), "", "edited HTML goes out plain");
    assert!(r.headers.get("set-cookie").is_none());
    let etag = r.header("etag").to_string();
    let r = e.get(host, "/", &[("if-none-match", &etag)]).await;
    assert_eq!(r.status, 304);
    assert!(e.get(host, "/deep/link", &[]).await.text().contains("/_lacho/a.js"), "SPA fallback too");
    assert_eq!(e.get(host, "/a.js", &[]).await.text(), "console.log(1)", "only HTML changes");

    let r = e.get(host, "/_lacho/a.js", &[]).await;
    assert_eq!(r.status, 200);
    assert!(r.header("content-type").starts_with("text/javascript"));
    assert!(r.text().contains("/_lacho/e"));

    let safari = "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/17.1 Safari/605.1.15";
    for (path, referrer) in [("/", "https://news.ycombinator.com/item?id=1"), ("/pricing", "")] {
        let r = e
            .send(
                reqwest::Method::POST,
                host,
                "/_lacho/e",
                &[("user-agent", safari)],
                Some(json!({ "n": "pageview", "u": format!("https://{host}{path}"), "r": referrer, "w": 1440 })),
            )
            .await;
        assert_eq!(r.status, 202);
    }
    let r = e
        .send(
            reqwest::Method::POST,
            host,
            "/_lacho/e",
            &[("user-agent", "Googlebot/2.1")],
            Some(json!({ "n": "pageview", "u": format!("https://{host}/") })),
        )
        .await;
    assert_eq!(r.status, 202, "bots get the same answer, and are not counted");
    e.core.analytics.flush().await;

    let report = e
        .api(reqwest::Method::GET, "/v1/apps/stats/analytics?period=today", None)
        .await;
    assert_eq!(report["enabled"], true);
    assert_eq!(report["totals"]["visitors"], 1, "{report}");
    assert_eq!(report["totals"]["visits"], 1);
    assert_eq!(report["totals"]["pageviews"], 2);
    assert_eq!(report["realtime"], 1);
    assert_eq!(report["breakdowns"]["source"][0]["value"], "Hacker News");
    assert_eq!(report["breakdowns"]["browser"][0]["value"], "Safari");
    assert_eq!(report["breakdowns"]["device"][0]["value"], "Desktop");
    assert_eq!(report["breakdowns"]["page"].as_array().unwrap().len(), 2);
    let filtered = e
        .api(
            reqwest::Method::GET,
            "/v1/apps/stats/analytics?period=today&page=/pricing",
            None,
        )
        .await;
    assert_eq!(filtered["totals"]["pageviews"], 1);
    assert_eq!(filtered["filters"][0]["dimension"], "page");

    e.api(
        reqwest::Method::PATCH,
        "/v1/apps/stats/analytics",
        Some(json!({ "enabled": false })),
    )
    .await;
    assert!(!e.get(host, "/", &[]).await.text().contains("/_lacho/a.js"));
}
