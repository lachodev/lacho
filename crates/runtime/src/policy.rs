use std::fs;
use std::path::{Path, PathBuf};

use anyhow::Context;

use crate::limits::{AppLimits, EffectiveLimits};

pub fn policy_path(app_dir: &Path) -> PathBuf {
    app_dir.join("policy.json")
}

pub fn read_override(app_dir: &Path) -> anyhow::Result<AppLimits> {
    let path = policy_path(app_dir);
    if !path.exists() {
        return Ok(AppLimits::default());
    }
    let text =
        fs::read_to_string(&path).with_context(|| format!("read policy {}", path.display()))?;
    serde_json::from_str(&text).with_context(|| format!("parse policy {}", path.display()))
}

pub fn write_override(app_dir: &Path, over: &AppLimits) -> anyhow::Result<()> {
    let path = policy_path(app_dir);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).with_context(|| format!("create {}", parent.display()))?;
    }
    fs::write(
        &path,
        serde_json::to_vec_pretty(over).context("serialize policy")?,
    )
    .with_context(|| format!("write policy {}", path.display()))
}

pub fn effective(app_dir: &Path, defaults: EffectiveLimits) -> anyhow::Result<EffectiveLimits> {
    let over = read_override(app_dir)?;
    EffectiveLimits::merge(defaults, &over)
}
