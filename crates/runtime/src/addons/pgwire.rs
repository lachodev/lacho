//! Minimal Postgres frontend/backend framing for the host SQL door.
//!
//! The host stays SQL-blind: it only turns backend message bytes from the
//! addon into JSON for HTTP, or forwards raw wire bytes for `psql`.

use serde_json::{json, Value};

/// Encode a simple-query frontend `Q` message.
pub fn encode_query(sql: &str) -> Vec<u8> {
    let mut body = sql.as_bytes().to_vec();
    if !sql.trim_end().ends_with(';') {
        body.push(b';');
    }
    body.push(0);
    let len = u32::try_from(4 + body.len()).unwrap_or(u32::MAX);
    let mut out = Vec::with_capacity(5 + body.len());
    out.push(b'Q');
    out.extend_from_slice(&len.to_be_bytes());
    out.extend_from_slice(&body);
    out
}

/// Decode a simple-query backend stream into `{ ok, columns, rows, command }`.
pub fn decode_simple(bytes: &[u8]) -> Result<Value, String> {
    let mut i = 0usize;
    let mut columns: Vec<String> = Vec::new();
    let mut rows: Vec<Value> = Vec::new();
    let mut command = String::new();
    let mut error: Option<String> = None;

    while i < bytes.len() {
        let typ = bytes[i];
        if i + 5 > bytes.len() {
            return Err("truncated backend message header".into());
        }
        let len = u32::from_be_bytes(bytes[i + 1..i + 5].try_into().unwrap()) as usize;
        if len < 4 || i + 1 + len > bytes.len() {
            return Err("truncated backend message".into());
        }
        let payload = &bytes[i + 5..i + 1 + len];
        match typ {
            b'T' => columns = parse_row_description(payload)?,
            b'D' => rows.push(Value::Array(parse_data_row(payload)?)),
            b'C' => {
                if let Some(tag) = cstring(payload) {
                    command = tag;
                }
            }
            b'E' => error = Some(parse_error(payload)),
            _ => {}
        }
        i += 1 + len;
    }

    if let Some(message) = error {
        return Ok(json!({ "ok": false, "error": message }));
    }
    Ok(json!({
        "ok": true,
        "columns": columns,
        "rows": rows,
        "command": command,
    }))
}

fn parse_row_description(payload: &[u8]) -> Result<Vec<String>, String> {
    if payload.len() < 2 {
        return Err("short RowDescription".into());
    }
    let n = u16::from_be_bytes(payload[0..2].try_into().unwrap()) as usize;
    let mut i = 2;
    let mut names = Vec::with_capacity(n);
    for _ in 0..n {
        let Some(end) = payload[i..].iter().position(|&b| b == 0) else {
            return Err("unterminated field name".into());
        };
        let name = String::from_utf8_lossy(&payload[i..i + end]).into_owned();
        names.push(name);
        i += end + 1 + 18;
        if i > payload.len() {
            return Err("short field metadata".into());
        }
    }
    Ok(names)
}

fn parse_data_row(payload: &[u8]) -> Result<Vec<Value>, String> {
    if payload.len() < 2 {
        return Err("short DataRow".into());
    }
    let n = u16::from_be_bytes(payload[0..2].try_into().unwrap()) as usize;
    let mut i = 2;
    let mut cols = Vec::with_capacity(n);
    for _ in 0..n {
        if i + 4 > payload.len() {
            return Err("short DataRow column".into());
        }
        let len = i32::from_be_bytes(payload[i..i + 4].try_into().unwrap());
        i += 4;
        if len < 0 {
            cols.push(Value::Null);
            continue;
        }
        let n = len as usize;
        if i + n > payload.len() {
            return Err("short DataRow value".into());
        }
        cols.push(cell_json(&payload[i..i + n]));
        i += n;
    }
    Ok(cols)
}

fn cell_json(bytes: &[u8]) -> Value {
    let text = String::from_utf8_lossy(bytes);
    if text == "t" {
        return Value::Bool(true);
    }
    if text == "f" {
        return Value::Bool(false);
    }
    if let Ok(n) = text.parse::<i64>() {
        return json!(n);
    }
    if let Ok(n) = text.parse::<f64>() {
        if text.contains('.') || text.contains('e') || text.contains('E') {
            return json!(n);
        }
    }
    Value::String(text.into_owned())
}

fn parse_error(payload: &[u8]) -> String {
    let mut i = 0;
    let mut message = String::new();
    let mut code = String::new();
    while i < payload.len() {
        let typ = payload[i];
        if typ == 0 {
            break;
        }
        i += 1;
        let Some(end) = payload[i..].iter().position(|&b| b == 0) else {
            break;
        };
        let value = String::from_utf8_lossy(&payload[i..i + end]).into_owned();
        i += end + 1;
        match typ {
            b'M' => message = value,
            b'C' => code = value,
            _ => {}
        }
    }
    if code.is_empty() {
        message
    } else if message.is_empty() {
        code
    } else {
        format!("{code}: {message}")
    }
}

fn cstring(bytes: &[u8]) -> Option<String> {
    let end = bytes.iter().position(|&b| b == 0).unwrap_or(bytes.len());
    if end == 0 {
        return None;
    }
    Some(String::from_utf8_lossy(&bytes[..end]).into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn msg(typ: u8, payload: &[u8]) -> Vec<u8> {
        let len = u32::try_from(4 + payload.len()).unwrap();
        let mut out = Vec::with_capacity(5 + payload.len());
        out.push(typ);
        out.extend_from_slice(&len.to_be_bytes());
        out.extend_from_slice(payload);
        out
    }

    #[test]
    fn decode_select_1() {
        let mut desc = Vec::new();
        desc.extend_from_slice(&1u16.to_be_bytes());
        desc.extend_from_slice(b"?column?\0");
        desc.extend_from_slice(&[0u8; 18]);

        let mut row = Vec::new();
        row.extend_from_slice(&1u16.to_be_bytes());
        row.extend_from_slice(&1i32.to_be_bytes());
        row.push(b'1');

        let mut bytes = Vec::new();
        bytes.extend(msg(b'T', &desc));
        bytes.extend(msg(b'D', &row));
        bytes.extend(msg(b'C', b"SELECT 1\0"));
        bytes.extend(msg(b'Z', b"I"));

        let v = decode_simple(&bytes).expect("decode");
        assert_eq!(v["ok"], true);
        assert_eq!(v["columns"][0], "?column?");
        assert_eq!(v["rows"][0][0], 1);
        assert_eq!(v["command"], "SELECT 1");
    }

    #[test]
    fn decode_error() {
        let payload = b"C42703\0Mcolumn missing\0\0";
        let v = decode_simple(&msg(b'E', payload)).expect("decode");
        assert_eq!(v["ok"], false);
        assert!(v["error"].as_str().unwrap().contains("column missing"));
    }

    #[test]
    fn query_adds_semicolon_and_nul() {
        let q = encode_query("SELECT 1");
        assert_eq!(q[0], b'Q');
        assert!(q.ends_with(&[b';', 0]));
    }
}
