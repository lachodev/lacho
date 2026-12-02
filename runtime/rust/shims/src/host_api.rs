//! Host calls for a Rust socket guest: a WASI preview 1 core module that
//! imports `lacho_host.*`, the same functions a Go guest imports. Engines the
//! app attached (SQLite, Valkey, Postgres) may be linked into this module at
//! deploy; their imports are then answered in-module.

#[link(wasm_import_module = "lacho_host")]
extern "C" {
    #[link_name = "wait"]
    fn host_wait() -> i32;
    #[link_name = "try_accept"]
    fn host_try_accept(ptr: *mut u8, cap: i32, id_out: *mut i32, n_out: *mut i32) -> i32;
    #[link_name = "respond"]
    fn host_respond(id: i32, ptr: *const u8, len: i32) -> i32;
    #[link_name = "dial"]
    fn host_dial() -> i32;
    #[link_name = "hangup"]
    fn host_hangup(id: i32);
    #[link_name = "exchange"]
    fn host_exchange(
        id: i32,
        class: i32,
        ptr: *const u8,
        len: i32,
        out: *mut u8,
        cap: i32,
        n_out: *mut i32,
    ) -> i32;
    #[link_name = "postgres_wire"]
    fn host_postgres_wire(id: i32, ptr: *const u8, len: i32, out: *mut u8, cap: i32, n_out: *mut i32) -> i32;
    #[link_name = "valkey_wire"]
    fn host_valkey_wire(id: i32, ptr: *const u8, len: i32, out: *mut u8, cap: i32, n_out: *mut i32) -> i32;
    #[link_name = "wait_dial"]
    fn host_wait_dial(id: i32) -> i32;
    #[link_name = "stream_write"]
    fn host_stream_write(id: i32, port: i32, ptr: *const u8, len: i32) -> i32;
    #[link_name = "stream_read"]
    fn host_stream_read(id: i32, out: *mut u8, cap: i32) -> i32;
    #[link_name = "sqlite_exec"]
    fn host_sqlite_exec(
        sql: *const u8,
        sql_len: i32,
        params: *const u8,
        params_len: i32,
        out: *mut u8,
        cap: i32,
        n_out: *mut i32,
    ) -> i32;
    #[link_name = "io_poll"]
    fn host_io_poll(id: i32, out: *mut u8, cap: i32, n_out: *mut i32) -> i32;
    #[link_name = "file_io"]
    fn host_file_io(
        op: i32,
        path: *const u8,
        path_len: i32,
        offset: i64,
        input: *const u8,
        in_len: i32,
        read_len: i32,
        n_out: *mut i32,
    ) -> i32;
    #[link_name = "timer"]
    fn host_timer(ms: i64, n_out: *mut i32) -> i32;
    #[link_name = "job_drop"]
    fn host_job_drop(id: i32);
    #[link_name = "pause"]
    fn host_pause();
    #[link_name = "job_wait"]
    fn host_job_wait(id: i32) -> i32;
    #[link_name = "notify_main"]
    fn host_notify_main();
    #[link_name = "job_running"]
    fn host_job_running(id: i32) -> i32;
}

/// Host job `id` has not finished yet. Does not take its reply.
pub fn job_running(id: i32) -> bool {
    unsafe { host_job_running(id) != 0 }
}

/// Block this thread until host job `id` finished. For a guest thread other
/// than the main one, which has nothing else to run.
pub fn job_wait(id: i32) {
    unsafe {
        host_job_wait(id);
    }
}

/// Make the main thread's `wait` return: another thread woke one of its tasks.
pub fn notify_main() {
    unsafe { host_notify_main() }
}

/// Yield to the host for an idle memory image. The host unwinds this call;
/// after a wake (or when no image was taken) it enters `lacho_resume`.
/// Call only from the executor's top level, with no task mid-poll.
pub fn pause() {
    unsafe { host_pause() }
}

const CLASS_POSTGRES: i32 = 1;
const CLASS_VALKEY: i32 = 2;
/// First reply buffer. Large enough that engine replies rarely need a second
/// round (an in-module engine keeps the reply for that round, see below).
const FIRST_CAP: usize = 256 * 1024;
const MAX_REPLY: usize = 64 * 1024 * 1024;

/// What `wait` reported.
pub const WAIT_READY: i32 = 0;
pub const WAIT_CLOSED: i32 = 1;
/// The host wants an idle memory image: the guest should pause.
pub const WAIT_DUMP: i32 = 2;

pub fn wait() -> i32 {
    unsafe { host_wait() }
}

pub struct Accepted {
    pub rc: i32,
    pub id: i32,
    pub bytes: Vec<u8>,
}

/// `rc`: bytes in the request (> 0), 0 when nothing is queued, -1 when closed.
pub fn try_accept() -> Accepted {
    let mut cap = FIRST_CAP;
    loop {
        let mut buf = vec![0u8; cap];
        let (mut id, mut n) = (0i32, 0i32);
        let rc = unsafe { host_try_accept(buf.as_mut_ptr(), cap as i32, &mut id, &mut n) };
        match rc {
            -2 if (n as usize) > cap && (n as usize) <= MAX_REPLY => cap = n as usize,
            -2 => return Accepted { rc: -1, id: 0, bytes: Vec::new() },
            rc if rc > 0 => {
                buf.truncate(rc as usize);
                return Accepted { rc, id, bytes: buf };
            }
            rc => return Accepted { rc, id: 0, bytes: Vec::new() },
        }
    }
}

pub fn respond(id: i32, bytes: &[u8]) -> i32 {
    unsafe { host_respond(id, bytes.as_ptr(), bytes.len() as i32) }
}

pub fn dial() -> i32 {
    unsafe { host_dial() }
}

/// The guest closed outbound connection `id`. A database that keeps a
/// session per connection ends it.
pub fn hangup(id: i32) {
    unsafe { host_hangup(id) }
}

pub enum Exchange {
    Ready(Vec<u8>),
    /// The host is still working. Poll again after `wait` or `wait_dial`.
    Pending,
}

/// Run `call(out, cap, n_out)` growing `out` while it answers 2 ("too small").
/// The same request is sent again; the host or in-module engine keeps the
/// reply for that round, so it does not run twice.
fn grow(mut call: impl FnMut(*mut u8, i32, *mut i32) -> i32) -> (i32, Vec<u8>) {
    let mut cap = FIRST_CAP;
    loop {
        let mut out = vec![0u8; cap];
        let mut n = 0i32;
        let rc = call(out.as_mut_ptr(), cap as i32, &mut n);
        match rc {
            0 => {
                out.truncate((n.max(0) as usize).min(cap));
                return (0, out);
            }
            2 if (n as usize) > cap && (n as usize) <= MAX_REPLY => cap = n as usize,
            2 => return (-1, Vec::new()),
            rc => return (rc, Vec::new()),
        }
    }
}

pub fn exchange(id: i32, class: i32, bytes: &[u8]) -> Result<Exchange, ()> {
    let (rc, reply) = grow(|out, cap, n| unsafe {
        match class {
            CLASS_POSTGRES => host_postgres_wire(id, bytes.as_ptr(), bytes.len() as i32, out, cap, n),
            CLASS_VALKEY => host_valkey_wire(id, bytes.as_ptr(), bytes.len() as i32, out, cap, n),
            _ => host_exchange(id, class, bytes.as_ptr(), bytes.len() as i32, out, cap, n),
        }
    });
    match rc {
        0 => Ok(Exchange::Ready(reply)),
        1 | 3 => Ok(Exchange::Pending),
        _ => Err(()),
    }
}

pub fn wait_dial(id: i32) -> i32 {
    unsafe { host_wait_dial(id) }
}

/// Send on a TLS connection; the first bytes are its ClientHello, and the
/// host connects to the server it names at `port`. `Err` when refused or
/// failed (the app's logs say why).
pub fn stream_write(id: i32, port: u16, bytes: &[u8]) -> Result<(), ()> {
    match unsafe { host_stream_write(id, port as i32, bytes.as_ptr(), bytes.len() as i32) } {
        0 => Ok(()),
        _ => Err(()),
    }
}

pub enum StreamRead {
    Data(usize),
    /// Nothing yet: poll again after `wait`.
    Pending,
    /// The server closed the connection.
    Eof,
    Failed,
}

/// Read what the server sent on a TLS connection into `buf`.
pub fn stream_read(id: i32, buf: &mut [u8]) -> StreamRead {
    match unsafe { host_stream_read(id, buf.as_mut_ptr(), buf.len() as i32) } {
        n if n >= 0 => StreamRead::Data(n as usize),
        -2 => StreamRead::Pending,
        -3 => StreamRead::Eof,
        _ => StreamRead::Failed,
    }
}

pub enum HostBytes {
    Ready(Vec<u8>),
    /// The host is still working. The `i32` is the job id.
    Pending(i32),
}

pub fn sqlite_exec(sql: &[u8], params: &[u8]) -> Result<HostBytes, ()> {
    let mut job = 0i32;
    let (rc, reply) = grow(|out, cap, n| {
        let rc = unsafe {
            host_sqlite_exec(
                sql.as_ptr(),
                sql.len() as i32,
                params.as_ptr(),
                params.len() as i32,
                out,
                cap,
                n,
            )
        };
        if rc == 3 {
            job = unsafe { *n };
        }
        rc
    });
    match rc {
        0 => Ok(HostBytes::Ready(reply)),
        3 => Ok(HostBytes::Pending(job)),
        _ => Err(()),
    }
}

pub fn io_poll(id: i32) -> Result<HostBytes, ()> {
    let (rc, reply) = grow(|out, cap, n| unsafe { host_io_poll(id, out, cap, n) });
    match rc {
        0 => Ok(HostBytes::Ready(reply)),
        3 => Ok(HostBytes::Pending(id)),
        _ => Err(()),
    }
}

/// Starts host file work. `Ok((3, id, _))` is polled with `io_poll`.
pub fn file_io(
    op: i32,
    path: &[u8],
    offset: i64,
    input: &[u8],
    read_len: i32,
) -> Result<(i32, i32, Vec<u8>), ()> {
    let mut id = 0i32;
    let rc = unsafe {
        host_file_io(
            op,
            path.as_ptr(),
            path.len() as i32,
            offset,
            input.as_ptr(),
            input.len() as i32,
            read_len,
            &mut id,
        )
    };
    if rc < 0 {
        Err(())
    } else {
        Ok((rc, id, Vec::new()))
    }
}

/// Nobody waits for host job `id` any more (a timer whose future was
/// dropped before it fired): the host forgets it.
pub fn job_drop(id: i32) {
    unsafe { host_job_drop(id) }
}

/// Starts a host timer. `Ok(id)` is polled with `io_poll` until it is ready.
pub fn timer(ms: i64) -> Result<i32, ()> {
    let mut id = 0i32;
    let rc = unsafe { host_timer(ms, &mut id) };
    if rc < 0 { Err(()) } else { Ok(id) }
}
