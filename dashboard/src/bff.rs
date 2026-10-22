//! Session boundary between the browser and `/v1`.
//!
//! The platform accepts the session cookie on reads only. This guest sends
//! the bearer on every call, and the browser only ever sees the cookie.

use axum::body::Bytes;
use axum::extract::{Path, Request};
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde::Deserialize;
use serde_json::{json, Value};

use crate::api::{self, Session};

fn session_from(headers: &HeaderMap) -> Session {
    api::session(headers)
}

fn json_error(status: u16, message: &str) -> Response {
    let code = StatusCode::from_u16(status).unwrap_or(StatusCode::BAD_GATEWAY);
    (code, Json(json!({ "error": { "message": message } }))).into_response()
}

fn with_cookie(mut response: Response, cookie: String) -> Response {
    if let Ok(value) = header::HeaderValue::from_str(&cookie) {
        response.headers_mut().append(header::SET_COOKIE, value);
    }
    response
}

pub async fn session(headers: HeaderMap) -> Response {
    let s = session_from(&headers);
    let status = s.get("/v1/status").await.unwrap_or(json!({}));
    let setup_needed = status["setup_needed"].as_bool().unwrap_or(false);
    if s.token.is_none() {
        return Json(json!({ "authenticated": false, "setup_needed": setup_needed }))
            .into_response();
    }
    match s.get("/v1/me").await {
        Ok(me) => Json(json!({
            "authenticated": true,
            "setup_needed": setup_needed,
            "org_id": s.org,
            "me": me,
        }))
        .into_response(),
        Err(e) if e.status == 401 => {
            Json(json!({ "authenticated": false, "setup_needed": setup_needed })).into_response()
        }
        Err(e) => json_error(e.status, &e.message),
    }
}

#[derive(Deserialize)]
pub struct MagicLinkForm {
    email: String,
    #[serde(default)]
    name: String,
    #[serde(default)]
    signup: bool,
}

pub async fn magic_link(headers: HeaderMap, Json(f): Json<MagicLinkForm>) -> Response {
    let s = session_from(&headers);
    let mut body = json!({ "email": f.email.trim(), "signup": f.signup, "origin": s.origin });
    if !f.name.trim().is_empty() {
        body["name"] = json!(f.name.trim());
    }
    match s.send("POST", "/v1/auth/magic-link", body).await {
        Ok(v) => Json(v).into_response(),
        Err(e) => json_error(e.status, &e.message),
    }
}

#[derive(Deserialize)]
pub struct VerifyForm {
    token: String,
}

pub async fn verify(headers: HeaderMap, Json(f): Json<VerifyForm>) -> Response {
    let s = session_from(&headers);
    match s
        .send(
            "POST",
            "/v1/auth/magic-link/verify",
            json!({ "token": f.token }),
        )
        .await
    {
        Ok(v) => {
            let token = v["token"].as_str().unwrap_or("").to_string();
            let cookie = api::set_cookie("lacho_session", &token, 30 * 86400);
            with_cookie(Json(v).into_response(), cookie)
        }
        Err(e) => json_error(e.status, &e.message),
    }
}

pub async fn logout(headers: HeaderMap) -> Response {
    let s = session_from(&headers);
    if s.token.is_some() {
        let _ = s.send("POST", "/v1/auth/logout", json!({})).await;
    }
    let response = with_cookie(
        Json(json!({ "ok": true })).into_response(),
        api::clear_cookie("lacho_session"),
    );
    with_cookie(response, api::clear_cookie("lacho_org"))
}

#[derive(Deserialize)]
pub struct OrgForm {
    org: String,
}

pub async fn switch_org(Json(f): Json<OrgForm>) -> Response {
    let org = f.org.trim();
    let cookie = if org.is_empty() {
        api::clear_cookie("lacho_org")
    } else {
        api::set_cookie("lacho_org", org, 30 * 86400)
    };
    (
        StatusCode::OK,
        [(header::SET_COOKIE, cookie)],
        Json(json!({ "ok": true })),
    )
        .into_response()
}

/// Project archive for an app that has no repository. The browser posts the
/// bytes here; this guest adds the session bearer and calls `/v1`.
pub async fn upload_deploy(Path(app): Path<String>, headers: HeaderMap, body: Bytes) -> Response {
    if !app
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
        || app.is_empty()
    {
        return json_error(400, "invalid app id");
    }
    if body.is_empty() {
        return json_error(400, "the body must be a .tar.gz archive");
    }
    let s = session_from(&headers);
    if s.token.is_none() {
        return json_error(401, "sign in first");
    }
    match s
        .post_bytes(
            &format!("/v1/apps/{app}/deploys/upload"),
            "application/gzip",
            body.to_vec(),
        )
        .await
    {
        Ok(v) => Json(v).into_response(),
        Err(e) => json_error(e.status, &e.message),
    }
}

pub async fn proxy(headers: HeaderMap, req: Request) -> Response {
    let s = session_from(&headers);
    let uri = req.uri().clone();
    let method = req.method().clone();
    let path = uri.path().trim_start_matches("/api");
    let query = uri.query().map(|q| format!("?{q}")).unwrap_or_default();
    let target = format!("{path}{query}");
    if s.token.is_none() && !(method == axum::http::Method::GET && path == "/v1/status") {
        return json_error(401, "sign in first");
    }
    let bytes = axum::body::to_bytes(req.into_body(), 2 << 20)
        .await
        .unwrap_or_else(|_| Bytes::new());
    let result = if method == axum::http::Method::GET
        || (method == axum::http::Method::DELETE && bytes.is_empty())
    {
        if method == axum::http::Method::DELETE {
            s.delete(&target).await
        } else {
            s.get(&target).await
        }
    } else {
        let body = if bytes.is_empty() {
            json!({})
        } else {
            serde_json::from_slice(&bytes).unwrap_or(Value::Null)
        };
        s.send(method.as_str(), &target, body).await
    };
    match result {
        Ok(v) => Json(v).into_response(),
        Err(e) => json_error(e.status, &e.message),
    }
}
