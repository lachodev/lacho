//! Compares the generic addon binary ABI with a JSON wire format.

use std::hint::black_box;
use std::time::Instant;

use lacho_addon_protocol::{decode_call, decode_reply, encode_call, encode_reply, Call, Reply, Value};
use serde_json::json;

fn per_call_ns(elapsed: std::time::Duration, iterations: u32) -> f64 {
    elapsed.as_nanos() as f64 / iterations as f64
}

fn main() -> anyhow::Result<()> {
    let iterations = std::env::args()
        .nth(1)
        .map(|value| value.parse())
        .transpose()?
        .unwrap_or(100_000u32);

    let call = Call {
        method: "exec".into(),
        args: Value::Map(vec![
            (
                "sql".into(),
                Value::Text(b"SELECT id, title, done FROM todos WHERE id = ?".to_vec()),
            ),
            ("params".into(), Value::List(vec![Value::Integer(42)])),
        ]),
    };
    let reply = Reply::Ok(Value::Map(vec![
        (
            "columns".into(),
            Value::List(vec![
                Value::Text(b"id".to_vec()),
                Value::Text(b"title".to_vec()),
                Value::Text(b"done".to_vec()),
            ]),
        ),
        (
            "rows".into(),
            Value::List(vec![Value::List(vec![
                Value::Integer(42),
                Value::Text(b"ship addon ABI".to_vec()),
                Value::Integer(0),
            ])]),
        ),
        ("changes".into(), Value::Integer(0)),
        ("last_insert_rowid".into(), Value::Integer(42)),
    ]));
    let json_request = json!({
        "method": "exec",
        "args": {
            "sql": "SELECT id, title, done FROM todos WHERE id = ?",
            "params": [42],
        }
    });
    let json_reply = json!({
        "ok": true,
        "value": {
            "columns": ["id", "title", "done"],
            "rows": [[42, "ship addon ABI", 0]],
            "changes": 0,
            "last_insert_rowid": 42,
        }
    });

    let binary_request = encode_call(&call)?;
    let binary_reply = encode_reply(&reply)?;
    let json_request_bytes = serde_json::to_vec(&json_request)?;
    let json_reply_bytes = serde_json::to_vec(&json_reply)?;

    let started = Instant::now();
    for _ in 0..iterations {
        let encoded_request = encode_call(black_box(&call))?;
        let decoded_request = decode_call(black_box(&encoded_request))?;
        let encoded_reply = encode_reply(black_box(&reply))?;
        let decoded_reply = decode_reply(black_box(&encoded_reply))?;
        black_box((decoded_request, decoded_reply));
    }
    let binary_elapsed = started.elapsed();

    let started = Instant::now();
    for _ in 0..iterations {
        let encoded_request = serde_json::to_vec(black_box(&json_request))?;
        let decoded_request: serde_json::Value =
            serde_json::from_slice(black_box(&encoded_request))?;
        let encoded_reply = serde_json::to_vec(black_box(&json_reply))?;
        let decoded_reply: serde_json::Value = serde_json::from_slice(black_box(&encoded_reply))?;
        black_box((decoded_request, decoded_reply));
    }
    let json_elapsed = started.elapsed();

    let binary_ns = per_call_ns(binary_elapsed, iterations);
    let json_ns = per_call_ns(json_elapsed, iterations);
    println!(
        concat!(
            "{{\n",
            "  \"iterations\": {iterations},\n",
            "  \"binary_request_bytes\": {binary_request_bytes},\n",
            "  \"binary_reply_bytes\": {binary_reply_bytes},\n",
            "  \"json_request_bytes\": {json_request_bytes},\n",
            "  \"json_reply_bytes\": {json_reply_bytes},\n",
            "  \"binary_ns_per_roundtrip\": {binary_ns:.2},\n",
            "  \"json_ns_per_roundtrip\": {json_ns:.2},\n",
            "  \"speedup\": {speedup:.2}\n",
            "}}"
        ),
        iterations = iterations,
        binary_request_bytes = binary_request.len(),
        binary_reply_bytes = binary_reply.len(),
        json_request_bytes = json_request_bytes.len(),
        json_reply_bytes = json_reply_bytes.len(),
        binary_ns = binary_ns,
        json_ns = json_ns,
        speedup = json_ns / binary_ns,
    );
    Ok(())
}
