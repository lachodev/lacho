//! Measures the runtime framework tax of separate WASM instances.
//!
//! This intentionally uses an empty one-memory addon: no SQLite connection,
//! allocator activity, or application data. Those belong to the addon's
//! workload and would exist when embedded too. Reported deltas isolate the
//! Store + Instance + linear-memory-slot machinery.

use std::env;
use std::hint::black_box;
use std::process::Command;

use wasmtime::{Config, Engine, InstanceAllocationStrategy, Linker, Module};
use wasmtime::{PoolingAllocationConfig, Store};

const EMPTY_ADDON: &str = r#"
    (module
      (memory (export "memory") 1 512)
      (func (export "ping") (result i32) i32.const 0))
"#;

fn rss_kb() -> anyhow::Result<u64> {
    let output = Command::new("ps")
        .args(["-o", "rss=", "-p", &std::process::id().to_string()])
        .output()?;
    let text = String::from_utf8(output.stdout)?;
    Ok(text.trim().parse()?)
}

fn main() -> anyhow::Result<()> {
    let instances = env::args()
        .nth(1)
        .map(|value| value.parse())
        .transpose()?
        .unwrap_or(1_000u32);

    let mut config = Config::new();
    config.consume_fuel(true);
    config.memory_init_cow(true);
    config.static_memory_maximum_size(32 * 1024 * 1024);
    config.memory_guard_size(64 * 1024);
    let mut pool = PoolingAllocationConfig::default();
    pool.total_core_instances(instances);
    pool.total_memories(instances);
    pool.total_tables(instances);
    pool.total_gc_heaps(instances);
    pool.max_memory_size(32 * 1024 * 1024);
    pool.max_unused_warm_slots(instances);
    config.allocation_strategy(InstanceAllocationStrategy::Pooling(pool));

    let engine = Engine::new(&config)?;
    let module = Module::new(&engine, EMPTY_ADDON)?;
    let linker = Linker::<()>::new(&engine);
    let baseline_kb = rss_kb()?;

    let mut stores = Vec::with_capacity(instances as usize);
    for _ in 0..instances {
        stores.push(Store::new(&engine, ()));
    }
    let stores_kb = rss_kb()?;

    for store in &mut stores {
        store.set_fuel(u64::MAX)?;
        let instance = linker.instantiate(store, &module)?;
        black_box(instance);
    }
    let instances_kb = rss_kb()?;

    let store_delta = stores_kb.saturating_sub(baseline_kb);
    let instance_delta = instances_kb.saturating_sub(stores_kb);
    let total_delta = instances_kb.saturating_sub(baseline_kb);
    println!(
        concat!(
            "{{\n",
            "  \"instances\": {instances},\n",
            "  \"baseline_rss_mb\": {baseline_mb:.1},\n",
            "  \"stores_rss_mb\": {stores_mb:.1},\n",
            "  \"instances_rss_mb\": {instances_mb:.1},\n",
            "  \"store_tax_kb_per_app\": {store_per:.1},\n",
            "  \"instance_tax_kb_per_app\": {instance_per:.1},\n",
            "  \"total_tax_kb_per_app\": {total_per:.1}\n",
            "}}"
        ),
        instances = instances,
        baseline_mb = baseline_kb as f64 / 1024.0,
        stores_mb = stores_kb as f64 / 1024.0,
        instances_mb = instances_kb as f64 / 1024.0,
        store_per = store_delta as f64 / instances as f64,
        instance_per = instance_delta as f64 / instances as f64,
        total_per = total_delta as f64 / instances as f64,
    );
    black_box(stores);
    Ok(())
}
