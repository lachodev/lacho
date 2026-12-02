//! Warm slots: checkout, cold wake, idle snapshot + eviction, LRU under memory pressure.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use serde::Serialize;

use crate::egress::FetchCallContext;
use crate::guest::{LoadedGuest, MemoryPart, WakeInput, Warm};
use crate::limits::EffectiveLimits;
use crate::serve::ServeError;
use crate::{artifacts, now_ms, orgs, policy, secrets, snapshot, vfs, Runtime};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum WakeMode {
    /// Guest + addons. Needs a deploy with a guest.
    Full,
    /// Addons only: database access before (or without) a guest.
    AddonsOnly,
}

#[derive(Clone)]
pub(crate) struct Slot {
    pub warm: Arc<Mutex<Warm>>,
    pub limits: EffectiveLimits,
    pub deploy_id: String,
    pub has_guest: bool,
    pub last_used_ms: Arc<AtomicU64>,
    pub last_memory: Arc<Mutex<Vec<MemoryPart>>>,
    pub in_use: Arc<AtomicU64>,
    /// Inbound work sets this so an in-flight idle snapshot aborts.
    pub snap_cancel: Arc<AtomicBool>,
    pub snapping: Arc<AtomicBool>,
}

impl Slot {
    pub fn remember_memory(&self, parts: Vec<MemoryPart>) {
        *self.last_memory.lock().expect("memory poisoned") = parts;
    }

    /// Live sizes if the guest is idle, else the last sizes seen.
    pub fn memory(&self) -> Vec<MemoryPart> {
        if let Ok(w) = self.warm.try_lock() {
            let parts = w.memory_parts();
            self.remember_memory(parts.clone());
            return parts;
        }
        self.last_memory.lock().expect("memory poisoned").clone()
    }

    pub fn memory_bytes(&self) -> u64 {
        self.memory().iter().map(|p| p.memory_bytes).sum()
    }
}

/// A checked-out slot. Dropping it releases the slot for eviction.
pub(crate) struct Lease {
    pub slot: Slot,
    pub cold: bool,
}

impl Drop for Lease {
    fn drop(&mut self) {
        self.slot.last_used_ms.store(now_ms(), Ordering::Relaxed);
        self.slot.in_use.fetch_sub(1, Ordering::AcqRel);
    }
}

#[derive(Default)]
pub(crate) struct Metrics {
    pub warm_hits: AtomicU64,
    pub cold_wakes: AtomicU64,
    pub evictions: AtomicU64,
    pub last_cold_wake_us: AtomicU64,
}

#[derive(Clone, Debug, Serialize)]
pub struct RuntimeStats {
    pub warm: usize,
    pub warm_hits: u64,
    pub cold_wakes: u64,
    pub evictions: u64,
    pub last_cold_wake_us: u64,
    pub host_memory_bytes: u64,
}

#[derive(Clone, Debug, Serialize)]
pub struct AppUsageReport {
    pub app_id: String,
    pub running: bool,
    pub memory_bytes: u64,
    pub memory_parts: Vec<MemoryPart>,
    pub usage: orgs::AppUsage,
}

#[derive(Clone, Debug, Serialize)]
pub struct OrgUsageReport {
    pub org_id: String,
    pub period_ends_at: String,
    pub memory_bytes: u64,
    pub limits: crate::UsageLimits,
    pub apps: Vec<AppUsageReport>,
}

impl Runtime {
    pub(crate) fn gate(&self, app_id: &str) -> Arc<Mutex<()>> {
        let mut gates = self.inner.gates.lock().expect("gates poisoned");
        Arc::clone(gates.entry(app_id.to_string()).or_default())
    }

    pub(crate) fn checkout(&self, app_id: &str, mode: WakeMode) -> Result<Lease, ServeError> {
        if let Some(lease) = self.warm_hit(app_id, mode) {
            return Ok(lease);
        }
        let gate = self.gate(app_id);
        let _gate = gate.lock().expect("gate poisoned");
        if let Some(lease) = self.warm_hit(app_id, mode) {
            return Ok(lease);
        }
        if mode == WakeMode::Full {
            // An addon-only slot is in the way of a full wake; its addons
            // close before the new slot opens them.
            let stale = {
                let mut map = self.inner.warm.lock().expect("warm poisoned");
                match map.get(app_id) {
                    Some(s) if !s.has_guest => map.remove(app_id),
                    _ => None,
                }
            };
            if let Some(stale) = stale {
                self.drop_slot(stale);
            }
        }
        let org_id =
            self.inner.orgs.org_id_for(app_id).ok_or_else(|| {
                ServeError::Internal(anyhow::anyhow!("app is not bound to an org"))
            })?;
        loop {
            match self.cold_wake(app_id, mode) {
                Ok(lease) => return Ok(lease),
                Err(ServeError::MemoryFull) => {
                    if !self.sleep_one_lru_idle(&org_id, app_id) {
                        return Err(ServeError::MemoryFull);
                    }
                }
                Err(e) => return Err(e),
            }
        }
    }

    fn warm_hit(&self, app_id: &str, mode: WakeMode) -> Option<Lease> {
        let map = self.inner.warm.lock().expect("warm poisoned");
        let slot = map.get(app_id)?;
        if mode == WakeMode::Full && !slot.has_guest {
            return None;
        }
        slot.snap_cancel.store(true, Ordering::Release);
        slot.in_use.fetch_add(1, Ordering::AcqRel);
        slot.last_used_ms.store(now_ms(), Ordering::Relaxed);
        self.inner.metrics.warm_hits.fetch_add(1, Ordering::Relaxed);
        Some(Lease {
            slot: slot.clone(),
            cold: false,
        })
    }

    fn cold_wake(&self, app_id: &str, mode: WakeMode) -> Result<Lease, ServeError> {
        let started = Instant::now();
        let dir = self.app_dir(app_id).map_err(ServeError::Internal)?;
        let limits = policy::effective(&dir, self.inner.cfg.defaults.clone())
            .map_err(ServeError::Internal)?;
        let guest = match mode {
            WakeMode::Full => Some(
                self.load_guest(app_id, &dir)?
                    .ok_or(ServeError::NotDeployed)?,
            ),
            WakeMode::AddonsOnly => None,
        };
        let budget = self
            .inner
            .orgs
            .budget_for_app(app_id)
            .map_err(ServeError::Internal)?;
        let probe = budget.fork();
        let env = if secrets::has_key(&dir) {
            secrets::load(&dir, app_id).map_err(ServeError::Internal)?
        } else {
            HashMap::new()
        };
        let last_used_ms = crate::new_last_used();
        let fetch_ctx = FetchCallContext {
            app_id: app_id.to_string(),
            durable_dir: dir.clone(),
            limits: limits.clone(),
            last_used_ms: Arc::clone(&last_used_ms),
            gate: Arc::clone(&self.inner.egress),
            orgs: Some(Arc::clone(&self.inner.orgs)),
        };
        let deploy_id = guest
            .as_ref()
            .map(|g| g.deploy_id.clone())
            .unwrap_or_default();
        let warm = Warm::wake(WakeInput {
            engine: &self.inner.engine,
            app_id,
            durable_dir: &dir,
            limits: limits.clone(),
            guest,
            addon_modules: &self.inner.addon_modules,
            budget,
            env,
            fetch_ctx,
            run: None,
        });
        let warm = match warm {
            Ok(w) => w,
            Err(e) if probe.take_refused() => {
                tracing::warn!("{app_id}: wake refused by memory limit: {e:#}");
                let _ = crate::app_logs::append(&dir, "warn", "host", "memory limit reached");
                return Err(ServeError::MemoryFull);
            }
            Err(e) => {
                crate::app_logs::append(&dir, "error", "host", &format!("wake failed: {e:#}")).ok();
                return Err(ServeError::Internal(e));
            }
        };
        let parts = warm.memory_parts();
        let slot = Slot {
            has_guest: warm.has_guest(),
            warm: Arc::new(Mutex::new(warm)),
            limits,
            deploy_id,
            last_used_ms,
            last_memory: Arc::new(Mutex::new(parts)),
            in_use: Arc::new(AtomicU64::new(1)),
            snap_cancel: Arc::new(AtomicBool::new(false)),
            snapping: Arc::new(AtomicBool::new(false)),
        };

        let mut map = self.inner.warm.lock().expect("warm poisoned");
        if let Some(existing) = map.get(app_id) {
            if mode == WakeMode::AddonsOnly || existing.has_guest {
                // Another thread won the race. Use its slot; ours goes away.
                existing.snap_cancel.store(true, Ordering::Release);
                existing.in_use.fetch_add(1, Ordering::AcqRel);
                let lease = Lease {
                    slot: existing.clone(),
                    cold: false,
                };
                drop(map);
                self.drop_slot(slot);
                return Ok(lease);
            }
        }
        if let Some(replaced) = map.insert(app_id.to_string(), slot.clone()) {
            drop(map);
            self.drop_slot(replaced);
        } else {
            drop(map);
        }
        let us = started.elapsed().as_micros() as u64;
        self.inner
            .metrics
            .cold_wakes
            .fetch_add(1, Ordering::Relaxed);
        self.inner
            .metrics
            .last_cold_wake_us
            .store(us, Ordering::Relaxed);
        Ok(Lease { slot, cold: true })
    }

    pub(crate) fn load_guest(
        &self,
        app_id: &str,
        dir: &std::path::Path,
    ) -> Result<Option<Arc<LoadedGuest>>, ServeError> {
        let Some(manifest) = artifacts::read_manifest(dir).map_err(ServeError::Internal)? else {
            return Ok(None);
        };
        if manifest.guest.is_none() {
            return Ok(None);
        }
        // Engines follow the app's attached addons: re-link when they changed.
        let attached = self.attached_kinds(dir);
        let relinked = artifacts::restitch_if_needed(
            &self.inner.engine,
            &self.inner.guest_linker,
            dir,
            &attached,
        )
        .map_err(ServeError::Internal)?;
        let manifest = if relinked {
            self.inner.guests.lock().expect("guests poisoned").remove(app_id);
            artifacts::read_manifest(dir)
                .map_err(ServeError::Internal)?
                .ok_or_else(|| ServeError::Internal(anyhow::anyhow!("manifest vanished")))?
        } else {
            manifest
        };
        let Some(gm) = manifest.guest.clone() else {
            return Ok(None);
        };
        if let Some(hit) = self
            .inner
            .guests
            .lock()
            .expect("guests poisoned")
            .get(app_id)
        {
            if hit.deploy_id == manifest.deploy_id {
                return Ok(Some(Arc::clone(hit)));
            }
        }
        let load = || -> Result<LoadedGuest> {
            let wasm_path = artifacts::current_dir(dir).join("guest.wasm");
            let code = {
                let bytes = std::fs::read(&wasm_path)
                    .with_context(|| format!("read {}", wasm_path.display()))?;
                let linker = if crate::guest::wasm_is_socket_guest(&bytes) {
                    &self.inner.guest_linker
                } else {
                    &self.inner.linker
                };
                let engine = &self.inner.engine;
                let module = artifacts::load_module(engine, dir)?;
                if crate::guest::imports_shared_memory(&module) {
                    crate::guest::GuestCode::Shared {
                        module,
                        linker: linker.clone(),
                    }
                } else {
                    let pre = linker.instantiate_pre(&module)?;
                    crate::guest::GuestCode::Core(pre)
                }
            };
            let vfs = if manifest.vfs_chunks {
                let chunks = artifacts::current_dir(dir).join("vfs-chunks");
                Some(Arc::new(vfs::load_vfs_store(&chunks).context("load vfs")?))
            } else {
                None
            };
            Ok(LoadedGuest {
                deploy_id: manifest.deploy_id.clone(),
                runtime_id: gm.runtime_id.clone(),
                code,
                vfs,
            })
        };
        let loaded = Arc::new(load().map_err(ServeError::Internal)?);
        self.inner
            .guests
            .lock()
            .expect("guests poisoned")
            .insert(app_id.to_string(), Arc::clone(&loaded));
        Ok(Some(loaded))
    }

    /// Hold the app so nothing else runs, flush addon files, then run `f`.
    /// `drop_slot` closes the warm instance first (restore replaces its files).
    pub fn exclusive<T>(
        &self,
        app_id: &str,
        drop_slot: bool,
        f: impl FnOnce(&std::path::Path) -> Result<T>,
    ) -> Result<T> {
        let gate = self.gate(app_id);
        let _gate = gate.lock().expect("gate poisoned");
        let dir = self.app_dir(app_id)?;
        if drop_slot {
            self.remove_slot(app_id, None);
            self.discard_guest_image(app_id);
        } else if let Some(slot) = self
            .inner
            .warm
            .lock()
            .expect("warm poisoned")
            .get(app_id)
            .cloned()
        {
            if slot.in_use.load(Ordering::Acquire) != 0 {
                anyhow::bail!("{app_id} is serving a request");
            }
            slot.warm
                .lock()
                .expect("warm slot poisoned")
                .flush_addons()
                .with_context(|| format!("flush addons for {app_id}"))?;
        }
        f(&dir)
    }

    /// Drop every warm guest so the next request boots from the current release.
    pub fn evict_all(&self) {
        let ids: Vec<String> = self
            .inner
            .warm
            .lock()
            .expect("warm poisoned")
            .keys()
            .cloned()
            .collect();
        for id in ids {
            self.evict(&id);
        }
    }

    /// Drop the warm slot without writing images. A guest image already on
    /// disk is still restored on the next wake if it matches the deploy,
    /// unless the app's engines live in that image and it has woken from it
    /// before: then the next wake boots from the engines' files.
    pub fn evict(&self, app_id: &str) {
        let gate = self.gate(app_id);
        let _gate = gate.lock().expect("gate poisoned");
        self.remove_slot(app_id, None);
    }

    /// Run the app's program once with `args` (after its name), as a socket
    /// guest's one-off command such as `migrate`. The app is held meanwhile:
    /// its warm instance closes first and requests wait, so one program at a
    /// time has its engines' files. Returns the exit code and what it printed.
    pub(crate) fn run_program(
        &self,
        app_id: &str,
        args: &[String],
        timeout: Duration,
    ) -> Result<(i32, String), ServeError> {
        let dir = self.app_dir(app_id).map_err(ServeError::Internal)?;
        let guest = self
            .load_guest(app_id, &dir)?
            .ok_or(ServeError::NotDeployed)?;
        self.exclusive(app_id, true, |dir| {
            let limits = policy::effective(dir, self.inner.cfg.defaults.clone())?;
            let budget = self.inner.orgs.budget_for_app(app_id)?;
            let env = if secrets::has_key(dir) {
                secrets::load(dir, app_id)?
            } else {
                HashMap::new()
            };
            let fetch_ctx = FetchCallContext {
                app_id: app_id.to_string(),
                durable_dir: dir.to_path_buf(),
                limits: limits.clone(),
                last_used_ms: crate::new_last_used(),
                gate: Arc::clone(&self.inner.egress),
                orgs: Some(Arc::clone(&self.inner.orgs)),
            };
            let argv = std::iter::once(app_id.to_string())
                .chain(args.iter().cloned())
                .collect();
            let run = crate::guest::ProgramRun::new(argv);
            let mut warm = Warm::wake(WakeInput {
                engine: &self.inner.engine,
                app_id,
                durable_dir: dir,
                limits,
                guest: Some(guest),
                addon_modules: &self.inner.addon_modules,
                budget,
                env,
                fetch_ctx,
                run: Some(Arc::clone(&run)),
            })?;
            let code = run.wait(timeout);
            let output = warm.take_guest_output();
            // What the program wrote reaches the engines' files before the
            // next wake opens them.
            let flushed = warm.flush_addons();
            drop(warm);
            flushed.context("flush addons after the run")?;
            match code {
                Some(code) => Ok((code, output)),
                None => anyhow::bail!(
                    "the command did not finish in {}s; it was stopped\n{output}",
                    timeout.as_secs()
                ),
            }
        })
        .map_err(ServeError::Internal)
    }

    /// Drop the warm slot and its guest image so the next request boots the
    /// guest fresh. Addon data and images are kept.
    pub fn restart(&self, app_id: &str) {
        let gate = self.gate(app_id);
        let _gate = gate.lock().expect("gate poisoned");
        self.remove_slot(app_id, None);
        self.discard_guest_image(app_id);
    }

    /// Take this exact slot out of service if it is still current.
    pub(crate) fn forget_slot(&self, app_id: &str, slot: &Slot) {
        let gate = self.gate(app_id);
        let _gate = gate.lock().expect("gate poisoned");
        self.remove_slot(app_id, Some(slot));
    }

    /// [`Runtime::restart`] for one failed slot; a newer slot is left alone.
    pub(crate) fn restart_slot(&self, app_id: &str, slot: &Slot) {
        let gate = self.gate(app_id);
        let _gate = gate.lock().expect("gate poisoned");
        if self.remove_slot(app_id, Some(slot)) {
            self.discard_guest_image(app_id);
        }
    }

    /// Remove and drop the app's slot (only `only` if given). Caller holds
    /// the app's gate. A slot no longer in the map was dropped by whoever
    /// removed it.
    fn remove_slot(&self, app_id: &str, only: Option<&Slot>) -> bool {
        let removed = {
            let mut map = self.inner.warm.lock().expect("warm poisoned");
            match (map.get(app_id), only) {
                (Some(live), Some(s)) if !Arc::ptr_eq(&live.warm, &s.warm) => None,
                (Some(_), _) => map.remove(app_id),
                (None, _) => None,
            }
        };
        match removed {
            Some(s) => {
                self.drop_slot(s);
                true
            }
            None => false,
        }
    }

    fn discard_guest_image(&self, app_id: &str) {
        if let Ok(dir) = self.app_dir(app_id) {
            if let Err(e) = snapshot::invalidate_guest(&dir) {
                tracing::warn!("{app_id}: discard guest image: {e:#}");
            }
        }
    }

    /// After the deploy warmup request: write images and sleep when the
    /// runtime can dump; otherwise keep the slot warm so the first user
    /// request is not another `_start`.
    pub(crate) fn persist_boot(&self, app_id: &str) -> bool {
        let gate = self.gate(app_id);
        let _gate = gate.lock().expect("gate poisoned");
        let Some(slot) = self
            .inner
            .warm
            .lock()
            .expect("warm poisoned")
            .get(app_id)
            .cloned()
        else {
            return false;
        };
        let deadline = Instant::now() + Duration::from_millis(slot.limits.request_timeout_ms);
        loop {
            {
                let mut w = slot.warm.lock().expect("warm slot poisoned");
                if !w.is_quiet() && Instant::now() < deadline {
                    drop(w);
                    thread::sleep(Duration::from_millis(5));
                    continue;
                }
                if !w.is_quiet() {
                    tracing::info!("{app_id}: deploy boot stayed warm; dump not quiet");
                    return false;
                }
                match w.dump_images(&slot.deploy_id, snapshot::never_cancel()) {
                    Ok(Some(files)) => {
                        if let Err(e) = commit_images(app_id, files, snapshot::never_cancel()) {
                            tracing::info!("{app_id}: deploy snapshot write: {e:#}");
                            return false;
                        }
                    }
                    Ok(None) => {
                        tracing::info!("{app_id}: deploy boot stayed warm (no guest dump)");
                        return false;
                    }
                    Err(e) => {
                        tracing::info!("{app_id}: deploy snapshot: {e:#}");
                        return false;
                    }
                }
                {
                    let mut map = self.inner.warm.lock().expect("warm poisoned");
                    if map
                        .get(app_id)
                        .is_some_and(|live| Arc::ptr_eq(&live.warm, &slot.warm))
                    {
                        map.remove(app_id);
                    }
                }
                w.close(None);
            }
            self.drop_slot(slot);
            self.inner.metrics.evictions.fetch_add(1, Ordering::Relaxed);
            return true;
        }
    }

    /// Write the slot's images, then drop it. The next request resumes from
    /// the saved state. Waits up to the request timeout for in-flight work;
    /// past that the slot is dropped without an image.
    pub fn sleep(&self, app_id: &str) {
        let gate = self.gate(app_id);
        let _gate = gate.lock().expect("gate poisoned");
        let Some(slot) = self
            .inner
            .warm
            .lock()
            .expect("warm poisoned")
            .get(app_id)
            .cloned()
        else {
            return;
        };
        let deadline = Instant::now() + Duration::from_millis(slot.limits.request_timeout_ms);
        loop {
            {
                let mut w = slot.warm.lock().expect("warm slot poisoned");
                let quiet = w.is_quiet();
                if quiet || Instant::now() >= deadline {
                    {
                        let mut map = self.inner.warm.lock().expect("warm poisoned");
                        if map
                            .get(app_id)
                            .is_some_and(|live| Arc::ptr_eq(&live.warm, &slot.warm))
                        {
                            map.remove(app_id);
                        }
                    }
                    if quiet {
                        match w.dump_images(&slot.deploy_id, snapshot::never_cancel()) {
                            Ok(Some(files)) => {
                                if let Err(e) = commit_images(app_id, files, snapshot::never_cancel()) {
                                    tracing::info!("{app_id}: sleep snapshot write: {e:#}");
                                }
                            }
                            Ok(None) => tracing::info!("{app_id}: sleep without image; the app was not at rest"),
                            Err(e) => tracing::info!("{app_id}: sleep snapshot: {e:#}"),
                        }
                    } else {
                        tracing::info!("{app_id}: sleep without image; work still in flight");
                    }
                    w.close(None);
                    break;
                }
            }
            thread::sleep(Duration::from_millis(5));
        }
        self.drop_slot(slot);
        self.inner.metrics.evictions.fetch_add(1, Ordering::Relaxed);
    }

    /// Addons always shut down cleanly (Valkey writes its RDB, PGlite checkpoints).
    fn drop_slot(&self, slot: Slot) {
        if let Ok(mut w) = slot.warm.lock() {
            w.prepare_drop();
        }
        drop(slot);
    }

    pub fn is_warm(&self, app_id: &str) -> bool {
        self.inner
            .warm
            .lock()
            .expect("warm poisoned")
            .contains_key(app_id)
    }

    fn sleep_one_lru_idle(&self, org_id: &str, except: &str) -> bool {
        let victim = {
            let map = self.inner.warm.lock().expect("warm poisoned");
            orgs::pick_lru_idle_app_id(map.iter().filter(|(k, _)| k.as_str() != except).map(
                |(k, slot)| {
                    (
                        k.as_str(),
                        slot.last_used_ms.load(Ordering::Relaxed),
                        slot.in_use.load(Ordering::Relaxed),
                        self.inner.orgs.org_id_for(k).as_deref() == Some(org_id)
                            && !slot.snapping.load(Ordering::Relaxed),
                    )
                },
            ))
        };
        let Some(victim) = victim else {
            return false;
        };
        let Some(slot) = self
            .inner
            .warm
            .lock()
            .expect("warm poisoned")
            .get(&victim)
            .cloned()
        else {
            return false;
        };
        let slept = self.try_idle_evict(&victim, slot);
        if slept {
            tracing::info!("{victim}: slept (org memory LRU)");
        }
        slept
    }

    /// Snapshot under the slot lock, write after, and only drop the slot if
    /// nothing arrived meanwhile.
    fn try_idle_evict(&self, app_id: &str, slot: Slot) -> bool {
        if slot.in_use.load(Ordering::Acquire) != 0 {
            return false;
        }
        // Never wait here: the caller may hold another app's gate.
        let gate = self.gate(app_id);
        let Ok(_gate) = gate.try_lock() else {
            return false;
        };
        if slot
            .snapping
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Relaxed)
            .is_err()
        {
            return false;
        }
        slot.snap_cancel.store(false, Ordering::Release);
        let abort = || {
            slot.snapping.store(false, Ordering::Release);
            false
        };
        let busy =
            || slot.in_use.load(Ordering::Acquire) != 0 || slot.snap_cancel.load(Ordering::Acquire);

        let dumped = {
            let mut w = slot.warm.lock().expect("warm slot poisoned");
            if busy() {
                None
            } else {
                match w.dump_images(&slot.deploy_id, &slot.snap_cancel) {
                    Ok(files) => files,
                    Err(e) => {
                        tracing::warn!("{app_id}: snapshot failed: {e:#}");
                        None
                    }
                }
            }
        };
        let Some(files) = dumped else {
            return abort();
        };
        if busy() {
            return abort();
        }
        match commit_images(app_id, files, &slot.snap_cancel) {
            Ok(true) => {}
            Ok(false) => return abort(),
            Err(e) => {
                tracing::warn!("{app_id}: snapshot write failed: {e:#}");
                return abort();
            }
        }
        let leaving = {
            let mut map = self.inner.warm.lock().expect("warm poisoned");
            match map.get(app_id) {
                Some(live)
                    if Arc::ptr_eq(&live.warm, &slot.warm)
                        && live.in_use.load(Ordering::Acquire) == 0
                        && !live.snap_cancel.load(Ordering::Acquire) =>
                {
                    map.remove(app_id)
                }
                _ => return abort(),
            }
        };
        if let Some(leaving) = leaving {
            self.drop_slot(leaving);
        }
        // A sleeping app keeps nothing in memory: its compiled code is read
        // again from its file at the next wake.
        self.inner.guests.lock().expect("guests poisoned").remove(app_id);
        self.inner.metrics.evictions.fetch_add(1, Ordering::Relaxed);
        true
    }

    pub(crate) fn spawn_sweeper(&self) {
        let weak = Arc::downgrade(&self.inner);
        thread::Builder::new()
            .name("lacho-sweeper".into())
            .spawn(move || {
                let mut tick: u64 = 0;
                loop {
                    thread::sleep(Duration::from_secs(1));
                    let Some(inner) = weak.upgrade() else {
                        return;
                    };
                    let rt = Runtime { inner };
                    rt.sweep_idle();
                    rt.accrue_memory();
                    tick += 1;
                    if tick.is_multiple_of(10) {
                        rt.inner.orgs.flush();
                    }
                    if tick.is_multiple_of(60) {
                        rt.measure_disk();
                    }
                }
            })
            .expect("spawn sweeper");
    }

    fn sweep_idle(&self) {
        let now = now_ms();
        let warm_max = self.inner.cfg.warm_max;
        let victims: Vec<(String, Slot)> = {
            let map = self.inner.warm.lock().expect("warm poisoned");
            let idle = |s: &Slot| {
                s.in_use.load(Ordering::Acquire) == 0 && !s.snapping.load(Ordering::Acquire)
            };
            // Addon-only slots serve database sessions with long gaps between
            // batches; they leave only through LRU pressure.
            let mut chosen: Vec<String> = map
                .iter()
                .filter(|(_, s)| {
                    idle(s)
                        && s.has_guest
                        && now.saturating_sub(s.last_used_ms.load(Ordering::Relaxed))
                            > s.limits.idle_before_sleep_ms
                })
                .map(|(k, _)| k.clone())
                .collect();
            let survivors = map.len().saturating_sub(chosen.len());
            if survivors > warm_max {
                let mut rest: Vec<(&String, u64)> = map
                    .iter()
                    .filter(|(k, s)| idle(s) && !chosen.contains(k))
                    .map(|(k, s)| (k, s.last_used_ms.load(Ordering::Relaxed)))
                    .collect();
                rest.sort_by_key(|(_, last)| *last);
                chosen.extend(
                    rest.into_iter()
                        .take(survivors - warm_max)
                        .map(|(k, _)| k.clone()),
                );
            }
            chosen
                .into_iter()
                .filter_map(|k| map.get(&k).cloned().map(|s| (k, s)))
                .collect()
        };
        for (app_id, slot) in victims {
            if self.try_idle_evict(&app_id, slot) {
                tracing::info!("{app_id}: slept (idle)");
            }
        }
    }

    fn running_by_org(&self) -> HashMap<String, HashMap<String, u64>> {
        let slots: Vec<(String, Slot)> = {
            let map = self.inner.warm.lock().expect("warm poisoned");
            map.iter().map(|(k, s)| (k.clone(), s.clone())).collect()
        };
        let mut out: HashMap<String, HashMap<String, u64>> = HashMap::new();
        for (app_id, slot) in slots {
            if let Some(org) = self.inner.orgs.org_id_for(&app_id) {
                out.entry(org)
                    .or_default()
                    .insert(app_id, slot.memory_bytes());
            }
        }
        out
    }

    fn accrue_memory(&self) {
        let running = self.running_by_org();
        let now = now_ms();
        for org_id in self.inner.orgs.org_ids() {
            let apps = running.get(&org_id).cloned().unwrap_or_default();
            if let Err(e) = self.inner.orgs.accrue_warm_memory(&org_id, &apps, now) {
                tracing::info!("usage accrue {org_id}: {e:#}");
            }
        }
    }

    /// Addon data on disk per app.
    fn measure_disk(&self) {
        let apps: Vec<(String, PathBuf)> = self
            .inner
            .orgs
            .org_ids()
            .into_iter()
            .flat_map(|org| {
                let root = self.inner.cfg.data_root.join(&org);
                std::fs::read_dir(&root)
                    .into_iter()
                    .flatten()
                    .flatten()
                    .filter(|e| e.path().is_dir())
                    .map(|e| (e.file_name().to_string_lossy().into_owned(), e.path()))
                    .collect::<Vec<_>>()
            })
            .collect();
        for (app_id, dir) in apps {
            let mut bytes = 0u64;
            for kind in self.inner.addon_modules.kinds() {
                bytes += dir_size(&dir.join(kind));
            }
            self.inner.orgs.record_disk(&app_id, bytes);
        }
    }

    pub(crate) fn snapshot_all(&self) {
        let slots: Vec<(String, Slot)> = {
            let map = self.inner.warm.lock().expect("warm poisoned");
            map.iter().map(|(k, s)| (k.clone(), s.clone())).collect()
        };
        for (app_id, slot) in slots {
            let mut w = slot.warm.lock().expect("warm slot poisoned");
            match w.dump_images(&slot.deploy_id, snapshot::never_cancel()) {
                Ok(Some(files)) => {
                    if let Err(e) = commit_images(&app_id, files, snapshot::never_cancel()) {
                        tracing::info!("{app_id}: shutdown snapshot: {e:#}");
                    }
                }
                Ok(None) => {}
                Err(e) => tracing::info!("{app_id}: shutdown snapshot: {e:#}"),
            }
            w.prepare_drop();
        }
    }

    pub fn stats(&self) -> RuntimeStats {
        let m = &self.inner.metrics;
        RuntimeStats {
            warm: self.inner.warm.lock().expect("warm poisoned").len(),
            warm_hits: m.warm_hits.load(Ordering::Relaxed),
            cold_wakes: m.cold_wakes.load(Ordering::Relaxed),
            evictions: m.evictions.load(Ordering::Relaxed),
            last_cold_wake_us: m.last_cold_wake_us.load(Ordering::Relaxed),
            host_memory_bytes: self.inner.orgs.host_memory_used(),
        }
    }

    /// Usage for one org: period counters plus live memory per app.
    pub fn usage(&self, org_id: &str) -> Result<OrgUsageReport> {
        let live: HashMap<String, Vec<MemoryPart>> = {
            let map = self.inner.warm.lock().expect("warm poisoned");
            map.iter()
                .filter(|(k, _)| self.inner.orgs.org_id_for(k).as_deref() == Some(org_id))
                .map(|(k, s)| (k.clone(), s.clone()))
                .collect::<Vec<_>>()
        }
        .into_iter()
        .map(|(k, s)| (k, s.memory()))
        .collect();
        let counters = self.inner.orgs.usage(org_id)?;
        let mut ids: Vec<String> = counters.apps.keys().cloned().collect();
        for k in live.keys() {
            if !ids.contains(k) {
                ids.push(k.clone());
            }
        }
        ids.sort();
        let apps = ids
            .into_iter()
            .map(|app_id| {
                let parts = live.get(&app_id).cloned();
                AppUsageReport {
                    running: parts.is_some(),
                    memory_bytes: parts
                        .as_ref()
                        .map(|p| p.iter().map(|x| x.memory_bytes).sum())
                        .unwrap_or(0),
                    memory_parts: parts.unwrap_or_default(),
                    usage: counters.apps.get(&app_id).cloned().unwrap_or_default(),
                    app_id,
                }
            })
            .collect();
        Ok(OrgUsageReport {
            org_id: org_id.to_string(),
            period_ends_at: chrono::DateTime::from_timestamp(counters.period_ends_at_unix, 0)
                .map(|t| t.to_rfc3339_opts(chrono::SecondsFormat::Secs, true))
                .unwrap_or_default(),
            memory_bytes: counters.memory_bytes,
            limits: counters.limits,
            apps,
        })
    }
}

fn commit_images(
    app_id: &str,
    files: Vec<(PathBuf, snapshot::Image)>,
    cancel: &AtomicBool,
) -> Result<bool> {
    let mut dirs = std::collections::BTreeSet::new();
    let mut files = files.into_iter();
    while let Some((path, image)) = files.next() {
        if !snapshot::commit_image(&path, &image, cancel)? {
            // The rest are not named: their staged files go.
            files.for_each(|(_, image)| image.discard());
            return Ok(false);
        }
        let kind = path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("image");
        if kind == "guest" {
            tracing::info!("{app_id}: saved guest memory");
        } else {
            tracing::info!("{app_id}: saved addon memory kind={kind}");
        }
        dirs.insert(path.parent().map(|d| d.to_path_buf()).unwrap_or_default());
    }
    // The whole set is written: it is the app's state again.
    for dir in dirs {
        snapshot::mark_fresh(&dir)?;
    }
    Ok(true)
}

fn dir_size(path: &std::path::Path) -> u64 {
    let Ok(meta) = std::fs::symlink_metadata(path) else {
        return 0;
    };
    if meta.is_file() {
        return meta.len();
    }
    if !meta.is_dir() {
        return 0;
    }
    std::fs::read_dir(path)
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| dir_size(&e.path()))
        .sum()
}
