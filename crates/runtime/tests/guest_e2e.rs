//! Deploy and serve a real guest module through the public `Runtime` API.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use lacho_runtime::{
    DeployOptions, EffectiveLimits, EgressConfig, GuestFailure, Request, Runtime, RuntimeConfig,
    ServeError, UsageLimits,
};

const RESP_AT: usize = 1024;
const SLEEP_AT: usize = 3000;
const OPS_AT: usize = 4096;

/// A guest that counts requests in a mutable global and writes the count
/// (mod 10) into the last byte of a fixed guest-io response.
/// A request body ending in `!` traps; `~` spins forever; `s` waits on a
/// 200ms host timer before it answers.
fn counter_guest() -> Vec<u8> {
    let resp = lacho_guest_io::encode_response(
        200,
        &[("content-type".into(), "text/plain".into())],
        b"count=0",
        "",
    );
    let data: String = resp.iter().map(|b| format!("\\{b:02x}")).collect();
    let sleep: String = 200u64
        .to_le_bytes()
        .iter()
        .map(|b| format!("\\{b:02x}"))
        .collect();
    let last = RESP_AT + resp.len() - 1;
    let len = resp.len();
    wat::parse_str(format!(
        r#"(module
            (import "lacho_host" "submit" (func $submit (param i32 i32 i32) (result i32)))
            (import "lacho_host" "finish" (func $finish (param i32 i32 i32 i32)))
            (memory (export "memory") 2)
            (global $heap (mut i32) (i32.const 65536))
            (global $count (mut i32) (i32.const 0))
            (data (i32.const {RESP_AT}) "{data}")
            (data (i32.const {SLEEP_AT}) "{sleep}")
            (func (export "cabi_realloc") (param i32 i32 i32 i32) (result i32)
                (local $p i32)
                (local.set $p (global.get $heap))
                (global.set $heap (i32.add (global.get $heap) (local.get 3)))
                (local.get $p))
            (func $answer (param $task i32)
                (global.set $count (i32.add (global.get $count) (i32.const 1)))
                (i32.store8 (i32.const {last})
                    (i32.add (i32.const 48) (i32.rem_u (global.get $count) (i32.const 10))))
                (call $finish (local.get $task) (i32.const 0) (i32.const {RESP_AT}) (i32.const {len})))
            (func (export "lacho_start") (param $task i32) (param $kind i32) (param $ptr i32) (param $len i32)
                (local $last i32)
                (local $op i32)
                (if (i32.eqz (local.get $kind)) (then
                    (call $finish (local.get $task) (i32.const 0) (i32.const 0) (i32.const 0))
                    (return)))
                (if (i32.eq (local.get $kind) (i32.const 2)) (then
                    (call $finish (local.get $task) (i32.const 0) (i32.const {RESP_AT}) (i32.const {len}))
                    (return)))
                (local.set $last
                    (i32.load8_u (i32.sub (i32.add (local.get $ptr) (local.get $len)) (i32.const 1))))
                (if (i32.eq (local.get $last) (i32.const 33)) (then unreachable))
                (if (i32.eq (local.get $last) (i32.const 126)) (then (loop $spin (br $spin))))
                (if (i32.eq (local.get $last) (i32.const 115)) (then
                    (local.set $op (call $submit (i32.const 4) (i32.const {SLEEP_AT}) (i32.const 8)))
                    (i32.store
                        (i32.add (i32.const {OPS_AT}) (i32.shl (i32.and (local.get $op) (i32.const 1023)) (i32.const 2)))
                        (local.get $task))
                    (return)))
                (call $answer (local.get $task)))
            (func (export "lacho_wake") (param $op i32) (param i32 i32 i32)
                (call $answer (i32.load
                    (i32.add (i32.const {OPS_AT}) (i32.shl (i32.and (local.get $op) (i32.const 1023)) (i32.const 2))))))
            (func (export "lacho_cancel") (param i32)))"#
    ))
    .unwrap()
}

fn temp_dir(name: &str) -> PathBuf {
    static N: AtomicU64 = AtomicU64::new(0);
    let dir = std::env::temp_dir().join(format!(
        "lacho-e2e-{name}-{}-{}",
        std::process::id(),
        N.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn runtime(name: &str, defaults: EffectiveLimits) -> (Runtime, PathBuf) {
    let root = temp_dir(name);
    let rt = Runtime::new(RuntimeConfig {
        data_root: root.join("data"),
        max_instances: 8,
        warm_max: 8,
        host_memory_bytes: None,
        defaults,
        egress: EgressConfig::default(),
        addon_wasm: HashMap::new(),
        module_cache: None,
    })
    .unwrap();
    (rt, root)
}

fn stage(root: &Path, name: &str, wasm: &[u8]) -> PathBuf {
    let dir = root.join("stage").join(name);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("guest.wasm"), wasm).unwrap();
    dir
}

fn get(rt: &Runtime, app: &str, body: &[u8]) -> Result<lacho_runtime::Reply, ServeError> {
    rt.serve(
        app,
        Request {
            method: "GET".into(),
            path: "/".into(),
            query: String::new(),
            headers: vec![("accept".into(), "text/plain".into())],
            body: body.to_vec(),
        },
    )
}

fn body(rt: &Runtime, app: &str) -> String {
    String::from_utf8(get(rt, app, b"").expect("serve").body).unwrap()
}

#[tokio::test(flavor = "multi_thread")]
async fn runtime_can_be_created_and_dropped_inside_async_code() {
    let (rt, root) = runtime("async-drop", EffectiveLimits::builtin_defaults());
    rt.shutdown();
    drop(rt);
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn serves_keeps_warm_state_and_restores_it_after_sleep() {
    let (rt, root) = runtime("warm", EffectiveLimits::builtin_defaults());
    rt.bind_app("app1", "org1").unwrap();
    assert!(matches!(
        get(&rt, "app1", b""),
        Err(ServeError::NotDeployed)
    ));

    let manifest = rt
        .deploy(
            "app1",
            "d1",
            &stage(&root, "d1", &counter_guest()),
            &DeployOptions::default(),
        )
        .unwrap();
    assert_eq!(manifest.deploy_id, "d1");
    assert!(manifest.guest.is_some());

    let first = get(&rt, "app1", b"").unwrap();
    assert_eq!(first.status, 200);
    assert!(first.meta.cold);
    assert!(first
        .headers
        .iter()
        .any(|(k, v)| k == "content-type" && v == "text/plain"));
    assert_eq!(first.body, b"count=1");
    let second = get(&rt, "app1", b"").unwrap();
    assert!(!second.meta.cold);
    assert_eq!(second.body, b"count=2");

    rt.sleep("app1");
    assert!(!rt.is_warm("app1"));
    let restored = get(&rt, "app1", b"").unwrap();
    assert!(restored.meta.cold);
    assert_eq!(
        restored.body, b"count=3",
        "heap and globals come back from the image"
    );

    rt.shutdown();
    drop(rt);
    let (rt2, _) = (
        Runtime::new(RuntimeConfig {
            data_root: root.join("data"),
            max_instances: 8,
            warm_max: 8,
            host_memory_bytes: None,
            defaults: EffectiveLimits::builtin_defaults(),
            egress: EgressConfig::default(),
            addon_wasm: HashMap::new(),
            module_cache: None,
        })
        .unwrap(),
        (),
    );
    assert_eq!(
        body(&rt2, "app1"),
        "count=4",
        "a restarted host resumes from the image"
    );
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn reload_and_env_changes_boot_fresh() {
    let (rt, root) = runtime("reload", EffectiveLimits::builtin_defaults());
    rt.bind_app("app1", "org1").unwrap();
    rt.deploy(
        "app1",
        "d1",
        &stage(&root, "d1", &counter_guest()),
        &DeployOptions::default(),
    )
    .unwrap();
    assert_eq!(body(&rt, "app1"), "count=1");
    rt.sleep("app1");
    assert_eq!(body(&rt, "app1"), "count=2");

    rt.reload("app1");
    assert_eq!(
        body(&rt, "app1"),
        "count=1",
        "reload discards the guest image"
    );

    rt.sleep("app1");
    rt.install_env_key("app1", &lacho_runtime::generate_env_key())
        .unwrap();
    rt.set_env("app1", HashMap::from([("GREETING".into(), "hi".into())]))
        .unwrap();
    assert_eq!(body(&rt, "app1"), "count=1", "new env needs a fresh boot");
    assert_eq!(rt.env_meta("app1").unwrap().keys, vec!["GREETING"]);
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn trap_evicts_and_discards_the_image() {
    let (rt, root) = runtime("trap", EffectiveLimits::builtin_defaults());
    rt.bind_app("app1", "org1").unwrap();
    rt.deploy(
        "app1",
        "d1",
        &stage(&root, "d1", &counter_guest()),
        &DeployOptions::default(),
    )
    .unwrap();
    assert_eq!(body(&rt, "app1"), "count=1");
    rt.sleep("app1");

    let err = get(&rt, "app1", b"!").unwrap_err();
    assert!(
        matches!(err, ServeError::Guest(GuestFailure::Trap(_))),
        "{err}"
    );
    assert_eq!(err.status(), 500);
    assert!(!rt.is_warm("app1"));
    assert_eq!(
        body(&rt, "app1"),
        "count=1",
        "fresh boot, not the pre-trap image"
    );

    let logs = rt.logs("app1", 50).unwrap();
    assert!(
        logs.iter().any(|l| l.level == "error"),
        "trap is logged for the app"
    );
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn wall_clock_timeout_stops_a_spinning_guest() {
    let mut defaults = EffectiveLimits::builtin_defaults();
    defaults.request_timeout_ms = 150;
    let (rt, root) = runtime("timeout", defaults);
    rt.bind_app("app1", "org1").unwrap();
    rt.deploy(
        "app1",
        "d1",
        &stage(&root, "d1", &counter_guest()),
        &DeployOptions::default(),
    )
    .unwrap();
    let started = std::time::Instant::now();
    let err = get(&rt, "app1", b"~").unwrap_err();
    assert!(
        matches!(err, ServeError::Guest(GuestFailure::Timeout)),
        "{err}"
    );
    assert_eq!(err.status(), 504);
    assert!(started.elapsed() < std::time::Duration::from_secs(5));
    assert_eq!(body(&rt, "app1"), "count=1");
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn invalid_deploy_keeps_the_live_release() {
    let (rt, root) = runtime("invalid", EffectiveLimits::builtin_defaults());
    rt.bind_app("app1", "org1").unwrap();
    rt.deploy(
        "app1",
        "d1",
        &stage(&root, "d1", &counter_guest()),
        &DeployOptions::default(),
    )
    .unwrap();
    assert_eq!(body(&rt, "app1"), "count=1");

    let missing_handle = wat::parse_str(r#"(module (memory (export "memory") 1))"#).unwrap();
    let err = rt
        .deploy(
            "app1",
            "d2",
            &stage(&root, "d2", &missing_handle),
            &DeployOptions::default(),
        )
        .unwrap_err();
    assert!(format!("{err:#}").contains("missing export"), "{err:#}");

    let bad_import = wat::parse_str(
        r#"(module (import "env" "nope" (func)) (memory (export "memory") 1)
            (func (export "cabi_realloc") (param i32 i32 i32 i32) (result i32) (i32.const 0))
            (func (export "lacho_start") (param i32 i32 i32 i32))
            (func (export "lacho_wake") (param i32 i32 i32 i32))
            (func (export "lacho_cancel") (param i32)))"#,
    )
    .unwrap();
    assert!(rt
        .deploy(
            "app1",
            "d3",
            &stage(&root, "d3", &bad_import),
            &DeployOptions::default()
        )
        .is_err());

    assert_eq!(rt.manifest("app1").unwrap().unwrap().deploy_id, "d1");
    assert_eq!(body(&rt, "app1"), "count=2", "live slot was not touched");
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn redeploy_boots_fresh_and_ignores_the_old_image() {
    let (rt, root) = runtime("redeploy", EffectiveLimits::builtin_defaults());
    rt.bind_app("app1", "org1").unwrap();
    rt.deploy(
        "app1",
        "d1",
        &stage(&root, "d1", &counter_guest()),
        &DeployOptions::default(),
    )
    .unwrap();
    assert_eq!(body(&rt, "app1"), "count=1");
    assert_eq!(body(&rt, "app1"), "count=2");
    rt.sleep("app1");

    rt.deploy(
        "app1",
        "d2",
        &stage(&root, "d2", &counter_guest()),
        &DeployOptions::default(),
    )
    .unwrap();
    assert_eq!(rt.manifest("app1").unwrap().unwrap().deploy_id, "d2");
    assert_eq!(body(&rt, "app1"), "count=1");

    let current = rt.current_release("app1").unwrap();
    let releases: Vec<_> = std::fs::read_dir(current.parent().unwrap().join("releases"))
        .unwrap()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    assert!(releases.contains(&"d2".to_string()));
    assert!(
        releases.len() <= 2,
        "one previous release is kept: {releases:?}"
    );
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn rate_limit_refuses_with_429() {
    let (rt, root) = runtime("rate", EffectiveLimits::builtin_defaults());
    rt.bind_app("app1", "org1").unwrap();
    rt.deploy(
        "app1",
        "d1",
        &stage(&root, "d1", &counter_guest()),
        &DeployOptions::default(),
    )
    .unwrap();
    rt.set_app_limits(
        "app1",
        UsageLimits {
            requests_per_minute: Some(2),
            ..Default::default()
        },
    )
    .unwrap();
    assert!(get(&rt, "app1", b"").is_ok());
    assert!(get(&rt, "app1", b"").is_ok());
    let err = get(&rt, "app1", b"").unwrap_err();
    assert_eq!(err.status(), 429);
    assert!(err.retry_after_secs().is_some());

    let usage = rt.usage("org1").unwrap();
    let app = usage.apps.iter().find(|a| a.app_id == "app1").unwrap();
    assert_eq!(app.usage.requests, 2);
    assert!(app.usage.cpu_cycles > 0);
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn command_runs_in_the_guest() {
    let (rt, root) = runtime("command", EffectiveLimits::builtin_defaults());
    rt.bind_app("app1", "org1").unwrap();
    rt.deploy(
        "app1",
        "d1",
        &stage(&root, "d1", &counter_guest()),
        &DeployOptions::default(),
    )
    .unwrap();
    let out = rt.run_command("app1", b"migrate", 5_000).unwrap();
    let (status, _, body, _) = lacho_guest_io::parse_response(&out).unwrap();
    assert_eq!(status, 200);
    assert_eq!(body, b"count=0");
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn requests_waiting_on_host_operations_run_together() {
    let (rt, root) = runtime("concurrent", EffectiveLimits::builtin_defaults());
    rt.bind_app("app1", "org1").unwrap();
    rt.deploy(
        "app1",
        "d1",
        &stage(&root, "d1", &counter_guest()),
        &DeployOptions::default(),
    )
    .unwrap();
    assert_eq!(body(&rt, "app1"), "count=1");

    let started = std::time::Instant::now();
    let threads: Vec<_> = (0..16)
        .map(|_| {
            let rt = rt.clone();
            std::thread::spawn(move || get(&rt, "app1", b"s").map(|r| r.status))
        })
        .collect();
    for t in threads {
        assert_eq!(t.join().unwrap().unwrap(), 200);
    }
    let elapsed = started.elapsed();
    assert!(
        elapsed < std::time::Duration::from_millis(1500),
        "16 requests sleeping 200ms each took {elapsed:?}; they must overlap in one instance"
    );
    assert_eq!(
        body(&rt, "app1"),
        "count=8",
        "1 + 16 + 1 requests, one instance"
    );
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn a_request_past_its_timeout_leaves_the_instance_running() {
    let mut defaults = EffectiveLimits::builtin_defaults();
    defaults.request_timeout_ms = 80;
    let (rt, root) = runtime("waiting-timeout", defaults);
    rt.bind_app("app1", "org1").unwrap();
    rt.deploy(
        "app1",
        "d1",
        &stage(&root, "d1", &counter_guest()),
        &DeployOptions::default(),
    )
    .unwrap();
    assert_eq!(body(&rt, "app1"), "count=1");
    let err = get(&rt, "app1", b"s").unwrap_err();
    assert!(
        matches!(err, ServeError::Guest(GuestFailure::Timeout)),
        "{err}"
    );
    assert!(
        rt.is_warm("app1"),
        "a waiting request does not poison the instance"
    );
    std::thread::sleep(std::time::Duration::from_millis(300));
    assert_eq!(
        body(&rt, "app1"),
        "count=3",
        "the late timer still ran in the same instance"
    );
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn sleep_waits_for_in_flight_work_then_snapshots() {
    let (rt, root) = runtime("sleep-busy", EffectiveLimits::builtin_defaults());
    rt.bind_app("app1", "org1").unwrap();
    rt.deploy(
        "app1",
        "d1",
        &stage(&root, "d1", &counter_guest()),
        &DeployOptions::default(),
    )
    .unwrap();
    assert_eq!(body(&rt, "app1"), "count=1");
    let waiting = {
        let rt = rt.clone();
        std::thread::spawn(move || get(&rt, "app1", b"s").map(|r| r.body))
    };
    std::thread::sleep(std::time::Duration::from_millis(50));
    rt.sleep("app1");
    assert_eq!(waiting.join().unwrap().unwrap(), b"count=2");
    assert!(!rt.is_warm("app1"));
    assert_eq!(
        body(&rt, "app1"),
        "count=3",
        "the image was taken after the request finished"
    );
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn concurrent_cold_requests_share_one_wake() {
    let (rt, root) = runtime("cold-race", EffectiveLimits::builtin_defaults());
    rt.bind_app("app1", "org1").unwrap();
    rt.deploy(
        "app1",
        "d1",
        &stage(&root, "d1", &counter_guest()),
        &DeployOptions::default(),
    )
    .unwrap();
    let threads: Vec<_> = (0..8)
        .map(|_| {
            let rt = rt.clone();
            std::thread::spawn(move || get(&rt, "app1", b"s").map(|r| r.meta.cold))
        })
        .collect();
    let cold = threads
        .into_iter()
        .map(|t| t.join().unwrap().unwrap())
        .filter(|c| *c)
        .count();
    assert_eq!(cold, 1, "one request woke the app; the others joined it");
    assert_eq!(body(&rt, "app1"), "count=9");
    assert_eq!(rt.stats().cold_wakes, 1);
    let _ = std::fs::remove_dir_all(root);
}
