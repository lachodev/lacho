use axum::http::{Method, StatusCode};
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::json;

use crate::accounts;
use crate::api::op::{op, ApiError, Caller, Ctx, NoInput, Op, Reply};
use crate::db;

pub fn ops() -> Vec<Op> {
    vec![
        op("me.get", Method::GET, "/v1/me", "Who is calling: the user or key, and the orgs it can reach.", me),
        op("me.update", Method::PATCH, "/v1/me", "Change the signed-in user's name or avatar.", update_me),
        op("sessions.list", Method::GET, "/v1/me/sessions", "The signed-in user's active sessions.", list_sessions),
        op("sessions.revoke", Method::DELETE, "/v1/me/sessions/{session}", "Sign out one session.", revoke_session),
        op("auth.logout", Method::POST, "/v1/auth/logout", "Sign out the current session.", logout),
        op(
            "auth.magic_link",
            Method::POST,
            "/v1/auth/magic-link",
            "Email a one-time sign-in link for a dashboard user. Without `[mail]` the link is in the server log, and in the answer only on a local server (localhost, *.test).",
            magic_link,
        )
        .public(),
        op(
            "auth.magic_link_verify",
            Method::POST,
            "/v1/auth/magic-link/verify",
            "Exchange a sign-in link for a session token.",
            verify_magic_link,
        )
        .public(),
    ]
}

async fn me(ctx: Ctx, _: NoInput) -> Result<Reply, ApiError> {
    ctx.authenticated()?;
    let db = &ctx.core.db;
    match &ctx.caller {
        Caller::User { user, session_id } => {
            let orgs: Vec<_> = accounts::memberships(db, &user.id)
                .await?
                .into_iter()
                .map(|m| json!({ "id": m.org_id, "name": m.org_name, "role": m.role }))
                .collect();
            Reply::ok(
                json!({ "caller": "user", "user": user, "session_id": session_id, "orgs": orgs }),
            )
        }
        Caller::Key(key) => {
            let org = db::get_org(db, &key.org_id).await?;
            Reply::ok(json!({
                "caller": "key",
                "key": key,
                "orgs": [{ "id": org.id, "name": org.name, "role": null }],
            }))
        }
        Caller::Platform => Reply::ok(json!({ "caller": "platform", "orgs": [] })),
        Caller::Anonymous => unreachable!(),
    }
}

#[derive(Deserialize, JsonSchema)]
struct UpdateMe {
    name: Option<String>,
    /// Avatar URL; empty string clears it.
    image: Option<String>,
}

async fn update_me(ctx: Ctx, input: UpdateMe) -> Result<Reply, ApiError> {
    let user = ctx.user()?;
    let name = input.name.as_deref().map(str::trim);
    if name.is_some_and(|n| n.is_empty() || n.len() > 200) {
        return Err(ApiError::bad_request("name must be 1–200 characters"));
    }
    let image = input
        .image
        .as_deref()
        .map(|i| Some(i.trim()).filter(|i| !i.is_empty()));
    if let Some(Some(url)) = image {
        if !url.starts_with("https://") {
            return Err(ApiError::bad_request("image must be an https URL"));
        }
    }
    Reply::ok(accounts::update_user(&ctx.core.db, &user.id, name, image).await?)
}

async fn list_sessions(ctx: Ctx, _: NoInput) -> Result<Reply, ApiError> {
    let user = ctx.user()?;
    let current = match &ctx.caller {
        Caller::User { session_id, .. } => session_id.clone(),
        _ => String::new(),
    };
    let items: Vec<_> = accounts::list_sessions(&ctx.core.db, &user.id)
        .await?
        .into_iter()
        .map(|s| {
            let mut v = serde_json::to_value(&s).unwrap_or_default();
            v["current"] = json!(s.id == current);
            v
        })
        .collect();
    Reply::list(items)
}

#[derive(Deserialize, JsonSchema)]
struct SessionRef {
    session: String,
}

async fn revoke_session(ctx: Ctx, input: SessionRef) -> Result<Reply, ApiError> {
    let user = ctx.user()?;
    if !accounts::revoke_session(&ctx.core.db, &user.id, &input.session).await? {
        return Err(ApiError::not_found("session"));
    }
    Reply::done()
}

#[derive(Deserialize, JsonSchema)]
struct MagicLink {
    email: String,
    /// Create the account when the link is opened. Sign-in requires an existing account.
    #[serde(default, deserialize_with = "crate::api::op::lenient::bool")]
    signup: bool,
    name: Option<String>,
    /// Org invitation token. Signup joins that org instead of creating a new one.
    invite: Option<String>,
    /// Dashboard origin the link should open, such as `http://localhost:5173`.
    origin: Option<String>,
}

fn link_base(config: &crate::config::Config, requested: Option<&str>) -> Result<String, ApiError> {
    let dashboard = config
        .dashboard_url()
        .map(|u| u.trim_end_matches('/').to_string());
    let Some(raw) = requested.map(str::trim).filter(|s| !s.is_empty()) else {
        return dashboard.ok_or_else(|| ApiError::bad_request("no dashboard URL is configured"));
    };
    let Some((scheme, rest)) = raw.split_once("://") else {
        return Err(ApiError::bad_request("origin must be an http(s) URL"));
    };
    if scheme != "http" && scheme != "https" {
        return Err(ApiError::bad_request("origin must be an http(s) URL"));
    }
    let hostport = rest.split(['/', '?', '#']).next().unwrap_or("");
    if hostport.is_empty() || hostport.contains('@') {
        return Err(ApiError::bad_request("origin must be an http(s) URL"));
    }
    let host = hostport.split(':').next().unwrap_or("");
    let local = host == "localhost" || host == "127.0.0.1";
    let configured = dashboard.as_deref().is_some_and(|base| {
        base.contains(&format!("://{hostport}"))
            || base.contains(&format!("://{host}/"))
            || base.contains(&format!("://{host}:"))
    });
    if !local && !configured {
        return Err(ApiError::bad_request(
            "origin is not this server's dashboard",
        ));
    }
    // The edge hands the guest a Host without a port. An origin that names
    // the dashboard and omits the port uses the configured public URL.
    let explicit_port = if let Some(rest) = hostport.strip_prefix('[') {
        rest.contains("]:")
    } else {
        hostport.contains(':')
    };
    if !explicit_port {
        if let Some(base) = dashboard.as_deref() {
            let base = base.trim_end_matches('/');
            if base.contains(&format!("://{host}:")) || base.ends_with(&format!("://{host}")) {
                return Ok(base.to_string());
            }
        }
    }
    Ok(format!("{scheme}://{hostport}"))
}

async fn magic_link(ctx: Ctx, input: MagicLink) -> Result<Reply, ApiError> {
    let email = accounts::normalize_email(&input.email).map_err(crate::api::op::invalid)?;
    let db = &ctx.core.db;
    let existing = accounts::user_by_email(db, &email).await?;
    if input.signup && accounts::has_user(db).await? {
        return Err(ApiError::forbidden("signup is closed"));
    }
    if input.signup && existing.is_some() {
        return Err(ApiError::conflict(
            "an account with this email already exists",
        ));
    }
    if !input.signup && existing.is_none() {
        return Err(ApiError::new(
            StatusCode::NOT_FOUND,
            "not_found",
            "no account for this email",
        ));
    }
    let invite_hash = match input
        .invite
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(token) if input.signup => {
            let invite = accounts::invite_for_token(db, token).await?;
            let Some(invite) = invite else {
                return Err(ApiError::not_found("invite"));
            };
            if !invite.email.eq_ignore_ascii_case(&email) {
                return Err(ApiError::bad_request(
                    "this invitation is for a different email",
                ));
            }
            Some(crate::auth::hash_token(token))
        }
        Some(_) => {
            return Err(ApiError::bad_request(
                "an invitation is only used when creating an account",
            ))
        }
        None => None,
    };
    let name = input.name.as_deref().unwrap_or("").trim();
    if name.len() > 200 {
        return Err(ApiError::bad_request("name must be at most 200 characters"));
    }
    let token =
        accounts::create_login_link(db, &email, name, input.signup, invite_hash.as_deref()).await?;
    let base = link_base(&ctx.core.config, input.origin.as_deref())?;
    let url = format!("{base}/login/verify?token={token}");
    let minutes = accounts::LOGIN_TTL_MINUTES;
    // The link signs in whoever holds it: it goes to the mailbox, and it is
    // handed back to the caller only on a server no one else can reach.
    if let Some(mailer) = &ctx.core.config.mail {
        let (subject, text, html) = crate::mail::sign_in_message(&url, minutes);
        if let Err(e) = mailer.send(&email, &subject, text, html).await {
            tracing::warn!(email = %email, "sign-in mail not sent: {e:#}");
            return Err(ApiError::new(
                StatusCode::BAD_GATEWAY,
                "mail_failed",
                "the sign-in mail could not be sent; the server log says why",
            ));
        }
        tracing::info!(email = %email, "sign-in link mailed");
        return Reply::ok(json!({ "email": email, "sent": true, "expires_in_minutes": minutes }));
    }
    tracing::info!(email = %email, url = %url, "dashboard sign-in link (mail is not configured)");
    if ctx.core.config.is_local() {
        return Reply::ok(json!({ "email": email, "sent": false, "url": url, "expires_in_minutes": minutes }));
    }
    Reply::ok(json!({ "email": email, "sent": false, "expires_in_minutes": minutes }))
}

#[derive(Deserialize, JsonSchema)]
struct VerifyLink {
    token: String,
}

async fn verify_magic_link(ctx: Ctx, input: VerifyLink) -> Result<Reply, ApiError> {
    let token = input.token.trim();
    if token.is_empty() {
        return Err(ApiError::bad_request("token required"));
    }
    let Some(link) = accounts::take_login_link(&ctx.core.db, token).await? else {
        return Err(ApiError::bad_request(
            "this sign-in link is invalid or expired",
        ));
    };
    let db = &ctx.core.db;
    let user = if link.signup {
        if accounts::user_by_email(db, &link.email).await?.is_some() {
            return Err(ApiError::conflict(
                "an account with this email already exists",
            ));
        }
        let Some(user) = accounts::insert_first_user(
            db,
            &link.email,
            Some(link.name.as_str()).filter(|n| !n.is_empty()),
            None,
        )
        .await?
        else {
            return Err(ApiError::forbidden("signup is closed"));
        };
        if let Some(hash) = &link.invite_token_hash {
            let invite = accounts::invite_by_hash(db, hash).await?;
            let Some(invite) = invite else {
                return Err(ApiError::not_found("invite"));
            };
            accounts::accept_invite(db, &invite, &user.id)
                .await
                .map_err(crate::api::op::invalid)?;
        } else if accounts::memberships(db, &user.id).await?.is_empty() {
            let local = link.email.split('@').next().unwrap_or("personal");
            let org = db::create_org(db, local)
                .await
                .map_err(crate::api::op::invalid)?;
            accounts::add_member(db, &org.id, &user.id, accounts::Role::Owner).await?;
        }
        user
    } else {
        accounts::user_by_email(db, &link.email)
            .await?
            .ok_or_else(|| ApiError::not_found("account"))?
    };
    let (session, _) = accounts::create_session(
        db,
        &user.id,
        ctx.client.user_agent.as_deref(),
        ctx.client.ip.as_deref(),
    )
    .await?;
    Reply::ok(json!({ "token": session, "user": user }))
}

async fn logout(ctx: Ctx, _: NoInput) -> Result<Reply, ApiError> {
    let Caller::User { user, session_id } = &ctx.caller else {
        return Err(ApiError::forbidden("only a signed-in user has a session"));
    };
    accounts::revoke_session(&ctx.core.db, &user.id, session_id).await?;
    Reply::done()
}
