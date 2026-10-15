//! Org and app usage limits stored in the state DB. The runtime enforces them.

use lacho_runtime::UsageLimits;
use serde::Serialize;
use sqlx::SqlitePool;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Scope {
    Org,
    App,
}

impl Scope {
    fn as_str(self) -> &'static str {
        match self {
            Scope::Org => "org",
            Scope::App => "app",
        }
    }
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct StoredLimits {
    pub limits: UsageLimits,
    /// Only the operator or a plugin may change locked limits.
    pub locked: bool,
}

pub async fn get(pool: &SqlitePool, scope: Scope, id: &str) -> anyhow::Result<StoredLimits> {
    let row: Option<(String, i64)> =
        sqlx::query_as("SELECT limits_json, locked FROM limits WHERE scope = ? AND scope_id = ?")
            .bind(scope.as_str())
            .bind(id)
            .fetch_optional(pool)
            .await?;
    match row {
        Some((json, locked)) => Ok(StoredLimits {
            limits: serde_json::from_str(&json)?,
            locked: locked != 0,
        }),
        None => Ok(StoredLimits::default()),
    }
}

pub async fn list(pool: &SqlitePool, scope: Scope) -> anyhow::Result<Vec<(String, StoredLimits)>> {
    let rows: Vec<(String, String, i64)> =
        sqlx::query_as("SELECT scope_id, limits_json, locked FROM limits WHERE scope = ?")
            .bind(scope.as_str())
            .fetch_all(pool)
            .await?;
    rows.into_iter()
        .map(|(id, json, locked)| {
            Ok((
                id,
                StoredLimits {
                    limits: serde_json::from_str(&json)?,
                    locked: locked != 0,
                },
            ))
        })
        .collect()
}

/// `locked: None` keeps the current lock.
pub async fn put(
    pool: &SqlitePool,
    scope: Scope,
    id: &str,
    limits: &UsageLimits,
    locked: Option<bool>,
) -> anyhow::Result<StoredLimits> {
    let json = serde_json::to_string(limits)?;
    sqlx::query(
        "INSERT INTO limits (scope, scope_id, limits_json, locked) VALUES (?, ?, ?, ?) \
         ON CONFLICT(scope, scope_id) DO UPDATE SET limits_json = excluded.limits_json, \
         locked = COALESCE(?, limits.locked), updated_at = datetime('now')",
    )
    .bind(scope.as_str())
    .bind(id)
    .bind(&json)
    .bind(locked.unwrap_or(false) as i64)
    .bind(locked.map(|l| l as i64))
    .execute(pool)
    .await?;
    get(pool, scope, id).await
}

pub async fn delete(pool: &SqlitePool, scope: Scope, id: &str) -> anyhow::Result<()> {
    sqlx::query("DELETE FROM limits WHERE scope = ? AND scope_id = ?")
        .bind(scope.as_str())
        .bind(id)
        .execute(pool)
        .await?;
    Ok(())
}
