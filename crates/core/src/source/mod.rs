mod filesystem;
mod github;

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{bail, Context};
use serde::Deserialize;

pub use filesystem::FilesystemSource;
pub use github::GithubSource;

/// Where to fetch app source before build.
#[derive(Debug, Clone)]
pub struct Checkout {
    pub project_root: PathBuf,
    pub label: String,
}

#[derive(Debug, Clone)]
pub struct CheckoutRequest<'a> {
    pub source_id: &'a str,
    /// Filesystem project path (filesystem source).
    pub path: Option<&'a str>,
    /// `owner/name` (github source).
    pub repo: Option<&'a str>,
    /// Branch, tag, or (later) SHA.
    pub git_ref: Option<&'a str>,
    /// Optional subdirectory inside the repo (monorepo root).
    pub root: Option<&'a str>,
    /// Clone token (GitHub PAT / installation token).
    pub token: Option<&'a str>,
    /// Where github source should clone into (builder temp dir).
    pub dest: Option<&'a Path>,
}

#[async_trait::async_trait]
pub trait Source: Send + Sync {
    fn id(&self) -> &str;
    fn is_enabled(&self) -> bool;
    async fn checkout(&self, req: CheckoutRequest<'_>) -> anyhow::Result<Checkout>;
}

#[derive(Clone)]
pub struct SourceRegistry {
    default_id: String,
    sources: HashMap<String, Arc<dyn Source>>,
}

impl SourceRegistry {
    pub fn from_config(cfg: &SourcesConfig, config_base: &Path) -> anyhow::Result<Self> {
        let mut sources: HashMap<String, Arc<dyn Source>> = HashMap::new();

        for (id, def) in &cfg.entries {
            let src: Arc<dyn Source> = match def.source_type.as_str() {
                "filesystem" => Arc::new(FilesystemSource::new(
                    id.clone(),
                    def.enabled,
                    def.root
                        .as_ref()
                        .map(|r| resolve_path(config_base, Path::new(r))),
                )),
                "github" => Arc::new(GithubSource::new(
                    id.clone(),
                    def.enabled,
                    def.token.clone(),
                )),
                other => bail!("unknown source type {other:?} for source {id:?}"),
            };
            sources.insert(id.clone(), src);
        }

        if !sources.contains_key("github") {
            sources.insert(
                "github".into(),
                Arc::new(GithubSource::new("github".into(), true, None)),
            );
        }

        let default_id = cfg
            .default
            .clone()
            .or_else(|| {
                if sources.contains_key("filesystem") {
                    Some("filesystem".into())
                } else {
                    sources.keys().next().cloned()
                }
            })
            .context("no sources configured and no default")?;

        if !sources.contains_key(&default_id) {
            bail!("sources.default={default_id:?} not found in [sources.entries]");
        }

        Ok(Self {
            default_id,
            sources,
        })
    }

    pub fn default_id(&self) -> &str {
        &self.default_id
    }

    pub fn get(&self, id: &str) -> anyhow::Result<&Arc<dyn Source>> {
        self.sources
            .get(id)
            .with_context(|| format!("unknown source {id:?}"))
    }

    pub async fn checkout(&self, req: CheckoutRequest<'_>) -> anyhow::Result<Checkout> {
        let id = if req.source_id.is_empty() {
            self.default_id.as_str()
        } else {
            req.source_id
        };
        let src = self.get(id)?;
        if !src.is_enabled() {
            bail!("source {id:?} is disabled");
        }
        src.checkout(req).await
    }
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SourcesConfig {
    pub default: Option<String>,
    #[serde(default)]
    pub entries: HashMap<String, SourceDef>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SourceDef {
    #[serde(rename = "type")]
    pub source_type: String,
    #[serde(default = "default_false")]
    pub enabled: bool,
    /// Default project root for filesystem sources (optional).
    pub root: Option<PathBuf>,
    /// Optional clone token when no request or installation token is available.
    #[serde(default)]
    pub token: Option<String>,
}

fn default_false() -> bool {
    false
}

fn resolve_path(base: &Path, path: &Path) -> PathBuf {
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        base.join(path)
    }
}
