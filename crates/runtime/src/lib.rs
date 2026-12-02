//! Lacho's execution layer: warm Wasmtime guests with addons, idle snapshots,
//! and usage metering.
//!
//! A socket guest is a future on the wasm executor. Waiting costs the
//! instance's memory. [`Runtime::serve`] still blocks for callers that are
//! not async; the edge uses [`Runtime::serve_async`].

mod addons;
mod app_id;
mod app_logs;
mod artifacts;
mod cabi_xfer;
mod clock;
mod egress;
mod env_crypto;
mod guest;
mod guest_exec;
mod merge;
pub mod limits;
mod memory_budget;
mod native_stack;
mod ops;
pub mod orgs;
mod policy;
mod pool;
mod secrets;
mod serve;
mod shared_wasi;
mod snapshot;
mod sock;
mod sqlite_door;
mod sqlite_job;
mod tls_relay;
mod vfs;
mod workers;

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicU64;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use wasmtime::{Config, Engine, InstanceAllocationStrategy, Linker, PoolingAllocationConfig};

pub use app_id::{validate_app_id, validate_app_id_reason, MAX_APP_ID_LEN};
pub use app_logs::LogLine;
pub use artifacts::{package_guest, valid_deploy_id, DeployOptions, GuestManifest, Manifest, BUILT_GUEST};

/// This Lacho's version and commit (`0.2.0+abc1234`). A built package
/// carries the one it was built with; a server takes only its own.
pub const LACHO_BUILD: &str = env!("LACHO_BUILD");
pub use egress::{EgressBlocklistConfig, EgressConfig, LocalOrigin};
pub use env_crypto::generate_key as generate_env_key;
pub use guest::{GuestFailure, MemoryPart};
pub use limits::{AddonSpec, AppLimits, EffectiveLimits, OnLimit, ResolvedLimits, UsageLimits};
pub use orgs::{AppUsage, Denied, LimitHit};
pub use pool::{AppUsageReport, OrgUsageReport, RuntimeStats};
pub use secrets::{valid_env_name, EnvMeta, MAX_ENV_KEYS};
pub use serve::{Reply, Request, ServeError, ServeMeta};

pub(crate) use guest::HostState;

/// Epoch deadline for addon stores: effectively none. Addon calls are bounded
/// by the guest request that made them.
pub(crate) const ADDON_EPOCH_DEADLINE: u64 = 1 << 40;

/// wasm32 maximum for one linear memory. Pooling needs a number; usage limits are the quota.
const WASM32_MAX_LINEAR_MEMORY: u64 = 4 * 1024 * 1024 * 1024;

/// Native stack a wasm call may use before Wasmtime stops it.
pub(crate) const WASM_STACK_MAX: usize = 8 * 1024 * 1024;

pub(crate) trait WasmtimeResult<T> {
    fn wt(self) -> anyhow::Result<T>;
}

impl<T> WasmtimeResult<T> for std::result::Result<T, wasmtime::Error> {
    fn wt(self) -> anyhow::Result<T> {
        self.map_err(anyhow::Error::from)
    }
}

pub fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

#[derive(Clone)]
pub struct RuntimeConfig {
    /// `{data_root}/{org}/{app}/` holds each app's releases, env, logs and addon data.
    pub data_root: PathBuf,
    /// Pooling slots (guest and addon instances together).
    pub max_instances: u32,
    /// Warm slots kept before idle LRU eviction.
    pub warm_max: usize,
    /// Total linear memory across every org. `None` = no host cap.
    pub host_memory_bytes: Option<u64>,
    pub defaults: EffectiveLimits,
    pub egress: EgressConfig,
    /// Addon kind → wasm file. A kind that is not listed does not exist.
    pub addon_wasm: HashMap<String, PathBuf>,
    /// Compiled addon modules, keyed by wasm hash and engine. `None` =
    /// `{data_root}/.cache/modules`.
    pub module_cache: Option<PathBuf>,
}

#[derive(Clone)]
pub struct Runtime {
    pub(crate) inner: Arc<Inner>,
}

pub(crate) struct Inner {
    pub cfg: RuntimeConfig,
    pub engine: Engine,
    /// Turn-style SDK guests. Host imports return before the call unwinds.
    pub linker: Linker<HostState>,
    /// Socket guests. `wait` and WASI polls are futures on this linker.
    pub guest_linker: Linker<HostState>,
    pub addon_modules: addons::AddonModules,
    pub egress: Arc<egress::EgressGate>,
    pub orgs: Arc<orgs::OrgTable>,
    pub warm: Mutex<HashMap<String, pool::Slot>>,
    /// One per app: held while its slot is created or torn down, so two
    /// instances never open the same addon data at once.
    pub gates: Mutex<HashMap<String, Arc<Mutex<()>>>>,
    pub guests: Mutex<HashMap<String, Arc<guest::LoadedGuest>>>,
    pub metrics: pool::Metrics,
    pub workers: workers::Workers,
}

/// Tables in a guest with every engine linked in (guest, SQLite, Valkey, Postgres).
const ONE_WASM_TABLES: u32 = 4;
/// Funcref entries a table may have.
const TABLE_ELEMENTS_MAX: usize = 100_000;
/// Threads one app's module may run on at once (guest + engines, with room
/// for more Postgres backends).
const THREADS_PER_APP: u32 = 8;

/// How many apps the pool is sized for when the configuration does not say:
/// what fits the address space with every app on `THREADS_PER_APP` threads.
pub const DEFAULT_MAX_INSTANCES: u32 = 2_000;

/// Guard region after each linear memory.
const MEMORY_GUARD: u64 = 64 * 1024;
/// Address space the pool's memory slots may reserve. A slot reserves 4 GiB
/// (a guest's memory may grow to that), and the GC heap of every thread of
/// an app takes a slot of the same size. A 47-bit address space (x86_64
/// Linux, macOS on Apple silicon) is 128 TiB; the other half is left to the
/// apps' shared memories, stacks and the rest of the process.
const MEMORY_POOL_ADDRESS_SPACE: u64 = 64 << 40;

/// Memory slots of the pool for `max_instances` apps: one per thread of each,
/// and no more than fit the address space. Asking for more does not start
/// (10,000 apps of 8 threads would reserve 320 TiB).
fn memory_slots(max_instances: u32) -> u32 {
    let fit = (MEMORY_POOL_ADDRESS_SPACE / (WASM32_MAX_LINEAR_MEMORY + MEMORY_GUARD)) as u32;
    let wanted = max_instances.saturating_mul(THREADS_PER_APP);
    if wanted > fit {
        tracing::warn!(
            "max_instances = {max_instances} needs {wanted} memory slots of 4 GiB of address space each; {fit} fit, about {} apps running at once",
            fit / THREADS_PER_APP
        );
    }
    wanted.min(fit)
}

pub fn build_engine(max_instances: u32) -> Result<Engine> {
    build_engine_for(max_instances, None)
}

/// [`build_engine`] compiling for `target` (a target triple such as
/// `x86_64-unknown-linux-gnu`) instead of this machine: what `lacho build`
/// compiles a server's guest with.
pub fn build_engine_for(max_instances: u32, target: Option<&str>) -> Result<Engine> {
    // A guest opening a file, or asking an open file its type, is answered on
    // its executor thread: microseconds, where the blocking pool costs more
    // than the call. Reads, writes and syncs keep going to the pool.
    wasmtime_wasi::filesystem::set_inline_metadata(true);
    let mut config = Config::new();
    if let Some(target) = target {
        config.target(target).wt().with_context(|| format!("compile for {target}"))?;
    }
    config.wasm_component_model(true);
    config.wasm_component_model_async(true);
    config.wasm_component_model_async_stackful(true);
    config.wasm_component_model_threading(true);
    config.wasm_component_model_map(true);
    config.wasm_component_model_implements(true);
    // Epoch ticks bound a request. Per-instruction fuel made a warm page
    // hundreds of milliseconds; CPU is metered from wall time instead.
    config.consume_fuel(false);
    config.epoch_interruption(true);
    config.memory_init_cow(true);
    // One shared linear memory per app: the guest and its engines (each on
    // its own thread) import it, so a database call never blocks the guest.
    config.wasm_threads(true);
    config.shared_memory(true);
    config.max_wasm_stack(WASM_STACK_MAX);
    config.async_stack_size(16 * 1024 * 1024);
    config.memory_reservation(WASM32_MAX_LINEAR_MEMORY);
    config.memory_guard_size(MEMORY_GUARD);

    let mut pool = PoolingAllocationConfig::default();
    // A guest component is several core modules. `max_instances` is how many
    // guests run at once. Memory slots stay at that count: each one reserves 4GiB.
    let modules = max_instances.saturating_mul(4).max(max_instances.saturating_mul(THREADS_PER_APP));
    pool.total_core_instances(modules);
    // Every thread of an app's module (guest + one per engine) is an instance;
    // each holds a GC heap slot for wasm exceptions next to the app's one
    // shared memory.
    pool.total_memories(memory_slots(max_instances));
    // One-wasm guests carry a funcref table per merged engine: guest +
    // SQLite + Valkey + Postgres.
    pool.max_tables_per_module(ONE_WASM_TABLES);
    // Postgres alone is ~25k functions; the merged vmctx is ~1.2MiB. A
    // framework's guest with Postgres (Laravel for Rust) is ~2.2MiB.
    pool.max_core_instance_size(4 * 1024 * 1024);
    pool.total_tables(modules.saturating_mul(ONE_WASM_TABLES));
    // A framework's guest has many functions reached through its table
    // (Laravel for Rust: 28k entries); Wasmtime's default stops at 20k. The
    // slots are reserved address space; a module touches what it declares.
    pool.table_elements(TABLE_ELEMENTS_MAX);
    pool.total_gc_heaps(modules);
    pool.max_memory_size(WASM32_MAX_LINEAR_MEMORY as usize);
    pool.max_unused_warm_slots(max_instances);
    config.allocation_strategy(InstanceAllocationStrategy::Pooling(pool));
    Engine::new(&config).wt().context("build Wasmtime engine")
}

impl Runtime {
    pub fn new(cfg: RuntimeConfig) -> Result<Self> {
        let engine = build_engine(cfg.max_instances)?;
        let linker = guest::build_linker(&engine)?;
        let guest_linker = guest::build_socket_linker(&engine)?;
        let cache = cfg
            .module_cache
            .clone()
            .unwrap_or_else(|| cfg.data_root.join(".cache").join("modules"));
        let addon_modules = addons::AddonModules::load(&engine, &cfg.addon_wasm, Some(&cache))?;
        let egress = Arc::new(egress::EgressGate::new(&cfg.egress)?);
        std::fs::create_dir_all(&cfg.data_root)
            .with_context(|| format!("create {}", cfg.data_root.display()))?;
        let orgs = Arc::new(orgs::OrgTable::new(
            cfg.data_root.clone(),
            cfg.host_memory_bytes,
        ));
        let rt = Runtime {
            inner: Arc::new(Inner {
                cfg,
                engine,
                linker,
                guest_linker,
                addon_modules,
                egress,
                orgs,
                warm: Mutex::new(HashMap::new()),
                gates: Mutex::new(HashMap::new()),
                guests: Mutex::new(HashMap::new()),
                metrics: pool::Metrics::default(),
                workers: workers::Workers::shared(),
            }),
        };
        rt.spawn_epoch_ticker();
        rt.spawn_sweeper();
        Ok(rt)
    }

    fn spawn_epoch_ticker(&self) {
        let engine = self.inner.engine.clone();
        let weak = Arc::downgrade(&self.inner);
        thread::Builder::new()
            .name("lacho-epoch".into())
            .spawn(move || {
                while weak.strong_count() > 0 {
                    thread::sleep(Duration::from_millis(guest::EPOCH_TICK_MS));
                    engine.increment_epoch();
                }
            })
            .expect("spawn epoch ticker");
    }

    pub fn orgs(&self) -> &orgs::OrgTable {
        &self.inner.orgs
    }

    pub fn defaults(&self) -> &EffectiveLimits {
        &self.inner.cfg.defaults
    }

    pub fn addon_kinds(&self) -> Vec<String> {
        let mut kinds: Vec<String> = self.inner.cfg.addon_wasm.keys().cloned().collect();
        kinds.sort();
        kinds
    }

    pub(crate) fn app_dir(&self, app_id: &str) -> Result<PathBuf> {
        if !validate_app_id(app_id) {
            anyhow::bail!("invalid app id `{app_id}`");
        }
        self.inner
            .orgs
            .app_dir_for_id(app_id)
            .ok_or_else(|| anyhow::anyhow!("app `{app_id}` is not bound to an org"))
    }

    /// Directory of the live release, for static serving.
    pub fn current_release(&self, app_id: &str) -> Option<PathBuf> {
        let dir = self.app_dir(app_id).ok()?;
        let current = artifacts::current_dir(&dir);
        current.exists().then_some(current)
    }

    // ------------------------------------------------------------------
    // Apps and limits
    // ------------------------------------------------------------------

    pub fn bind_app(&self, app_id: &str, org_id: &str) -> Result<()> {
        if !validate_app_id(app_id) {
            anyhow::bail!("invalid app id `{app_id}`");
        }
        if self.inner.orgs.org_id_for(app_id).as_deref() != Some(org_id) {
            self.evict(app_id);
        }
        self.inner.orgs.bind_app(app_id, org_id)
    }

    pub fn set_org_limits(&self, org_id: &str, limits: UsageLimits) -> Result<()> {
        self.inner.orgs.set_org_limits(org_id, limits)
    }

    pub fn set_app_limits(&self, app_id: &str, limits: UsageLimits) -> Result<()> {
        self.inner.orgs.set_app_limits(app_id, limits)
    }

    pub fn policy(&self, app_id: &str) -> Result<EffectiveLimits> {
        let dir = self.app_dir(app_id)?;
        policy::effective(&dir, self.inner.cfg.defaults.clone())
    }

    pub fn policy_override(&self, app_id: &str) -> Result<AppLimits> {
        policy::read_override(&self.app_dir(app_id)?)
    }

    /// Replace the app's policy override. The slot restarts with it.
    pub fn set_policy(&self, app_id: &str, over: &AppLimits) -> Result<()> {
        EffectiveLimits::merge(self.inner.cfg.defaults.clone(), over)?;
        for spec in over.addons.iter().flatten() {
            if self.inner.addon_modules.get(&spec.kind).is_none() {
                anyhow::bail!("addon `{}` is not installed on this host", spec.kind);
            }
        }
        policy::write_override(&self.app_dir(app_id)?, over)?;
        self.restart(app_id);
        Ok(())
    }

    // ------------------------------------------------------------------
    // Deploys
    // ------------------------------------------------------------------

    /// Addon kinds attached to the app (its effective policy).
    pub(crate) fn attached_kinds(&self, app_dir: &Path) -> Vec<String> {
        policy::effective(app_dir, self.inner.cfg.defaults.clone())
            .map(|l| l.addons.iter().map(|a| a.kind.clone()).collect())
            .unwrap_or_default()
    }

    /// `Err` when the app's current release cannot run on this runtime: its
    /// guest was built in a format this version no longer loads (an older
    /// Lacho's). `Ok` when it loads, or when the app has no release.
    pub fn current_release_loads(&self, app_id: &str) -> Result<()> {
        let dir = self.app_dir(app_id)?;
        if !artifacts::current_dir(&dir).join("guest.wasm").is_file() {
            return Ok(());
        }
        artifacts::load_module(&self.inner.engine, &dir).map(drop)
    }

    /// Install a staged build as the live release. See [`artifacts`] for the layout.
    pub fn deploy(
        &self,
        app_id: &str,
        deploy_id: &str,
        stage: &Path,
        opts: &DeployOptions,
    ) -> Result<Manifest> {
        let dir = self.app_dir(app_id)?;
        let attached = self.attached_kinds(&dir);
        let manifest = artifacts::install(
            &self.inner.engine,
            &self.inner.guest_linker,
            &dir,
            deploy_id,
            stage,
            opts,
            &attached,
        )?;
        self.inner
            .guests
            .lock()
            .expect("guests poisoned")
            .remove(app_id);
        self.evict(app_id);
        if manifest.guest.is_some() {
            self.prepare_boot(app_id).with_context(|| {
                format!("{app_id}: first boot after deploy {deploy_id}")
            })?;
        }
        let _ = app_logs::append(&dir, "info", "host", &format!("deployed {deploy_id}"));
        Ok(manifest)
    }

    pub fn manifest(&self, app_id: &str) -> Result<Option<Manifest>> {
        artifacts::read_manifest(&self.app_dir(app_id)?)
    }

    /// Boot the guest fresh on the next request.
    pub fn reload(&self, app_id: &str) {
        self.restart(app_id);
    }

    /// Remove everything the app owns. Addon data must be removed first
    /// with [`Runtime::remove_addon_data`].
    pub fn delete_app(&self, app_id: &str) -> Result<()> {
        let dir = self.app_dir(app_id)?;
        self.evict(app_id);
        self.inner
            .guests
            .lock()
            .expect("guests poisoned")
            .remove(app_id);
        self.inner.orgs.unbind_app(app_id);
        artifacts::wipe_app_owned(&dir)
    }

    /// Delete one addon's data directory and image.
    pub fn remove_addon_data(&self, app_id: &str, kind: &str) -> Result<()> {
        let dir = self.app_dir(app_id)?;
        self.evict(app_id);
        addons::wipe_durable(&dir, kind)
    }

    // ------------------------------------------------------------------
    // Env
    // ------------------------------------------------------------------

    pub fn install_env_key(&self, app_id: &str, key: &str) -> Result<()> {
        secrets::install_key(&self.app_dir(app_id)?, key)
    }

    pub fn set_env(&self, app_id: &str, env: HashMap<String, String>) -> Result<usize> {
        let dir = self.app_dir(app_id)?;
        if !secrets::has_key(&dir) {
            anyhow::bail!("app has no env key");
        }
        let n = secrets::merge(&dir, app_id, env)?;
        self.restart(app_id);
        Ok(n)
    }

    pub fn delete_env(&self, app_id: &str, keys: &[String]) -> Result<usize> {
        let dir = self.app_dir(app_id)?;
        let n = secrets::remove(&dir, app_id, keys)?;
        self.restart(app_id);
        Ok(n)
    }

    pub fn env_meta(&self, app_id: &str) -> Result<EnvMeta> {
        secrets::meta(&self.app_dir(app_id)?)
    }

    pub fn env_values(&self, app_id: &str) -> Result<HashMap<String, String>> {
        let dir = self.app_dir(app_id)?;
        if !secrets::has_key(&dir) {
            return Ok(HashMap::new());
        }
        secrets::load(&dir, app_id)
    }

    // ------------------------------------------------------------------
    // Logs
    // ------------------------------------------------------------------

    pub fn logs(&self, app_id: &str, limit: usize) -> Result<Vec<LogLine>> {
        app_logs::read_logs(&self.app_dir(app_id)?, limit.clamp(1, 1000))
    }

    pub fn log(&self, app_id: &str, level: &str, source: &str, msg: &str) {
        if let Ok(dir) = self.app_dir(app_id) {
            let _ = app_logs::append(&dir, level, source, msg);
        }
    }

    /// Add build duration to this period's usage. No-op until the app is bound to an org.
    pub fn record_build(&self, app_id: &str, ms: u64) {
        self.inner.orgs.record_build(app_id, ms);
    }

    // ------------------------------------------------------------------
    // In-process origins
    // ------------------------------------------------------------------

    /// Answer guest fetches for these hostnames in-process (the control-plane API).
    pub fn register_origin(
        &self,
        hosts: impl IntoIterator<Item = impl Into<String>>,
        handler: LocalOrigin,
    ) {
        self.inner.egress.register_origin(hosts, handler);
    }

    /// Send apps' TLS connections for these hostnames to `addr` instead of
    /// the address DNS gives (a service on the operator's network, a test
    /// server).
    pub fn register_stream_origin(
        &self,
        hosts: impl IntoIterator<Item = impl Into<String>>,
        addr: std::net::SocketAddr,
    ) {
        self.inner.egress.register_stream_origin(hosts, addr);
    }

    // ------------------------------------------------------------------
    // Shutdown
    // ------------------------------------------------------------------

    /// Snapshot every warm slot and flush usage. Call before exit.
    pub fn shutdown(&self) {
        self.snapshot_all();
        self.inner.orgs.flush();
    }
}

pub(crate) fn new_last_used() -> Arc<AtomicU64> {
    guest::new_last_used(now_ms())
}

#[cfg(test)]
mod engine_tests {
    use super::*;

    /// The server's default builds an engine: its memory pool fits the
    /// address space. A small pool is as large as it was asked to be.
    #[test]
    fn the_default_engine_fits_the_address_space() {
        build_engine(DEFAULT_MAX_INSTANCES).expect("engine for the default number of apps");
        // Asked for more than fits (10,000 was the default): it still starts.
        build_engine(10_000).expect("engine for 10,000 apps");
        assert_eq!(memory_slots(8), 8 * THREADS_PER_APP);
        assert_eq!(memory_slots(DEFAULT_MAX_INSTANCES), DEFAULT_MAX_INSTANCES * THREADS_PER_APP);
        let most = u64::from(memory_slots(u32::MAX));
        assert!(most * (WASM32_MAX_LINEAR_MEMORY + MEMORY_GUARD) <= MEMORY_POOL_ADDRESS_SPACE);
        assert!(most >= 2_000 * u64::from(THREADS_PER_APP), "fewer than 2,000 apps fit: {most} slots");
    }
}
