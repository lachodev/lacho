//! Model Context Protocol over streamable HTTP (JSON responses). Every
//! operation is a tool; a tool call runs the operation as the HTTP caller.

use axum::http::{header, Method, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde_json::{json, Value};

use super::op::{Ctx, Op};

pub const PROTOCOL_VERSION: &str = "2025-06-18";
const SUPPORTED: &[&str] = &["2025-06-18", "2025-03-26", "2024-11-05"];

const INSTRUCTIONS: &str = "Lacho hosts apps. Tools mirror the HTTP API one to one. \
Start with me_get to see your orgs. Deploys and runs return a job: call jobs_get with \
wait_ms to wait for it. App ids are global, so app tools only need the app id.";

pub fn tools(ops: &[Op]) -> Vec<Value> {
    ops.iter()
        .map(|o| {
            json!({
                "name": o.tool_name(),
                "title": o.name,
                "description": format!("{} ({} {})", o.summary, o.method, o.path),
                "inputSchema": o.input_schema,
                "annotations": {
                    "readOnlyHint": o.method == Method::GET,
                    "destructiveHint": o.method == Method::DELETE,
                    "idempotentHint": matches!(o.method, Method::GET | Method::PUT | Method::DELETE),
                    "openWorldHint": false,
                },
            })
        })
        .collect()
}

fn rpc_error(id: &Value, code: i64, message: impl Into<String>) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "error": { "code": code, "message": message.into() } })
}

fn rpc_result(id: &Value, result: Value) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "result": result })
}

pub async fn handle(ctx: Ctx, ops: &[Op], body: &[u8]) -> Response {
    let parsed: Value = match serde_json::from_slice(body) {
        Ok(v) => v,
        Err(e) => {
            return Json(rpc_error(&Value::Null, -32700, format!("parse error: {e}")))
                .into_response()
        }
    };
    match parsed {
        Value::Array(batch) => {
            let mut out = Vec::new();
            for msg in batch {
                if let Some(r) = one(&ctx, ops, msg).await {
                    out.push(r);
                }
            }
            if out.is_empty() {
                StatusCode::ACCEPTED.into_response()
            } else {
                Json(Value::Array(out)).into_response()
            }
        }
        msg => match one(&ctx, ops, msg).await {
            Some(r) => ([(header::CONTENT_TYPE, "application/json")], Json(r)).into_response(),
            None => StatusCode::ACCEPTED.into_response(),
        },
    }
}

/// `None` for notifications and responses, which get no reply.
async fn one(ctx: &Ctx, ops: &[Op], msg: Value) -> Option<Value> {
    let id = msg.get("id").cloned();
    let method = msg.get("method").and_then(Value::as_str).unwrap_or("");
    let Some(id) = id.filter(|v| !v.is_null()) else {
        return None;
    };
    if method.is_empty() {
        return None;
    }
    let params = msg.get("params").cloned().unwrap_or(Value::Null);
    Some(match method {
        "initialize" => {
            let asked = params["protocolVersion"]
                .as_str()
                .unwrap_or(PROTOCOL_VERSION);
            let version = if SUPPORTED.contains(&asked) {
                asked
            } else {
                PROTOCOL_VERSION
            };
            rpc_result(
                &id,
                json!({
                    "protocolVersion": version,
                    "capabilities": { "tools": { "listChanged": false } },
                    "serverInfo": { "name": "lacho", "version": env!("CARGO_PKG_VERSION") },
                    "instructions": INSTRUCTIONS,
                }),
            )
        }
        "ping" => rpc_result(&id, json!({})),
        "tools/list" => rpc_result(&id, json!({ "tools": tools(ops) })),
        "tools/call" => {
            let name = params["name"].as_str().unwrap_or("");
            let Some(op) = ops.iter().find(|o| o.tool_name() == name) else {
                return Some(rpc_error(&id, -32602, format!("unknown tool `{name}`")));
            };
            let args = match params.get("arguments") {
                None | Some(Value::Null) => json!({}),
                Some(v @ Value::Object(_)) => v.clone(),
                Some(_) => return Some(rpc_error(&id, -32602, "arguments must be an object")),
            };
            let result = match super::call(ctx.clone(), op, args).await {
                Ok(reply) => {
                    let body = if reply.body.is_null() {
                        json!({ "ok": true })
                    } else {
                        reply.body
                    };
                    tool_result(body, false)
                }
                Err(e) => tool_result(e.body(), true),
            };
            rpc_result(&id, result)
        }
        "resources/list" => rpc_result(&id, json!({ "resources": [] })),
        "prompts/list" => rpc_result(&id, json!({ "prompts": [] })),
        other => rpc_error(&id, -32601, format!("method `{other}` not found")),
    })
}

fn tool_result(body: Value, is_error: bool) -> Value {
    let text = serde_json::to_string_pretty(&body).unwrap_or_default();
    let mut out = json!({ "content": [{ "type": "text", "text": text }], "isError": is_error });
    if body.is_object() {
        out["structuredContent"] = body;
    }
    out
}
