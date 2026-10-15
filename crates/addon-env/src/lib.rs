//! Addon env injection for build (private addon-gw + deploy key) and runtime (loopback).
//!
//! User-set `DATABASE_URL` / `REDIS_URL` / `MIGRATE_DATABASE_URL` always win (`or_insert` only).

use std::collections::HashMap;

/// Minimal addon reference (host/control map their `AddonSpec` to this).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AddonRef {
    pub kind: String,
}

impl AddonRef {
    pub fn new(kind: impl Into<String>) -> Self {
        Self { kind: kind.into() }
    }
}

/// First `sqlite` or `postgres` in policy order owns `DATABASE_URL`.
pub fn primary_sql_kind(addons: &[AddonRef]) -> Option<&str> {
    for a in addons {
        if a.kind == "sqlite" || a.kind == "postgres" {
            return Some(a.kind.as_str());
        }
    }
    None
}

pub fn has_addon_kind(addons: &[AddonRef], kind: &str) -> bool {
    addons.iter().any(|a| a.kind == kind)
}

/// Loopback libsql URL for in-guest `@libsql/client` / Prisma libsql adapter.
pub const RUNTIME_SQLITE_DATABASE_URL: &str = "http://127.0.0.1/lacho/sqlite";

#[derive(Debug, Clone)]
pub struct BuildEnvCtx {
    pub app_id: String,
    pub deploy_key: String,
    /// Private addon-gw libsql HTTP base (no trailing slash), e.g. `http://127.0.0.1:55433`.
    pub sqlite_http_base: String,
    pub postgres_host: String,
    pub postgres_port: u16,
}

/// Inject migrate URLs for the build subprocess. Skips keys the user already set.
pub fn inject_build_env(env: &mut HashMap<String, String>, addons: &[AddonRef], ctx: &BuildEnvCtx) {
    if !env.contains_key("DATABASE_URL") {
        if let Some(kind) = primary_sql_kind(addons) {
            match kind {
                "postgres" if has_addon_kind(addons, "postgres") => {
                    // Addon-gw rejects SSLRequest with `N`; clients need sslmode=disable.
                    let url = format!(
                        "postgres://{}:{}@{}:{}/postgres?sslmode=disable",
                        ctx.app_id, ctx.deploy_key, ctx.postgres_host, ctx.postgres_port
                    );
                    env.insert("DATABASE_URL".into(), url);
                }
                "sqlite" if has_addon_kind(addons, "sqlite") => {
                    let base = ctx.sqlite_http_base.trim_end_matches('/');
                    let url = format!(
                        "{base}/v1/apps/{}/sqlite?authToken={}",
                        ctx.app_id, ctx.deploy_key
                    );
                    env.insert("DATABASE_URL".into(), url);
                }
                _ => {}
            }
        }
    }
    if has_addon_kind(addons, "valkey") {
        // Loopback URL for build env checks. Guest Valkey is this same URL at run.
        env.entry("REDIS_URL".into())
            .or_insert_with(|| "redis://127.0.0.1:6379".into());
    }
    // Formbricks turbo `db:migrate:deploy` lists MIGRATE_DATABASE_URL in
    // globalEnv (not DATABASE_URL), so turbo strips DATABASE_URL from that task.
    if has_addon_kind(addons, "postgres") {
        if let Some(url) = env.get("DATABASE_URL").cloned() {
            env.entry("MIGRATE_DATABASE_URL".into()).or_insert(url);
        }
    }
}

/// Inject loopback env for guest cold wake. Skips when user already set values.
pub fn inject_runtime_env(env: &mut HashMap<String, String>, addons: &[AddonRef]) {
    let user_db = env.contains_key("DATABASE_URL");

    if !user_db {
        if let Some(kind) = primary_sql_kind(addons) {
            match kind {
                "postgres" if has_addon_kind(addons, "postgres") => {
                    env.entry("DATABASE_URL".into())
                        .or_insert_with(|| "postgres://postgres@127.0.0.1:5432/postgres".into());
                    env.entry("PGHOST".into())
                        .or_insert_with(|| "127.0.0.1".into());
                    env.entry("PGPORT".into())
                        .or_insert_with(|| "5432".into());
                    env.entry("PGUSER".into())
                        .or_insert_with(|| "postgres".into());
                    env.entry("PGDATABASE".into())
                        .or_insert_with(|| "postgres".into());
                    env.entry("PGSSLMODE".into())
                        .or_insert_with(|| "disable".into());
                    env.entry("LACHO_POSTGRES".into())
                        .or_insert_with(|| "1".into());
                }
                "sqlite" if has_addon_kind(addons, "sqlite") => {
                    env.entry("LACHO_SQLITE".into())
                        .or_insert_with(|| "1".into());
                    env.entry("DATABASE_URL".into())
                        .or_insert_with(|| RUNTIME_SQLITE_DATABASE_URL.into());
                }
                _ => {}
            }
        }
    } else if has_addon_kind(addons, "postgres") {
        // User BYO URL — still set LACHO_POSTGRES when addon attached so net shim
        // can route loopback postgres:// URLs if the app uses them alongside BYO.
        env.entry("LACHO_POSTGRES".into())
            .or_insert_with(|| "1".into());
    }

    if has_addon_kind(addons, "valkey") {
        env.entry("LACHO_VALKEY".into())
            .or_insert_with(|| "1".into());
        env.entry("REDIS_URL".into())
            .or_insert_with(|| "redis://127.0.0.1:6379".into());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn addons(kinds: &[&str]) -> Vec<AddonRef> {
        kinds.iter().map(|k| AddonRef::new(*k)).collect()
    }

    fn ctx() -> BuildEnvCtx {
        BuildEnvCtx {
            app_id: "myapp".into(),
            deploy_key: "lacho_sk_test".into(),
            sqlite_http_base: "http://127.0.0.1:55433".into(),
            postgres_host: "127.0.0.1".into(),
            postgres_port: 55432,
        }
    }

    #[test]
    fn primary_sql_first_wins() {
        assert_eq!(
            primary_sql_kind(&addons(&["valkey", "sqlite", "postgres"])),
            Some("sqlite")
        );
        assert_eq!(
            primary_sql_kind(&addons(&["postgres", "sqlite"])),
            Some("postgres")
        );
    }

    #[test]
    fn build_inject_postgres_wire_url() {
        let mut env = HashMap::new();
        inject_build_env(&mut env, &addons(&["postgres"]), &ctx());
        assert_eq!(
            env.get("DATABASE_URL").map(String::as_str),
            Some("postgres://myapp:lacho_sk_test@127.0.0.1:55432/postgres?sslmode=disable")
        );
        assert_eq!(
            env.get("MIGRATE_DATABASE_URL").map(String::as_str),
            env.get("DATABASE_URL").map(String::as_str)
        );
    }

    #[test]
    fn build_inject_sqlite_http_url() {
        let mut env = HashMap::new();
        let mut c = ctx();
        c.app_id = "todo".into();
        c.deploy_key = "lacho_sk_x".into();
        inject_build_env(&mut env, &addons(&["sqlite"]), &c);
        assert_eq!(
            env.get("DATABASE_URL").map(String::as_str),
            Some("http://127.0.0.1:55433/v1/apps/todo/sqlite?authToken=lacho_sk_x")
        );
        assert!(!env.contains_key("MIGRATE_DATABASE_URL"));
    }

    #[test]
    fn build_inject_docker_advertise_host() {
        let mut env = HashMap::new();
        inject_build_env(
            &mut env,
            &addons(&["postgres"]),
            &BuildEnvCtx {
                app_id: "myapp".into(),
                deploy_key: "k".into(),
                sqlite_http_base: "http://host.docker.internal:55433".into(),
                postgres_host: "host.docker.internal".into(),
                postgres_port: 5432,
            },
        );
        assert_eq!(
            env.get("DATABASE_URL").map(String::as_str),
            Some("postgres://myapp:k@host.docker.internal:5432/postgres?sslmode=disable")
        );
    }

    #[test]
    fn build_leaves_user_database_url_alone() {
        let mut env = HashMap::from([(
            "DATABASE_URL".into(),
            "postgres://external/db?schema=public".into(),
        )]);
        inject_build_env(&mut env, &addons(&["postgres"]), &ctx());
        assert_eq!(
            env.get("DATABASE_URL").map(String::as_str),
            Some("postgres://external/db?schema=public")
        );
        assert_eq!(
            env.get("MIGRATE_DATABASE_URL").map(String::as_str),
            Some("postgres://external/db?schema=public")
        );
    }

    #[test]
    fn runtime_inject_sqlite_loopback() {
        let mut env = HashMap::new();
        inject_runtime_env(&mut env, &addons(&["sqlite"]));
        assert_eq!(env.get("LACHO_SQLITE").map(String::as_str), Some("1"));
        assert_eq!(
            env.get("DATABASE_URL").map(String::as_str),
            Some(RUNTIME_SQLITE_DATABASE_URL)
        );
    }

    #[test]
    fn runtime_inject_postgres_loopback() {
        let mut env = HashMap::new();
        inject_runtime_env(&mut env, &addons(&["postgres"]));
        assert_eq!(env.get("LACHO_POSTGRES").map(String::as_str), Some("1"));
        assert_eq!(
            env.get("DATABASE_URL").map(String::as_str),
            Some("postgres://postgres@127.0.0.1:5432/postgres")
        );
    }

    #[test]
    fn runtime_user_database_url_not_overwritten() {
        let mut env = HashMap::from([("DATABASE_URL".into(), "postgres://byo/db".into())]);
        inject_runtime_env(&mut env, &addons(&["postgres"]));
        assert_eq!(env.get("DATABASE_URL").unwrap(), "postgres://byo/db");
    }

    #[test]
    fn build_inject_valkey_redis_url() {
        let mut env = HashMap::new();
        inject_build_env(&mut env, &addons(&["valkey"]), &ctx());
        assert_eq!(
            env.get("REDIS_URL").map(String::as_str),
            Some("redis://127.0.0.1:6379")
        );
        assert!(!env.contains_key("DATABASE_URL"));
    }

    #[test]
    fn build_inject_valkey_alongside_user_database_url() {
        let mut env = HashMap::from([("DATABASE_URL".into(), "postgres://byo/db".into())]);
        inject_build_env(&mut env, &addons(&["postgres", "valkey"]), &ctx());
        assert_eq!(env.get("DATABASE_URL").unwrap(), "postgres://byo/db");
        assert_eq!(
            env.get("REDIS_URL").map(String::as_str),
            Some("redis://127.0.0.1:6379")
        );
    }

    #[test]
    fn build_leaves_user_redis_url_alone() {
        let mut env = HashMap::from([("REDIS_URL".into(), "redis://external:6379".into())]);
        inject_build_env(&mut env, &addons(&["valkey"]), &ctx());
        assert_eq!(env.get("REDIS_URL").unwrap(), "redis://external:6379");
    }

    #[test]
    fn runtime_inject_valkey_redis_url() {
        let mut env = HashMap::new();
        inject_runtime_env(&mut env, &addons(&["valkey"]));
        assert_eq!(env.get("LACHO_VALKEY").map(String::as_str), Some("1"));
        assert_eq!(
            env.get("REDIS_URL").map(String::as_str),
            Some("redis://127.0.0.1:6379")
        );
    }
}
