use std::collections::HashMap;

use axum::http::Method;
use lacho_runtime::UsageLimits;
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::{json, Value};

use crate::accounts::scopes;
use crate::api::op::{invalid, op, ApiError, Ctx, Op, Reply};
use crate::db;
use crate::limits::{self, Scope};

pub fn ops() -> Vec<Op> {
    vec![
        op(
            "usage.org",
            Method::GET,
            "/v1/orgs/{org}/usage",
            "Resource use this period for an org and each app, against its limits.",
            org_usage,
        ),
        op(
            "usage.app",
            Method::GET,
            "/v1/apps/{app}/usage",
            "Resource use this period for one app.",
            app_usage,
        ),
        op(
            "limits.org.get",
            Method::GET,
            "/v1/orgs/{org}/limits",
            "An org's usage limits.",
            get_org_limits,
        ),
        op(
            "limits.org.set",
            Method::PUT,
            "/v1/orgs/{org}/limits",
            "Set an org's usage limits. Omitted fields are unlimited.",
            set_org_limits,
        ),
        op(
            "limits.app.get",
            Method::GET,
            "/v1/apps/{app}/limits",
            "An app's usage limits and what applies after the org's.",
            get_app_limits,
        ),
        op(
            "limits.app.set",
            Method::PUT,
            "/v1/apps/{app}/limits",
            "Set an app's usage limits, within the org's.",
            set_app_limits,
        ),
    ]
}

fn totals(apps: &[lacho_runtime::AppUsageReport], memory_bytes: u64) -> Value {
    let mut t = json!({
        "memory_bytes": memory_bytes,
        "gb_hours_milli": 0u64,
        "cpu_cycles": 0u64,
        "requests": 0u64,
        "egress_bytes": 0u64,
        "disk_bytes": 0u64,
        "build_ms": 0u64,
    });
    for a in apps {
        for (k, v) in [
            ("gb_hours_milli", a.usage.gb_hours_milli),
            ("cpu_cycles", a.usage.cpu_cycles),
            ("requests", a.usage.requests),
            ("egress_bytes", a.usage.egress_bytes),
            ("disk_bytes", a.usage.disk_bytes),
            ("build_ms", a.usage.build_ms),
        ] {
            t[k] = json!(t[k].as_u64().unwrap_or(0) + v);
        }
    }
    t
}

fn app_entry(app_id: &str, u: Option<&lacho_runtime::AppUsageReport>) -> Value {
    json!({
        "app": app_id,
        "running": u.map(|x| x.running).unwrap_or(false),
        "memory_bytes": u.map(|x| x.memory_bytes).unwrap_or(0),
        "memory_parts": u.map(|x| x.memory_parts.clone()).unwrap_or_default(),
        "usage": u.map(|x| x.usage.clone()).unwrap_or_default(),
    })
}

async fn org_usage(ctx: Ctx, input: super::orgs::OrgRef) -> Result<Reply, ApiError> {
    ctx.org(&input.org, scopes::ORG_READ).await?;
    let org = input.org.clone();
    let usage = ctx.core.rt(move |rt| rt.usage(&org)).await?;
    let stored = limits::get(&ctx.core.db, Scope::Org, &input.org).await?;
    let listed = db::list_apps(&ctx.core.db, &input.org, &ctx.core.config).await?;
    let by_id: HashMap<&str, &lacho_runtime::AppUsageReport> =
        usage.apps.iter().map(|a| (a.app_id.as_str(), a)).collect();
    let apps: Vec<_> = listed
        .iter()
        .map(|a| app_entry(&a.app_id, by_id.get(a.app_id.as_str()).copied()))
        .collect();
    Reply::ok(json!({
        "period_ends_at": usage.period_ends_at,
        "totals": totals(&usage.apps, usage.memory_bytes),
        "limits": stored.limits,
        "locked": stored.locked,
        "apps": apps,
    }))
}

async fn app_usage(ctx: Ctx, input: super::apps::AppRef) -> Result<Reply, ApiError> {
    let app = ctx.app(&input.app, scopes::APPS_READ).await?;
    let org = app.org_id.clone();
    let usage = ctx.core.rt(move |rt| rt.usage(&org)).await?;
    let entry = usage.apps.iter().find(|a| a.app_id == app.app_id);
    let stored = limits::get(&ctx.core.db, Scope::App, &app.app_id).await?;
    let mut body = app_entry(&app.app_id, entry);
    body["period_ends_at"] = json!(usage.period_ends_at);
    body["limits"] = serde_json::to_value(&stored.limits).unwrap_or_default();
    Reply::ok(body)
}

#[derive(Deserialize, JsonSchema)]
struct SetOrgLimits {
    org: String,
    #[serde(default)]
    #[schemars(with = "Value")]
    limits: UsageLimits,
    /// Platform key only: stop org members from changing these limits.
    locked: Option<bool>,
}

#[derive(Deserialize, JsonSchema)]
struct SetAppLimits {
    app: String,
    #[serde(default)]
    #[schemars(with = "Value")]
    limits: UsageLimits,
    /// Platform key only.
    locked: Option<bool>,
}

fn limits_body(stored: &limits::StoredLimits) -> Value {
    json!({ "limits": stored.limits, "locked": stored.locked })
}

fn lock_change(ctx: &Ctx, current: bool, requested: Option<bool>) -> Result<(), ApiError> {
    if ctx.is_platform() {
        return Ok(());
    }
    if requested.is_some() {
        return Err(ApiError::forbidden("only the platform key can lock limits"));
    }
    if current {
        return Err(ApiError::forbidden("these limits are locked"));
    }
    Ok(())
}

async fn get_org_limits(ctx: Ctx, input: super::orgs::OrgRef) -> Result<Reply, ApiError> {
    ctx.org(&input.org, scopes::ORG_READ).await?;
    Reply::ok(limits_body(
        &limits::get(&ctx.core.db, Scope::Org, &input.org).await?,
    ))
}

async fn set_org_limits(ctx: Ctx, input: SetOrgLimits) -> Result<Reply, ApiError> {
    ctx.org(&input.org, scopes::ORG_ADMIN).await?;
    let current = limits::get(&ctx.core.db, Scope::Org, &input.org).await?;
    lock_change(&ctx, current.locked, input.locked)?;
    let stored = ctx
        .core
        .set_limits(Scope::Org, &input.org, input.limits, input.locked)
        .await
        .map_err(invalid)?;
    Reply::ok(limits_body(&stored))
}

async fn get_app_limits(ctx: Ctx, input: super::apps::AppRef) -> Result<Reply, ApiError> {
    let app = ctx.app(&input.app, scopes::APPS_READ).await?;
    let stored = limits::get(&ctx.core.db, Scope::App, &app.app_id).await?;
    let org = limits::get(&ctx.core.db, Scope::Org, &app.org_id).await?;
    let mut body = limits_body(&stored);
    body["effective"] =
        serde_json::to_value(stored.limits.tighten(&org.limits)).unwrap_or_default();
    Reply::ok(body)
}

async fn set_app_limits(ctx: Ctx, input: SetAppLimits) -> Result<Reply, ApiError> {
    let app = ctx.app(&input.app, scopes::APPS_WRITE).await?;
    let current = limits::get(&ctx.core.db, Scope::App, &app.app_id).await?;
    lock_change(&ctx, current.locked, input.locked)?;
    let stored = ctx
        .core
        .set_limits(Scope::App, &app.app_id, input.limits, input.locked)
        .await
        .map_err(invalid)?;
    Reply::ok(limits_body(&stored))
}
