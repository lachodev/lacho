use std::fs;
use std::path::{Path, PathBuf};

use lacho_addon_protocol::{decode_reply, encode_call, Call, Reply, Value};
use wasmtime::{Config, Engine};

use crate::addons::AddonInstance;
use crate::memory_budget::AppMemoryBudget;

fn toolchain_valkey() -> Option<PathBuf> {
    let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    let candidates = [
        manifest_dir.join("../../.toolchain/lacho-valkey.wasm"),
        manifest_dir.join("../.toolchain/lacho-valkey.wasm"),
        manifest_dir.join(".toolchain/lacho-valkey.wasm"),
    ];
    for p in candidates {
        if p.is_file() {
            return Some(p);
        }
    }
    None
}

fn call_wire(inst: &mut AddonInstance, bytes: &[u8]) -> Vec<u8> {
    let req = encode_call(&Call {
        method: "wire".into(),
        args: Value::Map(vec![("bytes".into(), Value::Bytes(bytes.to_vec()))]),
    })
    .expect("encode call");
    let (resp_bytes, _) = inst.call_packet(&req, 1_000_000_000);
    let resp = decode_reply(&resp_bytes.expect("call packet")).expect("decode reply");
    match resp {
        Reply::Ok(Value::Bytes(b) | Value::Text(b)) => b,
        other => panic!("expected bytes reply, got {other:?}"),
    }
}

#[test]
fn valkey_ping_set_get() {
    let Some(wasm) = toolchain_valkey() else {
        tracing::warn!("skip: .toolchain/lacho-valkey.wasm not built");
        return;
    };
    let mut config = Config::new();
    config.consume_fuel(true);
    let engine = Engine::new(&config).expect("engine");
    let (module, runtime_id) =
        crate::snapshot::module_from_file(&engine, &wasm).expect("compile valkey");

    let data_dir = std::env::temp_dir().join(format!(
        "lacho-valkey-basic-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis()
    ));
    let _ = fs::remove_dir_all(&data_dir);
    let budget = AppMemoryBudget::new(256 * 1024 * 1024);

    let mut inst = AddonInstance::wake(
        &engine,
        &module,
        "valkey",
        data_dir.clone(),
        &runtime_id,
        None,
        budget,
    )
    .expect("wake");

    let pong = call_wire(&mut inst, b"*1\r\n$4\r\nPING\r\n");
    assert_eq!(pong, b"+PONG\r\n");

    let set_res = call_wire(&mut inst, b"*3\r\n$3\r\nSET\r\n$3\r\nfoo\r\n$3\r\nbar\r\n");
    assert_eq!(set_res, b"+OK\r\n");

    let get_res = call_wire(&mut inst, b"*2\r\n$3\r\nGET\r\n$3\r\nfoo\r\n");
    assert_eq!(get_res, b"$3\r\nbar\r\n");

    let _ = fs::remove_dir_all(&data_dir);
}

#[test]
fn valkey_snapshot_restore_keeps_data() {
    let Some(wasm) = toolchain_valkey() else {
        tracing::warn!("skip: .toolchain/lacho-valkey.wasm not built");
        return;
    };
    let mut config = Config::new();
    config.consume_fuel(true);
    let engine = Engine::new(&config).expect("engine");
    let (module, runtime_id) =
        crate::snapshot::module_from_file(&engine, &wasm).expect("compile valkey");

    let temp_root = std::env::temp_dir().join(format!(
        "lacho-valkey-snap-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis()
    ));
    let durable_dir = temp_root.join("durable");
    let data_dir = durable_dir.join("valkey");
    let image_dir = durable_dir.join("image");
    fs::create_dir_all(&image_dir).expect("create image dir");

    let budget = AppMemoryBudget::new(256 * 1024 * 1024);
    let mut inst = AddonInstance::wake(
        &engine,
        &module,
        "valkey",
        data_dir.clone(),
        &runtime_id,
        None,
        budget.fork(),
    )
    .expect("wake");

    let set_res = call_wire(
        &mut inst,
        b"*3\r\n$3\r\nSET\r\n$5\r\nhello\r\n$5\r\nworld\r\n",
    );
    assert_eq!(set_res, b"+OK\r\n");

    // Save heap snapshot image
    let snap_path = crate::snapshot::image_path(&durable_dir, "valkey");
    match inst
        .dump_image(&durable_dir, "deploy-1", crate::snapshot::never_cancel())
        .expect("dump image")
    {
        crate::snapshot::DumpResult::Bytes(bytes) => {
            crate::snapshot::write_image(&snap_path, &bytes, crate::snapshot::never_cancel())
                .expect("write image");
        }
        crate::snapshot::DumpResult::Cancelled => unreachable!(),
    }

    drop(inst);

    assert!(snap_path.is_file(), "snap file must exist");

    let started = std::time::Instant::now();
    let mut restored = AddonInstance::wake_from_snapshot(
        &engine,
        &module,
        "valkey",
        data_dir.clone(),
        &snap_path,
        "deploy-1",
        &runtime_id,
        None,
        budget,
    )
    .expect("wake from snapshot");
    let elapsed = started.elapsed();
    tracing::info!("[lacho-valkey] snapshot wake took {:?}", elapsed);

    let get_res = call_wire(&mut restored, b"*2\r\n$3\r\nGET\r\n$5\r\nhello\r\n");
    assert_eq!(get_res, b"$5\r\nworld\r\n");

    let _ = fs::remove_dir_all(&temp_root);
}

#[test]
fn valkey_rdb_fallback_keeps_data() {
    let Some(wasm) = toolchain_valkey() else {
        tracing::warn!("skip: .toolchain/lacho-valkey.wasm not built");
        return;
    };
    let mut config = Config::new();
    config.consume_fuel(true);
    let engine = Engine::new(&config).expect("engine");
    let (module, runtime_id) =
        crate::snapshot::module_from_file(&engine, &wasm).expect("compile valkey");

    let temp_root = std::env::temp_dir().join(format!(
        "lacho-valkey-rdb-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis()
    ));
    let durable_dir = temp_root.join("durable");
    let data_dir = durable_dir.join("valkey");
    fs::create_dir_all(&data_dir).expect("create data dir");

    let budget = AppMemoryBudget::new(256 * 1024 * 1024);
    let mut inst = AddonInstance::wake(
        &engine,
        &module,
        "valkey",
        data_dir.clone(),
        &runtime_id,
        None,
        budget.fork(),
    )
    .expect("wake");

    let set_res = call_wire(
        &mut inst,
        b"*3\r\n$3\r\nSET\r\n$6\r\nuser:1\r\n$6\r\nferhat\r\n",
    );
    assert_eq!(set_res, b"+OK\r\n");

    // prepare_drop triggers rdbSave to /data/dump.rdb
    inst.prepare_drop();
    drop(inst);

    let rdb_path = data_dir.join("dump.rdb");
    assert!(rdb_path.is_file(), "dump.rdb must exist after prepare_drop");

    // Cold wake without heap snapshot (simulates cold wake or deploy bump)
    let started = std::time::Instant::now();
    let mut cold_inst = AddonInstance::wake(
        &engine,
        &module,
        "valkey",
        data_dir.clone(),
        &runtime_id,
        None,
        budget,
    )
    .expect("wake cold");
    let elapsed = started.elapsed();
    tracing::info!("[lacho-valkey] RDB cold wake took {:?}", elapsed);

    let get_res = call_wire(&mut cold_inst, b"*2\r\n$3\r\nGET\r\n$6\r\nuser:1\r\n");
    assert_eq!(get_res, b"$6\r\nferhat\r\n");

    let _ = fs::remove_dir_all(&temp_root);
}
