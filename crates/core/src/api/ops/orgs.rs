use axum::http::Method;
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::json;

use crate::accounts::{self, scopes, Role};
use crate::api::op::{invalid, op, ApiError, Caller, Ctx, NoInput, Op, Reply};
use crate::db::{self, AppKind};
use crate::limits::{self, Scope};
use crate::SYSTEM_ORG_ID;

pub fn ops() -> Vec<Op> {
    vec![
        op(
            "orgs.list",
            Method::GET,
            "/v1/orgs",
            "Organizations the caller belongs to (all of them for the platform key).",
            list,
        ),
        op(
            "orgs.create",
            Method::POST,
            "/v1/orgs",
            "Create an organization. A signed-in user becomes its owner.",
            create,
        ),
        op(
            "orgs.get",
            Method::GET,
            "/v1/orgs/{org}",
            "One organization with the caller's role and counts.",
            get,
        ),
        op(
            "orgs.update",
            Method::PATCH,
            "/v1/orgs/{org}",
            "Rename an organization.",
            update,
        ),
        op(
            "orgs.delete",
            Method::DELETE,
            "/v1/orgs/{org}",
            "Delete an organization and every app in it.",
            delete,
        ),
        op(
            "members.list",
            Method::GET,
            "/v1/orgs/{org}/members",
            "People in an organization and their roles.",
            list_members,
        ),
        op(
            "members.update",
            Method::PATCH,
            "/v1/orgs/{org}/members/{user}",
            "Change a member's role.",
            update_member,
        ),
        op(
            "members.remove",
            Method::DELETE,
            "/v1/orgs/{org}/members/{user}",
            "Remove a member, or leave the org when it is you.",
            remove_member,
        ),
        op(
            "invites.list",
            Method::GET,
            "/v1/orgs/{org}/invites",
            "Pending invitations.",
            list_invites,
        ),
        op(
            "invites.create",
            Method::POST,
            "/v1/orgs/{org}/invites",
            "Invite someone by email. Returns the accept link once.",
            create_invite,
        ),
        op(
            "invites.revoke",
            Method::DELETE,
            "/v1/orgs/{org}/invites/{invite}",
            "Cancel a pending invitation.",
            revoke_invite,
        ),
        op(
            "invites.get",
            Method::GET,
            "/v1/invites/{token}",
            "What an invitation is for, before accepting it.",
            get_invite,
        )
        .public(),
        op(
            "invites.accept",
            Method::POST,
            "/v1/invites/{token}/accept",
            "Join the organization an invitation is for.",
            accept_invite,
        ),
    ]
}

#[derive(Deserialize, JsonSchema)]
pub(crate) struct OrgRef {
    pub org: String,
}

fn org_name(raw: &str) -> Result<String, ApiError> {
    let name = raw.trim();
    if name.is_empty() || name.len() > 100 {
        return Err(ApiError::bad_request("name must be 1–100 characters"));
    }
    Ok(name.to_string())
}

async fn org_json(
    ctx: &Ctx,
    org: &db::OrgResponse,
    role: Option<Role>,
) -> Result<serde_json::Value, ApiError> {
    let apps = db::count_org_apps(&ctx.core.db, &org.id).await?;
    let members: (i64,) = sqlx::query_as("SELECT COUNT(*) FROM members WHERE org_id = ?")
        .bind(&org.id)
        .fetch_one(&ctx.core.db)
        .await?;
    Ok(json!({
        "id": org.id,
        "name": org.name,
        "created_at": org.created_at,
        "role": role,
        "system": org.id == SYSTEM_ORG_ID,
        "apps": apps,
        "members": members.0,
    }))
}

async fn list(ctx: Ctx, _: NoInput) -> Result<Reply, ApiError> {
    ctx.authenticated()?;
    let db = &ctx.core.db;
    let mut items = Vec::new();
    match &ctx.caller {
        Caller::Platform => {
            for org in db::list_orgs(db).await? {
                items.push(org_json(&ctx, &org, None).await?);
            }
        }
        Caller::User { user, .. } => {
            for m in accounts::memberships(db, &user.id).await? {
                let org = db::get_org(db, &m.org_id).await?;
                items.push(org_json(&ctx, &org, Some(m.role)).await?);
            }
        }
        Caller::Key(key) => {
            let org = db::get_org(db, &key.org_id).await?;
            items.push(org_json(&ctx, &org, None).await?);
        }
        Caller::Anonymous => unreachable!(),
    }
    Reply::list(items)
}

#[derive(Deserialize, JsonSchema)]
struct CreateOrg {
    name: String,
    /// Platform key only: make this person the owner (created if new).
    owner_email: Option<String>,
}

async fn create(ctx: Ctx, input: CreateOrg) -> Result<Reply, ApiError> {
    let name = org_name(&input.name)?;
    let db = &ctx.core.db;
    let owner = match (&ctx.caller, input.owner_email.as_deref()) {
        (Caller::User { user, .. }, None) => {
            if !ctx.core.config.users_may_create_orgs() {
                return Err(ApiError::forbidden("organization creation is closed"));
            }
            Some(user.id.clone())
        }
        (Caller::User { .. }, Some(_)) => {
            return Err(ApiError::forbidden("owner_email needs the platform key"))
        }
        (Caller::Platform, Some(email)) => Some(
            accounts::upsert_user(db, email, None, None, false)
                .await
                .map_err(invalid)?
                .id,
        ),
        (Caller::Platform, None) => None,
        (Caller::Key(_), _) => {
            return Err(ApiError::forbidden("API keys cannot create organizations"))
        }
        (Caller::Anonymous, _) => return Err(ApiError::unauthorized("sign in first")),
    };
    if let Err(message) =
        ctx.core
            .intercept("before_create_org", &name, owner.as_deref().unwrap_or(""))
    {
        return Err(ApiError::forbidden(message));
    }
    let org = db::create_org(db, &name).await?;
    if let Some(user_id) = &owner {
        accounts::add_member(db, &org.id, user_id, Role::Owner).await?;
    }
    let role = owner.is_some().then_some(Role::Owner);
    Reply::created(org_json(&ctx, &org, role).await?)
}

async fn get(ctx: Ctx, input: OrgRef) -> Result<Reply, ApiError> {
    let access = ctx.org(&input.org, scopes::ORG_READ).await?;
    Reply::ok(org_json(&ctx, &access.org, access.role).await?)
}

#[derive(Deserialize, JsonSchema)]
struct UpdateOrg {
    org: String,
    name: String,
}

async fn update(ctx: Ctx, input: UpdateOrg) -> Result<Reply, ApiError> {
    let access = ctx.org(&input.org, scopes::ORG_ADMIN).await?;
    if access.org.id == SYSTEM_ORG_ID {
        return Err(ApiError::forbidden(
            "the system organization cannot be renamed",
        ));
    }
    let org = db::rename_org(&ctx.core.db, &input.org, &org_name(&input.name)?).await?;
    Reply::ok(org_json(&ctx, &org, access.role).await?)
}

async fn delete(ctx: Ctx, input: OrgRef) -> Result<Reply, ApiError> {
    ctx.org(&input.org, scopes::ORG_OWNER).await?;
    let apps = db::list_apps(&ctx.core.db, &input.org, &ctx.core.config).await?;
    if input.org == SYSTEM_ORG_ID || apps.iter().any(|a| a.kind == AppKind::System) {
        return Err(ApiError::forbidden(
            "this organization owns a system app and cannot be deleted",
        ));
    }
    for app in &apps {
        super::apps::remove_runtime(&ctx, app).await?;
    }
    db::delete_org(&ctx.core.db, &input.org).await?;
    for app in &apps {
        if let Err(e) = ctx.core.analytics.forget_app(&app.app_id).await {
            tracing::warn!(app = %app.app_id, "analytics: could not delete data: {e}");
        }
    }
    let _ = limits::delete(&ctx.core.db, Scope::Org, &input.org).await;
    ctx.core.reconcile_routes().await?;
    Reply::done()
}

// ----------------------------------------------------------------------
// Members
// ----------------------------------------------------------------------

async fn list_members(ctx: Ctx, input: OrgRef) -> Result<Reply, ApiError> {
    ctx.org(&input.org, scopes::ORG_READ).await?;
    Reply::list(accounts::list_members(&ctx.core.db, &input.org).await?)
}

#[derive(Deserialize, JsonSchema)]
struct UpdateMember {
    org: String,
    user: String,
    role: Role,
}

/// Owners are protected: only owners touch them, and an org keeps at least one.
async fn guard_owner_change(
    ctx: &Ctx,
    org: &str,
    user: &str,
    current: Role,
    next: Option<Role>,
) -> Result<(), ApiError> {
    let touches_owner = current == Role::Owner || next == Some(Role::Owner);
    if touches_owner {
        ctx.org(org, scopes::ORG_OWNER).await?;
    }
    if current == Role::Owner
        && next != Some(Role::Owner)
        && accounts::count_owners(&ctx.core.db, org).await? <= 1
    {
        return Err(ApiError::conflict(format!(
            "{user} is the last owner; make someone else owner first"
        )));
    }
    Ok(())
}

async fn update_member(ctx: Ctx, input: UpdateMember) -> Result<Reply, ApiError> {
    ctx.org(&input.org, scopes::ORG_ADMIN).await?;
    let db = &ctx.core.db;
    let current = accounts::role_in(db, &input.org, &input.user)
        .await?
        .ok_or_else(|| ApiError::not_found("member"))?;
    guard_owner_change(&ctx, &input.org, &input.user, current, Some(input.role)).await?;
    accounts::set_role(db, &input.org, &input.user, input.role).await?;
    let member = accounts::list_members(db, &input.org)
        .await?
        .into_iter()
        .find(|m| m.user.id == input.user)
        .ok_or_else(|| ApiError::not_found("member"))?;
    Reply::ok(member)
}

#[derive(Deserialize, JsonSchema)]
struct MemberRef {
    org: String,
    user: String,
}

async fn remove_member(ctx: Ctx, input: MemberRef) -> Result<Reply, ApiError> {
    let leaving = matches!(&ctx.caller, Caller::User { user, .. } if user.id == input.user);
    if leaving {
        ctx.org(&input.org, scopes::ORG_READ).await?;
    } else {
        ctx.org(&input.org, scopes::ORG_ADMIN).await?;
    }
    let db = &ctx.core.db;
    let current = accounts::role_in(db, &input.org, &input.user)
        .await?
        .ok_or_else(|| ApiError::not_found("member"))?;
    if current == Role::Owner && accounts::count_owners(db, &input.org).await? <= 1 {
        return Err(ApiError::conflict(
            "the last owner cannot leave; delete the org or make someone else owner",
        ));
    }
    if !leaving {
        guard_owner_change(&ctx, &input.org, &input.user, current, None).await?;
    }
    accounts::remove_member(db, &input.org, &input.user).await?;
    Reply::done()
}

// ----------------------------------------------------------------------
// Invites
// ----------------------------------------------------------------------

async fn list_invites(ctx: Ctx, input: OrgRef) -> Result<Reply, ApiError> {
    ctx.org(&input.org, scopes::ORG_ADMIN).await?;
    Reply::list(accounts::list_invites(&ctx.core.db, &input.org).await?)
}

#[derive(Deserialize, JsonSchema)]
struct CreateInvite {
    org: String,
    email: String,
    #[serde(default = "default_role")]
    role: Role,
}

fn default_role() -> Role {
    Role::Member
}

async fn create_invite(ctx: Ctx, input: CreateInvite) -> Result<Reply, ApiError> {
    ctx.org(&input.org, scopes::ORG_ADMIN).await?;
    if input.role == Role::Owner {
        ctx.org(&input.org, scopes::ORG_OWNER).await?;
    }
    let invited_by = match &ctx.caller {
        Caller::User { user, .. } => Some(user.id.as_str()),
        _ => None,
    };
    let (token, invite) = accounts::create_invite(
        &ctx.core.db,
        &input.org,
        &input.email,
        input.role,
        invited_by,
    )
    .await
    .map_err(invalid)?;
    let url = ctx
        .core
        .config
        .dashboard_url()
        .map(|base| format!("{}invite/{token}", base));
    Reply::created(json!({ "invite": invite, "token": token, "url": url }))
}

#[derive(Deserialize, JsonSchema)]
struct InviteRef {
    org: String,
    invite: String,
}

async fn revoke_invite(ctx: Ctx, input: InviteRef) -> Result<Reply, ApiError> {
    ctx.org(&input.org, scopes::ORG_ADMIN).await?;
    if !accounts::revoke_invite(&ctx.core.db, &input.org, &input.invite).await? {
        return Err(ApiError::not_found("invite"));
    }
    Reply::done()
}

#[derive(Deserialize, JsonSchema)]
struct InviteToken {
    token: String,
}

async fn get_invite(ctx: Ctx, input: InviteToken) -> Result<Reply, ApiError> {
    let invite = accounts::invite_for_token(&ctx.core.db, &input.token)
        .await?
        .ok_or_else(|| ApiError::not_found("invite"))?;
    let org = db::get_org(&ctx.core.db, &invite.org_id).await?;
    Reply::ok(json!({
        "org": { "id": org.id, "name": org.name },
        "email": invite.email,
        "role": invite.role,
        "expires_at": invite.expires_at,
    }))
}

async fn accept_invite(ctx: Ctx, input: InviteToken) -> Result<Reply, ApiError> {
    let user = ctx.user()?;
    let db = &ctx.core.db;
    let invite = accounts::invite_for_token(db, &input.token)
        .await?
        .ok_or_else(|| ApiError::not_found("invite"))?;
    if !invite.email.eq_ignore_ascii_case(&user.email) {
        return Err(ApiError::forbidden(format!(
            "this invitation is for {}",
            invite.email
        )));
    }
    accounts::accept_invite(db, &invite, &user.id)
        .await
        .map_err(|e| ApiError::conflict(format!("{e:#}")))?;
    let org = db::get_org(db, &invite.org_id).await?;
    let role = accounts::role_in(db, &org.id, &user.id).await?;
    Reply::ok(org_json(&ctx, &org, role).await?)
}
