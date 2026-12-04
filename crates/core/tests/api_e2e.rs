//! The `/v1` API and MCP against a real runtime: people, orgs, keys, apps,
//! deploys, runs, jobs, env, addons, domains, TLS, limits and usage.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use axum::http::{Method, Request, StatusCode};
use http_body_util::BodyExt;
use lacho_core::accounts;
use lacho_core::dns::MapDnsChecker;
use lacho_core::source::{SourceRegistry, SourcesConfig};
use lacho_core::{Config, Core, SystemApp};
use lacho_runtime::{EffectiveLimits, EgressConfig, Runtime, RuntimeConfig};
use serde_json::{json, Value};
use tower::ServiceExt;

const PLATFORM_KEY: &str = "platform-key-for-tests-0123456789";
const BASE: &str = "lacho.test";

struct Harness {
    core: Core,
    root: PathBuf,
    projects: PathBuf,
}

impl Drop for Harness {
    fn drop(&mut self) {
        self.core.runtime.shutdown();
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

fn toolchain(name: &str) -> Option<PathBuf> {
    let p = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../.toolchain")
        .join(name);
    p.is_file().then_some(p)
}

async fn harness(name: &str) -> Harness {
    open_harness(name, None).await
}

async fn open_harness(name: &str, system_source: Option<PathBuf>) -> Harness {
    open_harness_with(name, system_source, |_| {}).await
}

async fn open_harness_with(name: &str, system_source: Option<PathBuf>, tweak: impl FnOnce(&mut Config)) -> Harness {
    let root = std::env::temp_dir().join(format!("lacho-core-e2e-{name}-{}", uuid::Uuid::new_v4()));
    let projects = root.join("projects");
    std::fs::create_dir_all(&projects).unwrap();
    let sources: SourcesConfig = toml::from_str(&format!(
        "default = \"filesystem\"\n[entries.filesystem]\ntype = \"filesystem\"\nenabled = true\nroot = \"{}\"\n",
        projects.display()
    ))
    .unwrap();
    let config = Config {
        data_dir: root.join("state"),
        max_upload_bytes: 8 << 20,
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
            source: system_source,
        }],
    };
    let mut config = config;
    tweak(&mut config);
    lacho_core::migrate_db(&config.database_url())
        .await
        .unwrap();
    let mut addon_wasm = HashMap::new();
    for kind in ["sqlite", "valkey", "postgres"] {
        if let Some(p) = toolchain(&format!("lacho-{kind}.wasm")) {
            addon_wasm.insert(kind.to_string(), p);
        }
    }
    let runtime = Runtime::new(RuntimeConfig {
        data_root: root.join("apps"),
        max_instances: 32,
        warm_max: 16,
        host_memory_bytes: None,
        defaults: EffectiveLimits::builtin_defaults(),
        egress: EgressConfig::default(),
        addon_wasm,
        module_cache: Some(PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("modules")),
    })
    .unwrap();
    let mut core = Core::open(config, runtime).await.unwrap();
    core.deploy_system_apps().await.unwrap();
    core.dns = Arc::new(
        MapDnsChecker::new([
            ("www.shop.test", "site.lacho.test"),
            ("other.test", "site.lacho.test"),
            ("_acme-challenge.shop.test", "x"),
        ])
        .with_a("shop.test", ["192.0.2.1"])
        .with_a("site.lacho.test", ["192.0.2.1"]),
    );
    Harness {
        core,
        root,
        projects,
    }
}

impl Harness {
    async fn raw(
        &self,
        method: Method,
        path: &str,
        token: Option<&str>,
        body: Body,
        content_type: &str,
    ) -> (StatusCode, Value) {
        let mut req = Request::builder().method(method).uri(path);
        if let Some(t) = token {
            req = req.header("authorization", format!("Bearer {t}"));
        }
        let req = req.header("content-type", content_type).body(body).unwrap();
        let resp = lacho_core::api::router(self.core.clone())
            .oneshot(req)
            .await
            .unwrap();
        let status = resp.status();
        let bytes = resp.into_body().collect().await.unwrap().to_bytes();
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        )
    }

    async fn call(
        &self,
        method: Method,
        path: &str,
        token: Option<&str>,
        body: Option<Value>,
    ) -> (StatusCode, Value) {
        let body = body
            .map(|b| Body::from(b.to_string()))
            .unwrap_or_else(Body::empty);
        self.raw(method, path, token, body, "application/json")
            .await
    }

    async fn ok(&self, method: Method, path: &str, token: &str, body: Option<Value>) -> Value {
        let (status, body) = self.call(method, path, Some(token), body).await;
        assert!(status.is_success(), "{path}: {status} {body}");
        body
    }

    /// An org with an all-scopes org key, made by the operator.
    async fn provision(&self, name: &str) -> (String, String) {
        let org = self
            .ok(
                Method::POST,
                "/v1/orgs",
                PLATFORM_KEY,
                Some(json!({ "name": name })),
            )
            .await;
        let org = org["id"].as_str().unwrap().to_string();
        let key = self
            .ok(
                Method::POST,
                &format!("/v1/orgs/{org}/keys"),
                PLATFORM_KEY,
                Some(json!({ "name": "ci" })),
            )
            .await;
        (org, key["token"].as_str().unwrap().to_string())
    }

    /// A signed-in user's session token.
    async fn user(&self, email: &str) -> String {
        let user = accounts::upsert_user(&self.core.db, email, Some("Test"), None, true)
            .await
            .unwrap();
        accounts::create_session(&self.core.db, &user.id, Some("test"), None)
            .await
            .unwrap()
            .0
    }

    async fn create_app(&self, org: &str, token: &str, id: &str) -> Value {
        let (status, body) = self
            .call(
                Method::POST,
                &format!("/v1/orgs/{org}/apps"),
                Some(token),
                Some(json!({ "id": id, "name": id, "ui": "web" })),
            )
            .await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        body
    }

    fn project(&self, name: &str, files: &[(&str, &[u8])]) -> String {
        let dir = self.projects.join(name);
        for (rel, data) in files {
            let p = dir.join(rel);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, data).unwrap();
        }
        dir.display().to_string()
    }

    /// Path sources are platform-only; tenants upload archives.
    async fn start_deploy(&self, app: &str, path: &str) -> (StatusCode, Value) {
        self.call(
            Method::POST,
            &format!("/v1/apps/{app}/deploys"),
            Some(PLATFORM_KEY),
            Some(json!({ "source": { "type": "path", "path": path } })),
        )
        .await
    }

    async fn wait_job(&self, token: &str, id: &str) -> Value {
        let job = self
            .ok(
                Method::GET,
                &format!("/v1/jobs/{id}?wait_ms=20000"),
                token,
                None,
            )
            .await;
        assert_eq!(job["done"], true, "{job}");
        job
    }

    async fn deploy(&self, token: &str, app: &str, path: &str) -> Value {
        let (status, body) = self.start_deploy(app, path).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{body}");
        assert_eq!(body["status"], "queued");
        assert_eq!(body["job"]["kind"], "deploy");
        let job = self.wait_job(token, body["id"].as_str().unwrap()).await;
        job["deploy"].clone()
    }
}

fn error_message(body: &Value) -> String {
    body["error"]["message"]
        .as_str()
        .unwrap_or_default()
        .to_string()
}

/// Answers every request with 200 `ok`, and exits 0 as a command.
fn ok_guest() -> Vec<u8> {
    wat::parse_file(Path::new(env!("CARGO_MANIFEST_DIR")).join("../../test/fixtures/socket-ok.wat")).unwrap()
}

fn tar_gz(entries: &[(&str, &[u8])]) -> Vec<u8> {
    let mut b = tar::Builder::new(flate2::write::GzEncoder::new(
        Vec::new(),
        flate2::Compression::fast(),
    ));
    for (path, data) in entries {
        let mut h = tar::Header::new_gnu();
        h.set_size(data.len() as u64);
        h.set_mode(0o644);
        h.set_entry_type(tar::EntryType::Regular);
        b.append_data(&mut h, path, *data).unwrap();
    }
    b.into_inner().unwrap().finish().unwrap()
}

#[tokio::test(flavor = "multi_thread")]
async fn credentials_and_orgs() {
    let h = harness("auth").await;
    let (status, body) = h.call(Method::GET, "/v1/me", None, None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(body["error"]["code"], "unauthorized");
    assert_eq!(
        h.call(Method::GET, "/v1/me", Some("nope"), None).await.0,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        h.call(Method::GET, "/v1/status", None, None).await.0,
        StatusCode::OK
    );

    let (org, token) = h.provision("Acme").await;
    assert!(token.starts_with("lacho_key_"));
    let me = h.ok(Method::GET, "/v1/me", &token, None).await;
    assert_eq!(me["caller"], "key");
    assert_eq!(me["orgs"][0]["id"], org.as_str());

    let (status, _) = h
        .call(
            Method::POST,
            "/v1/orgs",
            Some(&token),
            Some(json!({ "name": "x" })),
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "keys cannot create orgs");

    let (other, _) = h.provision("Other").await;
    let (status, _) = h
        .call(
            Method::POST,
            &format!("/v1/orgs/{other}/apps"),
            Some(&token),
            Some(json!({ "id": "nope", "name": "nope" })),
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "other orgs are invisible");
    assert_eq!(
        h.call(
            Method::GET,
            &format!("/v1/orgs/{other}"),
            Some(&token),
            None
        )
        .await
        .0,
        StatusCode::NOT_FOUND
    );

    let (status, _) = h
        .call(
            Method::PATCH,
            &format!("/v1/orgs/{org}"),
            Some(&token),
            Some(json!({ "name": " " })),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let body = h
        .ok(
            Method::PATCH,
            &format!("/v1/orgs/{org}"),
            &token,
            Some(json!({ "name": "Acme Inc" })),
        )
        .await;
    assert_eq!(body["name"], "Acme Inc");

    let listed = h.ok(Method::GET, "/v1/orgs", PLATFORM_KEY, None).await;
    assert!(listed["items"].as_array().unwrap().len() >= 2);

    h.create_app(&org, &token, "doomed").await;
    assert_eq!(
        h.call(
            Method::DELETE,
            &format!("/v1/orgs/{org}"),
            Some(&token),
            None
        )
        .await
        .0,
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        h.call(Method::GET, "/v1/me", Some(&token), None).await.0,
        StatusCode::UNAUTHORIZED,
        "keys go with the org"
    );
    assert!(h.core.edge.route("doomed.lacho.test").is_none());
    assert!(h.core.runtime.current_release("doomed").is_none());

    let (status, body) = h.call(Method::GET, "/v1/nowhere", None, None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(body["error"]["code"], "not_found");
}

#[tokio::test(flavor = "multi_thread")]
async fn org_by_name() {
    let h = harness("orgname").await;
    let (org, key) = h.provision("Sebula").await;
    let (other, _) = h.provision("Other").await;
    // The org's own key may name it, in any case.
    let app = h
        .ok(
            Method::POST,
            "/v1/orgs/sebula/apps",
            &key,
            Some(json!({ "name": "by-name", "ui": "web" })),
        )
        .await;
    assert_eq!(app["org_id"], org.as_str(), "{app}");
    // A name the key does not belong to is not found, as before.
    let (status, _) = h
        .call(Method::GET, "/v1/orgs/other/apps", Some(&key), None)
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    // The operator sees every org; an id still works.
    h.ok(Method::GET, "/v1/orgs/OTHER/apps", PLATFORM_KEY, None).await;
    h.ok(Method::GET, &format!("/v1/orgs/{other}/apps"), PLATFORM_KEY, None).await;
    // Two orgs with one name: the caller must pass the id.
    h.provision("Other").await;
    let (status, body) = h
        .call(Method::GET, "/v1/orgs/other/apps", Some(PLATFORM_KEY), None)
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
}

#[tokio::test(flavor = "multi_thread")]
async fn users_roles_and_invites() {
    let h = harness("people").await;
    let ann = h.user("ann@example.com").await;
    let ben = h.user("ben@example.com").await;

    let org = h
        .ok(
            Method::POST,
            "/v1/orgs",
            &ann,
            Some(json!({ "name": "Ann's" })),
        )
        .await;
    assert_eq!(org["role"], "owner");
    let org = org["id"].as_str().unwrap().to_string();
    let me = h.ok(Method::GET, "/v1/me", &ann, None).await;
    assert_eq!(me["caller"], "user");
    assert_eq!(me["orgs"][0]["role"], "owner");
    assert_eq!(
        h.call(Method::GET, &format!("/v1/orgs/{org}"), Some(&ben), None)
            .await
            .0,
        StatusCode::NOT_FOUND
    );

    // Invite Ben as a viewer; the token works once and only for his email.
    let inv = h
        .ok(
            Method::POST,
            &format!("/v1/orgs/{org}/invites"),
            &ann,
            Some(json!({ "email": "Ben@Example.com", "role": "viewer" })),
        )
        .await;
    let invite = inv["token"].as_str().unwrap().to_string();
    assert!(inv["url"]
        .as_str()
        .unwrap()
        .starts_with("https://lacho.test/invite/"));
    let preview = h
        .call(Method::GET, &format!("/v1/invites/{invite}"), None, None)
        .await
        .1;
    assert_eq!(preview["org"]["name"], "Ann's");
    let carl = h.user("carl@example.com").await;
    assert_eq!(
        h.call(
            Method::POST,
            &format!("/v1/invites/{invite}/accept"),
            Some(&carl),
            None
        )
        .await
        .0,
        StatusCode::FORBIDDEN
    );
    let joined = h
        .ok(
            Method::POST,
            &format!("/v1/invites/{invite}/accept"),
            &ben,
            None,
        )
        .await;
    assert_eq!(joined["role"], "viewer");
    assert_eq!(
        h.call(
            Method::POST,
            &format!("/v1/invites/{invite}/accept"),
            Some(&ben),
            None
        )
        .await
        .0,
        StatusCode::NOT_FOUND
    );

    // Viewers read; they do not change things.
    h.create_app(&org, &ann, "web").await;
    assert_eq!(
        h.ok(Method::GET, &format!("/v1/orgs/{org}/apps"), &ben, None)
            .await["items"][0]["id"],
        "web"
    );
    let (status, body) = h
        .call(Method::POST, "/v1/apps/web/restart", Some(&ben), None)
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert!(error_message(&body).contains("viewer"), "{body}");
    assert_eq!(
        h.call(
            Method::GET,
            "/v1/apps/web/env?reveal=true",
            Some(&ben),
            None
        )
        .await
        .0,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        h.call(
            Method::GET,
            &format!("/v1/orgs/{org}/keys"),
            Some(&ben),
            None
        )
        .await
        .0,
        StatusCode::FORBIDDEN
    );

    // Promote to admin: keys yes, `*` and owner changes no.
    let members = format!("/v1/orgs/{org}/members");
    let ben_id = accounts::user_by_email(&h.core.db, "ben@example.com")
        .await
        .unwrap()
        .unwrap()
        .id;
    let ann_id = accounts::user_by_email(&h.core.db, "ann@example.com")
        .await
        .unwrap()
        .unwrap()
        .id;
    h.ok(
        Method::PATCH,
        &format!("{members}/{ben_id}"),
        &ann,
        Some(json!({ "role": "admin" })),
    )
    .await;
    let (status, _) = h
        .call(
            Method::POST,
            &format!("/v1/orgs/{org}/keys"),
            Some(&ben),
            Some(json!({ "name": "all" })),
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "admins cannot grant *");
    let key = h
        .ok(
            Method::POST,
            &format!("/v1/orgs/{org}/keys"),
            &ben,
            Some(json!({ "name": "deploy", "app": "web", "scopes": ["deploy", "apps:read"] })),
        )
        .await;
    assert_eq!(key["key"]["created_by"], ben_id.as_str());
    assert_eq!(
        h.call(
            Method::PATCH,
            &format!("{members}/{ann_id}"),
            Some(&ben),
            Some(json!({ "role": "member" }))
        )
        .await
        .0,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        h.call(Method::DELETE, &format!("/v1/orgs/{org}"), Some(&ben), None)
            .await
            .0,
        StatusCode::FORBIDDEN
    );

    // The last owner stays.
    let (status, _) = h
        .call(
            Method::DELETE,
            &format!("{members}/{ann_id}"),
            Some(&ann),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT);
    let (status, _) = h
        .call(
            Method::PATCH,
            &format!("{members}/{ann_id}"),
            Some(&ann),
            Some(json!({ "role": "admin" })),
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT);
    h.ok(
        Method::PATCH,
        &format!("{members}/{ben_id}"),
        &ann,
        Some(json!({ "role": "owner" })),
    )
    .await;
    assert_eq!(
        h.call(
            Method::DELETE,
            &format!("{members}/{ann_id}"),
            Some(&ann),
            None
        )
        .await
        .0,
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        h.call(Method::GET, &format!("/v1/orgs/{org}"), Some(&ann), None)
            .await
            .0,
        StatusCode::NOT_FOUND
    );

    // Sessions.
    let sessions = h.ok(Method::GET, "/v1/me/sessions", &ben, None).await;
    assert_eq!(sessions["items"][0]["current"], true);
    assert_eq!(
        h.call(Method::POST, "/v1/auth/logout", Some(&ben), None)
            .await
            .0,
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        h.call(Method::GET, "/v1/me", Some(&ben), None).await.0,
        StatusCode::UNAUTHORIZED
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn app_ids_and_system_apps() {
    let h = harness("app-id").await;
    let (org, token) = h.provision("Acme").await;
    let app = h.create_app(&org, &token, "my-shop").await;
    assert_eq!(app["id"], "my-shop");
    assert_eq!(app["url"], "https://my-shop.lacho.test/");
    assert_eq!(app["kind"], "guest");
    assert_eq!(
        h.core.edge.route("MY-SHOP.lacho.test:443").unwrap().app_id,
        "my-shop"
    );

    for bad in ["-shop", "shop-", "Shop", "www", &"a".repeat(64)] {
        let (status, _) = h
            .call(
                Method::POST,
                &format!("/v1/orgs/{org}/apps"),
                Some(&token),
                Some(json!({ "id": bad, "name": "x" })),
            )
            .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{bad}");
    }
    let (status, _) = h
        .call(
            Method::POST,
            &format!("/v1/orgs/{org}/apps"),
            Some(&token),
            Some(json!({ "id": "my-shop", "name": "dup" })),
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "app ids are global");
    let check = h.ok(Method::GET, "/v1/app-ids/my-shop", &token, None).await;
    assert_eq!(check["available"], false);
    assert_eq!(
        h.ok(Method::GET, "/v1/app-ids/fresh", &token, None).await["available"],
        true
    );
    let (status, _) = h
        .call(
            Method::POST,
            &format!("/v1/orgs/{org}/apps"),
            Some(&token),
            Some(json!({ "id": "dashboard", "name": "x" })),
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT);

    let generated = h
        .ok(
            Method::POST,
            &format!("/v1/orgs/{org}/apps"),
            &token,
            Some(json!({ "name": "My Blog!", "addons": [{ "kind": "valkey" }] })),
        )
        .await;
    assert!(
        generated["id"].as_str().unwrap().starts_with("my-blog-"),
        "{generated}"
    );
    assert_eq!(generated["addons"][0]["kind"], "valkey");

    assert_eq!(h.core.edge.route(BASE).unwrap().app_id, "dashboard");
    let sys = "/v1/apps/dashboard";
    assert_eq!(
        h.ok(Method::GET, sys, PLATFORM_KEY, None).await["kind"],
        "system"
    );
    assert_eq!(
        h.call(Method::GET, sys, Some(&token), None).await.0,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        h.call(Method::DELETE, sys, Some(PLATFORM_KEY), None)
            .await
            .0,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        h.call(
            Method::PATCH,
            sys,
            Some(PLATFORM_KEY),
            Some(json!({ "name": "x" }))
        )
        .await
        .0,
        StatusCode::FORBIDDEN
    );
    let (status, _) = h
        .call(
            Method::POST,
            &format!("{sys}/domains"),
            Some(PLATFORM_KEY),
            Some(json!({ "hostname": "dash.example.com" })),
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(
        h.call(Method::DELETE, "/v1/orgs/system", Some(PLATFORM_KEY), None)
            .await
            .0,
        StatusCode::FORBIDDEN
    );

    let dist = h.project(
        "dash",
        &[
            ("dist/index.html", b"<div id=root></div>"),
            ("lacho.json", br#"{"spa":true}"#),
        ],
    );
    assert_eq!(
        h.deploy(PLATFORM_KEY, "dashboard", &dist).await["status"],
        "live"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn system_app_source_deploys_on_first_start_only() {
    let src = std::env::temp_dir().join(format!("lacho-dash-src-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(src.join("public")).unwrap();
    std::fs::write(src.join("public/index.html"), b"<h1>dash</h1>").unwrap();
    let h = open_harness("sys-src", Some(src.clone())).await;
    let release = h
        .core
        .runtime
        .current_release("dashboard")
        .expect("first-start deploy");
    assert_eq!(
        std::fs::read_to_string(release.join("static/index.html")).unwrap(),
        "<h1>dash</h1>"
    );
    let first = h
        .ok(Method::GET, "/v1/apps/dashboard", PLATFORM_KEY, None)
        .await;
    let id = first["current_deploy_id"].as_str().unwrap().to_string();
    h.core.deploy_system_apps().await.unwrap();
    let again = h
        .ok(Method::GET, "/v1/apps/dashboard", PLATFORM_KEY, None)
        .await;
    assert_eq!(again["current_deploy_id"], id);
    let _ = std::fs::remove_dir_all(src);
}

/// A system app whose release an older Lacho built, in a format this one
/// no longer loads, is deployed again from its source at start, instead of
/// answering every request with an error.
#[tokio::test(flavor = "multi_thread")]
async fn a_system_app_built_by_an_older_lacho_is_deployed_again_at_start() {
    let src = std::env::temp_dir().join(format!("lacho-dash-src-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(src.join("public")).unwrap();
    std::fs::write(src.join("public/index.html"), b"<h1>dash</h1>").unwrap();
    let h = open_harness("sys-stale", Some(src.clone())).await;
    let first = h
        .ok(Method::GET, "/v1/apps/dashboard", PLATFORM_KEY, None)
        .await;
    let id = first["current_deploy_id"].as_str().unwrap().to_string();
    // What an older Lacho left: a guest that is a WebAssembly component
    // (version 0x0d, layer 1), and no compiled copy of it.
    let release = h.core.runtime.current_release("dashboard").unwrap();
    std::fs::write(
        release.join("guest.wasm"),
        [0x00, 0x61, 0x73, 0x6d, 0x0d, 0x00, 0x01, 0x00],
    )
    .unwrap();
    let _ = std::fs::remove_file(release.join("guest.cwasm"));
    assert!(h.core.runtime.current_release_loads("dashboard").is_err());

    h.core.deploy_system_apps().await.unwrap();
    let again = h
        .ok(Method::GET, "/v1/apps/dashboard", PLATFORM_KEY, None)
        .await;
    assert_ne!(again["current_deploy_id"], id, "deployed again");
    assert!(h.core.runtime.current_release_loads("dashboard").is_ok());
    let release = h.core.runtime.current_release("dashboard").unwrap();
    assert_eq!(
        std::fs::read_to_string(release.join("static/index.html")).unwrap(),
        "<h1>dash</h1>"
    );
    let _ = std::fs::remove_dir_all(src);
}

#[tokio::test(flavor = "multi_thread")]
async fn deploys_runs_jobs_and_uploads() {
    let h = harness("deploy").await;
    let (org, token) = h.provision("Acme").await;
    h.create_app(&org, &token, "site").await;

    let big = "x".repeat(4096);
    let path = h.project(
        "site",
        &[
            ("dist/index.html", b"<h1>site</h1>"),
            ("dist/assets/app.js", big.as_bytes()),
        ],
    );
    let deploy = h.deploy(&token, "site", &path).await;
    assert_eq!(deploy["status"], "live", "{deploy}");
    let release = h.core.runtime.current_release("site").unwrap();
    assert!(release.join("static/index.html").is_file());
    assert!(
        release.join("static/assets/app.js.br").is_file(),
        "precompressed"
    );
    let route = h.core.edge.route("site.lacho.test").unwrap();
    assert!(route.site.files.iter().any(|r| r == "/assets/app.js"));
    assert!(!route.site.files.iter().any(|r| r.ends_with(".br")));
    let app = h.ok(Method::GET, "/v1/apps/site", &token, None).await;
    assert_eq!(app["status"], "live");
    assert_eq!(app["current_deploy_id"], deploy["id"]);
    assert_eq!(app["latest_deploy"]["id"], deploy["id"]);

    // Failures are recorded and keep the live release.
    let outside = h.root.join("outside");
    std::fs::create_dir_all(&outside).unwrap();
    let (status, body) = h.start_deploy("site", &outside.display().to_string()).await;
    assert_eq!(status, StatusCode::ACCEPTED);
    let failed = h.wait_job(&token, body["id"].as_str().unwrap()).await;
    assert_eq!(failed["ok"], false);
    assert!(
        failed["deploy"]["error_message"]
            .as_str()
            .unwrap()
            .contains("outside"),
        "{failed}"
    );
    assert!(h
        .core
        .runtime
        .current_release("site")
        .unwrap()
        .join("static/index.html")
        .is_file());
    let empty = h.project("empty", &[("README", b"hi")]);
    let (_, body) = h.start_deploy("site", &empty).await;
    let failed = h.wait_job(&token, body["id"].as_str().unwrap()).await;
    assert!(
        failed["deploy"]["error_message"]
            .as_str()
            .unwrap()
            .contains("nothing to deploy"),
        "{failed}"
    );
    let (status, _) = h
        .call(Method::POST, "/v1/apps/site/deploys", Some(&token), None)
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "no repo linked, no source");
    assert_eq!(
        h.start_deploy("missing", &path).await.0,
        StatusCode::NOT_FOUND
    );
    let (status, _) = h
        .call(
            Method::POST,
            "/v1/apps/site/deploys",
            Some(&token),
            Some(json!({ "source": { "type": "path", "path": path } })),
        )
        .await;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "org keys cannot read server paths"
    );

    let page = h
        .ok(Method::GET, "/v1/apps/site/deploys?limit=2", &token, None)
        .await;
    assert_eq!(page["total"], 3);
    assert_eq!(page["items"].as_array().unwrap().len(), 2);
    assert_eq!(page["next_cursor"], "2");
    let rest = h
        .ok(
            Method::GET,
            "/v1/apps/site/deploys?limit=2&cursor=2",
            &token,
            None,
        )
        .await;
    assert_eq!(rest["items"].as_array().unwrap().len(), 1);
    assert_eq!(rest["next_cursor"], Value::Null);

    // Prebuilt archive upload.
    let archive = tar_gz(&[("dist/index.html", b"<h1>uploaded</h1>")]);
    let (status, body) = h
        .raw(
            Method::POST,
            "/v1/apps/site/deploys/upload",
            Some(&token),
            Body::from(archive),
            "application/gzip",
        )
        .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    let job = h.wait_job(&token, body["id"].as_str().unwrap()).await;
    assert_eq!(job["ok"], true, "{job}");
    let index = std::fs::read_to_string(
        h.core
            .runtime
            .current_release("site")
            .unwrap()
            .join("static/index.html"),
    )
    .unwrap();
    assert_eq!(index, "<h1>uploaded</h1>");
    let (status, _) = h
        .raw(
            Method::POST,
            "/v1/apps/site/deploys/upload",
            Some(&token),
            Body::from("not a tar"),
            "application/gzip",
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    // Guest deploy, then a run against its command entrypoint.
    h.create_app(&org, &token, "svc").await;
    let (status, _) = h
        .call(
            Method::POST,
            "/v1/apps/svc/runs",
            Some(&token),
            Some(json!({ "command": "migrate" })),
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "nothing live yet");
    let wasm = ok_guest();
    let svc = h.project("svc", &[("guest.wasm", &wasm)]);
    assert_eq!(h.deploy(&token, "svc", &svc).await["status"], "live");
    let reply = h
        .core
        .rt(|rt| {
            rt.serve(
                "svc",
                lacho_runtime::Request {
                    method: "GET".into(),
                    path: "/".into(),
                    ..Default::default()
                },
            )
            .map_err(|e| anyhow::anyhow!("{e}"))
        })
        .await
        .unwrap();
    assert_eq!((reply.status, reply.body.as_slice()), (200, &b"ok"[..]));

    let (status, body) = h
        .call(
            Method::POST,
            "/v1/apps/svc/runs",
            Some(&token),
            Some(json!({ "command": "migrate --seed" })),
        )
        .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    let job = h.wait_job(&token, body["id"].as_str().unwrap()).await;
    assert_eq!(job["kind"], "run");
    assert_eq!(job["ok"], true, "{job}");
    assert_eq!(job["run"]["exit_code"], 0);
    assert_eq!(job["run"]["command"], "migrate --seed");
    assert_eq!(
        h.ok(Method::GET, "/v1/apps/svc/runs", &token, None).await["items"]
            .as_array()
            .unwrap()
            .len(),
        1
    );

    assert_eq!(
        h.call(Method::POST, "/v1/apps/site/restart", Some(&token), None)
            .await
            .0,
        StatusCode::ACCEPTED
    );
    let logs = h
        .ok(Method::GET, "/v1/apps/svc/logs?limit=50", &token, None)
        .await;
    assert!(logs["items"].to_string().contains("deployed"), "{logs}");
}

#[tokio::test(flavor = "multi_thread")]
async fn env_and_app_keys() {
    let h = harness("env").await;
    let (org, token) = h.provision("Acme").await;
    h.create_app(&org, &token, "one").await;
    h.create_app(&org, &token, "two").await;
    let env = |app: &str| format!("/v1/apps/{app}/env");

    assert_eq!(
        h.call(Method::GET, &env("one"), None, None).await.0,
        StatusCode::UNAUTHORIZED
    );
    let body = h
        .ok(
            Method::PATCH,
            &env("one"),
            &token,
            Some(json!({ "set": { "API_URL": "https://x", "SECRET": "s" } })),
        )
        .await;
    assert!(
        body["items"][0].get("value").is_none(),
        "values only with reveal"
    );
    let body = h
        .ok(
            Method::GET,
            &format!("{}?reveal=true", env("one")),
            &token,
            None,
        )
        .await;
    assert!(
        body["items"]
            .as_array()
            .unwrap()
            .contains(&json!({ "key": "SECRET", "value": "s" })),
        "{body}"
    );
    assert!(h.ok(Method::GET, &env("two"), &token, None).await["items"]
        .as_array()
        .unwrap()
        .is_empty());
    assert_eq!(
        h.call(
            Method::PATCH,
            &env("one"),
            Some(&token),
            Some(json!({ "set": { "bad-key": "x" } }))
        )
        .await
        .0,
        StatusCode::BAD_REQUEST
    );
    let body = h
        .ok(
            Method::PATCH,
            &env("one"),
            &token,
            Some(json!({ "unset": ["SECRET"] })),
        )
        .await;
    assert_eq!(body["items"], json!([{ "key": "API_URL" }]));
    assert_eq!(
        h.call(Method::DELETE, &env("one"), Some(&token), None)
            .await
            .0,
        StatusCode::NO_CONTENT
    );
    assert!(h.ok(Method::GET, &env("one"), &token, None).await["items"]
        .as_array()
        .unwrap()
        .is_empty());

    let keys = format!("/v1/orgs/{org}/keys");
    let body = h
        .ok(
            Method::POST,
            &keys,
            &token,
            Some(json!({ "name": "runner", "app": "one", "scopes": ["run"] })),
        )
        .await;
    let sk = body["token"].as_str().unwrap().to_string();
    let key_id = body["key"]["id"].as_str().unwrap().to_string();
    assert_eq!(body["key"]["app_id"], "one");
    let list = h
        .ok(Method::GET, &format!("{keys}?app=one"), &token, None)
        .await;
    assert_eq!(list["items"].as_array().unwrap().len(), 1);
    assert!(!list.to_string().contains(&sk), "the token is shown once");
    for scopes in [json!(["admin"]), json!([])] {
        let (status, _) = h
            .call(
                Method::POST,
                &keys,
                Some(&token),
                Some(json!({ "name": "x", "scopes": scopes })),
            )
            .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{scopes}");
    }
    assert_eq!(
        h.call(
            Method::GET,
            &format!("/v1/orgs/{org}/apps"),
            Some(&sk),
            None
        )
        .await
        .0,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        h.call(Method::GET, "/v1/apps/two/runs", Some(&sk), None)
            .await
            .0,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        h.call(Method::GET, "/v1/apps/one/runs", Some(&sk), None)
            .await
            .0,
        StatusCode::OK
    );
    assert_eq!(
        h.call(Method::GET, "/v1/apps/one/logs", Some(&sk), None)
            .await
            .0,
        StatusCode::FORBIDDEN,
        "no logs:read"
    );
    h.ok(
        Method::PATCH,
        &format!("/v1/keys/{key_id}"),
        &token,
        Some(json!({ "scopes": ["run", "logs:read"] })),
    )
    .await;
    assert_eq!(
        h.call(Method::GET, "/v1/apps/one/logs", Some(&sk), None)
            .await
            .0,
        StatusCode::OK
    );
    assert_eq!(
        h.call(
            Method::DELETE,
            &format!("/v1/keys/{key_id}"),
            Some(&token),
            None
        )
        .await
        .0,
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        h.call(Method::GET, "/v1/apps/one/runs", Some(&sk), None)
            .await
            .0,
        StatusCode::UNAUTHORIZED
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn addons_and_queries() {
    let h = harness("addons").await;
    let (org, token) = h.provision("Acme").await;
    let app = h.create_app(&org, &token, "db").await;
    assert!(app["addons"].as_array().unwrap().is_empty());
    let addons = "/v1/apps/db/addons";

    let (status, body) = h
        .call(
            Method::POST,
            addons,
            Some(&token),
            Some(json!({ "kind": "cassandra" })),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(
        error_message(&body).contains("unknown addon kind `cassandra`"),
        "{body}"
    );

    if toolchain("lacho-sqlite.wasm").is_none() {
        eprintln!("skip sqlite: .toolchain/lacho-sqlite.wasm missing");
        return;
    }
    assert_eq!(
        h.call(
            Method::POST,
            addons,
            Some(&token),
            Some(json!({ "kind": "sqlite" }))
        )
        .await
        .0,
        StatusCode::CREATED
    );
    let (status, body) = h
        .call(
            Method::POST,
            addons,
            Some(&token),
            Some(json!({ "kind": "sqlite" })),
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert!(error_message(&body).contains("already attached"));

    let site = h.project("db", &[("dist/index.html", b"x")]);
    assert_eq!(h.deploy(&token, "db", &site).await["status"], "live");
    let query = "/v1/apps/db/addons/sqlite/query";
    h.ok(
        Method::POST,
        query,
        &token,
        Some(json!({ "sql": "CREATE TABLE t (v TEXT)" })),
    )
    .await;
    h.ok(
        Method::POST,
        query,
        &token,
        Some(json!({ "sql": "INSERT INTO t VALUES ('hello')" })),
    )
    .await;
    let body = h
        .ok(
            Method::POST,
            query,
            &token,
            Some(json!({ "sql": "SELECT v FROM t" })),
        )
        .await;
    assert!(body.to_string().contains("hello"), "{body}");

    assert_eq!(
        h.call(
            Method::DELETE,
            &format!("{addons}/sqlite"),
            Some(&token),
            None
        )
        .await
        .0,
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        h.call(
            Method::POST,
            query,
            Some(&token),
            Some(json!({ "sql": "SELECT 1" }))
        )
        .await
        .0,
        StatusCode::NOT_FOUND
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn custom_domains_and_tls() {
    let h = harness("domains").await;
    let (org, token) = h.provision("Acme").await;
    h.create_app(&org, &token, "site").await;
    h.create_app(&org, &token, "rival").await;
    let domains = |app: &str| format!("/v1/apps/{app}/domains");

    let (status, body) = h
        .call(
            Method::POST,
            &domains("site"),
            Some(&token),
            Some(json!({ "hostname": "WWW.Shop.test." })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert_eq!(body["hostname"], "www.shop.test");
    assert_eq!(body["status"], "pending");
    assert_eq!(body["target"], "site.lacho.test");
    let add = |app: &'static str, host: &'static str| {
        let h = &h;
        let token = token.clone();
        async move {
            h.call(
                Method::POST,
                &format!("/v1/apps/{app}/domains"),
                Some(&token),
                Some(json!({ "hostname": host })),
            )
            .await
            .0
        }
    };
    assert_eq!(add("site", "www.shop.test").await, StatusCode::CONFLICT);
    assert_eq!(
        add("rival", "www.shop.test").await,
        StatusCode::CREATED,
        "pending rows do not squat"
    );
    assert_eq!(
        add("site", "site.lacho.test").await,
        StatusCode::BAD_REQUEST
    );
    assert_eq!(add("site", "x.lacho.test").await, StatusCode::BAD_REQUEST);

    assert!(h.core.edge.route("www.shop.test").is_none());
    let body = h
        .ok(
            Method::POST,
            &format!("{}/www.shop.test/verify", domains("site")),
            &token,
            None,
        )
        .await;
    assert_eq!(body["status"], "active");
    assert_eq!(h.core.edge.route("www.shop.test").unwrap().app_id, "site");
    let (status, _) = h
        .call(
            Method::POST,
            &format!("{}/www.shop.test/verify", domains("rival")),
            Some(&token),
            None,
        )
        .await;
    assert_eq!(
        status,
        StatusCode::UNPROCESSABLE_ENTITY,
        "rival's DNS check fails first"
    );

    assert_eq!(add("site", "shop.test").await, StatusCode::CREATED);
    h.ok(
        Method::POST,
        &format!("{}/shop.test/verify", domains("site")),
        &token,
        None,
    )
    .await;

    assert_eq!(add("site", "nope.test").await, StatusCode::CREATED);
    let (status, body) = h
        .call(
            Method::POST,
            &format!("{}/nope.test/verify", domains("site")),
            Some(&token),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(body["error"]["code"], "dns_not_ready");
    let list = h.ok(Method::GET, &domains("site"), &token, None).await;
    let nope = list["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|d| d["hostname"] == "nope.test")
        .unwrap()
        .clone();
    assert_eq!(nope["status"], "failed");
    assert!(nope["last_error"]
        .as_str()
        .unwrap()
        .contains("does not point"));

    let mut issued = false;
    for _ in 0..200 {
        if lacho_core::db::get_app_cert(&h.core.db, "www.shop.test")
            .await
            .unwrap()
            .is_some()
        {
            issued = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert!(issued, "custom-domain leaf issued");
    let leaf = h.core.edge.cert_for("www.shop.test").unwrap();
    let platform = h.core.edge.cert_for("site.lacho.test");
    assert!(platform.is_none() || platform.unwrap().cert_pem != leaf.cert_pem);

    assert_eq!(
        h.call(
            Method::DELETE,
            &format!("{}/www.shop.test", domains("site")),
            Some(&token),
            None
        )
        .await
        .0,
        StatusCode::NO_CONTENT
    );
    assert!(h.core.edge.route("www.shop.test").is_none());
    assert!(lacho_core::db::get_app_cert(&h.core.db, "www.shop.test")
        .await
        .unwrap()
        .is_none());
}

#[tokio::test(flavor = "multi_thread")]
async fn platform_leaf_survives_restart() {
    let h = harness("tls").await;
    lacho_core::tls::ensure_tls(&h.core).await.unwrap();
    let first = h
        .core
        .edge
        .cert_for("anything.lacho.test")
        .unwrap()
        .cert_pem
        .clone();
    lacho_core::tls::ensure_tls(&h.core).await.unwrap();
    assert_eq!(
        h.core.edge.cert_for("x.lacho.test").unwrap().cert_pem,
        first,
        "fresh leaf is reused"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn limits_and_usage() {
    let h = harness("limits").await;
    let (org, token) = h.provision("Acme").await;
    h.create_app(&org, &token, "web").await;
    let org_limits = format!("/v1/orgs/{org}/limits");

    assert_eq!(
        h.ok(Method::GET, &org_limits, &token, None).await["limits"],
        json!({}),
        "unlimited by default"
    );
    h.ok(
        Method::PUT,
        &org_limits,
        &token,
        Some(json!({ "limits": { "memory_bytes": 1u64 << 30, "requests_per_minute": 600, "on_limit": "pause" } })),
    )
    .await;
    let app_limits = "/v1/apps/web/limits";
    let (status, body) = h
        .call(
            Method::PUT,
            app_limits,
            Some(&token),
            Some(json!({ "limits": { "memory_bytes": 2u64 << 30 } })),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(error_message(&body).contains("memory_bytes"), "{body}");
    h.ok(
        Method::PUT,
        app_limits,
        &token,
        Some(json!({ "limits": { "memory_bytes": 256u64 << 20 } })),
    )
    .await;
    let body = h.ok(Method::GET, app_limits, &token, None).await;
    assert_eq!(body["effective"]["memory_bytes"], 256u64 << 20);
    assert_eq!(body["effective"]["requests_per_minute"], 600);
    assert_eq!(
        h.core
            .runtime
            .orgs()
            .effective_app_limits("web")
            .memory_bytes,
        Some(256 << 20)
    );

    let (status, _) = h
        .call(
            Method::PUT,
            &org_limits,
            Some(&token),
            Some(json!({ "limits": {}, "locked": true })),
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "only the operator locks");
    let body = h
        .ok(
            Method::PUT,
            &org_limits,
            PLATFORM_KEY,
            Some(json!({ "limits": { "disk_bytes": 1024 }, "locked": true })),
        )
        .await;
    assert_eq!(body["locked"], true);
    assert_eq!(
        h.call(
            Method::PUT,
            &org_limits,
            Some(&token),
            Some(json!({ "limits": {} }))
        )
        .await
        .0,
        StatusCode::FORBIDDEN
    );

    let usage = h
        .ok(Method::GET, &format!("/v1/orgs/{org}/usage"), &token, None)
        .await;
    assert_eq!(usage["limits"]["disk_bytes"], 1024);
    assert_eq!(usage["locked"], true);
    assert_eq!(usage["apps"][0]["app"], "web");
    assert!(usage["totals"]["requests"].is_u64());
    assert!(usage["period_ends_at"].as_str().unwrap().ends_with('Z'));
    assert_eq!(
        h.ok(Method::GET, "/v1/apps/web/usage", &token, None).await["app"],
        "web"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn mcp_mirrors_the_api() {
    let h = harness("mcp").await;
    let (org, token) = h.provision("Acme").await;
    let rpc = |body: Value| {
        let token = token.clone();
        let h = &h;
        async move {
            h.call(Method::POST, "/v1/mcp", Some(&token), Some(body))
                .await
        }
    };

    assert_eq!(
        h.call(
            Method::POST,
            "/v1/mcp",
            None,
            Some(json!({ "jsonrpc": "2.0", "id": 1, "method": "ping" }))
        )
        .await
        .0,
        StatusCode::UNAUTHORIZED
    );
    let (_, init) = rpc(json!({ "jsonrpc": "2.0", "id": 1, "method": "initialize", "params": { "protocolVersion": "2025-03-26" } })).await;
    assert_eq!(init["result"]["protocolVersion"], "2025-03-26");
    assert_eq!(init["result"]["serverInfo"]["name"], "lacho");
    assert_eq!(
        rpc(json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }))
            .await
            .0,
        StatusCode::ACCEPTED
    );

    let (_, list) = rpc(json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/list" })).await;
    let tools = list["result"]["tools"].as_array().unwrap();
    let ops = h.ok(Method::GET, "/v1/ops", &token, None).await;
    let http_ops = ops["items"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|o| o.get("http_only").is_none())
        .count();
    assert_eq!(tools.len(), http_ops, "one tool per operation");
    let create = tools.iter().find(|t| t["name"] == "apps_create").unwrap();
    assert!(
        create["inputSchema"]["properties"]["org"].is_object(),
        "{create}"
    );
    assert_eq!(
        tools.iter().find(|t| t["name"] == "apps_delete").unwrap()["annotations"]
            ["destructiveHint"],
        true
    );

    let call = |name: &str, args: Value| json!({ "jsonrpc": "2.0", "id": 3, "method": "tools/call", "params": { "name": name, "arguments": args } });
    let (_, made) = rpc(call(
        "apps_create",
        json!({ "org": org, "id": "via-mcp", "name": "Via MCP" }),
    ))
    .await;
    assert_eq!(made["result"]["isError"], false, "{made}");
    assert_eq!(made["result"]["structuredContent"]["id"], "via-mcp");
    assert_eq!(
        h.ok(Method::GET, "/v1/apps/via-mcp", &token, None).await["name"],
        "Via MCP"
    );

    // The key belongs to one org: `org` may be left out.
    let (_, made) = rpc(call("apps_create", json!({ "id": "no-org", "name": "No org" }))).await;
    assert_eq!(made["result"]["isError"], false, "{made}");
    assert_eq!(made["result"]["structuredContent"]["org_id"], org.as_str(), "{made}");

    let (_, err) = rpc(call("apps_get", json!({ "app": "missing" }))).await;
    assert_eq!(err["result"]["isError"], true);
    assert_eq!(
        err["result"]["structuredContent"]["error"]["code"],
        "not_found"
    );
    let (_, err) = rpc(call("nope", json!({}))).await;
    assert_eq!(err["error"]["code"], -32602);
    let (_, deleted) = rpc(call("apps_delete", json!({ "app": "via-mcp" }))).await;
    assert_eq!(
        deleted["result"]["structuredContent"]["ok"], true,
        "{deleted}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn github_hook_needs_a_signature() {
    let h = harness("hook").await;
    let (status, _) = h
        .raw(
            Method::POST,
            "/hooks/github",
            None,
            Body::from("{}"),
            "application/json",
        )
        .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
}

/// A mail server that takes one message per connection and keeps it.
async fn smtp_catcher() -> (u16, tokio::sync::mpsc::UnboundedReceiver<String>) {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    tokio::spawn(async move {
        while let Ok((sock, _)) = listener.accept().await {
            let tx = tx.clone();
            tokio::spawn(async move {
                let (read, mut write) = sock.into_split();
                let mut lines = BufReader::new(read).lines();
                write.write_all(b"220 catcher\r\n").await.unwrap();
                let mut data: Option<String> = None;
                while let Ok(Some(line)) = lines.next_line().await {
                    if let Some(body) = data.as_mut() {
                        if line == "." {
                            tx.send(data.take().unwrap()).ok();
                            write.write_all(b"250 queued\r\n").await.unwrap();
                        } else {
                            body.push_str(&line);
                            body.push('\n');
                        }
                        continue;
                    }
                    let verb = line.split_whitespace().next().unwrap_or("").to_ascii_uppercase();
                    let reply: &[u8] = match verb.as_str() {
                        "DATA" => {
                            data = Some(String::new());
                            b"354 go on\r\n"
                        }
                        "QUIT" => {
                            write.write_all(b"221 bye\r\n").await.ok();
                            break;
                        }
                        _ => b"250 ok\r\n",
                    };
                    write.write_all(reply).await.unwrap();
                }
            });
        }
    });
    (port, rx)
}

/// With `[mail]`, the sign-in link goes to the mailbox and never back to
/// the caller: whoever holds it is signed in.
#[tokio::test(flavor = "multi_thread")]
async fn the_sign_in_link_is_mailed_not_returned() {
    let (port, mut mails) = smtp_catcher().await;
    let h = open_harness_with("mail", None, |c| {
        c.mail = Some(
            lacho_core::mail::Mailer::new(&lacho_core::mail::MailConfig {
                from: "Lacho <login@lacho.test>".into(),
                smtp: format!("smtp://127.0.0.1:{port}?tls=none"),
                username: String::new(),
                password: String::new(),
            })
            .unwrap(),
        );
    })
    .await;
    let (status, body) = h
        .call(
            Method::POST,
            "/v1/auth/magic-link",
            None,
            Some(json!({ "email": "ada@example.com", "name": "Ada", "signup": true, "origin": "http://localhost:8080" })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["sent"], true);
    assert!(body.get("url").is_none(), "the link is not handed back: {body}");
    let mail = tokio::time::timeout(std::time::Duration::from_secs(10), mails.recv()).await.unwrap().unwrap();
    // The bodies are quoted-printable: undo its soft breaks and `=3D`.
    let mail = mail.replace("=\n", "").replace("=3D", "=");
    assert!(mail.contains("To: ada@example.com"), "{mail}");
    assert!(mail.contains("Subject: Sign in to Lacho"), "{mail}");
    let token: String = mail
        .split("token=")
        .nth(1)
        .expect("the link is in the mail")
        .chars()
        .take_while(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
        .collect();
    let (status, session) = h
        .call(Method::POST, "/v1/auth/magic-link/verify", None, Some(json!({ "token": token })))
        .await;
    assert_eq!(status, StatusCode::OK, "{session}");
    assert_eq!(session["user"]["email"], "ada@example.com");
}

/// Without `[mail]`, a server others can reach keeps the link in its log.
#[tokio::test(flavor = "multi_thread")]
async fn a_public_server_without_mail_does_not_hand_out_the_link() {
    let h = open_harness_with("nomail", None, |c| c.public_base = "lacho.dev".into()).await;
    let (status, body) = h
        .call(
            Method::POST,
            "/v1/auth/magic-link",
            None,
            Some(json!({ "email": "ada@example.com", "name": "Ada", "signup": true })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["sent"], false);
    assert!(body.get("url").is_none(), "{body}");
}

#[tokio::test(flavor = "multi_thread")]
async fn setup_creates_one_user_then_closes() {
    let h = harness("setup").await;
    let (_, body) = h.call(Method::GET, "/v1/status", None, None).await;
    assert_eq!(body["setup_needed"], true);
    assert_eq!(body["sign_in"], "magic_link");

    let (status, body) = h
        .call(
            Method::POST,
            "/v1/auth/magic-link",
            None,
            Some(json!({
                "email": "ada@example.com",
                "name": "Ada",
                "signup": true,
                "origin": "http://localhost:8080"
            })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let token = body["url"]
        .as_str()
        .unwrap()
        .split("token=")
        .nth(1)
        .unwrap();
    let (status, session) = h
        .call(
            Method::POST,
            "/v1/auth/magic-link/verify",
            None,
            Some(json!({ "token": token })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{session}");
    assert_eq!(session["user"]["email"], "ada@example.com");

    let (_, body) = h.call(Method::GET, "/v1/status", None, None).await;
    assert_eq!(body["setup_needed"], false);

    let (status, closed) = h
        .call(
            Method::POST,
            "/v1/auth/magic-link",
            None,
            Some(json!({
                "email": "other@example.com",
                "signup": true,
                "origin": "http://localhost:8080"
            })),
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{closed}");

    let me = h
        .ok(
            Method::GET,
            "/v1/me",
            session["token"].as_str().unwrap(),
            None,
        )
        .await;
    assert_eq!(me["orgs"].as_array().map(|a| a.len()), Some(1));
}
