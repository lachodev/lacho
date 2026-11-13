//! Host-direct libsql pipeline for job/control sqlite execute (no guest HTTP).

use std::collections::HashMap;

use anyhow::{bail, Context, Result};
use lacho_addon_protocol::{decode_reply, encode_call, Call, Reply, Value as WireValue};
use serde::Deserialize;
use serde_json::{json, Value as JsonValue};

use crate::addons::AddonInstance;

/// Sends one addon-protocol packet to SQLite (sibling or merged) and returns the reply.
pub type SqliteCall<'a> = dyn FnMut(&[u8]) -> Result<Vec<u8>> + 'a;

#[derive(Deserialize)]
struct LibsqlArg {
    #[serde(rename = "type")]
    arg_type: String,
    value: Option<JsonValue>,
    base64: Option<String>,
}

#[derive(Deserialize)]
struct LibsqlStmt {
    sql: Option<String>,
    sql_id: Option<i32>,
    #[serde(default)]
    args: Vec<LibsqlArg>,
}

#[derive(Deserialize)]
struct LibsqlStep {
    stmt: LibsqlStmt,
}

#[derive(Deserialize)]
struct LibsqlBatch {
    steps: Vec<LibsqlStep>,
}

#[derive(Deserialize)]
struct LibsqlRequest {
    #[serde(rename = "type")]
    req_type: String,
    stmt: Option<LibsqlStmt>,
    sql_id: Option<i32>,
    sql: Option<String>,
    batch: Option<LibsqlBatch>,
}

#[derive(Deserialize)]
struct LibsqlPayload {
    #[serde(default)]
    requests: Vec<LibsqlRequest>,
    #[allow(dead_code)]
    baton: Option<String>,
}

fn json_to_wire(v: &JsonValue) -> WireValue {
    match v {
        JsonValue::Null => WireValue::Null,
        JsonValue::Bool(b) => WireValue::Bool(*b),
        JsonValue::Number(n) => {
            if let Some(i) = n.as_i64() {
                WireValue::Integer(i)
            } else if let Some(f) = n.as_f64() {
                WireValue::Real(f)
            } else {
                WireValue::Null
            }
        }
        JsonValue::String(s) => WireValue::Text(s.as_bytes().to_vec()),
        JsonValue::Array(items) => WireValue::List(items.iter().map(json_to_wire).collect()),
        JsonValue::Object(map) => WireValue::Map(
            map.iter()
                .map(|(k, v)| (k.clone(), json_to_wire(v)))
                .collect(),
        ),
    }
}

fn wire_to_json(v: WireValue) -> JsonValue {
    match v {
        WireValue::Null => JsonValue::Null,
        WireValue::Bool(b) => JsonValue::Bool(b),
        WireValue::Integer(i) => json!(i),
        WireValue::Real(f) => json!(f),
        WireValue::Text(bytes) => JsonValue::String(String::from_utf8_lossy(&bytes).into_owned()),
        WireValue::Bytes(bytes) => JsonValue::String(String::from_utf8_lossy(&bytes).into_owned()),
        WireValue::List(values) => JsonValue::Array(values.into_iter().map(wire_to_json).collect()),
        WireValue::Map(entries) => {
            let mut object = serde_json::Map::new();
            for (key, value) in entries {
                object.insert(key, wire_to_json(value));
            }
            JsonValue::Object(object)
        }
    }
}

fn libsql_arg_to_json(arg: &LibsqlArg) -> JsonValue {
    match arg.arg_type.as_str() {
        "null" => JsonValue::Null,
        "integer" => {
            if let Some(JsonValue::String(s)) = &arg.value {
                json!(s.parse::<i64>().unwrap_or(0))
            } else if let Some(JsonValue::Number(n)) = &arg.value {
                json!(n.as_i64().unwrap_or(0))
            } else {
                json!(0)
            }
        }
        "float" => {
            if let Some(JsonValue::Number(n)) = &arg.value {
                json!(n.as_f64().unwrap_or(0.0))
            } else {
                json!(0.0)
            }
        }
        "blob" => {
            if let Some(b64) = &arg.base64 {
                json!(b64)
            } else {
                JsonValue::Null
            }
        }
        _ => {
            if let Some(JsonValue::String(s)) = &arg.value {
                json!(s)
            } else if let Some(v) = &arg.value {
                v.clone()
            } else {
                JsonValue::Null
            }
        }
    }
}

fn row_to_libsql(row: &JsonValue) -> Vec<JsonValue> {
    let Some(obj) = row.as_object() else {
        return Vec::new();
    };
    obj.values()
        .map(|v| match v {
            JsonValue::Null => json!({"type": "null"}),
            JsonValue::Number(n) if n.is_i64() => {
                json!({"type": "integer", "value": n.as_i64().unwrap().to_string()})
            }
            JsonValue::Number(n) => json!({"type": "float", "value": n.as_f64().unwrap_or(0.0)}),
            JsonValue::String(s) => json!({"type": "text", "value": s}),
            other => json!({"type": "text", "value": other.to_string()}),
        })
        .collect()
}

fn exec_on_addon(addon: &mut SqliteCall<'_>, sql: &str, params: &[JsonValue]) -> Result<JsonValue> {
    let req = encode_call(&Call {
        method: "exec".into(),
        args: WireValue::Map(vec![
            ("sql".into(), WireValue::Text(sql.as_bytes().to_vec())),
            (
                "params".into(),
                WireValue::List(params.iter().map(json_to_wire).collect()),
            ),
        ]),
    })
    .context("encode sqlite exec")?;
    let bytes = addon(&req).context("sqlite addon call")?;
    match decode_reply(&bytes).context("decode sqlite reply")? {
        Reply::Err(message) => bail!("{message}"),
        Reply::Ok(value) => {
            let columns = value
                .map_get("columns")
                .and_then(WireValue::as_list)
                .map(|cols| {
                    cols.iter()
                        .filter_map(WireValue::as_text_str)
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default();
            let rows = value
                .map_get("rows")
                .and_then(WireValue::as_list)
                .map(|rows| {
                    rows.iter()
                        .map(|row| {
                            let mut object = serde_json::Map::new();
                            if let Some(cells) = row.as_list() {
                                for (column, cell) in columns.iter().cloned().zip(cells.iter()) {
                                    object.insert(column, wire_to_json(cell.clone()));
                                }
                            }
                            JsonValue::Object(object)
                        })
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default();
            let changes = value
                .map_get("changes")
                .and_then(WireValue::as_i64)
                .unwrap_or(0);
            let last_insert_rowid = value
                .map_get("last_insert_rowid")
                .and_then(WireValue::as_i64)
                .unwrap_or(0);
            Ok(json!({
                "ok": true,
                "columns": columns,
                "rows": rows,
                "changes": changes,
                "last_insert_rowid": last_insert_rowid,
            }))
        }
    }
}

fn execute_stmt_libsql(
    addon: &mut SqliteCall<'_>,
    sql: &str,
    args: &[LibsqlArg],
) -> std::result::Result<JsonValue, String> {
    let params: Vec<JsonValue> = args.iter().map(libsql_arg_to_json).collect();
    let res = exec_on_addon(addon, sql, &params).map_err(|e| format!("{e:#}"))?;

    let cols = res
        .get("columns")
        .and_then(|c| c.as_array())
        .cloned()
        .unwrap_or_default()
        .into_iter()
        .map(|c| {
            if let Some(s) = c.as_str() {
                json!({ "name": s, "decltype": serde_json::Value::Null })
            } else {
                json!({ "name": c, "decltype": serde_json::Value::Null })
            }
        })
        .collect::<Vec<_>>();

    let rows = res
        .get("rows")
        .and_then(|r| r.as_array())
        .cloned()
        .unwrap_or_default()
        .iter()
        .map(row_to_libsql)
        .collect::<Vec<_>>();

    let affected = res.get("changes").and_then(|c| c.as_u64()).unwrap_or(0);
    let last = res
        .get("last_insert_rowid")
        .and_then(|c| c.as_i64())
        .unwrap_or(0);

    Ok(json!({
        "cols": cols,
        "rows": rows,
        "affected_row_count": affected,
        "last_insert_rowid": last.to_string()
    }))
}

/// Run a libsql HTTP pipeline body against a live sqlite addon instance.
pub fn handle_libsql(addon: &mut AddonInstance, body: &[u8]) -> Result<Vec<u8>> {
    handle_libsql_with(&mut |req: &[u8]| addon.call_packet(req, u64::MAX).0, body)
}

/// [`handle_libsql`] over any SQLite door (the merged engine inside a guest).
pub fn handle_libsql_with(addon: &mut SqliteCall<'_>, body: &[u8]) -> Result<Vec<u8>> {
    let json_str = std::str::from_utf8(body).context("sqlite body must be UTF-8")?;
    let payload: LibsqlPayload =
        serde_json::from_str(json_str).context("invalid libsql payload")?;
    let mut results = Vec::new();
    let mut stored_sql: HashMap<i32, String> = HashMap::new();

    for req in payload.requests {
        match req.req_type.as_str() {
            "close" => {
                results.push(json!({ "type": "ok", "response": { "type": "close" } }));
            }
            "store_sql" => {
                if let (Some(sql_id), Some(sql)) = (req.sql_id, req.sql) {
                    stored_sql.insert(sql_id, sql);
                }
                results.push(json!({ "type": "ok", "response": { "type": "store_sql" } }));
            }
            "close_sql" => {
                if let Some(sql_id) = req.sql_id {
                    stored_sql.remove(&sql_id);
                }
                results.push(json!({ "type": "ok", "response": { "type": "close_sql" } }));
            }
            "batch" => {
                if let Some(batch) = req.batch {
                    let mut step_results = Vec::new();
                    let mut step_errors = Vec::new();
                    for step in batch.steps {
                        let sql = if let Some(ref s) = step.stmt.sql {
                            s.clone()
                        } else if let Some(id) = step.stmt.sql_id {
                            stored_sql.get(&id).cloned().unwrap_or_default()
                        } else {
                            String::new()
                        };
                        match execute_stmt_libsql(addon, &sql, &step.stmt.args) {
                            Ok(res) => {
                                step_results.push(Some(res));
                                step_errors.push(None);
                            }
                            Err(err) => {
                                step_results.push(None);
                                step_errors.push(Some(json!({ "message": err })));
                            }
                        }
                    }
                    results.push(json!({
                        "type": "ok",
                        "response": {
                            "type": "batch",
                            "result": {
                                "step_results": step_results,
                                "step_errors": step_errors
                            }
                        }
                    }));
                } else {
                    results
                        .push(json!({ "type": "error", "error": { "message": "missing batch" } }));
                }
            }
            "execute" => {
                if let Some(stmt) = req.stmt {
                    if let Some(sql) = stmt.sql {
                        match execute_stmt_libsql(addon, &sql, &stmt.args) {
                            Ok(res) => {
                                results.push(json!({
                                    "type": "ok",
                                    "response": { "type": "execute", "result": res }
                                }));
                            }
                            Err(err) => {
                                results
                                    .push(json!({ "type": "error", "error": { "message": err } }));
                            }
                        }
                    } else {
                        results.push(
                            json!({ "type": "error", "error": { "message": "missing sql" } }),
                        );
                    }
                } else {
                    results
                        .push(json!({ "type": "error", "error": { "message": "missing stmt" } }));
                }
            }
            other => {
                results.push(json!({
                    "type": "error",
                    "error": { "message": format!("unsupported request type: {other}") }
                }));
            }
        }
    }

    Ok(
        json!({ "baton": null, "base_url": null, "results": results })
            .to_string()
            .into_bytes(),
    )
}
