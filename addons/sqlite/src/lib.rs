//! Standalone WASI SQLite addon.
//!
//! Built as its own `lacho-sqlite.wasm`. The host instantiates it beside the
//! app guest and preopens the app's sqlite directory at `/data`.
//!
//! Generic addon ABI (all `extern "C"`, little-endian lengths):
//!
//! - `lacho_addon_open() -> i32`
//! - `lacho_addon_call(in_ptr, in_len, out_ptr, out_cap) -> i32`
//! - `lacho_addon_close() / lacho_addon_abandon() / alloc / free`
//!
//! SQLite methods (decoded from the generic call packet):
//! - `exec` args: `{ sql: text, params: list }`
//! - `checkpoint` — fold the WAL into `db.sqlite` so a file copy is complete
//!
//! Several queries at once: the database is in WAL mode with one primary
//! connection and a few read-only ones (`lacho_addon_call_on`, one host
//! thread each). The host runs one of those threads at a time and they hand
//! over every [`YIELD_EVERY`] VM steps, so a slow query does not hold up
//! the others.

use std::cell::UnsafeCell;
use std::ffi::c_int;
use std::slice;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;

use anyhow::{anyhow, bail, Context, Result};
use lacho_addon_protocol::{decode_call, encode_reply, Call, Reply, Value};
use rusqlite::types::Value as SqlValue;
use rusqlite::{ffi, params_from_iter, Connection, OpenFlags, Statement};

const DB_PATH: &str = "/sqlite/db.sqlite";

/// Connections to the one database. Slot 0 is the primary: every write,
/// every transaction and every statement that changes connection state runs
/// there. The others only read, each on a thread of its own.
const SLOTS: usize = 4;
/// C stack of a reader slot's thread (the primary has the module's own).
const READER_STACK: usize = 256 * 1024;
/// VM steps between two yields to the app's other queries.
const YIELD_EVERY: c_int = 1000;
/// `lacho_addon_call_on`: this statement has to run on the primary.
const NEEDS_PRIMARY: i32 = -9;

/// The host runs one thread of this engine at a time and switches between
/// them only inside [`engine_yield`], so a slot is touched by one thread and
/// nothing here is entered twice at once.
struct Slots {
    conns: UnsafeCell<[Option<Connection>; SLOTS]>,
    stacks: UnsafeCell<[usize; SLOTS]>,
}

unsafe impl Sync for Slots {}

static SLOTS_STATE: Slots = Slots {
    conns: UnsafeCell::new([const { None }; SLOTS]),
    stacks: UnsafeCell::new([0; SLOTS]),
};

/// The primary has an open transaction: readers would not see its writes.
static PRIMARY_IN_TXN: AtomicBool = AtomicBool::new(false);
/// The primary's connection state differs from a fresh one (an attached
/// database, a temp object, a session PRAGMA): only it can answer.
static READERS_OFF: AtomicBool = AtomicBool::new(false);

#[link(wasm_import_module = "lacho_host")]
extern "C" {
    /// Let another thread of this engine run. Returns when it is this
    /// thread's turn again.
    fn engine_yield();
}

extern "C" {
    fn fcntl(fd: c_int, cmd: c_int, ...) -> c_int;
}

/// `fcntl` for SQLite's unix VFS. WASI has no advisory file locks, and this
/// engine is the only process that opens the database: lock requests succeed
/// (SQLite still tracks locks between its own connections).
unsafe extern "C" fn lacho_fcntl(fd: c_int, cmd: c_int, va: *const c_int) -> c_int {
    // F_GETLK, F_SETLK, F_SETLKW as sqlite3.c defines them for WASI.
    const LOCK_CMDS: [c_int; 3] = [12, 13, 14];
    // F_SETFD and F_SETFL take an int.
    const INT_CMDS: [c_int; 2] = [2, 4];
    if LOCK_CMDS.contains(&cmd) {
        return 0;
    }
    let arg = if INT_CMDS.contains(&cmd) && !va.is_null() { *va } else { 0 };
    fcntl(fd, cmd, arg)
}

/// The VFS that keeps the wal-index on the heap, with [`lacho_fcntl`].
fn use_excl_vfs() -> Result<()> {
    static DONE: AtomicBool = AtomicBool::new(false);
    if DONE.load(Ordering::Relaxed) {
        return Ok(());
    }
    unsafe {
        let vfs = ffi::sqlite3_vfs_find(c"unix-excl".as_ptr());
        if vfs.is_null() {
            bail!("sqlite has no unix-excl vfs");
        }
        let set = (*vfs).xSetSystemCall.ok_or_else(|| anyhow!("unix-excl has no system call table"))?;
        let call: unsafe extern "C" fn() = std::mem::transmute(
            lacho_fcntl as unsafe extern "C" fn(c_int, c_int, *const c_int) -> c_int,
        );
        let rc = set(vfs, c"fcntl".as_ptr(), Some(call));
        if rc != ffi::SQLITE_OK {
            bail!("sqlite refused the fcntl override ({rc})");
        }
    }
    DONE.store(true, Ordering::Relaxed);
    Ok(())
}

fn wire_to_sql(v: &Value) -> Result<SqlValue> {
    Ok(match v {
        Value::Null => SqlValue::Null,
        Value::Bool(value) => SqlValue::Integer(i64::from(*value)),
        Value::Integer(value) => SqlValue::Integer(*value),
        Value::Real(value) => SqlValue::Real(*value),
        Value::Text(value) => SqlValue::Text(String::from_utf8_lossy(value).into_owned()),
        Value::Bytes(value) => SqlValue::Blob(value.clone()),
        other => bail!("unsupported SQL param type: {other:?}"),
    })
}

fn row_to_wire(row: &rusqlite::Row<'_>) -> Result<Vec<Value>> {
    let mut values = Vec::with_capacity(row.as_ref().column_count());
    for i in 0..row.as_ref().column_count() {
        let v = row.get_ref(i)?;
        values.push(match v {
            rusqlite::types::ValueRef::Null => Value::Null,
            rusqlite::types::ValueRef::Integer(value) => Value::Integer(value),
            rusqlite::types::ValueRef::Real(value) => Value::Real(value),
            rusqlite::types::ValueRef::Text(value) => Value::Text(value.to_vec()),
            rusqlite::types::ValueRef::Blob(value) => Value::Bytes(value.to_vec()),
        });
    }
    Ok(values)
}

fn conn(slot: usize) -> Option<&'static Connection> {
    // SAFETY: see [`Slots`].
    unsafe { (&(*SLOTS_STATE.conns.get()))[slot].as_ref() }
}

/// A busy database: let the thread that holds it run, then try again.
fn busy(tries: i32) -> bool {
    unsafe { engine_yield() };
    tries < 10_000
}

/// Open `slot`'s connection (once).
fn open_conn(slot: usize) -> Result<&'static Connection> {
    if let Some(conn) = conn(slot) {
        return Ok(conn);
    }
    use_excl_vfs()?;
    let conn = Connection::open_with_flags_and_vfs(DB_PATH, OpenFlags::default(), "unix-excl")
        .with_context(|| format!("open {DB_PATH}"))?;
    conn.busy_handler(Some(busy)).context("busy handler")?;
    if slot == 0 {
        // WAL: readers on the other slots never wait for a write here, and a
        // write never waits for them.
        let mode: String = conn
            .query_row("PRAGMA journal_mode=WAL", [], |r| r.get(0))
            .context("journal_mode")?;
        if !mode.eq_ignore_ascii_case("wal") {
            bail!("sqlite journal_mode is `{mode}`, not wal");
        }
        conn.pragma_update(None, "synchronous", "FULL")
            .context("synchronous")?;
        eprintln!("[lacho-sqlite] open {DB_PATH} journal_mode={mode}");
    } else {
        conn.pragma_update(None, "query_only", "ON").context("query_only")?;
        conn.pragma_update(None, "cache_size", -512).context("cache_size")?;
    }
    conn.progress_handler(
        YIELD_EVERY,
        Some(|| {
            unsafe { engine_yield() };
            false
        }),
    );
    // SAFETY: see [`Slots`].
    unsafe {
        (&mut (*SLOTS_STATE.conns.get()))[slot] = Some(conn);
    }
    Ok(self::conn(slot).expect("just opened"))
}

fn open_db() -> Result<()> {
    if conn(0).is_some() {
        return Ok(());
    }
    // Left by builds that locked the database with a dot-file.
    let _ = std::fs::remove_dir_all(format!("{DB_PATH}.lock"));
    open_conn(0).map(|_| ())
}

fn take_conns() -> [Option<Connection>; SLOTS] {
    PRIMARY_IN_TXN.store(false, Ordering::Relaxed);
    READERS_OFF.store(false, Ordering::Relaxed);
    // SAFETY: see [`Slots`].
    unsafe { std::mem::replace(&mut *SLOTS_STATE.conns.get(), [const { None }; SLOTS]) }
}

fn close_db() -> Result<()> {
    let mut conns = take_conns();
    // Readers first: the last connection to close folds the WAL.
    for slot in (0..SLOTS).rev() {
        conns[slot] = None;
    }
    Ok(())
}

/// The connections belong to a memory image whose files are gone from this
/// process: drop them without touching those files.
fn abandon_db() -> Result<()> {
    for conn in take_conns().into_iter().flatten() {
        std::mem::forget(conn);
    }
    let _ = std::fs::remove_dir_all(format!("{DB_PATH}.lock"));
    Ok(())
}

/// The statement's first word, upper case.
fn first_word(sql: &str) -> String {
    sql.trim_start()
        .chars()
        .take_while(|c| c.is_ascii_alphabetic())
        .map(|c| c.to_ascii_uppercase())
        .collect()
}

/// PRAGMAs that set something only the database file or the primary's own
/// bookkeeping holds; a reader's answers stay the same after them.
const FILE_PRAGMAS: [&str; 16] = [
    "journal_mode",
    "synchronous",
    "wal_autocheckpoint",
    "wal_checkpoint",
    "busy_timeout",
    "foreign_keys",
    "cache_size",
    "optimize",
    "user_version",
    "application_id",
    "auto_vacuum",
    "journal_size_limit",
    "mmap_size",
    "page_size",
    "secure_delete",
    "incremental_vacuum",
];

/// The primary is about to run `sql`: does it change what only this
/// connection sees?
fn changes_session(sql: &str) -> bool {
    let word = first_word(sql);
    match word.as_str() {
        "ATTACH" | "DETACH" => true,
        "CREATE" => {
            let upper = sql.to_ascii_uppercase();
            upper.contains(" TEMP ") || upper.contains(" TEMPORARY ")
        }
        "PRAGMA" => {
            if !sql.contains('=') && !sql.contains('(') {
                return false;
            }
            let lower = sql.to_ascii_lowercase();
            let rest = lower.trim_start().trim_start_matches("pragma").trim_start();
            let ident = rest.split(['=', '(', ' ', ';']).next().unwrap_or("");
            let name = ident.rsplit('.').next().unwrap_or(ident);
            // Out of WAL, a reader would hold the database against a write.
            if name == "journal_mode" && !lower.contains("wal") {
                return true;
            }
            !FILE_PRAGMAS.contains(&name)
        }
        _ => false,
    }
}

/// A reader may try `sql`: a plain read while the primary has no open
/// transaction and no state of its own.
fn reader_may_try(sql: &str) -> bool {
    if PRIMARY_IN_TXN.load(Ordering::Relaxed) || READERS_OFF.load(Ordering::Relaxed) {
        return false;
    }
    if !matches!(first_word(sql).as_str(), "SELECT" | "WITH" | "VALUES" | "EXPLAIN") {
        return false;
    }
    // These read the connection that wrote, not the database.
    let lower = sql.to_ascii_lowercase();
    !(lower.contains("last_insert_rowid") || lower.contains("changes("))
}

fn sql_params(params: &[Value]) -> Result<Vec<SqlValue>> {
    params.iter().map(wire_to_sql).collect()
}

fn run_query(stmt: &mut Statement<'_>, params: &[SqlValue]) -> Result<Value> {
    let cols: Vec<Value> = stmt
        .column_names()
        .iter()
        .map(|s| Value::Text((*s).as_bytes().to_vec()))
        .collect();
    let mut rows_out = Vec::new();
    let mut rows = stmt.query(params_from_iter(params.iter()))?;
    while let Some(row) = rows.next()? {
        rows_out.push(Value::List(row_to_wire(row)?));
    }
    Ok(Value::Map(vec![
        ("columns".into(), Value::List(cols)),
        ("rows".into(), Value::List(rows_out)),
        ("changes".into(), Value::Integer(0)),
        ("last_insert_rowid".into(), Value::Integer(0)),
    ]))
}

fn run_stmt(conn: &Connection, sql: &str, params: &[Value]) -> Result<Value> {
    let sql_params = sql_params(params)?;
    let trimmed = sql.trim_start();
    let upper = trimmed.to_ascii_uppercase();
    let is_query = upper.starts_with("SELECT")
        || upper.starts_with("WITH")
        || upper.starts_with("PRAGMA")
        || upper.contains(" RETURNING ");

    if is_query {
        let mut stmt = conn.prepare(sql)?;
        run_query(&mut stmt, &sql_params)
    } else if params.is_empty() {
        conn.execute_batch(sql)?;
        Ok(Value::Map(vec![
            ("columns".into(), Value::List(Vec::new())),
            ("rows".into(), Value::List(Vec::new())),
            ("changes".into(), Value::Integer(conn.changes() as i64)),
            (
                "last_insert_rowid".into(),
                Value::Integer(conn.last_insert_rowid()),
            ),
        ]))
    } else {
        conn.execute(sql, params_from_iter(sql_params.iter()))?;
        Ok(Value::Map(vec![
            ("columns".into(), Value::List(Vec::new())),
            ("rows".into(), Value::List(Vec::new())),
            ("changes".into(), Value::Integer(conn.changes() as i64)),
            (
                "last_insert_rowid".into(),
                Value::Integer(conn.last_insert_rowid()),
            ),
        ]))
    }
}

/// One statement on the primary.
fn exec_primary(sql: &str, params: &[Value]) -> Result<Value> {
    let conn = conn(0).ok_or_else(|| anyhow!("sqlite is not open"))?;
    if changes_session(sql) {
        READERS_OFF.store(true, Ordering::Relaxed);
    }
    let result = run_stmt(conn, sql, params);
    PRIMARY_IN_TXN.store(!conn.is_autocommit(), Ordering::Relaxed);
    result
}

/// One read on a reader slot. `None`: the primary has to run it (not a plain
/// read, or anything went wrong here; the primary gives the real answer).
fn exec_reader(slot: usize, sql: &str, params: &[Value]) -> Option<Value> {
    if !reader_may_try(sql) {
        return None;
    }
    let conn = open_conn(slot).ok()?;
    let mut stmt = conn.prepare(sql).ok()?;
    if !stmt.readonly() {
        return None;
    }
    let params = sql_params(params).ok()?;
    run_query(&mut stmt, &params).ok()
}

fn exec_args(call: &Call) -> Result<(String, Vec<Value>)> {
    let sql = call
        .args
        .map_get("sql")
        .and_then(Value::as_text_str)
        .ok_or_else(|| anyhow!("exec requires sql text"))?;
    if sql.is_empty() {
        bail!("empty sql");
    }
    let params = match call.args.map_get("params") {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::List(values)) => values.clone(),
        Some(_) => bail!("exec params must be a list"),
    };
    Ok((sql.to_string(), params))
}

fn handle_call(call: &Call) -> Result<Value> {
    match call.method.as_str() {
        "exec" => {
            let (sql, params) = exec_args(call)?;
            exec_primary(&sql, &params)
        }
        "checkpoint" => {
            let conn = conn(0).ok_or_else(|| anyhow!("not open"))?;
            conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE)")?;
            Ok(Value::Null)
        }
        other => bail!("unknown sqlite method `{other}`"),
    }
}

fn write_out(out_ptr: *mut u8, out_cap: u32, bytes: &[u8]) -> i32 {
    if out_ptr.is_null() || bytes.len() > out_cap as usize {
        return -4;
    }
    unsafe {
        slice::from_raw_parts_mut(out_ptr, bytes.len()).copy_from_slice(bytes);
    }
    bytes.len() as i32
}

fn encode_error(message: impl Into<String>) -> Vec<u8> {
    encode_reply(&Reply::Err(message.into())).unwrap_or_default()
}

#[no_mangle]
pub extern "C" fn lacho_addon_open() -> i32 {
    match open_db() {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("[lacho-sqlite] open failed: {e:#}");
            -3
        }
    }
}

#[no_mangle]
pub extern "C" fn lacho_addon_close() -> i32 {
    match close_db() {
        Ok(()) => 0,
        Err(_) => -3,
    }
}

#[no_mangle]
pub extern "C" fn lacho_addon_abandon() -> i32 {
    match abandon_db() {
        Ok(()) => 0,
        Err(_) => -3,
    }
}

/// Execute one generic addon call. Returns response length, or negative errno.
#[no_mangle]
pub extern "C" fn lacho_addon_call(
    in_ptr: *const u8,
    in_len: u32,
    out_ptr: *mut u8,
    out_cap: u32,
) -> i32 {
    if in_ptr.is_null() || in_len == 0 {
        return write_out(out_ptr, out_cap, &encode_error("empty request"));
    }
    if conn(0).is_none() {
        return -2;
    }

    let input = unsafe { slice::from_raw_parts(in_ptr, in_len as usize) };
    let call = match decode_call(input) {
        Ok(call) => call,
        Err(e) => return write_out(out_ptr, out_cap, &encode_error(format!("bad packet: {e}"))),
    };

    let reply = match handle_call(&call) {
        Ok(value) => Reply::Ok(value),
        Err(e) => Reply::Err(format!("{e:#}")),
    };
    match encode_reply(&reply) {
        Ok(bytes) => write_out(out_ptr, out_cap, &bytes),
        Err(e) => write_out(
            out_ptr,
            out_cap,
            &encode_error(format!("encode reply: {e}")),
        ),
    }
}

/// [`lacho_addon_call`] on connection `slot`, from that slot's thread. A
/// reader slot answers plain reads; for anything else it returns
/// `NEEDS_PRIMARY` and has changed nothing.
#[no_mangle]
pub extern "C" fn lacho_addon_call_on(
    slot: u32,
    in_ptr: *const u8,
    in_len: u32,
    out_ptr: *mut u8,
    out_cap: u32,
) -> i32 {
    let slot = slot as usize;
    if slot == 0 {
        return lacho_addon_call(in_ptr, in_len, out_ptr, out_cap);
    }
    if slot >= SLOTS || in_ptr.is_null() || in_len == 0 || conn(0).is_none() {
        return NEEDS_PRIMARY;
    }
    let input = unsafe { slice::from_raw_parts(in_ptr, in_len as usize) };
    let Ok(call) = decode_call(input) else {
        return NEEDS_PRIMARY;
    };
    if call.method != "exec" {
        return NEEDS_PRIMARY;
    }
    let Ok((sql, params)) = exec_args(&call) else {
        return NEEDS_PRIMARY;
    };
    let Some(value) = exec_reader(slot, &sql, &params) else {
        return NEEDS_PRIMARY;
    };
    match encode_reply(&Reply::Ok(value)) {
        Ok(bytes) => write_out(out_ptr, out_cap, &bytes),
        Err(_) => NEEDS_PRIMARY,
    }
}

/// Top of the C stack for `slot`'s thread; 0 for the primary (it runs on
/// the module's own stack) or a slot that does not exist. The same address
/// every time, so it also holds after a memory image comes back.
#[no_mangle]
pub extern "C" fn lacho_addon_stack(slot: u32) -> i32 {
    let slot = slot as usize;
    if slot == 0 || slot >= SLOTS {
        return 0;
    }
    // SAFETY: see [`Slots`].
    let stacks = unsafe { &mut *SLOTS_STATE.stacks.get() };
    if stacks[slot] == 0 {
        let base = lacho_addon_alloc(READER_STACK as u32) as usize;
        if base == 0 {
            return 0;
        }
        // The stack grows down; 16-byte aligned like the linker's own.
        stacks[slot] = (base + READER_STACK) & !15;
    }
    stacks[slot] as i32
}

/// Reader slots this engine has, beside the primary.
#[no_mangle]
pub extern "C" fn lacho_addon_readers() -> i32 {
    (SLOTS - 1) as i32
}

/// Guest frame in, guest frame out. Pointers are this module's memory.
/// Returns 0, 2 when `out_cap` is short (`*n_out` = needed), or -1.
#[no_mangle]
pub unsafe extern "C" fn lacho_sqlite_query(
    sql_ptr: i32,
    sql_len: i32,
    params_ptr: i32,
    params_len: i32,
    out_ptr: i32,
    out_cap: i32,
    n_out: i32,
) -> i32 {
    if sql_ptr < 0 || sql_len <= 0 || out_ptr < 0 || out_cap < 0 || n_out < 0 {
        return -1;
    }
    if open_db().is_err() {
        return write_frame(out_ptr, out_cap, n_out, &error_frame("open failed"));
    }
    let sql_bytes = guest_bytes(sql_ptr, sql_len);
    let params_bytes = if params_len <= 0 || params_ptr < 0 {
        Vec::new()
    } else {
        guest_bytes(params_ptr, params_len)
    };
    // The caller retries a short buffer with the same request: hand back the
    // kept reply instead of running the statement a second time.
    let key = retry_key(&sql_bytes, &params_bytes);
    if let Some(frame) = take_pending(&key) {
        return write_kept(out_ptr, out_cap, n_out, key, frame);
    }
    let sql = match std::str::from_utf8(&sql_bytes) {
        Ok(sql) => sql,
        Err(_) => return write_frame(out_ptr, out_cap, n_out, &error_frame("sql is not utf-8")),
    };
    let params = if params_bytes.is_empty() {
        Vec::new()
    } else {
        match decode_params(&params_bytes) {
            Ok(params) => params,
            Err(message) => return write_frame(out_ptr, out_cap, n_out, &error_frame(message)),
        }
    };
    let frame = match exec_sql(sql, &params) {
        Ok(value) => ok_frame(&value),
        Err(e) => error_frame(&format!("{e:#}")),
    };
    write_kept(out_ptr, out_cap, n_out, key, frame)
}

/// One reply that did not fit, for the caller's immediate retry.
static PENDING: Mutex<Option<(Vec<u8>, Vec<u8>)>> = Mutex::new(None);

fn retry_key(sql: &[u8], params: &[u8]) -> Vec<u8> {
    let mut key = Vec::with_capacity(sql.len() + params.len() + 4);
    key.extend_from_slice(&(sql.len() as u32).to_le_bytes());
    key.extend_from_slice(sql);
    key.extend_from_slice(params);
    key
}

/// The kept reply when `key` is the retried request. Any other call drops it,
/// so a later identical statement runs again.
fn take_pending(key: &[u8]) -> Option<Vec<u8>> {
    let mut guard = PENDING.lock().ok()?;
    match guard.take() {
        Some((k, frame)) if k == key => Some(frame),
        _ => None,
    }
}

fn write_kept(out_ptr: i32, out_cap: i32, n_out: i32, key: Vec<u8>, frame: Vec<u8>) -> i32 {
    let rc = write_frame(out_ptr, out_cap, n_out, &frame);
    if rc == 2 {
        if let Ok(mut guard) = PENDING.lock() {
            *guard = Some((key, frame));
        }
    }
    rc
}

fn guest_bytes(ptr: i32, len: i32) -> Vec<u8> {
    let len = len as usize;
    let mut out = vec![0u8; len];
    unsafe {
        // Wasm address 0 is a real byte. slice::from_raw_parts treats it as null
        // and the query then reaches SQLite as a null statement.
        let src = std::hint::black_box(ptr as u32) as *const u8;
        for (i, byte) in out.iter_mut().enumerate() {
            *byte = std::ptr::read_volatile(src.add(i));
        }
    }
    out
}

fn exec_sql(sql: &str, params: &[Value]) -> Result<Value> {
    exec_primary(sql, params)
}

fn write_frame(out_ptr: i32, out_cap: i32, n_out: i32, frame: &[u8]) -> i32 {
    guest_write(n_out, &(frame.len() as i32).to_le_bytes());
    if frame.len() > out_cap as usize {
        return 2;
    }
    guest_write(out_ptr, frame);
    0
}

fn guest_write(ptr: i32, bytes: &[u8]) {
    unsafe {
        let dst = std::hint::black_box(ptr as u32) as *mut u8;
        for (i, byte) in bytes.iter().enumerate() {
            std::ptr::write_volatile(dst.add(i), *byte);
        }
    }
}

fn error_frame(message: &str) -> Vec<u8> {
    let mut out = vec![1];
    put_bytes(&mut out, message.as_bytes());
    out
}

fn ok_frame(value: &Value) -> Vec<u8> {
    let columns = value.map_get("columns").and_then(Value::as_list);
    let rows = value.map_get("rows").and_then(Value::as_list);
    let changes = value.map_get("changes").and_then(Value::as_i64).unwrap_or(0);
    let rowid = value
        .map_get("last_insert_rowid")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let mut out = vec![0];
    out.extend_from_slice(&changes.to_le_bytes());
    out.extend_from_slice(&rowid.to_le_bytes());
    let cols = columns.unwrap_or(&[]);
    put_u32(&mut out, cols.len());
    for col in cols {
        put_bytes(&mut out, col.as_text_str().unwrap_or_default().as_bytes());
    }
    let rows = rows.unwrap_or(&[]);
    put_u32(&mut out, rows.len());
    for row in rows {
        let cells = row.as_list().unwrap_or(&[]);
        for cell in cells {
            put_cell(&mut out, cell);
        }
        for _ in cells.len()..cols.len() {
            out.push(0);
        }
    }
    out
}

fn put_cell(out: &mut Vec<u8>, value: &Value) {
    match value {
        Value::Null | Value::List(_) | Value::Map(_) => out.push(0),
        Value::Bool(value) => {
            out.push(1);
            out.extend_from_slice(&i64::from(*value).to_le_bytes());
        }
        Value::Integer(value) => {
            out.push(1);
            out.extend_from_slice(&value.to_le_bytes());
        }
        Value::Real(value) => {
            out.push(2);
            out.extend_from_slice(&value.to_le_bytes());
        }
        Value::Text(value) => {
            out.push(3);
            put_bytes(out, value);
        }
        Value::Bytes(value) => {
            out.push(4);
            put_bytes(out, value);
        }
    }
}

fn put_u32(out: &mut Vec<u8>, n: usize) {
    out.extend_from_slice(&(n as u32).to_le_bytes());
}

fn put_bytes(out: &mut Vec<u8>, bytes: &[u8]) {
    put_u32(out, bytes.len());
    out.extend_from_slice(bytes);
}

fn decode_params(bytes: &[u8]) -> Result<Vec<Value>, &'static str> {
    if bytes.is_empty() {
        return Ok(Vec::new());
    }
    let mut i = 0usize;
    let n = read_u32(bytes, &mut i)? as usize;
    let mut out = Vec::with_capacity(n);
    for _ in 0..n {
        let kind = *bytes.get(i).ok_or("truncated param")?;
        i += 1;
        out.push(match kind {
            0 => Value::Null,
            1 => Value::Integer(read_i64(bytes, &mut i)?),
            2 => Value::Real(f64::from_le_bytes(read_n::<8>(bytes, &mut i)?)),
            3 => Value::Text(read_blob(bytes, &mut i)?),
            4 => Value::Bytes(read_blob(bytes, &mut i)?),
            _ => return Err("unknown param"),
        });
    }
    Ok(out)
}

fn read_u32(bytes: &[u8], i: &mut usize) -> Result<u32, &'static str> {
    Ok(u32::from_le_bytes(read_n::<4>(bytes, i)?))
}

fn read_i64(bytes: &[u8], i: &mut usize) -> Result<i64, &'static str> {
    Ok(i64::from_le_bytes(read_n::<8>(bytes, i)?))
}

fn read_blob(bytes: &[u8], i: &mut usize) -> Result<Vec<u8>, &'static str> {
    let n = read_u32(bytes, i)? as usize;
    let end = i.checked_add(n).ok_or("truncated blob")?;
    let bytes = bytes.get(*i..end).ok_or("truncated blob")?.to_vec();
    *i = end;
    Ok(bytes)
}

fn read_n<const N: usize>(bytes: &[u8], i: &mut usize) -> Result<[u8; N], &'static str> {
    let end = i.checked_add(N).ok_or("truncated")?;
    let chunk = bytes.get(*i..end).ok_or("truncated")?;
    let mut out = [0u8; N];
    out.copy_from_slice(chunk);
    *i = end;
    Ok(out)
}

#[no_mangle]
pub extern "C" fn lacho_addon_alloc(size: u32) -> *mut u8 {
    let mut buf = Vec::<u8>::with_capacity(size as usize);
    let ptr = buf.as_mut_ptr();
    std::mem::forget(buf);
    ptr
}

#[no_mangle]
pub unsafe extern "C" fn lacho_addon_free(ptr: *mut u8, size: u32) {
    if ptr.is_null() {
        return;
    }
    let _ = Vec::from_raw_parts(ptr, 0, size as usize);
}
