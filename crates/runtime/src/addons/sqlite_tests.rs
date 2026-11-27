use std::fs;
use std::path::{Path, PathBuf};

use wasmtime::{Config, Engine};

use crate::addons::AddonInstance;
use crate::memory_budget::AppMemoryBudget;

fn toolchain_sqlite() -> Option<PathBuf> {
    let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    let candidates = [
        manifest_dir.join("../../.toolchain/lacho-sqlite.wasm"),
        manifest_dir.join("../.toolchain/lacho-sqlite.wasm"),
        manifest_dir.join(".toolchain/lacho-sqlite.wasm"),
    ];
    candidates.into_iter().find(|p| p.is_file())
}

#[test]
fn sqlite_open_dump_restore_abandon() {
    let Some(wasm) = toolchain_sqlite() else {
        return;
    };
    let mut config = Config::new();
    config.consume_fuel(true);
    let engine = Engine::new(&config).unwrap();
    let (module, runtime_id) = crate::snapshot::module_from_file(&engine, &wasm).unwrap();
    let temp_root = std::env::temp_dir().join(format!(
        "lacho-sqlite-snap-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis()
    ));
    let durable_dir = temp_root.join("durable");
    let data_dir = durable_dir.join("sqlite");
    fs::create_dir_all(durable_dir.join("image")).unwrap();
    let budget = AppMemoryBudget::new(256 * 1024 * 1024);
    let mut inst = AddonInstance::wake(
        &engine,
        &module,
        "sqlite",
        data_dir.clone(),
        &runtime_id,
        None,
        budget.fork(),
    )
    .unwrap();
    let snap_path = crate::snapshot::image_path(&durable_dir, "sqlite");
    match inst
        .dump_image(&durable_dir, "d1", crate::snapshot::never_cancel())
        .unwrap()
    {
        crate::snapshot::DumpResult::Bytes(bytes) => {
            crate::snapshot::write_image(&snap_path, &bytes, crate::snapshot::never_cancel())
                .unwrap();
        }
        crate::snapshot::DumpResult::Cancelled => unreachable!(),
    }
    drop(inst);
    AddonInstance::wake_from_snapshot(
        &engine,
        &module,
        "sqlite",
        data_dir,
        &snap_path,
        "d2",
        &runtime_id,
        None,
        budget,
    )
    .expect("sqlite snapshot restore across app deploys");
    let _ = fs::remove_dir_all(&temp_root);
}
