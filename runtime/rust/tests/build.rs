//! Source builds against a local npm registry.

use std::{
    collections::HashMap,
    io::Write as _,
    path::{Path, PathBuf},
    sync::Arc,
};

use base64::Engine as _;
use lacho_builder::SourceBuilder;
use lacho_core::builder::{BuildRequest, Builder};
use sha2::Digest;

fn tmp(name: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("lacho-build-{name}-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&d).unwrap();
    d
}

fn tarball(files: &[(&str, &str)]) -> Vec<u8> {
    let mut tar = tar::Builder::new(Vec::new());
    for (path, body) in files {
        let mut h = tar::Header::new_gnu();
        h.set_size(body.len() as u64);
        h.set_mode(0o644);
        h.set_cksum();
        tar.append_data(&mut h, format!("package/{path}"), body.as_bytes())
            .unwrap();
    }
    let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
    gz.write_all(&tar.into_inner().unwrap()).unwrap();
    gz.finish().unwrap()
}

fn sri(bytes: &[u8]) -> String {
    format!(
        "sha512-{}",
        base64::engine::general_purpose::STANDARD.encode(sha2::Sha512::digest(bytes))
    )
}

async fn registry(tarballs: HashMap<String, Vec<u8>>) -> String {
    let tarballs = Arc::new(tarballs);
    let app = axum::Router::new().route(
        "/:file",
        axum::routing::get(
            move |axum::extract::Path(file): axum::extract::Path<String>| {
                let t = tarballs.clone();
                async move {
                    match t.get(&file) {
                        Some(b) => (axum::http::StatusCode::OK, b.clone()),
                        None => (axum::http::StatusCode::NOT_FOUND, Vec::new()),
                    }
                }
            },
        ),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    format!("http://{addr}")
}

fn write(root: &Path, files: &[(&str, &str)]) {
    for (p, body) in files {
        let path = root.join(p);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, body).unwrap();
    }
}

async fn build(
    b: &SourceBuilder,
    root: &Path,
    env: &HashMap<String, String>,
) -> anyhow::Result<(String, PathBuf)> {
    let stage = root.with_extension("stage");
    let _ = std::fs::remove_dir_all(&stage);
    std::fs::create_dir_all(&stage).unwrap();
    let out = b
        .build(BuildRequest {
            org_id: "o",
            app_id: "web",
            deploy_id: "d",
            project_root: root,
            stage: &stage,
            env,
        })
        .await?;
    assert!(out.options.spa);
    Ok((out.log, stage.join("static")))
}

fn read_assets(dir: &Path, ext: &str) -> String {
    let mut all = String::new();
    for e in std::fs::read_dir(dir.join("assets")).unwrap() {
        let p = e.unwrap().path();
        if p.extension().is_some_and(|e| e == ext) {
            all.push_str(&std::fs::read_to_string(p).unwrap());
        }
    }
    all
}

#[tokio::test]
async fn bundles_a_frontend_project_from_its_lockfile() {
    let react = tarball(&[
        ("package.json", r#"{"name":"react","version":"1.0.0","exports":{".":"./index.js","./jsx-runtime":"./jsx-runtime.js"}}"#),
        ("index.js", "export const version = 'fake';"),
        ("jsx-runtime.js", "export function jsx(t, p) { return { t, p }; } export const jsxs = jsx; export const Fragment = 'f';"),
    ]);
    let greet = tarball(&[
        (
            "package.json",
            r#"{"name":"greet","version":"2.0.0","module":"index.mjs","main":"index.cjs"}"#,
        ),
        ("index.mjs", "export const greet = (n) => 'hello ' + n;"),
        ("index.cjs", "throw new Error('cjs entry used');"),
    ]);
    let look = tarball(&[
        ("package.json", r#"{"name":"look","version":"1.0.0"}"#),
        ("style.css", ".look-card { border-radius: 4px }"),
    ]);
    let mut served = HashMap::new();
    served.insert("react.tgz".to_string(), react.clone());
    served.insert("greet.tgz".to_string(), greet.clone());
    served.insert("look.tgz".to_string(), look.clone());
    served.insert("bad.tgz".to_string(), greet.clone());
    let reg = registry(served).await;

    let lock = serde_json::json!({
        "name": "site", "lockfileVersion": 3, "requires": true,
        "packages": {
            "": { "name": "site", "dependencies": { "react": "1", "greet": "2", "look": "1" } },
            "node_modules/react": { "version": "1.0.0", "resolved": format!("{reg}/react.tgz"), "integrity": sri(&react) },
            "node_modules/greet": { "version": "2.0.0", "resolved": format!("{reg}/greet.tgz"), "integrity": sri(&greet) },
            "node_modules/look": { "version": "1.0.0", "resolved": format!("{reg}/look.tgz"), "integrity": sri(&look), "dev": true },
            "node_modules/@esbuild/darwin-arm64": { "version": "0.1.0", "resolved": format!("{reg}/missing.tgz"), "integrity": sri(b"x"), "optional": true, "os": ["darwin"], "cpu": ["arm64"] }
        }
    });

    let root = tmp("web");
    write(
        &root,
        &[
            (
                "package.json",
                r#"{"name":"site","dependencies":{"react":"1","greet":"2","look":"1"}}"#,
            ),
            ("package-lock.json", &lock.to_string()),
            (
                "index.html",
                r#"<!doctype html><html><head><title>%VITE_TITLE%</title><link rel="icon" href="/favicon.svg"></head><body><div id="root"></div><script type="module" src="/src/main.tsx"></script></body></html>"#,
            ),
            ("public/favicon.svg", "<svg/>"),
            ("src/logo.svg", "<svg id=logo/>"),
            (
                "src/app.css",
                ".app { color: rebeccapurple; background: url(./logo.svg) }",
            ),
            ("src/card.module.css", ".card { padding: 1rem }"),
            ("src/lazy.ts", "export const lazy = () => 'lazy-loaded';"),
            ("src/tsconfig-alias/x.ts", ""),
            (
                "src/main.tsx",
                r#"import { greet } from 'greet';
import 'look/style.css';
import './app.css';
import logo from './logo.svg';
import styles from './card.module.css';
const App = () => <main className={styles.card}><img src={logo} />{greet(import.meta.env.VITE_TITLE)}</main>;
console.log(App(), import.meta.env.MODE, import.meta.env.SECRET, process.env.NODE_ENV);
import('./lazy').then((m) => console.log(m.lazy()));
"#,
            ),
        ],
    );
    let env: HashMap<String, String> = [("VITE_TITLE", "Shop"), ("SECRET", "hunter2")]
        .into_iter()
        .map(|(k, v)| (k.into(), v.into()))
        .collect();
    let cache = tmp("cache");
    let b = SourceBuilder::new(cache.clone());

    let (log, out) = build(&b, &root, &env).await.unwrap();
    assert!(
        log.contains("npm: 3 package(s), 3 fetched, 1 native skipped"),
        "{log}"
    );
    let html = std::fs::read_to_string(out.join("index.html")).unwrap();
    assert!(html.contains("<title>Shop</title>"), "{html}");
    assert!(
        html.contains(r#"<script type="module" crossorigin src="/assets/index-"#),
        "{html}"
    );
    assert!(
        html.contains(r#"<link rel="stylesheet" crossorigin href="/assets/index-"#),
        "{html}"
    );
    assert!(!html.contains("/src/main.tsx"), "{html}");
    assert!(out.join("favicon.svg").is_file());

    let js = read_assets(&out, "js");
    assert!(js.contains("hello "), "{js}");
    assert!(js.contains("Shop"));
    assert!(js.contains("production"));
    assert!(!js.contains("hunter2"), "non-public env leaked");
    assert!(
        !js.contains("cjs entry used"),
        "browser build should pick the module entry"
    );
    assert!(js.contains("lazy-loaded"));
    let chunks = std::fs::read_dir(out.join("assets")).unwrap().filter(|e| {
        e.as_ref()
            .unwrap()
            .path()
            .extension()
            .is_some_and(|x| x == "js")
    });
    assert!(chunks.count() >= 2, "dynamic import should split a chunk");
    let logo = format!(
        "/assets/logo-{}.svg",
        &hex::encode(sha2::Sha256::digest(b"<svg id=logo/>"))[..12]
    );
    assert!(js.contains(&logo), "{js}");
    assert!(out.join(logo.trim_start_matches('/')).is_file());

    let css = read_assets(&out, "css");
    let look_at = css.find(".look-card").expect("package css");
    let app_at = css.find(".app{").expect("app css");
    assert!(look_at < app_at, "import order kept: {css}");
    assert!(css.contains(&logo), "{css}");
    assert!(css.contains("padding:1rem"));
    assert!(
        !css.contains(".card{"),
        "module class must be scoped: {css}"
    );

    let root2 = tmp("web2");
    for f in ["package.json", "package-lock.json", "index.html"] {
        std::fs::copy(root.join(f), root2.join(f)).unwrap();
    }
    lacho_core::builder::copy_dir(&root.join("src"), &root2.join("src"))
        .await
        .unwrap();
    let t = std::time::Instant::now();
    let (log, _) = build(&b, &root2, &env).await.unwrap();
    assert!(log.contains("0 fetched, tree reused"), "{log}");
    eprintln!("warm rebuild: {:?}\n{log}", t.elapsed());

    let root3 = tmp("web3");
    let bad = lock
        .to_string()
        .replace(&format!("{reg}/look.tgz"), &format!("{reg}/bad.tgz"));
    write(
        &root3,
        &[
            ("package.json", "{}"),
            ("package-lock.json", &bad),
            ("index.html", "<html></html>"),
        ],
    );
    let err = build(&SourceBuilder::new(tmp("cache2")), &root3, &env)
        .await
        .unwrap_err();
    assert!(format!("{err:#}").contains("integrity mismatch"), "{err:#}");

    for d in [root, root2, root3, cache] {
        let _ = std::fs::remove_dir_all(&d);
    }
}

/// Real registry; prints cold and warm timings for `test/fixtures/web-react`.
#[tokio::test]
#[ignore = "fetches from registry.npmjs.org"]
async fn real_react_app() {
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../test/fixtures/web-react");
    let cache = tmp("real-cache");
    let b = SourceBuilder::new(cache.clone());
    let env: HashMap<String, String> = [("VITE_APP_NAME".to_string(), "Lacho".to_string())].into();
    for label in ["cold", "warm", "edited", "pnpm cold", "pnpm warm"] {
        let root = tmp("real");
        lacho_core::builder::copy_dir(&fixture, &root)
            .await
            .unwrap();
        if label == "edited" {
            let p = root.join("src/settings.tsx");
            let src = std::fs::read_to_string(&p)
                .unwrap()
                .replace("Saved", "Stored");
            std::fs::write(p, src).unwrap();
        }
        if label.starts_with("pnpm") {
            std::fs::remove_file(root.join("package-lock.json")).unwrap();
            std::fs::copy(
                fixture.join("../web-pnpm/pnpm-lock.yaml"),
                root.join("pnpm-lock.yaml"),
            )
            .unwrap();
        }
        let t = std::time::Instant::now();
        let (log, out) = build(&b, &root, &env).await.unwrap();
        let bytes: u64 = std::fs::read_dir(out.join("assets"))
            .unwrap()
            .map(|e| e.unwrap().metadata().unwrap().len())
            .sum();
        eprintln!(
            "{label}: {:?}, {} KiB assets\n{log}",
            t.elapsed(),
            bytes / 1024
        );
        let html = std::fs::read_to_string(out.join("index.html")).unwrap();
        assert!(html.contains("<title>Lacho</title>"));
        let js = read_assets(&out, "js");
        assert!(
            js.contains("createRoot") || js.contains("render"),
            "react-dom bundled"
        );
        if label == "edited" {
            assert!(js.contains("Stored"));
        }
        let _ = std::fs::remove_dir_all(root);
    }
    let _ = std::fs::remove_dir_all(cache);
}

#[tokio::test]
async fn rust_guests_need_opt_in_and_build_to_wasm() {
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../test/fixtures/axum-app");
    let stage = tmp("rust-stage");
    let env = HashMap::from([("SECRET".to_string(), "x".to_string())]);
    let req = || BuildRequest {
        org_id: "o",
        app_id: "axum",
        deploy_id: "d",
        project_root: &fixture,
        stage: &stage,
        env: &env,
    };

    let err = SourceBuilder::new(tmp("rust-off"))
        .build(req())
        .await
        .unwrap_err();
    assert!(
        err.to_string().contains("does not build Rust guests"),
        "{err}"
    );

    let cache = Path::new(env!("CARGO_TARGET_TMPDIR")).join("builder-rust");
    let b = SourceBuilder::new(cache).with_rust(lacho_builder::RustConfig::default());
    let out = b.build(req()).await.unwrap();
    assert!(!out.options.spa);
    let wasm = std::fs::read(stage.join("guest.wasm")).unwrap();
    assert_eq!(&wasm[..4], b"\0asm");

    let t = std::time::Instant::now();
    let out = b.build(req()).await.unwrap();
    eprintln!("rust no-op rebuild: {:?}\n{}", t.elapsed(), out.log);
    let _ = std::fs::remove_dir_all(stage);
}

#[tokio::test]
async fn a_normal_axum_bin_binds_and_serves() {
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../test/fixtures/axum-bin");
    let stage = tmp("axum-bin-stage");
    let env = HashMap::new();
    let cache = Path::new(env!("CARGO_TARGET_TMPDIR")).join("builder-axum-bin");
    let b = SourceBuilder::new(cache).with_rust(lacho_builder::RustConfig::default());
    b.build(BuildRequest {
        org_id: "o",
        app_id: "axum-bin",
        deploy_id: "d",
        project_root: &fixture,
        stage: &stage,
        env: &env,
    })
    .await
    .unwrap();
    let wasm = std::fs::read(stage.join("guest.wasm")).unwrap();
    assert_eq!(&wasm[..4], b"\0asm");

    let root = tmp("axum-bin-run");
    let rt = lacho_runtime::Runtime::new(lacho_runtime::RuntimeConfig {
        data_root: root.join("data"),
        max_instances: 2,
        warm_max: 2,
        host_memory_bytes: None,
        defaults: lacho_runtime::EffectiveLimits::builtin_defaults(),
        egress: lacho_runtime::EgressConfig::default(),
        addon_wasm: HashMap::new(),
        module_cache: None,
    })
    .unwrap();
    rt.bind_app("axum-bin", "org").unwrap();
    rt.deploy(
        "axum-bin",
        "d1",
        &stage,
        &lacho_runtime::DeployOptions::default(),
    )
    .unwrap();
    let reply = rt
        .serve(
            "axum-bin",
            lacho_runtime::Request {
                method: "GET".into(),
                path: "/".into(),
                query: String::new(),
                headers: vec![],
                body: vec![],
            },
        )
        .unwrap();
    assert_eq!(reply.status, 200);
    assert_eq!(reply.body, b"hello");
    rt.register_origin(
        ["api.test"],
        Arc::new(|req| {
            assert_eq!(req.method, "GET");
            assert_eq!(req.url, "http://api.test/ping");
            Ok((
                200,
                r#"{"content-type":"text/plain"}"#.into(),
                b"pong".to_vec(),
            ))
        }),
    );
    let fetched = rt
        .serve(
            "axum-bin",
            lacho_runtime::Request {
                method: "GET".into(),
                path: "/out".into(),
                query: String::new(),
                headers: vec![],
                body: vec![],
            },
        )
        .unwrap();
    assert_eq!(fetched.status, 200, "{}", String::from_utf8_lossy(&fetched.body));
    assert!(
        fetched.body.windows(4).any(|w| w == b"pong"),
        "{}",
        String::from_utf8_lossy(&fetched.body)
    );
    rt.shutdown();
    let _ = std::fs::remove_dir_all(&stage);
    let _ = std::fs::remove_dir_all(root);
}

#[tokio::test]
async fn dashboard_calls_v1_over_a_normal_socket() {
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../dashboard");
    let stage = tmp("dashboard-stage");
    let env = HashMap::new();
    let cache = Path::new(env!("CARGO_TARGET_TMPDIR")).join("builder-dashboard");
    let b = SourceBuilder::new(cache).with_rust(lacho_builder::RustConfig::default());
    b.build(BuildRequest {
        org_id: "o",
        app_id: "dashboard",
        deploy_id: "d",
        project_root: &fixture,
        stage: &stage,
        env: &env,
    })
    .await
    .unwrap();
    let wasm = std::fs::read(stage.join("guest.wasm")).unwrap();
    assert_eq!(&wasm[..4], b"\0asm");

    let root = tmp("dashboard-run");
    let rt = lacho_runtime::Runtime::new(lacho_runtime::RuntimeConfig {
        data_root: root.join("data"),
        max_instances: 2,
        warm_max: 2,
        host_memory_bytes: None,
        defaults: lacho_runtime::EffectiveLimits::builtin_defaults(),
        egress: lacho_runtime::EgressConfig::default(),
        addon_wasm: HashMap::new(),
        module_cache: None,
    })
    .unwrap();
    rt.register_origin(
        ["localhost"],
        Arc::new(|req| {
            assert_eq!(req.url, "http://localhost/v1/status");
            assert_eq!(req.method, "GET");
            Ok((200, "{}".into(), br#"{"setup_needed":true}"#.to_vec()))
        }),
    );
    rt.bind_app("dashboard", "org").unwrap();
    rt.deploy(
        "dashboard",
        "d1",
        &stage,
        &lacho_runtime::DeployOptions::default(),
    )
    .unwrap();
    let reply = rt
        .serve(
            "dashboard",
            lacho_runtime::Request {
                method: "GET".into(),
                path: "/api/v1/status".into(),
                query: String::new(),
                headers: vec![
                    ("host".into(), "localhost".into()),
                    ("x-forwarded-proto".into(), "http".into()),
                ],
                body: vec![],
            },
        )
        .unwrap();
    assert_eq!(reply.status, 200, "{}", String::from_utf8_lossy(&reply.body));
    let body: serde_json::Value = serde_json::from_slice(&reply.body).unwrap();
    assert_eq!(body["setup_needed"], true);
    rt.shutdown();
    let _ = std::fs::remove_dir_all(&stage);
    let _ = std::fs::remove_dir_all(root);
}

#[tokio::test]
async fn missing_lockfile_and_plain_sites() {
    let root = tmp("nolock");
    write(
        &root,
        &[
            ("package.json", r#"{"dependencies":{"react":"1"}}"#),
            ("index.html", "<html></html>"),
        ],
    );
    let b = SourceBuilder::new(tmp("cache3"));
    let err = build(&b, &root, &HashMap::new()).await.unwrap_err();
    assert!(err.to_string().contains("no package-lock.json"), "{err}");

    let site = tmp("site");
    write(
        &site,
        &[
            ("index.html", "<h1>hi</h1>"),
            ("css/s.css", "h1{}"),
            (".env", "X=1"),
            ("lacho.json", "{}"),
        ],
    );
    let stage = site.with_extension("stage");
    std::fs::create_dir_all(&stage).unwrap();
    let env = HashMap::new();
    let out = b
        .build(BuildRequest {
            org_id: "o",
            app_id: "s",
            deploy_id: "d",
            project_root: &site,
            stage: &stage,
            env: &env,
        })
        .await
        .unwrap();
    assert!(!out.options.spa);
    assert!(stage.join("static/index.html").is_file());
    assert!(stage.join("static/css/s.css").is_file());
    assert!(!stage.join("static/.env").exists());
    assert!(!stage.join("static/lacho.json").exists());
}

#[tokio::test]
async fn a_node_server_is_rejected() {
    let root = tmp("node-server");
    write(
        &root,
        &[
            (
                "package.json",
                r#"{"name":"api","dependencies":{"express":"4"}}"#,
            ),
            ("index.js", "require('express')()"),
            ("public/index.html", "<h1>not the app</h1>"),
        ],
    );
    let stage = root.with_extension("stage");
    std::fs::create_dir_all(&stage).unwrap();
    let env = HashMap::new();
    let err = SourceBuilder::new(tmp("cache-node"))
        .build(BuildRequest {
            org_id: "o",
            app_id: "api",
            deploy_id: "d",
            project_root: &root,
            stage: &stage,
            env: &env,
        })
        .await
        .unwrap_err();
    assert!(err.to_string().contains("does not run Node"), "{err}");
}
