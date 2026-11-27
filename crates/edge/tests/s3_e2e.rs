//! CDN and backup through a real S3 server. The server checks Signature
//! Version 4 itself. A passing run is the deploy path and the backup API.

use std::net::{SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::time::Duration;

use lacho_core::cdn::CdnConfig;
use lacho_core::s3::{BackupS3, BackupStore};
use lacho_core::source::{SourceRegistry, SourcesConfig};
use lacho_core::{Config, Core, SystemApp};
use lacho_edge::EdgeConfig;
use lacho_runtime::{EffectiveLimits, EgressConfig, Runtime, RuntimeConfig};
use lacho_s3embed::{Server, ACCESS_KEY, BUCKET, REGION, SECRET_KEY};
use reqwest::header::HeaderMap;
use serde_json::{json, Value};

const PLATFORM_KEY: &str = "platform-key-for-edge-tests-0123456789";
const BASE: &str = "lacho.test";
const JS: &[u8] = b"console.log('one')";
const JS_NEXT: &[u8] = b"console.log('two')";
const CSS: &[u8] = b"body{color:red}";
const LOGO: &[u8] = b"png-bytes";
const JS_NAME: &str = "index-B3x9kQ2a.js";
const JS_NEXT_NAME: &str = "index-C4y0lR3b.js";
const CSS_NAME: &str = "app-Dk3k2LmQ.css";

fn page(js: &str) -> String {
    format!(
        r#"<link rel="stylesheet" href="/assets/{CSS_NAME}"><script type="module" src="/assets/{js}"></script><script src='/assets/{js}'></script><img src="/logo.png"><a href="/about">about</a><img data-src="/assets/{JS_NAME}">"#
    )
}

struct Edge {
    core: Core,
    http: SocketAddr,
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

fn free_port() -> SocketAddr {
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    l.local_addr().unwrap()
}

fn cdn_config(s3: &Server) -> CdnConfig {
    CdnConfig {
        endpoint: s3.endpoint.clone(),
        bucket: BUCKET.into(),
        region: REGION.into(),
        access_key: ACCESS_KEY.into(),
        secret_key: SECRET_KEY.into(),
        public_url: s3.public_url(),
        prefix: "sites".into(),
        path_style: true,
    }
}

fn backup_config(s3: &Server) -> BackupStore {
    BackupStore::S3(BackupS3 {
        endpoint: s3.endpoint.clone(),
        bucket: BUCKET.into(),
        region: REGION.into(),
        access_key: ACCESS_KEY.into(),
        secret_key: SECRET_KEY.into(),
        prefix: "backups".into(),
        path_style: true,
    })
}

async fn start(cdn: Option<CdnConfig>, backup: Option<BackupStore>) -> Edge {
    let root = std::env::temp_dir().join(format!("lacho-s3-e2e-{}", uuid::Uuid::new_v4()));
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
        cdn,
        backup,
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
        addon_wasm: Default::default(),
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

    let http = free_port();
    let (stop, rx) = tokio::sync::watch::channel(false);
    let cfg = EdgeConfig {
        http: Some(http),
        https: Some(free_port()),
        redirect_https: false,
    };
    tokio::spawn(lacho_edge::serve(core.clone(), cfg, rx));
    for _ in 0..200 {
        if TcpStream::connect(http).is_ok() {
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
}

impl Edge {
    async fn get(&self, host: &str, path: &str) -> Resp {
        self.send(reqwest::Method::GET, host, path, None).await
    }

    async fn send(
        &self,
        method: reqwest::Method,
        host: &str,
        path: &str,
        body: Option<Value>,
    ) -> Resp {
        let mut req = self
            .client
            .request(method, format!("http://{}{path}", self.http))
            .header("host", host);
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
            .client
            .request(method, format!("http://{}{path}", self.http))
            .header("host", format!("api.{BASE}"))
            .header("authorization", auth)
            .json(&body.unwrap_or(json!({})))
            .send()
            .await
            .unwrap();
        let status = r.status().as_u16();
        let bytes = r.bytes().await.unwrap();
        let value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
        assert!(status < 300, "{path}: {status} {value}");
        value
    }

    fn project(&self, name: &str) -> PathBuf {
        let dir = self.root.join("projects").join(name);
        std::fs::create_dir_all(dir.join("dist/assets")).unwrap();
        dir
    }

    async fn deploy(&self, org: &str, app: &str, dir: &Path) {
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

    async fn logs(&self, app: &str) -> String {
        let body = self
            .api(reqwest::Method::GET, &format!("/v1/apps/{app}/logs"), None)
            .await;
        body["items"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|line| line["msg"].as_str())
            .collect::<Vec<_>>()
            .join("\n")
    }
}

fn write_site(dir: &Path, html: &str, js_name: &str, js: &[u8]) {
    std::fs::write(dir.join("dist/index.html"), html).unwrap();
    std::fs::write(dir.join("dist/assets").join(js_name), js).unwrap();
    std::fs::write(dir.join("dist/assets").join(CSS_NAME), CSS).unwrap();
    std::fs::write(dir.join("dist/logo.png"), LOGO).unwrap();
}

async fn fetch(url: &str) -> (u16, Vec<u8>) {
    let response = reqwest::get(url).await.unwrap();
    let status = response.status().as_u16();
    let body = response.bytes().await.unwrap().to_vec();
    (status, body)
}

fn object(s3: &Server, key: &str) -> String {
    format!("{}/{BUCKET}/{key}", s3.endpoint)
}

#[tokio::test]
async fn cdn_and_backup_round_trip_against_embedded_s3() {
    let s3 = Server::start().await;
    let edge = start(Some(cdn_config(&s3)), Some(backup_config(&s3))).await;
    let http = reqwest::Client::new();

    let refused = http
        .put(object(&s3, "sites/web/nope.js"))
        .header(
            "authorization",
            format!(
                "AWS4-HMAC-SHA256 Credential={ACCESS_KEY}/20260101/{REGION}/s3/aws4_request, \
SignedHeaders=host;x-amz-content-sha256;x-amz-date, \
Signature=0000000000000000000000000000000000000000000000000000000000000000"
            ),
        )
        .header("x-amz-date", "20260101T000000Z")
        .header(
            "x-amz-content-sha256",
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855",
        )
        .body(Vec::<u8>::new())
        .send()
        .await
        .unwrap();
    assert_eq!(refused.status(), 403, "a bad signature is rejected");
    let (missing, _) = fetch(&object(&s3, "sites/web/nope.js")).await;
    assert_eq!(missing, 404, "the rejected put wrote nothing");

    let org = edge.org().await;
    let dir = edge.project("web");
    write_site(&dir, &page(JS_NAME), JS_NAME, JS);
    edge.deploy(&org, "web", &dir).await;

    let cdn = format!("{}/sites/web", s3.public_url());
    let js_url = format!("{cdn}/assets/{JS_NAME}");
    let css_url = format!("{cdn}/assets/{CSS_NAME}");
    let home = edge.get(&format!("web.{BASE}"), "/").await;
    assert_eq!(home.status, 200, "{}", home.text());
    let html = home.text();
    assert!(html.contains(&format!(r#"href="{css_url}""#)), "{html}");
    assert!(html.contains(&format!(r#"src="{js_url}""#)), "{html}");
    assert!(html.contains(&format!("src='{js_url}'")), "{html}");
    assert!(html.contains(r#"src="/logo.png""#), "{html}");
    assert!(html.contains(r#"href="/about""#), "{html}");
    assert!(
        html.contains(&format!(r#"data-src="/assets/{JS_NAME}""#)),
        "{html}"
    );
    assert_eq!(home.header("cache-control"), "no-cache");
    assert!(
        edge.logs("web")
            .await
            .contains("2 uploaded, 0 already there, 1 pages rewritten"),
        "{}",
        edge.logs("web").await
    );

    let (js_status, js_body) = fetch(&js_url).await;
    assert_eq!(js_status, 200);
    assert_eq!(js_body, JS);
    let (css_status, css_body) = fetch(&css_url).await;
    assert_eq!(css_status, 200);
    assert_eq!(css_body, CSS);
    let (html_object, _) = fetch(&object(&s3, "sites/web/index.html")).await;
    assert_eq!(html_object, 404);
    let (logo_object, _) = fetch(&object(&s3, "sites/web/logo.png")).await;
    assert_eq!(logo_object, 404);

    let origin_js = edge
        .get(&format!("web.{BASE}"), &format!("/assets/{JS_NAME}"))
        .await;
    assert_eq!(origin_js.status, 200);
    assert_eq!(origin_js.body, JS);
    assert_eq!(
        origin_js.header("cache-control"),
        "public, max-age=31536000, immutable"
    );
    let origin_logo = edge.get(&format!("web.{BASE}"), "/logo.png").await;
    assert_eq!(origin_logo.status, 200);
    assert_eq!(origin_logo.body, LOGO);

    edge.deploy(&org, "web", &dir).await;
    let again = edge.logs("web").await;
    assert!(again.contains("0 uploaded, 2 already there"), "{again}");
    let still = edge.get(&format!("web.{BASE}"), "/").await;
    assert!(still.text().contains(&js_url), "{}", still.text());

    std::fs::remove_file(dir.join("dist/assets").join(JS_NAME)).unwrap();
    write_site(&dir, &page(JS_NEXT_NAME), JS_NEXT_NAME, JS_NEXT);
    std::fs::remove_file(dir.join("dist/assets").join(JS_NAME)).ok();
    edge.deploy(&org, "web", &dir).await;
    let next_url = format!("{cdn}/assets/{JS_NEXT_NAME}");
    let next_page = edge.get(&format!("web.{BASE}"), "/").await;
    assert!(next_page.text().contains(&next_url), "{}", next_page.text());
    let (old_status, old_body) = fetch(&js_url).await;
    assert_eq!(old_status, 200);
    assert_eq!(old_body, JS);
    let (new_status, new_body) = fetch(&next_url).await;
    assert_eq!(new_status, 200);
    assert_eq!(new_body, JS_NEXT);

    let plain = edge.project("plain");
    std::fs::write(plain.join("lacho.json"), r#"{"cdn":false}"#).unwrap();
    write_site(&plain, &page(JS_NAME), JS_NAME, JS);
    edge.deploy(&org, "plain", &plain).await;
    let plain_page = edge.get(&format!("plain.{BASE}"), "/").await;
    assert!(
        plain_page
            .text()
            .contains(&format!(r#"src="/assets/{JS_NAME}""#)),
        "{}",
        plain_page.text()
    );
    assert!(
        !plain_page.text().contains(&s3.endpoint),
        "{}",
        plain_page.text()
    );
    let (plain_object, _) = fetch(&object(&s3, &format!("sites/plain/assets/{JS_NAME}"))).await;
    assert_eq!(plain_object, 404);

    edge.api(
        reqwest::Method::POST,
        &format!("/v1/orgs/{org}/apps"),
        Some(json!({ "id": "store", "name": "store" })),
    )
    .await;
    let app_dir = edge.core.runtime.orgs().app_dir_for_id("store").unwrap();
    std::fs::create_dir_all(app_dir.join("sqlite")).unwrap();
    std::fs::create_dir_all(app_dir.join("valkey")).unwrap();
    std::fs::write(app_dir.join("sqlite/db"), b"sqlite-v1").unwrap();
    std::fs::write(app_dir.join("valkey/dump"), b"valkey-v1").unwrap();
    let saved = edge
        .api(reqwest::Method::POST, "/v1/apps/store/backups", None)
        .await;
    let stamp = saved["id"].as_str().unwrap().to_string();
    assert_eq!(saved["addons"], json!(["sqlite", "valkey"]));
    let (db_status, db_body) = fetch(&object(
        &s3,
        &format!("backups/apps/store/{stamp}/sqlite/db"),
    ))
    .await;
    assert_eq!(db_status, 200);
    assert_eq!(db_body, b"sqlite-v1");

    std::fs::write(app_dir.join("sqlite/db"), b"sqlite-changed").unwrap();
    std::fs::write(app_dir.join("valkey/dump"), b"valkey-changed").unwrap();
    edge.api(
        reqwest::Method::POST,
        &format!("/v1/apps/store/backups/{stamp}/restore"),
        None,
    )
    .await;
    assert_eq!(
        std::fs::read(app_dir.join("sqlite/db")).unwrap(),
        b"sqlite-v1"
    );
    assert_eq!(
        std::fs::read(app_dir.join("valkey/dump")).unwrap(),
        b"valkey-v1"
    );

    edge.api(
        reqwest::Method::DELETE,
        &format!("/v1/apps/store/backups/{stamp}"),
        Some(json!({ "addon": "sqlite" })),
    )
    .await;
    let listed = edge
        .api(reqwest::Method::GET, "/v1/apps/store/backups", None)
        .await;
    assert_eq!(listed["items"][0]["addons"], json!(["valkey"]));
    let (gone, _) = fetch(&object(
        &s3,
        &format!("backups/apps/store/{stamp}/sqlite/db"),
    ))
    .await;
    assert_eq!(gone, 404);
    let (kept, kept_body) = fetch(&object(
        &s3,
        &format!("backups/apps/store/{stamp}/valkey/dump"),
    ))
    .await;
    assert_eq!(kept, 200);
    assert_eq!(kept_body, b"valkey-v1");

    edge.api(
        reqwest::Method::PUT,
        "/v1/apps/store/addons/sqlite/backup",
        Some(json!({ "keep": 1 })),
    )
    .await;
    edge.api(
        reqwest::Method::PUT,
        "/v1/apps/store/addons/valkey/backup",
        Some(json!({ "keep": 1 })),
    )
    .await;
    tokio::time::sleep(Duration::from_millis(1100)).await;
    std::fs::write(app_dir.join("sqlite/db"), b"sqlite-v2").unwrap();
    std::fs::write(app_dir.join("valkey/dump"), b"valkey-v2").unwrap();
    let second = edge
        .api(reqwest::Method::POST, "/v1/apps/store/backups", None)
        .await;
    let stamp2 = second["id"].as_str().unwrap();
    assert_ne!(stamp2, stamp);
    let left = edge
        .api(reqwest::Method::GET, "/v1/apps/store/backups", None)
        .await;
    assert_eq!(left["items"].as_array().unwrap().len(), 1, "{left}");
    assert_eq!(left["items"][0]["id"], stamp2);
    let (v2_status, v2_body) = fetch(&object(
        &s3,
        &format!("backups/apps/store/{stamp2}/sqlite/db"),
    ))
    .await;
    assert_eq!(v2_status, 200);
    assert_eq!(v2_body, b"sqlite-v2");
    let (old_stamp, _) = fetch(&object(
        &s3,
        &format!("backups/apps/store/{stamp}/valkey/dump"),
    ))
    .await;
    assert_eq!(old_stamp, 404);

    sqlx::query("CREATE TABLE s3_probe (v TEXT)")
        .execute(&edge.core.db)
        .await
        .unwrap();
    sqlx::query("INSERT INTO s3_probe (v) VALUES ('before')")
        .execute(&edge.core.db)
        .await
        .unwrap();
    let platform = edge.api(reqwest::Method::POST, "/v1/backups", None).await;
    let platform_id = platform["id"].as_str().unwrap();
    let (header_status, header) = fetch(&object(
        &s3,
        &format!("backups/platform/{platform_id}/lacho.db"),
    ))
    .await;
    assert_eq!(header_status, 200);
    assert!(
        header.starts_with(b"SQLite format 3"),
        "platform backup is the database"
    );
    sqlx::query("UPDATE s3_probe SET v = 'after'")
        .execute(&edge.core.db)
        .await
        .unwrap();
    edge.api(
        reqwest::Method::POST,
        &format!("/v1/backups/{platform_id}/restore"),
        None,
    )
    .await;
    let restored: (String,) = sqlx::query_as("SELECT v FROM s3_probe")
        .fetch_one(&edge.core.db)
        .await
        .unwrap();
    assert_eq!(restored.0, "before");
}

#[tokio::test]
async fn cdn_upload_failure_still_serves_from_origin() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    drop(listener);
    let endpoint = format!("http://127.0.0.1:{port}");
    let edge = start(
        Some(CdnConfig {
            endpoint: endpoint.clone(),
            bucket: BUCKET.into(),
            region: REGION.into(),
            access_key: ACCESS_KEY.into(),
            secret_key: SECRET_KEY.into(),
            public_url: format!("{endpoint}/{BUCKET}"),
            prefix: "sites".into(),
            path_style: true,
        }),
        None,
    )
    .await;
    let org = edge.org().await;
    let dir = edge.project("web");
    write_site(&dir, &page(JS_NAME), JS_NAME, JS);
    edge.deploy(&org, "web", &dir).await;
    let page = edge.get(&format!("web.{BASE}"), "/").await;
    assert_eq!(page.status, 200);
    assert!(
        page.text().contains(&format!(r#"src="/assets/{JS_NAME}""#)),
        "{}",
        page.text()
    );
    assert!(!page.text().contains(&endpoint), "{}", page.text());
    let origin = edge
        .get(&format!("web.{BASE}"), &format!("/assets/{JS_NAME}"))
        .await;
    assert_eq!(origin.body, JS);
    let logs = edge.logs("web").await;
    assert!(
        logs.contains("upload failed, serving assets from origin"),
        "{logs}"
    );
}
