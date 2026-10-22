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
//! The host preopens `{durable}/{kind}` as `/data` and meters fuel. SQLite
//! save/restores `image/{kind}.snap`. PGlite is file-backed PGDATA only
//! (CHECKPOINT, no heap snap). The host does not interpret SQL.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use anyhow::{bail, Context, Result};

use crate::WasmtimeResult;
use wasmtime::{Engine, Linker, Memory, Module, Store, TypedFunc};
use wasmtime_wasi::p1::{self, WasiP1Ctx};
use wasmtime_wasi::{FsPerms, WasiCtxBuilder};

use super::pglite::{self, PgliteAbi};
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
    memory: Memory,
    abi: AddonAbi,
    data_dir: PathBuf,
    /// SHA-256 of prepared addon wasm — must match snap `runtime_id`.
    runtime_id: String,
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
    ) -> Result<Self> {
        if pglite::module_is_pglite(module) {
            let (store, instance, memory, abi) = pglite::instantiate(
                engine,
                module,
                kind,
                data_dir.clone(),
                prefix_dir,
                memory_budget,
            )?;
            return Ok(Self {
                kind: kind.to_string(),
                store,
                instance,
                memory,
                abi: AddonAbi::Pglite(abi),
                data_dir,
                runtime_id: runtime_id.to_string(),
            });
        }

        std::fs::create_dir_all(&data_dir)
            .with_context(|| format!("create addon data dir {}", data_dir.display()))?;

        let mut builder = WasiCtxBuilder::new();
        builder.inherit_stderr();
        builder
            .preopened_dir(&data_dir, "/data", FsPerms::ReadWrite)
            .wt().with_context(|| format!("preopen {} as /data", data_dir.display()))?;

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

        let instance = linker
            .instantiate(&mut store, module)
            .wt().with_context(|| format!("instantiate addon wasm kind={kind}"))?;

        let memory = instance
            .get_memory(&mut store, "memory")
            .context("addon missing memory")?;
        let open = instance
            .get_typed_func::<(), i32>(&mut store, "lacho_addon_open")
            .wt().context("addon missing lacho_addon_open")?;
        let call = instance
            .get_typed_func::<(i32, i32, i32, i32), i32>(&mut store, "lacho_addon_call")
            .wt().context("addon missing lacho_addon_call")?;
        let close = instance
            .get_typed_func::<(), i32>(&mut store, "lacho_addon_close")
            .wt().context("addon missing lacho_addon_close")?;
        let abandon = instance
            .get_typed_func::<(), i32>(&mut store, "lacho_addon_abandon")
            .wt().context("addon missing lacho_addon_abandon")?;
        let alloc = instance
            .get_typed_func::<(u32,), i32>(&mut store, "lacho_addon_alloc")
            .wt().context("addon missing lacho_addon_alloc")?;
        let free = instance
            .get_typed_func::<(i32, u32), ()>(&mut store, "lacho_addon_free")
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
        let mut svc = Self::instantiate(
            engine,
            module,
            kind,
            data_dir,
            runtime_id,
            prefix_dir,
            memory_budget,
        )?;
        svc.call_open(false)?;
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
        if pglite::module_is_pglite(module) {
            // File-backed PGDATA only. Heap restore leaves dead WASI fds
            // (silent `.in`). Wake is a new instantiate + open.
            let _ = std::fs::remove_file(snap_path);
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
        let mut svc = Self::instantiate(
            engine,
            module,
            kind,
            data_dir,
            runtime_id,
            prefix_dir,
            memory_budget,
        )?;
        let meta = crate::snapshot::restore(&mut svc.store, &svc.instance, snap_path)
            .with_context(|| format!("restore addon memory kind={kind}"))?;
        if !deploy_id.is_empty() && !meta.deploy_id.is_empty() && meta.deploy_id != deploy_id {
            bail!(
                "addon snapshot deploy_id mismatch kind={kind} (have={}, want={deploy_id})",
                meta.deploy_id
            );
        }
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
            AddonAbi::Pglite(_) => pglite::open(
                &mut self.store,
                &self.instance,
                &self.data_dir,
                after_restore,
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
        let _ = pglite::checkpoint(&mut self.store, pgl);
        let _ = pglite::shutdown(&mut self.store, pgl);
    }

    pub fn dump_image(
        &mut self,
        durable_dir: &Path,
        deploy_id: &str,
        cancel: &std::sync::atomic::AtomicBool,
    ) -> Result<crate::snapshot::DumpResult> {
        if let AddonAbi::Pglite(pgl) = &self.abi {
            pglite::checkpoint(&mut self.store, pgl).ok();
            // Rows live in `{durable}/postgres/`. Never write a 161 MB heap snap.
            let stale = crate::snapshot::image_path(durable_dir, &self.kind);
            let _ = std::fs::remove_file(&stale);
            return Ok(crate::snapshot::DumpResult::Bytes(Vec::new()));
        }
        let meta = crate::snapshot::SnapshotMeta {
            deploy_id: deploy_id.to_string(),
            runtime_id: self.runtime_id.clone(),
            labels: Default::default(),
        };
        crate::snapshot::dump(&mut self.store, &self.instance, &meta, cancel)
    }

    pub fn call_packet(&mut self, request: &[u8], fuel_budget: u64) -> (Result<Vec<u8>>, u64) {
        if let Err(error) = self.store.set_fuel(fuel_budget) {
            return (Err(anyhow::Error::from(error)), 0);
        }
        let result = self.call_packet_inner(request);
        let remaining = self.store.get_fuel().unwrap_or(0);
        (result, fuel_budget.saturating_sub(remaining))
    }

    fn call_packet_inner(&mut self, request: &[u8]) -> Result<Vec<u8>> {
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
