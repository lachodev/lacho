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
use wasmtime_wasi::p1;
use wasmtime_wasi::{FsPerms, WasiCtxBuilder};

use super::backends::{self, After, PgCtx};
use super::pglite::{self, PgliteAbi};
use super::shared::{EngineMemory, MemoryGate};
use super::turns::{Turn, Turns};
use crate::memory_budget::AppMemoryBudget;
use crate::shared_wasi::{AppWasi, SharedWasi};

pub(super) struct AddonStoreState {
    pub(super) wasi: AppWasi,
    pub(super) memory_budget: AppMemoryBudget,
    /// Set when this engine has several threads: `engine_yield` hands the
    /// turn to the next one.
    pub(super) turns: Option<Arc<Turns>>,
    /// Time this thread ran engine code in the current call (nanoseconds),
    /// and since when it has been running.
    pub(super) ran_ns: u64,
    pub(super) ran_since: Option<std::time::Instant>,
    /// Set on a Postgres backend: its slot among the app's backends.
    pub(super) pg: Option<PgCtx>,
}

impl AddonStoreState {
    /// This thread starts (or goes on) running engine code.
    fn start_clock(&mut self) {
        self.ran_since = Some(std::time::Instant::now());
    }

    /// Before a file call of a Postgres backend: when another backend waits
    /// and this one has run its quantum, let that one run first, as a
    /// process in a system call would. Not while it holds an LWLock or is in
    /// a critical section (the rule `pgl_cfi_tick` keeps), nor while the
    /// app's file table is locked to it. Only where its clock runs: the
    /// clock runs only while it holds the turn.
    pub(super) fn file_call_hand_over(&mut self) {
        let Some(pg) = &self.pg else { return };
        if !pg.shared.turns.someone_waits() || self.wasi.held() {
            return;
        }
        if !self.ran_since.is_some_and(|since| since.elapsed() >= backends::QUANTUM) {
            return;
        }
        if !pg.shared.may_hand_over(pg.slot) {
            return;
        }
        let pg = pg.clone();
        self.stop_clock();
        pg.shared.turns.yield_now();
        pg.shared.make_current(pg.slot);
        self.start_clock();
    }

    /// Tests: a file call of a backend made slow on its turn.
    #[cfg(test)]
    pub(super) fn test_hold_file_call(&self) {
        if let Some(pg) = &self.pg {
            let hold = pg.shared.test_file_hold(pg.slot);
            if !hold.is_zero() {
                std::thread::sleep(hold);
            }
        }
    }

    /// This thread stops running engine code (the call ended, or it yielded).
    fn stop_clock(&mut self) {
        if let Some(since) = self.ran_since.take() {
            self.ran_ns += since.elapsed().as_nanos() as u64;
        }
    }
}

/// `lacho_addon_call_on`: the statement has to run on the primary.
const NEEDS_PRIMARY: i32 = -9;

/// A reader thread of an engine: its connection slot and entry point.
struct ReaderAbi {
    slot: u32,
    call_on: TypedFunc<(u32, i32, i32, i32, i32), i32>,
}

/// What an engine call came back with.
enum CallOut {
    Reply(Vec<u8>),
    /// A reader thread declined: only the primary can run this.
    NeedsPrimary,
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
    /// This instance is a reader thread of its engine.
    reader: Option<ReaderAbi>,
    /// On the primary of an engine with reader threads: the top of each
    /// reader's C stack, by slot - 1. Kept in the engine's image.
    reader_stacks: Vec<i32>,
    /// Labels of the image this engine woke from.
    image_labels: std::collections::HashMap<String, i64>,
    /// Labels to put on this engine's next image, beside its own.
    extra_labels: Vec<(String, i64)>,
    /// Pids the last wire call told to terminate (bit pid).
    pg_terminating: u32,
}

/// Image label of a reader thread's stack top.
fn stack_label(i: usize) -> String {
    format!("reader_stack.{i}")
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
        joined_wasi: Option<&Arc<SharedWasi>>,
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
                None,
                0,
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
                reader: None,
                reader_stacks: Vec::new(),
                image_labels: Default::default(),
                extra_labels: Vec::new(),
                pg_terminating: 0,
            });
        }

        std::fs::create_dir_all(&data_dir)
            .with_context(|| format!("create addon data dir {}", data_dir.display()))?;

        // A reader thread uses its engine's one file table.
        let wasi = match joined_wasi {
            Some(shared) => AppWasi::joined(shared),
            None => {
                let mut builder = WasiCtxBuilder::new();
                builder.inherit_stderr();
                // An engine runs on a worker thread: its file calls block
                // there, without a trip to the blocking pool for each.
                builder.allow_blocking_current_thread(true);
                let mount = format!("/{kind}");
                builder
                    .preopened_dir(&data_dir, &mount, FsPerms::ReadWrite)
                    .wt()
                    .with_context(|| format!("preopen {} as {mount}", data_dir.display()))?;
                builder.build_p1().into()
            }
        };

        let mut store = Store::new(
            engine,
            AddonStoreState {
                wasi,
                memory_budget,
                turns: None,
                ran_ns: 0,
                ran_since: None,
                pg: None,
            },
        );
        store.limiter(|state| &mut state.memory_budget);
        if joined_wasi.is_some() {
            crate::shared_wasi::install_release_hook(&mut store, |s: &mut AddonStoreState| &mut s.wasi);
        }
        store.set_fuel(u64::MAX).ok();
        store.set_epoch_deadline(crate::ADDON_EPOCH_DEADLINE);

        let mut linker: Linker<AddonStoreState> = Linker::new(engine);
        p1::add_to_linker_sync(&mut linker, |state| state.wasi.get())
            .wt().context("link WASI for addon")?;
        link_engine_host(&mut linker)?;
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
            reader: None,
            reader_stacks: Vec::new(),
            image_labels: Default::default(),
            extra_labels: Vec::new(),
            pg_terminating: 0,
        })
    }

    /// The turn among this engine's threads, when it has several. A Postgres
    /// backend that takes the turn puts its static memory in place.
    fn enter(&self) -> Option<Turn> {
        let turn = self.store.data().turns.as_ref().map(|t| t.enter());
        if let Some(pg) = &self.store.data().pg {
            pg.shared.make_current(pg.slot);
        }
        turn
    }

    /// This engine answers plain reads on reader threads beside this one.
    pub(super) fn has_readers(&mut self) -> bool {
        self.memory.is_shared()
            && self
                .instance
                .get_typed_func::<(u32, i32, i32, i32, i32), i32>(
                    &mut self.store,
                    &format!("{}lacho_addon_call_on", self.prefix),
                )
                .is_ok()
            && self
                .instance
                .get_global(&mut self.store, &format!("{}__stack_pointer", self.prefix))
                .is_some()
    }

    /// Make this instance the primary of an engine with reader threads:
    /// they take turns on `turns` and share its file table (returned).
    pub(super) fn lead_readers(&mut self, turns: Arc<Turns>) -> Arc<SharedWasi> {
        let shared = self.store.data_mut().wasi.share();
        crate::shared_wasi::install_release_hook(&mut self.store, |s: &mut AddonStoreState| &mut s.wasi);
        self.store.data_mut().turns = Some(turns);
        shared
    }

    /// Stack tops of the reader threads, as the engine's image has them
    /// (none in an image from before it had reader threads).
    pub(super) fn restored_reader_stacks(&self) -> Vec<i32> {
        self.reader_stacks.clone()
    }

    /// Have a cold, open engine allocate its reader threads' stacks.
    pub(super) fn reader_stacks(&mut self) -> Result<Vec<i32>> {
        let _turn = self.enter();
        let count = self
            .instance
            .get_typed_func::<(), i32>(&mut self.store, &format!("{}lacho_addon_readers", self.prefix))
            .wt()?
            .call(&mut self.store, ())
            .wt()
            .context("lacho_addon_readers")?;
        let stack = self
            .instance
            .get_typed_func::<(u32,), i32>(&mut self.store, &format!("{}lacho_addon_stack", self.prefix))
            .wt()?;
        let mut tops = Vec::new();
        for slot in 1..=count.clamp(0, 16) as u32 {
            let top = stack.call(&mut self.store, (slot,)).wt().context("lacho_addon_stack")?;
            if top == 0 {
                break;
            }
            tops.push(top);
        }
        self.reader_stacks = tops.clone();
        Ok(tops)
    }

    /// A reader thread of `kind` in the guest's threaded module: the same
    /// engine code on a C stack of its own (`stack_top`, from the primary),
    /// on connection `slot`. Nothing runs here.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn instantiate_reader(
        engine: &Engine,
        module: &Module,
        kind: &str,
        data_dir: PathBuf,
        runtime_id: &str,
        memory_budget: AppMemoryBudget,
        app_memory: &super::AppMemory,
        wasi: &Arc<SharedWasi>,
        turns: &Arc<Turns>,
        slot: u32,
        stack_top: i32,
    ) -> Result<Self> {
        let mut svc = Self::instantiate(
            engine,
            module,
            kind,
            data_dir,
            runtime_id,
            None,
            memory_budget,
            Some(&app_memory.memory),
            Some(wasi),
        )?;
        svc.gate = Some(app_memory.gate.clone());
        svc.store.data_mut().turns = Some(Arc::clone(turns));
        let name = format!("{}__stack_pointer", svc.prefix);
        svc.instance
            .get_global(&mut svc.store, &name)
            .with_context(|| format!("engine has no {name}"))?
            .set(&mut svc.store, wasmtime::Val::I32(stack_top))
            .wt()
            .with_context(|| format!("set {name}"))?;
        let call_on = svc
            .instance
            .get_typed_func::<(u32, i32, i32, i32, i32), i32>(&mut svc.store, &format!("{}lacho_addon_call_on", svc.prefix))
            .wt()
            .context("engine has no lacho_addon_call_on")?;
        svc.reader = Some(ReaderAbi { slot, call_on });
        Ok(svc)
    }

    /// One packet on this reader thread. `None`: the primary has to run it.
    pub(super) fn call_reader(&mut self, request: &[u8]) -> (Result<Option<Vec<u8>>>, u64) {
        self.store.data_mut().ran_ns = 0;
        let result = self.call_out(request).map(|out| match out {
            CallOut::Reply(bytes) => Some(bytes),
            CallOut::NeedsPrimary => None,
        });
        (result, self.store.data().ran_ns)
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
            None,
        )?;
        svc.call_open(false)?;
        svc.gate = app_memory.map(|m| m.gate.clone());
        Ok(svc)
    }

    /// First engine thread of a cold app: write the threaded module's data
    /// segments into the shared memory, once.
    pub fn init_shared_memory(&mut self) -> Result<()> {
        let _turn = self.enter();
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
            None,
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
            None,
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
            .get()
            .restore_file_table(&saved)
            .with_context(|| format!("restore {kind} file table"))?;
        svc.reader_stacks = (0..)
            .map_while(|i| meta.label(&stack_label(i)))
            .map(|top| top as i32)
            .collect();
        svc.image_labels = meta.labels;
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
        let _turn = self.enter();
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
        let _turn = self.enter();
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
            AddonAbi::Pglite(_) => {
                let wire = self.store.data_mut().wasi.get().memory_files();
                self.store.data_mut().wasi.release();
                pglite::open_prefixed(&mut self.store, &self.instance, &self.data_dir, after_restore, self.prefix, wire)
            }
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
            // Its turn and its static memory in place: other backends may be
            // running statements on the same engine.
            let _turn = self.enter();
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
        let _turn = self.enter();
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
        if let Err(e) = svc.store.data_mut().wasi.get().restore_file_table(&saved) {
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
                let _turn = self.enter();
                pglite::checkpoint(&mut self.store, pgl).ok();
            }
            let saved = self.store.data_mut().wasi.get().save_file_table();
            self.store.data_mut().wasi.release();
            saved
                .context("save engine file table")?
                .into_iter()
                .map(crate::snapshot::SavedFd::from_wasi)
                .collect()
        } else {
            Vec::new()
        };
        let mut meta = crate::snapshot::SnapshotMeta {
            deploy_id: deploy_id.to_string(),
            runtime_id: self.runtime_id.clone(),
            labels: Default::default(),
            file_table,
        };
        for (i, top) in self.reader_stacks.iter().enumerate() {
            meta.set_label(&stack_label(i), *top as i64);
        }
        for (key, value) in &self.extra_labels {
            meta.set_label(key, *value);
        }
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

    /// One packet to the engine. Returns its reply and the time the engine
    /// ran for it, in nanoseconds (its CPU use; fuel is off).
    pub fn call_packet(&mut self, request: &[u8]) -> (Result<Vec<u8>>, u64) {
        self.store.data_mut().ran_ns = 0;
        let result = self.call_packet_inner(request);
        (result, self.store.data().ran_ns)
    }

    fn call_packet_inner(&mut self, request: &[u8]) -> Result<Vec<u8>> {
        match self.call_out(request)? {
            CallOut::Reply(bytes) => Ok(bytes),
            CallOut::NeedsPrimary => bail!("the engine's primary thread declined a call"),
        }
    }

    fn call_out(&mut self, request: &[u8]) -> Result<CallOut> {
        if let Some(gate) = &self.gate {
            gate.wait(std::time::Duration::from_secs(120))?;
        }
        let _native = crate::native_stack::enter();
        let _turn = self.enter();
        self.store.data_mut().start_clock();
        let out = self.call_engine(request);
        // Backends this statement told to terminate (pg_terminate_backend).
        if let AddonAbi::Pglite(PgliteAbi { terminating: Some(f), .. }) = &self.abi {
            self.pg_terminating = f.call(&mut self.store, ()).unwrap_or(0) as u32;
        }
        self.store.data_mut().stop_clock();
        out
    }

    fn call_engine(&mut self, request: &[u8]) -> Result<CallOut> {
        let AddonInstance {
            store, memory, abi, reader, ..
        } = self;
        match abi {
            AddonAbi::Pglite(pgl) => pglite::handle_call(store, pgl, request).map(CallOut::Reply),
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

                    let n = match reader {
                        Some(r) => r
                            .call_on
                            .call(&mut *store, (r.slot, in_ptr, in_len as i32, out_ptr, out_cap as i32))
                            .wt()
                            .context("lacho_addon_call_on trapped")?,
                        None => call
                            .call(&mut *store, (in_ptr, in_len as i32, out_ptr, out_cap as i32))
                            .wt()
                            .context("lacho_addon_call trapped")?,
                    };

                    let _ = free.call(&mut *store, (in_ptr, in_len));

                    if n == NEEDS_PRIMARY && reader.is_some() {
                        let _ = free.call(&mut *store, (out_ptr, out_cap));
                        return Ok(CallOut::NeedsPrimary);
                    }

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
                    return Ok(CallOut::Reply(out));
                }
                bail!("addon response exceeded growth retries")
            }
        }
    }
}

/// A Postgres instance as one of its app's backends ([`super::backends`]).
impl AddonInstance {
    /// This instance is one of the app's Postgres backends: it takes turns
    /// with the others and has a slot.
    pub(super) fn join_backends(&mut self, ctx: PgCtx) {
        // Addresses only: nothing of the backend runs.
        let at = |inst: &mut Self, name: &str| -> Option<usize> {
            let f = inst.instance.get_typed_func::<(), i32>(&mut inst.store, &format!("{}{name}", inst.prefix)).ok()?;
            f.call(&mut inst.store, ()).ok().map(|v| v as u32 as usize)
        };
        match (at(self, "pgl_holdoff_count_at"), at(self, "pgl_crit_section_count_at")) {
            (Some(holdoff), Some(crit)) => ctx.shared.set_counters(holdoff, crit),
            // An engine from before them still runs; its file calls keep
            // the turn, so a starting connection holds the others up.
            _ => tracing::warn!(
                "postgres backend {}: the engine exports no lock counters; its file calls never hand the turn over",
                ctx.slot
            ),
        }
        self.store.data_mut().turns = Some(Arc::clone(&ctx.shared.turns));
        self.store.data_mut().pg = Some(ctx);
    }

    /// Make this engine's file table the one its other threads use too.
    pub(super) fn share_files(&mut self) -> Arc<SharedWasi> {
        let shared = self.store.data_mut().wasi.share();
        crate::shared_wasi::install_release_hook(&mut self.store, |s: &mut AddonStoreState| &mut s.wasi);
        shared
    }

    /// A label of the image this engine woke from.
    pub(super) fn image_label(&self, key: &str) -> Option<i64> {
        self.image_labels.get(key).copied()
    }

    /// Labels for this engine's next image, beside its own.
    pub(super) fn set_image_labels(&mut self, labels: Vec<(String, i64)>) {
        self.extra_labels = labels;
    }

    /// The static range of Postgres in the app's memory and what is in it.
    /// Taken before Postgres runs, this is the image a backend starts from.
    pub(super) fn pg_process_image(&mut self) -> Result<Option<((usize, usize), Vec<u8>)>> {
        let Some(range) = pglite::private_range(&mut self.store, &self.instance, self.prefix) else {
            return Ok(None);
        };
        let mut bytes = vec![0u8; range.1 - range.0];
        self.memory.read(&self.store, range.0, &mut bytes).context("read postgres process image")?;
        Ok(Some((range, bytes)))
    }

    /// On the leader: write what an attaching backend needs at `at`.
    pub(super) fn pg_backend_params(&mut self, at: usize) -> Result<()> {
        let _turn = self.enter();
        pglite::backend_params(&mut self.store, &self.instance, self.prefix, at)
    }

    /// An attached backend of the app's Postgres: an instance of the app's
    /// module on its memory, on the leader's file table. Nothing runs here.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn instantiate_backend(
        engine: &Engine,
        module: &Module,
        data_dir: PathBuf,
        runtime_id: &str,
        memory_budget: AppMemoryBudget,
        app_memory: &super::AppMemory,
        wasi: &Arc<SharedWasi>,
        ctx: PgCtx,
    ) -> Result<Self> {
        let (store, instance, memory, abi) = pglite::instantiate(
            engine,
            module,
            "postgres",
            data_dir.clone(),
            None,
            memory_budget,
            Some(&app_memory.memory),
            Some(wasi),
            ctx.slot,
        )?;
        let mut svc = Self {
            kind: "postgres".to_string(),
            store,
            instance,
            memory,
            abi: AddonAbi::Pglite(abi),
            data_dir,
            runtime_id: runtime_id.to_string(),
            gate: Some(app_memory.gate.clone()),
            prefix: crate::merge::PG_EXPORT_PREFIX,
            imaged: false,
            reader: None,
            reader_stacks: Vec::new(),
            image_labels: Default::default(),
            extra_labels: Vec::new(),
            pg_terminating: 0,
        };
        svc.join_backends(ctx);
        Ok(svc)
    }

    /// Start this fresh instance as backend `slot` of the running cluster.
    pub(super) fn pg_attach(&mut self, params_at: usize, slot: usize) -> Result<()> {
        if let Some(gate) = &self.gate {
            gate.wait(std::time::Duration::from_secs(120))?;
        }
        let _turn = self.enter();
        // Its clock runs: a long start hands the turn over at its quantum.
        self.store.data_mut().start_clock();
        let attached = pglite::attach(&mut self.store, &self.instance, self.prefix, params_at, slot);
        self.store.data_mut().stop_clock();
        attached
    }

    /// Wire bytes to this backend. Returns its reply, the time it ran, and
    /// what became of the backend.
    pub(super) fn pg_wire(&mut self, bytes: &[u8]) -> (Result<Vec<u8>>, u64, After) {
        self.store.data_mut().ran_ns = 0;
        if let Some(gate) = &self.gate {
            if let Err(e) = gate.wait(std::time::Duration::from_secs(120)) {
                return (Err(e), 0, After::Running);
            }
        }
        let AddonAbi::Pglite(abi) = &self.abi else {
            return (Err(anyhow::anyhow!("not a postgres engine")), 0, After::Running);
        };
        let _native = crate::native_stack::enter();
        let turn = self.store.data().turns.as_ref().map(|t| t.enter());
        if let Some(pg) = &self.store.data().pg {
            pg.shared.make_current(pg.slot);
        }
        self.store.data_mut().start_clock();
        // A signal that came while it waited for these bytes, as a backend
        // reading from its client takes it: a terminate ends it here.
        let terminated = abi.idle_signals.as_ref().is_some_and(|f| f.call(&mut self.store, ()).is_ok_and(|s| s == 2));
        let (result, after) = if terminated {
            (Ok(super::backends::fatal("57P01", "terminating connection due to administrator command")), After::Gone)
        } else {
            // A trap leaves the backend's C state half undone: the pool
            // takes it out of the cluster (an `Err` here).
            let result = match pglite::forward_wire_trapped(&mut self.store, abi, bytes, false) {
                Ok((_, Some(trap))) => Err(anyhow::anyhow!("the database backend trapped: {trap}")),
                Ok((reply, None)) => Ok(reply),
                Err(e) => Err(e),
            };
            let after = if pglite::exited(&mut self.store, abi) {
                After::Gone
            } else if pglite::take_closed(&mut self.store, &self.instance, self.prefix) {
                After::Closed
            } else {
                After::Running
            };
            (result, after)
        };
        // Backends this call told to terminate, for the pool to end those
        // that are idle.
        self.pg_terminating = match (&after, &abi.terminating) {
            (After::Gone, _) | (_, None) => 0,
            (_, Some(f)) => f.call(&mut self.store, ()).unwrap_or(0) as u32,
        };
        self.store.data_mut().stop_clock();
        drop(turn);
        (result, self.store.data().ran_ns, after)
    }

    /// Send `sig` to the backend with `pid`, as Postgres' `kill` does, from
    /// this backend (it runs on its turn, as any call into it).
    pub(super) fn pg_signal(&mut self, pid: i32, sig: i32) -> Result<i32> {
        let _turn = self.enter();
        let name = format!("{}pgl_signal", self.prefix);
        let signal = self
            .instance
            .get_typed_func::<(i32, i32), i32>(&mut self.store, &name)
            .wt()
            .with_context(|| format!("{name} is not exported"))?;
        signal.call(&mut self.store, (pid, sig)).wt().context("pgl_signal")
    }

    /// End this attached backend: abort its transaction and give its
    /// `PGPROC` back. Nothing may run in it afterwards.
    /// Run this backend on the C stack whose top is `top` (it grows down).
    /// Between two calls only: no frame is on the stack it leaves.
    pub(super) fn pg_use_stack(&mut self, top: usize) -> Result<()> {
        // On a woken app, after its memory image is in place.
        if let Some(gate) = &self.gate {
            gate.wait(std::time::Duration::from_secs(120))?;
        }
        let _turn = self.enter();
        let name = format!("{}__stack_pointer", self.prefix);
        let top = i32::try_from(top).context("postgres stack above 2 GiB")?;
        self.instance
            .get_global(&mut self.store, &name)
            .with_context(|| format!("{name} is not exported"))?
            .set(&mut self.store, wasmtime::Val::I32(top))
            .wt()
            .with_context(|| format!("set {name}"))?;
        // Postgres measures its stack depth from here (max_stack_depth).
        let name = format!("{}pgl_stack_rebase", self.prefix);
        self.instance
            .get_typed_func::<(), ()>(&mut self.store, &name)
            .wt()
            .with_context(|| format!("{name} is not exported"))?
            .call(&mut self.store, ())
            .wt()
            .context("pgl_stack_rebase")
    }

    /// Pids the last call told to terminate (bit pid), if they have not
    /// run since.
    pub(super) fn take_terminating(&mut self) -> u32 {
        std::mem::take(&mut self.pg_terminating)
    }

    /// This idle backend takes the signals sent to it. `true` when that
    /// ended it.
    pub(super) fn pg_idle_signals(&mut self) -> bool {
        let _turn = self.enter();
        let AddonAbi::Pglite(abi) = &self.abi else { return false };
        abi.idle_signals.as_ref().is_some_and(|f| f.call(&mut self.store, ()).is_ok_and(|s| s == 2))
    }

    /// Put back the settings its last client set at startup. `false` when
    /// one could not be.
    pub(super) fn pg_client_reset(&mut self) -> bool {
        let _turn = self.enter();
        let AddonAbi::Pglite(abi) = &self.abi else { return true };
        match &abi.client_reset {
            Some(f) => f.call(&mut self.store, ()).is_ok_and(|ok| ok == 1),
            None => true,
        }
    }

    pub(super) fn pg_exit(&mut self) {
        let _turn = self.enter();
        pglite::backend_exit(&mut self.store, &self.instance, self.prefix);
    }

    /// The image of an attached backend: its wasm globals. Its memory is in
    /// the app's image and its files are in the leader's.
    pub(super) fn dump_globals(
        &mut self,
        deploy_id: &str,
        cancel: &std::sync::atomic::AtomicBool,
    ) -> Result<crate::snapshot::DumpResult> {
        self.store.data_mut().wasi.release();
        let meta = crate::snapshot::SnapshotMeta {
            deploy_id: deploy_id.to_string(),
            runtime_id: self.runtime_id.clone(),
            labels: Default::default(),
            file_table: Vec::new(),
        };
        crate::snapshot::dump_parts(&mut self.store, &self.instance, &meta, cancel, false)
    }

    pub(super) fn restore_globals(&mut self, snap: &Path) -> Result<()> {
        let meta = crate::snapshot::restore(&mut self.store, &self.instance, snap)?;
        if !self.runtime_id.is_empty() && meta.runtime_id != self.runtime_id {
            bail!("postgres backend image is from another build");
        }
        Ok(())
    }
}

impl Drop for AddonInstance {
    fn drop(&mut self) {
        // Do not call guest close on Drop (Tokio-unsafe).
    }
}

pub type SharedAddon = Arc<Mutex<AddonInstance>>;

/// What an engine asks of the host about its own threads.
///
/// `lacho_host.engine_yield`: an engine with several threads hands its turn
/// to the next one; any other engine goes straight on.
///
/// `lacho_host.engine_wait(addr, expected, timeout_us)` and
/// `engine_wake(addr, count)`: a futex for Postgres backends. A backend that
/// has to wait for another one (a lock, a latch) gives up its turn and
/// sleeps until that one wakes it or the time is up (`timeout_us < 0`: no
/// limit). Returns 0 woken, 1 the word at `addr` was not `expected`, 2 timed
/// out.
pub(super) fn link_engine_host(linker: &mut Linker<AddonStoreState>) -> Result<()> {
    linker
        .func_wrap("lacho_host", "engine_yield", |mut caller: wasmtime::Caller<'_, AddonStoreState>| {
            let Some(turns) = caller.data().turns.clone() else { return };
            if !turns.someone_waits() {
                return;
            }
            let pg = caller.data().pg.clone();
            // Handing over a Postgres backend's turn swaps its static memory:
            // it keeps the turn for a quantum.
            if pg.is_some() && caller.data().ran_since.is_some_and(|since| since.elapsed() < backends::QUANTUM) {
                return;
            }
            // The time other threads run is not this one's.
            caller.data_mut().stop_clock();
            turns.yield_now();
            if let Some(pg) = &pg {
                pg.shared.make_current(pg.slot);
            }
            caller.data_mut().start_clock();
        })
        .wt()
        .context("link engine_yield")?;
    linker
        .func_wrap(
            "lacho_host",
            "engine_wait",
            |mut caller: wasmtime::Caller<'_, AddonStoreState>, addr: i32, expected: i32, timeout_us: i64| -> wasmtime::Result<i32> {
                let timeout = (timeout_us >= 0).then(|| std::time::Duration::from_micros(timeout_us as u64));
                let Some(pg) = caller.data().pg.clone() else {
                    // An engine with no other backend: nothing can wake it.
                    return match timeout {
                        Some(t) => {
                            std::thread::sleep(t);
                            Ok(2)
                        }
                        None => Err(wasmtime::Error::msg("an engine waits and nothing can wake it")),
                    };
                };
                // A wait that starts while the app goes away would never end.
                if pg.shared.closing() {
                    return Err(wasmtime::Error::msg("postgres is stopping"));
                }
                let waiter = pg
                    .shared
                    .wait_begin(addr as u32, expected)
                    .map_err(|e| wasmtime::Error::msg(format!("{e:#}")))?;
                let Some(waiter) = waiter else { return Ok(1) };
                caller.data_mut().stop_clock();
                let woken = pg.shared.turns.away(|| pg.shared.wait_sleep(addr as u32, &waiter, timeout));
                pg.shared.make_current(pg.slot);
                caller.data_mut().start_clock();
                if pg.shared.closing() {
                    return Err(wasmtime::Error::msg("postgres is stopping"));
                }
                Ok(if woken { 0 } else { 2 })
            },
        )
        .wt()
        .context("link engine_wait")?;
    linker
        .func_wrap(
            "lacho_host",
            "engine_wake",
            |caller: wasmtime::Caller<'_, AddonStoreState>, addr: i32, count: i32| -> i32 {
                match &caller.data().pg {
                    Some(pg) => pg.shared.wake(addr as u32, count),
                    None => 0,
                }
            },
        )
        .wt()
        .context("link engine_wake")?;
    // `engine_heap(bytes)`: malloc's pages for an attached backend, from the
    // pages of one that exited when there are; 0 when there is no memory.
    // `engine_heap(0)`: where its pages last handed out end. -1: the engine
    // keeps no account with the host (the leader, an engine with one
    // backend) and grows the memory itself.
    linker
        .func_wrap("lacho_host", "engine_heap", |caller: wasmtime::Caller<'_, AddonStoreState>, bytes: i32| -> i32 {
            match &caller.data().pg {
                Some(pg) if pg.slot > 0 && bytes == 0 => pg.shared.heap_end(pg.slot) as i32,
                Some(pg) if pg.slot > 0 && bytes > 0 => match pg.shared.heap_take(pg.slot, bytes as usize) {
                    Ok(at) => at as i32,
                    Err(e) => {
                        tracing::warn!("postgres backend {}: no heap pages: {e:#}", pg.slot);
                        0
                    }
                },
                _ => -1,
            }
        })
        .wt()
        .context("link engine_heap")?;
    // `engine_stack()`: how deep the engine is on the host's native stack,
    // where its wasm frames are (its own C stack holds little of them):
    // bytes used by this call, or i32::MAX when the room left is too little.
    linker
        .func_wrap("lacho_host", "engine_stack", || -> i32 { crate::native_stack::used() })
        .wt()
        .context("link engine_stack")?;
    link_slow_file_calls(linker)
}

/// File calls that can take long and touch no guest memory while they run:
/// a sync to disk, and deleting a file (the time grows with the file: 600 MB
/// of a query's temp file took 135 ms). A Postgres backend makes them off its
/// turn, so the other connections run meanwhile, as they do beside a process
/// that sits in a system call.
///
/// Call after the WASI functions are in `linker`: these replace three.
fn link_slow_file_calls(linker: &mut Linker<AddonStoreState>) -> Result<()> {
    type Caller<'a> = wasmtime::Caller<'a, AddonStoreState>;
    linker.allow_shadowing(true);
    let linked = (|| -> Result<()> {
        linker
            .func_wrap("wasi_snapshot_preview1", "fd_sync", |mut caller: Caller<'_>, fd: i32| -> i32 {
                slow_file_call(&mut caller, |ctx| ctx.slow_sync(fd as u32, false))
            })
            .wt()?;
        linker
            .func_wrap("wasi_snapshot_preview1", "fd_datasync", |mut caller: Caller<'_>, fd: i32| -> i32 {
                slow_file_call(&mut caller, |ctx| ctx.slow_sync(fd as u32, true))
            })
            .wt()?;
        linker
            .func_wrap(
                "wasi_snapshot_preview1",
                "path_unlink_file",
                |mut caller: Caller<'_>, dirfd: i32, path: i32, len: i32| -> i32 {
                    let Some(path) = guest_bytes(&mut caller, path as u32 as usize, len as u32 as usize) else {
                        return p1::ERRNO_FAULT;
                    };
                    slow_file_call(&mut caller, |ctx| ctx.slow_unlink(dirfd as u32, path))
                },
            )
            .wt()?;
        Ok(())
    })();
    linker.allow_shadowing(false);
    linked.context("link slow file calls")
}

/// `len` bytes of the engine's memory at `at`, copied out.
fn guest_bytes(caller: &mut wasmtime::Caller<'_, AddonStoreState>, at: usize, len: usize) -> Option<Vec<u8>> {
    let end = at.checked_add(len)?;
    match caller.get_export("memory")? {
        wasmtime::Extern::Memory(m) => Some(m.data(&*caller).get(at..end)?.to_vec()),
        wasmtime::Extern::SharedMemory(m) => {
            let cells = m.data().get(at..end)?;
            // SAFETY: a copy out of memory the engine handed to this call.
            Some(cells.iter().map(|cell| unsafe { *cell.get() }).collect())
        }
        _ => None,
    }
}

/// Resolve a slow file call against the engine's files, then make it: off
/// the turn for a Postgres backend, on the spot for any other engine.
fn slow_file_call(
    caller: &mut wasmtime::Caller<'_, AddonStoreState>,
    prepare: impl FnOnce(&mut p1::WasiP1Ctx) -> Result<p1::SlowFileCall, i32>,
) -> i32 {
    let call = match prepare(caller.data_mut().wasi.get()) {
        Ok(call) => call,
        Err(errno) => return errno,
    };
    // The call has its own handle on the file: the other threads may use
    // the engine's files while it runs.
    caller.data_mut().wasi.release();
    // A file kept in memory: done already, nothing to wait for.
    if let Some(errno) = call.done() {
        return errno;
    }
    let Some(pg) = caller.data().pg.clone() else {
        return call.run();
    };
    #[cfg(test)]
    let delay = pg.shared.test_file_delay(pg.slot);
    caller.data_mut().stop_clock();
    let errno = pg.shared.turns.away(|| {
        #[cfg(test)]
        std::thread::sleep(delay);
        call.run()
    });
    pg.shared.make_current(pg.slot);
    caller.data_mut().start_clock();
    errno
}
