//! Dashboard guest. The React SPA is the interface. This router is the
//! backend: it holds the session cookie and calls `/v1` with that bearer.

mod api;
mod bff;

use axum::extract::DefaultBodyLimit;
use axum::routing::{get, post};
use axum::Router;

fn router() -> Router {
    Router::new()
        .route("/api/session", get(bff::session))
        .route("/api/auth/magic-link", post(bff::magic_link))
        .route("/api/auth/verify", post(bff::verify))
        .route("/api/auth/logout", post(bff::logout))
        .route("/api/org", post(bff::switch_org))
        .route("/api/apps/:app/deploys/upload", post(bff::upload_deploy))
        .route("/api/v1/*path", axum::routing::any(bff::proxy))
        .layer(DefaultBodyLimit::max(64 * 1024 * 1024))
}

#[tokio::main]
async fn main() {
    let listener = tokio::net::TcpListener::bind("0.0.0.0:3000").await.unwrap();
    axum::serve(listener, router()).await.unwrap();
}
