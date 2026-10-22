use axum::routing::post;

use super::Plugin;

pub fn install(reg: &mut super::super::registrar::Registrar) {
    reg.id("github");
    reg.ops(super::super::ops::github::ops());
    reg.mount(|router| router.route("/hooks/github", post(super::super::github_hook)));
}

inventory::submit! {
    Plugin { install }
}
