//! Postgres backends of one app: a backend per connection.
//!
//! Postgres serves every connection with a process of its own, and the
//! processes share one memory segment (buffer pool, lock tables). Here a
//! backend is an instance of the app's module on the app's memory. The first
//! one, the leader, starts the cluster and creates that segment; the host
//! uses it for its own work (`CHECKPOINT`, the console, the gateway). Every
//! guest connection gets an attached backend: a fresh process image that
//! attaches to the segment and takes a `PGPROC` of its own.
//!
//! Backends take turns, like the threads of SQLite ([`super::turns`]). The
//! module is linked at one address, so every backend has its static data and
//! C stack in the same range of the memory. Only the backend whose turn it
//! is has its range in place; the others' are parked in pages of the same
//! memory, and the thread that takes a turn swaps its own in
//! ([`PgShared::make_current`]). What a backend allocates later is pages it
//! grew, which no other backend is ever handed.
//!
//! A backend that has to wait (a row lock another connection holds) gives up
//! its turn inside the call and sleeps here until the other backend wakes it
//! ([`PgShared::wait`]): the futex Postgres' semaphores and latches use.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use lacho_addon_protocol::{decode_call, encode_reply, Reply, Value};
use wasmtime::{Engine, Module, SharedMemory};

use super::instance::{AddonInstance, SharedAddon};
use super::turns::Turns;
use super::AppMemory;
use crate::memory_budget::AppMemoryBudget;
use crate::shared_wasi::SharedWasi;
use crate::snapshot;

/// Attached backends an app can have; a connection past this is refused.
pub(crate) const MAX_BACKENDS: usize = 8;

/// How long a backend runs before a waiting one gets the turn.
pub(crate) const QUANTUM: Duration = Duration::from_millis(2);

/// A connection idle this long, outside a transaction, may lose its backend
/// to a new connection when every slot is taken.
const RECLAIM_AFTER: Duration = Duration::from_secs(30);

const PAGE: usize = 65536;

/// One sleeping backend.
#[derive(Default)]
pub(crate) struct Waiter {
    woken: Mutex<bool>,
    cv: Condvar,
}

/// Where the backends' static ranges are.
struct Swap {
    /// The range every backend's static data and C stack occupy.
    start: usize,
    end: usize,
    /// The slot whose range is in place.
    current: usize,
    /// Where each slot's range is kept while another backend runs; 0: none.
    parks: Vec<usize>,
}

/// What the backends of one app share on the host side.
pub(crate) struct PgShared {
    pub(crate) turns: Arc<Turns>,
    memory: SharedMemory,
    swap: Mutex<Swap>,
    /// Backends asleep in [`Self::wait`], by the address they wait on.
    sleeping: Mutex<HashMap<u32, Vec<Arc<Waiter>>>>,
    /// The app is going away: sleeping backends wake up and fail.
    closing: AtomicBool,
    /// Tests: every sync and file delete of the backend in this slot takes
    /// this much longer.
    #[cfg(test)]
    file_delay: Mutex<(usize, Duration)>,
}

/// A backend's place among its app's backends.
#[derive(Clone)]
pub(crate) struct PgCtx {
    pub(crate) shared: Arc<PgShared>,
    pub(crate) slot: usize,
}

impl PgShared {
    fn new(memory: SharedMemory, start: usize, end: usize, current: usize, parks: Vec<usize>) -> Arc<Self> {
        Arc::new(Self {
            turns: Turns::new(),
            memory,
            swap: Mutex::new(Swap { start, end, current, parks }),
            sleeping: Mutex::new(HashMap::new()),
            closing: AtomicBool::new(false),
            #[cfg(test)]
            file_delay: Mutex::new((0, Duration::ZERO)),
        })
    }

    fn base(&self) -> *mut u8 {
        self.memory.data().as_ptr() as *mut u8
    }

    fn in_memory(&self, at: usize, len: usize) -> bool {
        at.checked_add(len).is_some_and(|end| end <= self.memory.data_size())
    }

    /// The backend in `slot` is about to run: put its static range in place.
    /// Called by the thread that holds the turn.
    pub(crate) fn make_current(&self, slot: usize) {
        let mut swap = self.swap.lock().unwrap_or_else(|e| e.into_inner());
        if swap.current == slot {
            return;
        }
        let len = swap.end - swap.start;
        let (out, back) = (swap.parks[swap.current], swap.parks[slot]);
        assert!(out != 0 && back != 0, "a backend without a parking area took a turn");
        assert!(self.in_memory(out, len) && self.in_memory(back, len) && self.in_memory(swap.start, len));
        // SAFETY: the three ranges are inside the memory and do not overlap
        // (parking areas are pages the host grew). Only the thread holding
        // the turn runs backend code, and it is this thread.
        unsafe {
            let base = self.base();
            std::ptr::copy_nonoverlapping(base.add(swap.start), base.add(out), len);
            std::ptr::copy_nonoverlapping(base.add(back), base.add(swap.start), len);
        }
        swap.current = slot;
    }

    /// Give `slot` a fresh static range, copied from `from`: in place when
    /// the slot is the current one (a backend that exited leaves its range
    /// there, and `make_current` would keep it), else in its parking area.
    fn renew(&self, slot: usize, from: usize) {
        let swap = self.swap.lock().unwrap_or_else(|e| e.into_inner());
        let len = swap.end - swap.start;
        let to = if swap.current == slot { swap.start } else { swap.parks[slot] };
        assert!(to != 0 && self.in_memory(from, len) && self.in_memory(to, len));
        // SAFETY: both ranges are inside the memory and apart. Under the
        // swap lock nobody puts another range in place; the slot has no
        // backend running, so nothing executes on the range being replaced.
        unsafe {
            let base = self.base();
            std::ptr::copy_nonoverlapping(base.add(from), base.add(to), len);
        }
    }

    /// Pages of the app's memory for the host. Nothing else is handed them.
    fn grow(&self, bytes: usize) -> Result<usize> {
        let pages = bytes.div_ceil(PAGE) as u64;
        let old = self.memory.grow(pages).map_err(|e| anyhow::anyhow!("grow the app's memory: {e}"))?;
        Ok(old as usize * PAGE)
    }

    fn write(&self, at: usize, bytes: &[u8]) {
        assert!(self.in_memory(at, bytes.len()));
        // SAFETY: the range is inside the memory and belongs to the host.
        unsafe { std::ptr::copy_nonoverlapping(bytes.as_ptr(), self.base().add(at), bytes.len()) }
    }

    fn load(&self, addr: u32) -> Option<i32> {
        let at = addr as usize;
        if !self.in_memory(at, 4) {
            return None;
        }
        let mut bytes = [0u8; 4];
        // SAFETY: the four bytes are inside the memory.
        unsafe { std::ptr::copy_nonoverlapping(self.base().add(at), bytes.as_mut_ptr(), 4) };
        Some(i32::from_le_bytes(bytes))
    }

    /// The first half of a wait, on the running thread: `None` when the word
    /// at `addr` is no longer `expected` (the wake already happened).
    pub(crate) fn wait_begin(&self, addr: u32, expected: i32) -> Result<Option<Arc<Waiter>>> {
        let mut sleeping = self.sleeping.lock().unwrap_or_else(|e| e.into_inner());
        match self.load(addr) {
            None => bail!("a backend waits on an address outside the memory"),
            Some(now) if now != expected => Ok(None),
            Some(_) => {
                let waiter = Arc::new(Waiter::default());
                sleeping.entry(addr).or_default().push(Arc::clone(&waiter));
                Ok(Some(waiter))
            }
        }
    }

    /// The second half, off the turn: sleep until woken or `timeout` passes.
    /// `true` when woken.
    pub(crate) fn wait_sleep(&self, addr: u32, waiter: &Arc<Waiter>, timeout: Option<Duration>) -> bool {
        let woken = {
            let guard = waiter.woken.lock().unwrap_or_else(|e| e.into_inner());
            match timeout {
                Some(t) => *waiter.cv.wait_timeout_while(guard, t, |w| !*w).unwrap_or_else(|e| e.into_inner()).0,
                None => *waiter.cv.wait_while(guard, |w| !*w).unwrap_or_else(|e| e.into_inner()),
            }
        };
        if !woken {
            let mut sleeping = self.sleeping.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(list) = sleeping.get_mut(&addr) {
                list.retain(|w| !Arc::ptr_eq(w, waiter));
                if list.is_empty() {
                    sleeping.remove(&addr);
                }
            }
            // A wake may have taken this waiter between the timeout and the
            // lock: it counts.
            return *waiter.woken.lock().unwrap_or_else(|e| e.into_inner());
        }
        true
    }

    /// Wake up to `count` backends asleep on `addr`.
    pub(crate) fn wake(&self, addr: u32, count: i32) -> i32 {
        let mut sleeping = self.sleeping.lock().unwrap_or_else(|e| e.into_inner());
        let Some(list) = sleeping.get_mut(&addr) else {
            return 0;
        };
        let n = (count.max(0) as usize).min(list.len());
        for waiter in list.drain(..n) {
            *waiter.woken.lock().unwrap_or_else(|e| e.into_inner()) = true;
            waiter.cv.notify_one();
        }
        if list.is_empty() {
            sleeping.remove(&addr);
        }
        n as i32
    }

    #[cfg(test)]
    pub(crate) fn test_file_delay(&self, slot: usize) -> Duration {
        let (slow, delay) = *self.file_delay.lock().unwrap();
        if slow == slot { delay } else { Duration::ZERO }
    }

    #[cfg(test)]
    pub(crate) fn set_test_file_delay(&self, slot: usize, delay: Duration) {
        *self.file_delay.lock().unwrap() = (slot, delay);
    }

    pub(crate) fn closing(&self) -> bool {
        self.closing.load(Ordering::Acquire)
    }

    /// The app is going away: wake every sleeping backend; its call fails.
    fn close(&self) {
        self.closing.store(true, Ordering::Release);
        let mut sleeping = self.sleeping.lock().unwrap_or_else(|e| e.into_inner());
        for (_, list) in sleeping.drain() {
            for waiter in list {
                *waiter.woken.lock().unwrap_or_else(|e| e.into_inner()) = true;
                waiter.cv.notify_one();
            }
        }
    }
}

/// A slot's connection and what is known about its session.
#[derive(Clone, Copy)]
struct Slot {
    /// The guest connection this backend serves.
    conn: Option<u32>,
    /// A backend runs in this slot (its `PGPROC` is taken).
    attached: bool,
    /// Its last reply left a transaction open.
    in_transaction: bool,
    last_used: Instant,
    /// The guest hung up while the backend was inside a call.
    hung_up: bool,
}

impl Slot {
    fn empty() -> Self {
        Self { conn: None, attached: false, in_transaction: false, last_used: Instant::now(), hung_up: false }
    }
}

struct Conns {
    /// Slot of each guest connection (slots count from 1; 0 is the leader).
    by_conn: HashMap<u32, usize>,
    slots: Vec<Slot>,
    /// Connections whose backend was given to another: their next message
    /// is answered with an error, once.
    evicted: Vec<u32>,
}

/// What it takes to start one more backend.
struct Spawn {
    engine: Engine,
    module: Module,
    data_dir: PathBuf,
    runtime_id: String,
    memory_budget: AppMemoryBudget,
    app_memory: AppMemory,
    wasi: Arc<SharedWasi>,
}

/// Image labels of the pool, on the leader's image.
mod label {
    pub(super) const START: &str = "pg.range.start";
    pub(super) const END: &str = "pg.range.end";
    pub(super) const CURRENT: &str = "pg.current";
    pub(super) const PRISTINE: &str = "pg.pristine";
    pub(super) const PARAMS: &str = "pg.params";
    pub(super) fn park(slot: usize) -> String {
        format!("pg.park.{slot}")
    }
    pub(super) fn attached(slot: usize) -> String {
        format!("pg.attached.{slot}")
    }
    /// The connection of a slot, plus one (0: none).
    pub(super) fn conn(slot: usize) -> String {
        format!("pg.conn.{slot}")
    }
    pub(super) fn in_transaction(slot: usize) -> String {
        format!("pg.intx.{slot}")
    }
}

/// Image name of an attached backend (its wasm globals).
fn backend_image(slot: usize) -> String {
    format!("postgres.b{slot}")
}

/// The Postgres backends of one app.
pub(crate) struct PgPool {
    app_id: String,
    leader: SharedAddon,
    shared: Arc<PgShared>,
    /// Attached backends by slot - 1, started on first use.
    backends: Vec<Mutex<Option<AddonInstance>>>,
    conns: Mutex<Conns>,
    spawn: Spawn,
    /// The process image a backend starts from (the range, never run).
    pristine_at: usize,
    /// `PglBackendParams`, filled by the leader.
    params_at: usize,
    durable_dir: PathBuf,
    /// The leader's last statement left a transaction open.
    leader_in_transaction: AtomicBool,
    /// Statements run beside the leader so far.
    borrowed: std::sync::atomic::AtomicU32,
    /// An image of the backends was taken: their files must stay as the
    /// image has them (no exit, no session reset after it).
    imaged: AtomicBool,
}

/// Leave the session of a connection that is over: no open transaction, no
/// prepared statements, settings, temp tables or advisory locks. `false`
/// when the backend could not be brought back to that.
fn reset_session(inst: &mut AddonInstance) -> (bool, u64) {
    let mut ran = 0;
    // ROLLBACK outside a transaction is a warning, not an error.
    for sql in ["ROLLBACK", "DISCARD ALL"] {
        let (reply, spent, after) = inst.pg_wire(&super::pgwire::encode_query(sql));
        ran += spent;
        let idle = reply.is_ok_and(|r| ready_status(&r) == Some(b'I'));
        if matches!(after, After::Gone) || !idle {
            return (false, ran);
        }
    }
    (true, ran)
}

/// A Postgres `ErrorResponse` that ends the connection.
fn fatal(sqlstate: &str, message: &str) -> Vec<u8> {
    let mut body = Vec::new();
    for (field, text) in [(b'S', "FATAL"), (b'V', "FATAL"), (b'C', sqlstate), (b'M', message)] {
        body.push(field);
        body.extend_from_slice(text.as_bytes());
        body.push(0);
    }
    body.push(0);
    let mut out = vec![b'E'];
    out.extend_from_slice(&(body.len() as u32 + 4).to_be_bytes());
    out.extend_from_slice(&body);
    out
}

/// The transaction status of the last `ReadyForQuery` in `reply`, if it
/// ends with one: `I` idle, `T` in a transaction, `E` in a failed one.
fn ready_status(reply: &[u8]) -> Option<u8> {
    let tail = reply.len().checked_sub(6)?;
    (reply[tail..tail + 5] == [b'Z', 0, 0, 0, 5]).then(|| reply[tail + 5])
}

impl PgPool {
    /// The pool of a cold app. `pristine` is the leader's static range as
    /// the module's data segments left it, taken before the leader ran.
    pub(crate) fn cold(
        leader: &mut AddonInstance,
        range: (usize, usize),
        pristine: &[u8],
        app_memory: &AppMemory,
    ) -> Result<(Arc<PgShared>, PoolSeed)> {
        let len = range.1 - range.0;
        if pristine.len() != len {
            bail!("postgres process image is {} bytes, its range {len}", pristine.len());
        }
        let shared = PgShared::new(app_memory.memory.clone(), range.0, range.1, 0, vec![0; MAX_BACKENDS + 1]);
        // The leader's parking area, the process image, and the parameters
        // an attaching backend is handed: pages of the app's memory, so the
        // app's memory image holds them.
        let park = shared.grow(len)?;
        let pristine_at = shared.grow(len)?;
        let params_at = shared.grow(PAGE)?;
        shared.write(pristine_at, pristine);
        shared.swap.lock().unwrap_or_else(|e| e.into_inner()).parks[0] = park;
        leader.join_backends(PgCtx { shared: Arc::clone(&shared), slot: 0 });
        leader.pg_backend_params(params_at).context("postgres backend parameters")?;
        Ok((shared, PoolSeed { pristine_at, params_at, slots: vec![Slot::empty(); MAX_BACKENDS] }))
    }

    /// The pool of an app woken from its image: everything is in the
    /// leader's image labels and the memory.
    pub(crate) fn restored(leader: &mut AddonInstance, app_memory: &AppMemory) -> Result<Option<(Arc<PgShared>, PoolSeed)>> {
        let get = |key: &str| leader.image_label(key);
        let (Some(start), Some(end), Some(current), Some(pristine_at), Some(params_at)) =
            (get(label::START), get(label::END), get(label::CURRENT), get(label::PRISTINE), get(label::PARAMS))
        else {
            // An image from before Postgres had several backends.
            return Ok(None);
        };
        let mut parks = vec![0usize; MAX_BACKENDS + 1];
        let mut slots = vec![Slot::empty(); MAX_BACKENDS];
        for slot in 0..=MAX_BACKENDS {
            parks[slot] = get(&label::park(slot)).unwrap_or(0) as usize;
            if slot == 0 {
                continue;
            }
            let s = &mut slots[slot - 1];
            s.attached = get(&label::attached(slot)) == Some(1);
            s.conn = get(&label::conn(slot)).filter(|c| *c > 0).map(|c| (c - 1) as u32);
            s.in_transaction = get(&label::in_transaction(slot)) == Some(1);
        }
        let shared = PgShared::new(app_memory.memory.clone(), start as usize, end as usize, current as usize, parks);
        leader.join_backends(PgCtx { shared: Arc::clone(&shared), slot: 0 });
        Ok(Some((shared, PoolSeed { pristine_at: pristine_at as usize, params_at: params_at as usize, slots })))
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new(
        app_id: &str,
        leader: SharedAddon,
        shared: Arc<PgShared>,
        seed: PoolSeed,
        engine: &Engine,
        module: &Module,
        data_dir: PathBuf,
        runtime_id: &str,
        memory_budget: &AppMemoryBudget,
        app_memory: &AppMemory,
        wasi: Arc<SharedWasi>,
        durable_dir: &Path,
    ) -> Self {
        let by_conn = seed
            .slots
            .iter()
            .enumerate()
            .filter_map(|(i, s)| s.conn.map(|c| (c, i + 1)))
            .collect();
        Self {
            app_id: app_id.to_string(),
            leader,
            shared,
            backends: (0..MAX_BACKENDS).map(|_| Mutex::new(None)).collect(),
            conns: Mutex::new(Conns { by_conn, slots: seed.slots, evicted: Vec::new() }),
            spawn: Spawn {
                engine: engine.clone(),
                module: module.clone(),
                data_dir,
                runtime_id: runtime_id.to_string(),
                memory_budget: memory_budget.fork(),
                app_memory: app_memory.clone(),
                wasi,
            },
            pristine_at: seed.pristine_at,
            params_at: seed.params_at,
            durable_dir: durable_dir.to_path_buf(),
            leader_in_transaction: AtomicBool::new(false),
            borrowed: std::sync::atomic::AtomicU32::new(0),
            imaged: AtomicBool::new(false),
        }
    }

    /// Tests: make every sync and file delete of the backend in `slot` slow.
    #[cfg(test)]
    pub(crate) fn slow_file_calls(&self, slot: usize, delay: Duration) {
        self.shared.set_test_file_delay(slot, delay);
    }

    fn conns(&self) -> MutexGuard<'_, Conns> {
        self.conns.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// One `OP_ADDON` packet for Postgres. A `wire` call that names its
    /// connection runs on that connection's backend; anything else on the
    /// leader. Returns the reply packet and the time Postgres ran for it.
    pub(crate) fn run(&self, packet: &[u8]) -> (Result<Vec<u8>, String>, u64) {
        let call = match decode_call(packet) {
            Ok(call) => call,
            Err(e) => return (Err(format!("decode postgres call: {e}")), 0),
        };
        let conn = match call.args.map_get("conn") {
            Some(Value::Integer(id)) => Some(*id as u32),
            _ => None,
        };
        match (call.method.as_str(), conn) {
            ("hangup", Some(conn)) => {
                self.hang_up(conn);
                (encode_reply(&Reply::Ok(Value::Null)).map_err(|e| e.to_string()), 0)
            }
            ("wire", Some(conn)) => {
                let Some(Value::Bytes(bytes) | Value::Text(bytes)) = call.args.map_get("bytes") else {
                    return (Err("wire requires bytes".into()), 0);
                };
                let (reply, ran) = self.wire(conn, bytes);
                let packet = match reply {
                    Ok(bytes) => encode_reply(&Reply::Ok(Value::Bytes(bytes))),
                    Err(e) => encode_reply(&Reply::Err(e)),
                };
                (packet.map_err(|e| e.to_string()), ran)
            }
            // A statement that names no connection (the SDK's calls) has no
            // session to keep: it runs on the leader, or, while the leader
            // is busy with another one, on a backend of its own, so a slow
            // statement does not make the next one wait.
            (method @ ("wire" | "sql"), None) => {
                let mut leader = match self.leader.try_lock() {
                    Ok(leader) => leader,
                    Err(_) => {
                        if !self.leader_in_transaction.load(Ordering::Acquire) {
                            if let Some(out) = self.beside_the_leader(method, &call.args) {
                                return out;
                            }
                        }
                        match self.leader.lock() {
                            Ok(leader) => leader,
                            Err(_) => return (Err("postgres is unavailable".into()), 0),
                        }
                    }
                };
                let (result, ran) = leader.call_packet(packet);
                // A transaction left open on the leader keeps later
                // statements there: they belong to it.
                if let Ok(Ok(Reply::Ok(Value::Bytes(bytes)))) = result.as_ref().map(|reply| lacho_addon_protocol::decode_reply(reply)) {
                    if let Some(status) = ready_status(&bytes) {
                        self.leader_in_transaction.store(status != b'I', Ordering::Release);
                    }
                }
                (result.map_err(|e| format!("{e:#}")), ran)
            }
            _ => {
                let Ok(mut leader) = self.leader.lock() else {
                    return (Err("postgres is unavailable".into()), 0);
                };
                let (result, ran) = leader.call_packet(packet);
                (result.map_err(|e| format!("{e:#}")), ran)
            }
        }
    }

    /// Run a statement that names no connection on an attached backend, for
    /// this one call. `None` when no backend is free.
    fn beside_the_leader(&self, method: &str, args: &Value) -> Option<(Result<Vec<u8>, String>, u64)> {
        let bytes = match (method, args.map_get("bytes"), args.map_get("sql")) {
            ("wire", Some(Value::Bytes(bytes) | Value::Text(bytes)), _) => bytes.clone(),
            ("sql", _, Some(Value::Text(sql))) => super::pgwire::encode_query(&String::from_utf8_lossy(sql)),
            _ => return None,
        };
        // A connection id no guest connection has: ids are counted up from 1.
        let conn = u32::MAX - self.borrowed.fetch_add(1, Ordering::Relaxed) % (1 << 20);
        let slot = self.slot_of(conn).ok()?;
        let (reply, ran) = self.wire(conn, &bytes);
        // The backend goes back at once. A transaction the statement left
        // open cannot be found again by its caller: it is rolled back.
        if self.conns().by_conn.get(&conn) == Some(&slot) {
            let mut backend = self.backends[slot - 1].lock().unwrap_or_else(|e| e.into_inner());
            if self.conns().slots[slot - 1].in_transaction {
                tracing::warn!("{}: a postgres statement outside a connection left a transaction open; rolled back", self.app_id);
                self.release(slot, &mut backend);
            } else {
                self.forget(slot);
            }
        }
        let packet = match reply {
            Ok(bytes) => encode_reply(&Reply::Ok(Value::Bytes(bytes))),
            Err(e) => encode_reply(&Reply::Err(e)),
        };
        Some((packet.map_err(|e| e.to_string()), ran))
    }

    /// The slot of `conn`, taking one for a connection seen for the first
    /// time. `Err` is the reply for a connection that gets none.
    fn slot_of(&self, conn: u32) -> Result<usize, Vec<u8>> {
        let mut conns = self.conns();
        if let Some(at) = conns.evicted.iter().position(|c| *c == conn) {
            conns.evicted.swap_remove(at);
            return Err(fatal("57P05", "terminating connection due to idle-session timeout"));
        }
        if let Some(slot) = conns.by_conn.get(&conn) {
            return Ok(*slot);
        }
        // A backend that is already running first, then an empty slot.
        let free = |attached: bool| move |(_, s): &(usize, &Slot)| s.conn.is_none() && s.attached == attached;
        let taken = conns
            .slots
            .iter()
            .enumerate()
            .find(free(true))
            .or_else(|| conns.slots.iter().enumerate().find(free(false)))
            .map(|(i, _)| i);
        let i = match taken {
            Some(i) => i,
            None => {
                // Every slot serves a connection. One that has been idle
                // outside a transaction for a while gives its backend up.
                let idle = conns
                    .slots
                    .iter()
                    .enumerate()
                    .filter(|(i, s)| {
                        !s.in_transaction
                            && !s.hung_up
                            && s.last_used.elapsed() >= RECLAIM_AFTER
                            && self.backends[*i].try_lock().is_ok()
                    })
                    .min_by_key(|(_, s)| s.last_used)
                    .map(|(i, _)| i);
                let Some(i) = idle else {
                    return Err(fatal("53300", "sorry, too many clients already"));
                };
                let old = conns.slots[i].conn.take().expect("a taken slot has a connection");
                conns.by_conn.remove(&old);
                conns.evicted.push(old);
                // The session is reset before the new connection uses it.
                conns.slots[i].hung_up = true;
                tracing::info!("{}: postgres connection {old} idle; its backend goes to connection {conn}", self.app_id);
                i
            }
        };
        conns.slots[i].conn = Some(conn);
        conns.slots[i].last_used = Instant::now();
        conns.by_conn.insert(conn, i + 1);
        Ok(i + 1)
    }

    /// Wire bytes from `conn` to its backend. The reply is wire bytes too,
    /// also when the connection gets no backend.
    fn wire(&self, conn: u32, bytes: &[u8]) -> (Result<Vec<u8>, String>, u64) {
        let slot = match self.slot_of(conn) {
            Ok(slot) => slot,
            Err(reply) => return (Ok(reply), 0),
        };
        let mut backend = self.backends[slot - 1].lock().unwrap_or_else(|e| e.into_inner());
        let mut ran = 0;
        // A session left by an earlier connection is reset first.
        if std::mem::take(&mut self.conns().slots[slot - 1].hung_up) {
            if let Some(inst) = backend.as_mut() {
                let (ok, spent) = reset_session(inst);
                ran += spent;
                if !ok {
                    self.retire(slot, &mut backend);
                }
            }
        }
        if backend.is_none() {
            match self.start(slot) {
                Ok(inst) => *backend = Some(inst),
                Err(e) => {
                    tracing::warn!("{}: postgres backend {slot} did not start: {e:#}", self.app_id);
                    self.forget(slot);
                    return (Ok(fatal("53300", "could not start a database backend")), ran);
                }
            }
        }
        let inst = backend.as_mut().expect("backend started");
        let (result, spent, after) = inst.pg_wire(bytes);
        ran += spent;
        match after {
            // It trapped and is still attached: nothing more can be trusted
            // to run in it. It leaves the cluster.
            After::Running if result.is_err() => {
                self.retire(slot, &mut backend);
                self.forget(slot);
            }
            After::Running => {
                let mut conns = self.conns();
                let s = &mut conns.slots[slot - 1];
                s.last_used = Instant::now();
                if let Ok(reply) = &result {
                    if let Some(status) = ready_status(reply) {
                        s.in_transaction = status != b'I';
                    }
                }
                if s.hung_up {
                    // The guest hung up while this call ran.
                    drop(conns);
                    self.release(slot, &mut backend);
                }
            }
            // The client said goodbye: the backend stays for the next one.
            After::Closed => self.release(slot, &mut backend),
            // FATAL, or it trapped: its PGPROC is released, the instance is
            // of no more use.
            After::Gone => {
                *backend = None;
                self.forget(slot);
                self.conns().slots[slot - 1].attached = false;
                // Its last words are the reply. Without any, the client is
                // still told the connection is over.
                let reply = match result {
                    Ok(reply) if !reply.is_empty() => reply,
                    _ => fatal("57P01", "terminating connection: the database backend exited"),
                };
                return (Ok(reply), ran);
            }
        }
        (result.map_err(|e| format!("{e:#}")), ran)
    }

    /// The connection of `slot` is over: reset the session and free the
    /// slot. The backend stays attached for the next connection.
    fn release(&self, slot: usize, backend: &mut MutexGuard<'_, Option<AddonInstance>>) {
        self.forget(slot);
        if let Some(inst) = backend.as_mut() {
            let (ok, _) = reset_session(inst);
            if !ok {
                self.retire(slot, backend);
            }
        }
    }

    /// End the backend of `slot` for good: its `PGPROC` goes back.
    fn retire(&self, slot: usize, backend: &mut MutexGuard<'_, Option<AddonInstance>>) {
        if let Some(mut inst) = backend.take() {
            inst.pg_exit();
        }
        self.conns().slots[slot - 1].attached = false;
    }

    /// `slot` serves no connection any more.
    fn forget(&self, slot: usize) {
        let mut conns = self.conns();
        if let Some(conn) = conns.slots[slot - 1].conn.take() {
            conns.by_conn.remove(&conn);
        }
        conns.slots[slot - 1].in_transaction = false;
        conns.slots[slot - 1].hung_up = false;
    }

    /// The guest closed `conn` without a Terminate message.
    pub(crate) fn hang_up(&self, conn: u32) {
        // A guest that goes away with its app drops its connections; the
        // sessions stay in the image.
        if self.shared.closing() || self.imaged.load(Ordering::Acquire) {
            return;
        }
        let slot = {
            let mut conns = self.conns();
            conns.evicted.retain(|c| *c != conn);
            let Some(slot) = conns.by_conn.get(&conn).copied() else {
                return;
            };
            conns.slots[slot - 1].hung_up = true;
            slot
        };
        // Idle: reset it now. Inside a call: `wire` does it when the call
        // returns.
        if let Ok(mut backend) = self.backends[slot - 1].try_lock() {
            if std::mem::take(&mut self.conns().slots[slot - 1].hung_up) {
                self.release(slot, &mut backend);
            }
        };
    }

    /// Start the backend of `slot`: attach a fresh process image, or pick
    /// up one that is in the app's image.
    fn start(&self, slot: usize) -> Result<AddonInstance> {
        let ctx = PgCtx { shared: Arc::clone(&self.shared), slot };
        let mut inst = AddonInstance::instantiate_backend(
            &self.spawn.engine,
            &self.spawn.module,
            self.spawn.data_dir.clone(),
            &self.spawn.runtime_id,
            self.spawn.memory_budget.fork(),
            &self.spawn.app_memory,
            &self.spawn.wasi,
            ctx,
        )?;
        if self.conns().slots[slot - 1].attached {
            // Its memory came with the app's image; its globals are beside it.
            let snap = snapshot::image_path(&self.durable_dir, &backend_image(slot));
            if snap.exists() {
                inst.restore_globals(&snap).with_context(|| format!("restore postgres backend {slot}"))?;
            }
            return Ok(inst);
        }
        {
            let len = {
                let swap = self.shared.swap.lock().unwrap_or_else(|e| e.into_inner());
                swap.end - swap.start
            };
            let park = match self.shared.swap.lock().unwrap_or_else(|e| e.into_inner()).parks[slot] {
                0 => self.shared.grow(len)?,
                park => park,
            };
            self.shared.swap.lock().unwrap_or_else(|e| e.into_inner()).parks[slot] = park;
            // The backend starts from the process image, whatever an earlier
            // backend of this slot left.
            self.shared.renew(slot, self.pristine_at);
        }
        let started = Instant::now();
        inst.pg_attach(self.params_at, slot).with_context(|| format!("attach postgres backend {slot}"))?;
        self.conns().slots[slot - 1].attached = true;
        tracing::info!(
            "{}: postgres backend {slot} attached in {:.1}ms",
            self.app_id,
            started.elapsed().as_secs_f64() * 1000.0
        );
        Ok(inst)
    }

    /// Wait until no backend is inside a call, and keep them out. `None`
    /// when one is (a backend asleep on a lock cannot be imaged).
    pub(crate) fn hold(&self) -> Option<Vec<MutexGuard<'_, Option<AddonInstance>>>> {
        self.backends.iter().map(|b| b.try_lock().ok()).collect()
    }

    /// Put the pool into the leader's image labels and return the images of
    /// the attached backends. Call with every backend held.
    pub(crate) fn dump(
        &self,
        held: &mut [MutexGuard<'_, Option<AddonInstance>>],
        deploy_id: &str,
        cancel: &AtomicBool,
    ) -> Result<Option<Vec<(PathBuf, Vec<u8>)>>> {
        let mut labels = Vec::new();
        {
            let swap = self.shared.swap.lock().unwrap_or_else(|e| e.into_inner());
            labels.push((label::START.to_string(), swap.start as i64));
            labels.push((label::END.to_string(), swap.end as i64));
            labels.push((label::CURRENT.to_string(), swap.current as i64));
            for (slot, park) in swap.parks.iter().enumerate() {
                labels.push((label::park(slot), *park as i64));
            }
        }
        labels.push((label::PRISTINE.to_string(), self.pristine_at as i64));
        labels.push((label::PARAMS.to_string(), self.params_at as i64));
        {
            let conns = self.conns();
            for (i, s) in conns.slots.iter().enumerate() {
                labels.push((label::attached(i + 1), s.attached as i64));
                labels.push((label::conn(i + 1), s.conn.map(|c| c as i64 + 1).unwrap_or(0)));
                labels.push((label::in_transaction(i + 1), s.in_transaction as i64));
            }
        }
        self.leader.lock().map_err(|_| anyhow::anyhow!("addon lock poisoned"))?.set_image_labels(labels);
        let mut out = Vec::new();
        for (i, backend) in held.iter_mut().enumerate() {
            let path = snapshot::image_path(&self.durable_dir, &backend_image(i + 1));
            match backend.as_mut() {
                Some(inst) => match inst.dump_globals(deploy_id, cancel)? {
                    snapshot::DumpResult::Cancelled => return Ok(None),
                    snapshot::DumpResult::Bytes(bytes) => out.push((path, bytes)),
                },
                // Attached before this wake and not used since: its image
                // from the last sleep still stands.
                None => {}
            }
        }
        self.imaged.store(true, Ordering::Release);
        Ok(Some(out))
    }

    /// The app is going away. Sleeping backends wake and fail; idle ones
    /// leave the cluster, so the leader's shutdown checkpoint is clean.
    pub(crate) fn close(&self) {
        self.shared.close();
        // The app sleeps: the next wake resumes these backends from the
        // image, which counts on their files as they were.
        if self.imaged.load(Ordering::Acquire) {
            return;
        }
        for (i, backend) in self.backends.iter().enumerate() {
            if let Ok(mut backend) = backend.try_lock() {
                self.retire(i + 1, &mut backend);
            }
        }
    }
}

/// What a pool is built from, apart from the leader.
pub(crate) struct PoolSeed {
    pristine_at: usize,
    params_at: usize,
    slots: Vec<Slot>,
}

/// A backend after a wire call.
pub(crate) enum After {
    Running,
    /// The client sent Terminate.
    Closed,
    /// The backend exited or trapped.
    Gone,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ready_status_reads_the_last_ready_for_query() {
        let mut reply = vec![b'C', 0, 0, 0, 10, b'B', b'E', b'G', b'I', b'N', 0];
        assert_eq!(ready_status(&reply), None);
        reply.extend_from_slice(&[b'Z', 0, 0, 0, 5, b'T']);
        assert_eq!(ready_status(&reply), Some(b'T'));
    }

    #[test]
    fn a_fatal_reply_is_one_error_response() {
        let reply = fatal("53300", "sorry, too many clients already");
        assert_eq!(reply[0], b'E');
        let len = u32::from_be_bytes(reply[1..5].try_into().unwrap()) as usize;
        assert_eq!(len + 1, reply.len());
        assert!(reply.windows(6).any(|w| w == b"C53300"));
    }
}
