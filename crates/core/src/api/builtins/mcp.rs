use axum::routing::post;

use super::Plugin;

pub fn install(reg: &mut super::super::registrar::Registrar) {
    reg.id("mcp");
    reg.http(
        "mcp",
        "POST",
        "/v1/mcp",
        "Model Context Protocol endpoint exposing every operation as a tool.",
    );
    reg.mount(|router| router.route("/v1/mcp", post(super::super::mcp_handler)));
}

inventory::submit! {
    Plugin { install }
}
