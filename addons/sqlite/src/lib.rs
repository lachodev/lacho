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

const DB_PATH: &str = "/data/db.sqlite";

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
        .unwrap_or_else(|_| "delete".into());
    let _: String = conn
        .query_row("PRAGMA locking_mode=EXCLUSIVE", [], |r| r.get(0))
        .unwrap_or_else(|_| "normal".into());
    let _ = conn.pragma_update(None, "synchronous", "FULL");
    let _ = conn.execute_batch("BEGIN IMMEDIATE; COMMIT;");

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
