use anyhow::{Context, Result};
use lacho_core::Core;
use lacho_runtime::Runtime;
use tokio::net::TcpListener;
use tokio::sync::watch;

use crate::settings::Settings;

pub async fn serve(mut s: Settings) -> Result<()> {
    std::fs::create_dir_all(&s.core.data_dir)
        .with_context(|| format!("create {}", s.core.data_dir.display()))?;
    if s.ensure_platform_key()?.is_some() {
        tracing::info!(
            "platform key written to {}",
            s.core.data_dir.join("platform.key").display()
        );
    }
    lacho_core::backup::clear_staged_platform_restore(&s.core.data_dir);
    lacho_core::migrate_db(&s.core.database_url()).await?;
    let runtime_cfg = s.runtime;
    let runtime = tokio::task::spawn_blocking(move || Runtime::new(runtime_cfg)).await??;
    let mut builder = lacho_builder::SourceBuilder::new(s.builder.cache.clone());
    if let Some(rust) = s.builder.rust.clone() {
        builder = builder.with_rust(rust);
    }
    builder = builder.language(std::sync::Arc::new(lacho_go::GoLanguage::new(
        s.builder.cache.clone(),
        s.builder.go.clone(),
    )));
    let extensions = lacho_core::Extensions::load(&s.extensions)?;
    let core = Core::open(s.core, runtime)
        .await?
        .with_builder(std::sync::Arc::new(builder))
        .with_extensions(extensions)
        .with_host(lacho_core::HostInfo {
            listen_api: s.listen.api.map(|addr| addr.to_string()),
            listen_http: s.listen.http.map(|addr| addr.to_string()),
            listen_https: s.listen.https.map(|addr| addr.to_string()),
            redirect_https: s.listen.redirect_https,
            rust: s.builder.rust.is_some(),
            go: s.builder.go.is_some(),
        });
    core.deploy_system_apps().await?;
    core.spawn_background();

    let (stop_tx, stop_rx) = watch::channel(false);
    let mut tasks = tokio::task::JoinSet::new();
    if let Some(addr) = s.listen.api {
        let listener = TcpListener::bind(addr)
            .await
            .with_context(|| format!("bind [listen].api {addr}"))?;
        tracing::info!("api on http://{addr}");
        let app = lacho_core::api::router(core.clone());
        let mut stop = stop_rx.clone();
        tasks.spawn(async move {
            axum::serve(listener, app)
                .with_graceful_shutdown(async move {
                    let _ = stop.wait_for(|s| *s).await;
                })
                .await
                .context("api server")
        });
    }
    if s.listen.http.is_some() || s.listen.https.is_some() {
        let edge = lacho_edge::EdgeConfig {
            http: s.listen.http,
            https: s.listen.https,
            redirect_https: s.listen.redirect_https,
        };
        let (core, stop) = (core.clone(), stop_rx.clone());
        tasks.spawn(async move { lacho_edge::serve(core, edge, stop).await });
    }
    if let Some(url) = core.config.dashboard_url() {
        tracing::info!("dashboard at {url}");
    }

    tokio::select! {
        _ = shutdown_signal() => tracing::info!("shutting down"),
        Some(res) = tasks.join_next() => {
            let _ = stop_tx.send(true);
            res??;
        }
    }
    let _ = stop_tx.send(true);
    while let Some(res) = tasks.join_next().await {
        if let Ok(Err(e)) = res {
            tracing::warn!("{e:#}");
        }
    }
    let rt = core.runtime.clone();
    tokio::task::spawn_blocking(move || rt.shutdown()).await?;
    Ok(())
}

async fn shutdown_signal() {
    #[cfg(unix)]
    {
        let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
            .expect("SIGTERM handler");
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {}
            _ = term.recv() => {}
        }
    }
    #[cfg(not(unix))]
    let _ = tokio::signal::ctrl_c().await;
}
