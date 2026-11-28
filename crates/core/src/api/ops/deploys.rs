use std::collections::HashMap;
use std::path::PathBuf;
use std::time::Duration;

use axum::http::Method;
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::{json, Value};

use crate::accounts::scopes;
use crate::api::op::{lenient, op, page, ApiError, Ctx, Op, Reply};
use crate::db::{self, AppResponse, DeployResponse, InsertDeploy};
use crate::env::validate_env_map;
use crate::events::{is_terminal, JobKind};
use crate::jobs::{self, DeployJob, RunJob, SourceSpec};

pub fn ops() -> Vec<Op> {
    vec![
        op("deploys.list", Method::GET, "/v1/apps/{app}/deploys", "Deploy history, newest first.", list),
        op("deploys.create", Method::POST, "/v1/apps/{app}/deploys", "Start a deploy. No source fetches the linked GitHub repo. `source.type` `snapshot` builds the stored folder upload. `github` fetches a repo. `path` is a directory on the server and needs the platform key. A folder upload is POST /v1/apps/{app}/deploys/upload: it stores the snapshot, clears a linked repo, and builds. Returns the deploy, which is also a job.", create),
        op("deploys.get", Method::GET, "/v1/deploys/{deploy}", "One deploy with its build log.", get),
        op("runs.list", Method::GET, "/v1/apps/{app}/runs", "Recent commands run in the app.", list_runs),
        op("runs.create", Method::POST, "/v1/apps/{app}/runs", "Run a command in the app's live release (e.g. `migrate`). Returns the run, which is also a job.", create_run),
        op("runs.get", Method::GET, "/v1/runs/{run}", "One run with its output.", get_run),
        op("jobs.get", Method::GET, "/v1/jobs/{job}", "A deploy or run by id. `wait_ms` blocks until it finishes or the time runs out.", get_job),
        op("logs.list", Method::GET, "/v1/apps/{app}/logs", "Recent app logs, oldest first.", logs),
    ]
}

// ----------------------------------------------------------------------
// Deploys
// ----------------------------------------------------------------------

#[derive(Deserialize, JsonSchema)]
struct ListInput {
    app: String,
    #[serde(default, deserialize_with = "lenient::opt_i64")]
    limit: Option<i64>,
    cursor: Option<String>,
}

async fn list(ctx: Ctx, input: ListInput) -> Result<Reply, ApiError> {
    let app = ctx.app(&input.app, scopes::APPS_READ).await?;
    let (limit, offset) = page(input.limit, input.cursor.as_deref(), 20, 100)?;
    let p = db::list_deploys(&ctx.core.db, &app.app_id, limit, offset).await?;
    let mut deploys = p.deploys;
    for deploy in &mut deploys {
        if deploy.status == "building" || deploy.status == "queued" {
            if let Some(log) = ctx.core.live_logs.get(&deploy.id) {
                deploy.build_log = Some(log);
            }
        }
    }
    let next = offset + (deploys.len() as i64);
    Reply::ok(json!({
        "items": deploys,
        "total": p.total,
        "next_cursor": (next < p.total).then(|| next.to_string()),
    }))
}

#[derive(Deserialize, JsonSchema)]
#[serde(tag = "type", rename_all = "lowercase")]
pub(crate) enum SourceInput {
    /// A GitHub repo. Fields default to the app's linked repo.
    Github {
        repo: Option<String>,
        #[serde(rename = "ref")]
        git_ref: Option<String>,
        root: Option<String>,
    },
    /// A directory on the server, inside the filesystem source root.
    Path { path: String },
    /// The folder snapshot stored for this app.
    Snapshot,
}

#[derive(Deserialize, JsonSchema)]
struct CreateDeploy {
    app: String,
    /// Defaults to the linked repo.
    source: Option<SourceInput>,
    /// Environment variables to set before building.
    env: Option<HashMap<String, String>>,
}

pub(crate) struct Started {
    pub deploy: DeployResponse,
    pub coalesced: bool,
}

async fn resolve_source(
    ctx: &Ctx,
    app: &AppResponse,
    source: Option<SourceInput>,
) -> Result<SourceSpec, ApiError> {
    let trim = |s: Option<String>| s.map(|s| s.trim().to_string()).filter(|s| !s.is_empty());
    let git = app.git.as_ref();
    let (repo, git_ref, root) = match source {
        Some(SourceInput::Snapshot) => {
            return Err(ApiError::internal(anyhow::anyhow!(
                "snapshot deploys are started from the stored tree"
            )));
        }
        Some(SourceInput::Path { path }) => {
            if !ctx.is_platform() {
                return Err(ApiError::forbidden(
                    "path sources need the platform key; upload an archive instead",
                ));
            }
            return Ok(SourceSpec {
                source: Some("filesystem".into()),
                path: Some(path),
                ..Default::default()
            });
        }
        Some(SourceInput::Github {
            repo,
            git_ref,
            root,
        }) => (trim(repo), trim(git_ref), trim(root)),
        None => (None, None, None),
    };
    let repo = repo
        .or_else(|| git.map(|g| g.repo.clone()))
        .ok_or_else(|| {
            ApiError::bad_request("link a repo, upload a folder, or build the stored snapshot")
        })?;
    let git_ref = git_ref
        .or_else(|| git.map(|g| g.branch.clone()))
        .unwrap_or_else(|| "main".into());
    let root = root.or_else(|| git.and_then(|g| g.root.clone()));
    let token =
        db::resolve_org_github_token(&ctx.core.db, &ctx.core.config.github_app, &app.org_id)
            .await?;
    Ok(SourceSpec {
        source: Some("github".into()),
        path: None,
        repo: Some(repo),
        git_ref: Some(git_ref),
        root,
        token,
    })
}

/// One open deploy per app: a second request returns the open one.
async fn begin(
    ctx: &Ctx,
    app: &AppResponse,
    source: SourceSpec,
    label: &str,
    env: Option<HashMap<String, String>>,
    prepared: Option<PathBuf>,
    keep_prepared: bool,
) -> Result<Started, ApiError> {
    let core = &ctx.core;
    let deploy_id = uuid::Uuid::new_v4().to_string();
    let (server, ui) = db::app_dirs(&core.db, &app.app_id).await?;
    let job = DeployJob {
        deploy_id: deploy_id.clone(),
        org_id: app.org_id.clone(),
        app_id: app.app_id.clone(),
        source,
        prepared,
        keep_prepared,
        env,
        server,
        ui,
    };
    match db::insert_deploy(&core.db, &deploy_id, &app.app_id, label).await? {
        InsertDeploy::AlreadyOpen(open) => {
            if let Some(dir) = job.prepared.filter(|_| !keep_prepared) {
                let _ = tokio::fs::remove_dir_all(dir).await;
            }
            Ok(Started {
                deploy: db::get_deploy(&core.db, &open.id).await?,
                coalesced: true,
            })
        }
        InsertDeploy::Created => {
            // The reply is the deploy as it was queued: read before the job
            // starts, which may move it on at once.
            let deploy = db::get_deploy(&core.db, &deploy_id).await?;
            core.events
                .status(JobKind::Deploy, &deploy_id, &app.app_id, "queued");
            jobs::spawn_deploy(core.clone(), job);
            Ok(Started { deploy, coalesced: false })
        }
    }
}

pub(crate) async fn start(
    ctx: &Ctx,
    app: &AppResponse,
    source: Option<SourceInput>,
    env: Option<HashMap<String, String>>,
) -> Result<Started, ApiError> {
    if let Some(env) = &env {
        validate_env_map(env).map_err(|e| ApiError::bad_request(e.to_string()))?;
    }
    if matches!(source, Some(SourceInput::Snapshot)) {
        let dir = ctx.core.snapshot_dir(&app.org_id, &app.app_id);
        if !dir.is_dir() {
            return Err(ApiError::bad_request(
                "upload a folder first; this app has no stored snapshot",
            ));
        }
        return begin(
            ctx,
            app,
            SourceSpec::default(),
            "folder snapshot",
            env,
            Some(dir),
            true,
        )
        .await;
    }
    let source = resolve_source(ctx, app, source).await?;
    let label = source.label();
    begin(ctx, app, source, &label, env, None, false).await
}

/// Deploy a project that is already unpacked at `dir`. `keep` leaves `dir` in place
/// (the app's stored snapshot).
pub(crate) async fn start_prepared(
    ctx: &Ctx,
    app: &AppResponse,
    dir: PathBuf,
    label: &str,
    keep: bool,
) -> Result<Started, ApiError> {
    begin(
        ctx,
        app,
        SourceSpec::default(),
        label,
        None,
        Some(dir),
        keep,
    )
    .await
}

pub(crate) fn started_reply(s: Started) -> Result<Reply, ApiError> {
    let mut body = serde_json::to_value(&s.deploy).map_err(|e| ApiError::internal(e.into()))?;
    body["coalesced"] = json!(s.coalesced);
    body["job"] = json!({ "id": s.deploy.id, "kind": "deploy" });
    if s.coalesced {
        Reply::ok(body)
    } else {
        Reply::accepted(body)
    }
}

async fn create(ctx: Ctx, input: CreateDeploy) -> Result<Reply, ApiError> {
    let app = ctx.app(&input.app, scopes::DEPLOY).await?;
    if input.env.is_some()
        && !ctx
            .can(&app.org_id, Some(&app.app_id), scopes::ENV_WRITE)
            .await
    {
        return Err(ApiError::forbidden(
            "setting env needs the `env:write` scope",
        ));
    }
    started_reply(start(&ctx, &app, input.source, input.env).await?)
}

#[derive(Deserialize, JsonSchema)]
struct DeployRef {
    deploy: String,
}

async fn get(ctx: Ctx, input: DeployRef) -> Result<Reply, ApiError> {
    let app_id = db::deploy_app_id(&ctx.core.db, &input.deploy)
        .await?
        .ok_or_else(|| ApiError::not_found("deploy"))?;
    ctx.app(&app_id, scopes::APPS_READ).await?;
    Reply::ok(db::get_deploy(&ctx.core.db, &input.deploy).await?)
}

// ----------------------------------------------------------------------
// Runs
// ----------------------------------------------------------------------

async fn list_runs(ctx: Ctx, input: ListInput) -> Result<Reply, ApiError> {
    let app = ctx.app(&input.app, scopes::RUN).await?;
    let (limit, _) = page(input.limit, None, 50, 200)?;
    Reply::list(db::list_runs(&ctx.core.db, &app.org_id, &app.app_id, limit).await?)
}

#[derive(Deserialize, JsonSchema)]
struct CreateRun {
    app: String,
    /// Command line for the guest's command entrypoint, e.g. `migrate --seed`.
    command: String,
}

async fn create_run(ctx: Ctx, input: CreateRun) -> Result<Reply, ApiError> {
    let app = ctx.app(&input.app, scopes::RUN).await?;
    let command = input.command.trim();
    if command.is_empty() || command.len() > 8_192 {
        return Err(ApiError::bad_request("command must be 1–8192 characters"));
    }
    let args = jobs::split_command(command).map_err(|e| ApiError::bad_request(e.to_string()))?;
    let Some(deploy) = app.current_deploy_id.as_deref() else {
        return Err(ApiError::conflict("the app has no live deploy"));
    };
    let run_id = uuid::Uuid::new_v4().to_string();
    let db = &ctx.core.db;
    match db::insert_run(
        db,
        &run_id,
        &app.org_id,
        &app.app_id,
        command,
        &format!("deploy:{deploy}"),
    )
    .await?
    {
        db::InsertRun::Created => {
            ctx.core
                .events
                .status(JobKind::Run, &run_id, &app.app_id, "queued");
            jobs::spawn_run(
                ctx.core.clone(),
                RunJob {
                    run_id: run_id.clone(),
                    app_id: app.app_id.clone(),
                    args,
                },
            );
            let run = db::get_run_by_id(db, &run_id)
                .await?
                .ok_or_else(|| ApiError::not_found("run"))?;
            let mut body = serde_json::to_value(run).map_err(|e| ApiError::internal(e.into()))?;
            body["job"] = json!({ "id": run_id, "kind": "run" });
            Reply::accepted(body)
        }
        db::InsertRun::AlreadyOpen(open) => Err(ApiError::conflict("a run is already in progress")
            .details(json!({ "run": open.id, "status": open.status }))),
    }
}

#[derive(Deserialize, JsonSchema)]
struct RunRef {
    run: String,
}

async fn get_run(ctx: Ctx, input: RunRef) -> Result<Reply, ApiError> {
    let app_id = db::run_app_id(&ctx.core.db, &input.run)
        .await?
        .ok_or_else(|| ApiError::not_found("run"))?;
    ctx.app(&app_id, scopes::RUN).await?;
    let run = db::get_run_by_id(&ctx.core.db, &input.run)
        .await?
        .ok_or_else(|| ApiError::not_found("run"))?;
    Reply::ok(run)
}

// ----------------------------------------------------------------------
// Jobs
// ----------------------------------------------------------------------

pub(crate) const MAX_WAIT_MS: i64 = 120_000;

/// `(kind, app_id)` of a job the caller may read.
pub(crate) async fn authorize_job(ctx: &Ctx, job: &str) -> Result<(JobKind, String), ApiError> {
    if let Some(app) = db::deploy_app_id(&ctx.core.db, job).await? {
        ctx.app(&app, scopes::APPS_READ).await?;
        return Ok((JobKind::Deploy, app));
    }
    if let Some(app) = db::run_app_id(&ctx.core.db, job).await? {
        ctx.app(&app, scopes::RUN).await?;
        return Ok((JobKind::Run, app));
    }
    Err(ApiError::not_found("job"))
}

pub(crate) async fn job_json(
    ctx: &Ctx,
    kind: JobKind,
    job: &str,
) -> Result<(Value, bool), ApiError> {
    let db = &ctx.core.db;
    let (status, detail) = match kind {
        JobKind::Deploy => {
            let d = db::get_deploy(db, job).await?;
            (
                d.status.clone(),
                serde_json::to_value(d).unwrap_or_default(),
            )
        }
        JobKind::Run => {
            let r = db::get_run_by_id(db, job)
                .await?
                .ok_or_else(|| ApiError::not_found("job"))?;
            (
                r.status.clone(),
                serde_json::to_value(r).unwrap_or_default(),
            )
        }
    };
    let done = is_terminal(&status);
    let ok = done.then(|| status == "live" || status == "succeeded");
    Ok((
        json!({
            "id": job,
            "kind": kind,
            "status": status,
            "done": done,
            "ok": ok,
            kind.as_str(): detail,
        }),
        done,
    ))
}

#[derive(Deserialize, JsonSchema)]
struct GetJob {
    job: String,
    /// Wait up to this long (max 120000) for the job to finish.
    #[serde(default, deserialize_with = "lenient::opt_i64")]
    wait_ms: Option<i64>,
}

async fn get_job(ctx: Ctx, input: GetJob) -> Result<Reply, ApiError> {
    let (kind, _) = authorize_job(&ctx, &input.job).await?;
    let wait = input.wait_ms.unwrap_or(0).clamp(0, MAX_WAIT_MS) as u64;
    let mut rx = ctx.core.events.subscribe();
    let (body, done) = job_json(&ctx, kind, &input.job).await?;
    if done || wait == 0 {
        return Reply::ok(body);
    }
    let job = input.job.clone();
    let _ = tokio::time::timeout(Duration::from_millis(wait), async {
        loop {
            match rx.recv().await {
                Ok(ev) if ev.job_id == job && ev.is_terminal() => break,
                Ok(_) => {}
                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => break,
                Err(_) => break,
            }
        }
    })
    .await;
    Reply::ok(job_json(&ctx, kind, &input.job).await?.0)
}

// ----------------------------------------------------------------------
// Logs
// ----------------------------------------------------------------------

#[derive(Deserialize, JsonSchema)]
struct LogsInput {
    app: String,
    /// 1–1000, default 200.
    #[serde(default, deserialize_with = "lenient::opt_i64")]
    limit: Option<i64>,
    /// Only lines newer than this unix timestamp (seconds).
    #[serde(default, deserialize_with = "lenient::opt_i64")]
    since: Option<i64>,
    /// `info`, `warn` or `error`.
    level: Option<String>,
}

pub(crate) async fn read_logs(
    ctx: &Ctx,
    app_id: &str,
    limit: usize,
    since: Option<u64>,
    level: Option<&str>,
) -> Result<Vec<lacho_runtime::LogLine>, ApiError> {
    let app = app_id.to_string();
    let lines = ctx.core.rt(move |rt| rt.logs(&app, limit)).await?;
    Ok(lines
        .into_iter()
        .filter(|l| since.is_none_or(|s| l.ts > s))
        .filter(|l| level.is_none_or(|lv| l.level == lv))
        .collect())
}

async fn logs(ctx: Ctx, input: LogsInput) -> Result<Reply, ApiError> {
    let app = ctx.app(&input.app, scopes::LOGS).await?;
    let limit = input.limit.unwrap_or(200).clamp(1, 1000) as usize;
    let since = input.since.map(|s| s.max(0) as u64);
    Reply::list(read_logs(&ctx, &app.app_id, limit, since, input.level.as_deref()).await?)
}
