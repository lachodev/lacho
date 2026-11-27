//! In-guest WASM addons loaded beside the app instance (same hot/cold lifecycle).
//!
//! The host does **not** care what an addon is. On idle it memory-snapshots
//! every addon, including Postgres. A Postgres image also stores the WASI
//! file table so the restored heap can seek the same descriptors.
//! Guests reach addons only through the generic `lacho_host::addon_call` import.
//!
//! New addons: implement the `lacho_addon_*` exports, ship a `*.wasm`, and set
//! `[addons.<kind>]` to that file in host.toml. If a kind is not listed, it
//! does not exist on this host.

mod backends;
mod instance;
pub(crate) mod merged;
pub(crate) mod shared;
mod turns;
pub use shared::{AppMemory, MemoryGate};
pub(crate) mod pglite;
mod pgwire;

#[cfg(test)]
mod backends_tests;
#[cfg(test)]
mod sqlite_tests;
#[cfg(test)]
mod valkey_tests;

pub(crate) use pgwire::decode_simple as decode_postgres_simple;

pub use instance::{AddonInstance, SharedAddon};

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};

use anyhow::{Context, Result};
use wasmtime::{Engine, Module};

use crate::limits::AddonSpec;
use crate::memory_budget::AppMemoryBudget;
use crate::snapshot;

/// Kind-agnostic handle the host can freeze on idle.
pub trait LiveAddon: Send + Sync {
    fn kind(&self) -> &str;
    fn dump_image(
        &self,
        durable_dir: &Path,
        deploy_id: &str,
        cancel: &AtomicBool,
    ) -> Result<snapshot::DumpResult>;
}

struct NamedAddonHandle {
    kind: String,
    shared: SharedAddon,
}

impl LiveAddon for NamedAddonHandle {
    fn kind(&self) -> &str {
        &self.kind
    }

    fn dump_image(
        &self,
        durable_dir: &Path,
        deploy_id: &str,
        cancel: &AtomicBool,
    ) -> Result<snapshot::DumpResult> {
        self.shared
            .lock()
            .map_err(|_| anyhow::anyhow!("addon lock poisoned"))?
            .dump_image(durable_dir, deploy_id, cancel)
    }
}

/// An engine that answers several calls at once: its primary thread and
/// its reader threads, each an instance of the app's module on the app's
/// memory. A call goes to a free reader first, which answers a plain read
/// and declines anything else, so the primary stays free for writes.
struct EnginePool {
    kind: String,
    primary: SharedAddon,
    /// Reader threads by slot - 1, started on first use.
    readers: Vec<Mutex<Option<AddonInstance>>>,
    /// Top of each reader's C stack.
    stacks: Vec<i32>,
    engine: Engine,
    module: Module,
    data_dir: PathBuf,
    runtime_id: String,
    memory_budget: AppMemoryBudget,
    app_memory: AppMemory,
    wasi: Arc<crate::shared_wasi::SharedWasi>,
    turns: Arc<turns::Turns>,
}

impl EnginePool {
    /// The reply, and the time the engine ran for it (nanoseconds).
    fn run(&self, packet: &[u8]) -> (Result<Vec<u8>, String>, u64) {
        let mut spent = 0;
        for (i, reader) in self.readers.iter().enumerate() {
            let Ok(mut reader) = reader.try_lock() else {
                continue;
            };
            if reader.is_none() {
                match self.start_reader(i) {
                    Ok(inst) => *reader = Some(inst),
                    Err(e) => {
                        tracing::warn!("{}: reader thread {} did not start: {e:#}", self.kind, i + 1);
                        break;
                    }
                }
            }
            let (result, ran) = reader.as_mut().expect("reader started").call_reader(packet);
            spent += ran;
            match result {
                Ok(Some(reply)) => return (Ok(reply), spent),
                // Not a plain read: every reader would say the same.
                Ok(None) => break,
                Err(e) => {
                    tracing::warn!("{}: reader thread {} failed: {e:#}", self.kind, i + 1);
                    *reader = None;
                    break;
                }
            }
        }
        let Ok(mut primary) = self.primary.lock() else {
            return (Err(format!("addon `{}` is unavailable", self.kind)), spent);
        };
        let (result, ran) = primary.call_packet(packet);
        (result.map_err(|e| format!("{e:#}")), spent + ran)
    }

    fn start_reader(&self, i: usize) -> Result<AddonInstance> {
        AddonInstance::instantiate_reader(
            &self.engine,
            &self.module,
            &self.kind,
            self.data_dir.clone(),
            &self.runtime_id,
            self.memory_budget.fork(),
            &self.app_memory,
            &self.wasi,
            &self.turns,
            i as u32 + 1,
            self.stacks[i],
        )
    }

    /// Wait until no reader thread is inside a call, and keep them out.
    fn hold_readers(&self) -> Vec<std::sync::MutexGuard<'_, Option<AddonInstance>>> {
        self.readers
            .iter()
            .map(|r| r.lock().unwrap_or_else(|e| e.into_inner()))
            .collect()
    }
}

/// All addons attached to one warm app. Snapshot/restore is always “all of them.”
pub struct AddonBundle {
    live: Vec<Arc<dyn LiveAddon>>,
    by_kind: HashMap<String, SharedAddon>,
    /// Engines with reader threads, by kind.
    pools: HashMap<String, EnginePool>,
    /// Postgres with a backend per connection.
    pg: Option<backends::PgPool>,
    /// Last memory size seen per kind. An engine busy with a query holds its
    /// lock; size reads must not wait for it.
    sizes: Mutex<HashMap<String, usize>>,
}

impl AddonBundle {
    pub fn empty() -> Self {
        Self {
            live: Vec::new(),
            by_kind: HashMap::new(),
            pools: HashMap::new(),
            pg: None,
            sizes: Mutex::new(HashMap::new()),
        }
    }

    pub fn get(&self, kind: &str) -> Option<SharedAddon> {
        self.by_kind.get(kind).cloned()
    }

    /// Run one `OP_ADDON` payload. Returns the reply packet and the time the
    /// addon ran for it (nanoseconds).
    pub(crate) fn run_op(&self, payload: &[u8]) -> (Result<Vec<u8>, String>, u64) {
        let Some((kind, packet)) = lacho_guest_io::abi::parse_addon_op(payload) else {
            return (Err("bad addon request".into()), 0);
        };
        if let Some(pool) = self.pools.get(kind) {
            return pool.run(packet);
        }
        if let (Some(pg), "postgres") = (&self.pg, kind) {
            return pg.run(packet);
        }
        let Some(addon) = self.get(kind) else {
            return (
                Err(format!("addon `{kind}` is not attached to this app")),
                0,
            );
        };
        let Ok(mut addon) = addon.lock() else {
            return (Err(format!("addon `{kind}` is unavailable")), 0);
        };
        let (result, ran) = addon.call_packet(packet);
        (result.map_err(|e| format!("{e:#}")), ran)
    }

    /// The guest closed outbound connection `conn`. Postgres ends the
    /// session it kept for it.
    pub(crate) fn hang_up(&self, conn: u32) {
        if let Some(pg) = &self.pg {
            pg.hang_up(conn);
        }
    }

    /// Wake every engine as a thread of the guest's threaded module, on the
    /// app's shared memory. `restore`: each engine's globals, tables and fds
    /// come from `image/<kind>.snap` and the bytes with the guest's image
    /// (behind the memory gate); else the first engine writes the module's
    /// data and runs its start code once, then every engine opens its files.
    #[allow(clippy::too_many_arguments)]
    pub fn wake_shared(
        engine: &Engine,
        module: &Module,
        runtime_id: &str,
        modules: &AddonModules,
        durable_dir: &Path,
        app_id: &str,
        specs: &[AddonSpec],
        memory_budget: &AppMemoryBudget,
        app_memory: &AppMemory,
        restore: bool,
    ) -> Result<Self> {
        let mut engines = Vec::new();
        for spec in specs {
            let kind = spec.kind.as_str();
            let data_dir = AddonInstance::data_dir(durable_dir, kind);
            // The Postgres prefix tree matches our own build.
            let prefix = if kind == "postgres" {
                crate::merge::find_toolchain()
                    .map(|tc| tc.join(crate::merge::POSTGRES_OWN_PREFIX))
                    .filter(|p| p.is_dir())
            } else {
                modules.get(kind).and_then(|l| l.prefix_dir())
            };
            let svc = if restore {
                AddonInstance::wake_shared_from_snapshot(
                    engine,
                    module,
                    kind,
                    data_dir,
                    &snapshot::image_path(durable_dir, kind),
                    runtime_id,
                    prefix.as_deref(),
                    memory_budget.fork(),
                    app_memory,
                )?
            } else {
                AddonInstance::instantiate_on(
                    engine,
                    module,
                    kind,
                    data_dir,
                    runtime_id,
                    prefix.as_deref(),
                    memory_budget.fork(),
                    app_memory,
                )?
            };
            engines.push((kind.to_string(), svc));
        }
        // Postgres' static memory as the data segments leave it: what each
        // of its backends starts from.
        let mut pg_image = None;
        if !restore {
            if let Some((_, first)) = engines.first_mut() {
                first.init_shared_memory()?;
            }
            for (kind, svc) in &mut engines {
                if kind == "postgres" {
                    pg_image = svc.pg_process_image().with_context(|| format!("{app_id}: postgres process image"))?;
                }
                svc.run_own_start().with_context(|| format!("{app_id}: start {kind}"))?;
                svc.open_cold().with_context(|| format!("{app_id}: open {kind}"))?;
            }
        }
        let mut bundle = Self::empty();
        for (kind, mut svc) in engines {
            tracing::info!("{app_id}: engine {kind} on its own thread of the app's module (restored={restore})");
            // An engine that can read on several threads gets them.
            let readers = if svc.has_readers() {
                let turns = turns::Turns::new();
                let wasi = svc.lead_readers(Arc::clone(&turns));
                // Cold: the engine allocates the reader stacks now. Restored:
                // they are in its image.
                let stacks = if restore {
                    svc.restored_reader_stacks()
                } else {
                    svc.reader_stacks()
                        .with_context(|| format!("{app_id}: {kind} reader stacks"))?
                };
                Some((turns, wasi, stacks))
            } else {
                None
            };
            // Postgres gets a backend per connection: this instance leads
            // them, the others attach on first use.
            let backends = if kind == "postgres" {
                let seed = if restore {
                    backends::PgPool::restored(&mut svc, app_memory).with_context(|| format!("{app_id}: postgres backends"))?
                } else {
                    match pg_image.take() {
                        Some((range, image)) => Some(
                            backends::PgPool::cold(&mut svc, range, &image, app_memory)
                                .with_context(|| format!("{app_id}: postgres backends"))?,
                        ),
                        None => None,
                    }
                };
                seed.map(|(shared, seed)| (shared, seed, svc.share_files()))
            } else {
                None
            };
            let data_dir = svc.data_dir_path().to_path_buf();
            let shared = Arc::new(Mutex::new(svc));
            if let Some((pg_shared, seed, wasi)) = backends {
                tracing::info!("{app_id}: postgres serves each connection on a backend of its own");
                bundle.pg = Some(backends::PgPool::new(
                    app_id,
                    Arc::clone(&shared),
                    pg_shared,
                    seed,
                    engine,
                    module,
                    data_dir.clone(),
                    runtime_id,
                    memory_budget,
                    app_memory,
                    wasi,
                    durable_dir,
                ));
            }
            if let Some((turns, wasi, stacks)) = readers.filter(|(_, _, stacks)| !stacks.is_empty()) {
                tracing::info!("{app_id}: engine {kind} reads on {} more threads", stacks.len());
                bundle.pools.insert(
                    kind.clone(),
                    EnginePool {
                        kind: kind.clone(),
                        primary: Arc::clone(&shared),
                        readers: stacks.iter().map(|_| Mutex::new(None)).collect(),
                        stacks,
                        engine: engine.clone(),
                        module: module.clone(),
                        data_dir,
                        runtime_id: runtime_id.to_string(),
                        memory_budget: memory_budget.fork(),
                        app_memory: app_memory.clone(),
                        wasi,
                        turns,
                    },
                );
            }
            bundle.live.push(Arc::new(NamedAddonHandle {
                kind: kind.clone(),
                shared: Arc::clone(&shared),
            }));
            bundle.by_kind.insert(kind, shared);
        }
        Ok(bundle)
    }

    /// Wake every addon declared on the app. Restores `image/<kind>.snap`
    /// when present, including Postgres when that image carries a file table.
    pub fn wake_all(
        engine: &Engine,
        modules: &AddonModules,
        durable_dir: &Path,
        app_id: &str,
        deploy_id: &str,
        specs: &[AddonSpec],
        memory_budget: &AppMemoryBudget,
        restore_images: bool,
    ) -> Result<Self> {
        let mut bundle = Self::empty();
        for spec in specs {
            let kind = spec.kind.as_str();

            let Some(loaded) = modules.get(kind) else {
                tracing::warn!("{app_id}: declares addon `{kind}` but wasm was not loaded");
                continue;
            };
            let data_dir = AddonInstance::data_dir(durable_dir, kind);
            let snap = snapshot::image_path(durable_dir, kind);
            let prefix = loaded.prefix_dir();
            let resolved = resolve_addon_module(engine, loaded, spec)?;
            let heap_restore = restore_images && snap.exists();
            let svc = if heap_restore {
                match AddonInstance::wake_from_snapshot(
                    engine,
                    &resolved.module,
                    kind,
                    data_dir,
                    &snap,
                    deploy_id,
                    &resolved.runtime_id,
                    prefix.as_deref(),
                    memory_budget.fork(),
                ) {
                    Ok(svc) => {
                        tracing::info!(
                            "{app_id}: restored addon memory kind={kind} from {}",
                            snap.display()
                        );
                        svc
                    }
                    Err(e) => {
                        let detail = format!("{e:#}");
                        let memory = {
                            let s = detail.to_ascii_lowercase();
                            s.contains("memory")
                                || s.contains("limiter")
                                || s.contains("out of memory")
                        };
                        if memory {
                            // Keep the image. checkout LRU-sleeps a peer and
                            // retries; deleting it then cold-opening sqlite
                            // while restoring guest.snap poisons the isolate.
                            tracing::warn!("{app_id}: addon `{kind}` snapshot restore hit memory pressure ({detail}); keep image"
                            );
                            return Err(e)
                                .context(format!("addon `{kind}` snapshot restore for {app_id}"));
                        }
                        tracing::warn!("{app_id}: addon `{kind}` snapshot restore failed ({detail}); discarding guest+addon images and cold-opening"
                        );
                        let _ = snapshot::invalidate(durable_dir);
                        AddonInstance::wake(
                            engine,
                            &resolved.module,
                            kind,
                            AddonInstance::data_dir(durable_dir, kind),
                            &resolved.runtime_id,
                            prefix.as_deref(),
                            memory_budget.fork(),
                        )
                        .with_context(|| format!("wake addon `{kind}` for {app_id}"))?
                    }
                }
            } else {
                AddonInstance::wake(
                    engine,
                    &resolved.module,
                    kind,
                    data_dir,
                    &resolved.runtime_id,
                    prefix.as_deref(),
                    memory_budget.fork(),
                )
                .with_context(|| format!("wake addon `{kind}` for {app_id}"))?
            };
            tracing::info!(
                "{app_id}: addon kind={kind} at {}",
                svc.data_dir_path().display()
            );
            let shared = Arc::new(Mutex::new(svc));
            bundle.live.push(Arc::new(NamedAddonHandle {
                kind: kind.to_string(),
                shared: Arc::clone(&shared),
            }));
            bundle.by_kind.insert(kind.to_string(), shared);
        }
        Ok(bundle)
    }

    /// Memory-dump every live addon. None if cancelled.
    ///
    /// PGlite returns empty bytes after CHECKPOINT (file-backed PGDATA only).
    pub fn dump_all(
        &self,
        durable_dir: &Path,
        deploy_id: &str,
        cancel: &AtomicBool,
    ) -> Result<Option<Vec<(PathBuf, snapshot::Image)>>> {
        let mut out = Vec::new();
        let _quiet: Vec<_> = self.pools.values().map(|p| p.hold_readers()).collect();
        // Postgres backends: none may be inside a call (one asleep on a lock
        // has a stack no image can hold), and each adds its own image.
        let mut pg_quiet = match &self.pg {
            Some(pg) => match pg.hold() {
                Some(held) => Some(held),
                None => return Ok(None),
            },
            None => None,
        };
        if let (Some(pg), Some(held)) = (&self.pg, pg_quiet.as_mut()) {
            match pg.dump(held, deploy_id, cancel)? {
                Some(images) => out.extend(images),
                None => return Ok(None),
            }
        }
        for svc in &self.live {
            match svc.dump_image(durable_dir, deploy_id, cancel)? {
                snapshot::DumpResult::Cancelled => return Ok(None),
                snapshot::DumpResult::Bytes(bytes) if bytes.is_empty() => {}
                snapshot::DumpResult::Bytes(bytes) => {
                    out.push((snapshot::image_path(durable_dir, svc.kind()), snapshot::Image::Bytes(bytes)));
                }
            }
        }
        Ok(Some(out))
    }

    /// Some engine runs on the app's shared memory (threaded module).
    pub fn any_shared(&self) -> bool {
        self.by_kind
            .values()
            .any(|a| a.lock().map(|a| a.is_shared()).unwrap_or(false))
    }

    /// Flush every live addon onto its files. The slot stays warm.
    pub fn flush_files(&self) -> Result<()> {
        let _quiet: Vec<_> = self.pools.values().map(|p| p.hold_readers()).collect();
        for shared in self.by_kind.values() {
            shared
                .lock()
                .map_err(|_| anyhow::anyhow!("addon lock poisoned"))?
                .flush_files()?;
        }
        Ok(())
    }

    /// Stop PGlite backends cleanly. Only after this instance is off the warm set.
    pub fn prepare_drop(&self) {
        if let Some(pg) = &self.pg {
            pg.close();
        }
        for shared in self.by_kind.values() {
            if let Ok(mut inst) = shared.lock() {
                inst.prepare_drop();
            }
        }
    }

    /// Per-kind wasm heap sizes (sorted). Idle / dropped addons are absent.
    pub fn memory_by_kind(&self) -> Vec<(String, usize)> {
        let mut sizes = self.sizes.lock().expect("addon sizes poisoned");
        let mut parts: Vec<(String, usize)> = self
            .by_kind
            .iter()
            .map(|(kind, svc)| {
                // Never wait on a busy engine: use the last size seen.
                let bytes = match svc.try_lock() {
                    Ok(inst) => {
                        let n = inst.linear_memory_bytes();
                        sizes.insert(kind.clone(), n);
                        n
                    }
                    Err(_) => sizes.get(kind).copied().unwrap_or(0),
                };
                (kind.clone(), bytes)
            })
            .collect();
        parts.sort_by(|a, b| a.0.cmp(&b.0));
        parts
    }
}

/// Delete one addon's durable directory + kind snap. Does **not** touch
/// app-owned paths (`guest.snap`, env, artifact, …) — callers invalidate
/// those separately when the slot shape changes.
pub fn wipe_durable(durable_dir: &Path, kind: &str) -> Result<()> {
    match kind {
        "sqlite" | "postgres" | "valkey" => {}
        other => anyhow::bail!("unknown addon kind `{other}`"),
    }
    let data = AddonInstance::data_dir(durable_dir, kind);
    if data.exists() {
        fs::remove_dir_all(&data)
            .with_context(|| format!("remove addon data {}", data.display()))?;
    }
    let snap = snapshot::image_path(durable_dir, kind);
    if snap.exists() {
        fs::remove_file(&snap).with_context(|| format!("remove addon snap {}", snap.display()))?;
    }
    Ok(())
}

/// One compiled addon plus the on-disk path (prefix seed lives beside the wasm).
#[derive(Clone)]
pub struct LoadedAddon {
    pub module: Module,
    pub runtime_id: String,
    pub wasm_path: PathBuf,
}

impl LoadedAddon {
    pub fn prefix_dir(&self) -> Option<PathBuf> {
        let prefix = self.wasm_path.parent()?.join("pglite-prefix");
        prefix.is_dir().then_some(prefix)
    }
}

/// Modules loaded once at host boot (module + runtime_id for snap identity).
#[derive(Clone, Default)]
pub struct AddonModules {
    modules: HashMap<String, LoadedAddon>,
}

impl AddonModules {
    pub fn get(&self, kind: &str) -> Option<&LoadedAddon> {
        self.modules.get(kind)
    }

    pub fn kinds(&self) -> impl Iterator<Item = &str> {
        self.modules.keys().map(String::as_str)
    }

    /// Load every kind listed in `[addons]`. A missing file fails boot.
    pub fn load(
        engine: &Engine,
        wasm_paths: &HashMap<String, PathBuf>,
        cache: Option<&std::path::Path>,
    ) -> Result<Self> {
        let mut modules = HashMap::new();
        for (kind, path) in wasm_paths {
            if !path.is_file() {
                anyhow::bail!("[addons].{kind} wasm not found at {}", path.display());
            }
            tracing::info!("loading addon `{kind}`: {}", path.display());
            let (module, runtime_id) = if kind == "postgres" {
                let raw = fs::read(path)
                    .with_context(|| format!("read postgres wasm {}", path.display()))?;
                let patched =
                    pglite::patch_shared_buffers(&raw, pglite::DEFAULT_SHARED_BUFFERS)?;
                crate::snapshot::module_from_bytes_cached(engine, &patched, cache)
                    .with_context(|| format!("load addon `{kind}` from {}", path.display()))?
            } else {
                crate::snapshot::module_from_file_cached(engine, path, cache)
                    .with_context(|| format!("load addon `{kind}` from {}", path.display()))?
            };
            modules.insert(
                kind.clone(),
                LoadedAddon {
                    module,
                    runtime_id,
                    wasm_path: path.clone(),
                },
            );
        }
        Ok(Self { modules })
    }
}

struct ResolvedAddon {
    module: Module,
    runtime_id: String,
}

/// Postgres `shared_buffers` is chosen on the addon (`"shared_buffers": "16MB"`).
/// Absent means [`pglite::DEFAULT_SHARED_BUFFERS`]. Other kinds use the module
/// loaded at boot.
fn resolve_addon_module(
    engine: &Engine,
    loaded: &LoadedAddon,
    spec: &AddonSpec,
) -> Result<ResolvedAddon> {
    if spec.kind != "postgres" {
        return Ok(ResolvedAddon {
            module: loaded.module.clone(),
            runtime_id: loaded.runtime_id.clone(),
        });
    }
    let size = pglite::shared_buffers_of(spec);
    if size == pglite::DEFAULT_SHARED_BUFFERS {
        return Ok(ResolvedAddon {
            module: loaded.module.clone(),
            runtime_id: loaded.runtime_id.clone(),
        });
    }
    let raw = fs::read(&loaded.wasm_path)
        .with_context(|| format!("read {}", loaded.wasm_path.display()))?;
    let patched = pglite::patch_shared_buffers(&raw, &size)?;
    let (module, runtime_id) = crate::snapshot::module_from_bytes(engine, &patched)
        .with_context(|| format!("compile postgres shared_buffers={size}"))?;
    Ok(ResolvedAddon {
        module,
        runtime_id,
    })
}

/// Inject loopback addon env when attached. Does not overwrite keys the app already set.
pub fn inject_env(env: &mut HashMap<String, String>, addons: &[AddonSpec]) {
    let refs: Vec<lacho_addon_env::AddonRef> = addons
        .iter()
        .map(|a| lacho_addon_env::AddonRef::new(a.kind.clone()))
        .collect();
    lacho_addon_env::inject_runtime_env(env, &refs);
}

#[cfg(test)]
mod wipe_tests {
    use super::*;
    use std::fs;

    #[test]
    fn wipe_durable_removes_kind_dir_and_snap_only() {
        let root = std::env::temp_dir().join(format!(
            "lacho-wipe-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_millis()
        ));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("postgres/pglite")).unwrap();
        fs::write(root.join("postgres/marker"), b"pg").unwrap();
        fs::create_dir_all(root.join("sqlite")).unwrap();
        fs::write(root.join("sqlite/db"), b"sql").unwrap();
        fs::create_dir_all(root.join("image")).unwrap();
        fs::write(root.join("image/postgres.snap"), b"ps").unwrap();
        fs::write(root.join("image/sqlite.snap"), b"ss").unwrap();
        fs::write(root.join("image/guest.snap"), b"gs").unwrap();
        fs::write(root.join("env.json"), b"{}").unwrap();

        wipe_durable(&root, "postgres").unwrap();
        assert!(!root.join("postgres").exists());
        assert!(!root.join("image/postgres.snap").exists());
        // App-owned paths stay — app delete / slot invalidation owns them.
        assert!(root.join("image/guest.snap").is_file());
        assert!(root.join("env.json").is_file());
        assert!(root.join("sqlite/db").is_file());
        assert!(root.join("image/sqlite.snap").is_file());

        wipe_durable(&root, "sqlite").unwrap();
        assert!(!root.join("sqlite").exists());
        assert!(!root.join("image/sqlite.snap").exists());
        assert!(root.join("image/guest.snap").is_file());

        assert!(wipe_durable(&root, "nope").is_err());
        let _ = fs::remove_dir_all(&root);
    }
}
