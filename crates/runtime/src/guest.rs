//! One live guest instance plus the addons attached to it.
//!
//! The guest ABI is event-driven (see `lacho_guest_io::abi`). Guest exports:
//! - `memory`, `cabi_realloc(old_ptr, old_len, align, new_len) -> ptr`
//! - `lacho_start(task, kind, ptr, len)`: start a task (boot, request, command)
//! - `lacho_wake(op, status, ptr, len)`: an operation the guest submitted is done
//! - `lacho_cancel(task)`: drop a task the host gave up on
//! - optional `_initialize` (wasi reactor ctors)
//!
//! Imports: `lacho_host::{submit, finish, abandon}`. They only record what
//! the guest asked for; the host acts on it after the call returns. Each
//! call into the guest runs until every task is done or waiting on the host,
//! so one instance has many requests in flight and runs one call at a time.

use std::future::Future;
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicU64;
use std::sync::mpsc::SyncSender;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Context, Result};

use crate::WasmtimeResult;
use bytes::BytesMut;
use lacho_guest_io::abi;
use serde::Serialize;
use wasmtime::{
    Caller, Engine, Instance, InstancePre, Linker, Memory, Module, Store, Trap, TypedFunc,
};
use wasmtime_wasi::cli::{IsTerminal, StdoutStream};
use wasmtime_wasi::p1::{self, WasiP1Ctx};
use wasmtime_wasi::{FsPerms, WasiCtxBuilder};

use crate::shared_wasi::{AppWasi, SharedWasi};

use crate::addons::{self, AddonBundle};
use crate::egress::FetchCallContext;
use crate::limits::EffectiveLimits;
use crate::memory_budget::AppMemoryBudget;
use crate::ops::{self, OpEnv};
use crate::{app_logs, cabi_xfer, snapshot, vfs};

/// Engine epoch tick. Call deadlines are counted in ticks.
pub(crate) const EPOCH_TICK_MS: u64 = 10;

/// Fuel set before each guest call. Fuel meters CPU; it is not a limit.
pub(crate) const CALL_FUEL: u64 = u64::MAX / 4;

/// Tasks one instance holds at once. More are refused with 503.
const MAX_TASKS: usize = 4096;

pub struct HostState {
    pub(crate) wasi: AppWasi,
    pub(crate) memory_budget: AppMemoryBudget,
    /// Reused `cabi_realloc` slot for host→guest copies.
    pub(crate) cabi_xfer_ptr: i32,
    pub(crate) cabi_xfer_cap: i32,
    next_op: u32,
    /// Largest `finish` payload the host accepts.
    max_output: u64,
    turn: Turn,
    hub: Arc<crate::sock::SockHub>,
    logs: LogCapture,
    app_id: String,
    durable_dir: PathBuf,
    deploy_id: String,
    runtime_id: String,
    instance: Option<Instance>,
    /// Shadow stack pointer at a Rust guest's first idle pause. Every
    /// `lacho_resume` starts from it, so pause/resume cycles do not creep
    /// down the stack.
    resume_sp: Option<i32>,
    /// Starts this app's guest threads (`wasi.thread-spawn`). Set for a
    /// socket guest on the app's shared memory.
    threads: Option<Arc<GuestThreads>>,
    /// This store is a guest thread other than the main one (its id).
    guest_tid: Option<i32>,
    /// A guest thread entered to rewind into its parked `futex_wait`; the
    /// Asyncify buffer it unwound into.
    rewind_buf: Option<i32>,
    /// The guest thread began unwinding into this buffer.
    unwound_buf: Option<i32>,
    /// When this socket guest thread last started running guest code. Its
    /// CPU use is the time from here to its next wait.
    ran_since: Option<Instant>,
}

/// A guest thread parked while the app stopped: it ends here.
#[derive(Debug)]
pub(crate) struct GuestThreadStopped;

impl std::fmt::Display for GuestThreadStopped {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("the app stopped while this guest thread waited")
    }
}

impl std::error::Error for GuestThreadStopped {}

/// A Rust socket guest yielded for an idle image (`lacho_host.pause`). The
/// host unwinds the call and later enters `lacho_resume`.
#[derive(Debug)]
pub(crate) struct GuestPaused;

impl std::fmt::Display for GuestPaused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("guest paused for an idle image")
    }
}

impl std::error::Error for GuestPaused {}

/// Image label holding [`HostState::resume_sp`].
const LABEL_RESUME_SP: &str = "resume_sp";

/// What the guest asked for during one call.
#[derive(Default)]
pub(crate) struct Turn {
    pub finished: Vec<Finished>,
    pub submitted: Vec<Submitted>,
    pub abandoned: Vec<u32>,
    /// Time the guest ran in this call, in nanoseconds.
    pub cpu_ns: u64,
}

pub(crate) struct Finished {
    pub task: u32,
    pub result: Result<Vec<u8>, String>,
}

pub(crate) struct Submitted {
    pub op: u32,
    pub kind: i32,
    pub payload: Vec<u8>,
}

/// Captures guest stdout/stderr for the app log. Capped between drains.
#[derive(Clone, Default)]
pub(crate) struct LogCapture {
    buffer: Arc<Mutex<BytesMut>>,
}

const LOG_CAPTURE_CAP: usize = 256 * 1024;

impl LogCapture {
    fn take(&self) -> String {
        let mut buf = self.buffer.lock().expect("log capture poisoned");
        let text = String::from_utf8_lossy(buf.as_ref()).into_owned();
        buf.clear();
        text
    }
}

struct LogWriter {
    buffer: Arc<Mutex<BytesMut>>,
}

impl tokio::io::AsyncWrite for LogWriter {
    fn poll_write(
        self: std::pin::Pin<&mut Self>,
        _cx: &mut std::task::Context<'_>,
        buf: &[u8],
    ) -> std::task::Poll<std::io::Result<usize>> {
        let mut slot = self.buffer.lock().expect("log capture poisoned");
        if slot.len() < LOG_CAPTURE_CAP {
            let room = LOG_CAPTURE_CAP - slot.len();
            slot.extend_from_slice(&buf[..buf.len().min(room)]);
        }
        std::task::Poll::Ready(Ok(buf.len()))
    }

    fn poll_flush(
        self: std::pin::Pin<&mut Self>,
        _cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::task::Poll::Ready(Ok(()))
    }

    fn poll_shutdown(
        self: std::pin::Pin<&mut Self>,
        _cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::task::Poll::Ready(Ok(()))
    }
}

impl IsTerminal for LogCapture {
    fn is_terminal(&self) -> bool {
        false
    }
}

impl StdoutStream for LogCapture {
    fn async_stream(&self) -> Box<dyn tokio::io::AsyncWrite + Send + Sync> {
        Box::new(LogWriter {
            buffer: Arc::clone(&self.buffer),
        })
    }

    /// A write lands in the buffer at once, as stdio's does. The default
    /// adapter hands writes to a tokio task on the app's lane; a guest
    /// thread writing a log line while the lane is blocked inside the guest
    /// then waits for good, and the app hangs.
    fn p2_stream(&self) -> Box<dyn wasmtime_wasi::p2::OutputStream> {
        Box::new(LogOutput {
            buffer: Arc::clone(&self.buffer),
        })
    }
}

/// Guest stdout/stderr written straight into the capture buffer.
struct LogOutput {
    buffer: Arc<Mutex<BytesMut>>,
}

impl wasmtime_wasi::p2::OutputStream for LogOutput {
    fn write(&mut self, bytes: bytes::Bytes) -> wasmtime_wasi::p2::StreamResult<()> {
        let mut slot = self.buffer.lock().expect("log capture poisoned");
        if slot.len() < LOG_CAPTURE_CAP {
            let room = LOG_CAPTURE_CAP - slot.len();
            slot.extend_from_slice(&bytes[..bytes.len().min(room)]);
        }
        Ok(())
    }

    fn flush(&mut self) -> wasmtime_wasi::p2::StreamResult<()> {
        Ok(())
    }

    fn check_write(&mut self) -> wasmtime_wasi::p2::StreamResult<usize> {
        Ok(1024 * 1024)
    }
}

impl wasmtime_wasi::p2::Pollable for LogOutput {
    fn ready<'a, 'b>(
        &'a mut self,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + 'b>>
    where
        'a: 'b,
        Self: 'b,
    {
        Box::pin(std::future::ready(()))
    }
}

/// The guest's memory: its own, or the app's shared one (threaded module).
fn guest_memory(caller: &mut Caller<'_, HostState>) -> wasmtime::Result<crate::addons::shared::EngineMemory> {
    match caller.get_export("memory") {
        Some(wasmtime::Extern::Memory(m)) => Ok(crate::addons::shared::EngineMemory::Own(m)),
        Some(wasmtime::Extern::SharedMemory(m)) => Ok(crate::addons::shared::EngineMemory::Shared(m)),
        _ => Err(wasmtime::Error::msg("guest has no memory export")),
    }
}

fn guest_bytes(caller: &mut Caller<'_, HostState>, ptr: i32, len: i32) -> wasmtime::Result<Vec<u8>> {
    if len < 0 {
        return Err(wasmtime::Error::msg("negative length"));
    }
    let memory = guest_memory(caller)?;
    let mut out = vec![0u8; len as usize];
    memory.read(&*caller, ptr as u32 as usize, &mut out).map_err(wasmtime::Error::from_anyhow)?;
    Ok(out)
}

/// Asyncify buffer for one unwound guest thread: its frames' locals. Taken
/// from the guest's heap, so it is in the memory image.
const UNWIND_BUF: i32 = 256 * 1024;

async fn guest_call<P: wasmtime::WasmParams + Send + Sync, R: wasmtime::WasmResults + Send + Sync>(
    c: &mut Caller<'_, HostState>,
    name: &str,
    args: P,
) -> wasmtime::Result<R> {
    let func = c
        .get_export(name)
        .and_then(|e| e.into_func())
        .ok_or_else(|| wasmtime::Error::msg(format!("guest has no export `{name}`")))?;
    func.typed::<P, R>(&*c)?.call_async(&mut *c, args).await
}

/// The guest stopped running (it waits): meter the time it ran.
fn stop_clock(c: &mut Caller<'_, HostState>) {
    if let Some(since) = c.data_mut().ran_since.take() {
        c.data().hub.add_cpu(since.elapsed().as_nanos() as u64);
    }
}

/// The guest runs again.
fn start_clock(c: &mut Caller<'_, HostState>) {
    c.data_mut().ran_since = Some(Instant::now());
}

async fn futex_wait(
    c: &mut Caller<'_, HostState>,
    addr: i32,
    expected: i32,
    timeout_ns: i64,
) -> wasmtime::Result<i32> {
    stop_clock(c);
    let out = futex_wait_parked(c, addr, expected, timeout_ns).await;
    start_clock(c);
    out
}

async fn futex_wait_parked(
    c: &mut Caller<'_, HostState>,
    addr: i32,
    expected: i32,
    timeout_ns: i64,
) -> wasmtime::Result<i32> {
    if let Some(buf) = c.data_mut().rewind_buf.take() {
        // Back from an image: the thread's frames are rebuilt up to here.
        guest_call::<(), ()>(c, "asyncify_stop_rewind", ()).await?;
        guest_call::<i32, ()>(c, "free", buf).await?;
    }
    let hub = c.data().hub.clone();
    let memory = match c.data().threads.as_ref() {
        Some(t) => t.memory.clone(),
        None => match guest_memory(c)? {
            crate::addons::shared::EngineMemory::Shared(m) => m,
            crate::addons::shared::EngineMemory::Own(_) => return Ok(1),
        },
    };
    let worker = c.data().guest_tid.is_some();
    let deadline = (timeout_ns >= 0).then(|| Instant::now() + Duration::from_nanos(timeout_ns as u64));
    loop {
        if hub.closed() {
            return Err(wasmtime::Error::new(GuestThreadStopped));
        }
        if worker && hub.thread_should_park() {
            if start_unwind(c, &memory).await? {
                return Ok(0);
            }
        }
        let mut slice = Duration::from_millis(100);
        if let Some(deadline) = deadline {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Ok(2);
            }
            slice = slice.min(left);
        }
        let waited = if worker {
            memory.atomic_wait32(addr as u32 as u64, expected as u32, Some(slice))
        } else {
            // The main thread shares its OS thread with other guests' tasks.
            let m = memory.clone();
            tokio::task::spawn_blocking(move || m.atomic_wait32(addr as u32 as u64, expected as u32, Some(slice)))
                .await
                .map_err(|e| wasmtime::Error::msg(format!("futex wait: {e}")))?
        };
        match waited {
            Ok(wasmtime::WaitResult::Ok) => return Ok(0),
            Ok(wasmtime::WaitResult::Mismatch) => return Ok(1),
            Ok(wasmtime::WaitResult::TimedOut) => continue,
            Err(trap) => return Err(wasmtime::Error::new(trap)),
        }
    }
}

/// Unwind this guest thread into a buffer in its heap (Asyncify). `false`
/// when there is no room; the thread then just keeps waiting.
async fn start_unwind(c: &mut Caller<'_, HostState>, memory: &wasmtime::SharedMemory) -> wasmtime::Result<bool> {
    let buf: i32 = guest_call(c, "malloc", UNWIND_BUF).await?;
    if buf == 0 {
        return Ok(false);
    }
    let mut header = [0u8; 8];
    header[..4].copy_from_slice(&((buf + 8) as u32).to_le_bytes());
    header[4..].copy_from_slice(&((buf + UNWIND_BUF) as u32).to_le_bytes());
    let data = memory.data();
    let at = buf as u32 as usize;
    if at + 8 > data.len() {
        return Err(wasmtime::Error::msg("unwind buffer out of bounds"));
    }
    for (i, b) in header.iter().enumerate() {
        unsafe { *data[at + i].get() = *b };
    }
    guest_call::<i32, ()>(c, "asyncify_start_unwind", buf).await?;
    c.data_mut().unwound_buf = Some(buf);
    Ok(true)
}

/// The host imports every guest may use. Built once per engine.
pub(crate) fn build_linker(engine: &Engine) -> Result<Linker<HostState>> {
    link_all(engine, false)
}

/// Socket guests. WASI and the waits that park are futures.
pub(crate) fn build_socket_linker(engine: &Engine) -> Result<Linker<HostState>> {
    link_all(engine, true)
}

fn link_all(engine: &Engine, async_guest: bool) -> Result<Linker<HostState>> {
    let mut linker: Linker<HostState> = Linker::new(engine);
    if async_guest {
        p1::add_to_linker_async(&mut linker, |s: &mut HostState| s.wasi.get())
            .wt()
            .context("link WASI")?;
    } else {
        p1::add_to_linker_sync(&mut linker, |s: &mut HostState| s.wasi.get())
            .wt()
            .context("link WASI")?;
    }
    // Postgres merged into the guest reads its own argv/env here, not the app's.
    crate::addons::pglite::add_own_wasi_to_linker(&mut linker).context("link lacho_pg")?;
    linker.func_wrap(
        "lacho_host",
        "submit",
        |mut c: Caller<'_, HostState>, kind: i32, ptr: i32, len: i32| -> wasmtime::Result<i32> {
            let payload = guest_bytes(&mut c, ptr, len)?;
            let data = c.data_mut();
            let op = next_id(&mut data.next_op);
            data.turn.submitted.push(Submitted { op, kind, payload });
            Ok(op as i32)
        },
    )?;
    linker.func_wrap(
        "lacho_host",
        "finish",
        |mut c: Caller<'_, HostState>, task: i32, status: i32, ptr: i32, len: i32| -> wasmtime::Result<()> {
            let max = c.data().max_output;
            let result = if len as u64 > max {
                Err(format!("response too large: {len} bytes (max {max})"))
            } else {
                let bytes = guest_bytes(&mut c, ptr, len)?;
                if status == abi::STATUS_OK {
                    Ok(bytes)
                } else {
                    Err(String::from_utf8_lossy(&bytes).into_owned())
                }
            };
            c.data_mut().turn.finished.push(Finished {
                task: task as u32,
                result,
            });
            Ok(())
        },
    )?;
    linker.func_wrap(
        "lacho_host",
        "abandon",
        |mut c: Caller<'_, HostState>, op: i32| {
            c.data_mut().turn.abandoned.push(op as u32);
        },
    )?;
    link_sockets(&mut linker, async_guest)?;
    Ok(linker)
}

fn link_sockets(linker: &mut Linker<HostState>, async_guest: bool) -> Result<()> {
    if async_guest {
        linker.func_wrap_async(
            "lacho_host",
            "wait",
            |mut c: Caller<'_, HostState>, (): ()| {
                Box::new(async move {
                    stop_clock(&mut c);
                    note_guest(&mut c);
                    let hub = c.data().hub.clone();
                    let kind = hub.wait_kind_async().await;
                    note_guest(&mut c);
                    if !matches!(kind, crate::sock::WaitKind::Dump) {
                        // An image gave up after some threads unwound.
                        if let Some(threads) = c.data().threads.clone() {
                            threads.resume_parked();
                        }
                    }
                    let code = match kind {
                        crate::sock::WaitKind::Closed => 1,
                        crate::sock::WaitKind::Ready => 0,
                        crate::sock::WaitKind::Dump => 2,
                    };
                    start_clock(&mut c);
                    Ok::<i32, wasmtime::Error>(code)
                }) as Box<dyn Future<Output = wasmtime::Result<i32>> + Send>
            },
        )?;
    } else {
        linker.func_wrap(
            "lacho_host",
            "wait",
            |mut c: Caller<'_, HostState>| -> wasmtime::Result<i32> {
                stop_clock(&mut c);
                note_guest(&mut c);
                let hub = c.data().hub.clone();
                let kind = loop {
                    match hub.wait_kind() {
                        crate::sock::WaitKind::Closed => {
                            note_guest(&mut c);
                            break 1;
                        }
                        crate::sock::WaitKind::Ready => {
                            note_guest(&mut c);
                            break 0;
                        }
                        crate::sock::WaitKind::Dump => {
                            note_guest(&mut c);
                            break 2;
                        }
                    }
                };
                start_clock(&mut c);
                Ok(kind)
            },
        )?;
    }
    // Guest threads. A threads build spawns through wasi-libc's
    // `pthread_create`, which calls `wasi.thread-spawn`.
    linker.func_wrap(
        "wasi",
        "thread-spawn",
        |c: Caller<'_, HostState>, start_arg: i32| -> i32 {
            match c.data().threads.clone() {
                Some(threads) => threads.spawn(start_arg),
                None => -1,
            }
        },
    )?;
    // std's futex (patched at build): parks only the calling thread, in
    // slices so a stopping app ends its parked threads. A guest thread parked
    // here unwinds into memory when the app sleeps, and rewinds here on wake.
    if async_guest {
        linker.func_wrap_async(
            "lacho_host",
            "futex_wait",
            |mut c: Caller<'_, HostState>, (addr, expected, timeout_ns): (i32, i32, i64)| {
                Box::new(async move { futex_wait(&mut c, addr, expected, timeout_ns).await })
                    as Box<dyn Future<Output = wasmtime::Result<i32>> + Send>
            },
        )?;
    } else {
        // Turn-style guests have one thread: nobody else changes the word.
        linker.func_wrap(
            "lacho_host",
            "futex_wait",
            |_: Caller<'_, HostState>, _: i32, _: i32, _: i64| -> i32 { 1 },
        )?;
    }
    // An engine linked into the guest's module yields between its own
    // threads here; those run on stores of their own, never on the guest's.
    linker.func_wrap("lacho_host", "engine_yield", |_: Caller<'_, HostState>| {})?;
    // Postgres backends wait for and wake each other on their own stores
    // (`addons::instance::link_engine_host`). Engine code never runs on the
    // guest's store, so reaching these here is a bug.
    linker.func_wrap(
        "lacho_host",
        "engine_wait",
        |_: Caller<'_, HostState>, _: i32, _: i32, _: i64| -> wasmtime::Result<i32> {
            Err(wasmtime::Error::msg("engine_wait called on the guest's thread"))
        },
    )?;
    linker.func_wrap(
        "lacho_host",
        "engine_wake",
        |_: Caller<'_, HostState>, _: i32, _: i32| -> wasmtime::Result<i32> {
            Err(wasmtime::Error::msg("engine_wake called on the guest's thread"))
        },
    )?;
    linker.func_wrap(
        "lacho_host",
        "engine_heap",
        |_: Caller<'_, HostState>, _: i32| -> wasmtime::Result<i32> {
            Err(wasmtime::Error::msg("engine_heap called on the guest's thread"))
        },
    )?;
    linker.func_wrap(
        "lacho_host",
        "engine_stack",
        |_: Caller<'_, HostState>| -> wasmtime::Result<i32> {
            Err(wasmtime::Error::msg("engine_stack called on the guest's thread"))
        },
    )?;
    // A guest thread other than the main one waits for its host job here.
    linker.func_wrap(
        "lacho_host",
        "job_wait",
        |mut c: Caller<'_, HostState>, id: i32| -> i32 {
            stop_clock(&mut c);
            let hub = c.data().hub.clone();
            hub.wait_job(id as u32);
            start_clock(&mut c);
            if hub.closed() { 1 } else { 0 }
        },
    )?;
    // The guest asks before it parks on a job: the job may have finished
    // while it ran other tasks.
    linker.func_wrap(
        "lacho_host",
        "job_running",
        |c: Caller<'_, HostState>, id: i32| -> i32 { i32::from(c.data().hub.job_running(id as u32)) },
    )?;
    // A guest thread woke a task of the main executor: its `wait` returns.
    linker.func_wrap(
        "lacho_host",
        "notify_main",
        |c: Caller<'_, HostState>| {
            c.data().hub.poke();
        },
    )?;
    linker.func_wrap(
        "lacho_host",
        "pause",
        |mut c: Caller<'_, HostState>| -> wasmtime::Result<()> {
            if c.data().resume_sp.is_none() {
                if let Some(wasmtime::Extern::Global(sp)) = c.get_export("__stack_pointer") {
                    if let wasmtime::Val::I32(v) = sp.get(&mut c) {
                        c.data_mut().resume_sp = Some(v);
                    }
                }
            }
            Err(wasmtime::Error::new(GuestPaused))
        },
    )?;
    linker.func_wrap(
        "lacho_host",
        "try_accept",
        |mut c: Caller<'_, HostState>,
         ptr: i32,
         cap: i32,
         id_out: i32,
         n_out: i32|
         -> wasmtime::Result<i32> {
            if cap < 0 {
                return Err(wasmtime::Error::msg("negative length"));
            }
            let hub = c.data().hub.clone();
            let taken = hub.take(cap as usize);
            match taken {
                crate::sock::Take::Empty => Ok(0),
                crate::sock::Take::Closed => Ok(-1),
                crate::sock::Take::Need(n) => {
                    write_i32(&mut c, n_out, n as i32)?;
                    Ok(-2)
                }
                crate::sock::Take::Ready { id, bytes } => {
                    let n = i32::try_from(bytes.len()).unwrap_or(i32::MAX);
                    write_guest(&mut c, ptr, &bytes)?;
                    write_i32(&mut c, id_out, id as i32)?;
                    Ok(n)
                }
            }
        },
    )?;
    linker.func_wrap(
        "lacho_host",
        "respond",
        |mut c: Caller<'_, HostState>, id: i32, ptr: i32, len: i32| -> wasmtime::Result<i32> {
            let bytes = guest_bytes(&mut c, ptr, len)?;
            c.data().hub.respond(id as u32, bytes);
            note_guest(&mut c);
            Ok(0)
        },
    )?;
    linker.func_wrap("lacho_host", "hangup", |c: Caller<'_, HostState>, id: i32| {
        c.data().hub.hang_up(id as u32);
    })?;
    linker.func_wrap(
        "lacho_host",
        "dial",
        |c: Caller<'_, HostState>| -> wasmtime::Result<i32> {
            match c.data().hub.dial() {
                Ok(id) => Ok(id as i32),
                Err(_) => Ok(-1),
            }
        },
    )?;
    // A TLS connection: bytes pass through to the server its ClientHello
    // names. 0 sent, -1 refused or failed.
    linker.func_wrap(
        "lacho_host",
        "stream_write",
        |mut c: Caller<'_, HostState>, id: i32, port: i32, ptr: i32, len: i32| -> wasmtime::Result<i32> {
            let bytes = guest_bytes(&mut c, ptr, len)?;
            let hub = c.data().hub.clone();
            let port = u16::try_from(port).unwrap_or(0);
            Ok(if hub.stream_write(id as u32, port, &bytes) { 0 } else { -1 })
        },
    )?;
    // n bytes read; -2 nothing yet (wait); -3 the server closed; -1 failed.
    linker.func_wrap(
        "lacho_host",
        "stream_read",
        |mut c: Caller<'_, HostState>, id: i32, out_ptr: i32, out_cap: i32| -> wasmtime::Result<i32> {
            if out_cap <= 0 {
                return Err(wasmtime::Error::msg("negative length"));
            }
            let read = c.data().hub.stream_read(id as u32, out_cap as usize);
            Ok(match read {
                crate::tls_relay::StreamRead::Data(bytes) => {
                    write_guest(&mut c, out_ptr, &bytes)?;
                    bytes.len() as i32
                }
                crate::tls_relay::StreamRead::Pending => -2,
                crate::tls_relay::StreamRead::Eof => -3,
                crate::tls_relay::StreamRead::Failed => -1,
            })
        },
    )?;
    linker.func_wrap(
        "lacho_host",
        "exchange",
        |mut c: Caller<'_, HostState>,
         id: i32,
         class: i32,
         ptr: i32,
         len: i32,
         out_ptr: i32,
         out_cap: i32,
         n_out: i32|
         -> wasmtime::Result<i32> {
            if out_cap < 0 {
                return Err(wasmtime::Error::msg("negative length"));
            }
            let request = guest_bytes(&mut c, ptr, len)?;
            let hub = c.data().hub.clone();
            let bytes = match hub.exchange(id as u32, class, &request) {
                crate::sock::IoReply::Pending => return Ok(3),
                crate::sock::IoReply::Failed => return Ok(-1),
                crate::sock::IoReply::Ready(bytes) => bytes,
            };
            if bytes.len() > out_cap as usize {
                write_i32(&mut c, n_out, bytes.len() as i32)?;
                return Ok(2);
            }
            write_guest(&mut c, out_ptr, &bytes)?;
            write_i32(&mut c, n_out, bytes.len() as i32)?;
            Ok(0)
        },
    )?;
    linker.func_wrap(
        "lacho_host",
        "valkey_wire",
        |mut c: Caller<'_, HostState>,
         id: i32,
         ptr: i32,
         len: i32,
         out_ptr: i32,
         out_cap: i32,
         n_out: i32|
         -> wasmtime::Result<i32> {
            if out_cap < 0 {
                return Err(wasmtime::Error::msg("negative length"));
            }
            let request = guest_bytes(&mut c, ptr, len)?;
            let hub = c.data().hub.clone();
            let bytes = match hub.exchange(id as u32, 2, &request) {
                crate::sock::IoReply::Pending => return Ok(3),
                crate::sock::IoReply::Failed => return Ok(-1),
                crate::sock::IoReply::Ready(bytes) => bytes,
            };
            if bytes.len() > out_cap as usize {
                write_i32(&mut c, n_out, bytes.len() as i32)?;
                return Ok(2);
            }
            write_guest(&mut c, out_ptr, &bytes)?;
            write_i32(&mut c, n_out, bytes.len() as i32)?;
            Ok(0)
        },
    )?;
    linker.func_wrap(
        "lacho_host",
        "postgres_wire",
        |mut c: Caller<'_, HostState>,
         id: i32,
         ptr: i32,
         len: i32,
         out_ptr: i32,
         out_cap: i32,
         n_out: i32|
         -> wasmtime::Result<i32> {
            if out_cap < 0 {
                return Err(wasmtime::Error::msg("negative length"));
            }
            let request = guest_bytes(&mut c, ptr, len)?;
            let hub = c.data().hub.clone();
            let bytes = match hub.exchange(id as u32, 1, &request) {
                crate::sock::IoReply::Pending => return Ok(3),
                crate::sock::IoReply::Failed => return Ok(-1),
                crate::sock::IoReply::Ready(bytes) => bytes,
            };
            if bytes.len() > out_cap as usize {
                write_i32(&mut c, n_out, bytes.len() as i32)?;
                return Ok(2);
            }
            write_guest(&mut c, out_ptr, &bytes)?;
            write_i32(&mut c, n_out, bytes.len() as i32)?;
            Ok(0)
        },
    )?;
    if async_guest {
        linker.func_wrap_async(
            "lacho_host",
            "wait_dial",
            |c: Caller<'_, HostState>, (id,): (i32,)| {
                Box::new(async move {
                    let hub = c.data().hub.clone();
                    let open = hub.wait_dial_async(id as u32).await;
                    Ok::<i32, wasmtime::Error>(if open { 0 } else { 1 })
                }) as Box<dyn Future<Output = wasmtime::Result<i32>> + Send>
            },
        )?;
    } else {
        linker.func_wrap(
            "lacho_host",
            "wait_dial",
            |c: Caller<'_, HostState>, id: i32| -> wasmtime::Result<i32> {
                Ok(if c.data().hub.wait_dial(id as u32) { 0 } else { 1 })
            },
        )?;
    }
    if async_guest {
        linker.func_wrap_async(
            "lacho_host",
            "sqlite_exec",
            |mut c: Caller<'_, HostState>,
             (sql_ptr, sql_len, params_ptr, params_len, out_ptr, out_cap, n_out): (
                i32,
                i32,
                i32,
                i32,
                i32,
                i32,
                i32,
            )| {
                Box::new(async move {
                    if sql_len < 0 || params_len < 0 || out_cap < 0 {
                        return Err(wasmtime::Error::msg("negative length"));
                    }
                    let sql = guest_bytes(&mut c, sql_ptr, sql_len)?;
                    let params = guest_bytes(&mut c, params_ptr, params_len)?;
                    let hub = c.data().hub.clone();
                    match hub.sqlite_off_executor(sql, params).await {
                        crate::sock::SqliteCall::Ready(bytes) => {
                            if bytes.len() > out_cap as usize {
                                write_i32(&mut c, n_out, bytes.len() as i32)?;
                                return Ok(2);
                            }
                            write_guest(&mut c, out_ptr, &bytes)?;
                            write_i32(&mut c, n_out, bytes.len() as i32)?;
                            Ok(0)
                        }
                        crate::sock::SqliteCall::Pending(id) => {
                            write_i32(&mut c, n_out, id as i32)?;
                            Ok(3)
                        }
                        crate::sock::SqliteCall::Failed => Ok(-1),
                    }
                }) as Box<dyn Future<Output = wasmtime::Result<i32>> + Send>
            },
        )?;
    } else {
        linker.func_wrap(
            "lacho_host",
            "sqlite_exec",
            |mut c: Caller<'_, HostState>,
             sql_ptr: i32,
             sql_len: i32,
             params_ptr: i32,
             params_len: i32,
             out_ptr: i32,
             out_cap: i32,
             n_out: i32|
             -> wasmtime::Result<i32> {
                if sql_len < 0 || params_len < 0 || out_cap < 0 {
                    return Err(wasmtime::Error::msg("negative length"));
                }
                let sql = guest_bytes(&mut c, sql_ptr, sql_len)?;
                let params = guest_bytes(&mut c, params_ptr, params_len)?;
                let hub = c.data().hub.clone();
                match hub.sqlite_call(&sql, &params) {
                    crate::sock::SqliteCall::Ready(bytes) => {
                        if bytes.len() > out_cap as usize {
                            write_i32(&mut c, n_out, bytes.len() as i32)?;
                            return Ok(2);
                        }
                        write_guest(&mut c, out_ptr, &bytes)?;
                        write_i32(&mut c, n_out, bytes.len() as i32)?;
                        Ok(0)
                    }
                    crate::sock::SqliteCall::Pending(id) => {
                        write_i32(&mut c, n_out, id as i32)?;
                        Ok(3)
                    }
                    crate::sock::SqliteCall::Failed => Ok(-1),
                }
            },
        )?;
    }
    linker.func_wrap(
        "lacho_host",
        "io_poll",
        |mut c: Caller<'_, HostState>, id: i32, out_ptr: i32, out_cap: i32, n_out: i32| -> wasmtime::Result<i32> {
            if out_cap < 0 {
                return Err(wasmtime::Error::msg("negative length"));
            }
            let hub = c.data().hub.clone();
            match hub.poll_job(id as u32, Some(out_cap as usize)) {
                crate::sock::PollJob::Pending => Ok(3),
                crate::sock::PollJob::Failed => Ok(-1),
                crate::sock::PollJob::Need(n) => {
                    write_i32(&mut c, n_out, n as i32)?;
                    Ok(2)
                }
                crate::sock::PollJob::Ready(bytes) => {
                    write_guest(&mut c, out_ptr, &bytes)?;
                    write_i32(&mut c, n_out, bytes.len() as i32)?;
                    Ok(0)
                }
            }
        },
    )?;
    linker.func_wrap(
        "lacho_host",
        "file_io",
        |mut c: Caller<'_, HostState>,
         op: i32,
         path_ptr: i32,
         path_len: i32,
         offset: i64,
         in_ptr: i32,
         in_len: i32,
         read_len: i32,
         n_out: i32|
         -> wasmtime::Result<i32> {
            if path_len < 0 || in_len < 0 || read_len < 0 {
                return Err(wasmtime::Error::msg("negative length"));
            }
            let path = guest_bytes(&mut c, path_ptr, path_len)?;
            let input = if in_len == 0 {
                Vec::new()
            } else {
                guest_bytes(&mut c, in_ptr, in_len)?
            };
            let hub = c.data().hub.clone();
            match hub.file_start(op, &path, offset, &input, read_len as usize) {
                Ok(id) => {
                    write_i32(&mut c, n_out, id as i32)?;
                    Ok(3)
                }
                Err(()) => Ok(-1),
            }
        },
    )?;
    linker.func_wrap(
        "lacho_host",
        "job_drop",
        |c: Caller<'_, HostState>, id: i32| {
            c.data().hub.drop_job(id as u32);
        },
    )?;
    linker.func_wrap(
        "lacho_host",
        "timer",
        |mut c: Caller<'_, HostState>, ms: i64, n_out: i32| -> wasmtime::Result<i32> {
            let hub = c.data().hub.clone();
            match hub.timer_start(ms.max(0) as u64) {
                Ok(id) => {
                    write_i32(&mut c, n_out, id as i32)?;
                    Ok(3)
                }
                Err(()) => Ok(-1),
            }
        },
    )?;
    Ok(())
}

fn dump_idle_if_wanted(
    store: &mut Store<HostState>,
    instance: &Instance,
    hub: &Arc<crate::sock::SockHub>,
) -> Result<bool> {
    if !hub.wants_dump() {
        return Ok(false);
    }
    match dump_socket_store(store, instance) {
        Ok(Some(image)) => {
            hub.finish_dump(image);
            Ok(true)
        }
        Ok(None) => {
            tracing::warn!("{}: idle dump cancelled", store.data().app_id);
            hub.fail_dump();
            Ok(true)
        }
        Err(e) => {
            tracing::warn!("{}: idle dump failed: {e:#}", store.data().app_id);
            hub.fail_dump();
            Ok(true)
        }
    }
}

fn dump_socket_store(
    store: &mut Store<HostState>,
    instance: &Instance,
) -> Result<Option<snapshot::Image>> {
    // Engines linked into the guest hold open fds (SQLite db, Postgres
    // relations) in the image; the fd table must come back with it.
    let saved = store.data_mut().wasi.get().save_file_table();
    store.data_mut().wasi.release();
    let file_table = saved
        .context("save guest file table")?
        .into_iter()
        .map(snapshot::SavedFd::from_wasi)
        .collect::<Vec<_>>();
    let mut meta = snapshot::SnapshotMeta {
        deploy_id: store.data().deploy_id.clone(),
        runtime_id: store.data().runtime_id.clone(),
        labels: Default::default(),
        file_table,
    };
    meta.set_label(LABEL_XFER_PTR, store.data().cabi_xfer_ptr as i64);
    meta.set_label(LABEL_XFER_CAP, store.data().cabi_xfer_cap as i64);
    store.data().hub.write_labels(&mut meta);
    if let Some(threads) = store.data().threads.clone() {
        threads.write_labels(&mut meta);
    }
    if let Some(sp) = store.data().resume_sp {
        meta.set_label(LABEL_RESUME_SP, sp as i64);
    }
    // The image goes straight to its file: the app's whole memory, not a
    // copy of it, while the app goes to sleep.
    let path = snapshot::image_path(&store.data().durable_dir, "guest");
    snapshot::dump_to_file(store, instance, &meta, snapshot::never_cancel(), &path)
}

fn note_guest(caller: &mut Caller<'_, HostState>) {
    let hub = caller.data().hub.clone();
    let logs = caller.data().logs.clone();
    let durable = caller.data().durable_dir.clone();
    if let Ok(memory) = guest_memory(caller) {
        hub.set_memory(memory.data_size(&*caller) as u64);
    }
    let text = logs.take();
    if text.is_empty() {
        return;
    }
    app_logs::append_text_later(durable, "console", text);
}

fn write_i32(caller: &mut Caller<'_, HostState>, ptr: i32, val: i32) -> wasmtime::Result<()> {
    write_guest(caller, ptr, &val.to_le_bytes())
}

fn write_guest(caller: &mut Caller<'_, HostState>, ptr: i32, bytes: &[u8]) -> wasmtime::Result<()> {
    if ptr < 0 {
        return Err(wasmtime::Error::msg("negative pointer"));
    }
    let memory = guest_memory(caller)?;
    memory.write(&mut *caller, ptr as u32 as usize, bytes).map_err(wasmtime::Error::from_anyhow)?;
    Ok(())
}

const REQUIRED_EXPORTS: &[&str] = &[
    "memory",
    "cabi_realloc",
    "lacho_start",
    "lacho_wake",
    "lacho_cancel",
];

/// Reject modules that cannot run as a guest before they replace a live deploy.
fn is_socket_guest(module: &Module) -> bool {
    module.get_export("lacho_start").is_none() && module.get_export("_start").is_some()
}

/// Core module whose export section has `_start` and not `lacho_start`.
pub(crate) fn wasm_is_socket_guest(wasm: &[u8]) -> bool {
    let mut has_start = false;
    let mut has_lacho_start = false;
    for payload in wasmparser::Parser::new(0).parse_all(wasm) {
        let Ok(wasmparser::Payload::ExportSection(reader)) = payload else {
            continue;
        };
        for export in reader.into_iter().flatten() {
            match export.name {
                "_start" => has_start = true,
                "lacho_start" => has_lacho_start = true,
                _ => {}
            }
        }
    }
    has_start && !has_lacho_start
}

pub(crate) fn validate_module(linker: &Linker<HostState>, module: &Module) -> Result<()> {
    if is_socket_guest(module) {
        if module.get_export("memory").is_none() {
            bail!("guest is missing export `memory`");
        }
    } else {
        for name in REQUIRED_EXPORTS {
            if module.get_export(name).is_none() {
                bail!("guest is missing export `{name}` (build it with the Lacho SDK)");
            }
        }
    }
    if imports_shared_memory(module) {
        let store = scratch_store(module.engine());
        let mut linker = linker.clone();
        let memory = wasmtime::SharedMemory::new(
            module.engine(),
            wasmtime::MemoryType::shared(shared_memory_min(module) as u32, crate::merge::SHARED_MAX_PAGES as u32),
        )
        .wt()?;
        linker.define(&store, "env", "memory", memory).wt()?;
        linker
            .instantiate_pre(module)
            .wt()
            .context("guest imports something Lacho does not provide")?;
        return Ok(());
    }
    linker
        .instantiate_pre(module)
        .wt()
        .context("guest imports something Lacho does not provide")?;
    Ok(())
}

/// A compiled guest for one deploy.
pub(crate) enum GuestCode {
    Core(InstancePre<HostState>),
    /// A socket guest on the app's shared memory: linked per wake, with that
    /// wake's `SharedMemory` as `env.memory`.
    Shared {
        module: Module,
        linker: Linker<HostState>,
    },
}

/// The module imports a shared `env.memory` (deployed onto the app's
/// shared memory, see [`crate::merge::prepare_shared_guest`]).
pub(crate) fn imports_shared_memory(module: &Module) -> bool {
    module.imports().any(|i| {
        i.module() == "env"
            && i.name() == "memory"
            && i.ty().memory().is_some_and(|m| m.is_shared())
    })
}

/// The module starts threads (`wasi.thread-spawn`).
fn imports_thread_spawn(module: &Module) -> bool {
    module.imports().any(|i| i.module() == "wasi" && i.name() == "thread-spawn")
}

/// Pages the module's shared `env.memory` import asks for.
pub(crate) fn shared_memory_min(module: &Module) -> u64 {
    module
        .imports()
        .find_map(|i| (i.module() == "env" && i.name() == "memory").then(|| i.ty().memory().map(|m| m.minimum())).flatten())
        .unwrap_or(0)
}

/// A store only for checking that a shared guest links (deploy time).
fn scratch_store(engine: &Engine) -> Store<HostState> {
    Store::new(
        engine,
        HostState {
            wasi: WasiCtxBuilder::new().build_p1().into(),
            memory_budget: AppMemoryBudget::new(usize::MAX),
            cabi_xfer_ptr: 0,
            cabi_xfer_cap: 0,
            next_op: 0,
            max_output: 0,
            turn: Turn::default(),
            hub: crate::sock::SockHub::new(None, std::env::temp_dir()),
            logs: LogCapture::default(),
            app_id: String::new(),
            durable_dir: PathBuf::new(),
            deploy_id: String::new(),
            runtime_id: String::new(),
            instance: None,
            resume_sp: None,
            threads: None,
            guest_tid: None,
            rewind_buf: None,
            unwound_buf: None,
            ran_since: None,
        },
    )
}

pub(crate) struct LoadedGuest {
    pub deploy_id: String,
    pub runtime_id: String,
    pub code: GuestCode,
    pub vfs: Option<Arc<vfs::VfsStore>>,
}

/// Why a task did not produce a result.
#[derive(Debug)]
pub enum GuestFailure {
    /// The request deadline passed, or one guest call ran past it.
    Timeout,
    /// Memory limit refused growth.
    Memory,
    Trap(anyhow::Error),
    /// The guest finished the task with an error or an unusable result.
    BadReply(anyhow::Error),
    /// The instance holds as many tasks as it may.
    Busy,
    /// The instance was stopped (slept, restarted, or failed) before or
    /// while the task ran.
    Stopped,
}

impl std::fmt::Display for GuestFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            GuestFailure::Timeout => f.write_str("request timed out"),
            GuestFailure::Memory => f.write_str("memory limit reached"),
            GuestFailure::Trap(e) => write!(f, "guest trapped: {e:#}"),
            GuestFailure::BadReply(e) => write!(f, "bad guest reply: {e:#}"),
            GuestFailure::Busy => f.write_str("too many requests in flight"),
            GuestFailure::Stopped => f.write_str("the app stopped while handling this request"),
        }
    }
}

impl std::error::Error for GuestFailure {}

impl GuestFailure {
    /// True when the instance may hold half-applied state and must not serve again.
    pub fn poisons_instance(&self) -> bool {
        matches!(
            self,
            GuestFailure::Timeout | GuestFailure::Memory | GuestFailure::Trap(_)
        )
    }

    fn classify(err: anyhow::Error) -> Self {
        if let Some(Trap::Interrupt) = err.downcast_ref::<Trap>() {
            return GuestFailure::Timeout;
        }
        let text = format!("{err:#}").to_ascii_lowercase();
        if text.contains("forcing a memory growth failure")
            || text.contains("memory limit")
            || text.contains("out of memory")
        {
            return GuestFailure::Memory;
        }
        GuestFailure::Trap(err)
    }

    /// The same failure for another task that was in flight on the instance.
    pub(crate) fn again(&self) -> Self {
        match self {
            GuestFailure::Timeout => GuestFailure::Timeout,
            GuestFailure::Memory => GuestFailure::Memory,
            GuestFailure::Busy => GuestFailure::Busy,
            GuestFailure::Stopped => GuestFailure::Stopped,
            GuestFailure::Trap(e) => GuestFailure::Trap(anyhow!("{e:#}")),
            GuestFailure::BadReply(e) => GuestFailure::BadReply(anyhow!("{e:#}")),
        }
    }
}

/// Memory held by one part of a warm slot.
#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
pub struct MemoryPart {
    pub kind: String,
    pub memory_bytes: u64,
}

pub(crate) type TaskResult = Result<Vec<u8>, GuestFailure>;

struct SdkGuest {
    store: Store<HostState>,
    instance: Instance,
    memory: Memory,
    realloc: TypedFunc<(i32, i32, i32, i32), i32>,
    start: TypedFunc<(i32, i32, i32, i32), ()>,
    wake: TypedFunc<(i32, i32, i32, i32), ()>,
    cancel: TypedFunc<i32, ()>,
}

struct GuestInstance {
    sdk: Option<SdkGuest>,
    socket: Option<Arc<crate::sock::SockHub>>,
    logs: LogCapture,
    runtime_id: String,
}

impl Drop for GuestInstance {
    fn drop(&mut self) {
        if let Some(hub) = &self.socket {
            hub.shutdown();
        }
    }
}

/// A warm app: the guest (absent for addon-only slots), its addons, and the
/// tasks and operations in flight.
pub(crate) struct Warm {
    app_id: String,
    durable_dir: PathBuf,
    limits: EffectiveLimits,
    addons: Arc<AddonBundle>,
    guest: Option<GuestInstance>,
    ops: Arc<OpEnv>,
    /// Shares the refusal flag with the stores' budgets.
    memory_probe: AppMemoryBudget,
    tasks: HashMap<u32, SyncSender<TaskResult>>,
    live_ops: HashSet<u32>,
    next_task: u32,
    /// Set once the instance failed or left the warm set. Late results are dropped.
    closed: bool,
}

/// A one-off run of a socket guest: the program started with `args` instead
/// of serving, and its exit code once it ends.
pub(crate) struct ProgramRun {
    /// `argv`, the program's name first.
    pub args: Vec<String>,
    exit: Mutex<Option<i32>>,
    ended: std::sync::Condvar,
}

impl ProgramRun {
    pub(crate) fn new(args: Vec<String>) -> Arc<Self> {
        Arc::new(Self {
            args,
            exit: Mutex::new(None),
            ended: std::sync::Condvar::new(),
        })
    }

    /// The first code given is the one kept.
    fn finish(&self, code: i32) {
        let mut exit = self.exit.lock().expect("program run poisoned");
        if exit.is_none() {
            *exit = Some(code);
        }
        self.ended.notify_all();
    }

    /// The exit code, or `None` when `timeout` passed first.
    pub(crate) fn wait(&self, timeout: Duration) -> Option<i32> {
        let exit = self.exit.lock().expect("program run poisoned");
        let (exit, _) = self
            .ended
            .wait_timeout_while(exit, timeout, |e| e.is_none())
            .expect("program run poisoned");
        *exit
    }
}

pub(crate) struct WakeInput<'a> {
    pub engine: &'a Engine,
    pub app_id: &'a str,
    pub durable_dir: &'a Path,
    pub limits: EffectiveLimits,
    pub guest: Option<Arc<LoadedGuest>>,
    pub addon_modules: &'a addons::AddonModules,
    pub budget: AppMemoryBudget,
    pub env: HashMap<String, String>,
    pub fetch_ctx: FetchCallContext,
    /// Start the program for a one-off run instead of serving. It wakes
    /// from files, never from memory images.
    pub run: Option<Arc<ProgramRun>>,
}

/// Snap labels for the guest's reusable transfer slot.
const LABEL_XFER_PTR: &str = "xfer_ptr";
const LABEL_XFER_CAP: &str = "xfer_cap";

/// Restoring a snap that fills the remaining budget leaves no room for the
/// next request to grow.
const RESTORE_HEADROOM: usize = 1024 * 1024;

impl Warm {
    pub(crate) fn wake(input: WakeInput<'_>) -> Result<Warm> {
        let WakeInput {
            engine,
            app_id,
            durable_dir,
            limits,
            guest,
            addon_modules,
            budget,
            mut env,
            fetch_ctx,
            run,
        } = input;
        let started = Instant::now();
        let deploy_id = guest
            .as_ref()
            .map(|g| g.deploy_id.clone())
            .unwrap_or_default();
        let memory_probe = budget.fork();

        let snap_bytes = snapshot::image_bytes_on_disk(durable_dir) as usize;
        let restore_images = run.is_none()
            && (snap_bytes == 0 || budget.remaining().saturating_sub(RESTORE_HEADROOM) >= snap_bytes);
        if snap_bytes > 0 && !restore_images {
            tracing::info!(
                "{app_id}: skipped snapshots ({snap_bytes} bytes) to leave memory headroom"
            );
        }

        let sibling_specs: Vec<_> = limits.addons.clone();
        // Socket guest on the app's shared memory: the engines are their own
        // instances (worker threads) on that same memory.
        let shared = guest.as_ref().and_then(|g| g.shared_module().cloned());
        let (addons, app_memory, restore_images) = match &shared {
            Some(module) => {
                let restore = restore_images
                    && shared_images_ready(durable_dir, guest.as_deref(), &sibling_specs)
                    && snapshot::mark_spent(durable_dir).is_ok();
                if !restore {
                    // A partial set of images is not one app state.
                    let _ = snapshot::invalidate(durable_dir);
                }
                let wake = |restore: bool| -> Result<(AddonBundle, crate::addons::AppMemory)> {
                    let app = new_app_memory(engine, module, addon_modules, &sibling_specs, restore)?;
                    let bundle = AddonBundle::wake_shared(
                        engine,
                        module,
                        &guest.as_ref().expect("shared guest").runtime_id,
                        addon_modules,
                        durable_dir,
                        app_id,
                        &sibling_specs,
                        &budget.fork(),
                        &app,
                        restore,
                    )?;
                    Ok((bundle, app))
                };
                let (bundle, app, restore) = match off_tokio(|| wake(restore)) {
                    Ok((b, a)) => (b, a, restore),
                    Err(e) if restore => {
                        tracing::warn!("{app_id}: engine images did not restore ({e:#}); starting cold");
                        let _ = snapshot::invalidate(durable_dir);
                        let (b, a) = off_tokio(|| wake(false)).with_context(|| format!("wake engines for {app_id}"))?;
                        (b, a, false)
                    }
                    Err(e) => return Err(e).with_context(|| format!("wake engines for {app_id}")),
                };
                (Arc::new(bundle), Some(app), restore)
            }
            None => (
                Arc::new(
                    AddonBundle::wake_all(
                        engine,
                        addon_modules,
                        durable_dir,
                        app_id,
                        &deploy_id,
                        &sibling_specs,
                        &budget.fork(),
                        restore_images,
                    )
                    .with_context(|| format!("wake addons for {app_id}"))?,
                ),
                None,
                restore_images,
            ),
        };
        addons::inject_env(&mut env, &limits.addons);
        let ops = Arc::new(OpEnv {
            app_id: app_id.to_string(),
            fetch: fetch_ctx,
            addons: Arc::clone(&addons),
            vfs: guest.as_ref().and_then(|g| g.vfs.clone()),
        });

        let guest = match guest {
            None => None,
            Some(loaded) => Some(
                GuestInstance::wake(
                    &loaded,
                    app_id,
                    durable_dir,
                    &limits,
                    budget,
                    env,
                    &ops,
                    restore_images,
                    app_memory,
                    run,
                )
                .inspect_err(|_| addons.prepare_drop())?,
            ),
        };
        tracing::info!(
            "{app_id}: woke in {:.1}ms ({}) — instantiate only, not first HTTP",
            started.elapsed().as_secs_f64() * 1000.0,
            if guest.is_some() {
                "guest"
            } else {
                "addons only"
            }
        );
        Ok(Warm {
            app_id: app_id.to_string(),
            durable_dir: durable_dir.to_path_buf(),
            limits,
            addons,
            guest,
            ops,
            memory_probe,
            tasks: HashMap::new(),
            live_ops: HashSet::new(),
            next_task: 0,
            closed: false,
        })
    }

    fn refine(&self, failure: GuestFailure) -> GuestFailure {
        let refused = self.memory_probe.take_refused();
        match failure {
            GuestFailure::Trap(_) if refused => GuestFailure::Memory,
            other => other,
        }
    }

    pub(crate) fn has_guest(&self) -> bool {
        self.guest.is_some()
    }

    pub(crate) fn addons(&self) -> &Arc<AddonBundle> {
        &self.addons
    }

    pub(crate) fn op_env(&self) -> Arc<OpEnv> {
        Arc::clone(&self.ops)
    }

    /// No task in flight and no operation the guest still waits for.
    pub(crate) fn is_quiet(&self) -> bool {
        let socket_busy = self
            .guest
            .as_ref()
            .and_then(|g| g.socket.as_ref())
            .is_some_and(|hub| hub.busy());
        self.tasks.is_empty() && self.live_ops.is_empty() && !socket_busy
    }

    pub(crate) fn socket_hub(&self) -> Option<Arc<crate::sock::SockHub>> {
        self.guest.as_ref().and_then(|g| g.socket.clone())
    }

    pub(crate) fn memory_parts(&self) -> Vec<MemoryPart> {
        let mut parts = Vec::new();
        if let Some(g) = &self.guest {
            let memory_bytes = if let Some(sdk) = &g.sdk {
                sdk.memory.data_size(&sdk.store) as u64
            } else if let Some(hub) = &g.socket {
                hub.memory_bytes()
            } else {
                0
            };
            parts.push(MemoryPart {
                kind: "app".into(),
                memory_bytes,
            });
        }
        parts.extend(
            self.addons
                .memory_by_kind()
                .into_iter()
                .map(|(kind, n)| MemoryPart {
                    kind,
                    memory_bytes: n as u64,
                }),
        );
        parts
    }

    /// Start a task. Its result is sent on `done`. Returns the task id and
    /// the operations the guest submitted.
    pub(crate) fn start(
        &mut self,
        kind: i32,
        input: &[u8],
        done: SyncSender<TaskResult>,
    ) -> Result<(u32, Turn), GuestFailure> {
        if self.closed {
            return Err(GuestFailure::Stopped);
        }
        if self.tasks.len() >= MAX_TASKS {
            return Err(GuestFailure::Busy);
        }
        let timeout = self.limits.request_timeout_ms;
        let max_output = self.limits.http_response.max(16 * 1024 * 1024);
        let Some(g) = self.guest.as_mut() else {
            return Err(GuestFailure::BadReply(anyhow!("app has no guest")));
        };
        let Some(start) = g.sdk.as_ref().map(|sdk| sdk.start.clone()) else {
            return Err(GuestFailure::BadReply(anyhow!(
                "this guest serves sockets, not tasks"
            )));
        };
        let task = next_id(&mut self.next_task);
        self.tasks.insert(task, done);
        let turn = g.enter(
            &self.durable_dir,
            &self.app_id,
            timeout,
            max_output,
            input,
            |s, ptr, len| start.call(s, (task as i32, kind, ptr, len)).wt(),
        );
        self.settle(turn).map(|t| (task, t))
    }

    /// Deliver an operation's result. Results for operations the guest
    /// abandoned are dropped.
    pub(crate) fn deliver(
        &mut self,
        op: u32,
        status: i32,
        payload: &[u8],
    ) -> Result<Turn, GuestFailure> {
        if self.closed || !self.live_ops.remove(&op) {
            return Ok(Turn::default());
        }
        let timeout = self.limits.request_timeout_ms;
        let max_output = self.limits.http_response.max(16 * 1024 * 1024);
        let Some(g) = self.guest.as_mut() else {
            return Ok(Turn::default());
        };
        let Some(wake) = g.sdk.as_ref().map(|sdk| sdk.wake.clone()) else {
            return Ok(Turn::default());
        };
        let turn = g.enter(
            &self.durable_dir,
            &self.app_id,
            timeout,
            max_output,
            payload,
            |s, ptr, len| wake.call(s, (op as i32, status, ptr, len)).wt(),
        );
        self.settle(turn)
    }

    /// Drop a task the host stopped waiting for.
    pub(crate) fn cancel(&mut self, task: u32) -> Result<Turn, GuestFailure> {
        if self.tasks.remove(&task).is_none() || self.closed {
            return Ok(Turn::default());
        }
        let timeout = self.limits.request_timeout_ms;
        let max_output = self.limits.http_response.max(16 * 1024 * 1024);
        let Some(g) = self.guest.as_mut() else {
            return Ok(Turn::default());
        };
        let Some(cancel) = g.sdk.as_ref().map(|sdk| sdk.cancel.clone()) else {
            return Ok(Turn::default());
        };
        let turn = g.enter(
            &self.durable_dir,
            &self.app_id,
            timeout,
            max_output,
            &[],
            |s, _, _| cancel.call(s, task as i32).wt(),
        );
        self.settle(turn)
    }

    /// Apply a turn: answer finished tasks and track submitted operations.
    fn settle(&mut self, turn: Result<Turn>) -> Result<Turn, GuestFailure> {
        let turn = match turn {
            Ok(t) => t,
            Err(e) => {
                let failure = self.refine(GuestFailure::classify(e));
                let _ = app_logs::append(&self.durable_dir, "error", "host", &failure.to_string());
                return Err(failure);
            }
        };
        for s in &turn.submitted {
            self.live_ops.insert(s.op);
        }
        for op in &turn.abandoned {
            self.live_ops.remove(op);
        }
        for f in &turn.finished {
            if let Some(done) = self.tasks.remove(&f.task) {
                let result = f.result.clone().map_err(|e| {
                    let _ = app_logs::append(
                        &self.durable_dir,
                        "error",
                        "host",
                        &format!("request failed: {e}"),
                    );
                    GuestFailure::BadReply(anyhow!(e))
                });
                let _ = done.try_send(result);
            }
        }
        Ok(turn)
    }

    /// Fail every task in flight and refuse new work.
    pub(crate) fn close(&mut self, failure: Option<&GuestFailure>) {
        self.closed = true;
        if let Some(hub) = self.guest.as_ref().and_then(|g| g.socket.clone()) {
            hub.shutdown();
        }
        self.live_ops.clear();
        for (_, done) in self.tasks.drain() {
            let f = failure
                .map(GuestFailure::again)
                .unwrap_or(GuestFailure::Stopped);
            let _ = done.try_send(Err(f));
        }
    }

    /// Flush addon files (RDB, Postgres checkpoint, SQLite WAL) without sleeping.
    /// What the guest printed since the last take.
    pub(crate) fn take_guest_output(&self) -> String {
        self.guest.as_ref().map(|g| g.logs.take()).unwrap_or_default()
    }

    pub(crate) fn flush_addons(&mut self) -> Result<()> {
        let addons = &self.addons;
        off_tokio(|| addons.flush_files())
    }

    /// Dump guest + addon images. `None` when cancelled, stopped, or while
    /// work is in flight: an image holds no half-done task.
    pub(crate) fn dump_images(
        &mut self,
        deploy_id: &str,
        cancel: &std::sync::atomic::AtomicBool,
    ) -> Result<Option<Vec<(PathBuf, snapshot::Image)>>> {
        off_tokio(|| self.dump_images_here(deploy_id, cancel))
    }

    fn dump_images_here(
        &mut self,
        deploy_id: &str,
        cancel: &std::sync::atomic::AtomicBool,
    ) -> Result<Option<Vec<(PathBuf, snapshot::Image)>>> {
        if self.closed || !self.is_quiet() {
            return Ok(None);
        }
        let mut files = Vec::new();
        // Engines on the app's shared memory keep their state (Postgres's open
        // files among it) in the guest's memory image. Flush them first, then
        // record their fds and globals, and take the memory image last, so
        // every part is the same moment.
        let shared = self.addons.any_shared();
        if shared {
            self.addons.flush_files()?;
            match self.addons.dump_all(&self.durable_dir, deploy_id, cancel)? {
                None => return Ok(None),
                Some(more) => files.extend(more),
            }
        }
        if let Some(g) = self.guest.as_mut() {
            if let Some(sdk) = g.sdk.as_mut() {
                let mut meta = snapshot::SnapshotMeta {
                    deploy_id: deploy_id.to_string(),
                    runtime_id: g.runtime_id.clone(),
                    labels: Default::default(),
                    file_table: Vec::new(),
                };
                meta.set_label(LABEL_XFER_PTR, sdk.store.data().cabi_xfer_ptr as i64);
                meta.set_label(LABEL_XFER_CAP, sdk.store.data().cabi_xfer_cap as i64);
                sdk.store.data().hub.write_labels(&mut meta);
                match snapshot::dump(&mut sdk.store, &sdk.instance, &meta, cancel)? {
                    snapshot::DumpResult::Cancelled => return Ok(None),
                    snapshot::DumpResult::Bytes(bytes) => {
                        files.push((snapshot::image_path(&self.durable_dir, "guest"), snapshot::Image::Bytes(bytes)));
                    }
                }
            } else if let Some(hub) = g.socket.clone() {
                if !hub.core_snapshot() {
                    return Ok(None);
                }
                hub.request_dump();
                match hub.recv_dump(cancel) {
                    Some(image) => {
                        files.push((snapshot::image_path(&self.durable_dir, "guest"), image));
                    }
                    None => return Ok(None),
                }
            }
        }
        if !shared {
            match self.addons.dump_all(&self.durable_dir, deploy_id, cancel)? {
                None => return Ok(None),
                Some(more) => files.extend(more),
            }
        }
        Ok(Some(files))
    }

    /// Clean shutdown of addons. Call only once the slot left the warm set.
    pub(crate) fn prepare_drop(&mut self) {
        self.close(None);
        let addons = &self.addons;
        off_tokio(|| addons.prepare_drop());
    }
}

impl LoadedGuest {
    /// A normal program serving its own socket (`axum::serve`), not an SDK
    /// guest with a task entry.
    pub(crate) fn is_socket(&self) -> bool {
        match &self.code {
            GuestCode::Shared { .. } => true,
            GuestCode::Core(pre) => is_socket_guest(pre.module()),
        }
    }

    /// Socket guest deployed onto the app's shared memory.
    pub(crate) fn shared_module(&self) -> Option<&Module> {
        match &self.code {
            GuestCode::Shared { module, .. } => Some(module),
            _ => None,
        }
    }
}

/// A shared-memory app restores only as a whole: the guest's image (with the
/// memory bytes) for this deploy and every engine's image.
fn shared_images_ready(durable: &Path, guest: Option<&LoadedGuest>, specs: &[crate::limits::AddonSpec]) -> bool {
    let Some(guest) = guest else {
        return false;
    };
    let snap = snapshot::image_path(durable, "guest");
    let Ok(meta) = snapshot::peek_meta(&snap) else {
        return false;
    };
    meta.deploy_id == guest.deploy_id
        && meta.runtime_id == guest.runtime_id
        && specs.iter().all(|s| snapshot::image_path(durable, &s.kind).is_file())
        // The app ran on since these were written and was dropped without a
        // new set: its state is in the engines' files now.
        && !snapshot::is_spent(durable)
}

/// The app's shared memory, as large as the guest's and every engine's import.
fn new_app_memory(
    engine: &Engine,
    guest: &Module,
    modules: &crate::addons::AddonModules,
    specs: &[crate::limits::AddonSpec],
    restore: bool,
) -> Result<crate::addons::AppMemory> {
    // The threaded module's import already spans the guest and every engine.
    let _ = (modules, specs);
    let min = shared_memory_min(guest);
    let memory = wasmtime::SharedMemory::new(
        engine,
        wasmtime::MemoryType::shared(min as u32, crate::merge::SHARED_MAX_PAGES as u32),
    )
    .wt()
    .context("create the app's shared memory")?;
    Ok(crate::addons::AppMemory {
        memory,
        gate: if restore {
            crate::addons::MemoryGate::closed()
        } else {
            crate::addons::MemoryGate::open()
        },
    })
}

/// The app's own files, mounted where a normal program opens them.
fn app_wasi(
    durable_dir: &Path,
    logs: LogCapture,
    blocking: bool,
    clock: crate::clock::AppClock,
    env: &HashMap<String, String>,
    args: &[String],
) -> Result<WasiP1Ctx> {
    let files = durable_dir.join("files");
    std::fs::create_dir_all(&files).with_context(|| format!("create {}", files.display()))?;
    let mut builder = WasiCtxBuilder::new();
    // The app's clock goes on across a sleep; the default one would start
    // again from zero in every woken instance.
    builder.monotonic_clock(clock);
    // Turn-style guests run on the caller thread, so a blocking WASI call
    // stays there. Socket guests are polled; blocking the executor would
    // stall every other guest on that lane.
    builder.allow_blocking_current_thread(blocking);
    builder.stdout(logs.clone()).stderr(logs);
    // A socket guest is a normal program: it reads its settings with
    // `std::env::var`. (An SDK guest gets them in its boot task instead.)
    for (key, value) in env {
        builder.env(key, value);
    }
    // Go starts in `PWD` (else the first preopen, `.`, which its paths do
    // not match): the app's folder, as `/data`, so relative paths open there.
    if !env.contains_key("PWD") {
        builder.env("PWD", "/data");
    }
    if !args.is_empty() {
        builder.args(args);
    }
    if guest_stderr_to_host() {
        builder.inherit_stdout().inherit_stderr();
    }
    builder
        .preopened_dir(&files, ".", FsPerms::ReadWrite)
        .wt()
        .with_context(|| format!("preopen {} as .", files.display()))?;
    builder
        .preopened_dir(&files, "/data", FsPerms::ReadWrite)
        .wt()
        .with_context(|| format!("preopen {} as /data", files.display()))?;
    Ok(builder.build_p1())
}

impl GuestInstance {
    #[allow(clippy::too_many_arguments)]
    fn wake(
        loaded: &LoadedGuest,
        app_id: &str,
        durable_dir: &Path,
        limits: &EffectiveLimits,
        budget: AppMemoryBudget,
        env: HashMap<String, String>,
        ops: &Arc<OpEnv>,
        restore_images: bool,
        app_memory: Option<crate::addons::AppMemory>,
        run: Option<Arc<ProgramRun>>,
    ) -> Result<Self> {
        if let GuestCode::Shared { module, linker } = &loaded.code {
            let app = app_memory.context("shared-memory guest without the app's memory")?;
            return spawn_socket_guest(
                GuestLink::Shared {
                    module: module.clone(),
                    linker: linker.clone(),
                    app,
                },
                loaded,
                app_id,
                durable_dir,
                budget,
                ops,
                restore_images,
                env,
                run,
            );
        }
        let GuestCode::Core(pre) = &loaded.code else {
            unreachable!("a shared-memory guest returned above");
        };
        if is_socket_guest(pre.module()) {
            return spawn_socket_guest(
                GuestLink::Pre(pre.clone()),
                loaded,
                app_id,
                durable_dir,
                budget,
                ops,
                restore_images,
                env,
                run,
            );
        }
        if run.is_some() {
            bail!("this guest runs commands through its command handler, not as a program");
        }
        let logs = LogCapture::default();
        let hub = crate::sock::SockHub::new(Some(Arc::clone(ops)), durable_dir.join("files"));
        let wasi = app_wasi(durable_dir, logs.clone(), true, hub.clock(), &HashMap::new(), &[])?;
        let mut store = Store::new(
            pre.module().engine(),
            HostState {
                wasi: wasi.into(),
                memory_budget: budget,
                cabi_xfer_ptr: 0,
                cabi_xfer_cap: 0,
                next_op: 0,
                max_output: 16 * 1024 * 1024,
                turn: Turn::default(),
                hub,
                logs: logs.clone(),
                app_id: app_id.to_string(),
                durable_dir: durable_dir.to_path_buf(),
                deploy_id: loaded.deploy_id.clone(),
                runtime_id: loaded.runtime_id.clone(),
                instance: None,
                resume_sp: None,
                threads: None,
                guest_tid: None,
                rewind_buf: None,
                unwound_buf: None,
                ran_since: None,
            },
        );
        store.limiter(|s| &mut s.memory_budget);
        let _ = store.set_fuel(CALL_FUEL);
        store.epoch_deadline_trap();
        store.set_epoch_deadline(ticks(limits.boot_timeout_ms));

        let instance = pre
            .instantiate(&mut store)
            .wt()
            .context("instantiate guest")?;
        let memory = instance
            .get_memory(&mut store, "memory")
            .context("guest has no memory export")?;
        let mut guest = GuestInstance {
            sdk: Some(SdkGuest {
                realloc: instance.get_typed_func(&mut store, "cabi_realloc")?,
                start: instance.get_typed_func(&mut store, "lacho_start")?,
                wake: instance.get_typed_func(&mut store, "lacho_wake")?,
                cancel: instance.get_typed_func(&mut store, "lacho_cancel")?,
                store,
                instance,
                memory,
            }),
            socket: None,
            logs,
            runtime_id: loaded.runtime_id.clone(),
        };

        let snap = snapshot::image_path(durable_dir, "guest");
        if restore_images && snap.exists() {
            match guest.try_restore(&snap, &loaded.deploy_id) {
                Ok(true) => {
                    tracing::info!("{app_id}: restored guest memory");
                    return Ok(guest);
                }
                Ok(false) => {}
                Err(e) => {
                    // A partial restore leaves the heap undefined. Start over.
                    let _ = snapshot::invalidate_guest(durable_dir);
                    return Err(e).context("guest snapshot restore failed; image discarded");
                }
            }
        }
        guest.boot(durable_dir, app_id, limits, &env, ops)?;
        Ok(guest)
    }

    /// `Ok(false)` when the image belongs to another deploy or module build.
    fn try_restore(&mut self, snap: &Path, deploy_id: &str) -> Result<bool> {
        let meta = match snapshot::peek_meta(snap) {
            Ok(m) => m,
            Err(_) => return Ok(false),
        };
        if meta.deploy_id != deploy_id || meta.runtime_id != self.runtime_id {
            return Ok(false);
        }
        let Some(sdk) = self.sdk.as_mut() else {
            return Ok(false);
        };
        snapshot::restore(&mut sdk.store, &sdk.instance, snap)?;
        let data = sdk.store.data_mut();
        data.cabi_xfer_ptr = meta.label(LABEL_XFER_PTR).unwrap_or(0) as i32;
        data.cabi_xfer_cap = meta.label(LABEL_XFER_CAP).unwrap_or(0) as i32;
        data.hub.read_labels(&meta);
        Ok(true)
    }

    /// Fresh boot: wasi ctors, then the boot task with the app's env. The
    /// boot task's operations run here, one after another.
    fn boot(
        &mut self,
        durable_dir: &Path,
        app_id: &str,
        limits: &EffectiveLimits,
        env: &HashMap<String, String>,
        ops: &OpEnv,
    ) -> Result<()> {
        let started = Instant::now();
        let deadline = started + Duration::from_millis(limits.boot_timeout_ms);
        let result = self.run_boot(durable_dir, app_id, limits, env, ops, deadline);
        self.drain_logs(durable_dir, app_id);
        if let Err(e) = &result {
            let _ = app_logs::append(durable_dir, "error", "host", &format!("boot failed: {e:#}"));
        }
        result?;
        tracing::info!(
            "{app_id}: booted in {:.1}ms",
            started.elapsed().as_secs_f64() * 1000.0
        );
        Ok(())
    }

    fn run_boot(
        &mut self,
        durable_dir: &Path,
        app_id: &str,
        limits: &EffectiveLimits,
        env: &HashMap<String, String>,
        ops: &OpEnv,
        deadline: Instant,
    ) -> Result<()> {
        {
            let Some(sdk) = self.sdk.as_mut() else {
                bail!("socket guest has no boot task");
            };
            if let Ok(f) = sdk
                .instance
                .get_typed_func::<(), ()>(&mut sdk.store, "_initialize")
            {
                f.call(&mut sdk.store, ()).wt().context("_initialize trapped")?;
            }
        }
        let left = || {
            deadline
                .saturating_duration_since(Instant::now())
                .as_millis()
                .max(1) as u64
        };
        let input = serde_json::to_vec(env).context("encode env")?;
        let start = self
            .sdk
            .as_ref()
            .context("socket guest has no boot task")?
            .start
            .clone();
        let mut turn = self.enter(
            durable_dir,
            app_id,
            left(),
            1024 * 1024,
            &input,
            |s, ptr, len| start.call(s, (0, abi::TASK_INIT, ptr, len)).wt(),
        )?;
        let mut queue: VecDeque<Submitted> = VecDeque::new();
        loop {
            if let Some(done) = turn.finished.iter().find(|f| f.task == 0) {
                return done
                    .result
                    .clone()
                    .map(|_| ())
                    .map_err(|e| anyhow!("init failed: {e}"));
            }
            queue.extend(turn.submitted.drain(..));
            queue.retain(|s| !turn.abandoned.contains(&s.op));
            let Some(next) = queue.pop_front() else {
                bail!("init stopped without finishing; it waits on nothing");
            };
            if Instant::now() >= deadline {
                bail!("init did not finish within {}ms", limits.boot_timeout_ms);
            }
            let (status, payload) = ops::run(ops, next.kind, &next.payload);
            let wake = self
                .sdk
                .as_ref()
                .context("socket guest has no boot task")?
                .wake
                .clone();
            turn = self.enter(
                durable_dir,
                app_id,
                left(),
                1024 * 1024,
                &payload,
                |s, ptr, len| wake.call(s, (next.op as i32, status, ptr, len)).wt(),
            )?;
        }
    }

    /// Copy `input` into the guest, run `f(ptr, len)`, and collect what the
    /// guest asked for. Logs are drained after every call.
    fn enter(
        &mut self,
        durable_dir: &Path,
        app_id: &str,
        timeout_ms: u64,
        max_output: u64,
        input: &[u8],
        f: impl FnOnce(&mut Store<HostState>, i32, i32) -> Result<()>,
    ) -> Result<Turn> {
        let Some(sdk) = self.sdk.as_mut() else {
            bail!("socket guest has no task call");
        };
        let _ = sdk.store.set_fuel(CALL_FUEL);
        sdk.store.set_epoch_deadline(ticks(timeout_ms));
        sdk.store.data_mut().max_output = max_output;
        let len: i32 = input.len().try_into().context("input too large")?;
        let ptr = if len == 0 {
            0
        } else {
            let ptr = cabi_xfer::ensure_store(&sdk.realloc, &mut sdk.store, len)?;
            sdk.memory
                .write(&mut sdk.store, ptr as usize, input)
                .context("write input into guest memory")?;
            ptr
        };
        // CPU is metered from wall time (fuel is off: counting instructions
        // made every call slow).
        let ran = Instant::now();
        let rc = f(&mut sdk.store, ptr, len);
        let mut turn = std::mem::take(&mut sdk.store.data_mut().turn);
        turn.cpu_ns = ran.elapsed().as_nanos() as u64;
        self.drain_logs(durable_dir, app_id);
        rc.map(|_| turn)
    }

    fn drain_logs(&self, durable_dir: &Path, app_id: &str) {
        let text = self.logs.take();
        if text.is_empty() {
            return;
        }
        if let Err(e) = app_logs::append_text(durable_dir, "console", &text) {
            tracing::warn!("{app_id}: log write failed: {e:#}");
        }
    }
}

/// How a socket guest is linked.
pub(crate) enum GuestLink {
    Pre(InstancePre<HostState>),
    /// On the app's shared memory, with its restore gate.
    Shared {
        module: Module,
        linker: Linker<HostState>,
        app: crate::addons::AppMemory,
    },
}

impl GuestLink {
    fn module(&self) -> &Module {
        match self {
            Self::Pre(pre) => pre.module(),
            Self::Shared { module, .. } => module,
        }
    }
}

fn spawn_socket_guest(
    pre: GuestLink,
    loaded: &LoadedGuest,
    app_id: &str,
    durable_dir: &Path,
    budget: AppMemoryBudget,
    ops: &Arc<OpEnv>,
    restore_images: bool,
    env: HashMap<String, String>,
    run: Option<Arc<ProgramRun>>,
) -> Result<GuestInstance> {
    let logs = LogCapture::default();
    let hub = crate::sock::SockHub::new(Some(Arc::clone(ops)), durable_dir.join("files"));
    let durable = durable_dir.to_path_buf();
    let app = app_id.to_string();
    let hub_thread = Arc::clone(&hub);
    let logs_thread = logs.clone();
    let runtime_id = loaded.runtime_id.clone();
    let deploy_id = loaded.deploy_id.clone();
    let restore_id = loaded.runtime_id.clone();
    let lane = app.clone();
    crate::guest_exec::spawn(&lane, Box::new(move || {
        tokio::task::spawn_local(async move {
            let guard = SocketStop(Arc::clone(&hub_thread));
            let result = run_socket_guest(
                pre,
                budget,
                durable.clone(),
                app,
                deploy_id,
                restore_id,
                hub_thread,
                logs_thread,
                restore_images,
                env,
                run.clone(),
            )
            .await;
            if let Err(e) = &result {
                note_guest_stop(&durable, e);
            }
            if let Some(run) = &run {
                // An exit code from `proc_exit` came first; this is a return
                // from `main` (0) or a trap (1).
                run.finish(if result.is_ok() { 0 } else { 1 });
            }
            drop(guard);
        });
    }))?;
    Ok(GuestInstance {
        sdk: None,
        socket: Some(hub),
        logs,
        runtime_id,
    })
}

/// Exit status 0 is the guest leaving after the host closed it (idle sleep).
/// Any other stop is a failure.
/// `LACHO_GUEST_STDERR=1`: guest stdout/stderr and stop reasons also go to
/// the host's stderr (local debugging; app logs are unchanged otherwise).
fn guest_stderr_to_host() -> bool {
    std::env::var_os("LACHO_GUEST_STDERR").is_some_and(|v| v == "1")
}

fn note_guest_stop(durable: &Path, err: &anyhow::Error) {
    if guest_stderr_to_host() {
        eprintln!("[lacho] guest stopped: {err:#}");
    }
    if err.chain().any(|cause| {
        cause
            .downcast_ref::<wasmtime_wasi::I32Exit>()
            .is_some_and(|exit| exit.0 == 0)
    }) {
        return;
    }
    let text = format!("{err:#}").to_ascii_lowercase();
    if text.contains("fuel") || text.contains("all fuel") {
        return;
    }
    let _ = app_logs::append(durable, "error", "host", &format!("guest stopped: {err:#}"));
}

struct SocketStop(Arc<crate::sock::SockHub>);

/// Starts the guest's own threads. Each is one more instance of the app's
/// module on the app's shared memory, on an OS thread of its own, entered at
/// `wasi_thread_start` (wasi-threads). It blocks only itself.
pub(crate) struct GuestThreads {
    engine: Engine,
    module: Module,
    /// The guest's linker with the app's `env.memory`.
    linker: Linker<HostState>,
    memory: wasmtime::SharedMemory,
    hub: Arc<crate::sock::SockHub>,
    budget: AppMemoryBudget,
    logs: LogCapture,
    durable: PathBuf,
    app_id: String,
    deploy_id: String,
    runtime_id: String,
    /// The app's WASI context, shared by all its threads. `None` when the
    /// module cannot start threads.
    wasi: Option<Arc<SharedWasi>>,
    next_tid: std::sync::atomic::AtomicI32,
    /// Threads unwound into memory for an image, to rewind.
    parked: Mutex<Vec<ParkedThread>>,
}

/// A guest thread unwound into its Asyncify buffer: everything needed to
/// enter it again on a new instance (the memory holds the rest).
#[derive(Clone, Debug)]
pub(crate) struct ParkedThread {
    tid: i32,
    start_arg: i32,
    buf: i32,
    /// The instance's mutable globals (stack pointer, TLS base, ...).
    globals: Vec<(String, i64)>,
}

const LABEL_THREADS: &str = "gthreads";
const LABEL_NEXT_TID: &str = "gthreads.next";

impl GuestThreads {
    /// The guest module can unwind its threads (an Asyncify threads build).
    fn can_unwind(module: &Module) -> bool {
        ["asyncify_start_unwind", "asyncify_stop_unwind", "asyncify_start_rewind", "asyncify_stop_rewind", "malloc", "free"]
            .iter()
            .all(|name| module.get_export(name).is_some())
    }

    /// Image labels for the parked threads.
    fn write_labels(&self, meta: &mut snapshot::SnapshotMeta) {
        let parked = self.parked.lock().expect("parked threads poisoned");
        meta.set_label(LABEL_THREADS, parked.len() as i64);
        meta.set_label(LABEL_NEXT_TID, self.next_tid.load(std::sync::atomic::Ordering::Acquire) as i64);
        for (i, t) in parked.iter().enumerate() {
            meta.set_label(&format!("gthread.{i}.tid"), t.tid as i64);
            meta.set_label(&format!("gthread.{i}.arg"), t.start_arg as i64);
            meta.set_label(&format!("gthread.{i}.buf"), t.buf as i64);
            for (name, v) in &t.globals {
                meta.set_label(&format!("gthread.{i}.g.{name}"), *v);
            }
        }
    }

    /// Parked threads from an image (rewound by [`Self::resume_parked`]).
    fn read_labels(&self, meta: &snapshot::SnapshotMeta) {
        let n = meta.label(LABEL_THREADS).unwrap_or(0).max(0) as usize;
        if let Some(next) = meta.label(LABEL_NEXT_TID) {
            self.next_tid.store(next as i32, std::sync::atomic::Ordering::Release);
        }
        let mut parked = Vec::with_capacity(n);
        for i in 0..n {
            let get = |k: &str| meta.label(&format!("gthread.{i}.{k}")).unwrap_or(0) as i32;
            let prefix = format!("gthread.{i}.g.");
            let globals = meta
                .labels
                .iter()
                .filter_map(|(k, v)| k.strip_prefix(&prefix).map(|name| (name.to_string(), *v)))
                .collect();
            parked.push(ParkedThread { tid: get("tid"), start_arg: get("arg"), buf: get("buf"), globals });
        }
        if n > 0 {
            self.hub.add_parked(n);
        }
        *self.parked.lock().expect("parked threads poisoned") = parked;
    }

    /// Rewind every parked thread on an instance of its own.
    fn resume_parked(self: &Arc<Self>) {
        let parked = std::mem::take(&mut *self.parked.lock().expect("parked threads poisoned"));
        if parked.is_empty() {
            return;
        }
        self.hub.take_parked(parked.len());
        for t in parked {
            self.start_thread(t.tid, t.start_arg, Some(t));
        }
    }

    /// The new thread's id (> 0), or a negative errno (wasi-threads).
    fn spawn(self: &Arc<Self>, start_arg: i32) -> i32 {
        const EAGAIN: i32 = 6;
        let tid = self.next_tid.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
        if !(1..=0x1FFF_FFFF).contains(&tid) || self.hub.closed() {
            return -EAGAIN;
        }
        if self.start_thread(tid, start_arg, None) { tid } else { -EAGAIN }
    }

    fn start_thread(self: &Arc<Self>, tid: i32, start_arg: i32, rewind: Option<ParkedThread>) -> bool {
        self.hub.thread_started();
        let me = Arc::clone(self);
        let spawned = std::thread::Builder::new()
            .name(format!("lacho-guest-{tid}"))
            .spawn(move || {
                let result = me.run(tid, start_arg, rewind);
                me.hub.thread_stopped();
                if let Err(e) = result {
                    me.stopped(tid, e);
                }
            });
        if spawned.is_err() {
            self.hub.thread_stopped();
        }
        spawned.is_ok()
    }

    fn run(self: &Arc<Self>, tid: i32, start_arg: i32, rewind: Option<ParkedThread>) -> Result<()> {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .context("guest thread runtime")?;
        rt.block_on(async {
            // The app's one file table: an fd opened on any thread works on all.
            let Some(shared) = &self.wasi else { bail!("guest threads without a shared WASI context") };
            let mut store = Store::new(
                &self.engine,
                HostState {
                    wasi: AppWasi::joined(shared),
                    memory_budget: self.budget.fork(),
                    cabi_xfer_ptr: 0,
                    cabi_xfer_cap: 0,
                    next_op: 0,
                    max_output: 16 * 1024 * 1024,
                    turn: Turn::default(),
                    hub: Arc::clone(&self.hub),
                    logs: self.logs.clone(),
                    app_id: self.app_id.clone(),
                    durable_dir: self.durable.clone(),
                    deploy_id: self.deploy_id.clone(),
                    runtime_id: self.runtime_id.clone(),
                    instance: None,
                    resume_sp: None,
                    threads: Some(Arc::clone(self)),
                    guest_tid: Some(tid),
                    rewind_buf: None,
                    unwound_buf: None,
                    ran_since: Some(Instant::now()),
                },
            );
            store.limiter(|s| &mut s.memory_budget);
            crate::shared_wasi::install_release_hook(&mut store, |s: &mut HostState| &mut s.wasi);
            let _ = store.set_fuel(CALL_FUEL);
            store.epoch_deadline_trap();
            store.set_epoch_deadline(u64::MAX / 4);
            let instance = self
                .linker
                .instantiate_async(&mut store, &self.module)
                .await
                .wt()
                .context("instantiate guest thread")?;
            store.data_mut().instance = Some(instance);
            let start = instance
                .get_typed_func::<(i32, i32), ()>(&mut store, "wasi_thread_start")
                .wt()
                .context("guest has no wasi_thread_start")?;
            if let Some(parked) = &rewind {
                // Its globals as they were, then replay its frames into
                // `futex_wait` (which stops the rewind).
                for (name, v) in &parked.globals {
                    if let Some(g) = instance.get_global(&mut store, name) {
                        let val = match g.ty(&store).content() {
                            wasmtime::ValType::I64 => wasmtime::Val::I64(*v),
                            _ => wasmtime::Val::I32(*v as i32),
                        };
                        let _ = g.set(&mut store, val);
                    }
                }
                store.data_mut().rewind_buf = Some(parked.buf);
                instance
                    .get_typed_func::<i32, ()>(&mut store, "asyncify_start_rewind")
                    .wt()?
                    .call_async(&mut store, parked.buf)
                    .await
                    .wt()
                    .context("start rewind")?;
            }
            start
                .call_async(&mut store, (tid, start_arg))
                .await
                .wt()
                .context("guest thread")?;
            if let Some(buf) = store.data_mut().unwound_buf.take() {
                // Unwound for an image, not finished: keep what it needs.
                instance
                    .get_typed_func::<(), ()>(&mut store, "asyncify_stop_unwind")
                    .wt()?
                    .call_async(&mut store, ())
                    .await
                    .wt()
                    .context("stop unwind")?;
                let names: Vec<String> = instance
                    .exports(&mut store)
                    .filter(|e| e.clone().into_global().is_some())
                    .map(|e| e.name().to_string())
                    .collect();
                let mut globals = Vec::new();
                for name in names {
                    let Some(g) = instance.get_global(&mut store, &name) else { continue };
                    if g.ty(&store).mutability() != wasmtime::Mutability::Var {
                        continue;
                    }
                    match g.get(&mut store) {
                        wasmtime::Val::I32(v) => globals.push((name, v as i64)),
                        wasmtime::Val::I64(v) => globals.push((name, v)),
                        _ => {}
                    }
                }
                self.parked
                    .lock()
                    .expect("parked threads poisoned")
                    .push(ParkedThread { tid, start_arg, buf, globals });
                self.hub.add_parked(1);
            }
            Ok(())
        })
    }

    /// A thread that ended on anything but the app stopping ends the app,
    /// as a trap in any thread ends a process.
    fn stopped(&self, tid: i32, err: anyhow::Error) {
        let quiet = err.chain().any(|c| {
            c.downcast_ref::<GuestThreadStopped>().is_some()
                || c.downcast_ref::<wasmtime_wasi::I32Exit>().is_some_and(|e| e.0 == 0)
        });
        if quiet || self.hub.closed() {
            return;
        }
        note_guest_stop(&self.durable, &err.context(format!("guest thread {tid}")));
        self.hub.shutdown();
    }
}

impl Drop for SocketStop {
    fn drop(&mut self) {
        self.0.shutdown();
    }
}

async fn run_socket_guest(
    pre: GuestLink,
    budget: AppMemoryBudget,
    durable: PathBuf,
    app: String,
    deploy_id: String,
    runtime_id: String,
    hub: Arc<crate::sock::SockHub>,
    logs: LogCapture,
    restore_images: bool,
    env: HashMap<String, String>,
    run: Option<Arc<ProgramRun>>,
) -> Result<()> {
    // A one-off run ends; it is never paused into a memory image.
    if run.is_none() {
        hub.enable_core_snapshot();
    }
    let args = run.as_ref().map(|r| r.args.clone()).unwrap_or_default();
    let wasi = app_wasi(&durable, logs.clone(), false, hub.clock(), &env, &args)?;
    let engine = pre.module().engine().clone();
    let mut store = Store::new(
        &engine,
        HostState {
            wasi: wasi.into(),
            memory_budget: budget,
            cabi_xfer_ptr: 0,
            cabi_xfer_cap: 0,
            next_op: 0,
            max_output: 16 * 1024 * 1024,
            turn: Turn::default(),
            hub: Arc::clone(&hub),
            logs,
            app_id: app,
            durable_dir: durable.clone(),
            deploy_id: deploy_id.clone(),
            runtime_id: runtime_id.clone(),
            instance: None,
            resume_sp: None,
            threads: None,
            guest_tid: None,
            rewind_buf: None,
            unwound_buf: None,
            ran_since: Some(Instant::now()),
        },
    );
    store.limiter(|s| &mut s.memory_budget);
    let _ = store.set_fuel(CALL_FUEL);
    store.epoch_deadline_trap();
    store.set_epoch_deadline(u64::MAX / 4);
    let instance = match &pre {
        GuestLink::Pre(pre) => pre.instantiate_async(&mut store).await,
        GuestLink::Shared { module, linker, app } => {
            let mut linker = linker.clone();
            linker.define(&store, "env", "memory", app.memory.clone())?;
            // Guest threads are more instances of this module on the same
            // memory, linked the same way, on the same WASI context.
            let wasi = imports_thread_spawn(module).then(|| {
                let shared = store.data_mut().wasi.share();
                crate::shared_wasi::install_release_hook(&mut store, |s: &mut HostState| &mut s.wasi);
                shared
            });
            let data = store.data();
            store.data_mut().threads = Some(Arc::new(GuestThreads {
                engine: engine.clone(),
                module: module.clone(),
                linker: linker.clone(),
                memory: app.memory.clone(),
                hub: Arc::clone(&data.hub),
                budget: data.memory_budget.fork(),
                logs: data.logs.clone(),
                durable: durable.clone(),
                app_id: data.app_id.clone(),
                deploy_id: deploy_id.clone(),
                runtime_id: runtime_id.clone(),
                wasi,
                next_tid: std::sync::atomic::AtomicI32::new(1),
                parked: Mutex::new(Vec::new()),
            }));
            store.data().hub.set_threads_unwind(GuestThreads::can_unwind(module));
            linker.instantiate_async(&mut store, module).await
        }
    }
    .wt()
    .context("instantiate guest")?;
    store.data_mut().instance = Some(instance);
    let app_id = store.data().app_id.clone();
    let restored =
        restore_images && restore_socket_guest(&mut store, &instance, &durable, &deploy_id, &runtime_id)?;
    if let GuestLink::Shared { app, .. } = &pre {
        // The engines were woken for this decision: restored from their images
        // (gate closed until the bytes are back) or cold (gate open).
        if restore_images && !restored {
            app.gate.set_failed();
            let _ = snapshot::invalidate(&durable);
            bail!("{app_id}: the app's memory image did not restore; next wake starts cold");
        }
        app.gate.set_open();
    }
    if restored {
        // Threads parked in the image come back where they waited.
        if let (Some(threads), Ok(meta)) = (
            store.data().threads.clone(),
            snapshot::peek_meta(&snapshot::image_path(&durable, "guest")),
        ) {
            threads.read_labels(&meta);
            threads.resume_parked();
        }
    }
    let resume = if restored {
        tracing::info!("{app_id}: restored guest memory");
        Some(
            instance
                .get_typed_func::<(), ()>(&mut store, "lacho_resume")
                .wt()
                .with_context(|| format!("{app_id}: restored guest has no lacho_resume"))?,
        )
    } else {
        if restore_images {
            tracing::info!("{app_id}: no matching guest snapshot; starting _start");
        } else {
            tracing::info!("{app_id}: skipped guest snapshot restore; starting _start");
        }
        None
    };
    if resume.is_none() {
        // A threads build initialises its data from its start function. In a
        // merged module that is no start section any more (thread_ready), so
        // only this, the main thread, runs the guest's part of it.
        if let Ok(init) = instance.get_typed_func::<(), ()>(&mut store, crate::merge::GUEST_START) {
            init.call_async(&mut store, ())
                .await
                .wt()
                .with_context(|| format!("{app_id}: guest memory init"))?;
        }
    }
    let start = if resume.is_none() {
        Some(
            instance
                .get_typed_func::<(), ()>(&mut store, "_start")
                .wt()
                .context("guest has no _start")?,
        )
    } else {
        None
    };
    // A Rust guest pauses by trapping out of `lacho_host.pause`; it then
    // continues in its own `lacho_resume` (a Go guest returns from `_start`).
    let rust_resume = instance.get_typed_func::<(), ()>(&mut store, "lacho_resume").ok();
    let mut rust_paused = false;
    loop {
        let _ = store.set_fuel(CALL_FUEL);
        let entry = if rust_paused { rust_resume.as_ref() } else { resume.as_ref() };
        if entry.is_some() {
            if let Some(sp) = store.data().resume_sp {
                if let Some(g) = instance.get_global(&mut store, "__stack_pointer") {
                    let _ = g.set(&mut store, wasmtime::Val::I32(sp));
                }
            }
        }
        let call = match (entry, &start) {
            (Some(resume), _) => resume.call_async(&mut store, ()).await,
            (None, Some(start)) => start.call_async(&mut store, ()).await,
            (None, None) => unreachable!("socket guest needs _start or lacho_resume"),
        };
        let call = match call {
            Err(e) if e.downcast_ref::<GuestPaused>().is_some() => {
                rust_paused = rust_resume.is_some();
                Ok(())
            }
            other => other,
        };
        match call {
            Ok(()) => {
                if dump_idle_if_wanted(&mut store, &instance, &hub)? {
                    return Ok(());
                }
                if hub.took_idle_dump() || hub.closed() {
                    return Ok(());
                }
                if resume.is_some() || rust_paused {
                    continue;
                }
                return Ok(());
            }
            Err(e) => {
                if hub.took_idle_dump() {
                    return Ok(());
                }
                if let (Some(run), Some(exit)) = (&run, e.downcast_ref::<wasmtime_wasi::I32Exit>()) {
                    run.finish(exit.0);
                    return Ok(());
                }
                let text = format!("{e:#}").to_ascii_lowercase();
                if guest_stderr_to_host() {
                    eprintln!("[lacho] guest call ended: {e:#}");
                }
                if text.contains("exit") || text.contains("fuel") {
                    return Ok(());
                }
                return Err(anyhow::Error::from(e));
            }
        }
    }
}

fn restore_socket_guest(
    store: &mut Store<HostState>,
    instance: &Instance,
    durable: &Path,
    deploy_id: &str,
    runtime_id: &str,
) -> Result<bool> {
    let app = store.data().app_id.clone();
    let snap = snapshot::image_path(durable, "guest");
    if !snap.exists() {
        return Ok(false);
    }
    let meta = match snapshot::peek_meta(&snap) {
        Ok(m) => m,
        Err(e) => {
            tracing::info!("{app}: guest snapshot unreadable: {e:#}");
            return Ok(false);
        }
    };
    if meta.deploy_id != deploy_id || meta.runtime_id != runtime_id {
        tracing::info!(
            "{app}: guest snapshot mismatch deploy={}/{} runtime={}/{}",
            meta.deploy_id,
            deploy_id,
            meta.runtime_id,
            runtime_id
        );
        return Ok(false);
    }
    // Re-open the fds the image refers to before its memory comes back; if a
    // file is gone, boot cold instead of resuming with dangling fds.
    let saved: Vec<_> = meta.file_table.iter().map(|fd| fd.to_wasi()).collect();
    let restored = store.data_mut().wasi.get().restore_file_table(&saved);
    store.data_mut().wasi.release();
    if let Err(e) = restored {
        tracing::warn!("{app}: guest file table restore failed ({e}); booting cold");
        let _ = snapshot::invalidate(durable);
        return Ok(false);
    }
    snapshot::restore(store, instance, &snap)?;
    snapshot::patch_go_resume_pc(store, instance)?;
    let data = store.data_mut();
    data.cabi_xfer_ptr = meta.label(LABEL_XFER_PTR).unwrap_or(0) as i32;
    data.cabi_xfer_cap = meta.label(LABEL_XFER_CAP).unwrap_or(0) as i32;
    data.resume_sp = meta.label(LABEL_RESUME_SP).map(|v| v as i32);
    data.hub.read_labels(&meta);
    Ok(true)
}

/// Positive i32 ids, wrapping. Task 0 is the boot task.
fn next_id(n: &mut u32) -> u32 {
    *n = if *n >= i32::MAX as u32 { 1 } else { *n + 1 };
    *n
}

fn ticks(timeout_ms: u64) -> u64 {
    timeout_ms.div_ceil(EPOCH_TICK_MS).max(1) + 1
}

/// Shared cache key for `fetch_ctx.last_used_ms`.
pub(crate) fn new_last_used(now: u64) -> Arc<AtomicU64> {
    Arc::new(AtomicU64::new(now))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ticks_round_up_and_add_one() {
        assert_eq!(ticks(0), 2);
        assert_eq!(ticks(10), 2);
        assert_eq!(ticks(11), 3);
        assert_eq!(ticks(30_000), 3001);
    }

    #[test]
    fn exit_zero_is_a_clean_stop() {
        let clean = anyhow::Error::from(wasmtime_wasi::I32Exit(0)).context("guest run");
        assert!(clean.chain().any(|cause| {
            cause
                .downcast_ref::<wasmtime_wasi::I32Exit>()
                .is_some_and(|exit| exit.0 == 0)
        }));
        let failed = anyhow::Error::from(wasmtime_wasi::I32Exit(1)).context("guest run");
        assert!(!failed.chain().any(|cause| {
            cause
                .downcast_ref::<wasmtime_wasi::I32Exit>()
                .is_some_and(|exit| exit.0 == 0)
        }));
    }

    #[test]
    fn interrupt_is_a_timeout_and_traps_poison() {
        let epoch = anyhow::Error::from(Trap::Interrupt);
        assert!(matches!(
            GuestFailure::classify(epoch),
            GuestFailure::Timeout
        ));
        let other = anyhow::anyhow!("unreachable");
        assert!(GuestFailure::classify(other).poisons_instance());
        assert!(!GuestFailure::BadReply(anyhow!("x")).poisons_instance());
    }
}

/// Engine stores use synchronous WASI, which panics on a tokio runtime thread
/// (it nests `block_on`). Run `f` on a plain scoped thread when called there.
fn off_tokio<T: Send>(f: impl FnOnce() -> T + Send) -> T {
    if tokio::runtime::Handle::try_current().is_err() {
        return f();
    }
    std::thread::scope(|s| s.spawn(f).join().unwrap_or_else(|p| std::panic::resume_unwind(p)))
}
