pub(crate) mod analytics;
pub(crate) mod apps;
pub(crate) mod config;
pub(crate) mod deploys;
pub(crate) mod github;
pub(crate) mod keys;
pub(crate) mod me;
pub(crate) mod orgs;
pub(crate) mod usage;

use axum::http::Method;
use serde_json::json;

use super::op::{invalid, op, ApiError, Ctx, NoInput, Op, Reply};
use crate::accounts;

/// REST operations. GitHub registers its own.
pub(crate) fn rest() -> Vec<Op> {
    let mut ops = vec![
        op(
            "system.status",
            Method::GET,
            "/v1/status",
            "Server version and what is configured.",
            status,
        )
        .public(),
        op(
            "system.ops",
            Method::GET,
            "/v1/ops",
            "Every operation with its input schema.",
            list_ops,
        )
        .public(),
        op(
            "system.backup",
            Method::POST,
            "/v1/backups",
            "Back up the platform database, TLS material, and platform key.",
            backup_platform,
        ),
        op(
            "system.backups",
            Method::GET,
            "/v1/backups",
            "Platform backups.",
            list_platform_backups,
        ),
        op(
            "system.backup_schedule",
            Method::GET,
            "/v1/backups/schedule",
            "How often the platform is backed up.",
            platform_schedule,
        ),
        op(
            "system.backup_schedule_set",
            Method::PUT,
            "/v1/backups/schedule",
            "Set how often the platform is backed up, and how many backups to keep. every_secs is 0, 3600, 21600, 86400, or 604800. keep is 0 through 100. 0 keeps all.",
            set_platform_schedule,
        ),
        op(
            "system.restore",
            Method::POST,
            "/v1/backups/{id}/restore",
            "Restore a platform backup into this process.",
            restore_platform,
        ),
        op(
            "system.backup_delete",
            Method::DELETE,
            "/v1/backups/{id}",
            "Delete a platform backup.",
            delete_platform_backup,
        ),
    ];
    ops.extend(me::ops());
    ops.extend(orgs::ops());
    ops.extend(keys::ops());
    ops.extend(apps::ops());
    ops.extend(deploys::ops());
    ops.extend(config::ops());
    ops.extend(usage::ops());
    ops.extend(analytics::ops());
    ops
}

pub(crate) fn operator(ctx: &Ctx) -> Result<(), ApiError> {
    match ctx.caller {
        crate::api::op::Caller::Platform | crate::api::op::Caller::User { .. } => Ok(()),
        _ => Err(ApiError::forbidden(
            "this needs a signed-in user or the platform key",
        )),
    }
}

async fn backup_platform(ctx: Ctx, _: NoInput) -> Result<Reply, ApiError> {
    operator(&ctx)?;
    let id = ctx.core.backup_platform().await?;
    Reply::ok(json!({ "id": id }))
}

async fn list_platform_backups(ctx: Ctx, _: NoInput) -> Result<Reply, ApiError> {
    operator(&ctx)?;
    let items = ctx.core.list_platform_backups().await?;
    Reply::ok(json!({
        "items": items
            .into_iter()
            .map(|r| json!({ "id": r.id, "addons": r.addons }))
            .collect::<Vec<_>>()
    }))
}

async fn platform_schedule(ctx: Ctx, _: NoInput) -> Result<Reply, ApiError> {
    operator(&ctx)?;
    let (every, last, keep) = ctx.core.schedule("platform").await?;
    Reply::ok(json!({ "every_secs": every, "last_run": last, "keep": keep }))
}

#[derive(serde::Deserialize, schemars::JsonSchema)]
struct ScheduleBody {
    #[serde(default)]
    every_secs: Option<u64>,
    #[serde(default)]
    keep: Option<u64>,
}

async fn set_platform_schedule(ctx: Ctx, input: ScheduleBody) -> Result<Reply, ApiError> {
    operator(&ctx)?;
    if input.every_secs.is_none() && input.keep.is_none() {
        return Err(ApiError::bad_request("set every_secs or keep"));
    }
    let (every, _, keep) = ctx.core.schedule("platform").await?;
    let every = input.every_secs.unwrap_or(every);
    let keep = input.keep.unwrap_or(keep);
    ctx.core
        .set_schedule("platform", every, keep)
        .await
        .map_err(invalid)?;
    Reply::ok(json!({ "every_secs": every, "keep": keep }))
}

async fn delete_platform_backup(ctx: Ctx, input: RestorePlatform) -> Result<Reply, ApiError> {
    operator(&ctx)?;
    ctx.core
        .delete_platform_backup(&input.id)
        .await
        .map_err(invalid)?;
    Reply::done()
}

#[derive(serde::Deserialize, schemars::JsonSchema)]
struct RestorePlatform {
    id: String,
}

async fn restore_platform(ctx: Ctx, input: RestorePlatform) -> Result<Reply, ApiError> {
    operator(&ctx)?;
    ctx.core
        .restore_platform(&input.id)
        .await
        .map_err(invalid)?;
    Reply::ok(json!({ "id": input.id }))
}

async fn status(ctx: Ctx, _: NoInput) -> Result<Reply, ApiError> {
    let c = &ctx.core.config;
    let mem = crate::process_mem::process_memory();
    let guests = ctx.core.runtime.stats();
    let host = &ctx.core.host;
    Reply::ok(json!({
        "version": env!("CARGO_PKG_VERSION"),
        "profile": if cfg!(debug_assertions) { "debug" } else { "release" },
        "process": {
            "memory_bytes": mem.footprint_bytes,
            "resident_bytes": mem.resident_bytes,
        },
        "guests": {
            "memory_bytes": guests.host_memory_bytes,
            "warm": guests.warm,
        },
        "public_base": c.public_base,
        "public_url_scheme": c.public_url_scheme,
        "public_port": c.public_port,
        "dashboard_url": c.dashboard_url(),
        "data_dir": c.data_dir.display().to_string(),
        "org_creation": c.org_creation,
        "tls": c.tls_mode,
        "listen": {
            "api": host.listen_api,
            "http": host.listen_http,
            "https": host.listen_https,
            "redirect_https": host.redirect_https,
        },
        "builder": {
            "runtimes": [
                { "id": "rust", "enabled": host.rust },
                { "id": "go", "enabled": host.go },
            ],
        },
        "github_app": {
            "configured": c.github_app.is_configured(),
            "slug": (!c.github_app.slug.is_empty()).then_some(&c.github_app.slug),
        },
        "addons": ctx.core.runtime.addon_kinds(),
        "backup": ctx.core.config.backup_location(),
        "upload_max_bytes": c.max_upload_bytes,
        // What `lacho build` builds a package for this server with.
        "lacho": lacho_runtime::LACHO_BUILD,
        "target": crate::package::host_target(),
        "setup_needed": !accounts::has_user(&ctx.core.db).await?,
        "sign_in": "magic_link",
        "plugins": ctx.core.surface.plugins,
        "ui": ctx.core.surface.ui.iter().map(|u| json!({
            "slot": u.slot,
            "source": u.source,
        })).collect::<Vec<_>>(),
    }))
}

async fn list_ops(ctx: Ctx, _: NoInput) -> Result<Reply, ApiError> {
    let mut items: Vec<_> = ctx.core.api_ops.iter().map(Op::describe).collect();
    items.extend(ctx.core.http_ops.iter().cloned());
    Reply::list(items)
}
