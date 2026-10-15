//! Inbound webhooks. They act as the platform and start the same operations a
//! caller would.

use axum::http::HeaderMap;
use serde_json::{json, Value};

use super::op::{ApiError, Caller, Client, Ctx};
use super::ops::deploys::{start, SourceInput};
use crate::github_webhook::{branch_from_ref, paths_touch_root, verify_signature};
use crate::{db, Core};

pub async fn github(core: &Core, headers: &HeaderMap, body: &[u8]) -> Result<Value, ApiError> {
    let header = |name: &str| {
        headers
            .get(name)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
    };
    let secret = core.config.github_app.webhook_secret.trim();
    if secret.is_empty() || !verify_signature(secret, body, header("X-Hub-Signature-256")) {
        tracing::warn!("github webhook: invalid signature");
        return Err(ApiError::unauthorized(
            "invalid GitHub App webhook signature",
        ));
    }
    let payload: Value =
        serde_json::from_slice(body).map_err(|_| ApiError::bad_request("invalid JSON"))?;
    match header("X-GitHub-Event") {
        "ping" => Ok(json!({ "ok": true, "pong": true })),
        "installation" => installation(core, &payload).await,
        "push" => push(core, &payload).await,
        other => Ok(json!({ "ok": true, "ignored": other })),
    }
}

async fn installation(core: &Core, payload: &Value) -> Result<Value, ApiError> {
    let action = payload["action"].as_str().unwrap_or("");
    if action != "deleted" {
        return Ok(json!({ "ok": true, "ignored": format!("installation.{action}") }));
    }
    let id = payload
        .pointer("/installation/id")
        .and_then(Value::as_i64)
        .filter(|id| *id > 0)
        .ok_or_else(|| ApiError::bad_request("missing installation.id"))?;
    let cleared = db::clear_github_installation_by_id(&core.db, id).await?;
    tracing::info!(installation_id = id, cleared, "github installation deleted");
    Ok(json!({ "ok": true, "installation_id": id, "cleared": cleared }))
}

fn changed_paths(payload: &Value) -> Vec<String> {
    let mut out = Vec::new();
    let commits = payload["commits"].as_array().cloned().unwrap_or_default();
    for c in commits.iter().chain(std::iter::once(payload)) {
        for key in ["added", "removed", "modified"] {
            if let Some(arr) = c[key].as_array() {
                out.extend(arr.iter().filter_map(Value::as_str).map(str::to_string));
            }
        }
    }
    out
}

async fn push(core: &Core, payload: &Value) -> Result<Value, ApiError> {
    let repo = payload
        .pointer("/repository/full_name")
        .and_then(Value::as_str)
        .ok_or_else(|| ApiError::bad_request("missing repository.full_name"))?;
    let Some(branch) = branch_from_ref(payload["ref"].as_str().unwrap_or("")) else {
        return Ok(json!({ "ok": true, "ignored": "non-branch ref" }));
    };
    let changed = changed_paths(payload);
    let ctx = Ctx {
        core: core.clone(),
        caller: Caller::Platform,
        client: Client::default(),
    };
    let mut queued = Vec::new();
    let mut skipped = Vec::new();
    for row in db::list_apps_for_git_repo(&core.db, "github", repo).await? {
        let reason = if !row.git.autodeploy {
            Some("autodeploy off")
        } else if row.git.branch != branch {
            Some("other branch")
        } else if !changed.is_empty() && !paths_touch_root(&changed, row.git.root.as_deref()) {
            Some("root untouched")
        } else {
            None
        };
        if let Some(reason) = reason {
            skipped.push(json!({ "app": row.app_id, "reason": reason }));
            continue;
        }
        let app = db::get_app(&core.db, &row.org_id, &row.app_id, &core.config).await?;
        let source = SourceInput::Github {
            repo: Some(row.git.repo.clone()),
            git_ref: Some(branch.to_string()),
            root: row.git.root.clone(),
        };
        match start(&ctx, &app, Some(source), None).await {
            Ok(s) => queued.push(
                json!({ "app": row.app_id, "deploy": s.deploy.id, "coalesced": s.coalesced }),
            ),
            Err(e) => {
                tracing::warn!(app = %row.app_id, "github push deploy not started: {}", e.message);
                skipped.push(json!({ "app": row.app_id, "reason": e.message }));
            }
        }
    }
    tracing::info!(%repo, %branch, queued = queued.len(), skipped = skipped.len(), "github push");
    Ok(json!({ "ok": true, "queued": queued, "skipped": skipped }))
}
