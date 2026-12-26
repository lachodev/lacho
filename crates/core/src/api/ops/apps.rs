use axum::http::Method;
use rand::RngCore;
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::{json, Value};

use crate::accounts::scopes;
use crate::api::op::{invalid, op, ApiError, Ctx, Op, Reply};
use crate::app_id;
use crate::db::{self, AppKind, AppResponse};
use crate::limits::{self, Scope};
use crate::state::{self, AddonSpec};

pub fn ops() -> Vec<Op> {
    vec![
        op(
            "apps.list",
            Method::GET,
            "/v1/orgs/{org}/apps",
            "Apps in an organization.",
            list,
        ),
        op(
            "apps.create",
            Method::POST,
            "/v1/orgs/{org}/apps",
            "Create an app. It is a Rust axum guest, a static site, or a browser frontend from index.html. Node and other servers do not run. Optionally link a GitHub repo as owner/name, attach sqlite, valkey, or postgres, and start the first deploy.",
            create,
        ),
        op(
            "apps.check_id",
            Method::GET,
            "/v1/app-ids/{id}",
            "Whether an app id is valid and free.",
            check_id,
        ),
        op(
            "apps.get",
            Method::GET,
            "/v1/apps/{app}",
            "One app with its latest deploy. `runtime` is true when the live release runs a guest.",
            get,
        ),
        op(
            "apps.update",
            Method::PATCH,
            "/v1/apps/{app}",
            "Change the name, runtime policy, server directory, or web directory. An empty directory clears that half. Both empty means index.html at the project root is the site.",
            update,
        ),
        op(
            "apps.delete",
            Method::DELETE,
            "/v1/apps/{app}",
            "Delete an app with its data, domains and certificates.",
            delete,
        ),
        op(
            "apps.restart",
            Method::POST,
            "/v1/apps/{app}/restart",
            "Restart the app's instances.",
            restart,
        ),
        op(
            "apps.backup",
            Method::POST,
            "/v1/apps/{app}/backups",
            "Back up one addon's files, or every addon on the app. The addon flushes first.",
            backup,
        ),
        op(
            "apps.backups",
            Method::GET,
            "/v1/apps/{app}/backups",
            "Backups stored for an app.",
            backups,
        ),
        op(
            "apps.restore",
            Method::POST,
            "/v1/apps/{app}/backups/{id}/restore",
            "Replace addon files from a backup and drop memory images so the next request reads them.",
            restore,
        ),
        op(
            "apps.backup_delete",
            Method::DELETE,
            "/v1/apps/{app}/backups/{id}",
            "Delete a backup. `addon` removes that addon from the backup and leaves the others.",
            delete_backup,
        ),
        op(
            "apps.backup_schedule",
            Method::GET,
            "/v1/apps/{app}/addons/{kind}/backup",
            "How often this addon is backed up.",
            backup_schedule,
        ),
        op(
            "apps.backup_schedule_set",
            Method::PUT,
            "/v1/apps/{app}/addons/{kind}/backup",
            "Set how often this addon is backed up, and how many backups to keep. every_secs is 0, 3600, 21600, 86400, or 604800. keep is 0 through 100. 0 keeps all.",
            set_backup_schedule,
        ),
        op(
            "apps.link_repo",
            Method::PUT,
            "/v1/apps/{app}/git",
            "Link or replace the GitHub repo. Accepts owner/name or a github.com URL, plus branch, directory, and autodeploy.",
            link_repo,
        ),
        op(
            "apps.unlink_repo",
            Method::DELETE,
            "/v1/apps/{app}/git",
            "Remove the GitHub repo. Later deploys come from a folder upload.",
            unlink_repo,
        ),
    ]
}

#[derive(Deserialize, JsonSchema)]
pub(crate) struct AppRef {
    pub app: String,
}

/// Addon data, runtime files, routes and certs. Each addon wipes its own data first.
pub(crate) async fn remove_runtime(ctx: &Ctx, app: &AppResponse) -> Result<(), ApiError> {
    let kinds = app.addons.iter().map(|a| a.kind.clone()).collect();
    ctx.core.remove_app_runtime(&app.app_id, kinds).await?;
    let _ = limits::delete(&ctx.core.db, Scope::App, &app.app_id).await;
    Ok(())
}

pub(crate) async fn apply_policy(
    ctx: &Ctx,
    app: &AppResponse,
    policy: Value,
) -> Result<AppResponse, ApiError> {
    crate::core::runtime_policy(&policy).map_err(invalid)?;
    let updated = db::patch_app(
        &ctx.core.db,
        &app.org_id,
        &app.app_id,
        None,
        Some(&policy),
        &ctx.core.config,
    )
    .await
    .map_err(invalid)?;
    ctx.core.apply_policy(&app.app_id, &policy).await?;
    Ok(updated)
}

async fn app_json(ctx: &Ctx, app: &AppResponse) -> Result<Value, ApiError> {
    let latest = db::list_deploys(&ctx.core.db, &app.app_id, 1, 0)
        .await?
        .deploys
        .into_iter()
        .next();
    let mut v = serde_json::to_value(app).map_err(|e| ApiError::internal(e.into()))?;
    v["latest_deploy"] = serde_json::to_value(latest).unwrap_or(Value::Null);
    v["snapshot"] = json!(ctx.core.has_snapshot(&app.org_id, &app.app_id));
    let runtime = ctx
        .core
        .runtime
        .manifest(&app.app_id)
        .ok()
        .flatten()
        .is_some_and(|m| m.guest.is_some());
    v["runtime"] = json!(runtime);
    Ok(v)
}

async fn list(ctx: Ctx, input: super::orgs::OrgRef) -> Result<Reply, ApiError> {
    ctx.org(&input.org, scopes::APPS_READ).await?;
    Reply::list(db::list_apps(&ctx.core.db, &input.org, &ctx.core.config).await?)
}

#[derive(Deserialize, JsonSchema, Clone)]
pub(crate) struct RepoLink {
    /// `owner/name`.
    pub repo: String,
    #[serde(default = "main_branch")]
    pub branch: String,
    /// Monorepo subdirectory.
    pub root: Option<String>,
    #[serde(default = "yes")]
    pub autodeploy: bool,
}

fn main_branch() -> String {
    "main".into()
}

fn yes() -> bool {
    true
}

#[derive(Deserialize, JsonSchema)]
struct CreateApp {
    org: String,
    name: String,
    /// DNS label; generated from the name when omitted.
    id: Option<String>,
    #[serde(default)]
    addons: Vec<AddonInput>,
    /// Runtime policy (memory, CPU, egress …).
    policy: Option<Value>,
    git: Option<RepoLink>,
    /// Start a deploy from the linked repo right away. Defaults to true when `git` is set.
    deploy: Option<bool>,
    /// Server directory inside the project. At least one of `server` and `ui`.
    #[serde(default)]
    server: Option<String>,
    /// Web directory inside the project.
    #[serde(default)]
    ui: Option<String>,
}

#[derive(Deserialize, JsonSchema)]
pub(crate) struct AddonInput {
    /// `sqlite`, `valkey` or `postgres`.
    pub kind: String,
    #[serde(default, flatten)]
    #[schemars(skip)]
    pub options: serde_json::Map<String, Value>,
}

fn layout_dir(label: &str, raw: Option<String>) -> Result<Option<String>, ApiError> {
    let Some(raw) = raw else {
        return Ok(None);
    };
    let path = raw.trim().trim_matches('/');
    if path.is_empty() {
        return Ok(None);
    }
    if path
        .split('/')
        .any(|p| p.is_empty() || p == "." || p == "..")
    {
        return Err(ApiError::bad_request(format!(
            "{label} must stay inside the project"
        )));
    }
    Ok(Some(path.to_string()))
}

fn app_name(raw: &str) -> Result<String, ApiError> {
    let name = raw.trim();
    if name.is_empty() || name.len() > 100 {
        return Err(ApiError::bad_request("name must be 1–100 characters"));
    }
    Ok(name.to_string())
}

fn slug(name: &str) -> String {
    let mut out = String::new();
    for c in name.chars() {
        if c.is_ascii_alphanumeric() {
            out.push(c.to_ascii_lowercase());
        } else if !out.ends_with('-') && !out.is_empty() {
            out.push('-');
        }
    }
    let out: String = out.trim_matches('-').chars().take(40).collect();
    let out = out.trim_end_matches('-').to_string();
    if out.is_empty() {
        "app".into()
    } else {
        out
    }
}

async fn generate_id(ctx: &Ctx, name: &str) -> Result<String, ApiError> {
    let base = slug(name);
    for _ in 0..8 {
        let mut b = [0u8; 2];
        rand::thread_rng().fill_bytes(&mut b);
        let id = format!("{base}-{}", hex::encode(b));
        if db::org_id_for_app(&ctx.core.db, &id).await?.is_none() {
            return Ok(id);
        }
    }
    Err(ApiError::conflict("could not find a free app id; pass one"))
}

fn check_id_shape(ctx: &Ctx, id: &str) -> Result<(), ApiError> {
    let shape = if ctx.is_platform() {
        app_id::validate_app_id_shape(id)
    } else {
        app_id::validate_app_id_reason(id)
    };
    shape.map_err(|r| ApiError::bad_request(format!("invalid app id: {r}")))?;
    if ctx.core.config.is_system_app(id) {
        return Err(ApiError::conflict("app id is reserved"));
    }
    Ok(())
}

fn validate_repo(repo: &str) -> Result<String, ApiError> {
    let raw = repo.trim();
    let path = if let Some(rest) = raw.strip_prefix("git@github.com:") {
        rest
    } else if let Some(rest) = raw.strip_prefix("ssh://git@github.com/") {
        rest
    } else if let Some(rest) = raw
        .strip_prefix("https://github.com/")
        .or_else(|| raw.strip_prefix("http://github.com/"))
        .or_else(|| raw.strip_prefix("https://www.github.com/"))
        .or_else(|| raw.strip_prefix("http://www.github.com/"))
    {
        rest
    } else if raw.contains("://") || raw.starts_with("git@") {
        return Err(ApiError::bad_request(
            "repo must be owner/name or a github.com URL",
        ));
    } else {
        raw
    };
    let url = raw.contains("://") || raw.starts_with("git@");
    let path = path.trim_matches('/').trim_end_matches(".git");
    let mut parts = path.split('/').filter(|part| !part.is_empty());
    let owner = parts.next();
    let name = parts.next();
    let extra = parts.next();
    if !url && extra.is_some() {
        return Err(ApiError::bad_request(
            "repo must be owner/name or a github.com URL",
        ));
    }
    match (owner, name) {
        (Some(owner), Some(name))
            if !owner.chars().any(char::is_whitespace)
                && !name.chars().any(char::is_whitespace) =>
        {
            Ok(format!("{owner}/{name}"))
        }
        _ => Err(ApiError::bad_request(
            "repo must be owner/name or a github.com URL",
        )),
    }
}

async fn link(ctx: &Ctx, app: &AppResponse, git: &RepoLink) -> Result<(), ApiError> {
    if app.kind == AppKind::System {
        return Err(ApiError::forbidden(
            "system apps are configured in lacho.toml",
        ));
    }
    let repo = validate_repo(&git.repo)?;
    let branch = git.branch.trim();
    if branch.is_empty() {
        return Err(ApiError::bad_request("branch required"));
    }
    let root = git
        .root
        .as_deref()
        .map(str::trim)
        .map(|r| r.trim_matches('/'))
        .filter(|r| !r.is_empty());
    if root.is_some_and(|r| r.split('/').any(|p| p == "..")) {
        return Err(ApiError::bad_request("root must stay inside the repo"));
    }
    db::set_app_git(
        &ctx.core.db,
        &app.org_id,
        &app.app_id,
        "github",
        &repo,
        branch,
        root,
        git.autodeploy,
        "",
    )
    .await
    .map_err(invalid)?;
    Ok(())
}

async fn create(ctx: Ctx, input: CreateApp) -> Result<Reply, ApiError> {
    ctx.org(&input.org, scopes::APPS_WRITE).await?;
    let name = app_name(&input.name)?;
    let id = match input.id.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        Some(id) => id.to_string(),
        None => generate_id(&ctx, &name).await?,
    };
    check_id_shape(&ctx, &id)?;
    if db::org_id_for_app(&ctx.core.db, &id).await?.is_some() {
        return Err(ApiError::conflict(format!("app id `{id}` is taken")));
    }
    if let Some(git) = &input.git {
        validate_repo(&git.repo)?;
    }
    if let Err(message) = ctx.core.intercept("before_create_app", &input.org, &id) {
        return Err(ApiError::forbidden(message));
    }
    let mut policy = state::merge_policy(input.policy);
    let mut addons = Vec::new();
    for a in input.addons {
        AddonSpec::validate_kind(&a.kind).map_err(ApiError::bad_request)?;
        if addons.iter().any(|x: &AddonSpec| x.kind == a.kind) {
            return Err(ApiError::bad_request(format!(
                "addon `{}` listed twice",
                a.kind
            )));
        }
        addons.push(AddonSpec {
            kind: a.kind,
            options: a.options,
        });
    }
    state::write_addons(&mut policy, &addons);
    crate::core::runtime_policy(&policy).map_err(invalid)?;
    let server_dir = layout_dir("server", input.server)?;
    let ui_dir = layout_dir("ui", input.ui)?;
    let config = &ctx.core.config;
    let app = db::create_app(
        &ctx.core.db,
        &input.org,
        &id,
        &name,
        &policy,
        &config.public_host_for_app(&id),
        &config.public_url_for_app(&id),
        AppKind::Guest,
    )
    .await
    .map_err(|e| ApiError::conflict(format!("{e:#}")))?;
    db::set_app_dirs(
        &ctx.core.db,
        &input.org,
        &id,
        server_dir.as_deref(),
        ui_dir.as_deref(),
    )
    .await
    .map_err(invalid)?;
    if let Err(e) = ctx.core.activate_app(&input.org, &id, &policy).await {
        let _ = db::delete_app(&ctx.core.db, &input.org, &id).await;
        return Err(e.into());
    }
    let mut deploy = Value::Null;
    if let Some(git) = &input.git {
        link(&ctx, &app, git).await?;
        if input.deploy.unwrap_or(true) {
            let app = db::get_app(&ctx.core.db, &input.org, &id, config).await?;
            let started = super::deploys::start(&ctx, &app, None, None).await?;
            deploy = serde_json::to_value(started.deploy).unwrap_or(Value::Null);
        }
    }
    let app = db::get_app(&ctx.core.db, &input.org, &id, config).await?;
    let mut body = app_json(&ctx, &app).await?;
    body["deploy"] = deploy;
    Reply::created(body)
}

#[derive(Deserialize, JsonSchema)]
struct IdRef {
    id: String,
}

async fn check_id(ctx: Ctx, input: IdRef) -> Result<Reply, ApiError> {
    ctx.authenticated()?;
    let id = input.id.trim();
    let reason = match check_id_shape(&ctx, id) {
        Err(e) => Some(e.message),
        Ok(()) if db::org_id_for_app(&ctx.core.db, id).await?.is_some() => {
            Some("app id is taken".into())
        }
        Ok(()) => None,
    };
    Reply::ok(json!({
        "id": id,
        "available": reason.is_none(),
        "reason": reason,
        "url": ctx.core.config.public_url_for_app(id),
    }))
}

async fn get(ctx: Ctx, input: AppRef) -> Result<Reply, ApiError> {
    let app = ctx.app(&input.app, scopes::APPS_READ).await?;
    Reply::ok(app_json(&ctx, &app).await?)
}

#[derive(Deserialize, JsonSchema)]
struct UpdateApp {
    app: String,
    name: Option<String>,
    /// Runtime policy (memory, CPU, egress …). Replaces the stored policy; addons are kept.
    policy: Option<Value>,
    /// Server directory. Empty clears it. Omitted leaves it.
    server: Option<String>,
    /// Web directory. Empty clears it. Omitted leaves it.
    ui: Option<String>,
}

async fn update(ctx: Ctx, input: UpdateApp) -> Result<Reply, ApiError> {
    let app = ctx.app(&input.app, scopes::APPS_WRITE).await?;
    let dirs = input.server.is_some() || input.ui.is_some();
    if input.name.is_none() && input.policy.is_none() && !dirs {
        return Err(ApiError::bad_request("nothing to update"));
    }
    if input.name.is_some() && app.kind == AppKind::System {
        return Err(ApiError::forbidden("system apps are named in lacho.toml"));
    }
    if dirs && app.kind == AppKind::System {
        return Err(ApiError::forbidden(
            "system apps are configured in lacho.toml",
        ));
    }
    if dirs {
        let (current_server, current_ui) = db::app_dirs(&ctx.core.db, &app.app_id).await?;
        let server = match input.server {
            Some(value) => layout_dir("server", Some(value))?,
            None => current_server,
        };
        let ui = match input.ui {
            Some(value) => layout_dir("ui", Some(value))?,
            None => current_ui,
        };
        db::set_app_dirs(
            &ctx.core.db,
            &app.org_id,
            &app.app_id,
            server.as_deref(),
            ui.as_deref(),
        )
        .await
        .map_err(invalid)?;
    }
    let name = input.name.as_deref().map(app_name).transpose()?;
    let policy = match input.policy {
        Some(mut p) => {
            if let Some(obj) = p.as_object_mut() {
                obj.remove("addons");
            }
            state::write_addons(&mut p, &app.addons);
            crate::core::runtime_policy(&p).map_err(invalid)?;
            Some(p)
        }
        None => None,
    };
    let updated = if name.is_some() || policy.is_some() {
        db::patch_app(
            &ctx.core.db,
            &app.org_id,
            &app.app_id,
            name.as_deref(),
            policy.as_ref(),
            &ctx.core.config,
        )
        .await
        .map_err(invalid)?
    } else {
        db::get_app(&ctx.core.db, &app.org_id, &app.app_id, &ctx.core.config).await?
    };
    if let Some(p) = &policy {
        ctx.core.apply_policy(&app.app_id, p).await?;
    }
    Reply::ok(app_json(&ctx, &updated).await?)
}

async fn delete(ctx: Ctx, input: AppRef) -> Result<Reply, ApiError> {
    let app = ctx.app(&input.app, scopes::APPS_WRITE).await?;
    if app.kind == AppKind::System {
        return Err(ApiError::forbidden("system apps cannot be deleted"));
    }
    remove_runtime(&ctx, &app).await?;
    let _ = tokio::fs::remove_dir_all(ctx.core.work_dir(&app.org_id, &app.app_id)).await;
    db::delete_app(&ctx.core.db, &app.org_id, &app.app_id).await?;
    if let Err(e) = ctx.core.analytics.forget_app(&app.app_id).await {
        tracing::warn!(app = %app.app_id, "analytics: could not delete data: {e}");
    }
    ctx.core.reconcile_routes().await?;
    Reply::done()
}

async fn restart(ctx: Ctx, input: AppRef) -> Result<Reply, ApiError> {
    let app = ctx.app(&input.app, scopes::DEPLOY).await?;
    ctx.core.restart_app(&app.app_id).await?;
    Reply::accepted(json!({ "app": app.app_id, "restarting": true }))
}

#[derive(Deserialize, JsonSchema)]
struct BackupReq {
    app: String,
    addon: Option<String>,
}

#[derive(Deserialize, JsonSchema)]
struct RestoreReq {
    app: String,
    id: String,
    addon: Option<String>,
}

async fn backup(ctx: Ctx, input: BackupReq) -> Result<Reply, ApiError> {
    let app = ctx.app(&input.app, scopes::DEPLOY).await?;
    let rec = ctx
        .core
        .backup_app(&app.app_id, input.addon.as_deref())
        .await?;
    Reply::ok(json!({ "id": rec.id, "app": app.app_id, "addons": rec.addons }))
}

async fn backups(ctx: Ctx, input: AppRef) -> Result<Reply, ApiError> {
    let app = ctx.app(&input.app, scopes::APPS_READ).await?;
    let items = ctx.core.list_backups(&app.app_id).await?;
    Reply::ok(json!({
        "items": items.into_iter().map(|r| json!({ "id": r.id, "addons": r.addons })).collect::<Vec<_>>()
    }))
}

async fn restore(ctx: Ctx, input: RestoreReq) -> Result<Reply, ApiError> {
    let app = ctx.app(&input.app, scopes::DEPLOY).await?;
    let rec = ctx
        .core
        .restore_app(&app.app_id, &input.id, input.addon.as_deref())
        .await?;
    Reply::ok(json!({ "id": rec.id, "app": app.app_id, "addons": rec.addons }))
}

async fn delete_backup(ctx: Ctx, input: RestoreReq) -> Result<Reply, ApiError> {
    let app = ctx.app(&input.app, scopes::DEPLOY).await?;
    ctx.core
        .delete_app_backup(&app.app_id, &input.id, input.addon.as_deref())
        .await
        .map_err(invalid)?;
    Reply::done()
}

#[derive(Deserialize, JsonSchema)]
struct AddonBackupRef {
    app: String,
    kind: String,
}

#[derive(Deserialize, JsonSchema)]
struct AddonBackupSchedule {
    app: String,
    kind: String,
    #[serde(default)]
    every_secs: Option<u64>,
    #[serde(default)]
    keep: Option<u64>,
}

async fn backup_schedule(ctx: Ctx, input: AddonBackupRef) -> Result<Reply, ApiError> {
    let app = ctx.app(&input.app, scopes::APPS_READ).await?;
    let target = crate::backup::app_target(&app.app_id, &input.kind).map_err(invalid)?;
    let (every, last, keep) = ctx.core.schedule(&target).await?;
    Reply::ok(json!({ "every_secs": every, "last_run": last, "keep": keep }))
}

async fn set_backup_schedule(ctx: Ctx, input: AddonBackupSchedule) -> Result<Reply, ApiError> {
    let app = ctx.app(&input.app, scopes::DEPLOY).await?;
    if input.every_secs.is_none() && input.keep.is_none() {
        return Err(ApiError::bad_request("set every_secs or keep"));
    }
    let target = crate::backup::app_target(&app.app_id, &input.kind).map_err(invalid)?;
    let (every, _, keep) = ctx.core.schedule(&target).await?;
    let every = input.every_secs.unwrap_or(every);
    let keep = input.keep.unwrap_or(keep);
    ctx.core
        .set_schedule(&target, every, keep)
        .await
        .map_err(invalid)?;
    Reply::ok(json!({ "every_secs": every, "keep": keep }))
}

#[derive(Deserialize, JsonSchema)]
struct LinkRepo {
    app: String,
    #[serde(flatten)]
    git: RepoLink,
}

async fn link_repo(ctx: Ctx, input: LinkRepo) -> Result<Reply, ApiError> {
    let app = ctx.app(&input.app, scopes::APPS_WRITE).await?;
    link(&ctx, &app, &input.git).await?;
    let app = db::get_app(&ctx.core.db, &app.org_id, &app.app_id, &ctx.core.config).await?;
    Reply::ok(app_json(&ctx, &app).await?)
}

async fn unlink_repo(ctx: Ctx, input: AppRef) -> Result<Reply, ApiError> {
    let app = ctx.app(&input.app, scopes::APPS_WRITE).await?;
    if app.kind == AppKind::System {
        return Err(ApiError::forbidden(
            "system apps are configured in lacho.toml",
        ));
    }
    db::clear_app_git(&ctx.core.db, &app.org_id, &app.app_id)
        .await
        .map_err(invalid)?;
    let app = db::get_app(&ctx.core.db, &app.org_id, &app.app_id, &ctx.core.config).await?;
    Reply::ok(app_json(&ctx, &app).await?)
}

#[cfg(test)]
mod tests {
    use super::{slug, validate_repo};

    #[test]
    fn slugs_names() {
        assert_eq!(slug("My Cool  App!"), "my-cool-app");
        assert_eq!(slug("--"), "app");
        assert_eq!(slug("Ünïcode ok"), "n-code-ok");
    }

    #[test]
    fn repo_accepts_owner_or_github_url() {
        assert_eq!(validate_repo("acme/app").unwrap(), "acme/app");
        assert_eq!(
            validate_repo("https://github.com/acme/app.git").unwrap(),
            "acme/app"
        );
        assert_eq!(
            validate_repo("git@github.com:acme/app.git").unwrap(),
            "acme/app"
        );
        assert_eq!(
            validate_repo("https://github.com/acme/app/tree/main").unwrap(),
            "acme/app"
        );
        assert!(validate_repo("https://gitlab.com/acme/app").is_err());
        assert!(validate_repo("acme/app/extra").is_err());
    }
}
