use axum::http::Method;
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::json;

use crate::accounts::scopes;
use crate::api::op::{op, ApiError, Ctx, Op, Reply};
use crate::{db, github_app};

pub fn ops() -> Vec<Op> {
    vec![
        op(
            "github.get",
            Method::GET,
            "/v1/orgs/{org}/github",
            "Whether the org has the GitHub App installed, and where to install it.",
            get,
        ),
        op(
            "github.connect",
            Method::PUT,
            "/v1/orgs/{org}/github",
            "Bind a GitHub App installation to the org (after the install redirect).",
            connect,
        ),
        op(
            "github.disconnect",
            Method::DELETE,
            "/v1/orgs/{org}/github",
            "Unbind the org's GitHub App installation.",
            disconnect,
        ),
        op(
            "github.repos",
            Method::GET,
            "/v1/orgs/{org}/github/repos",
            "Repos the org's installation can deploy.",
            repos,
        ),
        op(
            "github.branches",
            Method::GET,
            "/v1/orgs/{org}/github/branches",
            "Branches of one repo.",
            branches,
        ),
    ]
}

async fn installation(ctx: &Ctx, org: &str) -> Result<i64, ApiError> {
    if !ctx.core.config.github_app.is_configured() {
        return Err(ApiError::unavailable(
            "the GitHub App is not configured on this server",
        ));
    }
    db::get_org_github_installation(&ctx.core.db, org)
        .await?
        .ok_or_else(|| ApiError::conflict("install the GitHub App for this organization first"))
}

async fn get(ctx: Ctx, input: super::orgs::OrgRef) -> Result<Reply, ApiError> {
    ctx.org(&input.org, scopes::ORG_READ).await?;
    let app = &ctx.core.config.github_app;
    let installation_id = db::get_org_github_installation(&ctx.core.db, &input.org).await?;
    Reply::ok(json!({
        "configured": app.is_configured(),
        "connected": installation_id.is_some() && app.is_configured(),
        "installation_id": installation_id,
        "app_slug": (!app.slug.is_empty()).then_some(&app.slug),
        "install_url": app.install_url(Some(&input.org)),
    }))
}

#[derive(Deserialize, JsonSchema)]
struct Connect {
    org: String,
    installation_id: i64,
}

async fn connect(ctx: Ctx, input: Connect) -> Result<Reply, ApiError> {
    ctx.org(&input.org, scopes::ORG_ADMIN).await?;
    if input.installation_id <= 0 {
        return Err(ApiError::bad_request("installation_id must be positive"));
    }
    db::set_org_github_installation(&ctx.core.db, &input.org, Some(input.installation_id)).await?;
    get(ctx, super::orgs::OrgRef { org: input.org }).await
}

async fn disconnect(ctx: Ctx, input: super::orgs::OrgRef) -> Result<Reply, ApiError> {
    ctx.org(&input.org, scopes::ORG_ADMIN).await?;
    db::set_org_github_installation(&ctx.core.db, &input.org, None).await?;
    Reply::done()
}

async fn repos(ctx: Ctx, input: super::orgs::OrgRef) -> Result<Reply, ApiError> {
    ctx.org(&input.org, scopes::ORG_READ).await?;
    let id = installation(&ctx, &input.org).await?;
    let repos = github_app::list_installation_repos(&ctx.core.config.github_app, id)
        .await
        .map_err(|e| ApiError::upstream(e.to_string()))?;
    Reply::list(repos)
}

#[derive(Deserialize, JsonSchema)]
struct Branches {
    org: String,
    /// `owner/name`.
    repo: String,
}

async fn branches(ctx: Ctx, input: Branches) -> Result<Reply, ApiError> {
    ctx.org(&input.org, scopes::ORG_READ).await?;
    let Some((owner, name)) = input.repo.trim().split_once('/') else {
        return Err(ApiError::bad_request("repo must be owner/name"));
    };
    let id = installation(&ctx, &input.org).await?;
    let branches = github_app::list_repo_branches(&ctx.core.config.github_app, id, owner, name)
        .await
        .map_err(|e| ApiError::upstream(e.to_string()))?;
    Reply::list(branches)
}
