//! One `sqlite3_step` from a guest, answered by the sqlite addon's `exec`.

use anyhow::{anyhow, Result};
use lacho_addon_protocol::{decode_reply, encode_call, Call, Reply, Value};
use lacho_guest_io::abi;

use crate::ops::{self, OpEnv};

const NULL: u8 = 0;
const INT: u8 = 1;
const REAL: u8 = 2;
const TEXT: u8 = 3;
const BLOB: u8 = 4;

/// Reply frame: status byte, then either an error string or columns and rows.
pub(crate) fn exec(ops: &OpEnv, sql: &[u8], params_blob: &[u8]) -> Result<Vec<u8>> {
    let sql = std::str::from_utf8(sql).map_err(|_| anyhow!("sql is not utf-8"))?;
    let params = decode_params(params_blob).map_err(|e| anyhow!(e))?;
    let packet = encode_call(&Call {
        method: "exec".into(),
        args: Value::Map(vec![
            ("sql".into(), Value::Text(sql.as_bytes().to_vec())),
            ("params".into(), Value::List(params)),
        ]),
    })
    .map_err(|e| anyhow!("{e}"))?;
    let payload = abi::encode_addon_op("sqlite", &packet);
    let (status, reply) = ops::run(ops, abi::OP_ADDON, &payload);
    if status != abi::STATUS_OK {
        return Ok(error_frame(&String::from_utf8_lossy(&reply)));
    }
    match decode_reply(&reply).map_err(|e| anyhow!("{e}"))? {
        Reply::Err(message) => Ok(error_frame(&message)),
        Reply::Ok(value) => Ok(ok_frame(&value)),
    }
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
            NULL => Value::Null,
            INT => Value::Integer(read_i64(bytes, &mut i)?),
            REAL => Value::Real(f64::from_le_bytes(
                read_n::<8>(bytes, &mut i)?.try_into().unwrap(),
            )),
            TEXT => Value::Text(read_blob(bytes, &mut i)?),
            BLOB => Value::Bytes(read_blob(bytes, &mut i)?),
            _ => return Err("unknown param"),
        });
    }
    Ok(out)
}

fn ok_frame(value: &Value) -> Vec<u8> {
    let columns = value.map_get("columns").and_then(Value::as_list);
    let rows = value.map_get("rows").and_then(Value::as_list);
    let changes = value
        .map_get("changes")
        .and_then(Value::as_i64)
        .unwrap_or(0);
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
        let name = col.as_text_str().unwrap_or_default();
        put_bytes(&mut out, name.as_bytes());
    }
    let rows = rows.unwrap_or(&[]);
    put_u32(&mut out, rows.len());
    for row in rows {
        let cells = row.as_list().unwrap_or(&[]);
        for cell in cells {
            put_cell(&mut out, cell);
        }
        for _ in cells.len()..cols.len() {
            out.push(NULL);
        }
    }
    out
}

fn error_frame(message: &str) -> Vec<u8> {
    let mut out = vec![1];
    put_bytes(&mut out, message.as_bytes());
    out
}

fn put_cell(out: &mut Vec<u8>, value: &Value) {
    match value {
        Value::Null | Value::List(_) | Value::Map(_) => out.push(NULL),
        Value::Bool(value) => {
            out.push(INT);
            out.extend_from_slice(&i64::from(*value).to_le_bytes());
        }
        Value::Integer(value) => {
            out.push(INT);
            out.extend_from_slice(&value.to_le_bytes());
        }
        Value::Real(value) => {
            out.push(REAL);
            out.extend_from_slice(&value.to_le_bytes());
        }
        Value::Text(value) => {
            out.push(TEXT);
            put_bytes(out, value);
        }
        Value::Bytes(value) => {
            out.push(BLOB);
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

fn read_u32(bytes: &[u8], i: &mut usize) -> Result<u32, &'static str> {
    Ok(u32::from_le_bytes(
        read_n::<4>(bytes, i)?.try_into().unwrap(),
    ))
}

fn read_i64(bytes: &[u8], i: &mut usize) -> Result<i64, &'static str> {
    Ok(i64::from_le_bytes(
        read_n::<8>(bytes, i)?.try_into().unwrap(),
    ))
}

fn read_blob(bytes: &[u8], i: &mut usize) -> Result<Vec<u8>, &'static str> {
    let n = read_u32(bytes, i)? as usize;
    let end = i.checked_add(n).ok_or("truncated blob")?;
    let slice = bytes.get(*i..end).ok_or("truncated blob")?;
    *i = end;
    Ok(slice.to_vec())
}

fn read_n<const N: usize>(bytes: &[u8], i: &mut usize) -> Result<[u8; N], &'static str> {
    let end = i.checked_add(N).ok_or("truncated")?;
    let slice = bytes.get(*i..end).ok_or("truncated")?;
    *i = end;
    slice.try_into().map_err(|_| "truncated")
}
