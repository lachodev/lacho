use axum::http::Method;
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::json;

use crate::accounts::{self, scopes, NewKey};
use crate::api::op::{op, ApiError, Caller, Ctx, NoInput, Op, Reply};

pub fn ops() -> Vec<Op> {
    vec![
        op(
            "scopes.list",
            Method::GET,
            "/v1/scopes",
            "Scopes an API key can hold.",
            list_scopes,
        )
        .public(),
        op(
            "keys.list",
            Method::GET,
            "/v1/orgs/{org}/keys",
            "API keys of an organization.",
            list,
        ),
        op(
            "keys.create",
            Method::POST,
            "/v1/orgs/{org}/keys",
            "Create an API key. The token is returned once.",
            create,
        ),
        op(
            "keys.update",
            Method::PATCH,
            "/v1/keys/{key}",
            "Rename a key or change its scopes.",
            update,
        ),
        op(
            "keys.revoke",
            Method::DELETE,
            "/v1/keys/{key}",
            "Revoke a key.",
            revoke,
        ),
    ]
}

async fn list_scopes(_: Ctx, _: NoInput) -> Result<Reply, ApiError> {
    let mut items = vec![
        json!({ "scope": scopes::ALL, "description": "Everything, including deleting the org" }),
    ];
    items.extend(
        scopes::CATALOG
            .iter()
            .map(|(scope, description)| json!({ "scope": scope, "description": description })),
    );
    Reply::list(items)
}

#[derive(Deserialize, JsonSchema)]
struct ListKeys {
    org: String,
    /// Only keys limited to this app.
    app: Option<String>,
}

async fn list(ctx: Ctx, input: ListKeys) -> Result<Reply, ApiError> {
    ctx.org(&input.org, scopes::ORG_ADMIN).await?;
    Reply::list(accounts::list_keys(&ctx.core.db, &input.org, input.app.as_deref()).await?)
}

#[derive(Deserialize, JsonSchema)]
struct CreateKey {
    org: String,
    name: String,
    /// Limit the key to one app.
    app: Option<String>,
    /// Defaults to `["*"]` for org keys and `["apps:read", "deploy", "logs:read"]` for app keys.
    scopes: Option<Vec<String>>,
    /// 1–3650. Omit for a key that does not expire.
    expires_in_days: Option<i64>,
}

fn key_name(raw: &str) -> Result<String, ApiError> {
    let name = raw.trim();
    if name.is_empty() || name.len() > 100 {
        return Err(ApiError::bad_request("name must be 1–100 characters"));
    }
    Ok(name.to_string())
}

fn check_scopes(scopes: &[String]) -> Result<(), ApiError> {
    if scopes.is_empty() {
        return Err(ApiError::bad_request("a key needs at least one scope"));
    }
    Ok(())
}

async fn create(ctx: Ctx, input: CreateKey) -> Result<Reply, ApiError> {
    ctx.org(&input.org, scopes::ORG_ADMIN).await?;
    let name = key_name(&input.name)?;
    if let Some(app) = &input.app {
        let found = ctx.app(app, scopes::APPS_READ).await?;
        if found.org_id != input.org {
            return Err(ApiError::not_found("app"));
        }
    }
    let scopes = input.scopes.unwrap_or_else(|| match input.app {
        Some(_) => vec![
            scopes::APPS_READ.into(),
            scopes::DEPLOY.into(),
            scopes::LOGS.into(),
        ],
        None => vec![scopes::ALL.into()],
    });
    check_scopes(&scopes)?;
    ctx.grantable(&input.org, &scopes).await?;
    if input
        .expires_in_days
        .is_some_and(|d| !(1..=3650).contains(&d))
    {
        return Err(ApiError::bad_request("expires_in_days must be 1–3650"));
    }
    let created_by = match &ctx.caller {
        Caller::User { user, .. } => Some(user.id.as_str()),
        _ => None,
    };
    let (token, key) = accounts::create_key(
        &ctx.core.db,
        NewKey {
            org_id: &input.org,
            app_id: input.app.as_deref(),
            name: &name,
            scopes: &scopes,
            created_by,
            expires_in_days: input.expires_in_days,
        },
    )
    .await?;
    Reply::created(json!({ "key": key, "token": token }))
}

#[derive(Deserialize, JsonSchema)]
struct UpdateKey {
    key: String,
    name: Option<String>,
    scopes: Option<Vec<String>>,
}

async fn update(ctx: Ctx, input: UpdateKey) -> Result<Reply, ApiError> {
    let key = accounts::get_key(&ctx.core.db, &input.key)
        .await?
        .ok_or_else(|| ApiError::not_found("key"))?;
    ctx.org(&key.org_id, scopes::ORG_ADMIN).await?;
    let name = input.name.as_deref().map(key_name).transpose()?;
    if let Some(s) = &input.scopes {
        check_scopes(s)?;
        ctx.grantable(&key.org_id, s).await?;
    }
    let key = accounts::update_key(
        &ctx.core.db,
        &key.id,
        name.as_deref(),
        input.scopes.as_deref(),
    )
    .await?
    .ok_or_else(|| ApiError::not_found("key"))?;
    Reply::ok(key)
}

#[derive(Deserialize, JsonSchema)]
struct KeyRef {
    key: String,
}

async fn revoke(ctx: Ctx, input: KeyRef) -> Result<Reply, ApiError> {
    let key = accounts::get_key(&ctx.core.db, &input.key)
        .await?
        .ok_or_else(|| ApiError::not_found("key"))?;
    let own = matches!(&ctx.caller, Caller::Key(k) if k.id == key.id);
    if !own {
        ctx.org(&key.org_id, scopes::ORG_ADMIN).await?;
    }
    accounts::revoke_key(&ctx.core.db, &key.id).await?;
    Reply::done()
}
