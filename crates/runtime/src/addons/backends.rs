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
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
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

/// Attached backends an app can have (Postgres has 16 PGPROCs, the leader
/// has one); a connection past this waits for one ([`CONNECTION_WAIT`]).
pub(crate) const MAX_BACKENDS: usize = 15;

/// How long a backend runs before a waiting one gets the turn.
pub(crate) const QUANTUM: Duration = Duration::from_millis(2);

/// A connection idle this long, outside a transaction, may lose its backend
/// to a new connection when every slot is taken.
const RECLAIM_AFTER: Duration = Duration::from_secs(30);

/// How long a connection waits for a backend when every one serves another
/// connection; then it is refused (`53300`), as Postgres refuses one past
/// `max_connections`.
const CONNECTION_WAIT: Duration = Duration::from_secs(60);

const PAGE: usize = 65536;

/// C stack of each backend, the leader's too: room for Postgres'
/// `max_stack_depth` (2MB, set in `pglite::LOW_GUC`) and a megabyte to spare,
/// as Postgres asks of the kernel's limit. The module's own stack (128 KiB, in
/// the range every backend swaps) only boots the leader. Pages a backend never
/// reached stay unbacked and out of the app's image.
pub(crate) const STACK_BYTES: usize = 3 << 20;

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
    /// Top of each slot's own C stack; 0: none yet. A stack is not swapped:
    /// each backend has its own, at its own address.
    stacks: Vec<usize>,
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
    /// Heap pages of the attached backends, and of those that exited.
    heaps: Mutex<Heaps>,
    /// Where a backend counts the LWLocks it holds (they hold off
    /// interrupts) and its critical sections, in the static range; set when
    /// the engine says. A backend hands its turn over at a file call only
    /// when both are 0; without them its file calls keep the turn.
    counters: std::sync::OnceLock<(usize, usize)>,
    /// Tests: every sync and file delete of the backend in this slot takes
    /// this much longer.
    #[cfg(test)]
    file_delay: Mutex<(usize, Duration)>,
    /// Tests: every other file call of the backend in this slot takes this
    /// much longer, on its turn (as code that runs slowly would).
    #[cfg(test)]
    file_hold: Mutex<(usize, Duration)>,
}

/// Postgres' SIGINT (wasi-libc's numbering): cancel the running statement.
const SIGINT: i32 = 2;

/// Heap pages (malloc's `sbrk`) of the attached backends, by slot, and the
/// pages of backends that exited, free for the next ones. Runs of pages as
/// (address, length); the leader's heap is its own for good and not here.
#[derive(Default)]
struct Heaps {
    by_slot: Vec<Vec<(usize, usize)>>,
    free: Vec<(usize, usize)>,
    /// Where the pages last handed to each slot end (its `sbrk(0)`).
    end: Vec<usize>,
}

/// Add `run` to `runs`, joining it to the runs it touches; `runs` stays
/// sorted by address.
fn add_run(runs: &mut Vec<(usize, usize)>, run: (usize, usize)) {
    let i = runs.partition_point(|r| r.0 < run.0);
    runs.insert(i, run);
    // With the next one, then with the one before.
    if i + 1 < runs.len() && runs[i].0 + runs[i].1 == runs[i + 1].0 {
        runs[i].1 += runs[i + 1].1;
        runs.remove(i + 1);
    }
    if i > 0 && runs[i - 1].0 + runs[i - 1].1 == runs[i].0 {
        runs[i - 1].1 += runs[i].1;
        runs.remove(i);
    }
}

/// A backend's place among its app's backends.
#[derive(Clone)]
pub(crate) struct PgCtx {
    pub(crate) shared: Arc<PgShared>,
    pub(crate) slot: usize,
}

impl PgShared {
    fn new(memory: SharedMemory, start: usize, end: usize, current: usize, parks: Vec<usize>, stacks: Vec<usize>) -> Arc<Self> {
        Arc::new(Self {
            turns: Turns::new(),
            memory,
            swap: Mutex::new(Swap { start, end, current, parks, stacks }),
            sleeping: Mutex::new(HashMap::new()),
            closing: AtomicBool::new(false),
            heaps: Mutex::new(Heaps { by_slot: vec![Vec::new(); MAX_BACKENDS + 1], free: Vec::new(), end: vec![0; MAX_BACKENDS + 1] }),
            counters: std::sync::OnceLock::new(),
            #[cfg(test)]
            file_delay: Mutex::new((0, Duration::ZERO)),
            #[cfg(test)]
            file_hold: Mutex::new((0, Duration::ZERO)),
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

    /// The engine counts held LWLocks and critical sections at these
    /// addresses (the same in every backend). Ignored unless both are
    /// aligned words in the static range.
    pub(crate) fn set_counters(&self, holdoff: usize, crit: usize) {
        let swap = self.swap.lock().unwrap_or_else(|e| e.into_inner());
        let inside = |at: usize| at % 4 == 0 && at >= swap.start && at + 4 <= swap.end;
        if inside(holdoff) && inside(crit) {
            let _ = self.counters.set((holdoff, crit));
        } else {
            tracing::warn!("postgres: lock counters at {holdoff:#x}, {crit:#x} are outside its static range");
        }
    }

    /// The backend in `slot`, which holds the turn, holds no LWLock and is
    /// in no critical section: another one may run before it goes on.
    /// `false` when that is not known.
    pub(crate) fn may_hand_over(&self, slot: usize) -> bool {
        let Some(&(holdoff, crit)) = self.counters.get() else { return false };
        let swap = self.swap.lock().unwrap_or_else(|e| e.into_inner());
        if swap.current != slot {
            return false;
        }
        // SAFETY: both are aligned words in the static range (set_counters),
        // which is inside the memory; the range in place is this backend's,
        // and only this thread (it holds the turn) runs backend code.
        unsafe {
            let base = self.base();
            let held = std::ptr::read_volatile(base.add(holdoff) as *const u32);
            let critical = std::ptr::read_volatile(base.add(crit) as *const u32);
            held == 0 && critical == 0
        }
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

    /// `bytes` (whole pages) of heap for the backend in `slot`: pages of a
    /// backend that exited when there are, else new ones.
    pub(crate) fn heap_take(&self, slot: usize, bytes: usize) -> Result<usize> {
        let len = bytes.div_ceil(PAGE) * PAGE;
        let mut heaps = self.heaps.lock().unwrap_or_else(|e| e.into_inner());
        let at = match heaps.free.iter().position(|(_, l)| *l >= len) {
            Some(i) => {
                let (at, l) = heaps.free[i];
                if l == len {
                    heaps.free.remove(i);
                } else {
                    heaps.free[i] = (at + len, l - len);
                }
                at
            }
            None => self.grow(len)?,
        };
        add_run(&mut heaps.by_slot[slot], (at, len));
        heaps.end[slot] = at + len;
        Ok(at)
    }

    /// Where the heap pages last handed to `slot` end; the memory's end
    /// before any.
    pub(crate) fn heap_end(&self, slot: usize) -> usize {
        match self.heaps.lock().unwrap_or_else(|e| e.into_inner()).end[slot] {
            0 => self.memory.data_size(),
            end => end,
        }
    }

    /// The backend in `slot` is gone: its heap pages are free for the next
    /// backends, and zero pages again (no RAM, nothing in an image).
    pub(crate) fn heap_release(&self, slot: usize) {
        let mut heaps = self.heaps.lock().unwrap_or_else(|e| e.into_inner());
        let runs = std::mem::take(&mut heaps.by_slot[slot]);
        heaps.end[slot] = 0;
        for (at, len) in runs {
            assert!(self.in_memory(at, len));
            // SAFETY: the pages are inside the memory and nobody's: their
            // backend exited and no other one points into a backend's heap.
            snapshot::unback(unsafe { std::slice::from_raw_parts_mut(self.base().add(at), len) });
            add_run(&mut heaps.free, (at, len));
        }
    }

    /// The heap runs, for the image labels: slots 1.., then the free ones.
    fn heap_runs(&self) -> Vec<Vec<(usize, usize)>> {
        let heaps = self.heaps.lock().unwrap_or_else(|e| e.into_inner());
        let mut out: Vec<_> = heaps.by_slot.iter().skip(1).cloned().collect();
        out.push(heaps.free.clone());
        out
    }

    fn set_heap_runs(&self, runs: Vec<Vec<(usize, usize)>>) {
        let mut heaps = self.heaps.lock().unwrap_or_else(|e| e.into_inner());
        let mut runs = runs.into_iter();
        for slot in 1..=MAX_BACKENDS {
            heaps.by_slot[slot] = runs.next().unwrap_or_default();
        }
        heaps.free = runs.next().unwrap_or_default();
    }

    /// Pages of the app's memory for the host. Nothing else is handed them.
    /// Top of the C stack of `slot`, made the first time: pages of the
    /// app's memory, so its image keeps them, at an address no other backend
    /// of the app runs on.
    /// `true` with it when it was made now.
    fn stack_of(&self, slot: usize) -> Result<(usize, bool)> {
        let mut swap = self.swap.lock().unwrap_or_else(|e| e.into_inner());
        let made = swap.stacks[slot] == 0;
        if made {
            swap.stacks[slot] = self.grow(STACK_BYTES)? + STACK_BYTES;
        }
        Ok((swap.stacks[slot], made))
    }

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

    #[cfg(test)]
    pub(crate) fn test_file_hold(&self, slot: usize) -> Duration {
        let (slow, delay) = *self.file_hold.lock().unwrap();
        if slow == slot { delay } else { Duration::ZERO }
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
    /// Its last reply left a transaction open, or did not end with a
    /// `ReadyForQuery` (the state is not known: it may be in one).
    in_transaction: bool,
    last_used: Instant,
    /// The guest hung up while the backend was inside a call.
    hung_up: bool,
    /// A cancel is on its way to the backend (its client hung up inside a
    /// call); `cancelled` once it is there. Such a backend is retired, not
    /// reset: a cancel landing after the call would hit the next connection.
    cancelling: bool,
    cancelled: bool,
    /// The secret key its connection was given in `BackendKeyData`, for a
    /// cancel request. Ours, not the backend's: a backend outlives its
    /// connections, and a key an earlier client saw must not reach a later one.
    cancel_key: Option<u32>,
    /// A client's cancel request is on its way to this backend: it is not
    /// given to another connection before it is there.
    signalling: bool,
}

impl Slot {
    fn empty() -> Self {
        Self {
            conn: None,
            attached: false,
            in_transaction: false,
            last_used: Instant::now(),
            hung_up: false,
            cancelling: false,
            cancelled: false,
            cancel_key: None,
            signalling: false,
        }
    }
}

struct Conns {
    /// Slot of each guest connection (slots count from 1; 0 is the leader).
    by_conn: HashMap<u32, usize>,
    slots: Vec<Slot>,
    /// Connections whose backend was given to another or terminated: their
    /// next message is answered with this error, once.
    evicted: Vec<(u32, Vec<u8>)>,
    /// Connections waiting for a backend, first come first served.
    waiting: std::collections::VecDeque<u32>,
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
    /// Top of a slot's C stack (none in images from before backends had one).
    pub(super) fn stack(slot: usize) -> String {
        format!("pg.stack.{slot}")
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
    /// The cancel key of a slot's connection, plus one (0: none).
    pub(super) fn cancel_key(slot: usize) -> String {
        format!("pg.ckey.{slot}")
    }
    /// Heap runs: lists 0.. are slots 1.., the last one the free runs. Each
    /// run is (first page << 32) | pages.
    pub(super) fn heap_count(list: usize) -> String {
        format!("pg.heap.{list}.n")
    }
    pub(super) fn heap_run(list: usize, i: usize) -> String {
        format!("pg.heap.{list}.{i}")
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
    /// A slot's cancel was sent (`Slot::cancelling` went false).
    cancel_sent: Condvar,
    /// A slot stopped serving its connection, or a waiting one left.
    slot_freed: Condvar,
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
    /// The leader moves to a stack of its own before its next statement.
    leader_needs_stack: AtomicBool,
    /// Notices and warnings session resets drew: a normal close draws none.
    reset_notices: AtomicU64,
}

/// Leave the session of a connection that is over: no open transaction, no
/// prepared statements, settings, temp tables or advisory locks. `false`
/// when the backend could not be brought back to that.
/// `open`: the session may be inside a transaction (its last reply said so,
/// or did not say). Only then is it rolled back: ROLLBACK outside one logs
/// a warning, and a normal close logs nothing.
fn reset_session(inst: &mut AddonInstance, open: bool, notices: &AtomicU64) -> (bool, u64) {
    let mut ran = 0;
    let rollback: &[&str] = if open { &["ROLLBACK", "DISCARD ALL"] } else { &["DISCARD ALL"] };
    for &sql in rollback {
        let (reply, spent, after) = inst.pg_wire(&super::pgwire::encode_query(sql));
        ran += spent;
        if let Ok(reply) = &reply {
            notices.fetch_add(count_notices(reply), Ordering::Relaxed);
        }
        let idle = reply.is_ok_and(|r| ready_status(&r) == Some(b'I'));
        if matches!(after, After::Gone) || !idle {
            return (false, ran);
        }
    }
    // What the client set in its startup packet: RESET went back to that.
    (inst.pg_client_reset(), ran)
}

/// `NoticeResponse` messages in `reply`.
fn count_notices(mut reply: &[u8]) -> u64 {
    let mut n = 0;
    while reply.len() >= 5 {
        let len = u32::from_be_bytes(reply[1..5].try_into().expect("4 bytes")) as usize;
        n += (reply[0] == b'N') as u64;
        reply = reply.get(1 + len..).unwrap_or_default();
    }
    n
}

/// A `CancelRequest` packet: the pid and secret key it names.
fn cancel_request(bytes: &[u8]) -> Option<(u32, u32)> {
    let word = |at: usize| u32::from_be_bytes(bytes[at..at + 4].try_into().expect("4 bytes"));
    (bytes.len() == 16 && word(0) == 16 && word(4) == 80877102).then(|| (word(8), word(12)))
}

/// Where the secret key of a `BackendKeyData` message in `reply` is.
fn backend_key_at(reply: &[u8]) -> Option<usize> {
    let mut at = 0;
    while at + 5 <= reply.len() {
        let len = u32::from_be_bytes(reply[at + 1..at + 5].try_into().expect("4 bytes")) as usize;
        if reply[at] == b'K' && len == 12 && at + 13 <= reply.len() {
            return Some(at + 9);
        }
        at += 1 + len;
    }
    None
}

/// A Postgres `ErrorResponse` that ends the connection.
pub(super) fn fatal(sqlstate: &str, message: &str) -> Vec<u8> {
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
        let shared = PgShared::new(app_memory.memory.clone(), range.0, range.1, 0, vec![0; MAX_BACKENDS + 1], vec![0; MAX_BACKENDS + 1]);
        // The leader's parking area, the process image, and the parameters
        // an attaching backend is handed: pages of the app's memory, so the
        // app's memory image holds them.
        let park = shared.grow(len)?;
        let pristine_at = shared.grow(len)?;
        let params_at = shared.grow(PAGE)?;
        shared.write(pristine_at, pristine);
        shared.swap.lock().unwrap_or_else(|e| e.into_inner()).parks[0] = park;
        leader.join_backends(PgCtx { shared: Arc::clone(&shared), slot: 0 });
        leader.pg_use_stack(shared.stack_of(0)?.0).context("postgres leader stack")?;
        leader.pg_backend_params(params_at).context("postgres backend parameters")?;
        Ok((shared, PoolSeed { pristine_at, params_at, slots: vec![Slot::empty(); MAX_BACKENDS], leader_needs_stack: false }))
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
        let mut stacks = vec![0usize; MAX_BACKENDS + 1];
        let mut slots = vec![Slot::empty(); MAX_BACKENDS];
        for slot in 0..=MAX_BACKENDS {
            parks[slot] = get(&label::park(slot)).unwrap_or(0) as usize;
            stacks[slot] = get(&label::stack(slot)).unwrap_or(0) as usize;
            if slot == 0 {
                continue;
            }
            let s = &mut slots[slot - 1];
            s.attached = get(&label::attached(slot)) == Some(1);
            s.conn = get(&label::conn(slot)).filter(|c| *c > 0).map(|c| (c - 1) as u32);
            s.in_transaction = get(&label::in_transaction(slot)) == Some(1);
            s.cancel_key = get(&label::cancel_key(slot)).filter(|k| *k > 0).map(|k| (k - 1) as u32);
        }
        let leader_needs_stack = stacks[0] == 0;
        let shared = PgShared::new(app_memory.memory.clone(), start as usize, end as usize, current as usize, parks, stacks);
        let runs = (0..=MAX_BACKENDS)
            .map(|list| {
                (0..get(&label::heap_count(list)).unwrap_or(0) as usize)
                    .filter_map(|i| get(&label::heap_run(list, i)))
                    .map(|run| (((run >> 32) as usize) * PAGE, ((run & 0xffff_ffff) as usize) * PAGE))
                    .collect()
            })
            .collect();
        shared.set_heap_runs(runs);
        leader.join_backends(PgCtx { shared: Arc::clone(&shared), slot: 0 });
        // Its stack pointer and depth reference came back with its globals
        // and the memory. An image from before the leader had a stack of its
        // own moves it there before its next statement: not now, its memory
        // is not in place yet.
        Ok(Some((shared, PoolSeed { pristine_at: pristine_at as usize, params_at: params_at as usize, slots, leader_needs_stack })))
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
            conns: Mutex::new(Conns { by_conn, slots: seed.slots, evicted: Vec::new(), waiting: Default::default() }),
            slot_freed: Condvar::new(),
            cancel_sent: Condvar::new(),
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
            reset_notices: AtomicU64::new(0),
            borrowed: std::sync::atomic::AtomicU32::new(0),
            imaged: AtomicBool::new(false),
            leader_needs_stack: AtomicBool::new(seed.leader_needs_stack),
        }
    }

    /// Tests: make every sync and file delete of the backend in `slot` slow.
    #[cfg(test)]
    pub(crate) fn slow_file_calls(&self, slot: usize, delay: Duration) {
        self.shared.set_test_file_delay(slot, delay);
    }

    /// Tests: every other file call of the backend in `slot` (opens, reads,
    /// writes) is slow and keeps the turn while it is.
    #[cfg(test)]
    pub(crate) fn slow_file_calls_on_turn(&self, slot: usize, delay: Duration) {
        *self.shared.file_hold.lock().unwrap() = (slot, delay);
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
            // A statement that names no connection (the console's, the gateway's) has no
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
                self.leader_stack(&mut leader);
                let (result, ran) = leader.call_packet(packet);
                let terminating = leader.take_terminating();
                if terminating != 0 {
                    self.end_terminated(0, terminating);
                }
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
                self.leader_stack(&mut leader);
                let (result, ran) = leader.call_packet(packet);
                let terminating = leader.take_terminating();
                if terminating != 0 {
                    self.end_terminated(0, terminating);
                }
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
    /// time. When every slot serves a connection it waits, behind the
    /// connections that came before it, until one is free. `Err` is the reply
    /// for a connection that gets none.
    fn slot_of(&self, conn: u32) -> Result<usize, Vec<u8>> {
        let mut conns = self.conns();
        if let Some(at) = conns.evicted.iter().position(|(c, _)| *c == conn) {
            return Err(conns.evicted.swap_remove(at).1);
        }
        if let Some(slot) = conns.by_conn.get(&conn) {
            return Ok(*slot);
        }
        let deadline = Instant::now() + CONNECTION_WAIT;
        let mut queued = false;
        loop {
            if queued && !conns.waiting.contains(&conn) {
                // It hung up while it waited.
                return Err(fatal("08006", "the connection closed while it waited for a backend"));
            }
            let first = conns.waiting.front().is_none_or(|c| *c == conn);
            if first {
                if let Some(i) = self.free_slot(&mut conns, conn) {
                    if queued {
                        conns.waiting.pop_front();
                    }
                    conns.slots[i].conn = Some(conn);
                    conns.slots[i].last_used = Instant::now();
                    conns.by_conn.insert(conn, i + 1);
                    // The next in line may find a slot too.
                    if !conns.waiting.is_empty() {
                        self.slot_freed.notify_all();
                    }
                    return Ok(i + 1);
                }
            }
            if !queued {
                conns.waiting.push_back(conn);
                queued = true;
                tracing::info!("{}: postgres connection {conn} waits for a backend", self.app_id);
            }
            let now = Instant::now();
            if now >= deadline || self.shared.closing() {
                conns.waiting.retain(|c| *c != conn);
                self.slot_freed.notify_all();
                return Err(fatal("53300", "sorry, too many clients already"));
            }
            // A slot is freed with a notify; an idle connection becomes
            // reclaimable with time, and the app may be closing: look again
            // at least this often.
            let wait = (deadline - now).min(Duration::from_millis(250));
            conns = self.slot_freed.wait_timeout(conns, wait).unwrap_or_else(|e| e.into_inner()).0;
        }
    }

    /// A slot for `conn` when there is one: a backend that is already
    /// running first, then an empty slot, then the backend of a connection
    /// that has been idle outside a transaction for a while (it is told so
    /// at its next message, and the session is reset first).
    fn free_slot(&self, conns: &mut Conns, conn: u32) -> Option<usize> {
        let free = |attached: bool| move |(_, s): &(usize, &Slot)| s.conn.is_none() && !s.signalling && s.attached == attached;
        let taken = conns
            .slots
            .iter()
            .enumerate()
            .find(free(true))
            .or_else(|| conns.slots.iter().enumerate().find(free(false)))
            .map(|(i, _)| i);
        if taken.is_some() {
            return taken;
        }
        let i = conns
            .slots
            .iter()
            .enumerate()
            .filter(|(i, s)| {
                !s.in_transaction && !s.hung_up && !s.signalling && s.last_used.elapsed() >= RECLAIM_AFTER && self.backends[*i].try_lock().is_ok()
            })
            .min_by_key(|(_, s)| s.last_used)
            .map(|(i, _)| i)?;
        let old = conns.slots[i].conn.take().expect("a taken slot has a connection");
        conns.by_conn.remove(&old);
        conns.evicted.push((old, fatal("57P05", "terminating connection due to idle-session timeout")));
        conns.slots[i].hung_up = true;
        tracing::info!("{}: postgres connection {old} idle; its backend goes to connection {conn}", self.app_id);
        Some(i)
    }

    /// Wire bytes from `conn` to its backend. The reply is wire bytes too,
    /// also when the connection gets no backend.
    fn wire(&self, conn: u32, bytes: &[u8]) -> (Result<Vec<u8>, String>, u64) {
        // A cancel request is a connection of its own: it gets no backend,
        // and no answer (the client closes it).
        if let Some((pid, key)) = cancel_request(bytes) {
            if !self.conns().by_conn.contains_key(&conn) {
                self.cancel(pid, key);
                return (Ok(Vec::new()), 0);
            }
        }
        let slot = match self.slot_of(conn) {
            Ok(slot) => slot,
            Err(reply) => return (Ok(reply), 0),
        };
        let mut backend = self.backends[slot - 1].lock().unwrap_or_else(|e| e.into_inner());
        let mut ran = 0;
        // A session left by an earlier connection is reset first.
        let left = {
            let mut conns = self.conns();
            let s = &mut conns.slots[slot - 1];
            std::mem::take(&mut s.hung_up).then_some(std::mem::take(&mut s.in_transaction))
        };
        if let Some(open) = left {
            if let Some(inst) = backend.as_mut() {
                let (ok, spent) = reset_session(inst, open, &self.reset_notices);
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
                    self.shared.heap_release(slot);
                    self.conns().slots[slot - 1].attached = false;
                    self.forget(slot);
                    return (Ok(fatal("53300", "could not start a database backend")), ran);
                }
            }
        }
        let inst = backend.as_mut().expect("backend started");
        let (mut result, spent, after) = inst.pg_wire(bytes);
        ran += spent;
        let terminating = inst.take_terminating();
        if terminating != 0 {
            self.end_terminated(slot, terminating);
        }
        match after {
            // It trapped and is still attached: nothing more can be trusted
            // to run in it. It leaves the cluster.
            After::Running if result.is_err() => {
                self.retire(slot, &mut backend);
                self.forget(slot);
                let e = result.err().map(|e| format!("{e:#}")).unwrap_or_default();
                tracing::warn!("{}: postgres backend {slot} left the cluster: {e}", self.app_id);
                // The client hears it as Postgres would say it: its connection
                // is over, and the next one gets a new backend.
                return (Ok(fatal("XX000", &format!("terminating connection: {e}"))), ran);
            }
            After::Running => {
                let mut conns = self.conns();
                let s = &mut conns.slots[slot - 1];
                s.last_used = Instant::now();
                if let Ok(reply) = result.as_mut() {
                    if let Some(at) = backend_key_at(reply) {
                        let key = rand::random::<u32>();
                        reply[at..at + 4].copy_from_slice(&key.to_be_bytes());
                        s.cancel_key = Some(key);
                    }
                }
                if let Ok(reply) = &result {
                    s.in_transaction = ready_status(reply).is_none_or(|status| status != b'I');
                }
                if s.hung_up {
                    // The guest hung up while this call ran. A cancel sent to
                    // it is there before the backend is let go.
                    while conns.slots[slot - 1].cancelling {
                        conns = self.cancel_sent.wait(conns).unwrap_or_else(|e| e.into_inner());
                    }
                    let cancelled = std::mem::take(&mut conns.slots[slot - 1].cancelled);
                    drop(conns);
                    if cancelled {
                        self.retire(slot, &mut backend);
                        self.forget(slot);
                    } else {
                        self.release(slot, &mut backend);
                    }
                }
            }
            // The client said goodbye: the backend stays for the next one.
            // Messages before its Terminate may have left a transaction.
            After::Closed => {
                if let Ok(reply) = &result {
                    if !reply.is_empty() {
                        self.conns().slots[slot - 1].in_transaction = ready_status(reply).is_none_or(|status| status != b'I');
                    }
                }
                self.release(slot, &mut backend)
            }
            // FATAL, or it trapped: its PGPROC is released, the instance is
            // of no more use.
            After::Gone => {
                *backend = None;
                self.shared.heap_release(slot);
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

    /// A leader woken from an older image moves to its own stack, between
    /// two calls (it stays on the module's if that fails).
    fn leader_stack(&self, leader: &mut AddonInstance) {
        if !self.leader_needs_stack.swap(false, Ordering::AcqRel) {
            return;
        }
        if let Err(e) = self.shared.stack_of(0).and_then(|(top, _)| leader.pg_use_stack(top)) {
            tracing::warn!("{}: postgres leader stays on the module's stack: {e:#}", self.app_id);
        }
    }

    /// The idle backends among the pids in `pids` (bit pid) take their
    /// terminate signal now, as a backend waiting for its client does: their
    /// locks go back at once. Busy ones take it as they run.
    fn end_terminated(&self, caller: usize, pids: u32) {
        // Attached backend in slot N has pid N + 1; pid 1 is the leader.
        for slot in 1..=MAX_BACKENDS {
            if slot == caller || pids & (1 << (slot + 1)) == 0 {
                continue;
            }
            let Ok(mut backend) = self.backends[slot - 1].try_lock() else {
                continue;
            };
            let Some(inst) = backend.as_mut() else { continue };
            if !inst.pg_idle_signals() {
                continue;
            }
            *backend = None;
            self.shared.heap_release(slot);
            let mut conns = self.conns();
            conns.slots[slot - 1].attached = false;
            if let Some(conn) = conns.slots[slot - 1].conn {
                conns.evicted.push((conn, fatal("57P01", "terminating connection due to administrator command")));
            }
            drop(conns);
            self.forget(slot);
            tracing::info!("{}: postgres backend {slot} terminated while idle", self.app_id);
        }
    }

    /// The connection of `slot` is over: reset the session and free the
    /// slot. The backend stays attached for the next connection.
    fn release(&self, slot: usize, backend: &mut MutexGuard<'_, Option<AddonInstance>>) {
        let open = self.conns().slots[slot - 1].in_transaction;
        self.forget(slot);
        if let Some(inst) = backend.as_mut() {
            let (ok, _) = reset_session(inst, open, &self.reset_notices);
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
        self.shared.heap_release(slot);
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
        conns.slots[slot - 1].cancel_key = None;
        self.slot_freed.notify_all();
    }

    /// Notices and warnings the session resets drew so far.
    #[cfg(test)]
    pub(super) fn reset_notices(&self) -> u64 {
        self.reset_notices.load(Ordering::Relaxed)
    }

    /// A client's cancel request for backend `pid`: its statement is
    /// cancelled, as Postgres' `pg_cancel_backend` does, when `key` is the
    /// one its connection was given. A wrong one does nothing (Postgres says
    /// nothing to the client either). A backend that is not inside a
    /// statement drops it when it runs next, as Postgres ignores a cancel
    /// between statements.
    fn cancel(&self, pid: u32, key: u32) {
        // Attached backend in slot N has pid N + 1.
        let Some(slot) = (pid as usize).checked_sub(1).filter(|s| (1..=MAX_BACKENDS).contains(s)) else {
            return;
        };
        {
            let mut conns = self.conns();
            let s = &mut conns.slots[slot - 1];
            if s.conn.is_none() || s.cancel_key != Some(key) || s.signalling {
                return;
            }
            s.signalling = true;
        }
        let sent = match self.leader.lock() {
            Ok(mut leader) => leader.pg_signal(pid as i32, SIGINT),
            Err(_) => Err(anyhow::anyhow!("addon lock poisoned")),
        };
        if let Err(e) = &sent {
            tracing::warn!("{}: cancel request for postgres backend {slot}: {e:#}", self.app_id);
        }
        self.conns().slots[slot - 1].signalling = false;
        self.slot_freed.notify_all();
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
            conns.evicted.retain(|(c, _)| *c != conn);
            if conns.waiting.contains(&conn) {
                // It waited for a backend: it leaves the line.
                conns.waiting.retain(|c| *c != conn);
                self.slot_freed.notify_all();
                return;
            }
            let Some(slot) = conns.by_conn.get(&conn).copied() else {
                return;
            };
            conns.slots[slot - 1].hung_up = true;
            slot
        };
        // Idle: reset it now.
        if let Ok(mut backend) = self.backends[slot - 1].try_lock() {
            if std::mem::take(&mut self.conns().slots[slot - 1].hung_up) {
                self.release(slot, &mut backend);
            }
            return;
        }
        // Inside a call, perhaps waiting for a lock another connection
        // holds: nobody waits for its answer any more. Its statement is
        // cancelled, as a client's cancel request does, and `wire` retires
        // the backend when the call returns.
        {
            let mut conns = self.conns();
            if !conns.slots[slot - 1].hung_up {
                // The call returned meanwhile and the session was reset.
                return;
            }
            conns.slots[slot - 1].cancelling = true;
        }
        let sent = match self.leader.lock() {
            Ok(mut leader) => leader.pg_signal(slot as i32 + 1, SIGINT),
            Err(_) => Err(anyhow::anyhow!("addon lock poisoned")),
        };
        if let Err(e) = &sent {
            tracing::warn!("{}: cancel postgres backend {slot}: {e:#}", self.app_id);
        }
        let mut conns = self.conns();
        conns.slots[slot - 1].cancelling = false;
        conns.slots[slot - 1].cancelled = sent.is_ok();
        self.cancel_sent.notify_all();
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
            // Its stack pointer and depth reference came back with its
            // globals and the memory; a backend of an image from before it
            // had a stack of its own moves to one.
            let (top, made) = self.shared.stack_of(slot)?;
            if made {
                inst.pg_use_stack(top).with_context(|| format!("postgres backend {slot} stack"))?;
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
        // After attaching: its start code set its static data as the module
        // has it, the stack depth's reference point too.
        inst.pg_use_stack(self.shared.stack_of(slot)?.0).with_context(|| format!("postgres backend {slot} stack"))?;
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
    ) -> Result<Option<Vec<(PathBuf, crate::snapshot::Image)>>> {
        let mut labels = Vec::new();
        {
            let swap = self.shared.swap.lock().unwrap_or_else(|e| e.into_inner());
            labels.push((label::START.to_string(), swap.start as i64));
            labels.push((label::END.to_string(), swap.end as i64));
            labels.push((label::CURRENT.to_string(), swap.current as i64));
            for (slot, park) in swap.parks.iter().enumerate() {
                labels.push((label::park(slot), *park as i64));
            }
            for (slot, top) in swap.stacks.iter().enumerate() {
                labels.push((label::stack(slot), *top as i64));
            }
        }
        for (list, runs) in self.shared.heap_runs().into_iter().enumerate() {
            labels.push((label::heap_count(list), runs.len() as i64));
            for (i, (at, len)) in runs.into_iter().enumerate() {
                labels.push((label::heap_run(list, i), (((at / PAGE) as i64) << 32) | (len / PAGE) as i64));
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
                labels.push((label::cancel_key(i + 1), s.cancel_key.map(|k| k as i64 + 1).unwrap_or(0)));
            }
        }
        self.leader.lock().map_err(|_| anyhow::anyhow!("addon lock poisoned"))?.set_image_labels(labels);
        let mut out = Vec::new();
        for (i, backend) in held.iter_mut().enumerate() {
            let path = snapshot::image_path(&self.durable_dir, &backend_image(i + 1));
            match backend.as_mut() {
                Some(inst) => match inst.dump_globals(deploy_id, cancel)? {
                    snapshot::DumpResult::Cancelled => return Ok(None),
                    snapshot::DumpResult::Bytes(bytes) => out.push((path, snapshot::Image::Bytes(bytes))),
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
    /// The leader still runs on the module's stack (an older image).
    leader_needs_stack: bool,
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
