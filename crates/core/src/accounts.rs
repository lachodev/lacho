//! Users, sessions, org membership, invites and API keys.

use std::fmt;

use anyhow::Context;
use chrono::{Duration, Utc};
use serde::{Deserialize, Serialize};
use sqlx::SqlitePool;
use uuid::Uuid;

use crate::auth::{hash_token, mint, INVITE_PREFIX, KEY_PREFIX, LOGIN_PREFIX, SESSION_PREFIX};
use crate::db::{is_unique_violation, sqlite_utc_to_rfc3339 as ts};

pub const SESSION_TTL_DAYS: i64 = 30;
pub const INVITE_TTL_DAYS: i64 = 7;
pub const LOGIN_TTL_MINUTES: i64 = 10;

// ----------------------------------------------------------------------
// Roles and scopes
// ----------------------------------------------------------------------

#[derive(
    Serialize, Deserialize, schemars::JsonSchema, Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord,
)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    Viewer,
    Member,
    Admin,
    Owner,
}

impl Role {
    pub fn as_str(self) -> &'static str {
        match self {
            Role::Owner => "owner",
            Role::Admin => "admin",
            Role::Member => "member",
            Role::Viewer => "viewer",
        }
    }

    pub fn parse(raw: &str) -> anyhow::Result<Self> {
        Ok(match raw {
            "owner" => Role::Owner,
            "admin" => Role::Admin,
            "member" => Role::Member,
            "viewer" => Role::Viewer,
            other => anyhow::bail!("unknown role {other:?}"),
        })
    }

    pub fn grants(self, scope: &str) -> bool {
        match self {
            Role::Owner => true,
            Role::Admin => scope != scopes::ORG_OWNER,
            Role::Member => scopes::MEMBER.contains(&scope),
            Role::Viewer => scopes::VIEWER.contains(&scope),
        }
    }
}

impl fmt::Display for Role {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

pub mod scopes {
    pub const ALL: &str = "*";
    pub const ORG_READ: &str = "org:read";
    pub const ORG_ADMIN: &str = "org:admin";
    pub const ORG_OWNER: &str = "org:owner";
    pub const APPS_READ: &str = "apps:read";
    pub const APPS_WRITE: &str = "apps:write";
    pub const DEPLOY: &str = "deploy";
    pub const ENV_READ: &str = "env:read";
    pub const ENV_WRITE: &str = "env:write";
    pub const RUN: &str = "run";
    pub const DATA: &str = "data";
    pub const LOGS: &str = "logs:read";

    /// `(scope, what it allows)`. `*` is also accepted on keys.
    pub const CATALOG: &[(&str, &str)] = &[
        (ORG_READ, "Read the organization, members, usage and limits"),
        (
            ORG_ADMIN,
            "Rename the org, manage members, invites, keys, GitHub and limits",
        ),
        (ORG_OWNER, "Delete the org and grant the owner role"),
        (APPS_READ, "Read apps, deploys, runs, domains and addons"),
        (
            APPS_WRITE,
            "Create, change and delete apps, domains and addons",
        ),
        (DEPLOY, "Start deploys and restart apps"),
        (ENV_READ, "Read environment variable values"),
        (ENV_WRITE, "Set and delete environment variables"),
        (RUN, "Run commands in the app"),
        (DATA, "Query addon databases"),
        (LOGS, "Read app logs"),
    ];

    pub const MEMBER: &[&str] = &[
        ORG_READ, APPS_READ, APPS_WRITE, DEPLOY, ENV_READ, ENV_WRITE, RUN, DATA, LOGS,
    ];
    pub const VIEWER: &[&str] = &[ORG_READ, APPS_READ, LOGS];

    pub fn is_known(scope: &str) -> bool {
        scope == ALL || CATALOG.iter().any(|(s, _)| *s == scope)
    }

    pub fn grants(held: &[String], need: &str) -> bool {
        held.iter().any(|s| s == ALL || s == need)
    }
}

// ----------------------------------------------------------------------
// Users and sessions
// ----------------------------------------------------------------------

#[derive(Serialize, Clone, Debug)]
pub struct User {
    pub id: String,
    pub email: String,
    pub name: String,
    pub image: Option<String>,
    pub email_verified: bool,
    pub created_at: String,
}

type UserRow = (String, String, String, Option<String>, i64, String);

fn user_from_row((id, email, name, image, verified, created_at): UserRow) -> User {
    User {
        id,
        email,
        name,
        image,
        email_verified: verified != 0,
        created_at: ts(&created_at),
    }
}

const USER_COLS: &str = "id, email, name, image, email_verified, created_at";

pub async fn get_user(pool: &SqlitePool, user_id: &str) -> anyhow::Result<Option<User>> {
    let row: Option<UserRow> =
        sqlx::query_as(&format!("SELECT {USER_COLS} FROM users WHERE id = ?"))
            .bind(user_id)
            .fetch_optional(pool)
            .await?;
    Ok(row.map(user_from_row))
}

pub async fn has_user(pool: &SqlitePool) -> anyhow::Result<bool> {
    let n: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM users")
        .fetch_one(pool)
        .await?;
    Ok(n > 0)
}

/// Insert the account only while the table is empty. `None` means signup is closed.
pub async fn insert_first_user(
    pool: &SqlitePool,
    email: &str,
    name: Option<&str>,
    image: Option<&str>,
) -> anyhow::Result<Option<User>> {
    let email = normalize_email(email)?;
    let id = Uuid::new_v4().to_string();
    let inserted = sqlx::query(
        "INSERT INTO users (id, email, name, image, email_verified) \
         SELECT ?, ?, ?, ?, 1 WHERE NOT EXISTS (SELECT 1 FROM users)",
    )
    .bind(&id)
    .bind(&email)
    .bind(name.unwrap_or(""))
    .bind(image)
    .execute(pool)
    .await?
    .rows_affected();
    if inserted == 0 {
        return Ok(None);
    }
    Ok(Some(get_user(pool, &id).await?.context("user vanished")?))
}

pub async fn user_by_email(pool: &SqlitePool, email: &str) -> anyhow::Result<Option<User>> {
    let row: Option<UserRow> =
        sqlx::query_as(&format!("SELECT {USER_COLS} FROM users WHERE email = ?"))
            .bind(email.trim())
            .fetch_optional(pool)
            .await?;
    Ok(row.map(user_from_row))
}

pub fn normalize_email(raw: &str) -> anyhow::Result<String> {
    let email = raw.trim().to_ascii_lowercase();
    let valid = email.len() <= 254
        && email.split_once('@').is_some_and(|(local, domain)| {
            !local.is_empty()
                && domain.contains('.')
                && !domain.starts_with('.')
                && !domain.ends_with('.')
        })
        && !email.chars().any(|c| c.is_whitespace());
    if !valid {
        anyhow::bail!("invalid email address");
    }
    Ok(email)
}

/// Existing user for `email`, or a new one. `verified` only ever upgrades.
pub async fn upsert_user(
    pool: &SqlitePool,
    email: &str,
    name: Option<&str>,
    image: Option<&str>,
    verified: bool,
) -> anyhow::Result<User> {
    let email = normalize_email(email)?;
    if let Some(user) = user_by_email(pool, &email).await? {
        sqlx::query(
            "UPDATE users SET email_verified = MAX(email_verified, ?), \
             name = CASE WHEN name = '' THEN COALESCE(?, '') ELSE name END, \
             image = COALESCE(image, ?) WHERE id = ?",
        )
        .bind(verified as i64)
        .bind(name)
        .bind(image)
        .bind(&user.id)
        .execute(pool)
        .await?;
        return get_user(pool, &user.id).await?.context("user vanished");
    }
    let id = Uuid::new_v4().to_string();
    sqlx::query(
        "INSERT INTO users (id, email, name, image, email_verified) VALUES (?, ?, ?, ?, ?)",
    )
    .bind(&id)
    .bind(&email)
    .bind(name.unwrap_or(""))
    .bind(image)
    .bind(verified as i64)
    .execute(pool)
    .await?;
    get_user(pool, &id).await?.context("user vanished")
}

pub async fn update_user(
    pool: &SqlitePool,
    user_id: &str,
    name: Option<&str>,
    image: Option<Option<&str>>,
) -> anyhow::Result<User> {
    if let Some(name) = name {
        sqlx::query("UPDATE users SET name = ? WHERE id = ?")
            .bind(name)
            .bind(user_id)
            .execute(pool)
            .await?;
    }
    if let Some(image) = image {
        sqlx::query("UPDATE users SET image = ? WHERE id = ?")
            .bind(image)
            .bind(user_id)
            .execute(pool)
            .await?;
    }
    get_user(pool, user_id).await?.context("user not found")
}

pub async fn link_identity(
    pool: &SqlitePool,
    provider: &str,
    subject: &str,
    user_id: &str,
) -> anyhow::Result<()> {
    sqlx::query(
        "INSERT INTO identities (provider, subject, user_id) VALUES (?, ?, ?) \
         ON CONFLICT(provider, subject) DO NOTHING",
    )
    .bind(provider)
    .bind(subject)
    .bind(user_id)
    .execute(pool)
    .await?;
    Ok(())
}

pub async fn user_for_identity(
    pool: &SqlitePool,
    provider: &str,
    subject: &str,
) -> anyhow::Result<Option<User>> {
    let id: Option<(String,)> =
        sqlx::query_as("SELECT user_id FROM identities WHERE provider = ? AND subject = ?")
            .bind(provider)
            .bind(subject)
            .fetch_optional(pool)
            .await?;
    match id {
        Some((id,)) => get_user(pool, &id).await,
        None => Ok(None),
    }
}

#[derive(Serialize, Clone, Debug)]
pub struct Session {
    pub id: String,
    pub user_agent: Option<String>,
    pub ip: Option<String>,
    pub created_at: String,
    pub last_seen_at: String,
    pub expires_at: String,
}

/// Returns the bearer token once.
pub async fn create_session(
    pool: &SqlitePool,
    user_id: &str,
    user_agent: Option<&str>,
    ip: Option<&str>,
) -> anyhow::Result<(String, Session)> {
    let id = Uuid::new_v4().to_string();
    let (token, hash, _) = mint(SESSION_PREFIX);
    let expires = (Utc::now() + Duration::days(SESSION_TTL_DAYS)).to_rfc3339();
    sqlx::query(
        "INSERT INTO sessions (id, user_id, token_hash, user_agent, ip, expires_at) VALUES (?, ?, ?, ?, ?, ?)",
    )
    .bind(&id)
    .bind(user_id)
    .bind(&hash)
    .bind(user_agent)
    .bind(ip)
    .bind(&expires)
    .execute(pool)
    .await?;
    let session = list_sessions(pool, user_id)
        .await?
        .into_iter()
        .find(|s| s.id == id)
        .context("session vanished")?;
    Ok((token, session))
}

pub async fn list_sessions(pool: &SqlitePool, user_id: &str) -> anyhow::Result<Vec<Session>> {
    let rows: Vec<(
        String,
        Option<String>,
        Option<String>,
        String,
        String,
        String,
    )> = sqlx::query_as(
        "SELECT id, user_agent, ip, created_at, last_seen_at, expires_at FROM sessions \
         WHERE user_id = ? AND expires_at > ? ORDER BY last_seen_at DESC",
    )
    .bind(user_id)
    .bind(Utc::now().to_rfc3339())
    .fetch_all(pool)
    .await?;
    Ok(rows
        .into_iter()
        .map(
            |(id, user_agent, ip, created_at, last_seen_at, expires_at)| Session {
                id,
                user_agent,
                ip,
                created_at: ts(&created_at),
                last_seen_at: ts(&last_seen_at),
                expires_at,
            },
        )
        .collect())
}

pub async fn revoke_session(
    pool: &SqlitePool,
    user_id: &str,
    session_id: &str,
) -> anyhow::Result<bool> {
    let res = sqlx::query("DELETE FROM sessions WHERE id = ? AND user_id = ?")
        .bind(session_id)
        .bind(user_id)
        .execute(pool)
        .await?;
    Ok(res.rows_affected() > 0)
}

/// `(user, session_id)` for a live session token; touches `last_seen_at`.
pub async fn session_user(
    pool: &SqlitePool,
    token: &str,
) -> anyhow::Result<Option<(User, String)>> {
    let row: Option<(String, String)> =
        sqlx::query_as("SELECT id, user_id FROM sessions WHERE token_hash = ? AND expires_at > ?")
            .bind(hash_token(token))
            .bind(Utc::now().to_rfc3339())
            .fetch_optional(pool)
            .await?;
    let Some((session_id, user_id)) = row else {
        return Ok(None);
    };
    sqlx::query("UPDATE sessions SET last_seen_at = datetime('now') WHERE id = ?")
        .bind(&session_id)
        .execute(pool)
        .await?;
    Ok(get_user(pool, &user_id).await?.map(|u| (u, session_id)))
}

// ----------------------------------------------------------------------
// Dashboard sign-in links
// ----------------------------------------------------------------------

#[derive(Clone, Debug)]
pub struct LoginLink {
    pub email: String,
    pub name: String,
    pub signup: bool,
    pub invite_token_hash: Option<String>,
}

/// Returns the raw token once. It expires in [`LOGIN_TTL_MINUTES`].
pub async fn create_login_link(
    pool: &SqlitePool,
    email: &str,
    name: &str,
    signup: bool,
    invite_token_hash: Option<&str>,
) -> anyhow::Result<String> {
    let email = normalize_email(email)?;
    let (token, hash, _) = mint(LOGIN_PREFIX);
    let expires = (Utc::now() + Duration::minutes(LOGIN_TTL_MINUTES)).to_rfc3339();
    sqlx::query(
        "INSERT INTO login_links (token_hash, email, name, purpose, invite_token_hash, expires_at) \
         VALUES (?, ?, ?, ?, ?, ?)",
    )
    .bind(&hash)
    .bind(&email)
    .bind(name.trim())
    .bind(if signup { "signup" } else { "signin" })
    .bind(invite_token_hash)
    .bind(&expires)
    .execute(pool)
    .await?;
    Ok(token)
}

/// Marks the link used and returns it. A second call returns nothing.
pub async fn take_login_link(pool: &SqlitePool, token: &str) -> anyhow::Result<Option<LoginLink>> {
    let now = Utc::now().to_rfc3339();
    let row: Option<(String, String, String, Option<String>)> = sqlx::query_as(
        "UPDATE login_links SET used_at = ? \
         WHERE token_hash = ? AND used_at IS NULL AND expires_at > ? \
         RETURNING email, name, purpose, invite_token_hash",
    )
    .bind(&now)
    .bind(hash_token(token))
    .bind(&now)
    .fetch_optional(pool)
    .await?;
    Ok(
        row.map(|(email, name, purpose, invite_token_hash)| LoginLink {
            email,
            name,
            signup: purpose == "signup",
            invite_token_hash,
        }),
    )
}

/// A pending invite looked up by the hash already stored on a login link.
pub async fn invite_by_hash(pool: &SqlitePool, token_hash: &str) -> anyhow::Result<Option<Invite>> {
    let row: Option<InviteRow> = sqlx::query_as(&format!(
        "SELECT {INVITE_COLS} FROM invites WHERE token_hash = ? AND accepted_at IS NULL AND expires_at > ?"
    ))
    .bind(token_hash)
    .bind(Utc::now().to_rfc3339())
    .fetch_optional(pool)
    .await?;
    row.map(invite_from_row).transpose()
}

// ----------------------------------------------------------------------
// Members
// ----------------------------------------------------------------------

#[derive(Serialize, Clone, Debug)]
pub struct Member {
    pub user: User,
    pub role: Role,
    pub created_at: String,
}

#[derive(Serialize, Clone, Debug)]
pub struct Membership {
    pub org_id: String,
    pub org_name: String,
    pub role: Role,
}

pub async fn role_in(
    pool: &SqlitePool,
    org_id: &str,
    user_id: &str,
) -> anyhow::Result<Option<Role>> {
    let row: Option<(String,)> =
        sqlx::query_as("SELECT role FROM members WHERE org_id = ? AND user_id = ?")
            .bind(org_id)
            .bind(user_id)
            .fetch_optional(pool)
            .await?;
    row.map(|(r,)| Role::parse(&r)).transpose()
}

pub async fn memberships(pool: &SqlitePool, user_id: &str) -> anyhow::Result<Vec<Membership>> {
    let rows: Vec<(String, String, String)> = sqlx::query_as(
        "SELECT o.id, o.name, m.role FROM members m JOIN orgs o ON o.id = m.org_id \
         WHERE m.user_id = ? ORDER BY m.created_at",
    )
    .bind(user_id)
    .fetch_all(pool)
    .await?;
    rows.into_iter()
        .map(|(org_id, org_name, role)| {
            Ok(Membership {
                org_id,
                org_name,
                role: Role::parse(&role)?,
            })
        })
        .collect()
}

pub async fn list_members(pool: &SqlitePool, org_id: &str) -> anyhow::Result<Vec<Member>> {
    let rows: Vec<(String, String, String, Option<String>, i64, String, String, String)> = sqlx::query_as(
        "SELECT u.id, u.email, u.name, u.image, u.email_verified, u.created_at, m.role, m.created_at \
         FROM members m JOIN users u ON u.id = m.user_id WHERE m.org_id = ? ORDER BY m.created_at",
    )
    .bind(org_id)
    .fetch_all(pool)
    .await?;
    rows.into_iter()
        .map(
            |(id, email, name, image, verified, user_created, role, created_at)| {
                Ok(Member {
                    user: user_from_row((id, email, name, image, verified, user_created)),
                    role: Role::parse(&role)?,
                    created_at: ts(&created_at),
                })
            },
        )
        .collect()
}

pub async fn add_member(
    pool: &SqlitePool,
    org_id: &str,
    user_id: &str,
    role: Role,
) -> anyhow::Result<()> {
    sqlx::query(
        "INSERT INTO members (org_id, user_id, role) VALUES (?, ?, ?) \
         ON CONFLICT(org_id, user_id) DO NOTHING",
    )
    .bind(org_id)
    .bind(user_id)
    .bind(role.as_str())
    .execute(pool)
    .await?;
    if let Some(current) = role_in(pool, org_id, user_id).await? {
        if current < role {
            set_role(pool, org_id, user_id, role).await?;
        }
    }
    Ok(())
}

pub async fn set_role(
    pool: &SqlitePool,
    org_id: &str,
    user_id: &str,
    role: Role,
) -> anyhow::Result<bool> {
    let res = sqlx::query("UPDATE members SET role = ? WHERE org_id = ? AND user_id = ?")
        .bind(role.as_str())
        .bind(org_id)
        .bind(user_id)
        .execute(pool)
        .await?;
    Ok(res.rows_affected() > 0)
}

pub async fn remove_member(pool: &SqlitePool, org_id: &str, user_id: &str) -> anyhow::Result<bool> {
    let res = sqlx::query("DELETE FROM members WHERE org_id = ? AND user_id = ?")
        .bind(org_id)
        .bind(user_id)
        .execute(pool)
        .await?;
    Ok(res.rows_affected() > 0)
}

pub async fn count_owners(pool: &SqlitePool, org_id: &str) -> anyhow::Result<i64> {
    let (n,): (i64,) =
        sqlx::query_as("SELECT COUNT(*) FROM members WHERE org_id = ? AND role = 'owner'")
            .bind(org_id)
            .fetch_one(pool)
            .await?;
    Ok(n)
}

// ----------------------------------------------------------------------
// Invites
// ----------------------------------------------------------------------

#[derive(Serialize, Clone, Debug)]
pub struct Invite {
    pub id: String,
    pub org_id: String,
    pub email: String,
    pub role: Role,
    pub invited_by: Option<String>,
    pub created_at: String,
    pub expires_at: String,
    pub accepted_at: Option<String>,
}

type InviteRow = (
    String,
    String,
    String,
    String,
    Option<String>,
    String,
    String,
    Option<String>,
);

fn invite_from_row(r: InviteRow) -> anyhow::Result<Invite> {
    Ok(Invite {
        id: r.0,
        org_id: r.1,
        email: r.2,
        role: Role::parse(&r.3)?,
        invited_by: r.4,
        created_at: ts(&r.5),
        expires_at: r.6,
        accepted_at: r.7.map(|t| ts(&t)),
    })
}

const INVITE_COLS: &str =
    "id, org_id, email, role, invited_by, created_at, expires_at, accepted_at";

/// Returns the invite token once. A new invite replaces a pending one for the same email.
pub async fn create_invite(
    pool: &SqlitePool,
    org_id: &str,
    email: &str,
    role: Role,
    invited_by: Option<&str>,
) -> anyhow::Result<(String, Invite)> {
    let email = normalize_email(email)?;
    sqlx::query("DELETE FROM invites WHERE org_id = ? AND email = ? AND accepted_at IS NULL")
        .bind(org_id)
        .bind(&email)
        .execute(pool)
        .await?;
    let id = Uuid::new_v4().to_string();
    let (token, hash, _) = mint(INVITE_PREFIX);
    let expires = (Utc::now() + Duration::days(INVITE_TTL_DAYS)).to_rfc3339();
    sqlx::query(
        "INSERT INTO invites (id, org_id, email, role, token_hash, invited_by, expires_at) VALUES (?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(&id)
    .bind(org_id)
    .bind(&email)
    .bind(role.as_str())
    .bind(&hash)
    .bind(invited_by)
    .bind(&expires)
    .execute(pool)
    .await?;
    let invite = get_invite(pool, &id).await?.context("invite vanished")?;
    Ok((token, invite))
}

pub async fn get_invite(pool: &SqlitePool, id: &str) -> anyhow::Result<Option<Invite>> {
    let row: Option<InviteRow> =
        sqlx::query_as(&format!("SELECT {INVITE_COLS} FROM invites WHERE id = ?"))
            .bind(id)
            .fetch_optional(pool)
            .await?;
    row.map(invite_from_row).transpose()
}

/// A pending, unexpired invite for `token`.
pub async fn invite_for_token(pool: &SqlitePool, token: &str) -> anyhow::Result<Option<Invite>> {
    let row: Option<InviteRow> = sqlx::query_as(&format!(
        "SELECT {INVITE_COLS} FROM invites WHERE token_hash = ? AND accepted_at IS NULL AND expires_at > ?"
    ))
    .bind(hash_token(token))
    .bind(Utc::now().to_rfc3339())
    .fetch_optional(pool)
    .await?;
    row.map(invite_from_row).transpose()
}

pub async fn list_invites(pool: &SqlitePool, org_id: &str) -> anyhow::Result<Vec<Invite>> {
    let rows: Vec<InviteRow> = sqlx::query_as(&format!(
        "SELECT {INVITE_COLS} FROM invites WHERE org_id = ? AND accepted_at IS NULL ORDER BY created_at DESC"
    ))
    .bind(org_id)
    .fetch_all(pool)
    .await?;
    rows.into_iter().map(invite_from_row).collect()
}

pub async fn revoke_invite(pool: &SqlitePool, org_id: &str, id: &str) -> anyhow::Result<bool> {
    let res =
        sqlx::query("DELETE FROM invites WHERE id = ? AND org_id = ? AND accepted_at IS NULL")
            .bind(id)
            .bind(org_id)
            .execute(pool)
            .await?;
    Ok(res.rows_affected() > 0)
}

pub async fn accept_invite(
    pool: &SqlitePool,
    invite: &Invite,
    user_id: &str,
) -> anyhow::Result<()> {
    let res = sqlx::query(
        "UPDATE invites SET accepted_at = datetime('now') WHERE id = ? AND accepted_at IS NULL",
    )
    .bind(&invite.id)
    .execute(pool)
    .await?;
    if res.rows_affected() == 0 {
        anyhow::bail!("invite already used");
    }
    add_member(pool, &invite.org_id, user_id, invite.role).await
}

// ----------------------------------------------------------------------
// API keys
// ----------------------------------------------------------------------

#[derive(Serialize, Clone, Debug)]
pub struct ApiKey {
    pub id: String,
    pub org_id: String,
    /// Set when the key is limited to one app.
    pub app_id: Option<String>,
    pub name: String,
    pub prefix: String,
    pub scopes: Vec<String>,
    pub created_by: Option<String>,
    pub created_at: String,
    pub last_used_at: Option<String>,
    pub expires_at: Option<String>,
}

type KeyRow = (
    String,
    String,
    Option<String>,
    String,
    String,
    String,
    Option<String>,
    String,
    Option<String>,
    Option<String>,
);

const KEY_COLS: &str =
    "id, org_id, app_id, name, token_prefix, scopes, created_by, created_at, last_used_at, expires_at";

fn key_from_row(r: KeyRow) -> ApiKey {
    ApiKey {
        id: r.0,
        org_id: r.1,
        app_id: r.2,
        name: r.3,
        prefix: r.4,
        scopes: serde_json::from_str(&r.5).unwrap_or_default(),
        created_by: r.6,
        created_at: ts(&r.7),
        last_used_at: r.8.map(|t| ts(&t)),
        expires_at: r.9,
    }
}

pub struct NewKey<'a> {
    pub org_id: &'a str,
    pub app_id: Option<&'a str>,
    pub name: &'a str,
    pub scopes: &'a [String],
    pub created_by: Option<&'a str>,
    pub expires_in_days: Option<i64>,
}

/// Returns the bearer token once.
pub async fn create_key(pool: &SqlitePool, new: NewKey<'_>) -> anyhow::Result<(String, ApiKey)> {
    let id = Uuid::new_v4().to_string();
    let (token, hash, prefix) = mint(KEY_PREFIX);
    let expires = new
        .expires_in_days
        .map(|d| (Utc::now() + Duration::days(d)).to_rfc3339());
    sqlx::query(
        "INSERT INTO keys (id, org_id, app_id, name, token_prefix, token_hash, scopes, created_by, expires_at) \
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(&id)
    .bind(new.org_id)
    .bind(new.app_id)
    .bind(new.name)
    .bind(&prefix)
    .bind(&hash)
    .bind(serde_json::to_string(new.scopes)?)
    .bind(new.created_by)
    .bind(&expires)
    .execute(pool)
    .await?;
    Ok((token, get_key(pool, &id).await?.context("key vanished")?))
}

pub async fn get_key(pool: &SqlitePool, id: &str) -> anyhow::Result<Option<ApiKey>> {
    let row: Option<KeyRow> = sqlx::query_as(&format!(
        "SELECT {KEY_COLS} FROM keys WHERE id = ? AND revoked_at IS NULL"
    ))
    .bind(id)
    .fetch_optional(pool)
    .await?;
    Ok(row.map(key_from_row))
}

pub async fn list_keys(
    pool: &SqlitePool,
    org_id: &str,
    app_id: Option<&str>,
) -> anyhow::Result<Vec<ApiKey>> {
    let rows: Vec<KeyRow> = sqlx::query_as(&format!(
        "SELECT {KEY_COLS} FROM keys WHERE org_id = ? AND revoked_at IS NULL \
         AND (? IS NULL OR app_id = ?) ORDER BY created_at DESC"
    ))
    .bind(org_id)
    .bind(app_id)
    .bind(app_id)
    .fetch_all(pool)
    .await?;
    Ok(rows.into_iter().map(key_from_row).collect())
}

pub async fn update_key(
    pool: &SqlitePool,
    id: &str,
    name: Option<&str>,
    scopes: Option<&[String]>,
) -> anyhow::Result<Option<ApiKey>> {
    if let Some(name) = name {
        sqlx::query("UPDATE keys SET name = ? WHERE id = ? AND revoked_at IS NULL")
            .bind(name)
            .bind(id)
            .execute(pool)
            .await?;
    }
    if let Some(scopes) = scopes {
        sqlx::query("UPDATE keys SET scopes = ? WHERE id = ? AND revoked_at IS NULL")
            .bind(serde_json::to_string(scopes)?)
            .bind(id)
            .execute(pool)
            .await?;
    }
    get_key(pool, id).await
}

pub async fn revoke_key(pool: &SqlitePool, id: &str) -> anyhow::Result<bool> {
    let res = sqlx::query(
        "UPDATE keys SET revoked_at = datetime('now') WHERE id = ? AND revoked_at IS NULL",
    )
    .bind(id)
    .execute(pool)
    .await?;
    Ok(res.rows_affected() > 0)
}

/// A live key for `token`; touches `last_used_at`.
pub async fn key_for_token(pool: &SqlitePool, token: &str) -> anyhow::Result<Option<ApiKey>> {
    let row: Option<KeyRow> = sqlx::query_as(&format!(
        "SELECT {KEY_COLS} FROM keys WHERE token_hash = ? AND revoked_at IS NULL \
         AND (expires_at IS NULL OR expires_at > ?)"
    ))
    .bind(hash_token(token))
    .bind(Utc::now().to_rfc3339())
    .fetch_optional(pool)
    .await?;
    let Some(row) = row else {
        return Ok(None);
    };
    sqlx::query("UPDATE keys SET last_used_at = datetime('now') WHERE id = ?")
        .bind(&row.0)
        .execute(pool)
        .await?;
    Ok(Some(key_from_row(row)))
}

/// Insert or replace a key with a known token (operator seeding).
pub async fn seed_key(
    pool: &SqlitePool,
    org_id: &str,
    name: &str,
    token: &str,
) -> anyhow::Result<()> {
    if token.len() < 16 {
        anyhow::bail!("key must be at least 16 characters");
    }
    sqlx::query("DELETE FROM keys WHERE org_id = ? AND name = ? AND app_id IS NULL")
        .bind(org_id)
        .bind(name)
        .execute(pool)
        .await?;
    let res = sqlx::query(
        "INSERT INTO keys (id, org_id, name, token_prefix, token_hash, scopes) VALUES (?, ?, ?, ?, ?, '[\"*\"]')",
    )
    .bind(Uuid::new_v4().to_string())
    .bind(org_id)
    .bind(name)
    .bind(token.chars().take(16).collect::<String>())
    .bind(hash_token(token))
    .execute(pool)
    .await;
    match res {
        Err(e) if is_unique_violation(&e) => {
            anyhow::bail!("that token is already used by another key")
        }
        other => other.map(|_| ()).map_err(Into::into),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roles_grant_by_rank() {
        assert!(Role::Owner.grants(scopes::ORG_OWNER));
        assert!(!Role::Admin.grants(scopes::ORG_OWNER));
        assert!(Role::Admin.grants(scopes::ORG_ADMIN));
        assert!(!Role::Member.grants(scopes::ORG_ADMIN));
        assert!(Role::Member.grants(scopes::DEPLOY));
        assert!(!Role::Viewer.grants(scopes::DEPLOY));
        assert!(Role::Viewer.grants(scopes::APPS_READ));
        assert!(Role::Owner > Role::Admin && Role::Member > Role::Viewer);
    }

    #[test]
    fn emails_are_normalized() {
        assert_eq!(normalize_email(" A@Example.COM ").unwrap(), "a@example.com");
        assert!(normalize_email("nope").is_err());
        assert!(normalize_email("a@b").is_err());
        assert!(normalize_email("a b@c.d").is_err());
    }
}
