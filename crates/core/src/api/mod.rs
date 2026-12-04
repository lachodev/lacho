//! HTTP entry. Plugins register the routes. This module collects those
//! registrations and does not name a plugin.

mod builtins;
mod hooks;
pub mod mcp;
pub mod op;
pub mod ops;
mod registrar;

use std::collections::HashMap;
use std::convert::Infallible;
use std::sync::Arc;
use std::time::Duration;

use axum::body::Bytes;
use axum::extract::{DefaultBodyLimit, Path, Query, RawPathParams, State};
use axum::http::{header, HeaderMap, Method, StatusCode};
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, MethodFilter, MethodRouter};
use axum::{Json, Router};
use futures_util::stream::{self, Stream, StreamExt};
use serde_json::{Map, Value};

use self::op::{Access, ApiError, Caller, Client, Ctx, Op, Reply};
use crate::accounts::scopes;
use crate::events::JobKind;
use crate::Core;

const SESSION_COOKIE: &str = "lacho_session";

#[derive(Clone)]
struct Api {
    core: Core,
    ops: Arc<Vec<Op>>,
}

pub fn router(mut core: Core) -> Router {
    let max_upload = core.config.max_upload_bytes;
    let built = builtins::assemble(&core.extensions);
    core.surface = Arc::new(built.surface);
    core.api_ops = Arc::new(built.ops);
    core.http_ops = Arc::new(built.http);
    core.native_hooks = Arc::new(built.native_hooks);
    let ops = core.api_ops.clone();
    let api = Api {
        core,
        ops: ops.clone(),
    };

    let mut routes: Vec<(String, MethodRouter<Api>)> = Vec::new();
    for (i, o) in ops.iter().enumerate() {
        let path = axum_path(o.path);
        let filter = method_filter(&o.method);
        let handler = move |State(api): State<Api>,
                            params: RawPathParams,
                            Query(query): Query<HashMap<String, String>>,
                            headers: HeaderMap,
                            body: Bytes| async move {
            let params = params
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect();
            dispatch(&api, i, params, query, &headers, &body).await
        };
        match routes.iter_mut().find(|(p, _)| *p == path) {
            Some((_, mr)) => *mr = std::mem::take(mr).on(filter, handler),
            None => routes.push((path, MethodRouter::new().on(filter, handler))),
        }
    }

    let mut router = Router::new().route("/health", get(|| async { "ok" }));
    for mount in built.mounts {
        router = mount(router);
    }
    for (path, mr) in routes {
        router = router.route(&path, mr);
    }
    router
        .fallback(|| async { error_response(ApiError::not_found("route")) })
        .layer(DefaultBodyLimit::max(max_upload))
        .with_state(api)
}

fn axum_path(path: &str) -> String {
    path.split('/')
        .map(
            |s| match s.strip_prefix('{').and_then(|s| s.strip_suffix('}')) {
                Some(name) => format!(":{name}"),
                None => s.to_string(),
            },
        )
        .collect::<Vec<_>>()
        .join("/")
}

fn method_filter(m: &Method) -> MethodFilter {
    match *m {
        Method::GET => MethodFilter::GET,
        Method::POST => MethodFilter::POST,
        Method::PUT => MethodFilter::PUT,
        Method::PATCH => MethodFilter::PATCH,
        Method::DELETE => MethodFilter::DELETE,
        _ => unreachable!("unsupported method {m}"),
    }
}

// ----------------------------------------------------------------------
// Dispatch
// ----------------------------------------------------------------------

/// Bearer header; the session cookie only on reads (EventSource cannot set headers).
fn credential(headers: &HeaderMap, read_only: bool) -> Option<String> {
    if let Some(v) = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
    {
        return Some(v.strip_prefix("Bearer ").unwrap_or(v).trim().to_string());
    }
    if !read_only {
        return None;
    }
    headers
        .get_all(header::COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(';'))
        .filter_map(|c| c.trim().split_once('='))
        .find(|(k, _)| *k == SESSION_COOKIE)
        .map(|(_, v)| v.to_string())
}

fn client(headers: &HeaderMap) -> Client {
    let h = |name: &str| {
        headers
            .get(name)
            .and_then(|v| v.to_str().ok())
            .map(str::to_string)
    };
    Client {
        user_agent: h("user-agent"),
        ip: h("x-forwarded-for")
            .and_then(|v| v.split(',').next().map(|s| s.trim().to_string()))
            .or_else(|| h("x-real-ip")),
    }
}

async fn ctx_for(
    core: &Core,
    headers: &HeaderMap,
    read_only: bool,
    public: bool,
) -> Result<Ctx, ApiError> {
    let caller = match Caller::resolve(core, credential(headers, read_only).as_deref()).await {
        Ok(c) => c,
        Err(_) if public => Caller::Anonymous,
        Err(e) => return Err(e),
    };
    if !public && matches!(caller, Caller::Anonymous) {
        return Err(ApiError::unauthorized("sign in or pass an API key"));
    }
    Ok(Ctx {
        core: core.clone(),
        caller,
        client: client(headers),
    })
}

/// Body fields, then query values, with path parameters always winning.
fn build_args(
    params: HashMap<String, String>,
    query: HashMap<String, String>,
    body: &[u8],
) -> Result<Value, ApiError> {
    let mut args = if body.iter().all(u8::is_ascii_whitespace) {
        Map::new()
    } else {
        match serde_json::from_slice::<Value>(body) {
            Ok(Value::Object(m)) => m,
            Ok(_) => {
                return Err(ApiError::bad_request(
                    "the request body must be a JSON object",
                ))
            }
            Err(e) => return Err(ApiError::bad_request(format!("invalid JSON: {e}"))),
        }
    };
    for (k, v) in query {
        args.entry(k).or_insert(Value::String(v));
    }
    for (k, v) in params {
        args.insert(k, Value::String(v));
    }
    Ok(Value::Object(args))
}

pub(crate) async fn call(ctx: Ctx, op: &Op, mut args: Value) -> Result<Reply, ApiError> {
    // A key belongs to one org: an op that takes `org` gets that one when
    // the caller leaves it out.
    if let (Caller::Key(key), Some(obj)) = (&ctx.caller, args.as_object_mut()) {
        let takes_org = op.path_params().contains(&"org")
            || op.input_schema["properties"].get("org").is_some();
        if takes_org && !obj.contains_key("org") {
            obj.insert("org".into(), Value::String(key.org_id.clone()));
        }
    }
    if let Some(raw) = args.get("org").and_then(Value::as_str).map(str::to_owned) {
        if let Some(id) = org_by_name(&ctx, &raw).await? {
            args["org"] = Value::String(id);
        }
    }
    (op.handler)(ctx, args).await
}

/// `org` may name an organization instead of giving its id, as long as the
/// caller sees exactly one org by that name (case ignored). An id, or a
/// name that matches nothing, passes through unchanged.
async fn org_by_name(ctx: &Ctx, raw: &str) -> Result<Option<String>, ApiError> {
    let db = &ctx.core.db;
    let is_id: Option<(String,)> = sqlx::query_as("SELECT id FROM orgs WHERE id = ?")
        .bind(raw)
        .fetch_optional(db)
        .await
        .map_err(|e| ApiError::internal(e.into()))?;
    if is_id.is_some() {
        return Ok(None);
    }
    let ids: Vec<(String,)> = match &ctx.caller {
        Caller::Anonymous => return Ok(None),
        Caller::Platform => sqlx::query_as("SELECT id FROM orgs WHERE name = ? COLLATE NOCASE")
            .bind(raw)
            .fetch_all(db)
            .await,
        Caller::Key(key) => sqlx::query_as("SELECT id FROM orgs WHERE id = ? AND name = ? COLLATE NOCASE")
            .bind(&key.org_id)
            .bind(raw)
            .fetch_all(db)
            .await,
        Caller::User { user, .. } => sqlx::query_as(
            "SELECT o.id FROM orgs o JOIN members m ON m.org_id = o.id \
             WHERE m.user_id = ? AND o.name = ? COLLATE NOCASE",
        )
        .bind(&user.id)
        .bind(raw)
        .fetch_all(db)
        .await,
    }
    .map_err(|e| ApiError::internal(e.into()))?;
    match ids.as_slice() {
        [(id,)] => Ok(Some(id.clone())),
        [] => Ok(None),
        _ => Err(ApiError::bad_request(format!(
            "more than one organization is named {raw}: pass its id"
        ))),
    }
}

async fn dispatch(
    api: &Api,
    i: usize,
    params: HashMap<String, String>,
    query: HashMap<String, String>,
    headers: &HeaderMap,
    body: &[u8],
) -> Response {
    let op = &api.ops[i];
    let result = async {
        let ctx = ctx_for(
            &api.core,
            headers,
            op.method == Method::GET,
            op.access == Access::Public,
        )
        .await?;
        let args = build_args(params, query, body)?;
        call(ctx, op, args).await
    }
    .await;
    match result {
        Ok(reply) => reply_response(reply),
        Err(e) => error_response(e),
    }
}

fn reply_response(reply: Reply) -> Response {
    if reply.status == StatusCode::NO_CONTENT {
        return StatusCode::NO_CONTENT.into_response();
    }
    (reply.status, Json(reply.body)).into_response()
}

pub(crate) fn error_response(e: ApiError) -> Response {
    let mut resp = (e.status, Json(e.body())).into_response();
    if e.status == StatusCode::UNAUTHORIZED {
        resp.headers_mut().insert(
            header::WWW_AUTHENTICATE,
            header::HeaderValue::from_static("Bearer"),
        );
    }
    resp
}

// ----------------------------------------------------------------------
// MCP
// ----------------------------------------------------------------------

async fn mcp_handler(State(api): State<Api>, headers: HeaderMap, body: Bytes) -> Response {
    let ctx = match ctx_for(&api.core, &headers, false, false).await {
        Ok(ctx) => ctx,
        Err(e) => return error_response(e),
    };
    let org = match &ctx.caller {
        Caller::Key(key) => Some(key.org_id.as_str()),
        _ => None,
    };
    if let Err(message) = ctx
        .core
        .intercept("before_mcp", ctx.caller.kind(), org.unwrap_or(""))
    {
        return error_response(ApiError::forbidden(message));
    }
    mcp::handle(ctx, &api.ops, &body).await
}

// ----------------------------------------------------------------------
// Streams
// ----------------------------------------------------------------------

type SseStream = Sse<std::pin::Pin<Box<dyn Stream<Item = Result<Event, Infallible>> + Send>>>;

fn sse(stream: impl Stream<Item = Result<Event, Infallible>> + Send + 'static) -> SseStream {
    Sse::new(Box::pin(stream) as std::pin::Pin<Box<_>>)
        .keep_alive(KeepAlive::new().interval(Duration::from_secs(15)))
}

fn event(name: &str, data: &Value) -> Result<Event, Infallible> {
    Ok(Event::default().event(name).data(data.to_string()))
}

async fn job_events(
    State(api): State<Api>,
    Path(job): Path<String>,
    headers: HeaderMap,
) -> Response {
    let ctx = match ctx_for(&api.core, &headers, true, false).await {
        Ok(c) => c,
        Err(e) => return error_response(e),
    };
    let kind = match ops::deploys::authorize_job(&ctx, &job).await {
        Ok((kind, _)) => kind,
        Err(e) => return error_response(e),
    };
    let rx = ctx.core.events.subscribe();
    let (snapshot, done) = match ops::deploys::job_json(&ctx, kind, &job).await {
        Ok(v) => v,
        Err(e) => return error_response(e),
    };
    let first = stream::iter(vec![event("job", &snapshot)]);
    if done {
        return sse(first).into_response();
    }
    struct St {
        rx: tokio::sync::broadcast::Receiver<crate::events::JobEvent>,
        ctx: Ctx,
        job: String,
        kind: JobKind,
        finished: bool,
    }
    let rest = stream::unfold(
        St {
            rx,
            ctx,
            job,
            kind,
            finished: false,
        },
        |mut st| async move {
            if st.finished {
                return None;
            }
            loop {
                match st.rx.recv().await {
                    Ok(ev) if ev.job_id == st.job => {
                        if ev.is_terminal() {
                            st.finished = true;
                            let snap = ops::deploys::job_json(&st.ctx, st.kind, &st.job)
                                .await
                                .map(|(v, _)| v)
                                .unwrap_or_else(|e| e.body());
                            return Some((event("job", &snap), st));
                        }
                        let data = serde_json::to_value(&ev).unwrap_or_default();
                        return Some((event(ev.event, &data), st));
                    }
                    Ok(_) => continue,
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(_) => return None,
                }
            }
        },
    );
    sse(first.chain(rest)).into_response()
}

async fn log_stream(
    State(api): State<Api>,
    Path(app): Path<String>,
    headers: HeaderMap,
) -> Response {
    let ctx = match ctx_for(&api.core, &headers, true, false).await {
        Ok(c) => c,
        Err(e) => return error_response(e),
    };
    let app = match ctx.app(&app, scopes::LOGS).await {
        Ok(a) => a.app_id,
        Err(e) => return error_response(e),
    };
    struct St {
        ctx: Ctx,
        app: String,
        last: Option<(u64, String, String)>,
        pending: std::collections::VecDeque<lacho_runtime::LogLine>,
        primed: bool,
    }
    let s = stream::unfold(
        St {
            ctx,
            app,
            last: None,
            pending: Default::default(),
            primed: false,
        },
        |mut st| async move {
            loop {
                if let Some(line) = st.pending.pop_front() {
                    st.last = Some((line.ts, line.source.clone(), line.msg.clone()));
                    let data = serde_json::to_value(&line).unwrap_or_default();
                    return Some((event("log", &data), st));
                }
                if st.primed {
                    tokio::time::sleep(Duration::from_secs(1)).await;
                }
                st.primed = true;
                let lines = ops::deploys::read_logs(&st.ctx, &st.app, 200, None, None)
                    .await
                    .ok()?;
                let start = match &st.last {
                    None => 0,
                    Some((ts, source, msg)) => lines
                        .iter()
                        .rposition(|l| l.ts == *ts && &l.source == source && &l.msg == msg)
                        .map(|i| i + 1)
                        .unwrap_or_else(|| {
                            lines
                                .iter()
                                .position(|l| l.ts >= *ts)
                                .unwrap_or(lines.len())
                        }),
                };
                st.pending.extend(lines.into_iter().skip(start));
            }
        },
    );
    sse(s).into_response()
}

// ----------------------------------------------------------------------
// Uploads
// ----------------------------------------------------------------------

async fn upload_deploy(
    State(api): State<Api>,
    Path(app): Path<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let result = async {
        let ctx = ctx_for(&api.core, &headers, false, false).await?;
        let app = ctx.app(&app, scopes::DEPLOY).await?;
        if body.is_empty() {
            return Err(ApiError::bad_request("the body must be a .tar.gz archive"));
        }
        let dir = ctx
            .core
            .work_dir(&app.org_id, &app.app_id)
            .join(format!("upload-{}", uuid::Uuid::new_v4()));
        let dest = dir.clone();
        let files = tokio::task::spawn_blocking(move || crate::archive::unpack(&body, &dest))
            .await
            .map_err(|e| ApiError::internal(e.into()))?;
        let files = match files {
            Ok(n) => n,
            Err(e) => {
                let _ = tokio::fs::remove_dir_all(&dir).await;
                return Err(ApiError::bad_request(format!("invalid archive: {e:#}")));
            }
        };
        if !ctx.is_platform() {
            crate::package::drop_native(&dir);
        }
        let label = format!("upload ({files} files)");
        let _guard = ctx.core.build_lock.clone().lock_owned().await;
        let snapshot = match ctx
            .core
            .install_snapshot(&app.org_id, &app.app_id, &dir)
            .await
        {
            Ok(path) => path,
            Err(e) => {
                let _ = tokio::fs::remove_dir_all(&dir).await;
                return Err(ApiError::internal(e));
            }
        };
        drop(_guard);
        if app.kind != crate::db::AppKind::System && app.git.is_some() {
            crate::db::clear_app_git(&ctx.core.db, &app.org_id, &app.app_id).await?;
        }
        let started = ops::deploys::start_prepared(&ctx, &app, snapshot, &label, true).await?;
        ops::deploys::started_reply(started)
    }
    .await;
    match result {
        Ok(r) => reply_response(r),
        Err(e) => error_response(e),
    }
}

// ----------------------------------------------------------------------
// GitHub webhook
// ----------------------------------------------------------------------

async fn github_hook(State(api): State<Api>, headers: HeaderMap, body: Bytes) -> Response {
    match hooks::github(&api.core, &headers, &body).await {
        Ok(v) => Json(v).into_response(),
        Err(e) => error_response(e),
    }
}
