//! Dashboard guest. The React SPA is the interface. This router is the
//! backend: it holds the session cookie and calls `/v1` with that bearer.

mod api;
mod bff;

use axum::routing::{get, post};
use axum::Router;

fn router() -> Router {
    Router::new()
        .route("/api/session", get(bff::session))
        .route("/api/auth/magic-link", post(bff::magic_link))
        .route("/api/auth/verify", post(bff::verify))
        .route("/api/auth/logout", post(bff::logout))
        .route("/api/org", post(bff::switch_org))
        .route("/api/v1/*path", axum::routing::any(bff::proxy))
}

lacho_sdk::app!(router);
