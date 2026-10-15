//! Org and app usage: shared memory pools, period counters, request windows.
//!
//! Neutral by design: limits are optional (`None` = unlimited) and come from
//! whoever owns them (operator, or a plugin through core). Usage is always
//! recorded, limited or not.

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use crate::limits::{OnLimit, UsageLimits};
use crate::memory_budget::{AppMemoryBudget, UNLIMITED};

/// Per-app counters for the current period.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct AppUsage {
    #[serde(default)]
    pub cpu_cycles: u64,
    #[serde(default)]
    pub gb_hours_milli: u64,
    #[serde(default)]
    pub requests: u64,
    #[serde(default)]
    pub egress_requests: u64,
    #[serde(default)]
    pub egress_bytes: u64,
    #[serde(default)]
    pub memory_peak_bytes: u64,
    #[serde(default)]
    pub disk_bytes: u64,
    /// Milliseconds spent building this period.
    #[serde(default)]
    pub build_ms: u64,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct PersistedUsage {
    period_ends_at_unix: i64,
    #[serde(default)]
    apps: HashMap<String, AppUsage>,
}

struct OrgState {
    limits: UsageLimits,
    memory: AppMemoryBudget,
    period_ends_at_unix: i64,
    apps: HashMap<String, AppUsage>,
    last_sample_ms: u64,
    last_running: HashMap<String, u64>,
    dirty: bool,
}

#[derive(Default)]
struct Window {
    start_ms: u64,
    count: u32,
}

/// Why a request was refused.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LimitHit {
    Memory,
    CpuPeriod,
    GbHoursPeriod,
    EgressBytesPeriod,
    Rate,
}

impl LimitHit {
    pub fn describe(&self) -> &'static str {
        match self {
            LimitHit::Memory => "memory limit reached",
            LimitHit::CpuPeriod => "CPU limit for this period reached",
            LimitHit::GbHoursPeriod => "memory-hours limit for this period reached",
            LimitHit::EgressBytesPeriod => "egress limit for this period reached",
            LimitHit::Rate => "request rate limit reached",
        }
    }
}

#[derive(Clone, Debug)]
pub struct Denied {
    pub hit: LimitHit,
    pub on_limit: OnLimit,
    pub retry_after_secs: u64,
    /// `org` or `app`: whose limit was hit.
    pub scope: &'static str,
}

impl std::fmt::Display for Denied {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} ({} limit)", self.hit.describe(), self.scope)
    }
}

impl std::error::Error for Denied {}

pub struct OrgTable {
    data_root: PathBuf,
    host_memory: AppMemoryBudget,
    inner: Mutex<HashMap<String, OrgState>>,
    app_org: Mutex<HashMap<String, String>>,
    app_limits: Mutex<HashMap<String, UsageLimits>>,
    windows: Mutex<HashMap<String, Window>>,
}

const ORG_LIMITS_FILE: &str = "limits.json";
const ORG_USAGE_FILE: &str = "usage.json";
const APP_LIMITS_FILE: &str = "usage_limits.json";

impl OrgTable {
    /// `host_memory_bytes`: total linear memory every org together may hold.
    pub fn new(data_root: PathBuf, host_memory_bytes: Option<u64>) -> Self {
        let table = Self {
            data_root,
            host_memory: AppMemoryBudget::new(
                host_memory_bytes.map(|b| b as usize).unwrap_or(UNLIMITED),
            ),
            inner: Mutex::new(HashMap::new()),
            app_org: Mutex::new(HashMap::new()),
            app_limits: Mutex::new(HashMap::new()),
            windows: Mutex::new(HashMap::new()),
        };
        if let Err(e) = table.load_bindings() {
            tracing::info!("org bindings load: {e:#}");
        }
        table
    }

    fn org_dir(&self, org_id: &str) -> PathBuf {
        self.data_root.join(safe_id(org_id))
    }

    pub fn app_dir(&self, org_id: &str, app_id: &str) -> PathBuf {
        self.org_dir(org_id).join(safe_id(app_id))
    }

    pub fn app_dir_for_id(&self, app_id: &str) -> Option<PathBuf> {
        self.org_id_for(app_id)
            .map(|org_id| self.app_dir(&org_id, app_id))
    }

    pub fn host_memory_used(&self) -> u64 {
        self.host_memory.used() as u64
    }

    fn load_bindings(&self) -> Result<()> {
        let Ok(entries) = fs::read_dir(&self.data_root) else {
            return Ok(());
        };
        for entry in entries.flatten() {
            let org_id = entry.file_name().to_string_lossy().into_owned();
            if is_reserved_name(&org_id) || !entry.path().is_dir() {
                continue;
            }
            let Ok(children) = fs::read_dir(entry.path()) else {
                continue;
            };
            for child in children.flatten() {
                if !child.path().is_dir() {
                    continue;
                }
                let app_id = child.file_name().to_string_lossy().into_owned();
                if is_reserved_name(&app_id) {
                    continue;
                }
                let limits_path = child.path().join(APP_LIMITS_FILE);
                if limits_path.is_file() {
                    if let Ok(text) = fs::read_to_string(&limits_path) {
                        if let Ok(limits) = serde_json::from_str::<UsageLimits>(&text) {
                            self.app_limits
                                .lock()
                                .expect("app_limits poisoned")
                                .insert(app_id.clone(), limits);
                        }
                    }
                }
                self.app_org
                    .lock()
                    .expect("app_org poisoned")
                    .insert(app_id, org_id.clone());
            }
            self.ensure_loaded(&org_id)?;
        }
        Ok(())
    }

    fn ensure_loaded(&self, org_id: &str) -> Result<()> {
        if self
            .inner
            .lock()
            .expect("orgs poisoned")
            .contains_key(org_id)
        {
            return Ok(());
        }
        let dir = self.org_dir(org_id);
        let limits: UsageLimits = read_json(&dir.join(ORG_LIMITS_FILE))?.unwrap_or_default();
        let usage: PersistedUsage = read_json(&dir.join(ORG_USAGE_FILE))?.unwrap_or_default();
        let now = now_unix();
        let (period, apps) = if usage.period_ends_at_unix > now {
            (usage.period_ends_at_unix, usage.apps)
        } else {
            (next_period_end(now), HashMap::new())
        };
        let memory = self
            .host_memory
            .child(limits.memory_bytes.map(|b| b as usize).unwrap_or(UNLIMITED));
        self.inner
            .lock()
            .expect("orgs poisoned")
            .entry(org_id.to_string())
            .or_insert(OrgState {
                limits,
                memory,
                period_ends_at_unix: period,
                apps,
                last_sample_ms: 0,
                last_running: HashMap::new(),
                dirty: false,
            });
        Ok(())
    }

    fn with_org<R>(&self, org_id: &str, f: impl FnOnce(&mut OrgState) -> R) -> Result<R> {
        self.ensure_loaded(org_id)?;
        let mut inner = self.inner.lock().expect("orgs poisoned");
        let state = inner
            .get_mut(org_id)
            .ok_or_else(|| anyhow::anyhow!("org {org_id} not loaded"))?;
        roll_period(state);
        Ok(f(state))
    }

    /// Replace an org's limits. Existing usage is kept.
    pub fn set_org_limits(&self, org_id: &str, limits: UsageLimits) -> Result<()> {
        let dir = self.org_dir(org_id);
        fs::create_dir_all(&dir).with_context(|| format!("create {}", dir.display()))?;
        write_json(&dir.join(ORG_LIMITS_FILE), &limits)?;
        self.with_org(org_id, |state| {
            state
                .memory
                .set_limit(limits.memory_bytes.map(|b| b as usize).unwrap_or(UNLIMITED));
            state.limits = limits;
        })
    }

    pub fn org_limits(&self, org_id: &str) -> Result<UsageLimits> {
        self.with_org(org_id, |s| s.limits.clone())
    }

    pub fn set_app_limits(&self, app_id: &str, limits: UsageLimits) -> Result<()> {
        if let Some(dir) = self.app_dir_for_id(app_id) {
            fs::create_dir_all(&dir).with_context(|| format!("create {}", dir.display()))?;
            write_json(&dir.join(APP_LIMITS_FILE), &limits)?;
        }
        self.app_limits
            .lock()
            .expect("app_limits poisoned")
            .insert(app_id.to_string(), limits);
        Ok(())
    }

    pub fn app_limits(&self, app_id: &str) -> UsageLimits {
        self.app_limits
            .lock()
            .expect("app_limits poisoned")
            .get(app_id)
            .cloned()
            .unwrap_or_default()
    }

    /// App limits tightened by the org's.
    pub fn effective_app_limits(&self, app_id: &str) -> UsageLimits {
        let app = self.app_limits(app_id);
        match self.org_id_for(app_id) {
            Some(org) => {
                let org = self.org_limits(&org).unwrap_or_default();
                app.tighten(&org)
            }
            None => app,
        }
    }

    pub fn on_limit(&self, app_id: &str) -> OnLimit {
        let app = self.app_limits(app_id);
        if let Some(v) = app.on_limit {
            return v;
        }
        self.org_id_for(app_id)
            .and_then(|org| self.org_limits(&org).ok())
            .and_then(|l| l.on_limit)
            .unwrap_or_default()
    }

    pub fn bind_app(&self, app_id: &str, org_id: &str) -> Result<()> {
        self.ensure_loaded(org_id)?;
        let dest = self.app_dir(org_id, app_id);
        if let Some(prev) = self.org_id_for(app_id) {
            let prev_dir = self.app_dir(&prev, app_id);
            if prev_dir != dest && prev_dir.exists() && !dest.exists() {
                if let Some(parent) = dest.parent() {
                    fs::create_dir_all(parent)?;
                }
                fs::rename(&prev_dir, &dest)
                    .with_context(|| format!("move {} → {}", prev_dir.display(), dest.display()))?;
            }
        }
        fs::create_dir_all(&dest).with_context(|| format!("create {}", dest.display()))?;
        fs::write(dest.join("org_id"), org_id)?;
        self.app_org
            .lock()
            .expect("app_org poisoned")
            .insert(app_id.to_string(), org_id.to_string());
        Ok(())
    }

    pub fn unbind_app(&self, app_id: &str) {
        self.app_org
            .lock()
            .expect("app_org poisoned")
            .remove(app_id);
        self.app_limits
            .lock()
            .expect("app_limits poisoned")
            .remove(app_id);
    }

    pub fn org_id_for(&self, app_id: &str) -> Option<String> {
        self.app_org
            .lock()
            .expect("app_org poisoned")
            .get(app_id)
            .cloned()
    }

    /// Budget for one warm slot: host → org pool → app cap.
    pub fn budget_for_app(&self, app_id: &str) -> Result<AppMemoryBudget> {
        let org_id = self
            .org_id_for(app_id)
            .ok_or_else(|| anyhow::anyhow!("app {app_id} is not bound to an org"))?;
        let app_cap = self
            .app_limits(app_id)
            .memory_bytes
            .map(|b| b as usize)
            .unwrap_or(UNLIMITED);
        self.with_org(&org_id, |s| s.memory.child(app_cap))
    }

    pub fn org_memory_used(&self, org_id: &str) -> u64 {
        self.with_org(org_id, |s| s.memory.used() as u64)
            .unwrap_or(0)
    }

    /// Check period and rate limits before serving a request.
    pub fn admit_request(&self, app_id: &str) -> std::result::Result<(), Denied> {
        let Some(org_id) = self.org_id_for(app_id) else {
            return Ok(());
        };
        let app_limits = self.app_limits(app_id);
        let on_limit = self.on_limit(app_id);
        let now = now_unix();
        let checked = self.with_org(&org_id, |state| {
            let retry = (state.period_ends_at_unix - now).max(1) as u64;
            let deny = |hit, scope| Denied {
                hit,
                on_limit,
                retry_after_secs: retry,
                scope,
            };
            let app = state.apps.get(app_id).cloned().unwrap_or_default();
            let org_cpu: u64 = state.apps.values().map(|u| u.cpu_cycles).sum();
            let org_gbh: u64 = state.apps.values().map(|u| u.gb_hours_milli).sum();
            let org_egress: u64 = state.apps.values().map(|u| u.egress_bytes).sum();
            if over(app.cpu_cycles, app_limits.cpu_per_period) {
                return Err(deny(LimitHit::CpuPeriod, "app"));
            }
            if over(org_cpu, state.limits.cpu_per_period) {
                return Err(deny(LimitHit::CpuPeriod, "org"));
            }
            if over(app.gb_hours_milli, app_limits.gb_hours_milli_per_period) {
                return Err(deny(LimitHit::GbHoursPeriod, "app"));
            }
            if over(org_gbh, state.limits.gb_hours_milli_per_period) {
                return Err(deny(LimitHit::GbHoursPeriod, "org"));
            }
            if over(app.egress_bytes, app_limits.egress_bytes_per_period) {
                return Err(deny(LimitHit::EgressBytesPeriod, "app"));
            }
            if over(org_egress, state.limits.egress_bytes_per_period) {
                return Err(deny(LimitHit::EgressBytesPeriod, "org"));
            }
            Ok(state.limits.requests_per_minute)
        });
        let org_rpm = match checked {
            Ok(Ok(rpm)) => rpm,
            Ok(Err(denied)) => return Err(denied),
            Err(_) => return Ok(()),
        };
        let rate = |key: String, limit: Option<u32>, scope: &'static str| {
            self.window_hit(key, limit).map_err(|retry| Denied {
                hit: LimitHit::Rate,
                on_limit: OnLimit::Throttle,
                retry_after_secs: retry,
                scope,
            })
        };
        rate(
            format!("app:{app_id}"),
            app_limits.requests_per_minute,
            "app",
        )?;
        rate(format!("org:{org_id}"), org_rpm, "org")?;
        Ok(())
    }

    /// Egress rate for the org and app beyond the per-app policy window.
    pub fn admit_egress(&self, app_id: &str) -> std::result::Result<(), Denied> {
        let Some(org_id) = self.org_id_for(app_id) else {
            return Ok(());
        };
        let app = self.app_limits(app_id).egress_per_minute;
        let org = self
            .org_limits(&org_id)
            .ok()
            .and_then(|l| l.egress_per_minute);
        let deny = |retry, scope| Denied {
            hit: LimitHit::Rate,
            on_limit: OnLimit::Throttle,
            retry_after_secs: retry,
            scope,
        };
        self.window_hit(format!("egress-app:{app_id}"), app)
            .map_err(|r| deny(r, "app"))?;
        self.window_hit(format!("egress-org:{org_id}"), org)
            .map_err(|r| deny(r, "org"))?;
        Ok(())
    }

    /// Count one hit in a one-minute window. `Err(retry_after_secs)` when full.
    fn window_hit(&self, key: String, limit: Option<u32>) -> std::result::Result<(), u64> {
        let Some(limit) = limit else {
            return Ok(());
        };
        let now = now_ms();
        let mut map = self.windows.lock().expect("windows poisoned");
        let w = map.entry(key).or_default();
        if now.saturating_sub(w.start_ms) >= 60_000 {
            w.start_ms = now;
            w.count = 0;
        }
        if w.count >= limit {
            let retry = 60_000u64.saturating_sub(now.saturating_sub(w.start_ms)) / 1000;
            return Err(retry.max(1));
        }
        w.count += 1;
        Ok(())
    }

    pub fn record_request(&self, app_id: &str, cycles: u64) {
        self.record(app_id, |u| {
            u.requests = u.requests.saturating_add(1);
            u.cpu_cycles = u.cpu_cycles.saturating_add(cycles);
        });
    }

    pub fn add_cpu(&self, app_id: &str, cycles: u64) {
        if cycles > 0 {
            self.record(app_id, |u| {
                u.cpu_cycles = u.cpu_cycles.saturating_add(cycles)
            });
        }
    }

    pub fn record_egress(&self, app_id: &str, bytes: u64) {
        self.record(app_id, |u| {
            u.egress_requests = u.egress_requests.saturating_add(1);
            u.egress_bytes = u.egress_bytes.saturating_add(bytes);
        });
    }

    pub fn record_disk(&self, app_id: &str, bytes: u64) {
        self.record(app_id, |u| u.disk_bytes = bytes);
    }

    pub fn record_build(&self, app_id: &str, ms: u64) {
        if ms > 0 {
            self.record(app_id, |u| u.build_ms = u.build_ms.saturating_add(ms));
        }
    }

    fn record(&self, app_id: &str, f: impl FnOnce(&mut AppUsage)) {
        let Some(org_id) = self.org_id_for(app_id) else {
            return;
        };
        let _ = self.with_org(&org_id, |state| {
            f(state.apps.entry(app_id.to_string()).or_default());
            state.dirty = true;
        });
    }

    pub fn disk_over_limit(&self, app_id: &str) -> bool {
        let Some(org_id) = self.org_id_for(app_id) else {
            return false;
        };
        let app_limit = self.app_limits(app_id).disk_bytes;
        self.with_org(&org_id, |state| {
            let app = state.apps.get(app_id).map(|u| u.disk_bytes).unwrap_or(0);
            let org: u64 = state.apps.values().map(|u| u.disk_bytes).sum();
            over(app, app_limit) || over(org, state.limits.disk_bytes)
        })
        .unwrap_or(false)
    }

    /// Charge GB-hours for warm memory since the last sample, per app.
    pub fn accrue_warm_memory(
        &self,
        org_id: &str,
        running: &HashMap<String, u64>,
        now_ms: u64,
    ) -> Result<()> {
        self.with_org(org_id, |state| {
            if state.last_sample_ms > 0 && now_ms > state.last_sample_ms {
                let dt = now_ms - state.last_sample_ms;
                for (app_id, bytes) in &state.last_running {
                    let add = milligb_hours_from(*bytes, dt);
                    if add > 0 {
                        let u = state.apps.entry(app_id.clone()).or_default();
                        u.gb_hours_milli = u.gb_hours_milli.saturating_add(add);
                        state.dirty = true;
                    }
                }
            }
            for (app_id, bytes) in running {
                let u = state.apps.entry(app_id.clone()).or_default();
                if *bytes > u.memory_peak_bytes {
                    u.memory_peak_bytes = *bytes;
                    state.dirty = true;
                }
            }
            state.last_sample_ms = now_ms;
            state.last_running = running.clone();
        })
    }

    pub fn usage(&self, org_id: &str) -> Result<OrgUsageCounters> {
        self.with_org(org_id, |state| OrgUsageCounters {
            period_ends_at_unix: state.period_ends_at_unix,
            memory_bytes: state.memory.used() as u64,
            limits: state.limits.clone(),
            apps: state.apps.clone(),
        })
    }

    pub fn app_usage(&self, app_id: &str) -> AppUsage {
        let Some(org_id) = self.org_id_for(app_id) else {
            return AppUsage::default();
        };
        self.with_org(&org_id, |s| s.apps.get(app_id).cloned().unwrap_or_default())
            .unwrap_or_default()
    }

    pub fn org_ids(&self) -> Vec<String> {
        self.inner
            .lock()
            .expect("orgs poisoned")
            .keys()
            .cloned()
            .collect()
    }

    /// Persist counters that changed since the last flush.
    pub fn flush(&self) {
        let dirty: Vec<(String, PersistedUsage)> = {
            let mut inner = self.inner.lock().expect("orgs poisoned");
            inner
                .iter_mut()
                .filter(|(_, s)| s.dirty)
                .map(|(id, s)| {
                    s.dirty = false;
                    (
                        id.clone(),
                        PersistedUsage {
                            period_ends_at_unix: s.period_ends_at_unix,
                            apps: s.apps.clone(),
                        },
                    )
                })
                .collect()
        };
        for (org_id, usage) in dirty {
            let dir = self.org_dir(&org_id);
            if let Err(e) = fs::create_dir_all(&dir)
                .map_err(anyhow::Error::from)
                .and_then(|_| write_json(&dir.join(ORG_USAGE_FILE), &usage))
            {
                tracing::info!("usage flush {org_id}: {e:#}");
            }
        }
    }
}

#[derive(Clone, Debug)]
pub struct OrgUsageCounters {
    pub period_ends_at_unix: i64,
    pub memory_bytes: u64,
    pub limits: UsageLimits,
    pub apps: HashMap<String, AppUsage>,
}

fn over(used: u64, limit: Option<u64>) -> bool {
    limit.is_some_and(|l| used >= l)
}

fn roll_period(state: &mut OrgState) {
    let now = now_unix();
    if now >= state.period_ends_at_unix {
        state.apps.clear();
        state.last_sample_ms = 0;
        state.period_ends_at_unix = next_period_end(now);
        state.dirty = true;
    }
}

/// First second of the next calendar month (UTC).
pub fn next_period_end(now_unix: i64) -> i64 {
    let days = now_unix.div_euclid(86_400);
    let (y, m, _) = civil_from_days(days);
    let (ny, nm) = if m == 12 { (y + 1, 1) } else { (y, m + 1) };
    days_from_civil(ny, nm, 1) * 86_400
}

fn days_from_civil(y: i64, m: u32, d: u32) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = (m as i64 + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d as i64 - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}

/// Milli-GB-hours from holding `bytes` for `elapsed_ms`. 512 MiB for 1 hour = 500.
pub fn milligb_hours_from(bytes: u64, elapsed_ms: u64) -> u64 {
    if bytes == 0 || elapsed_ms == 0 {
        return 0;
    }
    let gb_hour = 1024u128.pow(3) * 3600;
    ((bytes as u128) * (elapsed_ms as u128) * 1000 / gb_hour / 1000) as u64
}

/// Idle same-org slot with the oldest `last_used_ms`. In-use slots are skipped.
pub(crate) fn pick_lru_idle_app_id<'a>(
    apps: impl IntoIterator<Item = (&'a str, u64, u64, bool)>,
) -> Option<String> {
    let mut best: Option<(u64, String)> = None;
    for (app_id, last_used_ms, in_use, same_org) in apps {
        if in_use != 0 || !same_org {
            continue;
        }
        if best
            .as_ref()
            .map(|(t, _)| last_used_ms < *t)
            .unwrap_or(true)
        {
            best = Some((last_used_ms, app_id.to_string()));
        }
    }
    best.map(|(_, id)| id)
}

fn read_json<T: serde::de::DeserializeOwned>(path: &Path) -> Result<Option<T>> {
    if !path.is_file() {
        return Ok(None);
    }
    let text = fs::read_to_string(path).with_context(|| format!("read {}", path.display()))?;
    Ok(Some(
        serde_json::from_str(&text).with_context(|| format!("parse {}", path.display()))?,
    ))
}

fn write_json<T: Serialize>(path: &Path, value: &T) -> Result<()> {
    let tmp = path.with_extension("json.tmp");
    fs::write(&tmp, serde_json::to_vec_pretty(value)?)
        .with_context(|| format!("write {}", tmp.display()))?;
    fs::rename(&tmp, path).with_context(|| format!("rename {}", path.display()))
}

fn now_unix() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

fn is_reserved_name(name: &str) -> bool {
    name.starts_with('.') || name.starts_with('_')
}

fn safe_id(id: &str) -> String {
    id.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use wasmtime::ResourceLimiter;

    fn tmp_root() -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "lacho-orgs-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn unlimited_by_default() {
        let root = tmp_root();
        let table = OrgTable::new(root.clone(), None);
        table.bind_app("app-a", "org-1").unwrap();
        for _ in 0..1000 {
            table.record_request("app-a", 1_000_000_000);
            assert!(table.admit_request("app-a").is_ok());
        }
        let mut b = table.budget_for_app("app-a").unwrap();
        assert!(b.memory_growing(0, 1 << 30, None).unwrap());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn bind_app_stores_under_org() {
        let root = tmp_root();
        let table = OrgTable::new(root.clone(), None);
        table.bind_app("app-a", "org-1").unwrap();
        assert!(root.join("org-1").join("app-a").join("org_id").is_file());
        assert_eq!(
            table.app_dir_for_id("app-a").as_deref(),
            Some(root.join("org-1").join("app-a").as_path())
        );
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn two_apps_share_the_org_memory_pool() {
        let root = tmp_root();
        let table = OrgTable::new(root.clone(), None);
        table
            .set_org_limits(
                "org-1",
                UsageLimits {
                    memory_bytes: Some(10),
                    ..Default::default()
                },
            )
            .unwrap();
        table.bind_app("app-a", "org-1").unwrap();
        table.bind_app("app-b", "org-1").unwrap();
        let mut a = table.budget_for_app("app-a").unwrap();
        let mut b = table.budget_for_app("app-b").unwrap();
        assert!(a.memory_growing(0, 8, None).unwrap());
        assert!(!b.memory_growing(0, 3, None).unwrap());
        assert!(b.memory_growing(0, 2, None).unwrap());
        assert_eq!(table.org_memory_used("org-1"), 10);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn app_memory_cap_stops_one_app_inside_a_big_org() {
        let root = tmp_root();
        let table = OrgTable::new(root.clone(), None);
        table.bind_app("noisy", "org-1").unwrap();
        table
            .set_app_limits(
                "noisy",
                UsageLimits {
                    memory_bytes: Some(4),
                    ..Default::default()
                },
            )
            .unwrap();
        let mut noisy = table.budget_for_app("noisy").unwrap();
        assert!(!noisy.memory_growing(0, 5, None).unwrap());
        assert!(noisy.memory_growing(0, 4, None).unwrap());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn host_memory_caps_all_orgs() {
        let root = tmp_root();
        let table = OrgTable::new(root.clone(), Some(10));
        table.bind_app("a", "org-1").unwrap();
        table.bind_app("b", "org-2").unwrap();
        let mut a = table.budget_for_app("a").unwrap();
        let mut b = table.budget_for_app("b").unwrap();
        assert!(a.memory_growing(0, 7, None).unwrap());
        assert!(!b.memory_growing(0, 4, None).unwrap());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn cpu_period_limit_on_org_and_app() {
        let root = tmp_root();
        let table = OrgTable::new(root.clone(), None);
        table.bind_app("app-a", "org-1").unwrap();
        table.bind_app("app-b", "org-1").unwrap();
        table
            .set_app_limits(
                "app-a",
                UsageLimits {
                    cpu_per_period: Some(50),
                    on_limit: Some(OnLimit::Pause),
                    ..Default::default()
                },
            )
            .unwrap();
        table.add_cpu("app-a", 50);
        let denied = table.admit_request("app-a").unwrap_err();
        assert_eq!(denied.hit, LimitHit::CpuPeriod);
        assert_eq!(denied.scope, "app");
        assert_eq!(denied.on_limit, OnLimit::Pause);
        assert!(table.admit_request("app-b").is_ok());

        table
            .set_org_limits(
                "org-1",
                UsageLimits {
                    cpu_per_period: Some(60),
                    ..Default::default()
                },
            )
            .unwrap();
        table.add_cpu("app-b", 10);
        let denied = table.admit_request("app-b").unwrap_err();
        assert_eq!(denied.scope, "org");
        assert_eq!(denied.on_limit, OnLimit::Throttle);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn rate_limit_window() {
        let root = tmp_root();
        let table = OrgTable::new(root.clone(), None);
        table.bind_app("app-a", "org-1").unwrap();
        table
            .set_app_limits(
                "app-a",
                UsageLimits {
                    requests_per_minute: Some(3),
                    ..Default::default()
                },
            )
            .unwrap();
        for _ in 0..3 {
            assert!(table.admit_request("app-a").is_ok());
        }
        let denied = table.admit_request("app-a").unwrap_err();
        assert_eq!(denied.hit, LimitHit::Rate);
        assert!(denied.retry_after_secs >= 1 && denied.retry_after_secs <= 60);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn usage_and_limits_reload_from_disk() {
        let root = tmp_root();
        {
            let table = OrgTable::new(root.clone(), None);
            table.bind_app("app-a", "org-1").unwrap();
            table
                .set_app_limits(
                    "app-a",
                    UsageLimits {
                        requests_per_minute: Some(9),
                        ..Default::default()
                    },
                )
                .unwrap();
            table.record_request("app-a", 11);
            table.flush();
        }
        let table = OrgTable::new(root.clone(), None);
        assert_eq!(table.org_id_for("app-a").as_deref(), Some("org-1"));
        assert_eq!(table.app_limits("app-a").requests_per_minute, Some(9));
        let u = table.app_usage("app-a");
        assert_eq!(u.cpu_cycles, 11);
        assert_eq!(u.requests, 1);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn accrue_charges_previous_warm_bytes_per_app() {
        let root = tmp_root();
        let table = OrgTable::new(root.clone(), None);
        table.bind_app("app-a", "org-1").unwrap();
        let t0 = 1_000_000u64;
        let mut running = HashMap::new();
        running.insert("app-a".to_string(), 512 * 1024 * 1024);
        table.accrue_warm_memory("org-1", &running, t0).unwrap();
        table
            .accrue_warm_memory("org-1", &HashMap::new(), t0 + 3_600_000)
            .unwrap();
        assert_eq!(table.app_usage("app-a").gb_hours_milli, 500);
        assert_eq!(
            table.app_usage("app-a").memory_peak_bytes,
            512 * 1024 * 1024
        );
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn next_period_is_first_of_next_month_utc() {
        // 2026-10-14T08:00:00Z
        let now = 1_791_964_800;
        let end = next_period_end(now);
        // 2026-11-01T00:00:00Z
        assert_eq!(end, 1_793_491_200);
        // Dec → Jan rollover: 2026-12-31T23:59:59Z → 2027-01-01
        assert_eq!(next_period_end(1_798_761_599), 1_798_761_600);
    }

    #[test]
    fn milligb_hours_512mib_one_hour_is_500() {
        assert_eq!(milligb_hours_from(512 * 1024 * 1024, 3_600_000), 500);
    }

    #[test]
    fn lru_picker_skips_in_use_and_other_orgs() {
        let picked = pick_lru_idle_app_id([
            ("busy", 1, 1, true),
            ("other-org", 1, 0, false),
            ("older", 10, 0, true),
            ("newer", 50, 0, true),
        ]);
        assert_eq!(picked.as_deref(), Some("older"));
    }
}
