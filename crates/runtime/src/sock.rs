//! The socket a normal program binds. The edge already accepted the connection.
//! The guest's `accept` receives that request as HTTP bytes, and the bytes it
//! writes back are the response. Outbound connections are classified by the
//! guest shim; this module runs the addon or fetch those bytes ask for.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::RecvTimeoutError;
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

use anyhow::{anyhow, bail, Result};
use lacho_addon_protocol::{decode_reply, encode_call, Call, Reply as AddonReply, Value};
use lacho_guest_io::abi;

use crate::ops::{self, OpEnv};

fn wake_guest_sleep() {
    wasmtime_wasi::p1::interrupt_clock_sleep();
}

const CLASS_POSTGRES: i32 = 1;
const CLASS_VALKEY: i32 = 2;
const CLASS_HTTP: i32 = 3;

struct Queued {
    id: u32,
    bytes: Vec<u8>,
    done: tokio::sync::oneshot::Sender<Result<Vec<u8>, String>>,
}

struct HubInner {
    queue: VecDeque<Queued>,
    inflight: HashMap<u32, tokio::sync::oneshot::Sender<Result<Vec<u8>, String>>>,
    dial: HashMap<u32, Outbound>,
    jobs: HashMap<u32, Job>,
    /// The running jobs that are timers: the guest waits for time to pass,
    /// which is rest, not work.
    timers: HashSet<u32>,
    /// An exchange finished. `wait` returns so the guest can pick it up.
    io_ready: bool,
    dump: DumpState,
    next_id: u32,
    closed: bool,
}

impl HubInner {
    /// Host work the guest still waits for. A timer is not work: the app
    /// sleeps with the timer in its image and starts it again, for the time
    /// left, when it wakes.
    fn working(&self) -> bool {
        self.jobs
            .iter()
            .any(|(id, job)| matches!(job, Job::Running) && !self.timers.contains(id))
    }
}

enum DumpState {
    Idle,
    Wanted,
    Ready(crate::snapshot::Image),
    Failed,
}

pub(crate) enum WaitKind {
    Closed,
    Ready,
    Dump,
}

/// How long the guest executor waits for host file or SQLite work before
/// the guest parks on it.
const FAST_JOB_WAIT: Duration = Duration::from_micros(250);

/// A read up to this size is done by the thread that asked for it. Larger
/// reads go to a worker, so a long copy never holds the guest executor.
const INLINE_READ_MAX: usize = 256 * 1024;

/// How long an idle image waits for the guest's threads to park. A thread
/// still busy then keeps the app awake; the ones already unwound rewind.
const THREAD_PARK_LIMIT: Duration = Duration::from_secs(2);

enum Job {
    Running,
    Done(Vec<u8>),
    Failed,
}

enum Outbound {
    Open,
    Running(Vec<u8>),
    Done { request: Vec<u8>, reply: Vec<u8> },
    Failed,
}

/// Result of a non-blocking exchange. The work runs on a host thread.
pub(crate) enum IoReply {
    Ready(Vec<u8>),
    Pending,
    Failed,
}

/// Shared by the guest thread, which blocks inside a host import, and the
/// request thread, which only touches this queue.
pub(crate) struct SockHub {
    inner: Mutex<HubInner>,
    cv: Condvar,
    /// Wakes futures parked in `wait_kind_async` / `wait_dial_async`.
    ready: tokio::sync::Notify,
    memory: AtomicU64,
    ops: Option<Arc<OpEnv>>,
    files: std::path::PathBuf,
    delay_ms: AtomicU64,
    /// Core `_start` guests dump from inside `wait`.
    core_snapshot: AtomicBool,
    /// The guest has called `wait` at least once: it is up and listening.
    reached_wait: AtomicBool,
    idle_dumped: AtomicBool,
    /// Threads the guest started (`wasi.thread-spawn`) that are still running.
    guest_threads: std::sync::atomic::AtomicUsize,
    /// Guest threads unwound into memory for an image, not yet rewound.
    parked_threads: std::sync::atomic::AtomicUsize,
    /// The guest's threads can unwind (an Asyncify build).
    threads_unwind: AtomicBool,
    /// When the current image was asked for.
    dump_asked: Mutex<Option<std::time::Instant>>,
    workers: crate::workers::Workers,
    file_ops: AtomicU64,
    sqlite_ops: AtomicU64,
    exchanges: AtomicU64,
    /// push, accept, respond. Splits queue wait from handler time.
    marks: Mutex<(Option<std::time::Instant>, Option<std::time::Instant>, Option<std::time::Instant>)>,
    /// Closed connections whose database session is not ended yet.
    hangups: Arc<std::sync::atomic::AtomicUsize>,
    clock: crate::clock::AppClock,
    /// The app's TLS connections out, by dial id.
    streams: Mutex<HashMap<u32, Arc<crate::tls_relay::Relay>>>,
}

const LABEL_CLOCK: &str = "clock_ns";
const LABEL_NEXT_ID: &str = "hub.next_id";

/// One closed connection on its way to the database.
struct Hangup(Arc<std::sync::atomic::AtomicUsize>);

impl Drop for Hangup {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

impl SockHub {
    pub(crate) fn new(ops: Option<Arc<OpEnv>>, files: std::path::PathBuf) -> Arc<Self> {
        Arc::new(Self {
            inner: Mutex::new(HubInner {
                queue: VecDeque::new(),
                inflight: HashMap::new(),
                dial: HashMap::new(),
                jobs: HashMap::new(),
                timers: HashSet::new(),
                io_ready: false,
                dump: DumpState::Idle,
                next_id: 0,
                closed: false,
            }),
            cv: Condvar::new(),
            ready: tokio::sync::Notify::new(),
            memory: AtomicU64::new(0),
            ops,
            files,
            delay_ms: AtomicU64::new(0),
            core_snapshot: AtomicBool::new(false),
            reached_wait: AtomicBool::new(false),
            idle_dumped: AtomicBool::new(false),
            guest_threads: std::sync::atomic::AtomicUsize::new(0),
            parked_threads: std::sync::atomic::AtomicUsize::new(0),
            threads_unwind: AtomicBool::new(false),
            dump_asked: Mutex::new(None),
            workers: crate::workers::Workers::shared(),
            file_ops: AtomicU64::new(0),
            sqlite_ops: AtomicU64::new(0),
            exchanges: AtomicU64::new(0),
            marks: Mutex::new((None, None, None)),
            hangups: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            clock: crate::clock::AppClock::new(),
            streams: Mutex::new(HashMap::new()),
        })
    }

    pub(crate) fn enable_core_snapshot(&self) {
        self.core_snapshot.store(true, Ordering::Release);
    }

    /// Wait until the guest first parks in `wait` (booted and listening),
    /// it stops, or `timeout` passes. `true` when it reached `wait`.
    pub(crate) fn wait_until_listening(&self, timeout: Duration) -> bool {
        let deadline = std::time::Instant::now() + timeout;
        let mut g = self.inner.lock().expect("socket hub poisoned");
        loop {
            if self.reached_wait.load(Ordering::Acquire) {
                return true;
            }
            let now = std::time::Instant::now();
            if g.closed || now >= deadline {
                return false;
            }
            g = self
                .cv
                .wait_timeout(g, (deadline - now).min(Duration::from_millis(20)))
                .expect("socket hub poisoned")
                .0;
        }
    }

    pub(crate) fn thread_started(&self) {
        self.guest_threads.fetch_add(1, Ordering::AcqRel);
    }

    pub(crate) fn thread_stopped(&self) {
        self.guest_threads.fetch_sub(1, Ordering::AcqRel);
        self.wake_waiters();
    }

    pub(crate) fn live_threads(&self) -> usize {
        self.guest_threads.load(Ordering::Acquire)
    }

    pub(crate) fn set_threads_unwind(&self, yes: bool) {
        self.threads_unwind.store(yes, Ordering::Release);
    }

    pub(crate) fn add_parked(&self, n: usize) {
        self.parked_threads.fetch_add(n, Ordering::AcqRel);
        self.wake_waiters();
    }

    pub(crate) fn take_parked(&self, n: usize) {
        self.parked_threads.fetch_sub(n, Ordering::AcqRel);
    }

    pub(crate) fn parked_threads(&self) -> usize {
        self.parked_threads.load(Ordering::Acquire)
    }

    /// A guest thread parked on a futex should unwind now: an image is wanted.
    pub(crate) fn thread_should_park(&self) -> bool {
        self.threads_unwind.load(Ordering::Acquire) && self.wants_dump()
    }

    /// While an image waits for the guest's threads to unwind. `None` when it
    /// can go ahead, `Some(true)` to keep waiting, `Some(false)` to give up.
    fn threads_hold_dump(&self) -> Option<bool> {
        if self.live_threads() == 0 {
            return None;
        }
        if !self.threads_unwind.load(Ordering::Acquire) {
            return Some(false);
        }
        let asked = *self.dump_asked.lock().expect("dump time poisoned");
        Some(asked.is_none_or(|t| t.elapsed() < THREAD_PARK_LIMIT))
    }

    /// Block this (guest) thread until job `id` is no longer running or the
    /// app stops. Only a guest thread other than the main one calls this: it
    /// has no other work to run meanwhile.
    pub(crate) fn wait_job(&self, id: u32) {
        let mut g = self.inner.lock().expect("socket hub poisoned");
        while matches!(g.jobs.get(&id), Some(Job::Running)) && !g.closed {
            g = self.cv.wait(g).expect("socket hub poisoned");
        }
    }

    fn note_wait(&self) {
        if !self.reached_wait.swap(true, Ordering::AcqRel) {
            self.wake_waiters();
        }
    }

    pub(crate) fn core_snapshot(&self) -> bool {
        self.core_snapshot.load(Ordering::Acquire)
    }

    pub(crate) fn took_idle_dump(&self) -> bool {
        self.idle_dumped.load(Ordering::Acquire)
    }

    pub(crate) fn wants_dump(&self) -> bool {
        matches!(
            self.inner.lock().expect("socket hub poisoned").dump,
            DumpState::Wanted
        )
    }

    fn wake_waiters(&self) {
        self.cv.notify_all();
        self.ready.notify_waiters();
    }

    pub(crate) fn request_dump(&self) {
        let mut g = self.inner.lock().expect("socket hub poisoned");
        if matches!(g.dump, DumpState::Idle) {
            g.dump = DumpState::Wanted;
            *self.dump_asked.lock().expect("dump time poisoned") = Some(std::time::Instant::now());
        }
        drop(g);
        self.wake_waiters();
        wake_guest_sleep();
    }

    pub(crate) fn recv_dump(&self, cancel: &std::sync::atomic::AtomicBool) -> Option<crate::snapshot::Image> {
        let mut g = self.inner.lock().expect("socket hub poisoned");
        let start = std::time::Instant::now();
        loop {
            if cancel.load(Ordering::Acquire) {
                g.dump = DumpState::Failed;
                drop(g);
                // Unwound guest threads rewind from the guest's `wait`.
                self.wake_waiters();
                return None;
            }
            match std::mem::replace(&mut g.dump, DumpState::Idle) {
                DumpState::Ready(bytes) => {
                    self.idle_dumped.store(true, Ordering::Release);
                    return Some(bytes);
                }
                DumpState::Failed => return None,
                other => g.dump = other,
            }
            if start.elapsed() > Duration::from_secs(30) {
                g.dump = DumpState::Failed;
                return None;
            }
            let (next, _) = self
                .cv
                .wait_timeout(g, Duration::from_millis(50))
                .expect("socket hub poisoned");
            g = next;
        }
    }

    pub(crate) fn finish_dump(&self, bytes: crate::snapshot::Image) {
        let mut g = self.inner.lock().expect("socket hub poisoned");
        g.dump = DumpState::Ready(bytes);
        drop(g);
        self.wake_waiters();
    }

    pub(crate) fn fail_dump(&self) {
        let mut g = self.inner.lock().expect("socket hub poisoned");
        g.dump = DumpState::Failed;
        drop(g);
        self.wake_waiters();
    }

    pub(crate) fn set_delay(&self, delay: Duration) {
        let ms = delay.as_millis() as u64;
        self.delay_ms.store(ms, Ordering::Relaxed);
    }

    fn delay(&self) -> Duration {
        Duration::from_millis(self.delay_ms.load(Ordering::Relaxed))
    }

    /// Start sqlite on `lacho-io` and return a job id. The guest must park
    /// on `RegisterIo`, not `wait`, so the poller can accept other requests.
    pub(crate) fn sqlite_call(self: &Arc<Self>, sql: &[u8], params: &[u8]) -> SqliteCall {
        match self.sqlite_start(sql, params) {
            Ok(id) => match self.poll_job(id, None) {
                PollJob::Ready(bytes) => SqliteCall::Ready(bytes),
                PollJob::Pending | PollJob::Need(_) => SqliteCall::Pending(id),
                PollJob::Failed => SqliteCall::Failed,
            },
            Err(()) => SqliteCall::Failed,
        }
    }

    /// Run the query on a worker (the addon store is synchronous and never
    /// entered from the guest's executor) and give its reply a moment. A
    /// quick query is answered here. A slow one stays a job: the guest gets
    /// its id and parks on it, free to serve its other requests meanwhile.
    pub(crate) async fn sqlite_off_executor(
        self: &Arc<Self>,
        sql: Vec<u8>,
        params: Vec<u8>,
    ) -> SqliteCall {
        self.sqlite_ops.fetch_add(1, Ordering::Relaxed);
        let Ok(id) = self.new_job() else {
            return SqliteCall::Failed;
        };
        self.dispatch_job(id, self.delay(), self.sqlite_work(sql, params));
        let deadline = std::time::Instant::now() + FAST_JOB_WAIT;
        loop {
            match self.poll_job(id, None) {
                PollJob::Ready(bytes) => return SqliteCall::Ready(bytes),
                PollJob::Failed => return SqliteCall::Failed,
                PollJob::Pending | PollJob::Need(_) => {}
            }
            if std::time::Instant::now() >= deadline {
                return SqliteCall::Pending(id);
            }
            // Other guests on this executor run while the reply is awaited.
            tokio::task::yield_now().await;
        }
    }

    /// The work of one statement, for a worker thread.
    fn sqlite_work(
        &self,
        sql: Vec<u8>,
        params: Vec<u8>,
    ) -> impl FnOnce() -> Result<Vec<u8>, anyhow::Error> + Send + 'static {
        let ops = self.ops.clone();
        move || {
            let Some(ops) = ops else {
                return Ok(error_frame("sqlite is not attached"));
            };
            match crate::sqlite_door::exec(&ops, &sql, &params) {
                Ok(frame) => Ok(frame),
                Err(err) => Ok(error_frame(&err.to_string())),
            }
        }
    }

    pub(crate) fn op_counts(&self) -> (u64, u64, u64) {
        (
            self.file_ops.load(Ordering::Relaxed),
            self.sqlite_ops.load(Ordering::Relaxed),
            self.exchanges.load(Ordering::Relaxed),
        )
    }

    /// Starts the query on `lacho-io` and returns a job id. The guest polls it.
    pub(crate) fn sqlite_start(self: &Arc<Self>, sql: &[u8], params: &[u8]) -> Result<u32, ()> {
        self.sqlite_ops.fetch_add(1, Ordering::Relaxed);
        self.start_job(self.delay(), self.sqlite_work(sql.to_vec(), params.to_vec()))
    }

    /// Starts a file operation: on the shared worker pool, or right here for
    /// one that is over sooner than a worker could be woken.
    /// `op` is 1 read, 2 write, 3 pread, 4 pwrite, 5 stat, 6 list, 7 rename, 8 remove, 9 rmdir.
    /// The import returns immediately. The guest parks on `RegisterIo`.
    pub(crate) fn file_start(
        self: &Arc<Self>,
        op: i32,
        path: &[u8],
        offset: i64,
        input: &[u8],
        read_len: usize,
    ) -> Result<u32, ()> {
        let allow_root = matches!(op, 5 | 6);
        let dest = guest_file(&self.files, path, allow_root).map_err(|_| ())?;
        let other = if op == 7 {
            Some(guest_file(&self.files, input, false).map_err(|_| ())?)
        } else {
            None
        };
        let input = if op == 7 { Vec::new() } else { input.to_vec() };
        let read_len = read_len.min(8 * 1024 * 1024);
        self.file_ops.fetch_add(1, Ordering::Relaxed);
        let delay = self.delay();
        let small_read = matches!(op, 1 | 3) && read_len <= INLINE_READ_MAX;
        if (op == 5 || small_read) && delay.is_zero() {
            // A stat or a small read of a local file takes microseconds, less
            // than handing it to a worker and waiting for the answer (two
            // thread wake-ups, which a busy host stretches to milliseconds):
            // answer it here.
            let id = self.new_job()?;
            self.finish_job(id, file_work(op, &dest, None, offset, &input, read_len));
            return Ok(id);
        }
        self.start_job(delay, move || {
            file_work(op, &dest, other.as_deref(), offset, &input, read_len)
        })
    }

    /// A sleep that finishes on the timer wheel and wakes the guest through the job queue.
    pub(crate) fn timer_start(self: &Arc<Self>, ms: u64) -> Result<u32, ()> {
        let ms = ms.min(24 * 60 * 60 * 1000);
        let id = self.start_job(Duration::from_millis(ms), || Ok(Vec::new()))?;
        self.inner.lock().expect("socket hub poisoned").timers.insert(id);
        Ok(id)
    }

    fn start_job(
        self: &Arc<Self>,
        delay: Duration,
        work: impl FnOnce() -> Result<Vec<u8>, anyhow::Error> + Send + 'static,
    ) -> Result<u32, ()> {
        let id = self.new_job()?;
        if delay.is_zero() && tokio::runtime::Handle::try_current().is_err() {
            // Off the guest executor this is a direct call. On the executor
            // the same work is queued so the guest future can yield.
            self.finish_job(id, work());
        } else {
            self.dispatch_job(id, delay, work);
            if delay.is_zero() {
                // A page-cache read or a small query is done in microseconds.
                // Waiting that long lets the guest's first poll take the reply
                // instead of parking and waking for it. Slower work stays queued
                // and the guest parks as before; the executor waits at most this.
                self.wait_job_briefly(id, FAST_JOB_WAIT);
            }
        }
        Ok(id)
    }

    /// A new running job's id.
    fn new_job(&self) -> Result<u32, ()> {
        let mut g = self.inner.lock().expect("socket hub poisoned");
        if g.closed {
            return Err(());
        }
        g.next_id = g.next_id.wrapping_add(1).max(1);
        let id = g.next_id;
        g.jobs.insert(id, Job::Running);
        Ok(id)
    }

    /// Run job `id`'s work on a worker thread, after `delay`.
    fn dispatch_job(
        self: &Arc<Self>,
        id: u32,
        delay: Duration,
        work: impl FnOnce() -> Result<Vec<u8>, anyhow::Error> + Send + 'static,
    ) {
        let hub = Arc::clone(self);
        let job = Box::new(move || hub.finish_job(id, work()));
        if delay.is_zero() {
            self.workers.spawn(job);
        } else {
            self.workers.after(delay, job);
        }
    }

    /// Wait up to `budget` for job `id` to finish. Returns either way.
    fn wait_job_briefly(&self, id: u32, budget: Duration) {
        let deadline = std::time::Instant::now() + budget;
        let mut g = self.inner.lock().expect("socket hub poisoned");
        while matches!(g.jobs.get(&id), Some(Job::Running)) && !g.closed {
            let now = std::time::Instant::now();
            if now >= deadline {
                return;
            }
            g = self
                .cv
                .wait_timeout(g, deadline - now)
                .expect("socket hub poisoned")
                .0;
        }
    }

    fn finish_job(&self, id: u32, result: Result<Vec<u8>, anyhow::Error>) {
        let mut g = self.inner.lock().expect("socket hub poisoned");
        if !matches!(g.jobs.get(&id), Some(Job::Running)) {
            return;
        }
        g.jobs.insert(
            id,
            match result {
                Ok(bytes) => Job::Done(bytes),
                Err(_) => Job::Failed,
            },
        );
        g.io_ready = true;
        drop(g);
        self.wake_waiters();
        wake_guest_sleep();
    }

    /// The guest no longer waits for job `id` (a timer whose future was
    /// dropped): its result is not kept, and finishing wakes nobody.
    pub(crate) fn drop_job(&self, id: u32) {
        let mut g = self.inner.lock().expect("socket hub poisoned");
        g.jobs.remove(&id);
        g.timers.remove(&id);
    }

    /// Job `id` has not finished.
    pub(crate) fn job_running(&self, id: u32) -> bool {
        matches!(
            self.inner.lock().expect("socket hub poisoned").jobs.get(&id),
            Some(Job::Running)
        )
    }

    /// `cap` is the guest buffer. A finished job that does not fit stays queued.
    pub(crate) fn poll_job(&self, id: u32, cap: Option<usize>) -> PollJob {
        let mut g = self.inner.lock().expect("socket hub poisoned");
        match g.jobs.get(&id) {
            Some(Job::Running) => PollJob::Pending,
            Some(Job::Failed) => {
                g.jobs.remove(&id);
                g.timers.remove(&id);
                PollJob::Failed
            }
            Some(Job::Done(bytes)) => {
                if cap.is_some_and(|limit| bytes.len() > limit) {
                    PollJob::Need(bytes.len())
                } else {
                    let bytes = bytes.clone();
                    g.jobs.remove(&id);
                    g.timers.remove(&id);
                    PollJob::Ready(bytes)
                }
            }
            None => PollJob::Failed,
        }
    }

    /// What an image has to carry of the hub: the app's clock reading, and
    /// the last id given out. Connections and timers in the image keep their
    /// ids, so the ids given after the wake must go on after them.
    pub(crate) fn write_labels(&self, meta: &mut crate::snapshot::SnapshotMeta) {
        meta.set_label(LABEL_CLOCK, self.clock.now().min(i64::MAX as u64) as i64);
        let next = self.inner.lock().expect("socket hub poisoned").next_id;
        meta.set_label(LABEL_NEXT_ID, next as i64);
    }

    pub(crate) fn read_labels(&self, meta: &crate::snapshot::SnapshotMeta) {
        if let Some(reading) = meta.label(LABEL_CLOCK) {
            self.clock.resume_at(reading.max(0) as u64);
        }
        if let Some(next) = meta.label(LABEL_NEXT_ID) {
            let mut g = self.inner.lock().expect("socket hub poisoned");
            g.next_id = g.next_id.max(next.clamp(0, u32::MAX as i64) as u32);
        }
    }

    /// The clock this app's programs read.
    pub(crate) fn clock(&self) -> crate::clock::AppClock {
        self.clock.clone()
    }

    pub(crate) fn memory_bytes(&self) -> u64 {
        self.memory.load(Ordering::Relaxed)
    }

    pub(crate) fn busy(&self) -> bool {
        let g = self.inner.lock().expect("socket hub poisoned");
        !g.queue.is_empty()
            || !g.inflight.is_empty()
            || g.working()
            || g.dial
                .values()
                .any(|d| matches!(d, Outbound::Running(_)))
            || self.hangups.load(Ordering::Acquire) > 0
    }

    pub(crate) fn set_memory(&self, bytes: u64) {
        self.memory.store(bytes, Ordering::Relaxed);
    }

    /// Queue one request. The receiver completes when the guest finishes the response.
    pub(crate) fn push(
        &self,
        bytes: Vec<u8>,
    ) -> Result<tokio::sync::oneshot::Receiver<Result<Vec<u8>, String>>> {
        let (done, rx) = tokio::sync::oneshot::channel();
        let mut g = self.inner.lock().expect("socket hub poisoned");
        if g.closed {
            bail!("app stopped");
        }
        g.next_id = g.next_id.wrapping_add(1).max(1);
        let id = g.next_id;
        g.queue.push_back(Queued { id, bytes, done });
        drop(g);
        *self.marks.lock().expect("marks poisoned") = (Some(std::time::Instant::now()), None, None);
        wasmtime_wasi::p1::set_request_queued(true);
        self.wake_waiters();
        wake_guest_sleep();
        Ok(rx)
    }

    /// A WASI stream finished on the blocking pool. `wait` returns so the guest
    /// can poll it and run whatever else is ready.
    pub(crate) fn poke(&self) {
        let mut g = self.inner.lock().expect("socket hub poisoned");
        g.io_ready = true;
        drop(g);
        self.wake_waiters();
        wake_guest_sleep();
    }

    /// Block until a request is queued or the app stops. `true` when there is work.
    #[cfg(test)]
    pub(crate) fn wait(&self) -> bool {
        matches!(self.wait_kind(), WaitKind::Ready)
    }

    pub(crate) fn wait_kind(&self) -> WaitKind {
        self.note_wait();
        let mut g = self.inner.lock().expect("socket hub poisoned");
        loop {
            let dump = matches!(g.dump, DumpState::Wanted);
            let jobs = g.working();
            let dials = g
                .dial
                .values()
                .any(|d| matches!(d, Outbound::Running(_)));
            // Guest threads unwind into memory first; the image waits.
            let hold = if dump { self.threads_hold_dump() } else { None };
            if dump && g.queue.is_empty() && !jobs && !dials && hold.is_none() && !g.closed {
                return WaitKind::Dump;
            }
            if dump && (!g.queue.is_empty() || hold == Some(false)) {
                g.dump = DumpState::Failed;
                self.wake_waiters();
                continue;
            }
            if !dump && self.parked_threads() > 0 && !g.closed {
                // An image gave up after threads unwound: rewind them.
                return WaitKind::Ready;
            }
            if hold == Some(true) {
                g = self.cv.wait_timeout(g, Duration::from_millis(50)).expect("socket hub poisoned").0;
                continue;
            }
            // `io_ready` is set when a job or exchange finishes. Leftover
            // Done jobs must not keep wait() returning — that busy-loops
            // the one wasm thread and starves accept.
            if !g.queue.is_empty() || g.closed || g.io_ready {
                g.io_ready = false;
                return if g.closed {
                    WaitKind::Closed
                } else {
                    WaitKind::Ready
                };
            }
            g = self.cv.wait(g).expect("socket hub poisoned");
        }
    }

    /// Same as [`Self::wait_kind`], but the guest future yields instead of parking a thread.
    pub(crate) async fn wait_kind_async(&self) -> WaitKind {
        self.note_wait();
        loop {
            let notified = self.ready.notified();
            tokio::pin!(notified);
            // Threads still unwinding for an image: look again shortly.
            let mut poll_soon = false;
            {
                let mut g = self.inner.lock().expect("socket hub poisoned");
                let dump = matches!(g.dump, DumpState::Wanted);
                let jobs = g.working();
                let dials = g
                    .dial
                    .values()
                    .any(|d| matches!(d, Outbound::Running(_)));
                let hold = if dump { self.threads_hold_dump() } else { None };
                if dump && g.queue.is_empty() && !jobs && !dials && hold.is_none() && !g.closed {
                    return WaitKind::Dump;
                }
                if !dump && self.parked_threads() > 0 && !g.closed {
                    return WaitKind::Ready;
                }
                if dump && (!g.queue.is_empty() || hold == Some(false)) {
                    g.dump = DumpState::Failed;
                    drop(g);
                    self.wake_waiters();
                    continue;
                }
                if hold == Some(true) {
                    poll_soon = true;
                } else if !g.queue.is_empty() || g.closed || g.io_ready {
                    g.io_ready = false;
                    return if g.closed {
                        WaitKind::Closed
                    } else {
                        WaitKind::Ready
                    };
                }
            }
            if poll_soon {
                let _ = tokio::time::timeout(Duration::from_millis(50), notified).await;
            } else {
                notified.await;
            }
        }
    }

    /// Copy the next request into `out` when it fits. `None` when nothing is queued.
    /// `Some(None)` when `out` is too small; the needed length is returned via the error size.
    pub(crate) fn take(&self, cap: usize) -> Take {
        let mut g = self.inner.lock().expect("socket hub poisoned");
        if g.closed {
            return Take::Closed;
        }
        let Some(front) = g.queue.front() else {
            return Take::Empty;
        };
        if front.bytes.len() > cap {
            return Take::Need(front.bytes.len());
        }
        let item = g.queue.pop_front().expect("front");
        let id = item.id;
        let bytes = item.bytes;
        g.inflight.insert(id, item.done);
        let queued = !g.queue.is_empty();
        drop(g);
        wasmtime_wasi::p1::set_request_queued(queued);
        self.marks.lock().expect("marks poisoned").1 = Some(std::time::Instant::now());
        return Take::Ready { id, bytes };
    }

    pub(crate) fn respond(&self, id: u32, bytes: Vec<u8>) {
        let done = self
            .inner
            .lock()
            .expect("socket hub poisoned")
            .inflight
            .remove(&id);
        if let Some(done) = done {
            self.marks.lock().expect("marks poisoned").2 = Some(std::time::Instant::now());
            let _ = done.send(Ok(bytes));
        }
    }

    /// Milliseconds from queue to accept, and from accept to respond.
    pub(crate) fn spans_ms(&self) -> (u128, u128) {
        let (push, accept, respond) = *self.marks.lock().expect("marks poisoned");
        let wait = match (push, accept) {
            (Some(a), Some(b)) => b.saturating_duration_since(a).as_millis(),
            _ => 0,
        };
        let handler = match (accept, respond) {
            (Some(a), Some(b)) => b.saturating_duration_since(a).as_millis(),
            _ => 0,
        };
        (wait, handler)
    }

    pub(crate) fn dial(&self) -> Result<u32> {
        let mut g = self.inner.lock().expect("socket hub poisoned");
        if g.closed {
            bail!("app stopped");
        }
        g.next_id = g.next_id.wrapping_add(1).max(1);
        let id = g.next_id;
        g.dial.insert(id, Outbound::Open);
        Ok(id)
    }

    /// The guest closed outbound connection `id`. A database that keeps a
    /// session per connection ends it, on a host thread.
    pub(crate) fn hang_up(self: &Arc<Self>, id: u32) {
        self.inner.lock().expect("socket hub poisoned").dial.remove(&id);
        if let Some(relay) = self.streams.lock().expect("streams poisoned").remove(&id) {
            relay.close();
            return;
        }
        if let Some(ops) = self.ops.clone() {
            // The app is busy until the session is ended: an image taken
            // before that would hold a session nobody owns.
            self.hangups.fetch_add(1, Ordering::AcqRel);
            let pending = Hangup(Arc::clone(&self.hangups));
            self.workers.spawn(Box::new(move || {
                ops.addons.hang_up(id);
                drop(pending);
            }));
        }
    }

    /// Start the addon or fetch on a host thread and return.
    /// A later call with the same bytes collects the reply.
    pub(crate) fn exchange(self: &Arc<Self>, id: u32, class: i32, request: &[u8]) -> IoReply {
        {
            let mut g = self.inner.lock().expect("socket hub poisoned");
            if g.closed {
                return IoReply::Failed;
            }
            match g.dial.get(&id) {
                // The guest polls by repeating the same bytes. Delivering the
                // reply consumes it, so the next message on this dial — even
                // the same bytes — runs again.
                Some(Outbound::Done {
                    request: prev,
                    reply,
                }) if prev.as_slice() == request => {
                    let reply = reply.clone();
                    g.dial.insert(id, Outbound::Open);
                    return IoReply::Ready(reply);
                }
                Some(Outbound::Running(prev)) if prev.as_slice() == request => {
                    return IoReply::Pending;
                }
                Some(Outbound::Running(_)) => return IoReply::Pending,
                Some(Outbound::Failed) => return IoReply::Failed,
                _ => {}
            }
            g.dial.insert(id, Outbound::Running(request.to_vec()));
        }
        self.exchanges.fetch_add(1, Ordering::Relaxed);
        let hub = Arc::clone(self);
        let owned = request.to_vec();
        self.workers
            .spawn(Box::new(move || hub.finish_exchange(id, class, owned)));
        IoReply::Pending
    }

    /// Block until `id`'s exchange has finished. `false` when the app has stopped.
    pub(crate) fn wait_dial(&self, id: u32) -> bool {
        let mut g = self.inner.lock().expect("socket hub poisoned");
        loop {
            if g.closed {
                return false;
            }
            match g.dial.get(&id) {
                Some(Outbound::Running(_)) => g = self.cv.wait(g).expect("socket hub poisoned"),
                _ => return true,
            }
        }
    }

    pub(crate) async fn wait_dial_async(&self, id: u32) -> bool {
        loop {
            let notified = self.ready.notified();
            tokio::pin!(notified);
            {
                let g = self.inner.lock().expect("socket hub poisoned");
                if g.closed {
                    return false;
                }
                if !matches!(g.dial.get(&id), Some(Outbound::Running(_))) {
                    return true;
                }
            }
            notified.await;
        }
    }

    fn finish_exchange(self: Arc<Self>, id: u32, class: i32, request: Vec<u8>) {
        let result = match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            match self.ops.as_ref() {
                Some(ops) => dispatch(ops, class, id, &request),
                None => Err(anyhow!("this guest has no host calls")),
            }
        })) {
            Ok(result) => result,
            Err(_) => Err(anyhow!("exchange panicked")),
        };
        self.store_exchange(id, request, result);
    }

    fn store_exchange(&self, id: u32, request: Vec<u8>, result: Result<Vec<u8>>) {
        let mut g = self.inner.lock().expect("socket hub poisoned");
        if !matches!(g.dial.get(&id), Some(Outbound::Running(_))) {
            return;
        }
        g.dial.insert(
            id,
            match result {
                Ok(reply) => Outbound::Done { request, reply },
                Err(e) => {
                    tracing::info!("outbound connection failed: {e:#}");
                    Outbound::Failed
                }
            },
        );
        g.io_ready = true;
        drop(g);
        self.wake_waiters();
    }

    pub(crate) fn closed(&self) -> bool {
        self.inner.lock().expect("socket hub poisoned").closed
    }

    /// Guest run time, to the app's usage.
    pub(crate) fn add_cpu(&self, ns: u64) {
        if let Some(ops) = &self.ops {
            if let Some(orgs) = &ops.fetch.orgs {
                orgs.add_cpu(&ops.app_id, ns);
            }
        }
    }

    pub(crate) fn shutdown(&self) {
        let mut g = self.inner.lock().expect("socket hub poisoned");
        if g.closed {
            return;
        }
        g.closed = true;
        for item in g.queue.drain(..) {
            let _ = item.done.send(Err("app stopped".into()));
        }
        for (_, done) in g.inflight.drain() {
            let _ = done.send(Err("app stopped".into()));
        }
        g.dial.clear();
        g.jobs.clear();
        drop(g);
        for (_, relay) in self.streams.lock().expect("streams poisoned").drain() {
            relay.close();
        }
        self.wake_waiters();
    }

    /// Send `bytes` on TLS connection `id`. The first bytes are its
    /// ClientHello: the server it names, at `port`, is admitted by egress
    /// and connected to on a host thread. `false` when refused or failed;
    /// the app's logs say why.
    pub(crate) fn stream_write(self: &Arc<Self>, id: u32, port: u16, bytes: &[u8]) -> bool {
        if self.closed() {
            return false;
        }
        if let Some(relay) = self.streams.lock().expect("streams poisoned").get(&id) {
            return relay.send(bytes);
        }
        let Some(ops) = self.ops.as_ref() else {
            return false;
        };
        let ctx = &ops.fetch;
        let refuse = |why: String| {
            let line = format!("{} TLS connection refused: {why}", ctx.app_id);
            tracing::info!("{line}");
            if !ctx.durable_dir.as_os_str().is_empty() {
                let _ = crate::app_logs::append(&ctx.durable_dir, "error", "host", &line);
            }
            false
        };
        let Some(server) = crate::tls_relay::server_name(bytes) else {
            return refuse("its ClientHello names no server (SNI)".into());
        };
        // The app named no port (it resolved a name): TLS's own.
        let port = if port == 0 { 443 } else { port };
        let target = match ctx.gate.admit_stream(ctx, &server, port) {
            Ok(target) => target,
            Err(e) => return refuse(format!("{server}:{port}: {e:#}")),
        };
        let hub = Arc::downgrade(self);
        let wake: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
            if let Some(hub) = hub.upgrade() {
                hub.inner.lock().expect("socket hub poisoned").io_ready = true;
                hub.wake_waiters();
            }
        });
        let relay = crate::tls_relay::Relay::open(target, ctx.clone(), server, wake);
        let sent = relay.send(bytes);
        self.streams.lock().expect("streams poisoned").insert(id, relay);
        sent
    }

    /// Up to `cap` bytes the server sent on TLS connection `id`.
    pub(crate) fn stream_read(&self, id: u32, cap: usize) -> crate::tls_relay::StreamRead {
        match self.streams.lock().expect("streams poisoned").get(&id) {
            Some(relay) => relay.read(cap),
            // Not open here: the app woke from an image taken while it was.
            None => crate::tls_relay::StreamRead::Failed,
        }
    }

    /// Wait for the guest's reply on the calling thread: it parks until the
    /// reply or the deadline, and the reply's sender unparks it.
    pub(crate) fn recv(
        rx: tokio::sync::oneshot::Receiver<Result<Vec<u8>, String>>,
        timeout: Duration,
    ) -> Result<Vec<u8>, RecvTimeoutError> {
        use std::future::Future;
        use std::task::{Context, Poll, Wake, Waker};

        struct Unpark(std::thread::Thread);
        impl Wake for Unpark {
            fn wake(self: Arc<Self>) {
                self.0.unpark();
            }
        }
        let waker = Waker::from(Arc::new(Unpark(std::thread::current())));
        let mut cx = Context::from_waker(&waker);
        let deadline = std::time::Instant::now() + timeout;
        let mut rx = std::pin::pin!(rx);
        loop {
            match rx.as_mut().poll(&mut cx) {
                Poll::Ready(Ok(Ok(bytes))) => return Ok(bytes),
                Poll::Ready(_) => return Err(RecvTimeoutError::Disconnected),
                Poll::Pending => {}
            }
            let now = std::time::Instant::now();
            if now >= deadline {
                return Err(RecvTimeoutError::Timeout);
            }
            std::thread::park_timeout(deadline - now);
        }
    }

    pub(crate) async fn recv_async(
        rx: tokio::sync::oneshot::Receiver<Result<Vec<u8>, String>>,
        timeout: Duration,
    ) -> Result<Vec<u8>, RecvTimeoutError> {
        match tokio::time::timeout(timeout, rx).await {
            Ok(Ok(Ok(bytes))) => Ok(bytes),
            Ok(Ok(Err(_))) | Ok(Err(_)) => Err(RecvTimeoutError::Disconnected),
            Err(_) => Err(RecvTimeoutError::Timeout),
        }
    }
}

fn error_frame(message: &str) -> Vec<u8> {
    let mut out = vec![1];
    out.extend_from_slice(&(message.len() as u32).to_le_bytes());
    out.extend_from_slice(message.as_bytes());
    out
}

#[derive(Debug)]
pub(crate) enum PollJob {
    Pending,
    Failed,
    Ready(Vec<u8>),
    Need(usize),
}

#[derive(Debug)]
pub(crate) enum SqliteCall {
    #[allow(dead_code)]
    Ready(Vec<u8>),
    Pending(u32),
    Failed,
}

fn guest_file(
    root: &std::path::Path,
    raw: &[u8],
    allow_root: bool,
) -> Result<std::path::PathBuf, String> {
    let text = std::str::from_utf8(raw).map_err(|_| "path is not utf-8".to_string())?;
    let text = if text == "/data" || text == "/data/" || text == "." || text == "./" {
        ""
    } else {
        text.trim_start_matches("/data/").trim_start_matches('/')
    };
    if text.is_empty() {
        if allow_root {
            return Ok(root.to_path_buf());
        }
        return Err("path is outside the app files".into());
    }
    if text.split('/').any(|part| part == ".." || part.is_empty()) {
        return Err("path is outside the app files".into());
    }
    Ok(root.join(text))
}

fn file_work(
    op: i32,
    dest: &std::path::Path,
    other: Option<&std::path::Path>,
    offset: i64,
    input: &[u8],
    read_len: usize,
) -> Result<Vec<u8>, anyhow::Error> {
    use std::io::{Read, Seek, SeekFrom, Write};
    match op {
        1 | 3 => {
            let mut file = std::fs::File::open(dest)?;
            if offset > 0 {
                file.seek(SeekFrom::Start(offset as u64))?;
            }
            // Filled up to `read_len` unless the file ends first, so a guest
            // can take a short read as end of file.
            let mut buf = Vec::with_capacity(read_len);
            file.take(read_len as u64).read_to_end(&mut buf)?;
            Ok(buf)
        }
        2 | 4 => {
            if let Some(parent) = dest.parent() {
                std::fs::create_dir_all(parent)?;
            }
            let mut file = std::fs::OpenOptions::new()
                .create(true)
                .write(true)
                .read(true)
                .open(dest)?;
            file.seek(SeekFrom::Start(offset.max(0) as u64))?;
            file.write_all(input)?;
            Ok(Vec::new())
        }
        5 => Ok(stat_bytes(dest)?),
        6 => Ok(list_bytes(dest)?),
        7 => {
            let Some(to) = other else {
                return Err(anyhow::anyhow!("rename needs a destination"));
            };
            if let Some(parent) = to.parent() {
                std::fs::create_dir_all(parent)?;
            }
            std::fs::rename(dest, to)?;
            Ok(Vec::new())
        }
        8 => {
            std::fs::remove_file(dest)?;
            Ok(Vec::new())
        }
        9 => {
            std::fs::remove_dir(dest)?;
            Ok(Vec::new())
        }
        _ => Err(anyhow::anyhow!("unknown file op")),
    }
}

fn stat_bytes(dest: &std::path::Path) -> Result<Vec<u8>, anyhow::Error> {
    let meta = std::fs::metadata(dest)?;
    let kind = if meta.is_dir() { 2u8 } else { 1u8 };
    let mtime = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    let mut out = vec![kind];
    out.extend_from_slice(&meta.len().to_le_bytes());
    out.extend_from_slice(&mtime.to_le_bytes());
    Ok(out)
}

fn list_bytes(dest: &std::path::Path) -> Result<Vec<u8>, anyhow::Error> {
    let mut out = Vec::new();
    for ent in std::fs::read_dir(dest)? {
        let ent = ent?;
        let name = ent.file_name();
        let name = name.to_string_lossy();
        let bytes = name.as_bytes();
        if bytes.len() > u16::MAX as usize {
            continue;
        }
        out.extend_from_slice(&(bytes.len() as u16).to_le_bytes());
        out.extend_from_slice(bytes);
        let kind = if ent.file_type().map(|t| t.is_dir()).unwrap_or(false) {
            2u8
        } else {
            1u8
        };
        out.push(kind);
    }
    Ok(out)
}

pub(crate) enum Take {
    Ready { id: u32, bytes: Vec<u8> },
    Empty,
    Need(usize),
    Closed,
}

fn dispatch(ops: &OpEnv, class: i32, id: u32, request: &[u8]) -> Result<Vec<u8>> {
    match class {
        // Postgres keeps a session per connection: it is told which one.
        CLASS_POSTGRES => addon_wire(ops, "postgres", Some(id), request),
        CLASS_VALKEY => addon_wire(ops, "valkey", None, request),
        CLASS_HTTP => http_exchange(ops, request),
        _ => bail!("unrecognized connection"),
    }
}

fn addon_wire(ops: &OpEnv, kind: &str, conn: Option<u32>, bytes: &[u8]) -> Result<Vec<u8>> {
    let mut args = vec![("bytes".into(), Value::Bytes(bytes.to_vec()))];
    if let Some(conn) = conn {
        args.push(("conn".into(), Value::Integer(conn as i64)));
    }
    let packet = encode_call(&Call {
        method: "wire".into(),
        args: Value::Map(args),
    })
    .map_err(|e| anyhow!("{e}"))?;
    let payload = abi::encode_addon_op(kind, &packet);
    let (status, reply) = ops::run(ops, abi::OP_ADDON, &payload);
    if status != abi::STATUS_OK {
        bail!("{}", String::from_utf8_lossy(&reply));
    }
    match decode_reply(&reply).map_err(|e| anyhow!("{e}"))? {
        AddonReply::Ok(Value::Bytes(b) | Value::Text(b)) => Ok(b),
        AddonReply::Ok(_) => Ok(reply),
        AddonReply::Err(e) => bail!("{e}"),
    }
}

fn http_exchange(ops: &OpEnv, raw: &[u8]) -> Result<Vec<u8>> {
    let (method, target, headers, body) = match parse_http_request(raw) {
        Ok(parsed) => parsed,
        Err(e) => return Ok(http_error(400, &e.to_string())),
    };
    let url = fetch_url(&target, &headers);
    let mut header_map = serde_json::Map::new();
    for (k, v) in &headers {
        if k.eq_ignore_ascii_case("host") || k.eq_ignore_ascii_case("content-length") {
            continue;
        }
        header_map.insert(k.clone(), serde_json::Value::String(v.clone()));
    }
    let headers_json = serde_json::to_string(&header_map)?;
    let payload = lacho_guest_io::encode_fetch_request(&url, &method, &headers_json, &body);
    let (status, reply) = ops::run(ops, abi::OP_FETCH, &payload);
    if status != abi::STATUS_OK {
        return Ok(http_error(502, &String::from_utf8_lossy(&reply)));
    }
    let (code, headers_json, body) = match lacho_guest_io::parse_fetch_response(&reply) {
        Ok(parsed) => parsed,
        Err(e) => return Ok(http_error(502, &e.to_string())),
    };
    let map: serde_json::Map<String, serde_json::Value> =
        serde_json::from_str(&headers_json).unwrap_or_default();
    let header_pairs: Vec<(String, String)> = map
        .into_iter()
        .map(|(k, v)| {
            let text = match v {
                serde_json::Value::String(s) => s,
                other => other.to_string(),
            };
            (k, text)
        })
        .collect();
    Ok(encode_http_response(code, &header_pairs, &body))
}

/// Absolute-form (`GET http://host/path`) keeps the scheme the client wrote.
/// Origin-form uses the Host header and https.
fn fetch_url(target: &str, headers: &[(String, String)]) -> String {
    if target.starts_with("http://") || target.starts_with("https://") {
        return target.to_string();
    }
    let host = headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case("host"))
        .map(|(_, v)| v.as_str())
        .unwrap_or("localhost");
    if host.starts_with("http://") || host.starts_with("https://") {
        return format!("{host}{target}");
    }
    let path = if target.starts_with('/') {
        target.to_string()
    } else {
        format!("/{target}")
    };
    format!("https://{host}{path}")
}

fn http_error(status: u16, message: &str) -> Vec<u8> {
    let body = serde_json::json!({ "error": { "message": message } }).to_string();
    encode_http_response(
        status,
        &[("content-type".into(), "application/json".into())],
        body.as_bytes(),
    )
}

/// The request the edge handed us, as the HTTP/1.1 bytes `axum::serve` reads.
pub(crate) fn encode_http_request(
    method: &str,
    path: &str,
    query: &str,
    headers: &[(String, String)],
    body: &[u8],
) -> Vec<u8> {
    let target = if query.is_empty() {
        if path.is_empty() {
            "/".to_string()
        } else {
            path.to_string()
        }
    } else if path.is_empty() {
        format!("/?{query}")
    } else {
        format!("{path}?{query}")
    };
    let mut head = format!("{method} {target} HTTP/1.1\r\n");
    let mut saw_host = false;
    for (k, v) in headers {
        if k.eq_ignore_ascii_case("content-length") || k.eq_ignore_ascii_case("transfer-encoding") {
            continue;
        }
        if k.eq_ignore_ascii_case("host") {
            saw_host = true;
        }
        head.push_str(k);
        head.push_str(": ");
        head.push_str(v);
        head.push_str("\r\n");
    }
    if !saw_host {
        head.push_str("host: localhost\r\n");
    }
    head.push_str(&format!(
        "content-length: {}\r\nconnection: close\r\n\r\n",
        body.len()
    ));
    let mut out = head.into_bytes();
    out.extend_from_slice(body);
    out
}

pub(crate) fn encode_http_response(
    status: u16,
    headers: &[(String, String)],
    body: &[u8],
) -> Vec<u8> {
    let mut head = format!("HTTP/1.1 {status} OK\r\n");
    let mut saw_len = false;
    for (k, v) in headers {
        if k.eq_ignore_ascii_case("content-length") {
            saw_len = true;
        }
        head.push_str(k);
        head.push_str(": ");
        head.push_str(v);
        head.push_str("\r\n");
    }
    if !saw_len {
        head.push_str(&format!("content-length: {}\r\n", body.len()));
    }
    head.push_str("\r\n");
    let mut out = head.into_bytes();
    out.extend_from_slice(body);
    out
}

pub(crate) fn parse_http_response(bytes: &[u8]) -> Result<(u16, Vec<(String, String)>, Vec<u8>)> {
    let (status, headers, body) = split_http(bytes)?;
    let body = decode_body(&headers, body)?;
    Ok((status, headers, body))
}

fn parse_http_request(bytes: &[u8]) -> Result<(String, String, Vec<(String, String)>, Vec<u8>)> {
    let header_end = find_header_end(bytes).ok_or_else(|| anyhow!("truncated http request"))?;
    let head =
        std::str::from_utf8(&bytes[..header_end]).map_err(|_| anyhow!("http head is not utf-8"))?;
    let mut lines = head.split("\r\n");
    let request = lines.next().unwrap_or("");
    let mut parts = request.split_whitespace();
    let method = parts.next().unwrap_or("GET").to_string();
    let target = parts.next().unwrap_or("/").to_string();
    let mut headers = Vec::new();
    for line in lines {
        if line.is_empty() {
            continue;
        }
        let Some((k, v)) = line.split_once(':') else {
            continue;
        };
        headers.push((k.trim().to_string(), v.trim().to_string()));
    }
    let body = decode_body(&headers, &bytes[header_end + 4..])?;
    Ok((method, target, headers, body))
}

fn split_http(bytes: &[u8]) -> Result<(u16, Vec<(String, String)>, &[u8])> {
    let header_end = find_header_end(bytes).ok_or_else(|| anyhow!("truncated http response"))?;
    let head =
        std::str::from_utf8(&bytes[..header_end]).map_err(|_| anyhow!("http head is not utf-8"))?;
    let mut lines = head.split("\r\n");
    let status_line = lines.next().unwrap_or("");
    let status: u16 = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .ok_or_else(|| anyhow!("http status line: {status_line}"))?;
    let mut headers = Vec::new();
    for line in lines {
        if line.is_empty() {
            continue;
        }
        let Some((k, v)) = line.split_once(':') else {
            continue;
        };
        headers.push((k.trim().to_string(), v.trim().to_string()));
    }
    Ok((status, headers, &bytes[header_end + 4..]))
}

fn find_header_end(bytes: &[u8]) -> Option<usize> {
    bytes.windows(4).position(|w| w == b"\r\n\r\n")
}

fn decode_body(headers: &[(String, String)], body: &[u8]) -> Result<Vec<u8>> {
    let chunked = headers.iter().any(|(k, v)| {
        k.eq_ignore_ascii_case("transfer-encoding") && v.to_ascii_lowercase().contains("chunked")
    });
    if chunked {
        return decode_chunked(body);
    }
    if let Some((_, v)) = headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case("content-length"))
    {
        let n: usize = v.trim().parse().unwrap_or(body.len());
        let n = n.min(body.len());
        return Ok(body[..n].to_vec());
    }
    Ok(body.to_vec())
}

fn decode_chunked(mut body: &[u8]) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    while !body.is_empty() {
        let line_end = body
            .windows(2)
            .position(|w| w == b"\r\n")
            .ok_or_else(|| anyhow!("truncated chunk"))?;
        let line = std::str::from_utf8(&body[..line_end]).map_err(|_| anyhow!("chunk size"))?;
        let size = usize::from_str_radix(line.trim().split(';').next().unwrap_or("0"), 16)
            .map_err(|_| anyhow!("chunk size"))?;
        body = &body[line_end + 2..];
        if size == 0 {
            break;
        }
        if body.len() < size + 2 {
            bail!("truncated chunk");
        }
        out.extend_from_slice(&body[..size]);
        body = &body[size + 2..];
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn request_and_response_round_trip() {
        let raw = encode_http_request(
            "GET",
            "/hi",
            "x=1",
            &[("accept".into(), "text/plain".into())],
            b"",
        );
        let text = String::from_utf8(raw).unwrap();
        assert!(text.starts_with("GET /hi?x=1 HTTP/1.1\r\n"));
        assert!(text.contains("content-length: 0\r\n"));
        let resp = encode_http_response(
            201,
            &[("content-type".into(), "text/plain".into())],
            b"hello",
        );
        let (status, headers, body) = parse_http_response(&resp).unwrap();
        assert_eq!(status, 201);
        assert_eq!(body, b"hello");
        assert!(headers.iter().any(|(k, _)| k == "content-type"));
    }

    #[test]
    fn in_process_file_is_ready() {
        let dir = std::env::temp_dir().join(format!(
            "lacho-sock-file-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("a.txt"), b"hi").unwrap();
        let hub = SockHub::new(None, dir.clone());
        let id = hub.file_start(5, b"a.txt", 0, &[], 0).unwrap();
        assert!(
            matches!(hub.poll_job(id, None), PollJob::Ready(_)),
            "zero-delay stat must finish in the import, not as a mailbox"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn delayed_file_stays_pending() {
        let dir = std::env::temp_dir().join(format!(
            "lacho-sock-delay-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("a.txt"), b"hi").unwrap();
        let hub = SockHub::new(None, dir.clone());
        hub.set_delay(Duration::from_millis(400));
        let id = hub.file_start(5, b"a.txt", 0, &[], 0).unwrap();
        assert!(
            matches!(hub.poll_job(id, None), PollJob::Pending),
            "a delayed file must yield so accept can run"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn finished_job_does_not_keep_wait_hot() {
        let dir = std::env::temp_dir().join(format!(
            "lacho-sock-wait-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("a.txt"), b"hi").unwrap();
        let hub = SockHub::new(None, dir.clone());
        let _ = hub.file_start(5, b"a.txt", 0, &[], 0).unwrap();
        assert!(hub.wait(), "the job's io_ready poke is consumed once");
        let parked = Arc::clone(&hub);
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = parked.wait();
            let _ = tx.send(());
        });
        assert!(
            rx.recv_timeout(Duration::from_millis(80)).is_err(),
            "leftover Done jobs must not busy-loop the wasm thread"
        );
        hub.poke();
        rx.recv_timeout(Duration::from_millis(200)).unwrap();
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn in_process_sqlite_is_ready() {
        let dir = std::env::temp_dir().join(format!(
            "lacho-sock-sql-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let hub = SockHub::new(None, dir.clone());
        match hub.sqlite_call(b"SELECT 1", &[]) {
            SqliteCall::Ready(_) => {}
            other => panic!("zero-delay sqlite must be a call, got {other:?}"),
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn absolute_form_keeps_the_scheme() {
        let headers = vec![("host".into(), "localhost:8080".into())];
        assert_eq!(
            fetch_url("http://localhost:8080/v1/me", &headers),
            "http://localhost:8080/v1/me"
        );
        assert_eq!(
            fetch_url("/v1/me", &headers),
            "https://localhost:8080/v1/me"
        );
    }
}
