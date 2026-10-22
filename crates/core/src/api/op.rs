//! An operation is one thing a caller can do. HTTP routes, MCP tools and the
//! published schema are all generated from the same list.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use axum::http::{Method, StatusCode};
use schemars::JsonSchema;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::{json, Value};

use crate::accounts::{self, ApiKey, Role, User};
use crate::db::{self, AppResponse, OrgResponse};
use crate::Core;

pub type BoxFut<T> = Pin<Box<dyn Future<Output = T> + Send>>;
pub type Handler = Arc<dyn Fn(Ctx, Value) -> BoxFut<Result<Reply, ApiError>> + Send + Sync>;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Access {
    /// No credentials needed.
    Public,
    /// Any valid credential; the handler checks what it touches.
    Caller,
}

#[derive(Clone)]
pub struct Op {
    pub name: &'static str,
    pub method: Method,
    /// `{param}` segments become input fields.
    pub path: &'static str,
    pub summary: &'static str,
    pub access: Access,
    pub input_schema: Value,
    pub handler: Handler,
}

impl Op {
    pub fn public(mut self) -> Self {
        self.access = Access::Public;
        self
    }

    pub fn tool_name(&self) -> String {
        self.name.replace('.', "_")
    }

    pub fn path_params(&self) -> Vec<&'static str> {
        self.path
            .split('/')
            .filter_map(|s| s.strip_prefix('{').and_then(|s| s.strip_suffix('}')))
            .collect()
    }

    pub fn describe(&self) -> Value {
        json!({
            "name": self.name,
            "method": self.method.as_str(),
            "path": self.path,
            "summary": self.summary,
            "public": self.access == Access::Public,
            "input": self.input_schema,
        })
    }
}

pub fn op<I, F, Fut>(
    name: &'static str,
    method: Method,
    path: &'static str,
    summary: &'static str,
    f: F,
) -> Op
where
    I: DeserializeOwned + JsonSchema + Send + 'static,
    F: Fn(Ctx, I) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = Result<Reply, ApiError>> + Send + 'static,
{
    let mut schema = serde_json::to_value(schemars::schema_for!(I)).unwrap_or_else(|_| json!({}));
    if let Some(obj) = schema.as_object_mut() {
        obj.remove("$schema");
        obj.remove("title");
        obj.entry("type").or_insert_with(|| json!("object"));
        obj.entry("properties").or_insert_with(|| json!({}));
    }
    let f = Arc::new(f);
    Op {
        name,
        method,
        path,
        summary,
        access: Access::Caller,
        input_schema: schema,
        handler: Arc::new(move |ctx, args| {
            let f = f.clone();
            Box::pin(async move {
                let input: I = serde_json::from_value(args)
                    .map_err(|e| ApiError::bad_request(format!("invalid input: {e}")))?;
                f(ctx, input).await
            })
        }),
    }
}

/// Input for operations that take nothing.
#[derive(Deserialize, JsonSchema, Default)]
pub struct NoInput {}

// ----------------------------------------------------------------------
// Replies and errors
// ----------------------------------------------------------------------

#[derive(Debug)]
pub struct Reply {
    pub status: StatusCode,
    pub body: Value,
}

impl Reply {
    pub fn ok(body: impl Serialize) -> Result<Self, ApiError> {
        Self::with(StatusCode::OK, body)
    }

    pub fn created(body: impl Serialize) -> Result<Self, ApiError> {
        Self::with(StatusCode::CREATED, body)
    }

    pub fn accepted(body: impl Serialize) -> Result<Self, ApiError> {
        Self::with(StatusCode::ACCEPTED, body)
    }

    pub fn done() -> Result<Self, ApiError> {
        Ok(Reply {
            status: StatusCode::NO_CONTENT,
            body: Value::Null,
        })
    }

    pub fn list<T: Serialize>(items: impl IntoIterator<Item = T>) -> Result<Self, ApiError> {
        let items: Vec<T> = items.into_iter().collect();
        Self::ok(json!({ "items": items, "next_cursor": null }))
    }

    pub fn with(status: StatusCode, body: impl Serialize) -> Result<Self, ApiError> {
        Ok(Reply {
            status,
            body: serde_json::to_value(body).map_err(|e| ApiError::internal(e.into()))?,
        })
    }
}

#[derive(Debug)]
pub struct ApiError {
    pub status: StatusCode,
    pub code: &'static str,
    pub message: String,
    pub details: Option<Value>,
}

impl ApiError {
    pub fn new(status: StatusCode, code: &'static str, message: impl Into<String>) -> Self {
        Self {
            status,
            code,
            message: message.into(),
            details: None,
        }
    }

    pub fn details(mut self, details: Value) -> Self {
        self.details = Some(details);
        self
    }

    pub fn bad_request(m: impl Into<String>) -> Self {
        Self::new(StatusCode::BAD_REQUEST, "invalid", m)
    }

    pub fn unauthorized(m: impl Into<String>) -> Self {
        Self::new(StatusCode::UNAUTHORIZED, "unauthorized", m)
    }

    pub fn forbidden(m: impl Into<String>) -> Self {
        Self::new(StatusCode::FORBIDDEN, "forbidden", m)
    }

    pub fn not_found(what: &str) -> Self {
        Self::new(
            StatusCode::NOT_FOUND,
            "not_found",
            format!("{what} not found"),
        )
    }

    pub fn conflict(m: impl Into<String>) -> Self {
        Self::new(StatusCode::CONFLICT, "conflict", m)
    }

    pub fn unavailable(m: impl Into<String>) -> Self {
        Self::new(StatusCode::SERVICE_UNAVAILABLE, "unavailable", m)
    }

    pub fn upstream(m: impl Into<String>) -> Self {
        Self::new(StatusCode::BAD_GATEWAY, "upstream", m)
    }

    pub fn internal(e: anyhow::Error) -> Self {
        tracing::error!("{e:#}");
        Self::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal",
            format!("{e:#}"),
        )
    }

    pub fn body(&self) -> Value {
        let mut err = json!({ "code": self.code, "message": self.message });
        if let Some(d) = &self.details {
            err["details"] = d.clone();
        }
        json!({ "error": err })
    }
}

impl From<anyhow::Error> for ApiError {
    fn from(e: anyhow::Error) -> Self {
        Self::internal(e)
    }
}

impl From<sqlx::Error> for ApiError {
    fn from(e: sqlx::Error) -> Self {
        Self::internal(e.into())
    }
}

/// `anyhow` errors from validation-heavy DB helpers surface as 400s.
pub fn invalid(e: anyhow::Error) -> ApiError {
    ApiError::bad_request(format!("{e:#}"))
}

// ----------------------------------------------------------------------
// Callers
// ----------------------------------------------------------------------

#[derive(Clone, Debug)]
pub enum Caller {
    Anonymous,
    /// The operator's platform key from `lacho.toml`.
    Platform,
    User {
        user: User,
        session_id: String,
    },
    Key(ApiKey),
}

impl Caller {
    pub async fn resolve(core: &Core, token: Option<&str>) -> Result<Caller, ApiError> {
        let Some(token) = token.map(str::trim).filter(|t| !t.is_empty()) else {
            return Ok(Caller::Anonymous);
        };
        let platform_key = core.platform_key();
        let platform = platform_key.trim();
        if platform.len() >= 16 && crate::auth::constant_time_eq(token, platform) {
            return Ok(Caller::Platform);
        }
        if token.starts_with(crate::auth::SESSION_PREFIX) {
            if let Some((user, session_id)) = accounts::session_user(&core.db, token).await? {
                return Ok(Caller::User { user, session_id });
            }
        } else if let Some(key) = accounts::key_for_token(&core.db, token).await? {
            return Ok(Caller::Key(key));
        }
        Err(ApiError::unauthorized("invalid or expired credentials"))
    }

    pub fn kind(&self) -> &'static str {
        match self {
            Caller::Anonymous => "anonymous",
            Caller::Platform => "platform",
            Caller::User { .. } => "user",
            Caller::Key(_) => "key",
        }
    }
}

#[derive(Clone, Debug, Default)]
pub struct Client {
    pub user_agent: Option<String>,
    pub ip: Option<String>,
}

#[derive(Clone)]
pub struct Ctx {
    pub core: Core,
    pub caller: Caller,
    pub client: Client,
}

/// What the caller may do in one org.
pub struct OrgAccess {
    pub org: OrgResponse,
    /// The caller's role when it is a user.
    pub role: Option<Role>,
}

impl Ctx {
    pub fn authenticated(&self) -> Result<(), ApiError> {
        match self.caller {
            Caller::Anonymous => Err(ApiError::unauthorized("sign in or pass an API key")),
            _ => Ok(()),
        }
    }

    pub fn user(&self) -> Result<&User, ApiError> {
        match &self.caller {
            Caller::User { user, .. } => Ok(user),
            Caller::Anonymous => Err(ApiError::unauthorized("sign in first")),
            _ => Err(ApiError::forbidden("only a signed-in user can do this")),
        }
    }

    pub fn is_platform(&self) -> bool {
        matches!(self.caller, Caller::Platform)
    }

    /// Whether the caller holds `scope` in `org_id` (and, for app keys, `app_id`).
    /// Unknown orgs and orgs the caller cannot see are both "not found".
    async fn check(
        &self,
        org_id: &str,
        app_id: Option<&str>,
        scope: &str,
    ) -> Result<Option<Role>, ApiError> {
        match &self.caller {
            Caller::Anonymous => Err(ApiError::unauthorized("sign in or pass an API key")),
            Caller::Platform => Ok(None),
            Caller::User { user, .. } => {
                let role = accounts::role_in(&self.core.db, org_id, &user.id)
                    .await?
                    .ok_or_else(|| {
                        ApiError::not_found(if app_id.is_some() { "app" } else { "org" })
                    })?;
                if !role.grants(scope) {
                    return Err(ApiError::forbidden(format!(
                        "your role ({role}) does not allow `{scope}`"
                    )));
                }
                Ok(Some(role))
            }
            Caller::Key(key) => {
                if key.org_id != org_id {
                    return Err(ApiError::not_found(if app_id.is_some() {
                        "app"
                    } else {
                        "org"
                    }));
                }
                if let Some(limited) = &key.app_id {
                    match app_id {
                        Some(a) if a == limited => {}
                        Some(_) => return Err(ApiError::not_found("app")),
                        None => {
                            return Err(ApiError::forbidden(format!(
                                "this key is limited to app `{limited}`"
                            )))
                        }
                    }
                }
                if !accounts::scopes::grants(&key.scopes, scope) {
                    return Err(ApiError::forbidden(format!(
                        "this key lacks the `{scope}` scope"
                    )));
                }
                Ok(None)
            }
        }
    }

    /// Whether the caller holds `scope` without failing.
    pub async fn can(&self, org_id: &str, app_id: Option<&str>, scope: &str) -> bool {
        self.check(org_id, app_id, scope).await.is_ok()
    }

    pub async fn org(&self, org_id: &str, scope: &str) -> Result<OrgAccess, ApiError> {
        let role = self.check(org_id, None, scope).await?;
        let org = db::get_org(&self.core.db, org_id)
            .await
            .map_err(|_| ApiError::not_found("org"))?;
        Ok(OrgAccess { org, role })
    }

    pub async fn app(&self, app_id: &str, scope: &str) -> Result<AppResponse, ApiError> {
        if matches!(self.caller, Caller::Anonymous) {
            return Err(ApiError::unauthorized("sign in or pass an API key"));
        }
        let org_id = db::org_id_for_app(&self.core.db, app_id)
            .await?
            .ok_or_else(|| ApiError::not_found("app"))?;
        self.check(&org_id, Some(app_id), scope).await?;
        Ok(db::get_app(&self.core.db, &org_id, app_id, &self.core.config).await?)
    }

    /// Scopes the caller could hand to a new key in `org_id`. `*` only when it holds everything.
    pub async fn grantable(&self, org_id: &str, requested: &[String]) -> Result<(), ApiError> {
        for scope in requested {
            if !accounts::scopes::is_known(scope) {
                return Err(ApiError::bad_request(format!("unknown scope `{scope}`")));
            }
            let held = if scope == accounts::scopes::ALL {
                match &self.caller {
                    Caller::Platform => true,
                    Caller::User { user, .. } => {
                        accounts::role_in(&self.core.db, org_id, &user.id).await?
                            == Some(Role::Owner)
                    }
                    Caller::Key(k) => k.app_id.is_none() && k.scopes.iter().any(|s| s == "*"),
                    Caller::Anonymous => false,
                }
            } else {
                self.can(org_id, None, scope).await
            };
            if !held {
                return Err(ApiError::forbidden(format!("you cannot grant `{scope}`")));
            }
        }
        Ok(())
    }
}

// ----------------------------------------------------------------------
// Lenient scalars: path and query values arrive as strings.
// ----------------------------------------------------------------------

pub mod lenient {
    use super::*;

    #[derive(Deserialize)]
    #[serde(untagged)]
    enum NumOrStr {
        N(i64),
        S(String),
    }

    #[derive(Deserialize)]
    #[serde(untagged)]
    enum BoolOrStr {
        B(bool),
        S(String),
    }

    pub fn opt_i64<'de, D: Deserializer<'de>>(d: D) -> Result<Option<i64>, D::Error> {
        match Option::<NumOrStr>::deserialize(d)? {
            None => Ok(None),
            Some(NumOrStr::N(n)) => Ok(Some(n)),
            Some(NumOrStr::S(s)) if s.trim().is_empty() => Ok(None),
            Some(NumOrStr::S(s)) => s.trim().parse().map(Some).map_err(serde::de::Error::custom),
        }
    }

    pub fn bool<'de, D: Deserializer<'de>>(d: D) -> Result<bool, D::Error> {
        match Option::<BoolOrStr>::deserialize(d)? {
            None => Ok(false),
            Some(BoolOrStr::B(b)) => Ok(b),
            Some(BoolOrStr::S(s)) => match s.trim() {
                "" | "0" | "false" | "no" => Ok(false),
                "1" | "true" | "yes" => Ok(true),
                other => Err(serde::de::Error::custom(format!(
                    "expected a boolean, got {other:?}"
                ))),
            },
        }
    }
}

/// Opaque offset cursor for list endpoints.
pub fn page(
    limit: Option<i64>,
    cursor: Option<&str>,
    default: i64,
    max: i64,
) -> Result<(i64, i64), ApiError> {
    let limit = limit.unwrap_or(default).clamp(1, max);
    let offset = match cursor.map(str::trim).filter(|c| !c.is_empty()) {
        None => 0,
        Some(c) => c
            .parse::<i64>()
            .ok()
            .filter(|n| *n >= 0)
            .ok_or_else(|| ApiError::bad_request("invalid cursor"))?,
    };
    Ok((limit, offset))
}
