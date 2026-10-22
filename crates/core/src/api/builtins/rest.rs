use axum::routing::get;

use super::Plugin;

pub fn install(reg: &mut super::super::registrar::Registrar) {
    reg.id("rest");
    reg.ops(super::super::ops::rest());
    reg.http(
        "jobs.events",
        "GET",
        "/v1/jobs/{job}/events",
        "Server-sent events for a deploy or run until it finishes.",
    );
    reg.http(
        "logs.stream",
        "GET",
        "/v1/apps/{app}/logs/stream",
        "Server-sent events of new app log lines.",
    );
    reg.mount(|router| {
        router
            .route("/v1/jobs/:job/events", get(super::super::job_events))
            .route("/v1/apps/:app/logs/stream", get(super::super::log_stream))
    });
}

inventory::submit! {
    Plugin { install }
}
