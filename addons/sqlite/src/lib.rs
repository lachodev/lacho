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

use std::slice;
use std::sync::Mutex;

use anyhow::{anyhow, bail, Context, Result};
use lacho_addon_protocol::{decode_call, encode_reply, Call, Reply, Value};
use rusqlite::types::Value as SqlValue;
use rusqlite::{params_from_iter, Connection};

const DB_PATH: &str = "/sqlite/db.sqlite";

static DB: Mutex<Option<Connection>> = Mutex::new(None);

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

fn open_db() -> Result<()> {
    let mut guard = DB.lock().map_err(|_| anyhow!("db lock poisoned"))?;
    if guard.is_some() {
        return Ok(());
    }

    let _ = std::fs::remove_dir_all(format!("{DB_PATH}.lock"));

    let conn = Connection::open(DB_PATH).with_context(|| format!("open {DB_PATH}"))?;

    let mode: String = conn
        .query_row("PRAGMA journal_mode=WAL", [], |r| r.get(0))
        .context("journal_mode")?;
    let _lock: String = conn
        .query_row("PRAGMA locking_mode=EXCLUSIVE", [], |r| r.get(0))
        .context("locking_mode")?;
    conn.pragma_update(None, "synchronous", "FULL")
        .context("synchronous")?;
    conn.execute_batch("BEGIN IMMEDIATE; COMMIT;")
        .context("begin")?;

    eprintln!("[lacho-sqlite] open {DB_PATH} journal_mode={mode}");
    *guard = Some(conn);
    Ok(())
}

fn close_db() -> Result<()> {
    let mut guard = DB.lock().map_err(|_| anyhow!("db lock poisoned"))?;
    *guard = None;
    Ok(())
}

fn abandon_db() -> Result<()> {
    let mut guard = DB.lock().map_err(|_| anyhow!("db lock poisoned"))?;
    if let Some(conn) = guard.take() {
        std::mem::forget(conn);
    }
    let _ = std::fs::remove_dir_all(format!("{DB_PATH}.lock"));
    Ok(())
}

fn run_stmt(conn: &Connection, sql: &str, params: &[Value]) -> Result<Value> {
    let sql_params: Result<Vec<SqlValue>> = params.iter().map(wire_to_sql).collect();
    let sql_params = sql_params?;
    let trimmed = sql.trim_start();
    let upper = trimmed.to_ascii_uppercase();
    let is_query = upper.starts_with("SELECT")
        || upper.starts_with("WITH")
        || upper.starts_with("PRAGMA")
        || upper.contains(" RETURNING ");

    if is_query {
        let mut stmt = conn.prepare(sql)?;
        let cols: Vec<Value> = stmt
            .column_names()
            .iter()
            .map(|s| Value::Text((*s).as_bytes().to_vec()))
            .collect();
        let mut rows_out = Vec::new();
        let mut rows = stmt.query(params_from_iter(sql_params.iter()))?;
        while let Some(row) = rows.next()? {
            rows_out.push(Value::List(row_to_wire(row)?));
        }
        Ok(Value::Map(vec![
            ("columns".into(), Value::List(cols)),
            ("rows".into(), Value::List(rows_out)),
            ("changes".into(), Value::Integer(0)),
            ("last_insert_rowid".into(), Value::Integer(0)),
        ]))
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

fn handle_call(call: &Call) -> Result<Value> {
    match call.method.as_str() {
        "exec" => {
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
            let guard = DB.lock().map_err(|_| anyhow!("db lock poisoned"))?;
            let conn = guard.as_ref().ok_or_else(|| anyhow!("not open"))?;
            run_stmt(conn, &sql, &params)
        }
        "checkpoint" => {
            let guard = DB.lock().map_err(|_| anyhow!("db lock poisoned"))?;
            let conn = guard.as_ref().ok_or_else(|| anyhow!("not open"))?;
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
    if DB
        .lock()
        .ok()
        .and_then(|g| g.as_ref().map(|_| ()))
        .is_none()
    {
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
    let guard = DB.lock().map_err(|_| anyhow!("db lock poisoned"))?;
    let conn = guard.as_ref().ok_or_else(|| anyhow!("sqlite is not open"))?;
    run_stmt(conn, sql, params)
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
