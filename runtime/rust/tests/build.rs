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
            server: None,
            ui: None,
            on_log: None,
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
            // A native package for a platform no build host runs, so it is
            // skipped (a host-matching one would be installed).
            "node_modules/@esbuild/aix-ppc64": { "version": "0.1.0", "resolved": format!("{reg}/missing.tgz"), "integrity": sri(b"x"), "optional": true, "os": ["aix"], "cpu": ["ppc64"] }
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
        server: None,

        ui: None,
        on_log: None,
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
        server: None,

        ui: None,
        on_log: None,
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
    let started = std::time::Instant::now();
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
    assert!(
        started.elapsed() < std::time::Duration::from_millis(500),
        "first request after deploy took {:?}; must restore, not _start",
        started.elapsed()
    );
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
    assert_eq!(
        fetched.status,
        200,
        "{}",
        String::from_utf8_lossy(&fetched.body)
    );
    assert!(
        fetched.body.windows(4).any(|w| w == b"pong"),
        "{}",
        String::from_utf8_lossy(&fetched.body)
    );
    rt.shutdown();
    let _ = std::fs::remove_dir_all(&stage);
    let _ = std::fs::remove_dir_all(root);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_slow_rust_fetch_does_not_block_the_next_request() {
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../test/fixtures/axum-bin");
    let stage = tmp("axum-slow-stage");
    let env = HashMap::new();
    let cache = Path::new(env!("CARGO_TARGET_TMPDIR")).join("builder-axum-bin");
    let b = SourceBuilder::new(cache).with_rust(lacho_builder::RustConfig::default());
    b.build(BuildRequest {
        org_id: "o",
        app_id: "axum-slow",
        deploy_id: "d",
        project_root: &fixture,
        stage: &stage,
        env: &env,
        server: None,
        ui: None,
        on_log: None,
    })
    .await
    .unwrap();
    let root = tmp("axum-slow-run");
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
    rt.bind_app("axum-slow", "org").unwrap();
    rt.deploy(
        "axum-slow",
        "d1",
        &stage,
        &lacho_runtime::DeployOptions::default(),
    )
    .unwrap();
    rt.register_origin(
        ["slow.test"],
        Arc::new(|_| {
            std::thread::sleep(std::time::Duration::from_millis(400));
            Ok((
                200,
                r#"{"content-type":"text/plain"}"#.into(),
                b"slow".to_vec(),
            ))
        }),
    );
    let hit = |rt: &lacho_runtime::Runtime, path: &str| {
        rt.serve(
            "axum-slow",
            lacho_runtime::Request {
                method: "GET".into(),
                path: path.into(),
                query: String::new(),
                headers: vec![("host".into(), "axum-slow.test".into())],
                body: vec![],
            },
        )
        .unwrap_or_else(|e| panic!("{path}: {e}"))
    };
    let warm = hit(&rt, "/fast");
    assert_eq!(warm.body, b"ok");
    let slow_rt = rt.clone();
    let slow = std::thread::spawn(move || hit(&slow_rt, "/slow"));
    std::thread::sleep(std::time::Duration::from_millis(50));
    let started = std::time::Instant::now();
    let fast = hit(&rt, "/fast");
    let waited = started.elapsed();
    assert_eq!(fast.body, b"ok", "{}", String::from_utf8_lossy(&fast.body));
    assert!(
        waited < std::time::Duration::from_millis(200),
        "fast request waited {waited:?} behind the slow fetch"
    );
    let slow = slow.join().unwrap();
    assert!(
        slow.body.windows(4).any(|w| w == b"slow"),
        "{}",
        String::from_utf8_lossy(&slow.body)
    );
    rt.shutdown();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_slow_rust_file_does_not_block_the_next_request() {
    rust_overlap("axum-file", "/file", b"slow-file", true).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_rust_file_walk_does_not_park_per_stat() {
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../test/fixtures/axum-bin");
    let stage = tmp("axum-walk-stage");
    let env = HashMap::new();
    let cache = Path::new(env!("CARGO_TARGET_TMPDIR")).join("builder-axum-bin");
    let b = SourceBuilder::new(cache).with_rust(lacho_builder::RustConfig::default());
    b.build(BuildRequest {
        org_id: "o",
        app_id: "axum-walk",
        deploy_id: "d",
        project_root: &fixture,
        stage: &stage,
        env: &env,
        server: None,
        ui: None,
        on_log: None,
    })
    .await
    .unwrap();
    let root = tmp("axum-walk-run");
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
    rt.bind_app("axum-walk", "org").unwrap();
    rt.deploy(
        "axum-walk",
        "d1",
        &stage,
        &lacho_runtime::DeployOptions::default(),
    )
    .unwrap();
    let assets = root.join("data/org/axum-walk/files/assets");
    std::fs::create_dir_all(&assets).unwrap();
    let mut want = 0usize;
    for i in 0..60 {
        let body = format!("asset-{i}");
        want += body.len();
        std::fs::write(assets.join(format!("f{i}.txt")), body).unwrap();
    }
    let hit = || {
        rt.serve(
            "axum-walk",
            lacho_runtime::Request {
                method: "GET".into(),
                path: "/walk".into(),
                query: String::new(),
                headers: vec![("host".into(), "axum-walk.test".into())],
                body: vec![],
            },
        )
        .unwrap()
    };
    let first = hit();
    assert_eq!(first.status, 200, "{}", String::from_utf8_lossy(&first.body));
    assert_eq!(first.body, want.to_string().as_bytes());
    let started = std::time::Instant::now();
    let second = hit();
    let elapsed = started.elapsed();
    rt.shutdown();
    assert_eq!(second.body, first.body);
    assert!(
        elapsed < std::time::Duration::from_millis(20),
        "warm file walk took {elapsed:?}; in-process reads must not park per file"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_slow_rust_sqlite_does_not_block_the_next_request() {
    rust_overlap("axum-db", "/db", b"step ", false).await;
}

async fn rust_overlap(app_id: &str, path: &str, want: &[u8], write_file: bool) {
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../test/fixtures/axum-bin");
    let stage = tmp(&format!("{app_id}-stage"));
    let env = HashMap::new();
    let cache = Path::new(env!("CARGO_TARGET_TMPDIR")).join("builder-axum-bin");
    let b = SourceBuilder::new(cache).with_rust(lacho_builder::RustConfig::default());
    b.build(BuildRequest {
        org_id: "o",
        app_id,
        deploy_id: "d",
        project_root: &fixture,
        stage: &stage,
        env: &env,
        server: None,
        ui: None,
        on_log: None,
    })
    .await
    .unwrap();
    let root = tmp(&format!("{app_id}-run"));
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
    rt.bind_app(app_id, "org").unwrap();
    rt.deploy(
        app_id,
        "d1",
        &stage,
        &lacho_runtime::DeployOptions::default(),
    )
    .unwrap();
    let app = app_id.to_string();
    let hit = |rt: &lacho_runtime::Runtime, app_id: &str, path: &str| {
        rt.serve(
            app_id,
            lacho_runtime::Request {
                method: "GET".into(),
                path: path.into(),
                query: String::new(),
                headers: vec![("host".into(), format!("{app_id}.test"))],
                body: vec![],
            },
        )
        .unwrap_or_else(|e| panic!("{path}: {e}"))
    };
    let warm = hit(&rt, &app, "/fast");
    assert_eq!(warm.body, b"ok", "{}", String::from_utf8_lossy(&warm.body));
    if write_file {
        let files = root.join(format!("data/org/{app_id}/files"));
        std::fs::create_dir_all(&files).unwrap();
        std::fs::write(files.join("slow.txt"), b"slow-file").unwrap();
    }
    rt.set_background_io_delay(app_id, std::time::Duration::from_millis(400));
    let slow_rt = rt.clone();
    let slow_app = app.clone();
    let slow_path = path.to_string();
    let started = std::time::Instant::now();
    let slow = std::thread::spawn(move || hit(&slow_rt, &slow_app, &slow_path));
    std::thread::sleep(std::time::Duration::from_millis(50));
    let fast_at = std::time::Instant::now();
    let fast = hit(&rt, &app, "/fast");
    let waited = fast_at.elapsed();
    assert_eq!(fast.body, b"ok", "{}", String::from_utf8_lossy(&fast.body));
    assert!(
        waited < std::time::Duration::from_millis(200),
        "fast request waited {waited:?} behind {path}"
    );
    let slow = slow.join().unwrap();
    assert!(
        started.elapsed() >= std::time::Duration::from_millis(300),
        "slow call returned in {:?} body {}",
        started.elapsed(),
        String::from_utf8_lossy(&slow.body)
    );
    assert!(
        slow.body.windows(want.len()).any(|w| w == want),
        "{}",
        String::from_utf8_lossy(&slow.body)
    );
    rt.shutdown();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_slow_rust_metadata_sleep_and_a_second_message_do_not_block() {
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../test/fixtures/axum-bin");
    let stage = tmp("axum-meta-stage");
    let env = HashMap::new();
    let cache = Path::new(env!("CARGO_TARGET_TMPDIR")).join("builder-axum-bin");
    let b = SourceBuilder::new(cache).with_rust(lacho_builder::RustConfig::default());
    b.build(BuildRequest {
        org_id: "o",
        app_id: "axum-meta",
        deploy_id: "d",
        project_root: &fixture,
        stage: &stage,
        env: &env,
        server: None,
        ui: None,
        on_log: None,
    })
    .await
    .unwrap();
    let root = tmp("axum-meta-run");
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
    rt.bind_app("axum-meta", "org").unwrap();
    rt.deploy(
        "axum-meta",
        "d1",
        &stage,
        &lacho_runtime::DeployOptions::default(),
    )
    .unwrap();
    rt.register_origin(
        ["one.test", "two.test"],
        Arc::new(|req| Ok((200, "{}".into(), req.url.clone().into_bytes()))),
    );
    let files = root.join("data/org/axum-meta/files");
    std::fs::create_dir_all(&files).unwrap();
    std::fs::write(files.join("slow.txt"), b"slow-file").unwrap();
    let hit = |path: &str| {
        rt.serve(
            "axum-meta",
            lacho_runtime::Request {
                method: "GET".into(),
                path: path.into(),
                query: String::new(),
                headers: vec![("host".into(), "axum-meta.test".into())],
                body: vec![],
            },
        )
        .unwrap_or_else(|e| panic!("{path}: {e}"))
    };
    assert_eq!(hit("/fast").body, b"ok");
    rt.set_background_io_delay("axum-meta", std::time::Duration::from_millis(400));
    for (path, want) in [
        ("/stat", &b"file"[..]),
        ("/at", b"file"),
        ("/dir", b"listed"),
        ("/ren", b"renamed"),
        ("/del", b"removed"),
        ("/sleep", b"slept"),
    ] {
        let started = std::time::Instant::now();
        let slow_rt = rt.clone();
        let slow_path = path.to_string();
        let slow = std::thread::spawn(move || {
            slow_rt
                .serve(
                    "axum-meta",
                    lacho_runtime::Request {
                        method: "GET".into(),
                        path: slow_path,
                        query: String::new(),
                        headers: vec![("host".into(), "axum-meta.test".into())],
                        body: vec![],
                    },
                )
                .unwrap()
        });
        std::thread::sleep(std::time::Duration::from_millis(50));
        let fast_at = std::time::Instant::now();
        let fast = hit("/fast");
        assert_eq!(fast.body, b"ok", "{path}");
        assert!(
            fast_at.elapsed() < std::time::Duration::from_millis(200),
            "{path} blocked the next request for {:?}",
            fast_at.elapsed()
        );
        let slow = slow.join().unwrap();
        assert!(
            started.elapsed() >= std::time::Duration::from_millis(300),
            "{path} returned in {:?} body {}",
            started.elapsed(),
            String::from_utf8_lossy(&slow.body)
        );
        assert_eq!(slow.body, want, "{path}: {}", String::from_utf8_lossy(&slow.body));
    }
    let twice = hit("/twice");
    let body = String::from_utf8_lossy(&twice.body);
    let (first, second) = body.split_once("\n--\n").unwrap_or(("", &body));
    assert!(
        twice.status == 200 && first.contains("one.test") && second.contains("two.test"),
        "status {} body {body}",
        twice.status
    );
    rt.shutdown();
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
        server: None,

        ui: None,
        on_log: None,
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
            if req.url.ends_with("/v1/status") {
                assert_eq!(req.method, "GET");
                return Ok((200, "{}".into(), br#"{"setup_needed":true}"#.to_vec()));
            }
            assert!(
                req.url.contains("/v1/auth/magic-link"),
                "{}",
                req.url
            );
            assert_eq!(req.method, "POST");
            Ok((
                200,
                r#"{"content-type":"application/json"}"#.into(),
                br#"{"email":"a@b.c","url":"http://localhost:8080/login/verify?token=t","expires_in_minutes":15}"#.to_vec(),
            ))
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
    assert_eq!(
        reply.status,
        200,
        "{}",
        String::from_utf8_lossy(&reply.body)
    );
    let body: serde_json::Value = serde_json::from_slice(&reply.body).unwrap();
    assert_eq!(body["setup_needed"], true);
    let reply = rt
        .serve(
            "dashboard",
            lacho_runtime::Request {
                method: "POST".into(),
                path: "/api/auth/magic-link".into(),
                query: String::new(),
                headers: vec![
                    ("host".into(), "localhost:8080".into()),
                    ("x-forwarded-proto".into(), "http".into()),
                    ("content-type".into(), "application/json".into()),
                ],
                body: br#"{"email":"a@b.c","signup":false}"#.to_vec(),
            },
        )
        .unwrap();
    assert_eq!(
        reply.status,
        200,
        "{}",
        String::from_utf8_lossy(&reply.body)
    );
    let body: serde_json::Value = serde_json::from_slice(&reply.body).unwrap();
    assert_eq!(body["email"], "a@b.c");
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
            server: None,
            ui: None,
            on_log: None,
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
            server: None,
            ui: None,
            on_log: None,
        })
        .await
        .unwrap_err();
    assert!(err.to_string().contains("does not run Node"), "{err}");
}

/// A language registered beside Rust claims its own tree, compiles the
/// guest, and still gets the shared static copy.
#[tokio::test]
async fn a_registered_language_compiles_its_server() {
    let root = tmp("go-app");
    write(
        &root,
        &[
            ("go.mod", "module example.com/app\n"),
            ("index.html", "<h1>hi</h1>"),
            ("css/s.css", "h1{}"),
            ("cmd/go.mod", "module example.com/cmd\n"),
            ("lacho.json", r#"{"server":"cmd"}"#),
        ],
    );
    let stage = root.with_extension("stage");
    std::fs::create_dir_all(&stage).unwrap();
    let env = HashMap::new();
    let b = SourceBuilder::new(tmp("cache-go")).language(Arc::new(GoLanguage));
    let out = b
        .build(BuildRequest {
            org_id: "o",
            app_id: "go-app",
            deploy_id: "d",
            project_root: &root,
            stage: &stage,
            env: &env,
            server: None,
            ui: None,
            on_log: None,
        })
        .await
        .unwrap();
    assert!(out.log.contains("go: cmd"), "{out:?}");
    assert_eq!(std::fs::read(stage.join("guest.wasm")).unwrap(), b"guest");
    assert!(!stage.join("static/index.html").exists());

    let site = tmp("go-site");
    write(
        &site,
        &[
            ("go.mod", "module example.com/site\n"),
            ("index.html", "<h1>hi</h1>"),
            ("note.txt", "n"),
        ],
    );
    let site_stage = site.with_extension("stage");
    std::fs::create_dir_all(&site_stage).unwrap();
    let out = b
        .build(BuildRequest {
            org_id: "o",
            app_id: "go-site",
            deploy_id: "d",
            project_root: &site,
            stage: &site_stage,
            env: &env,
            server: None,
            ui: None,
            on_log: None,
        })
        .await
        .unwrap();
    assert!(out.log.contains("go:"), "{out:?}");
    assert!(out.log.contains("static: ./"), "{out:?}");
    assert!(site_stage.join("static/index.html").is_file());
    assert!(site_stage.join("static/note.txt").is_file());
    assert_eq!(
        std::fs::read(site_stage.join("guest.wasm")).unwrap(),
        b"guest"
    );
    assert!(!out.options.spa);

    let rust_only = tmp("still-rust");
    write(&rust_only, &[("Cargo.toml", "[package]\nname = \"x\"\n")]);
    let rust_stage = rust_only.with_extension("stage");
    std::fs::create_dir_all(&rust_stage).unwrap();
    let err = b
        .build(BuildRequest {
            org_id: "o",
            app_id: "still-rust",
            deploy_id: "d",
            project_root: &rust_only,
            stage: &rust_stage,
            env: &env,
            server: None,
            ui: None,
            on_log: None,
        })
        .await
        .unwrap_err();
    assert!(
        err.to_string().contains("does not build Rust guests"),
        "{err}"
    );
}

struct GoLanguage;

#[async_trait::async_trait]
impl lacho_core::builder::Language for GoLanguage {
    fn id(&self) -> &'static str {
        "go"
    }

    fn claims(&self, dir: &Path) -> bool {
        dir.join("go.mod").is_file()
    }

    async fn compile(&self, req: lacho_core::builder::CompileRequest<'_>) -> anyhow::Result<()> {
        let name = req.dir.file_name().and_then(|n| n.to_str()).unwrap_or(".");
        req.log.push_str(&format!("go: {name}\n"));
        tokio::fs::write(req.stage.join("guest.wasm"), b"guest").await?;
        Ok(())
    }
}

#[tokio::test]
async fn a_frontend_folder_next_to_the_crate_is_the_ui() {
    let root = tmp("beside");
    write(
        &root,
        &[
            (
                "src/main.rs",
                r#"fn main() { let _ = ServeDir::new("frontend/dist"); }"#,
            ),
            ("frontend/package.json", r#"{"name":"ui"}"#),
            (
                "frontend/index.html",
                r#"<!doctype html><script type="module" src="/src/main.js"></script>"#,
            ),
            ("frontend/src/main.js", "console.log('ui')"),
        ],
    );
    let stage = root.with_extension("stage");
    std::fs::create_dir_all(&stage).unwrap();
    let env = HashMap::new();
    let out = SourceBuilder::new(tmp("cache-beside"))
        .build(BuildRequest {
            org_id: "o",
            app_id: "beside",
            deploy_id: "d",
            project_root: &root,
            stage: &stage,
            env: &env,
            server: None,
            ui: None,
            on_log: None,
        })
        .await
        .unwrap();
    assert!(out.options.spa, "{out:?}");
    assert!(out.log.contains("ui: frontend/"), "{out:?}");
    assert!(root.join("frontend/dist/index.html").is_file());
    let html = std::fs::read_to_string(stage.join("static/index.html")).unwrap();
    assert!(html.contains("/assets/"), "{html}");
    std::fs::remove_dir_all(&root).ok();
    std::fs::remove_dir_all(&stage).ok();
}

#[tokio::test]
async fn socket2_connects_through_the_host() {
    let root = tmp("socket2-app");
    write(
        &root,
        &[
            (
                "Cargo.toml",
                r#"
[package]
name = "socket2-app"
version = "0.1.0"
edition = "2021"

[dependencies]
socket2 = "0.6"
tokio = { version = "1", features = ["net", "rt"] }
"#,
            ),
            (
                "src/main.rs",
                r#"
fn main() {
    let socket = socket2::Socket::new(
        socket2::Domain::IPV4,
        socket2::Type::STREAM,
        Some(socket2::Protocol::TCP),
    )
    .unwrap();
    socket.set_nonblocking(true).unwrap();
    let addr: std::net::SocketAddr = "127.0.0.1:6379".parse().unwrap();
    socket.connect(&addr.into()).unwrap();
    let n = socket.send(b"*1\r\n$4\r\nPING\r\n").unwrap();
    assert!(n > 0);
    let _ = hyper_style(socket);
}

fn hyper_style(
    socket: socket2::Socket,
) -> impl std::future::Future<Output = std::io::Result<tokio::net::TcpStream>> {
    let tcp = tokio::net::TcpSocket::from_std_stream(socket.into());
    tcp.connect("10.0.0.1:5432".parse().unwrap())
}
"#,
            ),
        ],
    );
    let stage = root.with_extension("stage");
    std::fs::create_dir_all(&stage).unwrap();
    let env = HashMap::new();
    let cache = tmp("socket2-cache");
    let b = SourceBuilder::new(cache).with_rust(lacho_builder::RustConfig::default());
    b.build(BuildRequest {
        org_id: "o",
        app_id: "socket2-app",
        deploy_id: "d",
        project_root: &root,
        stage: &stage,
        env: &env,
        server: None,
        ui: None,
        on_log: None,
    })
    .await
    .unwrap();
    let wasm = std::fs::read(stage.join("guest.wasm")).unwrap();
    assert_eq!(&wasm[..4], b"\0asm");
    assert!(
        wasm.windows(8).any(|w| w == b"exchange"),
        "socket2 did not call the host"
    );
    assert!(wasm.windows(4).any(|w| w == b"dial"));
}

/// One HTTP request reaches the app, and from that request the app uses
/// socket2 for Postgres, Valkey, and an outbound fetch. SQLite is reached
/// through rusqlite in the axum fixture, a second program.
#[tokio::test]
async fn http_reaches_sqlite_postgres_and_valkey() {
    let socket_root = tmp("stack-app");
    write(
        &socket_root,
        &[("Cargo.toml", STACK_CARGO), ("src/main.rs", STACK_MAIN)],
    );
    let socket_stage = build_guest(&socket_root, "stack").await;

    let sql_root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../test/fixtures/axum-app");
    let sql_stage = build_guest(&sql_root, "axum").await;

    // The addon host blocks on its own runtime. A `#[tokio::test]` thread
    // already has one, so the serve half runs on a blocking thread.
    let socket_stage2 = socket_stage.clone();
    let sql_stage2 = sql_stage.clone();
    tokio::task::spawn_blocking(move || run_stack(&socket_stage2, &sql_stage2))
        .await
        .unwrap();
    let _ = std::fs::remove_dir_all(&socket_stage);
    let _ = std::fs::remove_dir_all(&sql_stage);
}

fn run_stack(socket_stage: &Path, sql_stage: &Path) {
    let toolchain = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../.toolchain");
    let mut addon_wasm = HashMap::new();
    for kind in ["sqlite", "valkey", "postgres"] {
        let path = toolchain.join(format!("lacho-{kind}.wasm"));
        assert!(path.is_file(), "missing {}", path.display());
        addon_wasm.insert(kind.to_string(), path);
    }

    let root = tmp("stack-run");
    let rt = lacho_runtime::Runtime::new(lacho_runtime::RuntimeConfig {
        data_root: root.join("data"),
        max_instances: 8,
        warm_max: 8,
        host_memory_bytes: None,
        defaults: lacho_runtime::EffectiveLimits::builtin_defaults(),
        egress: lacho_runtime::EgressConfig::default(),
        addon_wasm,
        module_cache: Some(Path::new(env!("CARGO_TARGET_TMPDIR")).join("addon-modules")),
    })
    .unwrap();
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

    rt.bind_app("stack", "org").unwrap();
    rt.deploy(
        "stack",
        "d1",
        &socket_stage,
        &lacho_runtime::DeployOptions::default(),
    )
    .unwrap();
    rt.bind_app("sql", "org").unwrap();
    rt.deploy(
        "sql",
        "d1",
        &sql_stage,
        &lacho_runtime::DeployOptions::default(),
    )
    .unwrap();

    let policy = |kinds: &[&str]| lacho_runtime::AppLimits {
        http: lacho_runtime::limits::HttpLimits {
            timeout: Some("60s".into()),
            ..Default::default()
        },
        addons: Some(
            kinds
                .iter()
                .map(|k| lacho_runtime::AddonSpec::new(k))
                .collect(),
        ),
        ..Default::default()
    };
    rt.set_policy("stack", &policy(&["postgres", "valkey"]))
        .unwrap();
    rt.set_policy("sql", &policy(&["sqlite"])).unwrap();

    let (status, body) = hit(&rt, "stack", "GET", "/", &[], b"");
    assert_eq!(status, 200, "{body}");
    assert_eq!(body, "hello");

    let (status, body) = hit(
        &rt,
        "stack",
        "POST",
        "/echo",
        &[("x-trace".into(), "mark-9".into())],
        b"payload-body",
    );
    assert_eq!(status, 200, "{body}");
    assert_eq!(body, "POST mark-9 payload-body");

    let (status, body) = hit(&rt, "stack", "GET", "/fetch", &[], b"");
    assert_eq!(status, 200, "{body}");
    assert!(body.contains("pong"), "{body}");

    let (status, body) = hit(&rt, "stack", "GET", "/valkey", &[], b"");
    assert_eq!(status, 200, "{body}");
    assert!(body.contains("+PONG"), "{body}");
    assert!(body.contains("lacho-v"), "{body}");

    let (status, body) = hit(&rt, "stack", "GET", "/pg", &[], b"");
    assert_eq!(status, 200, "{body}");
    assert!(body.contains("from-pg"), "{body}");

    let (status, body) = hit(&rt, "sql", "POST", "/notes", &[], b"from-sqlite");
    assert_eq!(status, 200, "{body}");
    let (status, body) = hit(&rt, "sql", "GET", "/notes", &[], b"");
    assert_eq!(status, 200, "{body}");
    assert!(body.contains("from-sqlite"), "{body}");

    rt.shutdown();
    let _ = std::fs::remove_dir_all(root);
}

/// An app that opens a Postgres connection for every query and drops it
/// (plain `socket2`) gives each backend back when the socket goes: many more
/// connections than an app has backends, one after another, are all answered.
#[tokio::test]
async fn a_dropped_socket2_connection_gives_its_backend_back() {
    let root = tmp("stack-many-app");
    write(
        &root,
        &[("Cargo.toml", STACK_CARGO), ("src/main.rs", STACK_MAIN)],
    );
    let stage = build_guest(&root, "stack-many").await;
    let stage2 = stage.clone();
    tokio::task::spawn_blocking(move || run_many_connections(&stage2))
        .await
        .unwrap();
    let _ = std::fs::remove_dir_all(&stage);
}

fn run_many_connections(stage: &Path) {
    let toolchain = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../.toolchain");
    let path = toolchain.join("lacho-postgres.wasm");
    assert!(path.is_file(), "missing {}", path.display());
    let root = tmp("stack-many-run");
    let rt = lacho_runtime::Runtime::new(lacho_runtime::RuntimeConfig {
        data_root: root.join("data"),
        max_instances: 8,
        warm_max: 8,
        host_memory_bytes: None,
        defaults: lacho_runtime::EffectiveLimits::builtin_defaults(),
        egress: lacho_runtime::EgressConfig::default(),
        addon_wasm: HashMap::from([("postgres".to_string(), path)]),
        module_cache: Some(Path::new(env!("CARGO_TARGET_TMPDIR")).join("addon-modules")),
    })
    .unwrap();
    rt.bind_app("many", "org").unwrap();
    rt.deploy(
        "many",
        "d1",
        stage,
        &lacho_runtime::DeployOptions::default(),
    )
    .unwrap();
    rt.set_policy(
        "many",
        &lacho_runtime::AppLimits {
            http: lacho_runtime::limits::HttpLimits {
                timeout: Some("60s".into()),
                ..Default::default()
            },
            addons: Some(vec![lacho_runtime::AddonSpec::new("postgres")]),
            ..Default::default()
        },
    )
    .unwrap();
    // Every `/pg` opens three connections and drops each: 120 in all.
    for round in 0..40 {
        let (status, body) = hit(&rt, "many", "GET", "/pg", &[], b"");
        assert_eq!(status, 200, "round {round}: {body}");
        assert!(
            body.contains("from-pg") && !body.contains("too many clients"),
            "round {round}: {body}"
        );
    }
    rt.shutdown();
    let _ = std::fs::remove_dir_all(root);
}

/// A slow Postgres query made with a blocking `socket2` call inside a task
/// does not hold the app: requests that use no database, quick queries and
/// writes are answered while it runs, each on a connection of its own.
#[tokio::test]
async fn a_slow_postgres_query_over_socket2_does_not_hold_up_the_app() {
    let root = tmp("pg-many-app");
    write(
        &root,
        &[("Cargo.toml", PG_MANY_CARGO), ("src/main.rs", PG_MANY_MAIN)],
    );
    let stage = build_guest(&root, "pg-many").await;
    let stage2 = stage.clone();
    tokio::task::spawn_blocking(move || run_pg_many(&stage2))
        .await
        .unwrap();
    let _ = std::fs::remove_dir_all(&stage);
}

fn run_pg_many(stage: &Path) {
    const APP: &str = "pg-many";
    let wasm = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../.toolchain/lacho-postgres.wasm");
    assert!(wasm.is_file(), "missing {}", wasm.display());
    let root = tmp("pg-many-run");
    let rt = lacho_runtime::Runtime::new(lacho_runtime::RuntimeConfig {
        data_root: root.join("data"),
        // Room for this app's threads: 16 of Postgres, and one for every
        // request that waits in a blocking call (24 at once below).
        max_instances: 16,
        warm_max: 4,
        host_memory_bytes: None,
        defaults: lacho_runtime::EffectiveLimits::builtin_defaults(),
        egress: lacho_runtime::EgressConfig::default(),
        addon_wasm: HashMap::from([("postgres".into(), wasm)]),
        module_cache: Some(Path::new(env!("CARGO_TARGET_TMPDIR")).join("addon-modules")),
    })
    .unwrap();
    rt.bind_app(APP, "org").unwrap();
    rt.set_policy(
        APP,
        &lacho_runtime::AppLimits {
            http: lacho_runtime::limits::HttpLimits {
                timeout: Some("120s".into()),
                ..Default::default()
            },
            addons: Some(vec![lacho_runtime::AddonSpec::new("postgres")]),
            ..Default::default()
        },
    )
    .unwrap();
    rt.deploy(APP, "d1", stage, &lacho_runtime::DeployOptions::default())
        .unwrap();
    let get = |path: &str| {
        let (status, body) = hit(&rt, APP, "GET", path, &[], b"");
        assert_eq!(status, 200, "{path}: {body}");
        body
    };
    let slow = || {
        let rt = rt.clone();
        std::thread::spawn(move || {
            let (status, body) = hit(&rt, APP, "GET", "/slow", &[], b"");
            (status, body, std::time::Instant::now())
        })
    };
    // While `running` slow queries are in flight, each of these must answer
    // before any of them does.
    let quick_while = |running: Vec<std::thread::JoinHandle<(u16, String, std::time::Instant)>>| {
        std::thread::sleep(std::time::Duration::from_millis(150));
        assert_eq!(get("/"), "hello", "a request that uses no database");
        assert!(get("/fast").contains("SELECT 1"), "a quick query");
        assert!(get("/write").contains("INSERT 0 1"), "a write");
        assert_eq!(get("/"), "hello");
        let quick_done = std::time::Instant::now();
        for handle in running {
            let (status, body, slow_done) = handle.join().unwrap();
            assert_eq!(status, 200, "{body}");
            assert!(body.contains("10000000"), "the slow query's own answer: {body}");
            assert!(
                quick_done < slow_done,
                "quick requests waited for the slow query ({:?} after it)",
                quick_done.duration_since(slow_done)
            );
        }
    };

    assert!(get("/setup").contains("CREATE TABLE"));
    quick_while(vec![slow()]);
    quick_while(vec![slow(), slow()]);
    assert!(get("/count").contains("SELECT 1"));

    // A request whose reply has arrived is answered, whatever started after
    // it: a one-second query, then a six-second one. (Run on top of the
    // waiting call, the later one held the earlier one's reply until its own.)
    let timed = |path: &'static str| {
        let rt = rt.clone();
        std::thread::spawn(move || {
            let started = std::time::Instant::now();
            let (status, body) = hit(&rt, APP, "GET", path, &[], b"");
            (status, body, started.elapsed())
        })
    };
    let short = timed("/nap1");
    std::thread::sleep(std::time::Duration::from_millis(300));
    let long = timed("/nap6");
    let (status, body, took) = short.join().unwrap();
    assert_eq!(status, 200, "{body}");
    assert!(
        took < std::time::Duration::from_secs(4),
        "the one-second query was answered after {took:?}: it waited for the six-second one"
    );
    assert_eq!(long.join().unwrap().0, 200);

    // More blocking connections at once than an app has backends: the ones
    // past the last backend wait for one and are answered, each on a
    // connection of its own.
    let burst: Vec<_> = (0..24).map(|_| timed("/pid")).collect();
    for (i, handle) in burst.into_iter().enumerate() {
        let (status, body, took) = handle.join().unwrap();
        assert_eq!(status, 200, "connection {i}: {body}");
        assert!(body.contains("pg_backend_pid"), "connection {i} after {took:?}: {body}");
        assert!(took < std::time::Duration::from_secs(15), "connection {i} waited {took:?}");
    }

    rt.shutdown();
    let _ = std::fs::remove_dir_all(root);
}

const PG_MANY_CARGO: &str = r#"
[package]
name = "pg-many-app"
version = "0.1.0"
edition = "2021"

[dependencies]
socket2 = "0.6"
tokio = { version = "1", features = ["macros", "net", "rt", "rt-multi-thread", "io-util"] }
"#;

const PG_MANY_MAIN: &str = r#"
use tokio::io::{AsyncReadExt, AsyncWriteExt};

#[tokio::main]
async fn main() {
    let listener = tokio::net::TcpListener::bind("0.0.0.0:3000").await.unwrap();
    loop {
        let (mut sock, _) = listener.accept().await.unwrap();
        tokio::spawn(async move {
            let mut buf = vec![0u8; 64 * 1024];
            let n = sock.read(&mut buf).await.unwrap_or(0);
            let head = String::from_utf8_lossy(&buf[..n]).into_owned();
            let path = head.split_whitespace().nth(1).unwrap_or("/").to_string();
            let body = route(&path);
            let resp = format!(
                "HTTP/1.1 200 OK\r\ncontent-type: text/plain\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = sock.write_all(resp.as_bytes()).await;
        });
    }
}

fn route(path: &str) -> String {
    match path {
        "/fast" => ask("SELECT 1"),
        "/slow" => ask("SELECT count(*) FROM generate_series(1, 10000000)"),
        "/nap1" => ask("SELECT pg_sleep(1)"),
        "/nap6" => ask("SELECT pg_sleep(6)"),
        "/setup" => ask("CREATE TABLE IF NOT EXISTS notes (id serial PRIMARY KEY, body text)"),
        "/write" => ask("INSERT INTO notes (body) VALUES ('row')"),
        "/count" => ask("SELECT count(*) FROM notes"),
        "/pid" => ask("SELECT pg_backend_pid()"),
        _ => "hello".into(),
    }
}

/// One simple query on a connection of its own; the reply's printable bytes.
fn ask(sql: &str) -> String {
    let mut body = sql.as_bytes().to_vec();
    body.push(b';');
    body.push(0);
    let mut msg = vec![b'Q'];
    msg.extend_from_slice(&((4 + body.len()) as u32).to_be_bytes());
    msg.extend_from_slice(&body);
    let socket = match socket2::Socket::new(socket2::Domain::IPV4, socket2::Type::STREAM, Some(socket2::Protocol::TCP)) {
        Ok(socket) => socket,
        Err(e) => return format!("socket: {e}"),
    };
    let addr: std::net::SocketAddr = "0.0.0.0:1".parse().unwrap();
    if let Err(e) = socket.connect(&addr.into()) {
        return format!("connect: {e}");
    }
    if let Err(e) = socket.send(&msg) {
        return format!("send: {e}");
    }
    let mut buf = [std::mem::MaybeUninit::<u8>::uninit(); 8192];
    match socket.recv(&mut buf) {
        Ok(n) => buf[..n]
            .iter()
            .map(|b| unsafe { b.assume_init() })
            .map(|b| if b.is_ascii_graphic() || b == b' ' { b as char } else { '.' })
            .collect(),
        Err(e) => format!("recv: {e}"),
    }
}
"#;

/// The app of a client-library test: Postgres attached, room for its threads.
fn pg_client_runtime(app: &str, stage: &Path, root: &Path) -> lacho_runtime::Runtime {
    let wasm = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../.toolchain/lacho-postgres.wasm");
    assert!(wasm.is_file(), "missing {}", wasm.display());
    let rt = lacho_runtime::Runtime::new(lacho_runtime::RuntimeConfig {
        data_root: root.join("data"),
        max_instances: 16,
        warm_max: 4,
        host_memory_bytes: None,
        defaults: lacho_runtime::EffectiveLimits::builtin_defaults(),
        egress: lacho_runtime::EgressConfig::default(),
        addon_wasm: HashMap::from([("postgres".into(), wasm)]),
        module_cache: Some(Path::new(env!("CARGO_TARGET_TMPDIR")).join("addon-modules")),
    })
    .unwrap();
    rt.bind_app(app, "org").unwrap();
    rt.set_policy(
        app,
        &lacho_runtime::AppLimits {
            http: lacho_runtime::limits::HttpLimits {
                timeout: Some("120s".into()),
                ..Default::default()
            },
            addons: Some(vec![lacho_runtime::AddonSpec::new("postgres")]),
            ..Default::default()
        },
    )
    .unwrap();
    rt.deploy(app, "d1", stage, &lacho_runtime::DeployOptions::default())
        .unwrap();
    rt
}

/// What every Postgres client library has to do on the platform, asked of
/// an app over HTTP. The app answers each path with the library it uses:
/// queries with parameters and typed rows on a shared connection or pool,
/// a transaction, an error that leaves the connection usable, queries from
/// several tasks at once, and slow queries on connections of their own
/// that hold up nobody.
fn run_pg_client(app: &'static str, stage: &Path) {
    let root = tmp(&format!("{app}-run"));
    let rt = pg_client_runtime(app, stage, &root);
    let get = |path: &str| {
        let (status, body) = hit(&rt, app, "GET", path, &[], b"");
        assert_eq!(status, 200, "{path}: {body}");
        body
    };
    let timed = |path: &'static str| {
        let rt = rt.clone();
        std::thread::spawn(move || {
            let started = std::time::Instant::now();
            let (status, body) = hit(&rt, app, "GET", path, &[], b"");
            (status, body, started.elapsed(), std::time::Instant::now())
        })
    };

    assert_eq!(get("/"), "hello");
    assert_eq!(get("/setup"), "ok");
    assert_eq!(get("/fast"), "1");
    // A parameter in, a generated key out.
    assert_eq!(get("/write"), "1");
    assert_eq!(get("/write"), "2");
    assert_eq!(get("/count"), "2");
    // Rows with text, a 64-bit integer, a boolean and a NULL.
    assert_eq!(get("/rows"), "1:row:true:none,2:row:true:none");
    // A rolled-back transaction leaves nothing; a committed one does.
    assert_eq!(get("/rollback"), "2");
    assert_eq!(get("/commit"), "3");
    // An error names its SQLSTATE and the connection goes on.
    assert_eq!(get("/error"), "42P01 then 1");
    // Eight queries from eight tasks at once.
    assert_eq!(get("/many"), "1,2,3,4,5,6,7,8");

    // While slow queries run, each of these answers before any of them does.
    for running in [1, 2] {
        let slow: Vec<_> = (0..running).map(|_| timed("/slow")).collect();
        std::thread::sleep(std::time::Duration::from_millis(150));
        assert_eq!(get("/"), "hello", "a request that uses no database");
        assert_eq!(get("/fast"), "1", "a quick query");
        assert!(get("/write").parse::<i64>().is_ok(), "a write");
        assert_eq!(get("/many"), "1,2,3,4,5,6,7,8");
        let quick_done = std::time::Instant::now();
        for handle in slow {
            let (status, body, _, slow_done) = handle.join().unwrap();
            assert_eq!(status, 200, "{body}");
            assert_eq!(body, "10000000", "the slow query's own answer");
            assert!(
                quick_done < slow_done,
                "quick requests waited for the slow query ({:?} after it)",
                quick_done.duration_since(slow_done)
            );
        }
    }

    // A reply that has arrived is delivered, whatever started after it.
    let short = timed("/nap1");
    std::thread::sleep(std::time::Duration::from_millis(300));
    let long = timed("/nap6");
    let (status, body, took, _) = short.join().unwrap();
    assert_eq!(status, 200, "{body}");
    assert!(
        took < std::time::Duration::from_secs(4),
        "the one-second query was answered after {took:?}: it waited for the six-second one"
    );
    assert_eq!(long.join().unwrap().0, 200);

    // More connections at once than an app has backends: all are answered.
    let burst: Vec<_> = (0..24).map(|_| timed("/pid")).collect();
    for (i, handle) in burst.into_iter().enumerate() {
        let (status, body, took, _) = handle.join().unwrap();
        assert_eq!(status, 200, "connection {i}: {body}");
        assert!(body.parse::<i32>().is_ok(), "connection {i} after {took:?}: {body}");
        assert!(took < std::time::Duration::from_secs(15), "connection {i} waited {took:?}");
    }
    // A statement that runs too long is cancelled by the client's deadline,
    // and the app is told so.
    assert_eq!(get("/deadline"), "timed out");
    assert_eq!(get("/fast"), "1");

    // A connection the program keeps has a session of its own; one opened
    // beside it does not see that session's settings.
    assert_eq!(get("/mark"), "ok");
    assert_eq!(get("/marked"), "kept");
    assert_eq!(get("/fresh"), "");

    // The app sleeps with the library's connections open, and whatever
    // timers the library keeps waiting, and wakes with its memory: a count
    // it keeps only there goes on (a program started again would answer 1),
    // the kept connection still has its session, and connections opened
    // after the wake are new sessions, not the kept one's.
    let rows: i64 = get("/count").parse().unwrap();
    for wake in 1..=3 {
        let hits: u64 = get("/hits").parse().unwrap();
        rt.sleep(app);
        assert_eq!(
            get("/hits"),
            (hits + 1).to_string(),
            "wake {wake}: the program started again instead of waking with its memory"
        );
        assert_eq!(get("/fast"), "1", "wake {wake}");
        assert_eq!(get("/count"), rows.to_string(), "wake {wake}");
        assert_eq!(get("/many"), "1,2,3,4,5,6,7,8", "wake {wake}");
        assert_eq!(get("/marked"), "kept", "wake {wake}: the kept connection lost its session");
        for n in 0..12 + wake {
            assert_eq!(get("/fresh"), "", "wake {wake}: new connection {n} is in the kept connection's session");
        }
        assert_eq!(get("/marked"), "kept", "wake {wake}: after the new connections");
    }
    assert!(get("/write").parse::<i64>().is_ok(), "a write after a wake");
    // A reload starts the program again: it connects anew and finds its rows.
    rt.reload(app);
    assert_eq!(get("/count"), (rows + 1).to_string(), "after a reload");
    assert_eq!(get("/fast"), "1", "after a reload");

    rt.shutdown();
    let _ = std::fs::remove_dir_all(root);
}

/// A program written for `tokio-postgres` with its default features, as on
/// any server: `tokio_postgres::connect`, the connection spawned as a task.
#[tokio::test]
async fn tokio_postgres_reaches_the_postgres_addon() {
    let root = tmp("tokio-postgres-app");
    write(
        &root,
        &[("Cargo.toml", TOKIO_PG_CARGO), ("src/main.rs", TOKIO_PG_MAIN)],
    );
    let stage = build_guest(&root, "tokio-pg").await;
    let stage2 = stage.clone();
    tokio::task::spawn_blocking(move || run_pg_client("tokio-pg", &stage2))
        .await
        .unwrap();
    let _ = std::fs::remove_dir_all(&stage);
}

const TOKIO_PG_CARGO: &str = r#"
[package]
name = "tokio-postgres-app"
version = "0.1.0"
edition = "2021"

[dependencies]
tokio = { version = "1", features = ["macros", "net", "rt", "rt-multi-thread", "io-util", "sync", "time"] }
tokio-postgres = "0.7"
"#;

const TOKIO_PG_MAIN: &str = r#"
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio_postgres::{Client, Error, NoTls};

/// Requests counted in the program's memory only.
static HITS: AtomicU64 = AtomicU64::new(0);

#[tokio::main]
async fn main() {
    let listener = tokio::net::TcpListener::bind("0.0.0.0:3000").await.unwrap();
    loop {
        let (mut sock, _) = listener.accept().await.unwrap();
        tokio::spawn(async move {
            let mut buf = vec![0u8; 64 * 1024];
            let n = sock.read(&mut buf).await.unwrap_or(0);
            let head = String::from_utf8_lossy(&buf[..n]).into_owned();
            let path = head.split_whitespace().nth(1).unwrap_or("/").to_string();
            let body = match route(&path).await {
                Ok(body) => body,
                Err(e) => format!("error: {e:?}"),
            };
            let resp = format!(
                "HTTP/1.1 200 OK\r\ncontent-type: text/plain\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = sock.write_all(resp.as_bytes()).await;
        });
    }
}

/// A connection of its own, as the crate's documentation opens one.
async fn connect() -> Result<Client, Error> {
    let (client, connection) =
        tokio_postgres::connect("host=localhost user=postgres dbname=postgres", NoTls).await?;
    tokio::spawn(async move {
        if let Err(e) = connection.await {
            eprintln!("connection error: {e}");
        }
    });
    Ok(client)
}

/// The connection the quick requests share.
async fn shared() -> Result<&'static Client, Error> {
    static DB: tokio::sync::OnceCell<Client> = tokio::sync::OnceCell::const_new();
    DB.get_or_try_init(connect).await
}

/// A connection kept for as long as the program runs, with a setting of
/// its own.
async fn kept() -> Result<&'static Client, Error> {
    static DB: tokio::sync::OnceCell<Client> = tokio::sync::OnceCell::const_new();
    DB.get_or_try_init(connect).await
}

async fn mark(db: &Client) -> Result<String, Error> {
    let row = db
        .query_one("SELECT coalesce(current_setting('lacho.mark', true), '')", &[])
        .await?;
    Ok(row.get(0))
}

async fn count(db: &Client) -> Result<i64, Error> {
    Ok(db.query_one("SELECT count(*) FROM notes", &[]).await?.get(0))
}

async fn route(path: &str) -> Result<String, Error> {
    Ok(match path {
        "/setup" => {
            shared()
                .await?
                .batch_execute(
                    "DROP TABLE IF EXISTS notes;
                     CREATE TABLE notes (id bigserial PRIMARY KEY, body text NOT NULL, ok boolean NOT NULL DEFAULT true, note text)",
                )
                .await?;
            "ok".into()
        }
        "/fast" => {
            let n: i32 = shared().await?.query_one("SELECT 1", &[]).await?.get(0);
            n.to_string()
        }
        "/write" => {
            let row = shared()
                .await?
                .query_one("INSERT INTO notes (body) VALUES ($1) RETURNING id", &[&"row"])
                .await?;
            row.get::<_, i64>(0).to_string()
        }
        "/count" => count(shared().await?).await?.to_string(),
        "/rows" => {
            let db = shared().await?;
            let stmt = db.prepare("SELECT id, body, ok, note FROM notes WHERE id <= $1 ORDER BY id").await?;
            let rows = db.query(&stmt, &[&2i64]).await?;
            rows.iter()
                .map(|r| {
                    let note: Option<String> = r.get(3);
                    format!(
                        "{}:{}:{}:{}",
                        r.get::<_, i64>(0),
                        r.get::<_, String>(1),
                        r.get::<_, bool>(2),
                        note.unwrap_or_else(|| "none".into())
                    )
                })
                .collect::<Vec<_>>()
                .join(",")
        }
        "/rollback" => {
            let mut db = connect().await?;
            let tx = db.transaction().await?;
            tx.execute("INSERT INTO notes (body) VALUES ($1)", &[&"gone"]).await?;
            tx.rollback().await?;
            count(&db).await?.to_string()
        }
        "/commit" => {
            let mut db = connect().await?;
            let tx = db.transaction().await?;
            tx.execute("INSERT INTO notes (body) VALUES ($1)", &[&"kept"]).await?;
            tx.commit().await?;
            count(&db).await?.to_string()
        }
        "/error" => {
            let db = shared().await?;
            let code = match db.query("SELECT * FROM no_such_table", &[]).await {
                Ok(_) => "no error".to_string(),
                Err(e) => e.code().map(|c| c.code().to_string()).unwrap_or_else(|| format!("{e:?}")),
            };
            let n: i32 = db.query_one("SELECT 1", &[]).await?.get(0);
            format!("{code} then {n}")
        }
        "/many" => {
            let db = shared().await?;
            let tasks: Vec<_> = (1..=8i32)
                .map(|i| {
                    tokio::spawn(async move {
                        let row = db.query_one("SELECT $1::int4", &[&i]).await?;
                        Ok::<i32, Error>(row.get(0))
                    })
                })
                .collect();
            let mut got = Vec::new();
            for task in tasks {
                got.push(task.await.unwrap()?.to_string());
            }
            got.join(",")
        }
        "/slow" => {
            let db = connect().await?;
            let n: i64 = db
                .query_one("SELECT count(*) FROM generate_series(1, 10000000)", &[])
                .await?
                .get(0);
            n.to_string()
        }
        "/nap1" => nap(1.0).await?,
        "/nap6" => nap(6.0).await?,
        "/pid" => {
            let db = connect().await?;
            let pid: i32 = db.query_one("SELECT pg_backend_pid()", &[]).await?.get(0);
            pid.to_string()
        }
        "/hits" => (HITS.fetch_add(1, Ordering::Relaxed) + 1).to_string(),
        "/mark" => {
            kept().await?.batch_execute("SET lacho.mark = 'kept'").await?;
            "ok".into()
        }
        "/marked" => mark(kept().await?).await?,
        "/fresh" => mark(&connect().await?).await?,
        "/deadline" => {
            let db = connect().await?;
            let cancel = db.cancel_token();
            match tokio::time::timeout(Duration::from_millis(500), db.query("SELECT pg_sleep(30)", &[])).await {
                Ok(_) => "finished".into(),
                Err(_) => {
                    cancel.cancel_query(NoTls).await?;
                    "timed out".into()
                }
            }
        }
        _ => "hello".into(),
    })
}

async fn nap(seconds: f64) -> Result<String, Error> {
    let db = connect().await?;
    db.execute("SELECT pg_sleep($1)", &[&seconds]).await?;
    Ok("slept".into())
}
"#;

/// A program written for `sqlx` with a Postgres pool, as on any server.
#[tokio::test]
async fn sqlx_reaches_the_postgres_addon() {
    let root = tmp("sqlx-postgres-app");
    write(
        &root,
        &[("Cargo.toml", SQLX_PG_CARGO), ("src/main.rs", SQLX_PG_MAIN)],
    );
    let stage = build_guest(&root, "sqlx-pg").await;
    let stage2 = stage.clone();
    tokio::task::spawn_blocking(move || run_pg_client("sqlx-pg", &stage2))
        .await
        .unwrap();
    let _ = std::fs::remove_dir_all(&stage);
}

const SQLX_PG_CARGO: &str = r#"
[package]
name = "sqlx-postgres-app"
version = "0.1.0"
edition = "2021"

[dependencies]
tokio = { version = "1", features = ["macros", "net", "rt", "rt-multi-thread", "io-util", "sync", "time"] }
sqlx = { version = "0.8", features = ["runtime-tokio", "postgres"] }
"#;

const SQLX_PG_MAIN: &str = r#"
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use sqlx::postgres::{PgPool, PgPoolOptions};
use sqlx::{Connection, PgConnection, Row};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

const URL: &str = "postgres://postgres@localhost/postgres";

/// Requests counted in the program's memory only.
static HITS: AtomicU64 = AtomicU64::new(0);

#[tokio::main]
async fn main() {
    let listener = tokio::net::TcpListener::bind("0.0.0.0:3000").await.unwrap();
    loop {
        let (mut sock, _) = listener.accept().await.unwrap();
        tokio::spawn(async move {
            let mut buf = vec![0u8; 64 * 1024];
            let n = sock.read(&mut buf).await.unwrap_or(0);
            let head = String::from_utf8_lossy(&buf[..n]).into_owned();
            let path = head.split_whitespace().nth(1).unwrap_or("/").to_string();
            let body = match route(&path).await {
                Ok(body) => body,
                Err(e) => format!("error: {e:?}"),
            };
            let resp = format!(
                "HTTP/1.1 200 OK\r\ncontent-type: text/plain\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = sock.write_all(resp.as_bytes()).await;
        });
    }
}

/// The pool the quick requests share.
async fn pool() -> Result<&'static PgPool, sqlx::Error> {
    static POOL: tokio::sync::OnceCell<PgPool> = tokio::sync::OnceCell::const_new();
    POOL.get_or_try_init(|| PgPoolOptions::new().max_connections(5).connect(URL))
        .await
}

/// A connection kept for as long as the program runs, outside the pool,
/// with a setting of its own.
async fn kept() -> Result<tokio::sync::MutexGuard<'static, PgConnection>, sqlx::Error> {
    static DB: tokio::sync::OnceCell<tokio::sync::Mutex<PgConnection>> =
        tokio::sync::OnceCell::const_new();
    let db = DB
        .get_or_try_init(|| async {
            Ok::<_, sqlx::Error>(tokio::sync::Mutex::new(PgConnection::connect(URL).await?))
        })
        .await?;
    Ok(db.lock().await)
}

async fn mark(db: &mut PgConnection) -> Result<String, sqlx::Error> {
    sqlx::query_scalar("SELECT coalesce(current_setting('lacho.mark', true), '')")
        .fetch_one(db)
        .await
}

async fn count(db: &PgPool) -> Result<i64, sqlx::Error> {
    sqlx::query_scalar("SELECT count(*) FROM notes").fetch_one(db).await
}

async fn route(path: &str) -> Result<String, sqlx::Error> {
    Ok(match path {
        "/setup" => {
            let db = pool().await?;
            sqlx::query("DROP TABLE IF EXISTS notes").execute(db).await?;
            sqlx::query(
                "CREATE TABLE notes (id bigserial PRIMARY KEY, body text NOT NULL, ok boolean NOT NULL DEFAULT true, note text)",
            )
            .execute(db)
            .await?;
            "ok".into()
        }
        "/fast" => {
            let n: i32 = sqlx::query_scalar("SELECT 1").fetch_one(pool().await?).await?;
            n.to_string()
        }
        "/write" => {
            let id: i64 = sqlx::query_scalar("INSERT INTO notes (body) VALUES ($1) RETURNING id")
                .bind("row")
                .fetch_one(pool().await?)
                .await?;
            id.to_string()
        }
        "/count" => count(pool().await?).await?.to_string(),
        "/rows" => {
            let rows = sqlx::query("SELECT id, body, ok, note FROM notes WHERE id <= $1 ORDER BY id")
                .bind(2i64)
                .fetch_all(pool().await?)
                .await?;
            rows.iter()
                .map(|r| {
                    let note: Option<String> = r.get(3);
                    format!(
                        "{}:{}:{}:{}",
                        r.get::<i64, _>(0),
                        r.get::<String, _>(1),
                        r.get::<bool, _>(2),
                        note.unwrap_or_else(|| "none".into())
                    )
                })
                .collect::<Vec<_>>()
                .join(",")
        }
        "/rollback" => {
            let db = pool().await?;
            let mut tx = db.begin().await?;
            sqlx::query("INSERT INTO notes (body) VALUES ($1)").bind("gone").execute(&mut *tx).await?;
            tx.rollback().await?;
            count(db).await?.to_string()
        }
        "/commit" => {
            let db = pool().await?;
            let mut tx = db.begin().await?;
            sqlx::query("INSERT INTO notes (body) VALUES ($1)").bind("kept").execute(&mut *tx).await?;
            tx.commit().await?;
            count(db).await?.to_string()
        }
        "/error" => {
            let db = pool().await?;
            let code = match sqlx::query("SELECT * FROM no_such_table").fetch_all(db).await {
                Ok(_) => "no error".to_string(),
                Err(e) => e
                    .as_database_error()
                    .and_then(|d| d.code().map(|c| c.into_owned()))
                    .unwrap_or_else(|| format!("{e:?}")),
            };
            let n: i32 = sqlx::query_scalar("SELECT 1").fetch_one(db).await?;
            format!("{code} then {n}")
        }
        "/many" => {
            let db = pool().await?;
            let tasks: Vec<_> = (1..=8i32)
                .map(|i| {
                    tokio::spawn(async move {
                        sqlx::query_scalar::<_, i32>("SELECT $1::int4").bind(i).fetch_one(db).await
                    })
                })
                .collect();
            let mut got = Vec::new();
            for task in tasks {
                got.push(task.await.unwrap()?.to_string());
            }
            got.join(",")
        }
        "/slow" => {
            let mut db = PgConnection::connect(URL).await?;
            let n: i64 = sqlx::query_scalar("SELECT count(*) FROM generate_series(1, 10000000)")
                .fetch_one(&mut db)
                .await?;
            db.close().await?;
            n.to_string()
        }
        "/nap1" => nap(1.0).await?,
        "/nap6" => nap(6.0).await?,
        "/pid" => {
            let mut db = PgConnection::connect(URL).await?;
            let pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()").fetch_one(&mut db).await?;
            pid.to_string()
        }
        "/hits" => (HITS.fetch_add(1, Ordering::Relaxed) + 1).to_string(),
        "/mark" => {
            sqlx::query("SET lacho.mark = 'kept'").execute(&mut *kept().await?).await?;
            "ok".into()
        }
        "/marked" => mark(&mut *kept().await?).await?,
        "/fresh" => {
            let mut db = PgConnection::connect(URL).await?;
            let found = mark(&mut db).await?;
            db.close().await?;
            found
        }
        "/deadline" => {
            let mut db = PgConnection::connect(URL).await?;
            let slept = sqlx::query("SELECT pg_sleep(30)").execute(&mut db);
            match tokio::time::timeout(Duration::from_millis(500), slept).await {
                Ok(_) => "finished".into(),
                Err(_) => "timed out".into(),
            }
        }
        _ => "hello".into(),
    })
}

async fn nap(seconds: f64) -> Result<String, sqlx::Error> {
    let mut db = PgConnection::connect(URL).await?;
    sqlx::query("SELECT pg_sleep($1)").bind(seconds).execute(&mut db).await?;
    Ok("slept".into())
}
"#;

async fn build_guest(root: &Path, app_id: &str) -> PathBuf {
    let stage = tmp(&format!("{app_id}-stage"));
    let env = HashMap::new();
    let cache = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("builder-{app_id}"));
    let b = SourceBuilder::new(cache).with_rust(lacho_builder::RustConfig::default());
    b.build(BuildRequest {
        org_id: "o",
        app_id,
        deploy_id: "d",
        project_root: root,
        stage: &stage,
        env: &env,
        server: None,
        ui: None,
        on_log: None,
    })
    .await
    .unwrap();
    let wasm = std::fs::read(stage.join("guest.wasm")).unwrap();
    assert_eq!(&wasm[..4], b"\0asm");
    stage
}

fn hit(
    rt: &lacho_runtime::Runtime,
    app: &str,
    method: &str,
    path: &str,
    headers: &[(String, String)],
    body: &[u8],
) -> (u16, String) {
    let reply = rt
        .serve(
            app,
            lacho_runtime::Request {
                method: method.into(),
                path: path.into(),
                query: String::new(),
                headers: headers.to_vec(),
                body: body.to_vec(),
            },
        )
        .unwrap_or_else(|e| panic!("{method} {path}: {e}"));
    (
        reply.status,
        String::from_utf8_lossy(&reply.body).into_owned(),
    )
}

const STACK_CARGO: &str = r#"
[package]
name = "stack-app"
version = "0.1.0"
edition = "2021"

[dependencies]
socket2 = "0.6"
tokio = { version = "1", features = ["macros", "net", "rt", "rt-multi-thread", "io-util"] }
"#;

const STACK_MAIN: &str = r#"
use tokio::io::{AsyncReadExt, AsyncWriteExt};

#[tokio::main]
async fn main() {
    let listener = tokio::net::TcpListener::bind("0.0.0.0:3000").await.unwrap();
    loop {
        let (mut sock, _) = listener.accept().await.unwrap();
        let body = match read_http(&mut sock).await {
            Ok(req) => dispatch(&req),
            Err(e) => format!("bad request: {e}"),
        };
        let resp = format!(
            "HTTP/1.1 200 OK\r\ncontent-type: text/plain\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
            body.len()
        );
        sock.write_all(resp.as_bytes()).await.unwrap();
        sock.flush().await.unwrap();
    }
}

struct Req {
    method: String,
    path: String,
    trace: String,
    body: Vec<u8>,
}

async fn read_http(sock: &mut tokio::net::TcpStream) -> Result<Req, String> {
    let mut buf = vec![0u8; 64 * 1024];
    let n = sock.read(&mut buf).await.map_err(|e| e.to_string())?;
    buf.truncate(n);
    let end = buf
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .ok_or("no headers")?;
    let head = std::str::from_utf8(&buf[..end]).map_err(|e| e.to_string())?;
    let mut lines = head.split("\r\n");
    let mut parts = lines.next().unwrap_or("").split_whitespace();
    let method = parts.next().unwrap_or("GET").to_string();
    let target = parts.next().unwrap_or("/").to_string();
    let mut trace = String::new();
    let mut len = 0usize;
    for line in lines {
        let Some((name, value)) = line.split_once(':') else {
            continue;
        };
        if name.eq_ignore_ascii_case("x-trace") {
            trace = value.trim().to_string();
        }
        if name.eq_ignore_ascii_case("content-length") {
            len = value.trim().parse().unwrap_or(0);
        }
    }
    let body = buf
        .get(end + 4..end + 4 + len)
        .ok_or("short body")?
        .to_vec();
    let path = target.split('?').next().unwrap_or("/").to_string();
    Ok(Req { method, path, trace, body })
}

fn dispatch(req: &Req) -> String {
    match req.path.as_str() {
        "/echo" => format!(
            "{} {} {}",
            req.method,
            req.trace,
            String::from_utf8_lossy(&req.body)
        ),
        "/fetch" => text(&talk(
            b"GET http://api.test/ping HTTP/1.1\r\nhost: api.test\r\ncontent-length: 0\r\n\r\n",
        )),
        "/valkey" => {
            let ping = text(&talk(b"*1\r\n$4\r\nPING\r\n"));
            let set = text(&talk(b"*3\r\n$3\r\nSET\r\n$7\r\nlacho-k\r\n$7\r\nlacho-v\r\n"));
            let get = text(&talk(b"*2\r\n$3\r\nGET\r\n$7\r\nlacho-k\r\n"));
            format!("{ping}\n{set}\n{get}")
        }
        "/pg" => {
            let mut out = String::new();
            for sql in [
                "CREATE TABLE IF NOT EXISTS notes (body TEXT)",
                "INSERT INTO notes (body) VALUES ('from-pg')",
                "SELECT body FROM notes",
            ] {
                out.push_str(&text(&talk(&pg(sql))));
                out.push('\n');
            }
            out
        }
        _ => "hello".into(),
    }
}

fn pg(sql: &str) -> Vec<u8> {
    let mut body = sql.as_bytes().to_vec();
    if !sql.trim_end().ends_with(';') {
        body.push(b';');
    }
    body.push(0);
    let mut out = vec![b'Q'];
    out.extend_from_slice(&((4 + body.len()) as u32).to_be_bytes());
    out.extend_from_slice(&body);
    out
}

fn talk(bytes: &[u8]) -> Vec<u8> {
    let socket = match socket2::Socket::new(
        socket2::Domain::IPV4,
        socket2::Type::STREAM,
        Some(socket2::Protocol::TCP),
    ) {
        Ok(socket) => socket,
        Err(e) => return format!("socket: {e}").into_bytes(),
    };
    let addr: std::net::SocketAddr = "0.0.0.0:1".parse().unwrap();
    if let Err(e) = socket.connect(&addr.into()) {
        return format!("connect: {e}").into_bytes();
    }
    if let Err(e) = socket.send(bytes) {
        return format!("send: {e}").into_bytes();
    }
    let mut buf = [std::mem::MaybeUninit::<u8>::uninit(); 8192];
    match socket.recv(&mut buf) {
        Ok(n) => buf[..n].iter().map(|b| unsafe { b.assume_init() }).collect(),
        Err(e) => format!("recv: {e}").into_bytes(),
    }
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}
"#;

/// A normal rusqlite program. The build replaces libsqlite3-sys, and
/// `sqlite3_step` runs on the sqlite addon.
#[tokio::test]
async fn rusqlite_reaches_the_sqlite_addon() {
    let root = tmp("rusqlite-app");
    write(
        &root,
        &[
            ("Cargo.toml", RUSQLITE_CARGO),
            ("src/main.rs", RUSQLITE_MAIN),
        ],
    );
    let stage = build_guest(&root, "rusqlite").await;
    let stage2 = stage.clone();
    tokio::task::spawn_blocking(move || run_rusqlite(&stage2))
        .await
        .unwrap();
    let _ = std::fs::remove_dir_all(&stage);
}

fn run_rusqlite(stage: &Path) {
    let wasm = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../.toolchain/lacho-sqlite.wasm");
    assert!(wasm.is_file(), "missing {}", wasm.display());
    let root = tmp("rusqlite-run");
    let rt = lacho_runtime::Runtime::new(lacho_runtime::RuntimeConfig {
        data_root: root.join("data"),
        max_instances: 4,
        warm_max: 4,
        host_memory_bytes: None,
        defaults: lacho_runtime::EffectiveLimits::builtin_defaults(),
        egress: lacho_runtime::EgressConfig::default(),
        addon_wasm: HashMap::from([("sqlite".into(), wasm)]),
        module_cache: Some(Path::new(env!("CARGO_TARGET_TMPDIR")).join("addon-modules")),
    })
    .unwrap();
    rt.bind_app("rusqlite", "org").unwrap();
    rt.deploy(
        "rusqlite",
        "d1",
        stage,
        &lacho_runtime::DeployOptions::default(),
    )
    .unwrap();
    rt.set_policy(
        "rusqlite",
        &lacho_runtime::AppLimits {
            http: lacho_runtime::limits::HttpLimits {
                timeout: Some("60s".into()),
                ..Default::default()
            },
            addons: Some(vec![lacho_runtime::AddonSpec::new("sqlite")]),
            ..Default::default()
        },
    )
    .unwrap();

    let (status, body) = hit(&rt, "rusqlite", "GET", "/", &[], b"");
    assert_eq!(status, 200, "{body}");
    assert_eq!(body, "from-rusqlite");

    let (status, again) = hit(&rt, "rusqlite", "GET", "/again", &[], b"");
    assert_eq!(status, 200, "{again}");
    assert_eq!(again, "from-rusqlite");

    rt.shutdown();
    let _ = std::fs::remove_dir_all(root);
}

const RUSQLITE_CARGO: &str = r#"
[package]
name = "rusqlite-app"
version = "0.1.0"
edition = "2021"

[dependencies]
rusqlite = { version = "0.32", features = ["bundled"] }
tokio = { version = "1", features = ["macros", "net", "rt", "rt-multi-thread", "io-util"] }
"#;

const RUSQLITE_MAIN: &str = r#"
use tokio::io::{AsyncReadExt, AsyncWriteExt};

#[tokio::main]
async fn main() {
    let listener = tokio::net::TcpListener::bind("0.0.0.0:3000").await.unwrap();
    loop {
        let (mut sock, _) = listener.accept().await.unwrap();
        let req = read_path(&mut sock).await;
        let body = match req.as_deref() {
            Ok("/again") => read_note(),
            Ok(_) => write_note(),
            Err(e) => e.clone(),
        };
        let resp = format!(
            "HTTP/1.1 200 OK\r\ncontent-type: text/plain\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
            body.len()
        );
        sock.write_all(resp.as_bytes()).await.unwrap();
        sock.flush().await.unwrap();
    }
}

async fn read_path(sock: &mut tokio::net::TcpStream) -> Result<String, String> {
    let mut buf = vec![0u8; 64 * 1024];
    let n = sock.read(&mut buf).await.map_err(|e| e.to_string())?;
    buf.truncate(n);
    let head = std::str::from_utf8(&buf).map_err(|e| e.to_string())?;
    let target = head
        .split_whitespace()
        .nth(1)
        .ok_or("no path")?;
    Ok(target.split('?').next().unwrap_or("/").to_string())
}

fn write_note() -> String {
    match note(true) {
        Ok(body) => body,
        Err(e) => format!("sqlite: {e}"),
    }
}

fn read_note() -> String {
    match note(false) {
        Ok(body) => body,
        Err(e) => format!("sqlite: {e}"),
    }
}

fn note(insert: bool) -> Result<String, String> {
    let conn = rusqlite::Connection::open_in_memory().map_err(|e| e.to_string())?;
    conn.execute(
        "CREATE TABLE IF NOT EXISTS notes (body TEXT)",
        [],
    )
    .map_err(|e| e.to_string())?;
    if insert {
        conn.execute("INSERT INTO notes (body) VALUES (?1)", ["from-rusqlite"])
            .map_err(|e| e.to_string())?;
    }
    conn.query_row("SELECT body FROM notes", [], |row| row.get(0))
        .map_err(|e| e.to_string())
}
"#;

/// SQLite answers several queries at once. While a slow read runs, quick
/// reads and a write finish; a transaction's own statements stay together;
/// and it is the same after the app slept and woke, and after a cold boot.
#[tokio::test]
async fn a_slow_sqlite_query_does_not_hold_up_the_others() {
    let root = tmp("sqlite-many-app");
    write(
        &root,
        &[("Cargo.toml", SQLITE_MANY_CARGO), ("src/main.rs", SQLITE_MANY_MAIN)],
    );
    let stage = build_guest(&root, "sqlite-many").await;
    let stage2 = stage.clone();
    tokio::task::spawn_blocking(move || run_sqlite_many(&stage2))
        .await
        .unwrap();
    let _ = std::fs::remove_dir_all(&stage);
}

fn run_sqlite_many(stage: &Path) {
    const APP: &str = "sqlite-many";
    let wasm = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../.toolchain/lacho-sqlite.wasm");
    assert!(wasm.is_file(), "missing {}", wasm.display());
    let root = tmp("sqlite-many-run");
    let rt = lacho_runtime::Runtime::new(lacho_runtime::RuntimeConfig {
        data_root: root.join("data"),
        max_instances: 4,
        warm_max: 4,
        host_memory_bytes: None,
        defaults: lacho_runtime::EffectiveLimits::builtin_defaults(),
        egress: lacho_runtime::EgressConfig::default(),
        addon_wasm: HashMap::from([("sqlite".into(), wasm)]),
        module_cache: Some(Path::new(env!("CARGO_TARGET_TMPDIR")).join("addon-modules")),
    })
    .unwrap();
    rt.bind_app(APP, "org").unwrap();
    rt.set_policy(
        APP,
        &lacho_runtime::AppLimits {
            http: lacho_runtime::limits::HttpLimits {
                timeout: Some("120s".into()),
                ..Default::default()
            },
            addons: Some(vec![lacho_runtime::AddonSpec::new("sqlite")]),
            ..Default::default()
        },
    )
    .unwrap();
    rt.deploy(APP, "d1", stage, &lacho_runtime::DeployOptions::default())
        .unwrap();
    let get = |path: &str| {
        let (status, body) = hit(&rt, APP, "GET", path, &[], b"");
        assert_eq!(status, 200, "{path}: {body}");
        body
    };
    // A slow read on its own thread; when it answered, and what.
    let slow = || {
        let rt = rt.clone();
        std::thread::spawn(move || {
            let (status, body) = hit(&rt, APP, "GET", "/slow", &[], b"");
            (status, body, std::time::Instant::now())
        })
    };
    // Quick reads and a write while `running` slow reads are in flight: each
    // must answer before any of them does.
    let quick_while = |running: Vec<std::thread::JoinHandle<(u16, String, std::time::Instant)>>, rows: u64| {
        std::thread::sleep(std::time::Duration::from_millis(150));
        assert_eq!(get("/count"), rows.to_string());
        assert_eq!(get("/write"), (rows + 1).to_string(), "a write while a slow read runs");
        assert_eq!(get("/count"), (rows + 1).to_string(), "the write is visible to the next read");
        let quick_done = std::time::Instant::now();
        for handle in running {
            let (status, body, slow_done) = handle.join().unwrap();
            assert_eq!(status, 200, "{body}");
            assert_eq!(body, "4000000", "the slow read's own answer");
            assert!(
                quick_done < slow_done,
                "quick queries waited for the slow one ({:?} after it)",
                quick_done.duration_since(slow_done)
            );
        }
    };

    assert_eq!(get("/seed"), "3");
    quick_while(vec![slow()], 3);
    // Two slow reads at once.
    quick_while(vec![slow(), slow()], 4);
    // A transaction's statements see each other, whatever else runs.
    let running = slow();
    std::thread::sleep(std::time::Duration::from_millis(150));
    assert_eq!(get("/txn"), "6,5", "inside the transaction, then after its rollback");
    assert_eq!(get("/rowid"), "6", "last_insert_rowid of the connection that wrote");
    assert_eq!(running.join().unwrap().1, "4000000");

    // The same after a memory image (the reader threads come back with it).
    rt.sleep(APP);
    let (status, body) = hit(&rt, APP, "GET", "/count", &[], b"");
    assert_eq!((status, body.as_str()), (200, "6"));
    quick_while(vec![slow(), slow()], 6);

    // And after a cold boot from the files.
    rt.reload(APP);
    assert_eq!(get("/count"), "7");
    quick_while(vec![slow()], 7);

    rt.shutdown();
    let _ = std::fs::remove_dir_all(root);
}

const SQLITE_MANY_CARGO: &str = r#"
[package]
name = "sqlite-many-app"
version = "0.1.0"
edition = "2021"

[dependencies]
rusqlite = { version = "0.32", features = ["bundled"] }
tokio = { version = "1", features = ["macros", "net", "rt", "rt-multi-thread", "io-util"] }
"#;

const SQLITE_MANY_MAIN: &str = r#"
use tokio::io::{AsyncReadExt, AsyncWriteExt};

#[tokio::main]
async fn main() {
    let listener = tokio::net::TcpListener::bind("0.0.0.0:3000").await.unwrap();
    loop {
        let (mut sock, _) = listener.accept().await.unwrap();
        tokio::spawn(async move {
            let mut buf = vec![0u8; 64 * 1024];
            let n = sock.read(&mut buf).await.unwrap_or(0);
            let head = String::from_utf8_lossy(&buf[..n]).into_owned();
            let path = head.split_whitespace().nth(1).unwrap_or("/").to_string();
            let body = route(&path).unwrap_or_else(|e| format!("sqlite: {e}"));
            let resp = format!(
                "HTTP/1.1 200 OK\r\ncontent-type: text/plain\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = sock.write_all(resp.as_bytes()).await;
        });
    }
}

fn count(conn: &rusqlite::Connection) -> rusqlite::Result<i64> {
    conn.query_row("SELECT count(*) FROM notes", [], |row| row.get(0))
}

fn route(path: &str) -> rusqlite::Result<String> {
    let conn = rusqlite::Connection::open("app.db")?;
    match path {
        "/seed" => {
            conn.execute("CREATE TABLE IF NOT EXISTS notes (id INTEGER PRIMARY KEY, body TEXT)", [])?;
            for body in ["one", "two", "three"] {
                conn.execute("INSERT INTO notes (body) VALUES (?1)", [body])?;
            }
            count(&conn).map(|n| n.to_string())
        }
        // Four million rows through a recursive query: seconds, not milliseconds.
        "/slow" => conn
            .query_row(
                "WITH RECURSIVE c(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM c WHERE x < 4000000) SELECT count(*) FROM c",
                [],
                |row| row.get::<_, i64>(0),
            )
            .map(|n| n.to_string()),
        "/count" => count(&conn).map(|n| n.to_string()),
        "/write" => {
            conn.execute("INSERT INTO notes (body) VALUES ('more')", [])?;
            count(&conn).map(|n| n.to_string())
        }
        "/txn" => {
            conn.execute_batch("BEGIN")?;
            conn.execute("INSERT INTO notes (body) VALUES ('undone')", [])?;
            let inside = count(&conn)?;
            conn.execute_batch("ROLLBACK")?;
            Ok(format!("{inside},{}", count(&conn)?))
        }
        "/rowid" => {
            conn.execute("INSERT INTO notes (body) VALUES ('last')", [])?;
            conn.query_row("SELECT last_insert_rowid()", [], |row| row.get::<_, i64>(0))
                .map(|n| n.to_string())
        }
        _ => Ok("?".into()),
    }
}
"#;

/// Diesel's sqlite backend uses the same libsqlite3-sys replacement.
#[tokio::test]
async fn diesel_reaches_the_sqlite_addon() {
    let root = tmp("diesel-app");
    write(
        &root,
        &[("Cargo.toml", DIESEL_CARGO), ("src/main.rs", DIESEL_MAIN)],
    );
    let stage = build_guest(&root, "diesel").await;
    let stage2 = stage.clone();
    tokio::task::spawn_blocking(move || run_sqlite_app(&stage2, "diesel", "from-diesel"))
        .await
        .unwrap();
    let _ = std::fs::remove_dir_all(&stage);
}

fn run_sqlite_app(stage: &Path, app: &str, expect: &str) {
    let wasm = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../.toolchain/lacho-sqlite.wasm");
    assert!(wasm.is_file(), "missing {}", wasm.display());
    let root = tmp(&format!("{app}-run"));
    let rt = lacho_runtime::Runtime::new(lacho_runtime::RuntimeConfig {
        data_root: root.join("data"),
        max_instances: 4,
        warm_max: 4,
        host_memory_bytes: None,
        defaults: lacho_runtime::EffectiveLimits::builtin_defaults(),
        egress: lacho_runtime::EgressConfig::default(),
        addon_wasm: HashMap::from([("sqlite".into(), wasm)]),
        module_cache: Some(Path::new(env!("CARGO_TARGET_TMPDIR")).join("addon-modules")),
    })
    .unwrap();
    rt.bind_app(app, "org").unwrap();
    rt.deploy(app, "d1", stage, &lacho_runtime::DeployOptions::default())
        .unwrap();
    rt.set_policy(
        app,
        &lacho_runtime::AppLimits {
            http: lacho_runtime::limits::HttpLimits {
                timeout: Some("60s".into()),
                ..Default::default()
            },
            addons: Some(vec![lacho_runtime::AddonSpec::new("sqlite")]),
            ..Default::default()
        },
    )
    .unwrap();

    let (status, body) = hit(&rt, app, "GET", "/", &[], b"");
    assert_eq!(status, 200, "{body}");
    assert_eq!(body, expect, "{body}");

    let (status, again) = hit(&rt, app, "GET", "/again", &[], b"");
    assert_eq!(status, 200, "{again}");
    assert_eq!(again, expect, "{again}");

    rt.shutdown();
    let _ = std::fs::remove_dir_all(root);
}

const DIESEL_CARGO: &str = r#"
[package]
name = "diesel-app"
version = "0.1.0"
edition = "2021"

[dependencies]
diesel = { version = "2.2", features = ["sqlite"] }
tokio = { version = "1", features = ["macros", "net", "rt", "rt-multi-thread", "io-util"] }
"#;

const DIESEL_MAIN: &str = r#"
use diesel::prelude::*;
use diesel::sql_query;
use diesel::sql_types::Text;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

#[derive(QueryableByName)]
struct Note {
    #[diesel(sql_type = Text)]
    body: String,
}

#[tokio::main]
async fn main() {
    let listener = tokio::net::TcpListener::bind("0.0.0.0:3000").await.unwrap();
    loop {
        let (mut sock, _) = listener.accept().await.unwrap();
        let req = read_path(&mut sock).await;
        let body = match req.as_deref() {
            Ok("/again") => note(false),
            Ok(_) => note(true),
            Err(e) => e.clone(),
        };
        let resp = format!(
            "HTTP/1.1 200 OK\r\ncontent-type: text/plain\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
            body.len()
        );
        sock.write_all(resp.as_bytes()).await.unwrap();
        sock.flush().await.unwrap();
    }
}

async fn read_path(sock: &mut tokio::net::TcpStream) -> Result<String, String> {
    let mut buf = vec![0u8; 64 * 1024];
    let n = sock.read(&mut buf).await.map_err(|e| e.to_string())?;
    buf.truncate(n);
    let head = std::str::from_utf8(&buf).map_err(|e| e.to_string())?;
    let target = head.split_whitespace().nth(1).ok_or("no path")?;
    Ok(target.split('?').next().unwrap_or("/").to_string())
}

fn note(insert: bool) -> String {
    match row(insert) {
        Ok(body) => body,
        Err(e) => format!("sqlite: {e}"),
    }
}

fn row(insert: bool) -> Result<String, String> {
    let mut conn = SqliteConnection::establish(":memory:").map_err(|e| e.to_string())?;
    sql_query("CREATE TABLE IF NOT EXISTS notes (body TEXT)")
        .execute(&mut conn)
        .map_err(|e| e.to_string())?;
    if insert {
        sql_query("INSERT INTO notes (body) VALUES (?)")
            .bind::<Text, _>("from-diesel")
            .execute(&mut conn)
            .map_err(|e| e.to_string())?;
    }
    let note: Note = sql_query("SELECT body FROM notes")
        .get_result(&mut conn)
        .map_err(|e| e.to_string())?;
    Ok(note.body)
}
"#;

/// sqlx runs SQLite on a worker thread and talks to it through the same
/// libsqlite3-sys replacement.
#[tokio::test]
async fn sqlx_reaches_the_sqlite_addon() {
    let root = tmp("sqlx-app");
    write(
        &root,
        &[("Cargo.toml", SQLX_CARGO), ("src/main.rs", SQLX_MAIN)],
    );
    let stage = build_guest(&root, "sqlx").await;
    let stage2 = stage.clone();
    tokio::task::spawn_blocking(move || run_sqlite_app(&stage2, "sqlx", "from-sqlx"))
        .await
        .unwrap();
    let _ = std::fs::remove_dir_all(&stage);
}

const SQLX_CARGO: &str = r#"
[package]
name = "sqlx-app"
version = "0.1.0"
edition = "2021"

[dependencies]
sqlx = { version = "0.8", default-features = false, features = ["runtime-tokio", "sqlite"] }
tokio = { version = "1", features = ["macros", "net", "rt", "rt-multi-thread", "io-util"] }
"#;

const SQLX_MAIN: &str = r#"
use sqlx::Connection;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

#[tokio::main]
async fn main() {
    let listener = tokio::net::TcpListener::bind("0.0.0.0:3000").await.unwrap();
    loop {
        let (mut sock, _) = listener.accept().await.unwrap();
        let req = read_path(&mut sock).await;
        let body = match req.as_deref() {
            Ok("/again") => note(false).await,
            Ok(_) => note(true).await,
            Err(e) => e.clone(),
        };
        let resp = format!(
            "HTTP/1.1 200 OK\r\ncontent-type: text/plain\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
            body.len()
        );
        sock.write_all(resp.as_bytes()).await.unwrap();
        sock.flush().await.unwrap();
    }
}

async fn read_path(sock: &mut tokio::net::TcpStream) -> Result<String, String> {
    let mut buf = vec![0u8; 64 * 1024];
    let n = sock.read(&mut buf).await.map_err(|e| e.to_string())?;
    buf.truncate(n);
    let head = std::str::from_utf8(&buf).map_err(|e| e.to_string())?;
    let target = head.split_whitespace().nth(1).ok_or("no path")?;
    Ok(target.split('?').next().unwrap_or("/").to_string())
}

async fn note(insert: bool) -> String {
    match row(insert).await {
        Ok(body) => body,
        Err(e) => format!("sqlite: {e}"),
    }
}

async fn row(insert: bool) -> Result<String, String> {
    let mut conn = sqlx::sqlite::SqliteConnection::connect("sqlite::memory:")
        .await
        .map_err(|e| e.to_string())?;
    sqlx::query("CREATE TABLE IF NOT EXISTS notes (body TEXT)")
        .execute(&mut conn)
        .await
        .map_err(|e| e.to_string())?;
    if insert {
        sqlx::query("INSERT INTO notes (body) VALUES (?1)")
            .bind("from-sqlx")
            .execute(&mut conn)
            .await
            .map_err(|e| e.to_string())?;
    }
    let (body,): (String,) = sqlx::query_as("SELECT body FROM notes")
        .fetch_one(&mut conn)
        .await
        .map_err(|e| e.to_string())?;
    Ok(body)
}
"#;

/// getrandom 0.2 and 0.3 do not support this target. The build replaces
/// them; 0.4 already imports the same host random interface.
#[tokio::test]
async fn getrandom_comes_from_the_host() {
    let root = tmp("random-app");
    write(
        &root,
        &[("Cargo.toml", RANDOM_CARGO), ("src/main.rs", RANDOM_MAIN)],
    );
    let stage = build_guest(&root, "random").await;
    let stage2 = stage.clone();
    let body = tokio::task::spawn_blocking(move || run_plain(&stage2, "random"))
        .await
        .unwrap();
    let lines: Vec<&str> = body.lines().collect();
    assert_eq!(lines.len(), 3, "{body}");
    for line in &lines {
        assert_eq!(line.len(), 16, "{body}");
        assert_ne!(*line, "0000000000000000", "{body}");
    }
    assert_ne!(lines[0], lines[1], "{body}");
    let _ = std::fs::remove_dir_all(&stage);
}

fn run_plain(stage: &Path, app: &str) -> String {
    let root = tmp(&format!("{app}-run"));
    let rt = lacho_runtime::Runtime::new(lacho_runtime::RuntimeConfig {
        data_root: root.join("data"),
        max_instances: 4,
        warm_max: 4,
        host_memory_bytes: None,
        defaults: lacho_runtime::EffectiveLimits::builtin_defaults(),
        egress: lacho_runtime::EgressConfig::default(),
        addon_wasm: HashMap::new(),
        module_cache: Some(Path::new(env!("CARGO_TARGET_TMPDIR")).join("addon-modules")),
    })
    .unwrap();
    rt.bind_app(app, "org").unwrap();
    rt.deploy(app, "d1", stage, &lacho_runtime::DeployOptions::default())
        .unwrap();
    rt.set_policy(
        app,
        &lacho_runtime::AppLimits {
            http: lacho_runtime::limits::HttpLimits {
                timeout: Some("60s".into()),
                ..Default::default()
            },
            ..Default::default()
        },
    )
    .unwrap();
    let (status, body) = hit(&rt, app, "GET", "/", &[], b"");
    assert_eq!(status, 200, "{body}");
    rt.shutdown();
    let _ = std::fs::remove_dir_all(root);
    body
}

const RANDOM_CARGO: &str = r#"
[package]
name = "random-app"
version = "0.1.0"
edition = "2021"

[dependencies]
getrandom02 = { package = "getrandom", version = "0.2.17" }
getrandom03 = { package = "getrandom", version = "0.3.4", features = ["std"] }
getrandom04 = { package = "getrandom", version = "0.4.3" }
tokio = { version = "1", features = ["macros", "net", "rt", "rt-multi-thread", "io-util"] }
"#;

const RANDOM_MAIN: &str = r#"
use tokio::io::{AsyncReadExt, AsyncWriteExt};

#[tokio::main]
async fn main() {
    let listener = tokio::net::TcpListener::bind("0.0.0.0:3000").await.unwrap();
    loop {
        let (mut sock, _) = listener.accept().await.unwrap();
        let mut buf = vec![0u8; 64 * 1024];
        let _ = sock.read(&mut buf).await;
        let body = sample();
        let resp = format!(
            "HTTP/1.1 200 OK\r\ncontent-type: text/plain\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
            body.len()
        );
        sock.write_all(resp.as_bytes()).await.unwrap();
    }
}

fn sample() -> String {
    let mut a = [0u8; 8];
    let mut b = [0u8; 8];
    let mut c = [0u8; 8];
    getrandom02::getrandom(&mut a).unwrap();
    getrandom03::fill(&mut b).unwrap();
    getrandom04::fill(&mut c).unwrap();
    format!("{}\n{}\n{}", hex(&a), hex(&b), hex(&c))
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}
"#;

/// One wasm, full idle cycle for a normal Rust program: SQLite (rusqlite),
/// Postgres and Valkey (plain sockets) are linked into its module. It writes
/// to all three, sleeps (memory image), wakes hot with its data, keeps
/// writing, sleeps again, then reloads (no image) and boots cold from files.
#[tokio::test]
async fn a_merged_rust_app_sleeps_wakes_and_reloads_with_all_addons() {
    let root = tmp("idle-rust-app");
    write(&root, &[("Cargo.toml", IDLE_CARGO), ("src/main.rs", IDLE_MAIN)]);
    let stage = build_guest(&root, "idle-rust").await;
    tokio::task::spawn_blocking(move || run_idle_rust(&stage))
        .await
        .unwrap();
}

fn run_idle_rust(stage: &Path) {
    let toolchain = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../.toolchain");
    let addons: HashMap<String, PathBuf> = ["sqlite", "valkey", "postgres"]
        .into_iter()
        .map(|k| (k.to_string(), toolchain.join(format!("lacho-{k}.wasm"))))
        .collect();
    let root = tmp("idle-rust-run");
    let rt = lacho_runtime::Runtime::new(lacho_runtime::RuntimeConfig {
        data_root: root.join("data"),
        max_instances: 2,
        warm_max: 2,
        host_memory_bytes: None,
        defaults: lacho_runtime::EffectiveLimits::builtin_defaults(),
        egress: lacho_runtime::EgressConfig::default(),
        addon_wasm: addons,
        module_cache: Some(Path::new(env!("CARGO_TARGET_TMPDIR")).join("addon-modules")),
    })
    .unwrap();
    rt.bind_app("idle-rust", "org").unwrap();
    rt.set_policy(
        "idle-rust",
        &lacho_runtime::AppLimits {
            http: lacho_runtime::limits::HttpLimits {
                timeout: Some("120s".into()),
                ..Default::default()
            },
            addons: Some(
                ["sqlite", "valkey", "postgres"]
                    .into_iter()
                    .map(lacho_runtime::AddonSpec::new)
                    .collect(),
            ),
            ..Default::default()
        },
    )
    .unwrap();
    rt.deploy("idle-rust", "d1", stage, &lacho_runtime::DeployOptions::default())
        .unwrap();
    // One wasm: the deployed module carries all three engines' entry points.
    let deployed = std::fs::read(root.join("data/org/idle-rust/current/guest.wasm")).unwrap();
    for marker in ["__lacho_init_memory", "pg:pgl_initdb", "sqlite:lacho_addon_call", "valkey:lacho_addon_call"] {
        assert!(
            deployed.windows(marker.len()).any(|w| w == marker.as_bytes()),
            "{marker} is not linked into the guest"
        );
    }
    let serve = |method: &str, path: &str, body: &str| -> (u16, String, bool) {
        let reply = rt
            .serve(
                "idle-rust",
                lacho_runtime::Request {
                    method: method.into(),
                    path: path.into(),
                    query: String::new(),
                    headers: vec![
                        ("host".into(), "idle-rust.test".into()),
                        ("content-length".into(), body.len().to_string()),
                    ],
                    body: body.as_bytes().to_vec(),
                },
            )
            .unwrap_or_else(|e| panic!("{method} {path}: {e}"));
        (reply.status, String::from_utf8_lossy(&reply.body).into_owned(), reply.meta.cold)
    };
    let state = || (serve("GET", "/sql", "").1, serve("GET", "/pg", "").1, serve("GET", "/kv", "").1);

    // Hot: write to all three engines.
    assert_eq!(serve("POST", "/sql", "sql-one").1, "ok");
    assert_eq!(serve("POST", "/pg", "pg-one").1, "1");
    assert_eq!(serve("POST", "/kv", "blue").1, "1");
    assert_eq!(state(), ("sql-one".into(), "pg-one".into(), "blue".into()));

    // Idle: one memory image for the program and its engines. Wake restores it.
    rt.sleep("idle-rust");
    let (status, body, cold) = serve("GET", "/pg", "");
    assert!(cold, "sleep must drop the warm slot");
    assert_eq!((status, body.as_str()), (200, "pg-one"), "postgres after wake");
    assert_eq!(state(), ("sql-one".into(), "pg-one".into(), "blue".into()), "after wake");

    // Keep writing after the wake, then chain another image.
    assert_eq!(serve("POST", "/sql", "sql-two").1, "ok");
    assert_eq!(serve("POST", "/pg", "pg-two").1, "2");
    assert_eq!(serve("POST", "/kv", "red").1, "2");
    rt.sleep("idle-rust");
    let want = ("sql-one,sql-two".to_string(), "pg-one,pg-two".to_string(), "red".to_string());
    assert_eq!(state(), want, "second wake");
    for _ in 0..20 {
        // Many pause/resume cycles must not exhaust the stack.
        rt.sleep("idle-rust");
        assert_eq!(serve("GET", "/kv", "").1, "red");
    }

    // Reload: no image, cold boot from the engines' files.
    rt.reload("idle-rust");
    let (_, _, cold) = serve("GET", "/sql", "");
    assert!(cold, "reload boots fresh");
    assert_eq!(state(), want, "files after reload");
    assert_eq!(serve("POST", "/pg", "pg-three").1, "3");
    rt.shutdown();
    let _ = std::fs::remove_dir_all(root);
}

/// Tokio's timers keep time, and keep it across a sleep. `interval` ticks
/// on its period; a sleep counts from when it was made. A program with a
/// ticker and a long timer waiting still goes to sleep with its memory; when
/// it wakes, its clock has not gone back, the ticker ticks on, and the time
/// it was asleep was not counted.
#[tokio::test]
async fn tokio_timers_keep_time_and_go_on_after_a_wake() {
    let root = tmp("timers-app");
    write(&root, &[("Cargo.toml", TIMERS_CARGO), ("src/main.rs", TIMERS_MAIN)]);
    let stage = build_guest(&root, "timers").await;
    let stage2 = stage.clone();
    tokio::task::spawn_blocking(move || run_timers(&stage2)).await.unwrap();
    let _ = std::fs::remove_dir_all(&stage);
}

fn run_timers(stage: &Path) {
    let app = "timers";
    let root = tmp("timers-run");
    let rt = lacho_runtime::Runtime::new(lacho_runtime::RuntimeConfig {
        data_root: root.join("data"),
        max_instances: 4,
        warm_max: 4,
        host_memory_bytes: None,
        defaults: lacho_runtime::EffectiveLimits::builtin_defaults(),
        egress: lacho_runtime::EgressConfig::default(),
        addon_wasm: HashMap::new(),
        module_cache: None,
    })
    .unwrap();
    rt.bind_app(app, "org").unwrap();
    rt.deploy(app, "d1", stage, &lacho_runtime::DeployOptions::default())
        .unwrap();
    let get = |path: &str| {
        let (status, body) = hit(&rt, app, "GET", path, &[], b"");
        assert_eq!(status, 200, "{path}: {body}");
        body
    };
    let numbers = |path: &str| -> Vec<u64> {
        let body = get(path);
        body.split(' ')
            .map(|n| n.parse().unwrap_or_else(|_| panic!("{path}: {body}")))
            .collect()
    };
    // Never early; the upper bounds leave room for a busy machine.
    let timers_keep_time = |when: &str| {
        let t = numbers("/ticks");
        assert!(t[0] < 80, "{when}: the first tick is at once, not after {} ms", t[0]);
        assert!((500..1200).contains(&t[1]), "{when}: five 100 ms ticks took {} ms", t[1]);
        let late = numbers("/late")[0];
        assert!((300..480).contains(&late), "{when}: a 300 ms sleep made 200 ms before it was awaited ended at {late} ms");
        let at = numbers("/at")[0];
        assert!((200..500).contains(&at), "{when}: an interval starting in 200 ms first ticked at {at} ms");
        let skip = numbers("/skip");
        assert!((250..320).contains(&skip[0]), "{when}: a missed tick came at {} ms, not at once", skip[0]);
        assert!((300..500).contains(&skip[1]), "{when}: the tick after a missed one came at {} ms, not on the period", skip[1]);
        let out = numbers("/timeout")[0];
        assert!((100..400).contains(&out), "{when}: a 100 ms timeout fired at {out} ms");
    };
    timers_keep_time("at first");

    for wake in 1..=3 {
        // Up for a while, so that a clock starting again from zero shows.
        std::thread::sleep(std::time::Duration::from_millis(1200));
        let before = numbers("/state");
        let asked = std::time::Instant::now();
        rt.sleep(app);
        let going = asked.elapsed();
        // Asleep: none of this time is the program's.
        std::thread::sleep(std::time::Duration::from_millis(2000));
        let after = numbers("/state");
        assert_eq!(
            after[0],
            before[0] + 1,
            "wake {wake}: the program started again instead of waking with its memory"
        );
        assert!(
            after[2] >= before[2],
            "wake {wake}: the program's clock went back, from {} to {} ms",
            before[2],
            after[2]
        );
        let passed = after[2] - before[2];
        let most = going.as_millis() as u64 + 1000;
        assert!(passed < most, "wake {wake}: {passed} ms passed on the program's clock across a sleep; the time asleep was counted");
        assert!(
            after[1] <= before[1] + most / 100 + 2,
            "wake {wake}: the ticker made up for the time asleep, {} ticks at once",
            after[1] - before[1]
        );
        // Awake again: the ticker ticks on.
        std::thread::sleep(std::time::Duration::from_millis(700));
        let later = numbers("/state");
        let ticks = later[1] - after[1];
        assert!((4..=12).contains(&ticks), "wake {wake}: {ticks} ticks in 700 ms after the wake");
        timers_keep_time(&format!("after wake {wake}"));
    }
    rt.shutdown();
    let _ = std::fs::remove_dir_all(root);
}

const TIMERS_CARGO: &str = r#"
[package]
name = "timers-app"
version = "0.1.0"
edition = "2021"

[dependencies]
tokio = { version = "1", features = ["macros", "net", "rt", "rt-multi-thread", "io-util", "sync", "time"] }
"#;

const TIMERS_MAIN: &str = r#"
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::time::MissedTickBehavior;

static HITS: AtomicU64 = AtomicU64::new(0);
static TICKS: AtomicU64 = AtomicU64::new(0);
static STARTED: OnceLock<Instant> = OnceLock::new();

#[tokio::main]
async fn main() {
    STARTED.get_or_init(Instant::now);
    // The program's own ticker.
    tokio::spawn(async {
        let mut every = tokio::time::interval(Duration::from_millis(100));
        loop {
            every.tick().await;
            TICKS.fetch_add(1, Ordering::Relaxed);
        }
    });
    // A long timer, still waiting whenever the app goes to sleep.
    tokio::spawn(async {
        loop {
            tokio::time::sleep(Duration::from_secs(600)).await;
        }
    });
    let listener = tokio::net::TcpListener::bind("0.0.0.0:3000").await.unwrap();
    loop {
        let (mut sock, _) = listener.accept().await.unwrap();
        tokio::spawn(async move {
            let mut buf = vec![0u8; 64 * 1024];
            let n = sock.read(&mut buf).await.unwrap_or(0);
            let head = String::from_utf8_lossy(&buf[..n]).into_owned();
            let path = head.split_whitespace().nth(1).unwrap_or("/").to_string();
            let body = route(&path).await;
            let resp = format!(
                "HTTP/1.1 200 OK\r\ncontent-type: text/plain\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = sock.write_all(resp.as_bytes()).await;
        });
    }
}

async fn route(path: &str) -> String {
    let t = Instant::now();
    let ms = |t: Instant| t.elapsed().as_millis();
    match path {
        // Requests so far, ticks so far, milliseconds since the start.
        "/state" => format!(
            "{} {} {}",
            HITS.fetch_add(1, Ordering::Relaxed) + 1,
            TICKS.load(Ordering::Relaxed),
            ms(*STARTED.get().unwrap())
        ),
        "/ticks" => {
            let mut every = tokio::time::interval(Duration::from_millis(100));
            every.tick().await;
            let first = ms(t);
            for _ in 0..5 {
                every.tick().await;
            }
            format!("{first} {}", ms(t))
        }
        "/late" => {
            let nap = tokio::time::sleep(Duration::from_millis(300));
            tokio::time::sleep(Duration::from_millis(200)).await;
            nap.await;
            ms(t).to_string()
        }
        "/at" => {
            let start = tokio::time::Instant::now() + Duration::from_millis(200);
            let mut every = tokio::time::interval_at(start, Duration::from_millis(100));
            every.tick().await;
            ms(t).to_string()
        }
        "/skip" => {
            let mut every = tokio::time::interval(Duration::from_millis(100));
            every.set_missed_tick_behavior(MissedTickBehavior::Skip);
            every.tick().await;
            tokio::time::sleep(Duration::from_millis(250)).await;
            every.tick().await;
            let missed = ms(t);
            every.tick().await;
            format!("{missed} {}", ms(t))
        }
        "/timeout" => {
            let waited = tokio::time::timeout(Duration::from_millis(100), std::future::pending::<()>()).await;
            assert!(waited.is_err());
            ms(t).to_string()
        }
        _ => "hello".into(),
    }
}
"#;

/// A Rust program's own thread sleeps and wakes with it. The worker counts
/// in a local, so only its frames hold the count: it goes on across memory
/// images only if the thread was unwound into the image and rewound on wake.
/// A cold boot would answer 1 again; a lost thread would never answer.
#[tokio::test]
async fn a_parked_rust_thread_sleeps_and_wakes_with_its_app() {
    let root = tmp("thread-idle-app");
    write(&root, &[("Cargo.toml", THREAD_IDLE_CARGO), ("src/main.rs", THREAD_IDLE_MAIN)]);
    let stage = build_guest(&root, "thread-idle").await;
    tokio::task::spawn_blocking(move || {
        let run = tmp("thread-idle-run");
        let rt = lacho_runtime::Runtime::new(lacho_runtime::RuntimeConfig {
            data_root: run.join("data"),
            max_instances: 2,
            warm_max: 2,
            host_memory_bytes: None,
            defaults: lacho_runtime::EffectiveLimits::builtin_defaults(),
            egress: lacho_runtime::EgressConfig::default(),
            addon_wasm: HashMap::new(),
            module_cache: None,
        })
        .unwrap();
        rt.bind_app("thread-idle", "org").unwrap();
        rt.deploy("thread-idle", "d1", &stage, &lacho_runtime::DeployOptions::default())
            .unwrap();
        let hit = || {
            let reply = rt
                .serve(
                    "thread-idle",
                    lacho_runtime::Request {
                        method: "GET".into(),
                        path: "/".into(),
                        query: String::new(),
                        headers: vec![("host".into(), "thread-idle.test".into())],
                        body: vec![],
                    },
                )
                .unwrap_or_else(|e| panic!("GET /: {e}"));
            (String::from_utf8_lossy(&reply.body).into_owned(), reply.meta.cold)
        };
        assert_eq!(hit().0, "1");
        assert_eq!(hit().0, "2");
        for n in 3..9 {
            rt.sleep("thread-idle");
            let (body, cold) = hit();
            assert!(cold, "sleep must drop the warm slot");
            assert_eq!(body, n.to_string(), "the worker thread's count after wake {}", n - 2);
        }
        rt.shutdown();
        let _ = std::fs::remove_dir_all(run);
    })
    .await
    .unwrap();
}

/// An app's threads share one file table, as a process's do. A file the
/// worker opens is seeked, read, cut and closed on main; both threads open
/// files at once without their fd numbers mixing; a directory listing moves
/// between threads; a file the worker keeps open still works after the app
/// slept and woke.
#[tokio::test]
async fn rust_threads_share_one_file_table() {
    let root = tmp("thread-files-app");
    write(&root, &[("Cargo.toml", THREAD_FILES_CARGO), ("src/main.rs", THREAD_FILES_MAIN)]);
    let stage = build_guest(&root, "thread-files").await;
    tokio::task::spawn_blocking(move || {
        let run = tmp("thread-files-run");
        let rt = lacho_runtime::Runtime::new(lacho_runtime::RuntimeConfig {
            data_root: run.join("data"),
            max_instances: 2,
            warm_max: 2,
            host_memory_bytes: None,
            defaults: lacho_runtime::EffectiveLimits::builtin_defaults(),
            egress: lacho_runtime::EgressConfig::default(),
            addon_wasm: HashMap::new(),
            module_cache: None,
        })
        .unwrap();
        rt.bind_app("thread-files", "org").unwrap();
        rt.deploy("thread-files", "d1", &stage, &lacho_runtime::DeployOptions::default())
            .unwrap();
        let hit = |path: &str| {
            let reply = rt
                .serve(
                    "thread-files",
                    lacho_runtime::Request {
                        method: "GET".into(),
                        path: path.into(),
                        query: String::new(),
                        headers: vec![("host".into(), "thread-files.test".into())],
                        body: vec![],
                    },
                )
                .unwrap_or_else(|e| panic!("GET {path}: {e}"));
            (String::from_utf8_lossy(&reply.body).into_owned(), reply.meta.cold)
        };
        assert_eq!(hit("/").0, "made by the worker|made|0|one,two");
        assert_eq!(hit("/kept").0, "kept by the worker");
        for _ in 0..2 {
            rt.sleep("thread-files");
            let (body, cold) = hit("/kept");
            assert!(cold, "sleep must drop the warm slot");
            assert_eq!(body, "kept by the worker", "the worker's open file after wake");
        }
        rt.shutdown();
        let _ = std::fs::remove_dir_all(run);
    })
    .await
    .unwrap();
}

const THREAD_FILES_CARGO: &str = r#"
[package]
name = "thread-files-app"
version = "0.1.0"
edition = "2021"

[dependencies]
tokio = { version = "1", features = ["macros", "net", "rt", "io-util", "sync"] }
"#;

const THREAD_FILES_MAIN: &str = r#"
use std::io::{Read, Seek, SeekFrom, Write};
use std::sync::mpsc;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

fn shared_files() -> String {
    // A file the worker opens, used and closed here.
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let mut f = std::fs::OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(true)
            .open("from-worker.txt")
            .unwrap();
        f.write_all(b"made by the worker").unwrap();
        tx.send(f).unwrap();
    });
    let mut f = rx.recv().unwrap();
    f.seek(SeekFrom::Start(0)).unwrap();
    let mut got = String::new();
    f.read_to_string(&mut got).unwrap();
    f.set_len(4).unwrap();
    f.sync_all().unwrap();
    drop(f);
    let short = std::fs::read_to_string("from-worker.txt").unwrap();

    // Both threads open files at once.
    std::fs::write("a.txt", "aaaa").unwrap();
    std::fs::write("b.txt", "bbbb").unwrap();
    let worker = std::thread::spawn(|| {
        (0..300).filter(|_| std::fs::read_to_string("a.txt").unwrap() != "aaaa").count()
    });
    let mut bad = (0..300).filter(|_| std::fs::read_to_string("b.txt").unwrap() != "bbbb").count();
    bad += worker.join().unwrap();

    // A listing started on the worker, read here.
    std::fs::create_dir_all("dir").unwrap();
    std::fs::write("dir/one", "1").unwrap();
    std::fs::write("dir/two", "2").unwrap();
    let listing = std::thread::spawn(|| std::fs::read_dir("dir").unwrap()).join().unwrap();
    let mut names: Vec<String> = listing.map(|e| e.unwrap().file_name().into_string().unwrap()).collect();
    names.sort();
    format!("{got}|{short}|{bad}|{}", names.join(","))
}

#[tokio::main(flavor = "current_thread")]
async fn main() {
    // The worker opens its file once and keeps it.
    std::fs::write("kept.txt", "kept by the worker").unwrap();
    let (tx, rx) = mpsc::channel::<tokio::sync::oneshot::Sender<String>>();
    std::thread::spawn(move || {
        let mut f = std::fs::File::open("kept.txt").unwrap();
        while let Ok(reply) = rx.recv() {
            let mut s = String::new();
            let r = f.seek(SeekFrom::Start(0)).and_then(|_| f.read_to_string(&mut s));
            let _ = reply.send(match r {
                Ok(_) => s,
                Err(e) => format!("error: {e}"),
            });
        }
    });
    let listener = TcpListener::bind("0.0.0.0:8080").await.unwrap();
    loop {
        let (mut stream, _) = listener.accept().await.unwrap();
        let tx = tx.clone();
        tokio::spawn(async move {
            let mut buf = [0u8; 4096];
            let n = stream.read(&mut buf).await.unwrap_or(0);
            let head = String::from_utf8_lossy(&buf[..n]).into_owned();
            let body = if head.starts_with("GET /kept") {
                let (reply, answer) = tokio::sync::oneshot::channel();
                tx.send(reply).unwrap();
                answer.await.unwrap()
            } else {
                shared_files()
            };
            let response = format!(
                "HTTP/1.1 200 OK\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            let _ = stream.write_all(response.as_bytes()).await;
        });
    }
}
"#;

const THREAD_IDLE_CARGO: &str = r#"
[package]
name = "thread-idle-app"
version = "0.1.0"
edition = "2021"

[dependencies]
tokio = { version = "1", features = ["macros", "net", "rt", "io-util", "sync"] }
"#;

const THREAD_IDLE_MAIN: &str = r#"
use std::sync::mpsc;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

#[tokio::main(flavor = "current_thread")]
async fn main() {
    let (tx, rx) = mpsc::channel::<tokio::sync::oneshot::Sender<u64>>();
    std::thread::spawn(move || {
        let mut n = 0u64;
        while let Ok(reply) = rx.recv() {
            n += 1;
            let _ = reply.send(n);
        }
    });
    let listener = TcpListener::bind("0.0.0.0:8080").await.unwrap();
    loop {
        let (mut stream, _) = listener.accept().await.unwrap();
        let tx = tx.clone();
        tokio::spawn(async move {
            let mut buf = [0u8; 4096];
            let _ = stream.read(&mut buf).await;
            let (reply, answer) = tokio::sync::oneshot::channel();
            tx.send(reply).unwrap();
            let body = answer.await.unwrap().to_string();
            let response = format!(
                "HTTP/1.1 200 OK\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            let _ = stream.write_all(response.as_bytes()).await;
        });
    }
}
"#;

const IDLE_CARGO: &str = r#"
[package]
name = "idle-rust-app"
version = "0.1.0"
edition = "2021"

[dependencies]
rusqlite = { version = "0.32", features = ["bundled"] }
socket2 = "0.6"
tokio = { version = "1", features = ["macros", "net", "rt", "rt-multi-thread", "io-util"] }
"#;

const IDLE_MAIN: &str = r#"
use tokio::io::{AsyncReadExt, AsyncWriteExt};

#[tokio::main]
async fn main() {
    let listener = tokio::net::TcpListener::bind("0.0.0.0:3000").await.unwrap();
    loop {
        let (mut sock, _) = listener.accept().await.unwrap();
        let body = match read_http(&mut sock).await {
            Ok((method, path, body)) => route(&method, &path, &body),
            Err(e) => format!("bad request: {e}"),
        };
        let resp = format!(
            "HTTP/1.1 200 OK\r\ncontent-type: text/plain\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
            body.len()
        );
        sock.write_all(resp.as_bytes()).await.unwrap();
        sock.flush().await.unwrap();
    }
}

async fn read_http(sock: &mut tokio::net::TcpStream) -> Result<(String, String, String), String> {
    let mut buf = vec![0u8; 64 * 1024];
    let n = sock.read(&mut buf).await.map_err(|e| e.to_string())?;
    buf.truncate(n);
    let end = buf.windows(4).position(|w| w == b"\r\n\r\n").ok_or("no headers")?;
    let head = std::str::from_utf8(&buf[..end]).map_err(|e| e.to_string())?;
    let mut parts = head.split_whitespace();
    let method = parts.next().unwrap_or("GET").to_string();
    let path = parts.next().unwrap_or("/").split('?').next().unwrap_or("/").to_string();
    let body = String::from_utf8_lossy(&buf[end + 4..]).into_owned();
    Ok((method, path, body))
}

fn route(method: &str, path: &str, body: &str) -> String {
    let r = match (method, path) {
        ("POST", "/sql") => sql(|c| c.execute("INSERT INTO notes (body) VALUES (?1)", [body]).map(|_| "ok".to_string())),
        ("GET", "/sql") => sql(|c| {
            let mut st = c.prepare("SELECT body FROM notes ORDER BY rowid")?;
            let rows: Vec<String> = st.query_map([], |r| r.get(0))?.collect::<Result<_, _>>()?;
            Ok(rows.join(","))
        }),
        ("POST", "/pg") => {
            let _ = pg_rows("CREATE TABLE IF NOT EXISTS notes (id SERIAL PRIMARY KEY, body TEXT NOT NULL)");
            pg_rows(&format!("INSERT INTO notes (body) VALUES ('{}') RETURNING id", body.replace('\'', "''")))
        }
        ("GET", "/pg") => pg_rows("SELECT body FROM notes ORDER BY id"),
        ("POST", "/kv") => {
            let _ = talk(&resp(&["SET", "color", body]));
            let n = text(&talk(&resp(&["INCR", "writes"])));
            Ok(n.trim_start_matches(':').trim().to_string())
        }
        ("GET", "/kv") => {
            let got = text(&talk(&resp(&["GET", "color"])));
            Ok(got.lines().nth(1).unwrap_or("").to_string())
        }
        _ => Ok("hello".into()),
    };
    r.unwrap_or_else(|e| format!("error: {e}"))
}

fn sql(f: impl FnOnce(&rusqlite::Connection) -> rusqlite::Result<String>) -> Result<String, String> {
    let c = rusqlite::Connection::open("app.db").map_err(|e| e.to_string())?;
    c.execute("CREATE TABLE IF NOT EXISTS notes (body TEXT)", []).map_err(|e| e.to_string())?;
    f(&c).map_err(|e| e.to_string())
}

/// Simple query; the text of every DataRow's first column, joined by ",".
fn pg_rows(sql: &str) -> Result<String, String> {
    let mut q = sql.as_bytes().to_vec();
    q.push(0);
    let mut msg = vec![b'Q'];
    msg.extend_from_slice(&((4 + q.len()) as u32).to_be_bytes());
    msg.extend_from_slice(&q);
    let raw = talk(&msg);
    let mut rows = Vec::new();
    let mut i = 0;
    while i + 5 <= raw.len() {
        let tag = raw[i];
        let len = u32::from_be_bytes(raw[i + 1..i + 5].try_into().unwrap()) as usize;
        let body = raw.get(i + 5..i + 1 + len).ok_or("short reply")?;
        match tag {
            b'D' => {
                let n = u32::from_be_bytes(body[2..6].try_into().unwrap()) as usize;
                rows.push(String::from_utf8_lossy(&body[6..6 + n]).into_owned());
            }
            b'E' => return Err(String::from_utf8_lossy(body).into_owned()),
            _ => {}
        }
        i += 1 + len;
    }
    Ok(rows.join(","))
}

fn resp(args: &[&str]) -> Vec<u8> {
    let mut out = format!("*{}\r\n", args.len()).into_bytes();
    for a in args {
        out.extend_from_slice(format!("${}\r\n{a}\r\n", a.len()).as_bytes());
    }
    out
}

fn talk(bytes: &[u8]) -> Vec<u8> {
    let socket = match socket2::Socket::new(socket2::Domain::IPV4, socket2::Type::STREAM, Some(socket2::Protocol::TCP)) {
        Ok(s) => s,
        Err(e) => return format!("socket: {e}").into_bytes(),
    };
    let addr: std::net::SocketAddr = "127.0.0.1:5432".parse().unwrap();
    if let Err(e) = socket.connect(&addr.into()) {
        return format!("connect: {e}").into_bytes();
    }
    if let Err(e) = socket.send(bytes) {
        return format!("send: {e}").into_bytes();
    }
    let mut buf = [std::mem::MaybeUninit::<u8>::uninit(); 65536];
    match socket.recv(&mut buf) {
        Ok(n) => buf[..n].iter().map(|b| unsafe { b.assume_init() }).collect(),
        Err(e) => format!("recv: {e}").into_bytes(),
    }
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}
"#;

/// Nobody waits for a slow query: the app and its engines are one module on
/// several threads. While one request runs a multi-second Postgres query on
/// the Postgres thread, other requests (no database, or SQLite on its own
/// thread) answer right away.
#[tokio::test]
async fn a_slow_postgres_query_does_not_block_other_requests() {
    let root = tmp("slowpg-rust-app");
    write(&root, &[("Cargo.toml", SLOWPG_CARGO), ("src/main.rs", SLOWPG_MAIN)]);
    let stage = build_guest(&root, "slowpg-rust").await;
    tokio::task::spawn_blocking(move || run_slowpg(&stage)).await.unwrap();
}

fn run_slowpg(stage: &Path) {
    let toolchain = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../.toolchain");
    let addons: HashMap<String, PathBuf> = ["sqlite", "postgres"]
        .into_iter()
        .map(|k| (k.to_string(), toolchain.join(format!("lacho-{k}.wasm"))))
        .collect();
    let root = tmp("slowpg-rust-run");
    let rt = std::sync::Arc::new(
        lacho_runtime::Runtime::new(lacho_runtime::RuntimeConfig {
            data_root: root.join("data"),
            max_instances: 2,
            warm_max: 2,
            host_memory_bytes: None,
            defaults: lacho_runtime::EffectiveLimits::builtin_defaults(),
            egress: lacho_runtime::EgressConfig::default(),
            addon_wasm: addons,
            module_cache: Some(Path::new(env!("CARGO_TARGET_TMPDIR")).join("addon-modules")),
        })
        .unwrap(),
    );
    rt.bind_app("slowpg", "org").unwrap();
    rt.set_policy(
        "slowpg",
        &lacho_runtime::AppLimits {
            http: lacho_runtime::limits::HttpLimits {
                timeout: Some("120s".into()),
                ..Default::default()
            },
            addons: Some(["sqlite", "postgres"].into_iter().map(lacho_runtime::AddonSpec::new).collect()),
            ..Default::default()
        },
    )
    .unwrap();
    rt.deploy("slowpg", "d1", stage, &lacho_runtime::DeployOptions::default())
        .unwrap();
    let get = |rt: &lacho_runtime::Runtime, path: &str| -> (u16, String) {
        let reply = rt
            .serve(
                "slowpg",
                lacho_runtime::Request {
                    method: "GET".into(),
                    path: path.into(),
                    query: String::new(),
                    headers: vec![("host".into(), "slowpg.test".into())],
                    body: vec![],
                },
            )
            .unwrap_or_else(|e| panic!("GET {path}: {e}"));
        (reply.status, String::from_utf8_lossy(&reply.body).into_owned())
    };
    // Warm everything up.
    assert_eq!(get(&rt, "/fast").1, "fast");
    assert_eq!(get(&rt, "/pg1").1, "1");
    assert_eq!(get(&rt, "/sql").1, "1");

    let slow_rt = rt.clone();
    let slow = std::thread::spawn(move || {
        let t = std::time::Instant::now();
        let (status, body) = get(&slow_rt, "/slow");
        (status, body, t.elapsed())
    });
    std::thread::sleep(std::time::Duration::from_millis(300));
    let mut worst = std::time::Duration::ZERO;
    let mut answered = 0;
    while !slow.is_finished() && answered < 200 {
        for path in ["/fast", "/sql"] {
            let t = std::time::Instant::now();
            let (status, body) = get(&rt, path);
            let took = t.elapsed();
            eprintln!("  {path} took {took:?} (slow running: {})", !slow.is_finished());
            worst = worst.max(took);
            assert_eq!(status, 200, "{path}: {body}");
            answered += 1;
        }
    }
    let (status, body, slow_took) = slow.join().unwrap();
    assert_eq!(status, 200, "{body}");
    assert!(body.starts_with("count="), "{body}");
    eprintln!("/slow took {slow_took:?}; {answered} other requests meanwhile, worst {worst:?}");
    assert!(slow_took > std::time::Duration::from_secs(1), "the slow query was not slow ({slow_took:?})");
    assert!(answered >= 4, "other requests did not get through while /slow ran");
    assert!(worst < slow_took / 4, "a request waited {worst:?} behind a {slow_took:?} query");
    rt.shutdown();
    let _ = std::fs::remove_dir_all(root);
}

/// Postgres keeps a session per connection: an app's connections have
/// their own transactions, wait for each other's row locks without holding
/// anyone else up, are told about a deadlock, and keep all of it across
/// sleep and wake.
#[tokio::test]
async fn postgres_connections_have_their_own_transactions() {
    let root = tmp("pgconns-rust-app");
    write(&root, &[("Cargo.toml", PGCONNS_CARGO), ("src/main.rs", PGCONNS_MAIN)]);
    let stage = build_guest(&root, "pgconns-rust").await;
    tokio::task::spawn_blocking(move || run_pgconns(&stage)).await.unwrap();
}

fn run_pgconns(stage: &Path) {
    let toolchain = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../.toolchain");
    let addons: HashMap<String, PathBuf> =
        [("postgres".to_string(), toolchain.join("lacho-postgres.wasm"))].into_iter().collect();
    let root = tmp("pgconns-rust-run");
    let rt = std::sync::Arc::new(
        lacho_runtime::Runtime::new(lacho_runtime::RuntimeConfig {
            data_root: root.join("data"),
            max_instances: 2,
            warm_max: 2,
            host_memory_bytes: None,
            defaults: lacho_runtime::EffectiveLimits::builtin_defaults(),
            egress: lacho_runtime::EgressConfig::default(),
            addon_wasm: addons,
            module_cache: Some(Path::new(env!("CARGO_TARGET_TMPDIR")).join("addon-modules")),
        })
        .unwrap(),
    );
    rt.bind_app("pgconns", "org").unwrap();
    rt.set_policy(
        "pgconns",
        &lacho_runtime::AppLimits {
            http: lacho_runtime::limits::HttpLimits { timeout: Some("120s".into()), ..Default::default() },
            addons: Some(vec![lacho_runtime::AddonSpec::new("postgres")]),
            ..Default::default()
        },
    )
    .unwrap();
    rt.deploy("pgconns", "d1", stage, &lacho_runtime::DeployOptions::default()).unwrap();
    // `sql` on the app's connection `conn`: the first column of every row,
    // or `ERR <sqlstate>`.
    fn on(rt: &lacho_runtime::Runtime, conn: &str, sql: &str) -> String {
        let reply = rt
            .serve(
                "pgconns",
                lacho_runtime::Request {
                    method: "POST".into(),
                    path: format!("/c/{conn}"),
                    query: String::new(),
                    headers: vec![("host".into(), "pgconns.test".into())],
                    body: sql.as_bytes().to_vec(),
                },
            )
            .unwrap_or_else(|e| panic!("{conn}: {sql}: {e}"));
        assert_eq!(reply.status, 200, "{conn}: {sql}");
        String::from_utf8_lossy(&reply.body).into_owned()
    }
    let spawn = |conn: &'static str, sql: &'static str| {
        let rt = rt.clone();
        std::thread::spawn(move || on(&rt, conn, sql))
    };

    // A transaction per connection.
    assert_eq!(on(&rt, "a", "CREATE TABLE t (id int PRIMARY KEY, v int)"), "");
    assert_eq!(on(&rt, "a", "INSERT INTO t VALUES (1, 0), (2, 0)"), "");
    assert_eq!(on(&rt, "a", "BEGIN"), "");
    assert_eq!(on(&rt, "a", "INSERT INTO t VALUES (3, 0)"), "");
    assert_eq!(on(&rt, "b", "SELECT count(*) FROM t"), "2", "B must not be inside A's transaction");
    assert_eq!(on(&rt, "a", "SELECT count(*) FROM t"), "3");
    assert_eq!(on(&rt, "a", "COMMIT"), "");
    assert_eq!(on(&rt, "b", "SELECT count(*) FROM t"), "3");

    // B waits for a row A holds; C and A go on; B goes on when A commits.
    assert_eq!(on(&rt, "a", "BEGIN"), "");
    assert_eq!(on(&rt, "a", "UPDATE t SET v = 1 WHERE id = 1"), "");
    let waiting = spawn("b", "UPDATE t SET v = v + 10 WHERE id = 1 RETURNING v");
    std::thread::sleep(std::time::Duration::from_millis(500));
    assert!(!waiting.is_finished(), "B must wait for A's row lock");
    let began = std::time::Instant::now();
    assert_eq!(on(&rt, "c", "UPDATE t SET v = 5 WHERE id = 2 RETURNING v"), "5");
    assert_eq!(on(&rt, "a", "SELECT v FROM t WHERE id = 1"), "1");
    assert!(began.elapsed() < std::time::Duration::from_secs(3), "a waiting connection held the others up");
    assert_eq!(on(&rt, "a", "COMMIT"), "");
    assert_eq!(waiting.join().unwrap(), "11", "B's update runs after A's commit");

    // A deadlock is reported to one side.
    assert_eq!(on(&rt, "a", "BEGIN"), "");
    assert_eq!(on(&rt, "b", "BEGIN"), "");
    assert_eq!(on(&rt, "a", "UPDATE t SET v = 1 WHERE id = 1"), "");
    assert_eq!(on(&rt, "b", "UPDATE t SET v = 2 WHERE id = 2"), "");
    let a_waits = spawn("a", "UPDATE t SET v = 1 WHERE id = 2");
    std::thread::sleep(std::time::Duration::from_millis(300));
    let b_waits = spawn("b", "UPDATE t SET v = 2 WHERE id = 1");
    let ends = [a_waits.join().unwrap(), b_waits.join().unwrap()];
    assert_eq!(ends.iter().filter(|e| e.as_str() == "ERR 40P01").count(), 1, "one deadlock victim: {ends:?}");
    assert_eq!(on(&rt, "a", "ROLLBACK"), "");
    assert_eq!(on(&rt, "b", "ROLLBACK"), "");

    // Sleep with a transaction open on A and a prepared statement on B.
    assert_eq!(on(&rt, "b", "PREPARE q AS SELECT count(*) FROM t"), "");
    assert_eq!(on(&rt, "a", "BEGIN"), "");
    assert_eq!(on(&rt, "a", "INSERT INTO t VALUES (4, 0)"), "");
    rt.sleep("pgconns");
    assert_eq!(on(&rt, "b", "EXECUTE q"), "3", "B's session and A's open transaction survive the sleep");
    assert_eq!(on(&rt, "a", "SELECT count(*) FROM t"), "4");
    // The same after the wake: a lock wait that ends at commit.
    assert_eq!(on(&rt, "a", "UPDATE t SET v = 7 WHERE id = 1"), "");
    let waiting = spawn("b", "UPDATE t SET v = v + 10 WHERE id = 1 RETURNING v");
    std::thread::sleep(std::time::Duration::from_millis(500));
    assert!(!waiting.is_finished(), "B must wait for A's row lock after the wake");
    assert_eq!(on(&rt, "a", "COMMIT"), "");
    assert_eq!(waiting.join().unwrap(), "17");
    assert_eq!(on(&rt, "b", "EXECUTE q"), "4");

    // A closed connection leaves nothing behind for the next one.
    assert_eq!(on(&rt, "a", "BEGIN"), "");
    assert_eq!(on(&rt, "a", "DELETE FROM t"), "");
    assert_eq!(on(&rt, "a", "close"), "closed");
    assert_eq!(on(&rt, "d", "SELECT count(*) FROM t"), "4", "the closed connection's transaction was rolled back");
    rt.shutdown();
    let _ = std::fs::remove_dir_all(root);
}

const PGCONNS_CARGO: &str = r#"
[package]
name = "pgconns-app"
version = "0.1.0"
edition = "2021"

[dependencies]
tokio = { version = "1", features = ["macros", "net", "rt", "rt-multi-thread", "io-util", "sync"] }
"#;

const PGCONNS_MAIN: &str = r#"
use std::collections::HashMap;
use std::sync::{Arc, OnceLock};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::Mutex;

type Conn = Arc<Mutex<Option<TcpStream>>>;

/// The app's database connections, by name. They stay open between requests.
fn conns() -> &'static Mutex<HashMap<String, Conn>> {
    static CONNS: OnceLock<Mutex<HashMap<String, Conn>>> = OnceLock::new();
    CONNS.get_or_init(Default::default)
}

#[tokio::main]
async fn main() {
    let listener = tokio::net::TcpListener::bind("0.0.0.0:3000").await.unwrap();
    loop {
        let (mut sock, _) = listener.accept().await.unwrap();
        tokio::spawn(async move {
            let mut buf = vec![0u8; 64 * 1024];
            let n = sock.read(&mut buf).await.unwrap_or(0);
            let head = String::from_utf8_lossy(&buf[..n]).into_owned();
            let path = head.split_whitespace().nth(1).unwrap_or("/").to_string();
            let sql = head.split_once("\r\n\r\n").map(|(_, b)| b.to_string()).unwrap_or_default();
            let body = match path.strip_prefix("/c/") {
                Some(name) => run(name, sql.trim()).await,
                None => "hello".to_string(),
            };
            let resp = format!(
                "HTTP/1.1 200 OK\r\ncontent-type: text/plain\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = sock.write_all(resp.as_bytes()).await;
            let _ = sock.flush().await;
        });
    }
}

/// One statement on the named connection: the first column of every row,
/// joined with commas, or `ERR <sqlstate>`. `close` drops the connection.
async fn run(name: &str, sql: &str) -> String {
    let conn = conns().lock().await.entry(name.to_string()).or_default().clone();
    let mut conn = conn.lock().await;
    if sql == "close" {
        *conn = None;
        return "closed".into();
    }
    if conn.is_none() {
        match TcpStream::connect("127.0.0.1:5432").await {
            Ok(s) => *conn = Some(s),
            Err(e) => return format!("connect: {e}"),
        }
    }
    let s = conn.as_mut().unwrap();
    let mut q = sql.as_bytes().to_vec();
    q.push(0);
    let mut msg = vec![b'Q'];
    msg.extend_from_slice(&((4 + q.len()) as u32).to_be_bytes());
    msg.extend_from_slice(&q);
    if let Err(e) = s.write_all(&msg).await {
        return format!("write: {e}");
    }
    let mut raw = Vec::new();
    let mut chunk = vec![0u8; 64 * 1024];
    while !ends_ready(&raw) {
        match s.read(&mut chunk).await {
            Ok(0) => break,
            Ok(n) => raw.extend_from_slice(&chunk[..n]),
            Err(e) => return format!("read: {e}"),
        }
    }
    let mut rows = Vec::new();
    let mut i = 0;
    while i + 5 <= raw.len() {
        let len = u32::from_be_bytes(raw[i + 1..i + 5].try_into().unwrap()) as usize;
        let body = &raw[i + 5..(i + 1 + len).min(raw.len())];
        match raw[i] {
            b'D' => {
                let n = u32::from_be_bytes(body[2..6].try_into().unwrap()) as usize;
                rows.push(String::from_utf8_lossy(&body[6..6 + n]).into_owned());
            }
            b'E' => {
                let code = body
                    .split(|b| *b == 0)
                    .find(|f| f.first() == Some(&b'C'))
                    .map(|f| String::from_utf8_lossy(&f[1..]).into_owned())
                    .unwrap_or_default();
                return format!("ERR {code}");
            }
            _ => {}
        }
        i += 1 + len;
    }
    rows.join(",")
}

fn ends_ready(raw: &[u8]) -> bool {
    let mut i = 0;
    let mut last = 0u8;
    while i + 5 <= raw.len() {
        let len = u32::from_be_bytes(raw[i + 1..i + 5].try_into().unwrap()) as usize;
        if i + 1 + len > raw.len() {
            return false;
        }
        last = raw[i];
        i += 1 + len;
    }
    last == b'Z'
}
"#;

const SLOWPG_CARGO: &str = r#"
[package]
name = "slowpg-app"
version = "0.1.0"
edition = "2021"

[dependencies]
rusqlite = { version = "0.32", features = ["bundled"] }
tokio = { version = "1", features = ["macros", "net", "rt", "rt-multi-thread", "io-util"] }
"#;

const SLOWPG_MAIN: &str = r#"
use tokio::io::{AsyncReadExt, AsyncWriteExt};

#[tokio::main]
async fn main() {
    let listener = tokio::net::TcpListener::bind("0.0.0.0:3000").await.unwrap();
    loop {
        let (mut sock, _) = listener.accept().await.unwrap();
        tokio::spawn(async move {
            let mut buf = vec![0u8; 16 * 1024];
            let n = sock.read(&mut buf).await.unwrap_or(0);
            let head = String::from_utf8_lossy(&buf[..n]).into_owned();
            let path = head.split_whitespace().nth(1).unwrap_or("/").to_string();
            let body = match path.as_str() {
                "/fast" => "fast".to_string(),
                "/sql" => {
                    let c = rusqlite::Connection::open("app.db").unwrap();
                    c.query_row("SELECT 1", [], |r| r.get::<_, i64>(0)).map(|v| v.to_string()).unwrap_or_else(|e| e.to_string())
                }
                "/pg1" => pg("SELECT 1").await,
                "/slow" => format!("count={}", pg("SELECT count(*) FROM generate_series(1, 12000000)").await),
                _ => "hello".into(),
            };
            let resp = format!(
                "HTTP/1.1 200 OK\r\ncontent-type: text/plain\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = sock.write_all(resp.as_bytes()).await;
            let _ = sock.flush().await;
        });
    }
}

/// One simple query over an async socket; the first column of the first row.
async fn pg(sql: &str) -> String {
    let mut q = sql.as_bytes().to_vec();
    q.push(0);
    let mut msg = vec![b'Q'];
    msg.extend_from_slice(&((4 + q.len()) as u32).to_be_bytes());
    msg.extend_from_slice(&q);
    let mut s = match tokio::net::TcpStream::connect("127.0.0.1:5432").await {
        Ok(s) => s,
        Err(e) => return format!("connect: {e}"),
    };
    if let Err(e) = s.write_all(&msg).await {
        return format!("write: {e}");
    }
    let mut raw = Vec::new();
    let mut chunk = vec![0u8; 64 * 1024];
    loop {
        let n = match s.read(&mut chunk).await {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) => return format!("read: {e}"),
        };
        raw.extend_from_slice(&chunk[..n]);
        if ends_ready(&raw) {
            break;
        }
    }
    let mut i = 0;
    while i + 5 <= raw.len() {
        let len = u32::from_be_bytes(raw[i + 1..i + 5].try_into().unwrap()) as usize;
        let body = &raw[i + 5..(i + 1 + len).min(raw.len())];
        match raw[i] {
            b'D' => {
                let n = u32::from_be_bytes(body[2..6].try_into().unwrap()) as usize;
                return String::from_utf8_lossy(&body[6..6 + n]).into_owned();
            }
            b'E' => return format!("pg error: {}", String::from_utf8_lossy(body)),
            _ => {}
        }
        i += 1 + len;
    }
    "no rows".into()
}

fn ends_ready(raw: &[u8]) -> bool {
    let mut i = 0;
    let mut last = 0u8;
    while i + 5 <= raw.len() {
        let len = u32::from_be_bytes(raw[i + 1..i + 5].try_into().unwrap()) as usize;
        if i + 1 + len > raw.len() {
            return false;
        }
        last = raw[i];
        i += 1 + len;
    }
    last == b'Z'
}
"#;

/// Build a fixture under `test/fixtures` with the Rust builder into a new stage.
async fn build_fixture(name: &str, cfg: lacho_builder::RustConfig) -> (PathBuf, String) {
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../test/fixtures").join(name);
    let stage = tmp(&format!("{name}-stage"));
    let env = HashMap::new();
    let cache = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("builder-{name}"));
    let out = SourceBuilder::new(cache)
        .with_rust(cfg)
        .build(BuildRequest {
            org_id: "o",
            app_id: name,
            deploy_id: "d",
            project_root: &fixture,
            stage: &stage,
            env: &env,
            server: None,
            ui: None,
            on_log: None,
        })
        .await
        .unwrap();
    (stage, out.log)
}

fn fixture_runtime(root: &Path) -> lacho_runtime::Runtime {
    lacho_runtime::Runtime::new(lacho_runtime::RuntimeConfig {
        data_root: root.join("data"),
        max_instances: 2,
        warm_max: 2,
        host_memory_bytes: None,
        defaults: lacho_runtime::EffectiveLimits::builtin_defaults(),
        egress: lacho_runtime::EgressConfig::default(),
        addon_wasm: HashMap::new(),
        module_cache: None,
    })
    .unwrap()
}

fn get(rt: &lacho_runtime::Runtime, app: &str, path: &str) -> String {
    let reply = rt
        .serve(
            app,
            lacho_runtime::Request {
                method: "GET".into(),
                path: path.into(),
                query: String::new(),
                headers: vec![],
                body: vec![],
            },
        )
        .unwrap();
    let body = String::from_utf8_lossy(&reply.body).into_owned();
    assert_eq!(reply.status, 200, "{path}: {body}");
    body
}

/// A program as a framework writes one (Laravel for Rust): its own tokio
/// runtime, tokio's files, processes and signals, settings from
/// `std::env`, files it ships beside its code, crates with nothing for
/// wasm32 of their own, and one-off runs of the same program with arguments.
#[tokio::test]
async fn a_framework_program_runs_with_its_env_files_and_commands() {
    let (stage, log) = build_fixture("program-app", lacho_builder::RustConfig::default()).await;
    assert!(log.contains("files: resources"), "{log}");
    assert!(stage.join("files/resources/views/page.html").is_file());

    let root = tmp("program-app-run");
    let rt = fixture_runtime(&root);
    rt.bind_app("program-app", "org").unwrap();
    rt.install_env_key("program-app", &lacho_runtime::generate_env_key())
        .unwrap();
    rt.set_env(
        "program-app",
        HashMap::from([("GREETING".to_string(), "hi from env".to_string())]),
    )
    .unwrap();
    rt.deploy("program-app", "d1", &stage, &lacho_runtime::DeployOptions::default())
        .unwrap();
    rt.register_origin(
        ["api.test"],
        Arc::new(|_req| Ok((200, r#"{"content-type":"text/plain"}"#.into(), b"pong".to_vec()))),
    );

    // The first request after the deploy wakes from the deploy's memory
    // image; a guest thread printing then must not stall the app.
    assert_eq!(get(&rt, "program-app", "/thread-log"), "joined 50");
    // Console output is written to the app log after the response, on
    // another thread.
    let started = std::time::Instant::now();
    let logged: Vec<String> = loop {
        let lines: Vec<String> = rt
            .logs("program-app", 500)
            .unwrap()
            .into_iter()
            .map(|l| l.msg)
            .collect();
        let all = lines.iter().any(|m| m.contains("thread line 49"))
            && lines.iter().any(|m| m.contains("thread err 49"));
        if all || started.elapsed() > std::time::Duration::from_secs(5) {
            break lines;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    };
    assert!(logged.iter().any(|m| m.contains("thread line 49")), "{logged:?}");
    assert!(logged.iter().any(|m| m.contains("thread err 49")), "{logged:?}");
    assert_eq!(get(&rt, "program-app", "/env"), "hi from env");
    assert_eq!(get(&rt, "program-app", "/view"), "<h1>shipped view</h1>\n");
    assert_eq!(get(&rt, "program-app", "/fs"), r#"world 11 ["b.txt"] true false"#);
    assert_eq!(
        get(&rt, "program-app", "/remove-tree"),
        r#"["a", "empty", "one.txt"] Ok(()) false Err(NotFound)"#
    );
    assert_eq!(get(&rt, "program-app", "/process"), "Unsupported");
    assert_eq!(get(&rt, "program-app", "/tasks"), "7");
    let std = get(&rt, "program-app", "/std");
    assert!(std.starts_with("HTTP/1.1 200") && std.ends_with("pong"), "{std}");
    assert_eq!(get(&rt, "program-app", "/crates"), "80x24 false true linked");
    assert_eq!(get(&rt, "program-app", "/lookup"), "0.0.0.0:443");

    // A one-off run: the same program with arguments, its output and exit
    // code; what it wrote is there for the app afterwards.
    let (code, out) = rt
        .run_args("program-app", &["seed".into(), "first".into()], 60_000)
        .unwrap();
    assert_eq!((code, out.as_str()), (0, "seeded first\n"));
    assert_eq!(get(&rt, "program-app", "/seeded"), "first");
    let (code, out) = rt
        .run_args("program-app", &["seed".into(), "second".into(), "fail".into()], 60_000)
        .unwrap();
    assert_eq!((code, out.as_str()), (3, "seeded second\n"));
    assert_eq!(get(&rt, "program-app", "/seeded"), "second");
    assert_eq!(get(&rt, "program-app", "/env"), "hi from env");

    rt.shutdown();
    let _ = std::fs::remove_dir_all(&stage);
    let _ = std::fs::remove_dir_all(root);
}

/// Crates with C code (`ring`, a C allocator) compile for wasm32 with the
/// WASI sysroot and LLVM's clang and `llvm-ar`, and run.
#[tokio::test]
async fn crates_with_c_code_build_and_run() {
    let mut cfg = lacho_builder::RustConfig::default();
    if cfg.wasi_sysroot.is_none() {
        let here = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../.toolchain/wasi-sysroot-27.0");
        assert!(
            here.join("include").is_dir(),
            "needs a WASI sysroot: LACHO_WASI_SYSROOT, wasi-sdk, or {}",
            here.display()
        );
        cfg.wasi_sysroot = Some(here);
    }
    assert!(
        cfg.llvm_bin.is_some(),
        "needs LLVM's llvm-ar (and clang): LACHO_LLVM_BIN, wasi-sdk, or llvm on PATH"
    );
    let (stage, _) = build_fixture("c-deps-app", cfg).await;
    let root = tmp("c-deps-app-run");
    let rt = lacho_runtime::Runtime::new(lacho_runtime::RuntimeConfig {
        data_root: root.join("data"),
        max_instances: 2,
        warm_max: 2,
        host_memory_bytes: None,
        defaults: lacho_runtime::EffectiveLimits::builtin_defaults(),
        egress: lacho_runtime::EgressConfig {
            blocklist: lacho_runtime::EgressBlocklistConfig {
                config_base: root.clone(),
                static_hosts: vec!["blocked.test".into()],
                files: vec![],
                urls: vec![],
                refresh_ms: 0,
            },
            allow: vec![],
        },
        addon_wasm: HashMap::new(),
        module_cache: None,
    })
    .unwrap();
    rt.bind_app("c-deps-app", "org").unwrap();
    rt.deploy("c-deps-app", "d1", &stage, &lacho_runtime::DeployOptions::default())
        .unwrap();
    assert_eq!(
        get(&rt, "c-deps-app", "/sha"),
        "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
    );

    // The app's own TLS (rustls) reaches a server through the host, which
    // passes the bytes through to the name in its ClientHello.
    let server = tls_test_server();
    rt.register_stream_origin(["tls.test"], server);
    for _ in 0..3 {
        let reply = get(&rt, "c-deps-app", "/https");
        assert!(
            reply.starts_with("HTTP/1.1 200 OK\r\n") && reply.ends_with("\r\n\r\nhello from tls.test"),
            "{reply}"
        );
    }
    // A name the egress rules block is refused before any connection.
    let refused = get(&rt, "c-deps-app", "/blocked");
    assert!(refused.starts_with("error: the host refused or lost this TLS connection"), "{refused}");
    rt.shutdown();
    let _ = std::fs::remove_dir_all(&stage);
    let _ = std::fs::remove_dir_all(root);
}

/// A TLS server for `tls.test` (the fixture's test CA) on 127.0.0.1: each
/// connection gets one HTTP response and is closed.
fn tls_test_server() -> std::net::SocketAddr {
    use rustls::pki_types::pem::PemObject;
    use rustls::pki_types::{CertificateDer, PrivateKeyDer};
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../test/fixtures/c-deps-app/tls");
    let certs: Vec<CertificateDer<'static>> = CertificateDer::pem_file_iter(dir.join("server.pem"))
        .unwrap()
        .map(|c| c.unwrap())
        .collect();
    let key = PrivateKeyDer::from_pem_file(dir.join("server.key")).unwrap();
    let config = rustls::ServerConfig::builder_with_provider(Arc::new(
        rustls::crypto::ring::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .unwrap()
    .with_no_client_auth()
    .with_single_cert(certs, key)
    .unwrap();
    let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(config));
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    listener.set_nonblocking(true).unwrap();
    std::thread::spawn(move || {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async move {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            let listener = tokio::net::TcpListener::from_std(listener).unwrap();
            loop {
                let (tcp, _) = listener.accept().await.unwrap();
                let acceptor = acceptor.clone();
                tokio::spawn(async move {
                    let mut tls = acceptor.accept(tcp).await.unwrap();
                    let mut req = Vec::new();
                    let mut buf = [0u8; 1024];
                    while !req.windows(4).any(|w| w == b"\r\n\r\n") {
                        let n = tls.read(&mut buf).await.unwrap();
                        assert!(n > 0, "request ended early");
                        req.extend_from_slice(&buf[..n]);
                    }
                    assert!(req.starts_with(b"GET /hello HTTP/1.1\r\n"));
                    let body = "hello from tls.test";
                    let reply = format!(
                        "HTTP/1.1 200 OK\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    tls.write_all(reply.as_bytes()).await.unwrap();
                    tls.shutdown().await.unwrap();
                });
            }
        });
    });
    addr
}
