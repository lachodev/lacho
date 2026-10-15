//! An axum app used by the runtime and edge end-to-end tests: state, env,
//! files, fetch, SQLite, Postgres, Valkey, timers and commands.

use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;

use axum::extract::{Path, Query};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use lacho_sdk::{env, fetch, fetch_all, postgres, sqlite, valkey, vfs, AddonError, FetchError, FetchRequest};
use serde::Deserialize;
use serde_json::{json, Value};

static HITS: AtomicU32 = AtomicU32::new(0);
static BOOTS: AtomicU32 = AtomicU32::new(0);

struct Fail(StatusCode, String);

impl IntoResponse for Fail {
    fn into_response(self) -> Response {
        (self.0, self.1).into_response()
    }
}

impl From<AddonError> for Fail {
    fn from(e: AddonError) -> Self {
        let status = match e {
            AddonError::Failed(_) => StatusCode::BAD_REQUEST,
            _ => StatusCode::INTERNAL_SERVER_ERROR,
        };
        Fail(status, e.to_string())
    }
}

type Result<T> = std::result::Result<T, Fail>;

#[derive(Deserialize)]
struct PathQuery {
    path: String,
}

#[derive(Deserialize)]
struct UrlQuery {
    url: String,
    #[serde(default)]
    n: Option<usize>,
}

#[derive(Deserialize)]
struct SlowQuery {
    ms: u64,
}

async fn init() -> std::result::Result<(), String> {
    BOOTS.fetch_add(1, Ordering::Relaxed);
    if env::get("FAIL_INIT").is_some() {
        return Err("FAIL_INIT is set".into());
    }
    Ok(())
}

async fn hits() -> Json<Value> {
    let n = HITS.fetch_add(1, Ordering::Relaxed) + 1;
    Json(json!({ "hits": n, "boots": BOOTS.load(Ordering::Relaxed) }))
}

async fn slow(Query(q): Query<SlowQuery>) -> Json<Value> {
    lacho_sdk::sleep(Duration::from_millis(q.ms)).await;
    Json(json!({ "slept": q.ms }))
}

async fn read_file(Query(q): Query<PathQuery>) -> Result<String> {
    vfs::read_to_string(&q.path)
        .await
        .ok_or_else(|| Fail(StatusCode::NOT_FOUND, format!("{} not found", q.path)))
}

async fn list_files(Query(q): Query<PathQuery>) -> Json<Option<Vec<String>>> {
    Json(vfs::list(&q.path).await)
}

async fn fetch_one(Query(q): Query<UrlQuery>) -> Result<String> {
    match fetch(FetchRequest::get(q.url)).await {
        Ok(r) => Ok(format!("status {} {}", r.status, r.text())),
        Err(FetchError::Refused(m)) => Err(Fail(StatusCode::BAD_GATEWAY, format!("refused: {m}"))),
        Err(e) => Err(Fail(StatusCode::INTERNAL_SERVER_ERROR, e.to_string())),
    }
}

async fn fetch_many(Query(q): Query<UrlQuery>) -> Json<Vec<u16>> {
    let reqs = (0..q.n.unwrap_or(1)).map(|_| FetchRequest::get(q.url.clone())).collect();
    Json(
        fetch_all(reqs)
            .await
            .into_iter()
            .map(|r| r.map(|r| r.status).unwrap_or(0))
            .collect(),
    )
}

const NOTES: &str = "CREATE TABLE IF NOT EXISTS notes (id INTEGER PRIMARY KEY, body TEXT NOT NULL)";

async fn add_note(body: String) -> Result<Json<Value>> {
    sqlite::execute_batch(NOTES).await?;
    let r = sqlite::execute("INSERT INTO notes (body) VALUES (?)", &[body.into()]).await?;
    Ok(Json(json!({ "id": r.last_insert_rowid })))
}

async fn notes() -> Result<Json<Vec<String>>> {
    let rows = sqlite::query("SELECT id, body FROM notes ORDER BY id", &[]).await?;
    Ok(Json(
        rows.iter()
            .map(|r| r.get("body").and_then(sqlite::Value::as_str).unwrap_or("").to_string())
            .collect(),
    ))
}

async fn sql_error() -> Result<String> {
    sqlite::query("SELECT * FROM missing_table", &[]).await?;
    Ok("unexpected".into())
}

async fn pg_add(body: String) -> Result<Json<Value>> {
    postgres::execute_batch("CREATE TABLE IF NOT EXISTS notes (id SERIAL PRIMARY KEY, body TEXT NOT NULL)")
        .await?;
    let rows = postgres::query("INSERT INTO notes (body) VALUES ($1) RETURNING id", &[Some(&body)]).await?;
    Ok(Json(json!({ "id": rows.first().and_then(|r| r.parse::<i64>("id")) })))
}

async fn pg_notes() -> Result<Json<Vec<String>>> {
    let rows = postgres::query("SELECT body FROM notes ORDER BY id", &[]).await?;
    Ok(Json(rows.iter().map(|r| r.get("body").unwrap_or("").to_string()).collect()))
}

async fn kv_set(Path(key): Path<String>, body: String) -> Result<String> {
    valkey::set(&key, body).await?;
    let n = valkey::cmd(&["INCR", "writes"]).await?;
    Ok(n.as_int().unwrap_or(0).to_string())
}

async fn kv_get(Path(key): Path<String>) -> Result<Vec<u8>> {
    valkey::get(&key)
        .await?
        .ok_or_else(|| Fail(StatusCode::NOT_FOUND, format!("{key} not set")))
}

async fn echo(Json(v): Json<Value>) -> Json<Value> {
    Json(json!({ "echo": v }))
}

async fn panic() -> &'static str {
    panic!("requested panic")
}

fn router() -> Router {
    Router::new()
        .route("/hits", get(hits))
        .route("/slow", get(slow))
        .route("/env", get(|| async { env::get("GREETING").unwrap_or_default() }))
        .route("/vfs", get(read_file))
        .route("/vfs-list", get(list_files))
        .route("/fetch", get(fetch_one))
        .route("/fetch-all", get(fetch_many))
        .route("/notes", post(add_note).get(notes))
        .route("/sql-error", get(sql_error))
        .route("/pg/notes", post(pg_add).get(pg_notes))
        .route("/kv/:key", post(kv_set).get(kv_get))
        .route("/echo", post(echo))
        .route("/panic", get(panic))
}

async fn command(args: Vec<String>) -> std::result::Result<String, String> {
    match args.first().map(String::as_str) {
        Some("migrate") => sqlite::execute_batch(NOTES)
            .await
            .map(|_| "migrated".to_string())
            .map_err(|e| e.to_string()),
        Some("echo") => Ok(args[1..].join(" ")),
        other => Err(format!("unknown command {other:?}")),
    }
}

lacho_sdk::app!(router, init = init, command = command);
