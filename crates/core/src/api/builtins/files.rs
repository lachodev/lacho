use axum::routing::post;

use super::Plugin;

pub fn install(reg: &mut super::super::registrar::Registrar) {
    reg.id("files");
    reg.http(
        "deploys.upload",
        "POST",
        "/v1/apps/{app}/deploys/upload",
        "Deploy a .tar.gz of a Rust axum guest, a static site, or an index.html frontend (body is the archive). Node and other servers do not run.",
    );
    reg.mount(|router| {
        router.route(
            "/v1/apps/:app/deploys/upload",
            post(super::super::upload_deploy),
        )
    });
}

inventory::submit! {
    Plugin { install }
}
