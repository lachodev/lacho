//! Platform leaf and custom-domain certificates: issue, renew, publish to the edge.

use std::time::Duration;

use crate::certs::{
    load_platform_leaf, platform_leaf_path, platform_sans, resolve_leaf, save_platform_leaf,
    StoredPlatformLeaf,
};
use crate::db;
use crate::edge_state::DEFAULT_CERT;
use crate::Core;

/// Put every stored leaf on the edge before it accepts connections.
pub async fn load_stored_certs(core: &Core) -> anyhow::Result<()> {
    let path = platform_leaf_path(core.config.acme.as_ref(), &core.config.tls_dir());
    if let Some(stored) = load_platform_leaf(&path).await? {
        core.edge.upsert_cert(DEFAULT_CERT, &stored.issued());
    }
    for (hostname, _app_id, cert) in db::list_active_app_certs(&core.db).await? {
        core.edge.upsert_cert(&hostname, &cert);
    }
    Ok(())
}

pub fn spawn_loops(core: Core) {
    let startup = core.clone();
    tokio::spawn(async move {
        if let Err(e) = ensure_tls(&startup).await {
            tracing::warn!("TLS ensure: {e:#}");
        }
    });
    let followup = core.clone();
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(Duration::from_secs(15 * 60));
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            interval.tick().await;
            if let Err(e) = ensure_pending_custom_domain_certs(&followup).await {
                tracing::warn!("TLS custom-domain pass failed: {e:#}");
            }
        }
    });
    if core.config.tls_mode == "acme" {
        tokio::spawn(async move {
            let mut interval = tokio::time::interval(Duration::from_secs(6 * 3600));
            interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                interval.tick().await;
                if let Err(e) = ensure_tls(&core).await {
                    tracing::warn!("cert renew pass failed: {e:#}");
                }
            }
        });
    }
}

/// Platform leaf plus leaves for every verified custom domain. Fresh leaves are reused.
pub async fn ensure_tls(core: &Core) -> anyhow::Result<()> {
    ensure_platform_leaf(core).await?;
    for (hostname, app_id) in db::list_active_domain_owners(&core.db).await? {
        if let Err(e) = ensure_hostname_cert(core, &app_id, &hostname).await {
            tracing::warn!("TLS ensure {hostname}: {e:#}");
        }
    }
    Ok(())
}

/// Domains verified in DNS but not issued yet.
async fn ensure_pending_custom_domain_certs(core: &Core) -> anyhow::Result<()> {
    for (hostname, app_id) in db::list_active_domain_owners(&core.db).await? {
        if db::get_app_cert(&core.db, &hostname).await?.is_some() {
            continue;
        }
        if let Err(e) = ensure_hostname_cert(core, &app_id, &hostname).await {
            tracing::warn!("TLS ensure {hostname}: {e:#}");
        }
    }
    Ok(())
}

async fn ensure_platform_leaf(core: &Core) -> anyhow::Result<()> {
    let names = platform_sans(&core.config.public_base);
    if names.is_empty() {
        return Ok(());
    }
    // `*.{public_base}` is DNS-01 only.
    if core.config.tls_mode == "acme" && core.config.acme_dns_listen.is_none() {
        tracing::info!(
            "platform TLS leaf skipped (tls.mode=acme needs [tls.acme.dns].listen for {})",
            names.join(", ")
        );
        return Ok(());
    }
    let path = platform_leaf_path(core.config.acme.as_ref(), &core.config.tls_dir());
    let stored = load_platform_leaf(&path).await?;
    let existing = stored.as_ref().map(|s| s.issued());
    let existing_names = stored.as_ref().map(|s| s.names.as_slice());
    let (issued, issued_new) = resolve_leaf(
        core.certs.as_ref(),
        &names,
        existing.as_ref(),
        existing_names,
    )
    .await?;
    if issued_new {
        save_platform_leaf(&path, &StoredPlatformLeaf::from_issued(&names, &issued)).await?;
        tracing::info!("platform TLS leaf issued for {}", names.join(", "));
    }
    core.edge.upsert_cert(DEFAULT_CERT, &issued);
    Ok(())
}

pub async fn ensure_hostname_cert(core: &Core, app_id: &str, hostname: &str) -> anyhow::Result<()> {
    let names = vec![hostname.to_string()];
    let existing = db::get_app_cert(&core.db, hostname).await?;
    let existing_names = existing.as_ref().map(|_| names.as_slice());
    let (issued, issued_new) = resolve_leaf(
        core.certs.as_ref(),
        &names,
        existing.as_ref(),
        existing_names,
    )
    .await?;
    if issued_new {
        db::upsert_app_cert(&core.db, app_id, hostname, &issued).await?;
        tracing::info!("TLS leaf issued for {hostname}");
    }
    core.edge.upsert_cert(hostname, &issued);
    Ok(())
}

/// Issue without blocking the verify request (ACME can take minutes).
pub fn spawn_hostname_cert(core: &Core, app_id: &str, hostname: &str) {
    let core = core.clone();
    let app_id = app_id.to_string();
    let hostname = hostname.to_string();
    tokio::spawn(async move {
        if let Err(e) = ensure_hostname_cert(&core, &app_id, &hostname).await {
            tracing::warn!("TLS after verify {hostname}: {e:#}");
        }
    });
}
