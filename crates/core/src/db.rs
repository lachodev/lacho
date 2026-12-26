use std::path::Path;
use std::str::FromStr;
use std::time::Duration;

use anyhow::Context;
use base64::{engine::general_purpose::STANDARD, Engine};
use chrono::Utc;
use rand::RngCore;
use serde::Serialize;
use serde_json::Value;
use sqlx::migrate::Migrator;
use sqlx::sqlite::{SqliteConnectOptions, SqliteJournalMode, SqliteSynchronous};
use sqlx::SqlitePool;
use uuid::Uuid;

use crate::config;

static MIGRATOR: Migrator = sqlx::migrate!("./migrations");

fn sqlite_path(database_url: &str) -> anyhow::Result<&Path> {
    let path = database_url
        .strip_prefix("sqlite:")
        .ok_or_else(|| anyhow::anyhow!("only sqlite databases are supported"))?
        .split('?')
        .next()
        .unwrap_or_default();
    if path.is_empty() || path == ":memory:" {
        anyhow::bail!("database must be a sqlite file");
    }
    Ok(Path::new(path))
}

/// WAL + busy timeout so readers do not block on writers.
fn sqlite_connect_options(database_url: &str) -> anyhow::Result<SqliteConnectOptions> {
    Ok(SqliteConnectOptions::from_str(database_url)
        .context("parse sqlite database URL")?
        .journal_mode(SqliteJournalMode::Wal)
        .synchronous(SqliteSynchronous::Normal)
        .busy_timeout(Duration::from_secs(30)))
}

pub async fn migrate_db(database_url: &str) -> anyhow::Result<()> {
    let path = sqlite_path(database_url)?;
    if let Some(parent) = path.parent() {
        tokio::fs::create_dir_all(parent)
            .await
            .with_context(|| format!("create db parent {parent:?}"))?;
    }
    let options = sqlite_connect_options(database_url)?.create_if_missing(true);
    let pool = SqlitePool::connect_with(options)
        .await
        .context("connect sqlite")?;
    MIGRATOR.run(&pool).await.context("run migrations")?;
    pool.close().await;
    Ok(())
}

pub async fn connect_db(database_url: &str) -> anyhow::Result<SqlitePool> {
    let path = sqlite_path(database_url)?;
    if !path.is_file() {
        anyhow::bail!(
            "database does not exist at {}; run `lacho migrate` first",
            path.display()
        );
    }
    let pool = SqlitePool::connect_with(sqlite_connect_options(database_url)?)
        .await
        .context("connect sqlite")?;
    validate_schema(&pool).await?;
    Ok(pool)
}

async fn validate_schema(pool: &SqlitePool) -> anyhow::Result<()> {
    let applied: Vec<(i64, i64, Vec<u8>)> =
        sqlx::query_as("SELECT version, success, checksum FROM _sqlx_migrations ORDER BY version")
            .fetch_all(pool)
            .await
            .context("database is not migrated; run `lacho migrate`")?;
    let expected: Vec<_> = MIGRATOR.iter().collect();
    if applied.len() != expected.len() {
        anyhow::bail!("database schema is not current; run `lacho migrate`");
    }
    for ((version, success, checksum), migration) in applied.iter().zip(expected) {
        if *version != migration.version || *success == 0 {
            anyhow::bail!("database schema is not current; run `lacho migrate`");
        }
        if checksum.as_slice() != migration.checksum.as_ref() {
            anyhow::bail!("migration {version} checksum does not match this build");
        }
    }
    Ok(())
}

#[derive(Serialize, Clone, Debug)]
pub struct OrgResponse {
    pub id: String,
    pub name: String,
    pub created_at: String,
}

pub async fn create_org(pool: &SqlitePool, name: &str) -> anyhow::Result<OrgResponse> {
    let id = Uuid::new_v4().to_string();
    sqlx::query("INSERT INTO orgs (id, name) VALUES (?, ?)")
        .bind(&id)
        .bind(name)
        .execute(pool)
        .await?;
    get_org(pool, &id).await
}

pub async fn get_org(pool: &SqlitePool, org_id: &str) -> anyhow::Result<OrgResponse> {
    let row: Option<(String, String, String)> =
        sqlx::query_as("SELECT id, name, created_at FROM orgs WHERE id = ?")
            .bind(org_id)
            .fetch_optional(pool)
            .await?;
    let (id, name, created_at) = row.ok_or_else(|| anyhow::anyhow!("org not found"))?;
    Ok(OrgResponse {
        id,
        name,
        created_at: sqlite_utc_to_rfc3339(&created_at),
    })
}

pub async fn list_orgs(pool: &SqlitePool) -> anyhow::Result<Vec<OrgResponse>> {
    let rows: Vec<(String, String, String)> =
        sqlx::query_as("SELECT id, name, created_at FROM orgs ORDER BY created_at")
            .fetch_all(pool)
            .await?;
    Ok(rows
        .into_iter()
        .map(|(id, name, created_at)| OrgResponse {
            id,
            name,
            created_at: sqlite_utc_to_rfc3339(&created_at),
        })
        .collect())
}

pub async fn count_org_apps(pool: &SqlitePool, org_id: &str) -> anyhow::Result<i64> {
    let (n,): (i64,) = sqlx::query_as("SELECT COUNT(*) FROM apps WHERE org_id = ?")
        .bind(org_id)
        .fetch_one(pool)
        .await?;
    Ok(n)
}

pub async fn rename_org(
    pool: &SqlitePool,
    org_id: &str,
    name: &str,
) -> anyhow::Result<OrgResponse> {
    let result = sqlx::query("UPDATE orgs SET name = ? WHERE id = ?")
        .bind(name)
        .bind(org_id)
        .execute(pool)
        .await?;
    if result.rows_affected() == 0 {
        anyhow::bail!("org not found");
    }
    get_org(pool, org_id).await
}

pub async fn delete_org(pool: &SqlitePool, org_id: &str) -> anyhow::Result<()> {
    let result = sqlx::query("DELETE FROM orgs WHERE id = ?")
        .bind(org_id)
        .execute(pool)
        .await?;
    if result.rows_affected() == 0 {
        anyhow::bail!("org not found");
    }
    Ok(())
}

#[derive(Serialize, Clone, Debug)]
pub struct AppGit {
    pub provider: String,
    pub repo: String,
    pub branch: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub root: Option<String>,
    pub autodeploy: bool,
}

/// `system` apps are declared in `lacho.toml` (the dashboard) and cannot be
/// deleted, renamed or moved through the API.
#[derive(Serialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum AppKind {
    Guest,
    System,
}

impl AppKind {
    pub fn as_str(self) -> &'static str {
        match self {
            AppKind::Guest => "guest",
            AppKind::System => "system",
        }
    }

    fn parse(raw: &str) -> anyhow::Result<Self> {
        match raw {
            "guest" => Ok(AppKind::Guest),
            "system" => Ok(AppKind::System),
            other => anyhow::bail!("unknown app kind {other:?}"),
        }
    }
}

#[derive(Serialize, Clone, Debug)]
pub struct AppResponse {
    #[serde(skip)]
    pub id: String,
    pub org_id: String,
    #[serde(rename = "id")]
    pub app_id: String,
    pub name: String,
    pub status: String,
    pub url: String,
    pub current_deploy_id: Option<String>,
    /// Runtime policy (memory, CPU, egress …) without the addon list.
    #[serde(rename = "policy")]
    pub limits: Value,
    /// WASM addons attached beside the guest (also stored inside `limits`).
    pub addons: Vec<crate::state::AddonSpec>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub git: Option<AppGit>,
    /// Directory of the server program inside the project.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub server: Option<String>,
    /// Directory of the web project inside the project.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ui: Option<String>,
    pub kind: AppKind,
    pub created_at: String,
}

fn parse_limits_json(raw: Option<&str>) -> anyhow::Result<Value> {
    match raw {
        Some(s) if !s.trim().is_empty() => serde_json::from_str(s).context("parse limits JSON"),
        _ => Ok(Value::Object(Default::default())),
    }
}

fn limits_without_addons(policy: &Value) -> Value {
    let mut limits = policy.clone();
    if let Some(obj) = limits.as_object_mut() {
        obj.remove("addons");
        obj.remove("state"); // strip any leftover historical key
    }
    limits
}

fn app_git_from_cols(
    provider: Option<String>,
    repo: Option<String>,
    branch: Option<String>,
    root: Option<String>,
    autodeploy: Option<i64>,
) -> Option<AppGit> {
    let provider = provider.filter(|s| !s.is_empty())?;
    let repo = repo.filter(|s| !s.is_empty())?;
    let branch = branch
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "main".into());
    let root = root.map(|s| s.trim().to_string()).filter(|s| !s.is_empty());
    Some(AppGit {
        provider,
        repo,
        branch,
        root,
        autodeploy: autodeploy.unwrap_or(1) != 0,
    })
}

fn app_row_to_response(
    id: String,
    org_id: String,
    app_id: String,
    name: String,
    status: String,
    current_deploy_id: Option<String>,
    limits_json: Option<String>,
    created_at: String,
    public_url: String,
    git: Option<AppGit>,
    kind: AppKind,
) -> anyhow::Result<AppResponse> {
    let policy = parse_limits_json(limits_json.as_deref())?;
    Ok(AppResponse {
        url: public_url,
        limits: limits_without_addons(&policy),
        addons: crate::state::addons_from_policy(&policy),
        id,
        org_id,
        app_id,
        name,
        status,
        current_deploy_id,
        git,
        server: None,
        ui: None,
        kind,
        created_at,
    })
}

fn write_dirs(app: &mut AppResponse, server: Option<String>, ui: Option<String>) {
    app.server = server.filter(|dir| !dir.is_empty());
    app.ui = ui.filter(|dir| !dir.is_empty());
}

/// Every hostname the edge routes: `{app}.{base}` plus active custom domains.
pub async fn list_routing_snapshot(pool: &SqlitePool) -> anyhow::Result<Vec<RouteRow>> {
    let rows: Vec<(String, String, Option<String>)> = sqlx::query_as(
        "SELECT public_host, app_id, static_routes FROM apps WHERE public_host IS NOT NULL \
         UNION ALL \
         SELECT d.hostname, a.app_id, a.static_routes FROM app_domains d \
         JOIN apps a ON a.app_id = d.app_id WHERE d.status = 'active'",
    )
    .fetch_all(pool)
    .await?;
    Ok(rows
        .into_iter()
        .map(|(host, app_id, static_routes)| RouteRow {
            host,
            app_id,
            static_routes: parse_static_routes(static_routes),
        })
        .collect())
}

/// Apps with built-in analytics on.
pub async fn apps_with_analytics(pool: &SqlitePool) -> anyhow::Result<std::collections::HashSet<String>> {
    let rows: Vec<(String,)> = sqlx::query_as("SELECT app_id FROM apps WHERE analytics = 1")
        .fetch_all(pool)
        .await?;
    Ok(rows.into_iter().map(|r| r.0).collect())
}

pub async fn app_analytics(pool: &SqlitePool, app_id: &str) -> anyhow::Result<bool> {
    let row: Option<(i64,)> = sqlx::query_as("SELECT analytics FROM apps WHERE app_id = ?")
        .bind(app_id)
        .fetch_optional(pool)
        .await?;
    Ok(row.is_some_and(|r| r.0 != 0))
}

pub async fn set_app_analytics(pool: &SqlitePool, app_id: &str, on: bool) -> anyhow::Result<()> {
    sqlx::query("UPDATE apps SET analytics = ? WHERE app_id = ?")
        .bind(on as i64)
        .bind(app_id)
        .execute(pool)
        .await?;
    Ok(())
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RouteRow {
    pub host: String,
    pub app_id: String,
    pub static_routes: Vec<String>,
}

fn parse_static_routes(raw: Option<String>) -> Vec<String> {
    raw.and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}

pub async fn list_active_domain_hosts(
    pool: &SqlitePool,
    app_id: &str,
) -> anyhow::Result<Vec<String>> {
    let rows: Vec<(String,)> =
        sqlx::query_as("SELECT hostname FROM app_domains WHERE app_id = ? AND status = 'active'")
            .bind(app_id)
            .fetch_all(pool)
            .await?;
    Ok(rows.into_iter().map(|(h,)| h).collect())
}

/// Custom-domain leaves for this app. Hostname is unique; another app cannot
/// share the row. Used so app delete can drop edge PEMs before CASCADE.
pub async fn list_app_cert_hostnames(
    pool: &SqlitePool,
    app_id: &str,
) -> anyhow::Result<Vec<String>> {
    let rows: Vec<(String,)> = sqlx::query_as("SELECT hostname FROM app_certs WHERE app_id = ?")
        .bind(app_id)
        .fetch_all(pool)
        .await?;
    Ok(rows.into_iter().map(|(h,)| h).collect())
}

/// All active custom hostnames across apps (ops / future listing).
#[allow(dead_code)]
pub async fn list_all_active_domain_hosts(pool: &SqlitePool) -> anyhow::Result<Vec<String>> {
    Ok(list_active_domain_owners(pool)
        .await?
        .into_iter()
        .map(|(h, _)| h)
        .collect())
}

/// Active custom domains that may still need a leaf (`ensure_tls` follow-up).
pub async fn list_active_domain_owners(pool: &SqlitePool) -> anyhow::Result<Vec<(String, String)>> {
    let rows: Vec<(String, String)> = sqlx::query_as(
        "SELECT hostname, app_id FROM app_domains WHERE status = 'active' ORDER BY hostname",
    )
    .fetch_all(pool)
    .await?;
    Ok(rows)
}

/// Active custom-domain certs (same join the renew loop used to filter in SQL).
pub async fn list_active_app_certs(
    pool: &SqlitePool,
) -> anyhow::Result<Vec<(String, String, crate::certs::IssuedCert)>> {
    let rows: Vec<(String, String, String, String, String, String, String)> = sqlx::query_as(
        "SELECT c.hostname, c.app_id, c.issuer, c.cert_pem, c.key_pem, c.not_before, c.not_after \
         FROM app_certs c \
         JOIN app_domains d ON d.hostname = c.hostname AND d.status = 'active' \
         ORDER BY c.hostname",
    )
    .fetch_all(pool)
    .await?;
    Ok(rows
        .into_iter()
        .map(
            |(hostname, app_id, issuer, cert_pem, key_pem, not_before, not_after)| {
                (
                    hostname,
                    app_id,
                    crate::certs::IssuedCert {
                        issuer,
                        cert_pem,
                        key_pem,
                        not_before,
                        not_after,
                    },
                )
            },
        )
        .collect())
}

pub async fn get_app_cert(
    pool: &SqlitePool,
    hostname: &str,
) -> anyhow::Result<Option<crate::certs::IssuedCert>> {
    let row: Option<(String, String, String, String, String)> = sqlx::query_as(
        "SELECT issuer, cert_pem, key_pem, not_before, not_after FROM app_certs WHERE hostname = ?",
    )
    .bind(hostname)
    .fetch_optional(pool)
    .await?;
    Ok(row.map(
        |(issuer, cert_pem, key_pem, not_before, not_after)| crate::certs::IssuedCert {
            issuer,
            cert_pem,
            key_pem,
            not_before,
            not_after,
        },
    ))
}

#[derive(Clone, Debug, Serialize)]
pub struct AppDomainResponse {
    pub id: String,
    pub hostname: String,
    pub status: String,
    pub cname_target: String,
    pub verified_at: Option<String>,
    pub last_error: Option<String>,
    pub created_at: String,
}

pub fn normalize_hostname(raw: &str) -> anyhow::Result<String> {
    let mut h = raw.trim().to_ascii_lowercase();
    if let Some(rest) = h.strip_prefix("https://") {
        h = rest.to_string();
    } else if let Some(rest) = h.strip_prefix("http://") {
        h = rest.to_string();
    }
    if let Some((host, _)) = h.split_once('/') {
        h = host.to_string();
    }
    h = h.trim_end_matches('.').to_string();
    if h.is_empty() {
        anyhow::bail!("hostname required");
    }
    if h.contains(':') {
        anyhow::bail!("hostname must not include a port");
    }
    let wildcard = h.starts_with("*.");
    let rest = if wildcard { &h[2..] } else { h.as_str() };
    if !rest
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '.')
    {
        anyhow::bail!("hostname contains invalid characters");
    }
    if rest.contains('*') {
        anyhow::bail!("only a leading *.pattern wildcard is supported");
    }
    let labels: Vec<&str> = rest.split('.').filter(|l| !l.is_empty()).collect();
    if labels.len() < 2 {
        anyhow::bail!("hostname must include a domain (e.g. example.com or www.example.com)");
    }
    if wildcard && labels.len() < 2 {
        anyhow::bail!("wildcard must be *.domain (e.g. *.shop.example.com)");
    }
    for label in &labels {
        if label.starts_with('-') || label.ends_with('-') || label.is_empty() {
            anyhow::bail!("invalid hostname label");
        }
    }
    Ok(h)
}

pub async fn list_app_domains(
    pool: &SqlitePool,
    app_id: &str,
    cname_target: &str,
) -> anyhow::Result<Vec<AppDomainResponse>> {
    let rows: Vec<(
        String,
        String,
        String,
        Option<String>,
        Option<String>,
        String,
    )> = sqlx::query_as(
        "SELECT id, hostname, status, verified_at, last_error, created_at \
         FROM app_domains WHERE app_id = ? ORDER BY created_at ASC",
    )
    .bind(app_id)
    .fetch_all(pool)
    .await?;

    Ok(rows
        .into_iter()
        .map(
            |(id, hostname, status, verified_at, last_error, created_at)| AppDomainResponse {
                id,
                hostname,
                status,
                cname_target: cname_target.to_string(),
                verified_at,
                last_error,
                created_at,
            },
        )
        .collect())
}

pub async fn insert_app_domain(
    pool: &SqlitePool,
    app_id: &str,
    hostname: &str,
    cname_target: &str,
) -> anyhow::Result<AppDomainResponse> {
    let id = Uuid::new_v4().to_string();
    let now = Utc::now().to_rfc3339();
    let result = sqlx::query(
        "INSERT INTO app_domains (id, app_id, hostname, status, created_at) VALUES (?, ?, ?, 'pending', ?)",
    )
    .bind(&id)
    .bind(app_id)
    .bind(hostname)
    .bind(&now)
    .execute(pool)
    .await;

    match result {
        Ok(_) => Ok(AppDomainResponse {
            id,
            hostname: hostname.to_string(),
            status: "pending".into(),
            cname_target: cname_target.to_string(),
            verified_at: None,
            last_error: None,
            created_at: now,
        }),
        Err(e) => {
            let msg = e.to_string();
            if msg.contains("UNIQUE") || msg.contains("unique") {
                anyhow::bail!("this app already has that hostname");
            }
            Err(e.into())
        }
    }
}

pub async fn get_app_domain(
    pool: &SqlitePool,
    app_id: &str,
    hostname: &str,
) -> anyhow::Result<Option<(String, String, Option<String>)>> {
    // id, status, last_error
    let row: Option<(String, String, Option<String>)> = sqlx::query_as(
        "SELECT id, status, last_error FROM app_domains WHERE app_id = ? AND hostname = ?",
    )
    .bind(app_id)
    .bind(hostname)
    .fetch_optional(pool)
    .await?;
    Ok(row)
}

pub async fn mark_domain_failed(
    pool: &SqlitePool,
    app_id: &str,
    hostname: &str,
    error: &str,
) -> anyhow::Result<()> {
    sqlx::query(
        "UPDATE app_domains SET status = 'failed', last_error = ?, verified_at = NULL \
         WHERE app_id = ? AND hostname = ?",
    )
    .bind(error)
    .bind(app_id)
    .bind(hostname)
    .execute(pool)
    .await?;
    Ok(())
}

pub async fn mark_domain_active(
    pool: &SqlitePool,
    app_id: &str,
    hostname: &str,
) -> anyhow::Result<()> {
    let now = Utc::now().to_rfc3339();
    let result = sqlx::query(
        "UPDATE app_domains SET status = 'active', last_error = NULL, verified_at = ? \
         WHERE app_id = ? AND hostname = ?",
    )
    .bind(&now)
    .bind(app_id)
    .bind(hostname)
    .execute(pool)
    .await;

    match result {
        Ok(r) => {
            if r.rows_affected() == 0 {
                anyhow::bail!("domain not found");
            }
            Ok(())
        }
        Err(e) => {
            let msg = e.to_string();
            if msg.contains("UNIQUE") || msg.contains("unique") {
                anyhow::bail!("hostname is already active on another app");
            }
            Err(e.into())
        }
    }
}

pub async fn delete_app_domain(
    pool: &SqlitePool,
    app_id: &str,
    hostname: &str,
) -> anyhow::Result<Option<String>> {
    let row: Option<(String,)> =
        sqlx::query_as("SELECT status FROM app_domains WHERE app_id = ? AND hostname = ?")
            .bind(app_id)
            .bind(hostname)
            .fetch_optional(pool)
            .await?;

    let Some((status,)) = row else {
        anyhow::bail!("domain not found");
    };

    sqlx::query("DELETE FROM app_domains WHERE app_id = ? AND hostname = ?")
        .bind(app_id)
        .bind(hostname)
        .execute(pool)
        .await?;

    Ok(if status == "active" {
        Some(hostname.to_string())
    } else {
        None
    })
}

pub async fn upsert_app_cert(
    pool: &SqlitePool,
    app_id: &str,
    hostname: &str,
    issued: &crate::certs::IssuedCert,
) -> anyhow::Result<()> {
    let id = Uuid::new_v4().to_string();
    sqlx::query(
        "INSERT INTO app_certs (id, hostname, app_id, issuer, cert_pem, key_pem, not_before, not_after, renewed_at) \
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, datetime('now')) \
         ON CONFLICT(hostname) DO UPDATE SET \
           app_id = excluded.app_id, \
           issuer = excluded.issuer, \
           cert_pem = excluded.cert_pem, \
           key_pem = excluded.key_pem, \
           not_before = excluded.not_before, \
           not_after = excluded.not_after, \
           renewed_at = datetime('now')",
    )
    .bind(&id)
    .bind(hostname)
    .bind(app_id)
    .bind(&issued.issuer)
    .bind(&issued.cert_pem)
    .bind(&issued.key_pem)
    .bind(&issued.not_before)
    .bind(&issued.not_after)
    .execute(pool)
    .await?;
    Ok(())
}

pub async fn delete_app_cert(pool: &SqlitePool, hostname: &str) -> anyhow::Result<()> {
    sqlx::query("DELETE FROM app_certs WHERE hostname = ?")
        .bind(hostname)
        .execute(pool)
        .await?;
    Ok(())
}

pub async fn app_static_routes(pool: &SqlitePool, app_id: &str) -> anyhow::Result<Vec<String>> {
    let row: Option<(Option<String>,)> =
        sqlx::query_as("SELECT static_routes FROM apps WHERE app_id = ?")
            .bind(app_id)
            .fetch_optional(pool)
            .await?;
    Ok(parse_static_routes(row.and_then(|(r,)| r)))
}

pub async fn app_public_host(pool: &SqlitePool, app_id: &str) -> anyhow::Result<Option<String>> {
    let row: Option<(Option<String>,)> =
        sqlx::query_as("SELECT public_host FROM apps WHERE app_id = ?")
            .bind(app_id)
            .fetch_optional(pool)
            .await?;
    Ok(row.and_then(|(h,)| h))
}

pub async fn set_app_dirs(
    pool: &SqlitePool,
    org_id: &str,
    app_id: &str,
    server_dir: Option<&str>,
    ui_dir: Option<&str>,
) -> anyhow::Result<()> {
    let result =
        sqlx::query("UPDATE apps SET server_dir = ?, ui_dir = ? WHERE org_id = ? AND app_id = ?")
            .bind(server_dir)
            .bind(ui_dir)
            .bind(org_id)
            .bind(app_id)
            .execute(pool)
            .await?;
    if result.rows_affected() == 0 {
        anyhow::bail!("app not found");
    }
    Ok(())
}

pub async fn app_dirs(
    pool: &SqlitePool,
    app_id: &str,
) -> anyhow::Result<(Option<String>, Option<String>)> {
    let row: Option<(Option<String>, Option<String>)> =
        sqlx::query_as("SELECT server_dir, ui_dir FROM apps WHERE app_id = ?")
            .bind(app_id)
            .fetch_optional(pool)
            .await?;
    Ok(row.unwrap_or((None, None)))
}

pub async fn app_env_key(pool: &SqlitePool, app_id: &str) -> anyhow::Result<String> {
    let row: Option<(Option<String>,)> =
        sqlx::query_as("SELECT env_key FROM apps WHERE app_id = ?")
            .bind(app_id)
            .fetch_optional(pool)
            .await?;
    match row.and_then(|(key,)| key).filter(|key| !key.is_empty()) {
        Some(key) => Ok(key),
        None => anyhow::bail!("app has no environment key; recreate the app"),
    }
}

fn generate_app_env_key() -> String {
    let mut key = [0u8; 32];
    rand::thread_rng().fill_bytes(&mut key);
    STANDARD.encode(key)
}

pub async fn create_app(
    pool: &SqlitePool,
    org_id: &str,
    app_id: &str,
    name: &str,
    limits: &Value,
    public_host: &str,
    public_url: &str,
    kind: AppKind,
) -> anyhow::Result<AppResponse> {
    if let Err(reason) = crate::app_id::validate_app_id_shape(app_id) {
        anyhow::bail!("invalid app_id: {reason}");
    }

    let id = Uuid::new_v4().to_string();
    let limits_json = serde_json::to_string(limits)?;
    let env_key = generate_app_env_key();
    sqlx::query(
        "INSERT INTO apps (id, org_id, app_id, name, status, limits_json, public_host, env_key, kind) VALUES (?, ?, ?, ?, 'pending_deploy', ?, ?, ?, ?)",
    )
    .bind(&id)
    .bind(org_id)
    .bind(app_id)
    .bind(name)
    .bind(&limits_json)
    .bind(public_host)
    .bind(&env_key)
    .bind(kind.as_str())
    .execute(pool)
    .await
        .context("create app (app_id may already exist)")?;

    app_row_to_response(
        id,
        org_id.to_string(),
        app_id.to_string(),
        name.to_string(),
        "pending_deploy".into(),
        None,
        Some(limits_json),
        Utc::now().to_rfc3339(),
        public_url.to_string(),
        None,
        kind,
    )
}

pub async fn patch_app(
    pool: &SqlitePool,
    org_id: &str,
    app_id: &str,
    name: Option<&str>,
    limits: Option<&Value>,
    cfg: &config::Config,
) -> anyhow::Result<AppResponse> {
    if name.is_none() && limits.is_none() {
        anyhow::bail!("nothing to update");
    }

    if let Some(n) = name {
        let result = sqlx::query("UPDATE apps SET name = ? WHERE org_id = ? AND app_id = ?")
            .bind(n)
            .bind(org_id)
            .bind(app_id)
            .execute(pool)
            .await?;
        if result.rows_affected() == 0 {
            anyhow::bail!("app not found");
        }
    }

    if let Some(l) = limits {
        let limits_json = serde_json::to_string(l)?;
        let result = sqlx::query("UPDATE apps SET limits_json = ? WHERE org_id = ? AND app_id = ?")
            .bind(&limits_json)
            .bind(org_id)
            .bind(app_id)
            .execute(pool)
            .await?;
        if result.rows_affected() == 0 {
            anyhow::bail!("app not found");
        }
    }

    get_app(pool, org_id, app_id, cfg).await
}

pub async fn list_apps(
    pool: &SqlitePool,
    org_id: &str,
    cfg: &config::Config,
) -> anyhow::Result<Vec<AppResponse>> {
    let rows: Vec<(
        String,
        String,
        String,
        String,
        String,
        Option<String>,
        Option<String>,
        String,
        Option<String>,
        Option<String>,
        Option<String>,
        Option<String>,
        Option<String>,
        Option<i64>,
        String,
    )> = sqlx::query_as(
        "SELECT id, org_id, app_id, name, status, current_deploy_id, limits_json, created_at, public_host, \
         git_provider, git_repo, git_branch, git_root, git_autodeploy, kind \
         FROM apps WHERE org_id = ? ORDER BY created_at DESC",
    )
    .bind(org_id)
    .fetch_all(pool)
    .await?;

    let mut apps: Vec<AppResponse> = rows
        .into_iter()
        .map(
            |(
                id,
                org_id,
                app_id,
                name,
                status,
                current_deploy_id,
                limits_json,
                created_at,
                public_host,
                git_provider,
                git_repo,
                git_branch,
                git_root,
                git_autodeploy,
                kind,
            )| {
                let public_url = cfg.public_url_from_host(public_host.as_deref(), &app_id);
                app_row_to_response(
                    id,
                    org_id,
                    app_id,
                    name,
                    status,
                    current_deploy_id,
                    limits_json,
                    created_at,
                    public_url,
                    app_git_from_cols(git_provider, git_repo, git_branch, git_root, git_autodeploy),
                    AppKind::parse(&kind)?,
                )
            },
        )
        .collect::<anyhow::Result<Vec<_>>>()?;
    let dirs: Vec<(String, Option<String>, Option<String>)> =
        sqlx::query_as("SELECT app_id, server_dir, ui_dir FROM apps WHERE org_id = ?")
            .bind(org_id)
            .fetch_all(pool)
            .await?;
    for app in &mut apps {
        if let Some((_, server, ui)) = dirs.iter().find(|(id, _, _)| id == &app.app_id) {
            write_dirs(app, server.clone(), ui.clone());
        }
    }
    Ok(apps)
}

pub async fn org_id_for_app(pool: &SqlitePool, app_id: &str) -> anyhow::Result<Option<String>> {
    let row: Option<(String,)> = sqlx::query_as("SELECT org_id FROM apps WHERE app_id = ?")
        .bind(app_id)
        .fetch_optional(pool)
        .await?;
    Ok(row.map(|r| r.0))
}

pub async fn get_app(
    pool: &SqlitePool,
    org_id: &str,
    app_id: &str,
    cfg: &config::Config,
) -> anyhow::Result<AppResponse> {
    let row: Option<(
        String,
        String,
        String,
        String,
        String,
        Option<String>,
        Option<String>,
        String,
        Option<String>,
        Option<String>,
        Option<String>,
        Option<String>,
        Option<String>,
        Option<i64>,
        String,
    )> = sqlx::query_as(
        "SELECT id, org_id, app_id, name, status, current_deploy_id, limits_json, created_at, public_host, \
         git_provider, git_repo, git_branch, git_root, git_autodeploy, kind \
         FROM apps WHERE org_id = ? AND app_id = ?",
    )
    .bind(org_id)
    .bind(app_id)
    .fetch_optional(pool)
    .await?;

    let (
        id,
        org_id,
        app_id,
        name,
        status,
        current_deploy_id,
        limits_json,
        created_at,
        public_host,
        git_provider,
        git_repo,
        git_branch,
        git_root,
        git_autodeploy,
        kind,
    ) = row.ok_or_else(|| anyhow::anyhow!("app not found"))?;

    let mut app = app_row_to_response(
        id,
        org_id,
        app_id.clone(),
        name,
        status,
        current_deploy_id,
        limits_json,
        created_at,
        cfg.public_url_from_host(public_host.as_deref(), &app_id),
        app_git_from_cols(git_provider, git_repo, git_branch, git_root, git_autodeploy),
        AppKind::parse(&kind)?,
    )?;
    let (server, ui) = app_dirs(pool, &app_id).await?;
    write_dirs(&mut app, server, ui);
    Ok(app)
}

pub async fn set_app_git(
    pool: &SqlitePool,
    org_id: &str,
    app_id: &str,
    provider: &str,
    repo: &str,
    branch: &str,
    root: Option<&str>,
    autodeploy: bool,
    webhook_secret: &str,
) -> anyhow::Result<()> {
    let root = root.map(str::trim).filter(|s| !s.is_empty());
    let result = sqlx::query(
        "UPDATE apps SET git_provider = ?, git_repo = ?, git_branch = ?, git_root = ?, \
         git_autodeploy = ?, git_webhook_secret = ? WHERE org_id = ? AND app_id = ?",
    )
    .bind(provider)
    .bind(repo.trim())
    .bind(branch.trim())
    .bind(root)
    .bind(if autodeploy { 1 } else { 0 })
    .bind(webhook_secret)
    .bind(org_id)
    .bind(app_id)
    .execute(pool)
    .await?;
    if result.rows_affected() == 0 {
        anyhow::bail!("app not found");
    }
    Ok(())
}

pub async fn clear_app_git(pool: &SqlitePool, org_id: &str, app_id: &str) -> anyhow::Result<()> {
    let result = sqlx::query(
        "UPDATE apps SET git_provider = NULL, git_repo = NULL, git_branch = NULL, git_root = NULL, \
         git_autodeploy = 1, git_webhook_secret = NULL WHERE org_id = ? AND app_id = ?",
    )
    .bind(org_id)
    .bind(app_id)
    .execute(pool)
    .await?;
    if result.rows_affected() == 0 {
        anyhow::bail!("app not found");
    }
    Ok(())
}

#[derive(Debug, Clone)]
pub struct AppGitRow {
    pub org_id: String,
    pub app_id: String,
    pub git: AppGit,
    pub webhook_secret: Option<String>,
}

/// Apps linked to a GitHub repo (for webhook fan-out).
pub async fn list_apps_for_git_repo(
    pool: &SqlitePool,
    provider: &str,
    repo: &str,
) -> anyhow::Result<Vec<AppGitRow>> {
    let rows: Vec<(
        String,
        String,
        Option<String>,
        Option<String>,
        Option<String>,
        Option<String>,
        Option<i64>,
        Option<String>,
    )> = sqlx::query_as(
        "SELECT org_id, app_id, git_provider, git_repo, git_branch, git_root, git_autodeploy, git_webhook_secret \
         FROM apps WHERE git_provider = ? AND git_repo = ?",
    )
    .bind(provider)
    .bind(repo)
    .fetch_all(pool)
    .await?;

    Ok(rows
        .into_iter()
        .filter_map(
            |(
                org_id,
                app_id,
                git_provider,
                git_repo,
                git_branch,
                git_root,
                git_autodeploy,
                webhook_secret,
            )| {
                let git = app_git_from_cols(
                    git_provider,
                    git_repo,
                    git_branch,
                    git_root,
                    git_autodeploy,
                )?;
                Some(AppGitRow {
                    org_id,
                    app_id,
                    git,
                    webhook_secret,
                })
            },
        )
        .collect())
}

pub async fn set_org_github_installation(
    pool: &SqlitePool,
    org_id: &str,
    installation_id: Option<i64>,
) -> anyhow::Result<()> {
    let result = sqlx::query("UPDATE orgs SET github_installation_id = ? WHERE id = ?")
        .bind(installation_id)
        .bind(org_id)
        .execute(pool)
        .await?;
    if result.rows_affected() == 0 {
        anyhow::bail!("org not found");
    }
    Ok(())
}

pub async fn get_org_github_installation(
    pool: &SqlitePool,
    org_id: &str,
) -> anyhow::Result<Option<i64>> {
    let row: Option<(Option<i64>,)> =
        sqlx::query_as("SELECT github_installation_id FROM orgs WHERE id = ?")
            .bind(org_id)
            .fetch_optional(pool)
            .await?;
    Ok(row.and_then(|(id,)| id.filter(|v| *v > 0)))
}

/// Clear every org bound to an installation GitHub reports as deleted.
///
/// More than one affected row indicates bad historical data, but clearing all
/// stale bindings is safer than leaving any org able to request dead tokens.
pub async fn clear_github_installation_by_id(
    pool: &SqlitePool,
    installation_id: i64,
) -> anyhow::Result<u64> {
    if installation_id <= 0 {
        anyhow::bail!("installation_id must be positive");
    }
    let result = sqlx::query(
        "UPDATE orgs SET github_installation_id = NULL WHERE github_installation_id = ?",
    )
    .bind(installation_id)
    .execute(pool)
    .await?;
    Ok(result.rows_affected())
}

/// Clone/API token via GitHub App installation (required).
pub async fn resolve_org_github_token(
    pool: &SqlitePool,
    github_app: &crate::github_app::GithubAppConfig,
    org_id: &str,
) -> anyhow::Result<Option<String>> {
    if !github_app.is_configured() {
        anyhow::bail!("GitHub App is not configured ([github_app])");
    }
    let Some(installation_id) = get_org_github_installation(pool, org_id).await? else {
        anyhow::bail!("GitHub App is not installed for this organization");
    };
    let token = crate::github_app::installation_access_token(github_app, installation_id).await?;
    Ok(Some(token))
}

pub async fn delete_app(pool: &SqlitePool, org_id: &str, app_id: &str) -> anyhow::Result<()> {
    let result = sqlx::query("DELETE FROM apps WHERE org_id = ? AND app_id = ?")
        .bind(org_id)
        .bind(app_id)
        .execute(pool)
        .await?;
    if result.rows_affected() == 0 {
        anyhow::bail!("app not found");
    }
    Ok(())
}

#[derive(Serialize)]
pub struct DeployResponse {
    pub id: String,
    pub app_id: String,
    pub status: String,
    pub source: String,
    pub artifact_path: Option<String>,
    /// Short human-readable failure headline (not a full stack dump).
    pub error_message: Option<String>,
    /// Capped build tool output for a scrollable logs panel.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub build_log: Option<String>,
    pub created_at: String,
    pub finished_at: Option<String>,
}

fn deploy_failure_fields(raw: Option<String>) -> (Option<String>, Option<String>) {
    match raw {
        None => (None, None),
        Some(s) if s.trim().is_empty() => (None, None),
        Some(s) => {
            let (summary, log) = crate::deploy_error::split_stored(&s);
            (Some(summary), log)
        }
    }
}

pub async fn assert_app_owner(pool: &SqlitePool, org_id: &str, app_id: &str) -> anyhow::Result<()> {
    let row: Option<(String,)> =
        sqlx::query_as("SELECT id FROM apps WHERE org_id = ? AND app_id = ?")
            .bind(org_id)
            .bind(app_id)
            .fetch_optional(pool)
            .await?;
    if row.is_none() {
        anyhow::bail!("app not found");
    }
    Ok(())
}

#[derive(Debug, Clone)]
pub struct OpenDeploy {
    pub id: String,
    pub status: String,
}

#[derive(Debug, Clone)]
pub enum InsertDeploy {
    Created,
    AlreadyOpen(OpenDeploy),
}

pub async fn open_deploy_for_app(
    pool: &SqlitePool,
    app_id: &str,
) -> anyhow::Result<Option<OpenDeploy>> {
    let row: Option<(String, String)> = sqlx::query_as(
        "SELECT id, status FROM deploys \
         WHERE app_id = ? AND status IN ('queued', 'building') \
         ORDER BY rowid DESC LIMIT 1",
    )
    .bind(app_id)
    .fetch_optional(pool)
    .await?;
    Ok(row.map(|(id, status)| OpenDeploy { id, status }))
}

pub(crate) fn is_unique_violation(err: &sqlx::Error) -> bool {
    err.as_database_error()
        .map(|e| e.is_unique_violation())
        .unwrap_or(false)
}

/// Insert a `queued` row, or return the app's existing queued/building deploy.
/// The unique index `deploys_one_open_per_app` is the race-safe invariant.
pub async fn insert_deploy(
    pool: &SqlitePool,
    deploy_id: &str,
    app_id: &str,
    source: &str,
) -> anyhow::Result<InsertDeploy> {
    if let Some(open) = open_deploy_for_app(pool, app_id).await? {
        return Ok(InsertDeploy::AlreadyOpen(open));
    }
    match sqlx::query("INSERT INTO deploys (id, app_id, status, source) VALUES (?, ?, 'queued', ?)")
        .bind(deploy_id)
        .bind(app_id)
        .bind(source)
        .execute(pool)
        .await
    {
        Ok(_) => Ok(InsertDeploy::Created),
        Err(e) if is_unique_violation(&e) => {
            let open = open_deploy_for_app(pool, app_id)
                .await?
                .ok_or_else(|| anyhow::anyhow!("unique open-deploy conflict without a row"))?;
            Ok(InsertDeploy::AlreadyOpen(open))
        }
        Err(e) => Err(e.into()),
    }
}

pub async fn mark_deploy_building(pool: &SqlitePool, deploy_id: &str) -> anyhow::Result<()> {
    sqlx::query("UPDATE deploys SET status = 'building' WHERE id = ?")
        .bind(deploy_id)
        .execute(pool)
        .await?;
    Ok(())
}

/// SQLite `datetime('now')` is `YYYY-MM-DD HH:MM:SS` UTC with no zone.
/// Emit RFC3339 so browsers don't parse it as local time.
pub(crate) fn sqlite_utc_to_rfc3339(raw: &str) -> String {
    let s = raw.trim();
    if s.len() >= 19 && s.as_bytes().get(10) == Some(&b' ') {
        format!("{}T{}Z", &s[..10], &s[11..19])
    } else if s.ends_with('Z') || s.contains('+') || s.contains('T') {
        s.to_string()
    } else {
        s.to_string()
    }
}

pub async fn get_deploy(pool: &SqlitePool, deploy_id: &str) -> anyhow::Result<DeployResponse> {
    let row: Option<(
        String,
        String,
        String,
        String,
        Option<String>,
        Option<String>,
        String,
        Option<String>,
    )> = sqlx::query_as(
        "SELECT id, app_id, status, source, artifact_path, error_message, created_at, finished_at FROM deploys WHERE id = ?",
    )
    .bind(deploy_id)
    .fetch_optional(pool)
    .await?;

    let (id, app_id, status, source, artifact_path, error_message, created_at, finished_at) =
        row.ok_or_else(|| anyhow::anyhow!("deploy not found"))?;

    let (error_message, build_log) = deploy_failure_fields(error_message);

    Ok(DeployResponse {
        id,
        app_id,
        status,
        source,
        artifact_path,
        error_message,
        build_log,
        created_at: sqlite_utc_to_rfc3339(&created_at),
        finished_at: finished_at.map(|t| sqlite_utc_to_rfc3339(&t)),
    })
}

pub struct DeployList {
    pub deploys: Vec<DeployResponse>,
    pub total: i64,
    pub limit: i64,
    pub offset: i64,
}

pub async fn list_deploys(
    pool: &SqlitePool,
    app_id: &str,
    limit: i64,
    offset: i64,
) -> anyhow::Result<DeployList> {
    let limit = limit.clamp(1, 100);
    let offset = offset.max(0);
    let total: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM deploys WHERE app_id = ?")
        .bind(app_id)
        .fetch_one(pool)
        .await?;
    let rows: Vec<(
        String,
        String,
        String,
        String,
        Option<String>,
        Option<String>,
        String,
        Option<String>,
    )> = sqlx::query_as(
        "SELECT id, app_id, status, source, artifact_path, error_message, created_at, finished_at \
         FROM deploys WHERE app_id = ? ORDER BY created_at DESC, rowid DESC LIMIT ? OFFSET ?",
    )
    .bind(app_id)
    .bind(limit)
    .bind(offset)
    .fetch_all(pool)
    .await?;
    let deploys = rows
        .into_iter()
        .map(
            |(
                id,
                app_id,
                status,
                source,
                artifact_path,
                error_message,
                created_at,
                finished_at,
            )| {
                let (error_message, build_log) = deploy_failure_fields(error_message);
                DeployResponse {
                    id,
                    app_id,
                    status,
                    source,
                    artifact_path,
                    error_message,
                    build_log,
                    created_at: sqlite_utc_to_rfc3339(&created_at),
                    finished_at: finished_at.map(|t| sqlite_utc_to_rfc3339(&t)),
                }
            },
        )
        .collect();
    Ok(DeployList {
        deploys,
        total,
        limit,
        offset,
    })
}

pub async fn mark_deploy_live(
    pool: &SqlitePool,
    deploy_id: &str,
    app_id: &str,
    artifact_path: &str,
    static_routes: Option<&Vec<String>>,
) -> anyhow::Result<()> {
    sqlx::query(
        "UPDATE deploys SET status = 'live', artifact_path = ?, finished_at = datetime('now') WHERE id = ?",
    )
    .bind(artifact_path)
    .bind(deploy_id)
    .execute(pool)
    .await?;

    let static_routes_json = static_routes
        .map(|r| serde_json::to_string(r).unwrap_or_default())
        .unwrap_or_default();

    sqlx::query(
        "UPDATE apps SET status = 'live', current_deploy_id = ?, static_routes = ? WHERE app_id = ?",
    )
    .bind(deploy_id)
    .bind(static_routes_json)
    .bind(app_id)
    .execute(pool)
    .await?;
    Ok(())
}

pub async fn mark_deploy_failed(
    pool: &SqlitePool,
    deploy_id: &str,
    error_message: &str,
) -> anyhow::Result<()> {
    sqlx::query(
        "UPDATE deploys SET status = 'failed', error_message = ?, finished_at = datetime('now') WHERE id = ?",
    )
    .bind(error_message)
    .bind(deploy_id)
    .execute(pool)
    .await?;
    // Don't leave the app stuck on pending_deploy when the job dies.
    sqlx::query(
        "UPDATE apps SET status = 'failed' \
         WHERE current_deploy_id = ? \
            OR (current_deploy_id IS NULL AND status = 'pending_deploy' \
                AND app_id = (SELECT app_id FROM deploys WHERE id = ?))",
    )
    .bind(deploy_id)
    .bind(deploy_id)
    .execute(pool)
    .await?;
    Ok(())
}

/// Control restart drops in-flight tokio deploy tasks. Mark leftovers failed
/// so the dashboard cannot spin forever on a zombie `building` row.
pub async fn fail_interrupted_deploys(pool: &SqlitePool) -> anyhow::Result<u64> {
    let msg = "deploy interrupted (control restarted)";
    let res = sqlx::query(
        "UPDATE deploys SET status = 'failed', error_message = ?, finished_at = datetime('now') \
         WHERE status IN ('queued', 'building')",
    )
    .bind(msg)
    .execute(pool)
    .await?;
    let n = res.rows_affected();
    // First-time apps that never went live should not stay pending_deploy.
    sqlx::query(
        "UPDATE apps SET status = 'failed' \
         WHERE status = 'pending_deploy' \
           AND NOT EXISTS (\
             SELECT 1 FROM deploys d WHERE d.app_id = apps.app_id AND d.status = 'live'\
           )",
    )
    .execute(pool)
    .await?;
    Ok(n)
}

#[derive(Serialize)]
pub struct RunResponse {
    pub id: String,
    pub app_id: String,
    pub status: String,
    pub command: String,
    pub source: String,
    pub exit_code: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub log: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error_message: Option<String>,
    pub created_at: String,
    pub finished_at: Option<String>,
}

#[derive(Debug, Clone)]
pub struct OpenRun {
    pub id: String,
    pub status: String,
}

#[derive(Debug, Clone)]
pub enum InsertRun {
    Created,
    AlreadyOpen(OpenRun),
}

pub async fn open_run_for_app(pool: &SqlitePool, app_id: &str) -> anyhow::Result<Option<OpenRun>> {
    let row: Option<(String, String)> = sqlx::query_as(
        "SELECT id, status FROM runs \
         WHERE app_id = ? AND status IN ('queued', 'running') \
         ORDER BY rowid DESC LIMIT 1",
    )
    .bind(app_id)
    .fetch_optional(pool)
    .await?;
    Ok(row.map(|(id, status)| OpenRun { id, status }))
}

pub async fn insert_run(
    pool: &SqlitePool,
    run_id: &str,
    org_id: &str,
    app_id: &str,
    command: &str,
    source: &str,
) -> anyhow::Result<InsertRun> {
    assert_app_owner(pool, org_id, app_id).await?;
    if let Some(open) = open_run_for_app(pool, app_id).await? {
        return Ok(InsertRun::AlreadyOpen(open));
    }
    match sqlx::query(
        "INSERT INTO runs (id, org_id, app_id, status, command, source, created_at) \
         VALUES (?, ?, ?, 'queued', ?, ?, datetime('now'))",
    )
    .bind(run_id)
    .bind(org_id)
    .bind(app_id)
    .bind(command)
    .bind(source)
    .execute(pool)
    .await
    {
        Ok(_) => Ok(InsertRun::Created),
        Err(e) if is_unique_violation(&e) => {
            let open = open_run_for_app(pool, app_id)
                .await?
                .ok_or_else(|| anyhow::anyhow!("unique open-run conflict without a row"))?;
            Ok(InsertRun::AlreadyOpen(open))
        }
        Err(e) => Err(e.into()),
    }
}

pub async fn mark_run_running(pool: &SqlitePool, run_id: &str) -> anyhow::Result<()> {
    sqlx::query("UPDATE runs SET status = 'running' WHERE id = ?")
        .bind(run_id)
        .execute(pool)
        .await?;
    Ok(())
}

pub async fn mark_run_finished(
    pool: &SqlitePool,
    run_id: &str,
    status: &str,
    exit_code: Option<i32>,
    log: &str,
    error_message: Option<&str>,
) -> anyhow::Result<()> {
    sqlx::query(
        "UPDATE runs SET status = ?, exit_code = ?, log = ?, error_message = ?, \
         finished_at = datetime('now') WHERE id = ?",
    )
    .bind(status)
    .bind(exit_code)
    .bind(log)
    .bind(error_message)
    .bind(run_id)
    .execute(pool)
    .await?;
    Ok(())
}

pub async fn get_run(
    pool: &SqlitePool,
    org_id: &str,
    app_id: &str,
    run_id: &str,
) -> anyhow::Result<Option<RunResponse>> {
    assert_app_owner(pool, org_id, app_id).await?;
    let row: Option<(
        String,
        String,
        String,
        String,
        String,
        Option<i64>,
        Option<String>,
        Option<String>,
        String,
        Option<String>,
    )> = sqlx::query_as(
        "SELECT id, app_id, status, command, source, exit_code, log, error_message, \
                created_at, finished_at \
         FROM runs WHERE id = ? AND org_id = ? AND app_id = ?",
    )
    .bind(run_id)
    .bind(org_id)
    .bind(app_id)
    .fetch_optional(pool)
    .await?;
    Ok(row.map(
        |(
            id,
            app_id,
            status,
            command,
            source,
            exit_code,
            log,
            error_message,
            created_at,
            finished_at,
        )| RunResponse {
            id,
            app_id,
            status,
            command,
            source,
            exit_code,
            log,
            error_message,
            created_at: sqlite_utc_to_rfc3339(&created_at),
            finished_at: finished_at.map(|t| sqlite_utc_to_rfc3339(&t)),
        },
    ))
}

pub async fn list_runs(
    pool: &SqlitePool,
    org_id: &str,
    app_id: &str,
    limit: i64,
) -> anyhow::Result<Vec<RunResponse>> {
    assert_app_owner(pool, org_id, app_id).await?;
    let rows: Vec<(
        String,
        String,
        String,
        String,
        String,
        Option<i64>,
        Option<String>,
        Option<String>,
        String,
        Option<String>,
    )> = sqlx::query_as(
        "SELECT id, app_id, status, command, source, exit_code, log, error_message, \
                created_at, finished_at \
         FROM runs WHERE org_id = ? AND app_id = ? \
         ORDER BY rowid DESC LIMIT ?",
    )
    .bind(org_id)
    .bind(app_id)
    .bind(limit)
    .fetch_all(pool)
    .await?;
    Ok(rows
        .into_iter()
        .map(
            |(
                id,
                app_id,
                status,
                command,
                source,
                exit_code,
                log,
                error_message,
                created_at,
                finished_at,
            )| RunResponse {
                id,
                app_id,
                status,
                command,
                source,
                exit_code,
                log,
                error_message,
                created_at: sqlite_utc_to_rfc3339(&created_at),
                finished_at: finished_at.map(|t| sqlite_utc_to_rfc3339(&t)),
            },
        )
        .collect())
}

pub async fn fail_interrupted_runs(pool: &SqlitePool) -> anyhow::Result<u64> {
    let msg = "run interrupted (control restarted)";
    let res = sqlx::query(
        "UPDATE runs SET status = 'failed', error_message = ?, finished_at = datetime('now') \
         WHERE status IN ('queued', 'running')",
    )
    .bind(msg)
    .execute(pool)
    .await?;
    Ok(res.rows_affected())
}

/// The app a run belongs to.
pub async fn run_app_id(pool: &SqlitePool, run_id: &str) -> anyhow::Result<Option<String>> {
    let row: Option<(String,)> = sqlx::query_as("SELECT app_id FROM runs WHERE id = ?")
        .bind(run_id)
        .fetch_optional(pool)
        .await?;
    Ok(row.map(|(a,)| a))
}

pub async fn deploy_app_id(pool: &SqlitePool, deploy_id: &str) -> anyhow::Result<Option<String>> {
    let row: Option<(String,)> = sqlx::query_as("SELECT app_id FROM deploys WHERE id = ?")
        .bind(deploy_id)
        .fetch_optional(pool)
        .await?;
    Ok(row.map(|(a,)| a))
}

pub async fn get_run_by_id(pool: &SqlitePool, run_id: &str) -> anyhow::Result<Option<RunResponse>> {
    let row: Option<(String, String)> =
        sqlx::query_as("SELECT org_id, app_id FROM runs WHERE id = ?")
            .bind(run_id)
            .fetch_optional(pool)
            .await?;
    match row {
        Some((org, app)) => get_run(pool, &org, &app, run_id).await,
        None => Ok(None),
    }
}

#[cfg(test)]
mod tests {
    use super::{
        clear_github_installation_by_id, connect_db, generate_app_env_key,
        get_org_github_installation, insert_deploy, migrate_db, normalize_hostname,
        set_org_github_installation, AppKind, InsertDeploy,
    };
    use base64::{engine::general_purpose::STANDARD, Engine};
    use uuid::Uuid;

    #[test]
    fn accepts_apex() {
        assert_eq!(normalize_hostname("Example.COM.").unwrap(), "example.com");
    }

    #[test]
    fn accepts_wildcard() {
        assert_eq!(
            normalize_hostname("*.Shop.Example.COM.").unwrap(),
            "*.shop.example.com"
        );
    }

    #[test]
    fn rejects_single_label() {
        assert!(normalize_hostname("localhost").is_err());
    }

    #[test]
    fn rejects_embedded_wildcard() {
        assert!(normalize_hostname("foo.*.example.com").is_err());
    }

    #[test]
    fn accepts_subdomain() {
        assert_eq!(
            normalize_hostname("WWW.Example.COM.").unwrap(),
            "www.example.com"
        );
    }

    #[test]
    fn app_environment_keys_are_random_32_byte_values() {
        let first = generate_app_env_key();
        let second = generate_app_env_key();
        assert_eq!(STANDARD.decode(&first).unwrap().len(), 32);
        assert_ne!(first, second);
    }

    #[tokio::test]
    async fn deleted_github_installation_clears_org_binding() {
        let dir = std::env::temp_dir().join(format!("lacho-control-github-{}", Uuid::new_v4()));
        let url = format!("sqlite:{}/control.db", dir.display());
        migrate_db(&url).await.unwrap();
        let pool = connect_db(&url).await.unwrap();
        sqlx::query("INSERT INTO orgs (id, name) VALUES ('org-1', 'Org')")
            .execute(&pool)
            .await
            .unwrap();
        set_org_github_installation(&pool, "org-1", Some(987654))
            .await
            .unwrap();

        assert_eq!(
            clear_github_installation_by_id(&pool, 987654)
                .await
                .unwrap(),
            1
        );
        assert_eq!(
            get_org_github_installation(&pool, "org-1").await.unwrap(),
            None
        );
        assert_eq!(
            clear_github_installation_by_id(&pool, 987654)
                .await
                .unwrap(),
            0
        );

        pool.close().await;
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn one_open_deploy_per_app() {
        use super::{create_app, create_org, mark_deploy_live};
        let dir = std::env::temp_dir().join(format!("lacho-control-one-deploy-{}", Uuid::new_v4()));
        let url = format!("sqlite:{}/control.db", dir.display());
        migrate_db(&url).await.unwrap();
        let pool = connect_db(&url).await.unwrap();
        let org = create_org(&pool, "acme").await.unwrap();
        create_app(
            &pool,
            &org.id,
            "todo",
            "Todo",
            &serde_json::json!({}),
            "todo.localhost",
            "http://todo.localhost/",
            AppKind::Guest,
        )
        .await
        .unwrap();
        create_app(
            &pool,
            &org.id,
            "other",
            "Other",
            &serde_json::json!({}),
            "other.localhost",
            "http://other.localhost/",
            AppKind::Guest,
        )
        .await
        .unwrap();

        let first = Uuid::new_v4().to_string();
        assert!(matches!(
            insert_deploy(&pool, &first, "todo", "github:acme/todo@main")
                .await
                .unwrap(),
            InsertDeploy::Created
        ));
        let second = Uuid::new_v4().to_string();
        match insert_deploy(&pool, &second, "todo", "github:acme/todo@main")
            .await
            .unwrap()
        {
            InsertDeploy::AlreadyOpen(open) => {
                assert_eq!(open.id, first);
                assert_eq!(open.status, "queued");
            }
            InsertDeploy::Created => panic!("second deploy for the same app must coalesce"),
        }
        let other = Uuid::new_v4().to_string();
        assert!(matches!(
            insert_deploy(&pool, &other, "other", "github:acme/other@main")
                .await
                .unwrap(),
            InsertDeploy::Created
        ));

        mark_deploy_live(&pool, &first, "todo", "/tmp/todo.wasm", None)
            .await
            .unwrap();
        let third = Uuid::new_v4().to_string();
        assert!(matches!(
            insert_deploy(&pool, &third, "todo", "github:acme/todo@main")
                .await
                .unwrap(),
            InsertDeploy::Created
        ));

        pool.close().await;
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn list_deploys_pages() {
        use super::{create_app, create_org, list_deploys, mark_deploy_live};
        let dir =
            std::env::temp_dir().join(format!("lacho-control-deploys-page-{}", Uuid::new_v4()));
        let url = format!("sqlite:{}/control.db", dir.display());
        migrate_db(&url).await.unwrap();
        let pool = connect_db(&url).await.unwrap();
        let org = create_org(&pool, "acme").await.unwrap();
        create_app(
            &pool,
            &org.id,
            "todo",
            "Todo",
            &serde_json::json!({}),
            "todo.localhost",
            "http://todo.localhost/",
            AppKind::Guest,
        )
        .await
        .unwrap();

        let mut ids = Vec::new();
        for i in 0..25 {
            let id = Uuid::new_v4().to_string();
            assert!(matches!(
                insert_deploy(&pool, &id, "todo", "github:acme/todo@main")
                    .await
                    .unwrap(),
                InsertDeploy::Created
            ));
            sqlx::query(
                "UPDATE deploys SET created_at = datetime('2026-01-01 00:00:00', ?) WHERE id = ?",
            )
            .bind(format!("+{i} seconds"))
            .bind(&id)
            .execute(&pool)
            .await
            .unwrap();
            mark_deploy_live(&pool, &id, "todo", "/tmp/todo.wasm", None)
                .await
                .unwrap();
            ids.push(id);
        }

        let first = list_deploys(&pool, "todo", 20, 0).await.unwrap();
        assert_eq!(first.total, 25);
        assert_eq!(first.limit, 20);
        assert_eq!(first.offset, 0);
        assert_eq!(first.deploys.len(), 20);
        assert_eq!(first.deploys[0].id, ids[24]);
        assert_eq!(first.deploys[19].id, ids[5]);

        let second = list_deploys(&pool, "todo", 20, 20).await.unwrap();
        assert_eq!(second.total, 25);
        assert_eq!(second.deploys.len(), 5);
        assert_eq!(second.deploys[0].id, ids[4]);
        assert_eq!(second.deploys[4].id, ids[0]);

        pool.close().await;
        std::fs::remove_dir_all(dir).unwrap();
    }
}
