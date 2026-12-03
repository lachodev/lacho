//! A normal axum program used by the edge and builder end-to-end tests:
//! state in memory, timers, SQLite (rusqlite), Valkey, JSON, and a command.

use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;

use axum::extract::{Path, Query};
use axum::http::StatusCode;
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::Deserialize;
use serde_json::{json, Value};

static HITS: AtomicU32 = AtomicU32::new(0);
/// Times `main` started serving: one per instance (a woken image keeps it).
static BOOTS: AtomicU32 = AtomicU32::new(0);

const NOTES: &str = "CREATE TABLE IF NOT EXISTS notes (id INTEGER PRIMARY KEY, body TEXT NOT NULL)";

#[derive(Deserialize)]
struct SlowQuery {
    ms: u64,
}

#[tokio::main]
async fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if let Some(command) = args.first() {
        match command.as_str() {
            "migrate" => match sqlite(|c| c.execute_batch(NOTES)) {
                Ok(()) => println!("migrated"),
                Err(e) => {
                    eprintln!("migrate failed: {e}");
                    std::process::exit(1);
                }
            },
            other => {
                eprintln!("unknown command {other}");
                std::process::exit(2);
            }
        }
        return;
    }
    BOOTS.fetch_add(1, Ordering::Relaxed);
    let app = Router::new()
        .route("/hits", get(hits))
        .route("/slow", get(slow))
        .route("/notes", post(add_note).get(notes))
        .route("/kv/:key", post(kv_set).get(kv_get))
        .route("/echo", post(echo));
    let listener = tokio::net::TcpListener::bind("0.0.0.0:3000").await.unwrap();
    axum::serve(listener, app).await.unwrap();
}

async fn hits() -> Json<Value> {
    let n = HITS.fetch_add(1, Ordering::Relaxed) + 1;
    Json(json!({ "hits": n, "boots": BOOTS.load(Ordering::Relaxed) }))
}

async fn slow(Query(q): Query<SlowQuery>) -> Json<Value> {
    tokio::time::sleep(Duration::from_millis(q.ms)).await;
    Json(json!({ "slept": q.ms }))
}

fn sqlite<T>(f: impl FnOnce(&rusqlite::Connection) -> rusqlite::Result<T>) -> Result<T, String> {
    let c = rusqlite::Connection::open("app.db").map_err(|e| e.to_string())?;
    c.execute_batch(NOTES).map_err(|e| e.to_string())?;
    f(&c).map_err(|e| e.to_string())
}

fn failed(e: String) -> (StatusCode, String) {
    (StatusCode::INTERNAL_SERVER_ERROR, e)
}

async fn add_note(body: String) -> Result<Json<Value>, (StatusCode, String)> {
    let id = sqlite(|c| {
        c.execute("INSERT INTO notes (body) VALUES (?1)", [&body])?;
        Ok(c.last_insert_rowid())
    })
    .map_err(failed)?;
    Ok(Json(json!({ "id": id })))
}

async fn notes() -> Result<Json<Vec<String>>, (StatusCode, String)> {
    let rows = sqlite(|c| {
        let mut st = c.prepare("SELECT body FROM notes ORDER BY id")?;
        let rows = st.query_map([], |r| r.get(0))?.collect::<rusqlite::Result<Vec<String>>>()?;
        Ok(rows)
    })
    .map_err(failed)?;
    Ok(Json(rows))
}

async fn kv_set(Path(key): Path<String>, body: String) -> Result<String, (StatusCode, String)> {
    valkey(&["SET", &key, &body]).map_err(failed)?;
    let n = valkey(&["INCR", "writes"]).map_err(failed)?;
    Ok(n.trim_start_matches(':').trim().to_string())
}

async fn kv_get(Path(key): Path<String>) -> Result<String, (StatusCode, String)> {
    let reply = valkey(&["GET", &key]).map_err(failed)?;
    if reply.starts_with("$-1") {
        return Err((StatusCode::NOT_FOUND, format!("{key} not set")));
    }
    Ok(reply.lines().nth(1).unwrap_or("").to_string())
}

async fn echo(Json(v): Json<Value>) -> Json<Value> {
    Json(json!({ "echo": v }))
}

/// One Valkey command over the app's loopback connection; the raw reply.
fn valkey(args: &[&str]) -> Result<String, String> {
    let mut msg = format!("*{}\r\n", args.len()).into_bytes();
    for a in args {
        msg.extend_from_slice(format!("${}\r\n{a}\r\n", a.len()).as_bytes());
    }
    let socket = socket2::Socket::new(socket2::Domain::IPV4, socket2::Type::STREAM, Some(socket2::Protocol::TCP))
        .map_err(|e| format!("socket: {e}"))?;
    let addr: std::net::SocketAddr = "127.0.0.1:6379".parse().unwrap();
    socket.connect(&addr.into()).map_err(|e| format!("connect: {e}"))?;
    socket.send(&msg).map_err(|e| format!("send: {e}"))?;
    let mut buf = [std::mem::MaybeUninit::<u8>::uninit(); 8192];
    let n = socket.recv(&mut buf).map_err(|e| format!("recv: {e}"))?;
    let bytes: Vec<u8> = buf[..n].iter().map(|b| unsafe { b.assume_init() }).collect();
    let text = String::from_utf8_lossy(&bytes).into_owned();
    if let Some(err) = text.strip_prefix('-') {
        return Err(err.trim().to_string());
    }
    Ok(text)
}
