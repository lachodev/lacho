//! Build `test/fixtures/axum-app` (an axum Router on the Rust SDK) for
//! wasm32-wasip1 and run it on the runtime: warm state, snapshots, env, VFS,
//! fetch, SQLite, Postgres, Valkey, commands, and many requests in flight in
//! one instance.
//!
//! Needs the `wasm32-wasip1` target (`rustup target add wasm32-wasip1`).
//! Set `LACHO_WASM_CARGO` to use a specific cargo binary.

use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use lacho_runtime::limits::HttpLimits;
use lacho_runtime::{
    AddonSpec, AppLimits, DeployOptions, EffectiveLimits, EgressConfig, GuestFailure, Request,
    Runtime, RuntimeConfig, ServeError,
};

fn engine_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn fixture_wasm() -> &'static [u8] {
    static WASM: OnceLock<Vec<u8>> = OnceLock::new();
    WASM.get_or_init(|| {
        let manifest = engine_dir().join("test/fixtures/axum-app/Cargo.toml");
        let target_dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join("axum-app");
        let mut cmd = match std::env::var("LACHO_WASM_CARGO") {
            Ok(cargo) => Command::new(cargo),
            Err(_) => {
                let mut c = Command::new("rustup");
                c.args(["run", "stable", "cargo"]);
                c
            }
        };
        for var in [
            "RUSTC",
            "RUSTC_WRAPPER",
            "RUSTFLAGS",
            "CARGO_TARGET_DIR",
            "CARGO_BUILD_TARGET",
        ] {
            cmd.env_remove(var);
        }
        let status = cmd
            .args([
                "build",
                "--release",
                "--target",
                "wasm32-wasip1",
                "--manifest-path",
            ])
            .arg(&manifest)
            .arg("--target-dir")
            .arg(&target_dir)
            .status()
            .expect("run cargo for the axum fixture");
        assert!(status.success(), "building the axum fixture failed");
        std::fs::read(target_dir.join("wasm32-wasip1/release/axum_app.wasm")).unwrap()
    })
}

/// A local upstream that answers `ok` after 300ms. Returns its port.
fn upstream() -> u16 {
    static PORT: OnceLock<u16> = OnceLock::new();
    *PORT.get_or_init(|| {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                std::thread::spawn(move || {
                    let mut stream = stream;
                    let mut buf = Vec::new();
                    let mut chunk = [0u8; 1024];
                    while !buf.windows(4).any(|w| w == b"\r\n\r\n") {
                        match stream.read(&mut chunk) {
                            Ok(0) | Err(_) => return,
                            Ok(n) => buf.extend_from_slice(&chunk[..n]),
                        }
                    }
                    std::thread::sleep(Duration::from_millis(300));
                    let _ = stream.write_all(
                        b"HTTP/1.1 200 OK\r\ncontent-length: 2\r\nconnection: close\r\n\r\nok",
                    );
                });
            }
        });
        port
    })
}

fn addon_wasm() -> HashMap<String, PathBuf> {
    let toolchain = engine_dir().join(".toolchain");
    ["sqlite", "valkey", "postgres"]
        .into_iter()
        .map(|kind| {
            (
                kind.to_string(),
                toolchain.join(format!("lacho-{kind}.wasm")),
            )
        })
        .filter(|(_, p)| p.is_file())
        .collect()
}

struct Env {
    rt: Runtime,
    root: PathBuf,
}

impl Drop for Env {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

fn setup(name: &str) -> Env {
    static N: AtomicU64 = AtomicU64::new(0);
    let root = std::env::temp_dir().join(format!(
        "lacho-axum-e2e-{name}-{}-{}",
        std::process::id(),
        N.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    let rt = Runtime::new(RuntimeConfig {
        data_root: root.join("data"),
        max_instances: 16,
        warm_max: 16,
        host_memory_bytes: None,
        defaults: EffectiveLimits::builtin_defaults(),
        egress: EgressConfig {
            allow: vec![format!("127.0.0.1:{}", upstream())],
            ..Default::default()
        },
        addon_wasm: addon_wasm(),
        module_cache: Some(Path::new(env!("CARGO_TARGET_TMPDIR")).join("addon-modules")),
    })
    .unwrap();
    rt.bind_app("app1", "org1").unwrap();
    let stage = root.join("stage");
    std::fs::create_dir_all(&stage).unwrap();
    std::fs::write(stage.join("guest.wasm"), fixture_wasm()).unwrap();
    write_vfs(
        &stage.join("vfs-chunks"),
        &[
            ("/docs/a.txt", b"alpha".as_slice()),
            ("/docs/b.bin", &[0xff, 0x00, 0x10]),
        ],
    );
    rt.deploy("app1", "d1", &stage, &DeployOptions::default())
        .unwrap();
    Env { rt, root }
}

fn write_vfs(dir: &Path, files: &[(&str, &[u8])]) {
    std::fs::create_dir_all(dir).unwrap();
    let mut blob = Vec::new();
    let mut entries = Vec::new();
    for (path, bytes) in files {
        entries
            .push(serde_json::json!({ "path": path, "offset": blob.len(), "size": bytes.len() }));
        blob.extend_from_slice(bytes);
    }
    std::fs::write(dir.join("blobs.bin"), blob).unwrap();
    std::fs::write(
        dir.join("index.json"),
        serde_json::to_vec(
            &serde_json::json!({ "version": 3, "blob": "blobs.bin", "files": entries }),
        )
        .unwrap(),
    )
    .unwrap();
}

fn call(
    rt: &Runtime,
    method: &str,
    target: &str,
    body: &[u8],
) -> Result<(u16, Vec<u8>), ServeError> {
    let (path, query) = target.split_once('?').unwrap_or((target, ""));
    rt.serve(
        "app1",
        Request {
            method: method.into(),
            path: path.into(),
            query: query.into(),
            headers: vec![("content-type".into(), "application/json".into())],
            body: body.to_vec(),
        },
    )
    .map(|r| (r.status, r.body))
}

fn get(rt: &Runtime, target: &str) -> (u16, String) {
    let (status, body) = call(rt, "GET", target, b"").expect("serve");
    (status, String::from_utf8_lossy(&body).into_owned())
}

fn hits(rt: &Runtime) -> (u64, u64) {
    let (_, body) = get(rt, "/hits");
    let v: serde_json::Value = serde_json::from_str(&body).unwrap();
    (v["hits"].as_u64().unwrap(), v["boots"].as_u64().unwrap())
}

fn attach(rt: &Runtime, kinds: &[&str]) {
    rt.set_policy(
        "app1",
        &AppLimits {
            addons: Some(kinds.iter().map(|k| AddonSpec::new(k)).collect()),
            ..Default::default()
        },
    )
    .unwrap();
}

#[test]
fn state_survives_sleep_and_reload_boots_fresh() {
    let env = setup("state");
    let rt = &env.rt;
    assert_eq!(hits(rt), (1, 1));
    assert_eq!(hits(rt), (2, 1));
    rt.sleep("app1");
    assert_eq!(
        hits(rt),
        (3, 1),
        "restored from the image; init did not run again"
    );
    rt.reload("app1");
    assert_eq!(hits(rt), (1, 1), "fresh boot");
    assert_eq!(get(rt, "/nope").0, 404);
    let (status, body) = call(rt, "POST", "/echo", br#"{"a":1}"#).unwrap();
    assert_eq!(
        (status, body.as_slice()),
        (200, br#"{"echo":{"a":1}}"#.as_slice())
    );
}

#[test]
fn panic_is_a_trap_and_the_next_request_boots_fresh() {
    let env = setup("panic");
    let rt = &env.rt;
    assert_eq!(hits(rt), (1, 1));
    let err = call(rt, "GET", "/panic", b"").unwrap_err();
    assert_eq!(err.status(), 500);
    assert_eq!(hits(rt), (1, 1));
    let logs = rt.logs("app1", 100).unwrap();
    assert!(
        logs.iter().any(|l| l.msg.contains("requested panic")),
        "guest stderr reaches the app logs: {logs:?}"
    );
}

#[test]
fn slow_requests_share_one_instance() {
    let env = setup("concurrent");
    let rt = &env.rt;
    assert_eq!(hits(rt), (1, 1));

    let started = Instant::now();
    let slow: Vec<_> = (0..16)
        .map(|_| {
            let rt = rt.clone();
            std::thread::spawn(move || get(&rt, "/slow?ms=400"))
        })
        .collect();
    std::thread::sleep(Duration::from_millis(50));
    let fast = Instant::now();
    assert_eq!(hits(rt), (2, 1), "same instance, same boot");
    assert!(
        fast.elapsed() < Duration::from_millis(200),
        "a fast request waited {:?} behind slow ones",
        fast.elapsed()
    );
    for t in slow {
        assert_eq!(t.join().unwrap(), (200, r#"{"slept":400}"#.into()));
    }
    let elapsed = started.elapsed();
    assert!(
        elapsed < Duration::from_millis(1500),
        "16 × 400ms took {elapsed:?}"
    );
    assert_eq!(hits(rt), (3, 1));
}

#[test]
fn request_timeout_is_an_app_setting_and_does_not_kill_the_instance() {
    let env = setup("timeout");
    let rt = &env.rt;
    rt.set_policy(
        "app1",
        &AppLimits {
            http: HttpLimits {
                timeout: Some("150ms".into()),
                ..Default::default()
            },
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(hits(rt), (1, 1));
    let err = call(rt, "GET", "/slow?ms=1000", b"").unwrap_err();
    assert!(
        matches!(err, ServeError::Guest(GuestFailure::Timeout)),
        "{err}"
    );
    assert_eq!(err.status(), 504);
    assert_eq!(hits(rt), (2, 1), "the instance kept its state");
}

#[test]
fn env_vfs_and_fetch() {
    let env = setup("env");
    let rt = &env.rt;
    rt.install_env_key("app1", &lacho_runtime::generate_env_key())
        .unwrap();
    rt.set_env("app1", HashMap::from([("GREETING".into(), "hello".into())]))
        .unwrap();
    assert_eq!(get(rt, "/env"), (200, "hello".into()));

    assert_eq!(get(rt, "/vfs?path=/docs/a.txt"), (200, "alpha".into()));
    assert_eq!(get(rt, "/vfs?path=/docs/missing").0, 404);
    assert_eq!(get(rt, "/vfs-list?path=/docs").1, r#"["a.txt","b.bin"]"#);

    let (status, body) = get(rt, "/fetch?url=http://127.0.0.1:9/");
    assert_eq!(status, 502);
    assert!(body.starts_with("refused: "), "{body}");

    let port = upstream();
    assert_eq!(
        get(rt, &format!("/fetch?url=http://127.0.0.1:{port}/")),
        (200, "status 200 ok".into())
    );
    let started = Instant::now();
    assert_eq!(
        get(rt, &format!("/fetch-all?n=6&url=http://127.0.0.1:{port}/")),
        (200, "[200,200,200,200,200,200]".into())
    );
    assert!(
        started.elapsed() < Duration::from_millis(1200),
        "fetches ran one by one: {:?}",
        started.elapsed()
    );

    rt.register_origin(
        ["api.lacho.test"],
        std::sync::Arc::new(|req| {
            assert!(req.url.contains("/v1/status"), "{}", req.url);
            Ok((
                200,
                r#"{"content-type":"application/json"}"#.into(),
                br#"{"ok":true}"#.to_vec(),
            ))
        }),
    );
    assert_eq!(
        get(rt, "/fetch?url=http://api.lacho.test/v1/status"),
        (200, "status 200 {\"ok\":true}".into())
    );

    rt.set_env("app1", HashMap::from([("FAIL_INIT".into(), "1".into())]))
        .unwrap();
    let err = call(rt, "GET", "/hits", b"").unwrap_err();
    assert_eq!(err.status(), 500);
    let logs = rt.logs("app1", 100).unwrap();
    assert!(
        logs.iter().any(|l| l.msg.contains("FAIL_INIT is set")),
        "{logs:?}"
    );
}

#[test]
fn sqlite_rows_are_durable() {
    let env = setup("sqlite");
    let rt = &env.rt;
    attach(rt, &["sqlite"]);
    assert_eq!(call(rt, "POST", "/notes", b"first").unwrap().0, 200);
    assert_eq!(call(rt, "POST", "/notes", b"second").unwrap().0, 200);
    assert_eq!(get(rt, "/notes").1, r#"["first","second"]"#);
    rt.sleep("app1");
    assert_eq!(get(rt, "/notes").1, r#"["first","second"]"#);
    rt.reload("app1");
    assert_eq!(get(rt, "/notes").1, r#"["first","second"]"#);
    let (status, body) = get(rt, "/sql-error");
    assert_eq!(status, 400);
    assert!(body.contains("no such table"), "{body}");
}

#[test]
fn valkey_data_survives_sleep_and_reload() {
    let env = setup("valkey");
    let rt = &env.rt;
    attach(rt, &["valkey"]);
    assert_eq!(
        call(rt, "POST", "/kv/k", b"v1").unwrap(),
        (200, b"1".to_vec())
    );
    assert_eq!(get(rt, "/kv/k"), (200, "v1".into()));
    rt.sleep("app1");
    assert_eq!(get(rt, "/kv/k"), (200, "v1".into()));
    rt.reload("app1");
    assert_eq!(
        get(rt, "/kv/k"),
        (200, "v1".into()),
        "reload keeps addon data"
    );
    assert_eq!(
        call(rt, "POST", "/kv/k2", b"v2").unwrap(),
        (200, b"2".to_vec())
    );
    assert_eq!(get(rt, "/kv/missing").0, 404);
}

#[test]
fn postgres_rows_are_durable() {
    let env = setup("postgres");
    let rt = &env.rt;
    attach(rt, &["postgres"]);
    assert_eq!(
        call(rt, "POST", "/pg/notes", b"first").unwrap(),
        (200, br#"{"id":1}"#.to_vec())
    );
    assert_eq!(call(rt, "POST", "/pg/notes", b"second").unwrap().0, 200);
    assert_eq!(get(rt, "/pg/notes").1, r#"["first","second"]"#);
    rt.sleep("app1");
    assert_eq!(get(rt, "/pg/notes").1, r#"["first","second"]"#);
    rt.reload("app1");
    assert_eq!(get(rt, "/pg/notes").1, r#"["first","second"]"#);
}

#[test]
fn all_addons_at_once_under_concurrent_requests() {
    let env = setup("mixed");
    let rt = &env.rt;
    attach(rt, &["sqlite", "valkey", "postgres"]);
    let workers: Vec<_> = (0..8)
        .map(|i| {
            let rt = rt.clone();
            std::thread::spawn(move || {
                let note = format!("n{i}");
                assert_eq!(call(&rt, "POST", "/notes", note.as_bytes()).unwrap().0, 200);
                assert_eq!(
                    call(&rt, "POST", "/pg/notes", note.as_bytes()).unwrap().0,
                    200
                );
                assert_eq!(
                    call(&rt, "POST", &format!("/kv/{note}"), note.as_bytes())
                        .unwrap()
                        .0,
                    200
                );
                assert_eq!(get(&rt, "/slow?ms=100").0, 200);
                assert_eq!(get(&rt, &format!("/kv/{note}")), (200, note));
            })
        })
        .collect();
    for w in workers {
        w.join().unwrap();
    }
    let sqlite: Vec<String> = serde_json::from_str(&get(rt, "/notes").1).unwrap();
    let pg: Vec<String> = serde_json::from_str(&get(rt, "/pg/notes").1).unwrap();
    assert_eq!(sqlite.len(), 8);
    assert_eq!(pg.len(), 8);
}

#[test]
fn commands_run_with_addons() {
    let env = setup("command");
    let rt = &env.rt;
    attach(rt, &["sqlite"]);
    let run = |args: &[&str]| {
        let out = rt
            .run_command(
                "app1",
                serde_json::to_string(args).unwrap().as_bytes(),
                10_000,
            )
            .unwrap();
        let (status, _, body, _) = lacho_guest_io::parse_response(&out).unwrap();
        (status, String::from_utf8(body).unwrap())
    };
    assert_eq!(run(&["echo", "a", "b"]), (200, "a b".into()));
    assert_eq!(run(&["migrate"]), (200, "migrated".into()));
    assert_eq!(run(&["nope"]).0, 500);
    assert_eq!(get(rt, "/notes").1, "[]");
}
