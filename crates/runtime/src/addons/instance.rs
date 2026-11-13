//! Generic sibling-WASM addon instance.
//!
//! Preferred ABI (sqlite):
//! - `lacho_addon_open` / `lacho_addon_close` / `lacho_addon_abandon`
//! - `lacho_addon_call` / `lacho_addon_alloc` / `lacho_addon_free`
//!
//! Postgres ships Electric’s WASI `pglite.wasi`, which exports `pgl_initdb`
//! instead. Same WASI linker; [`super::pglite`] maps `LAC1` `wire`/`sql` onto
//! that module. No second (Emscripten) host loader.
//!
//! Guests reach an addon with `OP_ADDON`; the host runs the packet off the
//! guest, under the addon's lock.
//!
//! The host preopens `{durable}/{kind}` as `/data` and meters fuel. Idle saves
//! `image/{kind}.snap`. Postgres also saves the WASI file table in that image.
//! The host does not interpret SQL.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use anyhow::{bail, Context, Result};

use crate::WasmtimeResult;
use wasmtime::{Engine, Linker, Module, SharedMemory, Store, TypedFunc};
use wasmtime_wasi::p1::{self, WasiP1Ctx};
use wasmtime_wasi::{FsPerms, WasiCtxBuilder};

use super::pglite::{self, PgliteAbi};
use super::shared::{EngineMemory, MemoryGate};
use crate::memory_budget::AppMemoryBudget;

pub(super) struct AddonStoreState {
    pub(super) wasi: WasiP1Ctx,
    pub(super) memory_budget: AppMemoryBudget,
}

enum AddonAbi {
    Lacho {
        call: TypedFunc<(i32, i32, i32, i32), i32>,
        #[allow(dead_code)]
        close: TypedFunc<(), i32>,
        abandon: TypedFunc<(), i32>,
        open: TypedFunc<(), i32>,
        alloc: TypedFunc<(u32,), i32>,
        free: TypedFunc<(i32, u32), ()>,
    },
    Pglite(PgliteAbi),
}

/// Live addon WASM for one warm app slot (any kind that speaks the ABI).
pub struct AddonInstance {
    kind: String,
    store: Store<AddonStoreState>,
    instance: wasmtime::Instance,
    memory: EngineMemory,
    abi: AddonAbi,
    data_dir: PathBuf,
    /// SHA-256 of prepared addon wasm — must match snap `runtime_id`.
    runtime_id: String,
    /// On the app's shared memory: calls wait until its image is in place.
    gate: Option<MemoryGate>,
    /// Export prefix of this engine in the guest's threaded module ("" alone).
    prefix: &'static str,
    /// A memory image of this engine was taken; its files must not move past
    /// that image (no CHECKPOINT or shutdown WAL record after it).
    imaged: bool,
}

impl AddonInstance {
    pub fn data_dir(durable_dir: &Path, kind: &str) -> PathBuf {
        durable_dir.join(kind)
    }

    fn instantiate(
        engine: &Engine,
        module: &Module,
        kind: &str,
        data_dir: PathBuf,
        runtime_id: &str,
        prefix_dir: Option<&Path>,
        memory_budget: AppMemoryBudget,
        app_memory: Option<&SharedMemory>,
    ) -> Result<Self> {
        // On the app's shared memory the module is the guest's threaded one:
        // this engine's exports carry its kind's prefix.
        let prefix = if app_memory.is_some() { super::merged::prefix(kind).unwrap_or("") } else { "" };
        if kind == "postgres" || pglite::module_is_pglite(module) {
            let (store, instance, memory, abi) = pglite::instantiate(
                engine,
                module,
                kind,
                data_dir.clone(),
                prefix_dir,
                memory_budget,
                app_memory,
            )?;
            return Ok(Self {
                kind: kind.to_string(),
                store,
                instance,
                memory,
                abi: AddonAbi::Pglite(abi),
                data_dir,
                runtime_id: runtime_id.to_string(),
                gate: None,
                prefix,
                imaged: false,
            });
        }

        std::fs::create_dir_all(&data_dir)
            .with_context(|| format!("create addon data dir {}", data_dir.display()))?;

        let mut builder = WasiCtxBuilder::new();
        builder.inherit_stderr();
        let mount = format!("/{kind}");
        builder
            .preopened_dir(&data_dir, &mount, FsPerms::ReadWrite)
            .wt()
            .with_context(|| format!("preopen {} as {mount}", data_dir.display()))?;

        let mut store = Store::new(
            engine,
            AddonStoreState {
                wasi: builder.build_p1(),
                memory_budget,
            },
        );
        store.limiter(|state| &mut state.memory_budget);
        store.set_fuel(u64::MAX).ok();
        store.set_epoch_deadline(crate::ADDON_EPOCH_DEADLINE);

        let mut linker: Linker<AddonStoreState> = Linker::new(engine);
        p1::add_to_linker_sync(&mut linker, |state| &mut state.wasi)
            .wt().context("link WASI for addon")?;
        if let Some(mem) = app_memory {
            linker.define(&store, "env", "memory", mem.clone()).wt()?;
            // The guest's own host calls: guest code never runs on this thread.
            linker.define_unknown_imports_as_traps(module).wt()?;
        }

        let instance = linker
            .instantiate(&mut store, module)
            .wt().with_context(|| format!("instantiate addon wasm kind={kind}"))?;

        let memory = match app_memory {
            Some(mem) => EngineMemory::Shared(mem.clone()),
            None => EngineMemory::Own(
                instance
                    .get_memory(&mut store, "memory")
                    .context("addon missing memory")?,
            ),
        };
        let open = instance
            .get_typed_func::<(), i32>(&mut store, &format!("{prefix}lacho_addon_open"))
            .wt().context("addon missing lacho_addon_open")?;
        let call = instance
            .get_typed_func::<(i32, i32, i32, i32), i32>(&mut store, &format!("{prefix}lacho_addon_call"))
            .wt().context("addon missing lacho_addon_call")?;
        let close = instance
            .get_typed_func::<(), i32>(&mut store, &format!("{prefix}lacho_addon_close"))
            .wt().context("addon missing lacho_addon_close")?;
        let abandon = instance
            .get_typed_func::<(), i32>(&mut store, &format!("{prefix}lacho_addon_abandon"))
            .wt().context("addon missing lacho_addon_abandon")?;
        let alloc = instance
            .get_typed_func::<(u32,), i32>(&mut store, &format!("{prefix}lacho_addon_alloc"))
            .wt().context("addon missing lacho_addon_alloc")?;
        let free = instance
            .get_typed_func::<(i32, u32), ()>(&mut store, &format!("{prefix}lacho_addon_free"))
            .wt().context("addon missing lacho_addon_free")?;

        Ok(Self {
            kind: kind.to_string(),
            store,
            instance,
            memory,
            abi: AddonAbi::Lacho {
                call,
                close,
                abandon,
                open,
                alloc,
                free,
            },
            data_dir,
            runtime_id: runtime_id.to_string(),
            gate: None,
            prefix,
            imaged: false,
        })
    }

    pub fn wake(
        engine: &Engine,
        module: &Module,
        kind: &str,
        data_dir: PathBuf,
        runtime_id: &str,
        prefix_dir: Option<&Path>,
        memory_budget: AppMemoryBudget,
    ) -> Result<Self> {
        Self::wake_in(engine, module, kind, data_dir, runtime_id, prefix_dir, memory_budget, None)
    }

    /// Cold wake, on the app's shared memory when `app_memory` is set.
    #[allow(clippy::too_many_arguments)]
    pub fn wake_in(
        engine: &Engine,
        module: &Module,
        kind: &str,
        data_dir: PathBuf,
        runtime_id: &str,
        prefix_dir: Option<&Path>,
        memory_budget: AppMemoryBudget,
        app_memory: Option<&super::AppMemory>,
    ) -> Result<Self> {
        let mut svc = Self::instantiate(
            engine,
            module,
            kind,
            data_dir,
            runtime_id,
            prefix_dir,
            memory_budget,
            app_memory.map(|m| &m.memory),
        )?;
        svc.call_open(false)?;
        svc.gate = app_memory.map(|m| m.gate.clone());
        Ok(svc)
    }

    /// First engine thread of a cold app: write the threaded module's data
    /// segments into the shared memory, once.
    pub fn init_shared_memory(&mut self) -> Result<()> {
        let init = self
            .instance
            .get_typed_func::<(), ()>(&mut self.store, "__lacho_init_memory")
            .wt()
            .context("threaded module has no __lacho_init_memory")?;
        init.call(&mut self.store, ()).wt().context("__lacho_init_memory")
    }

    /// This engine's constructors, on this engine's thread (cold app only).
    pub fn run_own_start(&mut self) -> Result<()> {
        let name = format!("{}__lacho_start", self.prefix);
        if let Ok(start) = self.instance.get_typed_func::<(), ()>(&mut self.store, &name) {
            start.call(&mut self.store, ()).wt().with_context(|| name.clone())?;
        }
        Ok(())
    }

    /// Instantiate an engine thread of the guest's threaded module, nothing run.
    #[allow(clippy::too_many_arguments)]
    pub fn instantiate_on(
        engine: &Engine,
        module: &Module,
        kind: &str,
        data_dir: PathBuf,
        runtime_id: &str,
        prefix_dir: Option<&Path>,
        memory_budget: AppMemoryBudget,
        app_memory: &super::AppMemory,
    ) -> Result<Self> {
        let mut svc = Self::instantiate(
            engine,
            module,
            kind,
            data_dir,
            runtime_id,
            prefix_dir,
            memory_budget,
            Some(&app_memory.memory),
        )?;
        svc.gate = Some(app_memory.gate.clone());
        Ok(svc)
    }

    /// Cold open after [`Self::init_shared_memory`].
    pub fn open_cold(&mut self) -> Result<()> {
        self.call_open(false)
    }

    /// Wake on the app's shared memory from its image: globals, tables and the
    /// fd table come back here; the memory bytes come with the guest's image,
    /// so nothing runs (no open) until the gate opens.
    #[allow(clippy::too_many_arguments)]
    pub fn wake_shared_from_snapshot(
        engine: &Engine,
        module: &Module,
        kind: &str,
        data_dir: PathBuf,
        snap_path: &Path,
        runtime_id: &str,
        prefix_dir: Option<&Path>,
        memory_budget: AppMemoryBudget,
        app_memory: &super::AppMemory,
    ) -> Result<Self> {
        let mut svc = Self::instantiate(
            engine,
            module,
            kind,
            data_dir,
            runtime_id,
            prefix_dir,
            memory_budget,
            Some(&app_memory.memory),
        )?;
        let meta = crate::snapshot::restore(&mut svc.store, &svc.instance, snap_path)
            .with_context(|| format!("restore addon state kind={kind}"))?;
        if !runtime_id.is_empty() && meta.runtime_id != runtime_id {
            bail!("addon snapshot runtime_id mismatch kind={kind}");
        }
        let saved: Vec<_> = meta.file_table.iter().map(|fd| fd.to_wasi()).collect();
        svc.store
            .data_mut()
            .wasi
            .restore_file_table(&saved)
            .with_context(|| format!("restore {kind} file table"))?;
        svc.gate = Some(app_memory.gate.clone());
        Ok(svc)
    }

    pub fn wake_from_snapshot(
        engine: &Engine,
        module: &Module,
        kind: &str,
        data_dir: PathBuf,
        snap_path: &Path,
        deploy_id: &str,
        runtime_id: &str,
        prefix_dir: Option<&Path>,
        memory_budget: AppMemoryBudget,
    ) -> Result<Self> {
        let _ = deploy_id;
        if pglite::module_is_pglite(module) {
            return Self::wake_pglite_from_snapshot(
                engine,
                module,
                kind,
                data_dir,
                snap_path,
                runtime_id,
                prefix_dir,
                memory_budget,
            );
        }
        let mut svc = Self::instantiate(
            engine,
            module,
            kind,
            data_dir,
            runtime_id,
            prefix_dir,
            memory_budget,
            None,
        )?;
        let meta = crate::snapshot::restore(&mut svc.store, &svc.instance, snap_path)
            .with_context(|| format!("restore addon memory kind={kind}"))?;
        // App deploys change guest wasm, not the addon. A sqlite/valkey heap
        // from deploy A is still the same database for deploy B.
        if !runtime_id.is_empty() && meta.runtime_id != runtime_id {
            bail!("addon snapshot runtime_id mismatch kind={kind} (addon wasm rebuilt?)");
        }
        svc.call_abandon()?;
        svc.call_open(true)?;
        Ok(svc)
    }

    fn call_abandon(&mut self) -> Result<()> {
        match &self.abi {
            AddonAbi::Lacho { abandon, .. } => {
                let rc = abandon
                    .call(&mut self.store, ())
                    .wt().context("lacho_addon_abandon trapped")?;
                if rc != 0 {
                    bail!("lacho_addon_abandon returned {rc}");
                }
                Ok(())
            }
            AddonAbi::Pglite(_) => Ok(()),
        }
    }

    fn call_open(&mut self, after_restore: bool) -> Result<()> {
        match &self.abi {
            AddonAbi::Lacho { open, .. } => {
                let rc = open
                    .call(&mut self.store, ())
                    .wt().context("lacho_addon_open trapped")?;
                if rc != 0 {
                    bail!("lacho_addon_open returned {rc}");
                }
                Ok(())
            }
            AddonAbi::Pglite(_) => pglite::open_prefixed(
                &mut self.store,
                &self.instance,
                &self.data_dir,
                after_restore,
                self.prefix,
            ),
        }
    }

    pub fn data_dir_path(&self) -> &Path {
        &self.data_dir
    }

    pub fn linear_memory_bytes(&self) -> usize {
        self.memory.data_size(&self.store)
    }

    /// Push durable bytes to the addon's files and leave the instance warm.
    /// Valkey writes `dump.rdb`. Postgres runs `CHECKPOINT`. SQLite folds its
    /// WAL when the module exports `checkpoint`.
    pub fn flush_files(&mut self) -> Result<()> {
        if matches!(self.abi, AddonAbi::Pglite(_)) {
            let AddonAbi::Pglite(abi) = &self.abi else {
                unreachable!();
            };
            return pglite::checkpoint(&mut self.store, abi);
        }
        let method = match self.kind.as_str() {
            "valkey" => "save",
            "sqlite" => "checkpoint",
            _ => return Ok(()),
        };
        let packet = lacho_addon_protocol::encode_call(&lacho_addon_protocol::Call {
            method: method.into(),
            args: lacho_addon_protocol::Value::Null,
        })?;
        match self.call_packet_inner(&packet) {
            Ok(_) => Ok(()),
            Err(e)
                if method == "checkpoint" && format!("{e:#}").contains("unknown sqlite method") =>
            {
                Ok(())
            }
            Err(e) => Err(e),
        }
    }

    /// CHECKPOINT + `pgl_shutdown` so the next instantiate skips crash recovery.
    /// Call only when this instance is leaving the warm set.
    pub fn prepare_drop(&mut self) {
        if self.kind == "valkey" {
            let _ = self.call_packet_inner(
                &lacho_addon_protocol::encode_call(&lacho_addon_protocol::Call {
                    method: "save".into(),
                    args: lacho_addon_protocol::Value::Null,
                })
                .unwrap_or_default(),
            );
        }
        let AddonAbi::Pglite(pgl) = &self.abi else {
            return;
        };
        if self.imaged {
            // The image was checkpointed just before it was taken. A shutdown
            // record now would be overwritten when the image resumes, leaving
            // pg_control pointing at it.
            return;
        }
        let _ = pglite::checkpoint(&mut self.store, pgl);
        let _ = pglite::shutdown(&mut self.store, pgl);
    }

    fn wake_pglite_from_snapshot(
        engine: &Engine,
        module: &Module,
        kind: &str,
        data_dir: PathBuf,
        snap_path: &Path,
        runtime_id: &str,
        prefix_dir: Option<&Path>,
        memory_budget: AppMemoryBudget,
    ) -> Result<Self> {
        let mut svc = Self::instantiate(
            engine,
            module,
            kind,
            data_dir.clone(),
            runtime_id,
            prefix_dir,
            memory_budget.fork(),
            None,
        )?;
        let meta = match crate::snapshot::restore(&mut svc.store, &svc.instance, snap_path) {
            Ok(meta) => meta,
            Err(e) => {
                tracing::warn!(
                    "postgres heap restore failed ({e:#}); cold-opening {}",
                    data_dir.display()
                );
                return Self::wake(
                    engine,
                    module,
                    kind,
                    data_dir,
                    runtime_id,
                    prefix_dir,
                    memory_budget,
                );
            }
        };
        if !runtime_id.is_empty() && meta.runtime_id != runtime_id {
            tracing::warn!("postgres snapshot runtime_id mismatch; cold-opening");
            return Self::wake(
                engine,
                module,
                kind,
                data_dir,
                runtime_id,
                prefix_dir,
                memory_budget,
            );
        }
        if meta.file_table.is_empty() {
            tracing::warn!("postgres snapshot has no file table; cold-opening");
            return Self::wake(
                engine,
                module,
                kind,
                data_dir,
                runtime_id,
                prefix_dir,
                memory_budget,
            );
        }
        let saved: Vec<_> = meta.file_table.iter().map(|fd| fd.to_wasi()).collect();
        if let Err(e) = svc.store.data_mut().wasi.restore_file_table(&saved) {
            tracing::warn!("postgres file-table restore failed ({e}); cold-opening");
            return Self::wake(
                engine,
                module,
                kind,
                data_dir,
                runtime_id,
                prefix_dir,
                memory_budget,
            );
        }
        svc.call_open(true)?;
        Ok(svc)
    }

    pub fn dump_image(
        &mut self,
        durable_dir: &Path,
        deploy_id: &str,
        cancel: &std::sync::atomic::AtomicBool,
    ) -> Result<crate::snapshot::DumpResult> {
        let _ = durable_dir;
        let shared = self.memory.is_shared();
        let file_table = if shared || matches!(self.abi, AddonAbi::Pglite(_)) {
            // On shared memory the caller already flushed every engine, before
            // the memory image: a CHECKPOINT here would move the fds on.
            if let (false, AddonAbi::Pglite(pgl)) = (shared, &self.abi) {
                pglite::checkpoint(&mut self.store, pgl).ok();
            }
            self.store
                .data_mut()
                .wasi
                .save_file_table()
                .context("save postgres file table")?
                .into_iter()
                .map(crate::snapshot::SavedFd::from_wasi)
                .collect()
        } else {
            Vec::new()
        };
        let meta = crate::snapshot::SnapshotMeta {
            deploy_id: deploy_id.to_string(),
            runtime_id: self.runtime_id.clone(),
            labels: Default::default(),
            file_table,
        };
        // On the app's shared memory the bytes are in the guest's image.
        let out = crate::snapshot::dump_parts(&mut self.store, &self.instance, &meta, cancel, !shared)?;
        if matches!(out, crate::snapshot::DumpResult::Bytes(_)) {
            self.imaged = true;
        }
        Ok(out)
    }

    /// True when this engine lives in the app's shared memory.
    pub fn is_shared(&self) -> bool {
        self.memory.is_shared()
    }

    pub fn call_packet(&mut self, request: &[u8], fuel_budget: u64) -> (Result<Vec<u8>>, u64) {
        let metered = self.store.set_fuel(fuel_budget).is_ok();
        let result = self.call_packet_inner(request);
        let used = if metered {
            fuel_budget.saturating_sub(self.store.get_fuel().unwrap_or(0))
        } else {
            0
        };
        (result, used)
    }

    fn call_packet_inner(&mut self, request: &[u8]) -> Result<Vec<u8>> {
        if let Some(gate) = &self.gate {
            gate.wait(std::time::Duration::from_secs(120))?;
        }
        let AddonInstance {
            store, memory, abi, ..
        } = self;
        match abi {
            AddonAbi::Pglite(pgl) => pglite::handle_call(store, pgl, request),
            AddonAbi::Lacho {
                call, alloc, free, ..
            } => {
                let in_len = u32::try_from(request.len()).context("addon request too large")?;
                let mut out_cap: u32 = 256 * 1024;
                for _ in 0..4 {
                    let in_ptr = alloc
                        .call(&mut *store, (in_len,))
                        .wt().context("addon alloc in")?;
                    if in_ptr == 0 {
                        bail!("addon alloc returned null for request");
                    }
                    memory
                        .write(&mut *store, in_ptr as usize, request)
                        .context("write addon request")?;

                    let out_ptr = alloc
                        .call(&mut *store, (out_cap,))
                        .wt().context("addon alloc out")?;
                    if out_ptr == 0 {
                        let _ = free.call(&mut *store, (in_ptr, in_len));
                        bail!("addon alloc returned null for response");
                    }

                    let n = call
                        .call(
                            &mut *store,
                            (in_ptr, in_len as i32, out_ptr, out_cap as i32),
                        )
                        .wt().context("lacho_addon_call trapped")?;

                    let _ = free.call(&mut *store, (in_ptr, in_len));

                    if n == -4 {
                        let _ = free.call(&mut *store, (out_ptr, out_cap));
                        out_cap = out_cap.saturating_mul(2).max(out_cap + 1);
                        continue;
                    }
                    if n < 0 {
                        let _ = free.call(&mut *store, (out_ptr, out_cap));
                        bail!("lacho_addon_call returned {n}");
                    }

                    let mut out = vec![0u8; n as usize];
                    memory
                        .read(&*store, out_ptr as usize, &mut out)
                        .context("read addon response")?;
                    let _ = free.call(&mut *store, (out_ptr, out_cap));
                    return Ok(out);
                }
                bail!("addon response exceeded growth retries")
            }
        }
    }
}

impl Drop for AddonInstance {
    fn drop(&mut self) {
        // Do not call guest close on Drop (Tokio-unsafe).
    }
}

pub type SharedAddon = Arc<Mutex<AddonInstance>>;
