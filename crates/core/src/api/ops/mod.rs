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

use super::op::{op, ApiError, Ctx, NoInput, Op, Reply};
use crate::accounts;

/// Every operation, in the order the schema lists them.
pub fn all() -> Vec<Op> {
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
    ];
    ops.extend(me::ops());
    ops.extend(orgs::ops());
    ops.extend(keys::ops());
    ops.extend(apps::ops());
    ops.extend(deploys::ops());
    ops.extend(config::ops());
    ops.extend(usage::ops());
    ops.extend(github::ops());
    ops
}

async fn status(ctx: Ctx, _: NoInput) -> Result<Reply, ApiError> {
    let c = &ctx.core.config;
    Reply::ok(json!({
        "version": env!("CARGO_PKG_VERSION"),
        "public_base": c.public_base,
        "dashboard_url": c.dashboard_url(),
        "tls": c.tls_mode,
        "github_app": {
            "configured": c.github_app.is_configured(),
            "slug": (!c.github_app.slug.is_empty()).then_some(&c.github_app.slug),
        },
        "addons": ctx.core.runtime.addon_kinds(),
        "upload_max_bytes": c.max_upload_bytes,
        "setup_needed": !accounts::has_user(&ctx.core.db).await?,
        "sign_in": "magic_link",
    }))
}

async fn list_ops(_: Ctx, _: NoInput) -> Result<Reply, ApiError> {
    let mut items: Vec<_> = all().iter().map(Op::describe).collect();
    items.extend(super::http_only().into_iter());
    Reply::list(items)
}
