use std::path::PathBuf;

use anyhow::{bail, Context};

use super::{Checkout, CheckoutRequest, Source};

#[derive(Debug)]
pub struct FilesystemSource {
    id: String,
    enabled: bool,
    default_root: Option<PathBuf>,
}

impl FilesystemSource {
    pub fn new(id: String, enabled: bool, default_root: Option<PathBuf>) -> Self {
        Self {
            id,
            enabled,
            default_root,
        }
    }

    /// A request path must resolve inside the configured root.
    fn resolve_root<'a>(&self, req: CheckoutRequest<'a>) -> anyhow::Result<PathBuf> {
        let base = self
            .default_root
            .as_ref()
            .context("filesystem source needs sources.entries.<id>.root in lacho.toml")?;
        let base = base
            .canonicalize()
            .with_context(|| format!("filesystem source root {}", base.display()))?;
        let root = match req.path {
            Some(p) if std::path::Path::new(p).is_absolute() => PathBuf::from(p),
            Some(p) => base.join(p),
            None => base.clone(),
        };
        let canonical = root
            .canonicalize()
            .with_context(|| format!("project path {}", root.display()))?;
        if !canonical.starts_with(&base) {
            bail!(
                "project path {} is outside the filesystem source root",
                canonical.display()
            );
        }
        if !canonical.is_dir() {
            bail!("project path is not a directory: {}", canonical.display());
        }
        Ok(canonical)
    }
}

#[async_trait::async_trait]
impl Source for FilesystemSource {
    fn id(&self) -> &str {
        &self.id
    }

    fn is_enabled(&self) -> bool {
        self.enabled
    }

    async fn checkout(&self, req: CheckoutRequest<'_>) -> anyhow::Result<Checkout> {
        let project_root = self.resolve_root(req)?;
        Ok(Checkout {
            label: format!("filesystem:{}", project_root.display()),
            project_root,
        })
    }
}
