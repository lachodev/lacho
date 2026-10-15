//! Per-app configuration: env, addons and custom domains.

use std::collections::HashMap;

use axum::http::{Method, StatusCode};
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::{json, Value};

use crate::accounts::scopes;
use crate::api::op::{lenient, op, ApiError, Ctx, Op, Reply};
use crate::db::{self, AppDomainResponse, AppKind, AppResponse};
use crate::dns01::dns_hints;
use crate::state;
use crate::tls;

pub fn ops() -> Vec<Op> {
    vec![
        op(
            "env.list",
            Method::GET,
            "/v1/apps/{app}/env",
            "Environment variable names; values with `reveal`.",
            list_env,
        ),
        op(
            "env.update",
            Method::PATCH,
            "/v1/apps/{app}/env",
            "Set and unset environment variables. The app restarts.",
            update_env,
        ),
        op(
            "env.clear",
            Method::DELETE,
            "/v1/apps/{app}/env",
            "Delete every environment variable.",
            clear_env,
        ),
        op(
            "addons.kinds",
            Method::GET,
            "/v1/addons",
            "Addon kinds this server can attach.",
            addon_kinds,
        )
        .public(),
        op(
            "addons.list",
            Method::GET,
            "/v1/apps/{app}/addons",
            "Addons attached to an app.",
            list_addons,
        ),
        op(
            "addons.add",
            Method::POST,
            "/v1/apps/{app}/addons",
            "Attach an addon.",
            add_addon,
        ),
        op(
            "addons.update",
            Method::PATCH,
            "/v1/apps/{app}/addons/{kind}",
            "Change an addon's options.",
            update_addon,
        ),
        op(
            "addons.remove",
            Method::DELETE,
            "/v1/apps/{app}/addons/{kind}",
            "Detach an addon and delete its data.",
            remove_addon,
        ),
        op(
            "addons.query",
            Method::POST,
            "/v1/apps/{app}/addons/{kind}/query",
            "Run SQL on the app's sqlite or postgres addon.",
            query_addon,
        ),
        op(
            "domains.list",
            Method::GET,
            "/v1/apps/{app}/domains",
            "Custom domains with the DNS records they need.",
            list_domains,
        ),
        op(
            "domains.add",
            Method::POST,
            "/v1/apps/{app}/domains",
            "Add a custom domain. Verify it once DNS points here.",
            add_domain,
        ),
        op(
            "domains.verify",
            Method::POST,
            "/v1/apps/{app}/domains/{hostname}/verify",
            "Check DNS and activate the domain; a certificate is issued in the background.",
            verify_domain,
        ),
        op(
            "domains.remove",
            Method::DELETE,
            "/v1/apps/{app}/domains/{hostname}",
            "Remove a custom domain and its certificate.",
            remove_domain,
        ),
    ]
}

// ----------------------------------------------------------------------
// Env
// ----------------------------------------------------------------------

#[derive(Deserialize, JsonSchema)]
struct ListEnv {
    app: String,
    /// Include values (needs `env:read`).
    #[serde(default, deserialize_with = "lenient::bool")]
    reveal: bool,
}

async fn env_body(ctx: &Ctx, app: &str, reveal: bool) -> Result<Value, ApiError> {
    let meta = ctx.core.env_meta(app).await?;
    let values = if reveal {
        ctx.core.env_values(app).await?
    } else {
        HashMap::new()
    };
    let items: Vec<_> = meta
        .keys
        .iter()
        .map(|k| match values.get(k) {
            Some(v) => json!({ "key": k, "value": v }),
            None => json!({ "key": k }),
        })
        .collect();
    Ok(json!({ "items": items, "updated_at": meta.updated_at, "next_cursor": null }))
}

async fn list_env(ctx: Ctx, input: ListEnv) -> Result<Reply, ApiError> {
    let scope = if input.reveal {
        scopes::ENV_READ
    } else {
        scopes::APPS_READ
    };
    let app = ctx.app(&input.app, scope).await?;
    Reply::ok(env_body(&ctx, &app.app_id, input.reveal).await?)
}

#[derive(Deserialize, JsonSchema)]
struct UpdateEnv {
    app: String,
    #[serde(default)]
    set: HashMap<String, String>,
    #[serde(default)]
    unset: Vec<String>,
}

async fn update_env(ctx: Ctx, input: UpdateEnv) -> Result<Reply, ApiError> {
    let app = ctx.app(&input.app, scopes::ENV_WRITE).await?;
    if input.set.is_empty() && input.unset.is_empty() {
        return Err(ApiError::bad_request("nothing to change"));
    }
    crate::env::validate_env_map(&input.set).map_err(|e| ApiError::bad_request(e.to_string()))?;
    for k in &input.unset {
        crate::env::validate_env_key(k)
            .map_err(|r| ApiError::bad_request(format!("invalid key {k:?}: {r}")))?;
        if input.set.contains_key(k) {
            return Err(ApiError::bad_request(format!("{k} is both set and unset")));
        }
    }
    if !input.unset.is_empty() {
        ctx.core.delete_env(&app.app_id, Some(input.unset)).await?;
    }
    if !input.set.is_empty() {
        ctx.core.set_env(&app.app_id, input.set).await?;
    }
    Reply::ok(env_body(&ctx, &app.app_id, false).await?)
}

async fn clear_env(ctx: Ctx, input: super::apps::AppRef) -> Result<Reply, ApiError> {
    let app = ctx.app(&input.app, scopes::ENV_WRITE).await?;
    ctx.core.delete_env(&app.app_id, None).await?;
    Reply::done()
}

// ----------------------------------------------------------------------
// Addons
// ----------------------------------------------------------------------

async fn addon_kinds(ctx: Ctx, _: crate::api::op::NoInput) -> Result<Reply, ApiError> {
    Reply::list(
        ctx.core
            .runtime
            .addon_kinds()
            .into_iter()
            .map(|k| json!({ "kind": k })),
    )
}

async fn list_addons(ctx: Ctx, input: super::apps::AppRef) -> Result<Reply, ApiError> {
    let app = ctx.app(&input.app, scopes::APPS_READ).await?;
    Reply::list(app.addons)
}

#[derive(Deserialize, JsonSchema)]
struct AddAddon {
    app: String,
    #[serde(flatten)]
    addon: super::apps::AddonInput,
}

fn find_addon(app: &AppResponse, kind: &str) -> Result<state::AddonSpec, ApiError> {
    app.addons
        .iter()
        .find(|a| a.kind == kind)
        .cloned()
        .ok_or_else(|| ApiError::not_found("addon"))
}

async fn add_addon(ctx: Ctx, input: AddAddon) -> Result<Reply, ApiError> {
    let app = ctx.app(&input.app, scopes::APPS_WRITE).await?;
    let kind = input.addon.kind.clone();
    if app.addons.iter().any(|a| a.kind == kind) {
        return Err(ApiError::conflict(format!(
            "addon `{kind}` is already attached"
        )));
    }
    let mut policy = state::policy_from_parts(&app.limits, &app.addons);
    state::upsert_addon(
        &mut policy,
        state::AddonSpec {
            kind: kind.clone(),
            options: input.addon.options,
        },
    )
    .map_err(ApiError::bad_request)?;
    let app = super::apps::apply_policy(&ctx, &app, policy).await?;
    Reply::created(find_addon(&app, &kind)?)
}

#[derive(Deserialize, JsonSchema)]
struct UpdateAddon {
    app: String,
    kind: String,
    #[serde(default)]
    #[schemars(with = "HashMap<String, Value>")]
    options: serde_json::Map<String, Value>,
}

async fn update_addon(ctx: Ctx, input: UpdateAddon) -> Result<Reply, ApiError> {
    let app = ctx.app(&input.app, scopes::APPS_WRITE).await?;
    find_addon(&app, &input.kind)?;
    let mut policy = state::policy_from_parts(&app.limits, &app.addons);
    let addon = state::patch_addon(&mut policy, &input.kind, input.options)
        .map_err(ApiError::bad_request)?;
    super::apps::apply_policy(&ctx, &app, policy).await?;
    Reply::ok(addon)
}

#[derive(Deserialize, JsonSchema)]
struct AddonRef {
    app: String,
    kind: String,
}

async fn remove_addon(ctx: Ctx, input: AddonRef) -> Result<Reply, ApiError> {
    let app = ctx.app(&input.app, scopes::APPS_WRITE).await?;
    find_addon(&app, &input.kind)?;
    ctx.core.remove_addon(&app.app_id, &input.kind).await?;
    let mut policy = state::policy_from_parts(&app.limits, &app.addons);
    state::delete_addon(&mut policy, &input.kind).map_err(ApiError::bad_request)?;
    super::apps::apply_policy(&ctx, &app, policy).await?;
    Reply::done()
}

#[derive(Deserialize, JsonSchema)]
struct QueryAddon {
    app: String,
    kind: String,
    /// One SQL statement, or several separated by `;` for postgres.
    sql: Option<String>,
    /// sqlite only: a raw Hrana v2 pipeline body (`{"requests": [...]}`).
    pipeline: Option<Value>,
}

async fn query_addon(ctx: Ctx, input: QueryAddon) -> Result<Reply, ApiError> {
    let app = ctx.app(&input.app, scopes::DATA).await?;
    find_addon(&app, &input.kind)?;
    let app_id = app.app_id.clone();
    match input.kind.as_str() {
        "sqlite" => {
            let body = match (input.pipeline, input.sql) {
                (Some(p), _) => p,
                (None, Some(sql)) => json!({ "requests": [
                    { "type": "execute", "stmt": { "sql": sql } },
                    { "type": "close" }
                ]}),
                (None, None) => return Err(ApiError::bad_request("sql or pipeline required")),
            };
            let bytes = serde_json::to_vec(&body).map_err(|e| ApiError::internal(e.into()))?;
            let out = ctx
                .core
                .rt(move |rt| {
                    rt.sqlite_execute(&app_id, &bytes)
                        .map_err(|e| anyhow::anyhow!("{e}"))
                })
                .await
                .map_err(|e| ApiError::upstream(format!("{e:#}")))?;
            Reply::ok(
                serde_json::from_slice::<Value>(&out)
                    .map_err(|e| ApiError::upstream(e.to_string()))?,
            )
        }
        "postgres" => {
            let sql = input
                .sql
                .filter(|s| !s.trim().is_empty())
                .ok_or_else(|| ApiError::bad_request("sql required"))?;
            let (status, out) = ctx
                .core
                .rt(move |rt| {
                    rt.postgres_execute(&app_id, "sql", sql.as_bytes())
                        .map_err(|e| anyhow::anyhow!("{e}"))
                })
                .await
                .map_err(|e| ApiError::upstream(format!("{e:#}")))?;
            let body: Value =
                serde_json::from_slice(&out).map_err(|e| ApiError::upstream(e.to_string()))?;
            Reply::with(
                StatusCode::from_u16(status).unwrap_or(StatusCode::BAD_GATEWAY),
                body,
            )
        }
        other => Err(ApiError::bad_request(format!(
            "addon `{other}` does not take queries"
        ))),
    }
}

// ----------------------------------------------------------------------
// Domains
// ----------------------------------------------------------------------

fn domain_json(d: &AppDomainResponse, public_base: &str) -> Value {
    let hints = dns_hints(&d.hostname, &d.cname_target, public_base);
    json!({
        "id": d.id,
        "hostname": d.hostname,
        "status": d.status,
        "target": d.cname_target,
        "verified_at": d.verified_at,
        "last_error": d.last_error,
        "created_at": d.created_at,
        "kind": hints.kind,
        "dns_records": hints.records,
    })
}

fn guest_only(app: &AppResponse) -> Result<(), ApiError> {
    if app.kind == AppKind::System {
        return Err(ApiError::forbidden(
            "system app hosts are configured in lacho.toml",
        ));
    }
    Ok(())
}

async fn one_domain(ctx: &Ctx, app_id: &str, hostname: &str) -> Result<Value, ApiError> {
    let target = ctx.core.config.public_host_for_app(app_id);
    let d = db::list_app_domains(&ctx.core.db, app_id, &target)
        .await?
        .into_iter()
        .find(|d| d.hostname == hostname)
        .ok_or_else(|| ApiError::not_found("domain"))?;
    Ok(domain_json(&d, &ctx.core.config.public_base))
}

async fn list_domains(ctx: Ctx, input: super::apps::AppRef) -> Result<Reply, ApiError> {
    let app = ctx.app(&input.app, scopes::APPS_READ).await?;
    let target = ctx.core.config.public_host_for_app(&app.app_id);
    let items: Vec<_> = db::list_app_domains(&ctx.core.db, &app.app_id, &target)
        .await?
        .iter()
        .map(|d| domain_json(d, &ctx.core.config.public_base))
        .collect();
    Reply::ok(json!({ "items": items, "target": target, "next_cursor": null }))
}

#[derive(Deserialize, JsonSchema)]
struct AddDomain {
    app: String,
    hostname: String,
}

async fn add_domain(ctx: Ctx, input: AddDomain) -> Result<Reply, ApiError> {
    let app = ctx.app(&input.app, scopes::APPS_WRITE).await?;
    guest_only(&app)?;
    let hostname = db::normalize_hostname(&input.hostname)
        .map_err(|e| ApiError::bad_request(e.to_string()))?;
    let target = ctx.core.config.public_host_for_app(&app.app_id);
    if hostname == target || hostname.ends_with(&format!(".{}", ctx.core.config.public_base)) {
        return Err(ApiError::bad_request(format!(
            "{hostname} is under the platform domain"
        )));
    }
    let d = db::insert_app_domain(&ctx.core.db, &app.app_id, &hostname, &target)
        .await
        .map_err(|e| {
            let msg = e.to_string();
            if msg.contains("already has") {
                ApiError::conflict(msg)
            } else {
                ApiError::bad_request(msg)
            }
        })?;
    Reply::created(domain_json(&d, &ctx.core.config.public_base))
}

#[derive(Deserialize, JsonSchema)]
struct DomainRef {
    app: String,
    hostname: String,
}

async fn fail_domain(ctx: &Ctx, app: &str, hostname: &str, msg: String) -> ApiError {
    let _ = db::mark_domain_failed(&ctx.core.db, app, hostname, &msg).await;
    ApiError::new(StatusCode::UNPROCESSABLE_ENTITY, "dns_not_ready", msg)
}

async fn verify_domain(ctx: Ctx, input: DomainRef) -> Result<Reply, ApiError> {
    let app = ctx.app(&input.app, scopes::APPS_WRITE).await?;
    guest_only(&app)?;
    let hostname = db::normalize_hostname(&input.hostname)
        .map_err(|e| ApiError::bad_request(e.to_string()))?;
    let (_, status, _) = db::get_app_domain(&ctx.core.db, &app.app_id, &hostname)
        .await?
        .ok_or_else(|| ApiError::not_found("domain"))?;
    let target = ctx.core.config.public_host_for_app(&app.app_id);
    if status != "active" {
        match ctx.core.dns.points_to_app_host(&hostname, &target).await {
            Ok(true) => {}
            Ok(false) => {
                return Err(fail_domain(
                    &ctx,
                    &app.app_id,
                    &hostname,
                    format!("{hostname} does not point to {target}"),
                )
                .await)
            }
            Err(e) => {
                return Err(fail_domain(
                    &ctx,
                    &app.app_id,
                    &hostname,
                    format!("DNS lookup failed: {e}"),
                )
                .await)
            }
        }
        if hostname.starts_with("*.") {
            let hints = dns_hints(&hostname, &target, &ctx.core.config.public_base);
            if let Some(acme) = hints.records.iter().find(|r| r.purpose == "acme") {
                match ctx.core.dns.cname_points_to(&acme.name, &acme.value).await {
                    Ok(true) => {}
                    Ok(false) => {
                        return Err(fail_domain(
                            &ctx,
                            &app.app_id,
                            &hostname,
                            format!("{} does not CNAME to {}", acme.name, acme.value),
                        )
                        .await)
                    }
                    Err(e) => {
                        return Err(fail_domain(
                            &ctx,
                            &app.app_id,
                            &hostname,
                            format!("DNS lookup failed for {}: {e}", acme.name),
                        )
                        .await)
                    }
                }
            }
        }
        db::mark_domain_active(&ctx.core.db, &app.app_id, &hostname)
            .await
            .map_err(|e| {
                let msg = e.to_string();
                if msg.contains("already active") {
                    ApiError::conflict(msg)
                } else {
                    ApiError::bad_request(msg)
                }
            })?;
    }
    ctx.core.reconcile_routes().await?;
    tls::spawn_hostname_cert(&ctx.core, &app.app_id, &hostname);
    Reply::ok(one_domain(&ctx, &app.app_id, &hostname).await?)
}

async fn remove_domain(ctx: Ctx, input: DomainRef) -> Result<Reply, ApiError> {
    let app = ctx.app(&input.app, scopes::APPS_WRITE).await?;
    let hostname = db::normalize_hostname(&input.hostname)
        .map_err(|e| ApiError::bad_request(e.to_string()))?;
    let was_active = db::delete_app_domain(&ctx.core.db, &app.app_id, &hostname)
        .await
        .map_err(|e| {
            if e.to_string().contains("not found") {
                ApiError::not_found("domain")
            } else {
                ApiError::bad_request(e.to_string())
            }
        })?;
    let _ = db::delete_app_cert(&ctx.core.db, &hostname).await;
    if let Some(host) = was_active {
        ctx.core.reconcile_routes().await?;
        ctx.core.edge.delete_cert(&host);
    }
    Reply::done()
}
