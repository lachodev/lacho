use std::path::{Path, PathBuf};
use std::process::Stdio;

use anyhow::{bail, Context};
use tokio::process::Command;

use super::{Checkout, CheckoutRequest, Source};

#[derive(Debug)]
pub struct GithubSource {
    id: String,
    enabled: bool,
    /// Default clone token from the source config, if any.
    default_token: Option<String>,
}

impl GithubSource {
    pub fn new(id: String, enabled: bool, token: Option<String>) -> Self {
        let default_token = token.filter(|token| !token.is_empty());
        Self {
            id,
            enabled,
            default_token,
        }
    }

    fn clone_url(repo: &str, token: Option<&str>) -> anyhow::Result<String> {
        let repo = repo.trim().trim_start_matches("https://github.com/");
        let repo = repo.trim_end_matches(".git").trim_matches('/');
        if !repo.contains('/') || repo.split('/').count() != 2 {
            bail!("git_repo must be owner/name (got {repo:?})");
        }
        Ok(match token {
            Some(t) if !t.is_empty() => {
                format!("https://x-access-token:{t}@github.com/{repo}.git")
            }
            _ => format!("https://github.com/{repo}.git"),
        })
    }

    async fn clone_fresh(dest: &Path, url: &str, git_ref: &str, repo: &str) -> anyhow::Result<()> {
        tokio::fs::create_dir_all(dest)
            .await
            .with_context(|| format!("create checkout dest {}", dest.display()))?;
        Self::git(
            &[
                "clone",
                "--depth",
                "1",
                "--branch",
                git_ref,
                url,
                dest.to_str().context("checkout path utf-8")?,
            ],
            None,
        )
        .await
        .with_context(|| format!("clone {repo}@{git_ref}"))?;
        Ok(())
    }

    async fn git(args: &[&str], cwd: Option<&Path>) -> anyhow::Result<()> {
        let mut cmd = Command::new("git");
        cmd.args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .env("GIT_TERMINAL_PROMPT", "0");
        if let Some(dir) = cwd {
            cmd.current_dir(dir);
        }
        let out = cmd.output().await.context("spawn git")?;
        if !out.status.success() {
            let stderr = String::from_utf8_lossy(&out.stderr);
            bail!("git {} failed: {}", args.join(" "), stderr.trim());
        }
        Ok(())
    }
}

#[async_trait::async_trait]
impl Source for GithubSource {
    fn id(&self) -> &str {
        &self.id
    }

    fn is_enabled(&self) -> bool {
        self.enabled
    }

    async fn checkout(&self, req: CheckoutRequest<'_>) -> anyhow::Result<Checkout> {
        let repo = req
            .repo
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .context("github source requires repo (owner/name)")?;
        let git_ref = req
            .git_ref
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("main");
        let token = req
            .token
            .filter(|t| !t.is_empty())
            .or(self.default_token.as_deref());

        let dest = match req.dest {
            Some(p) => p.to_path_buf(),
            None => {
                let dir = std::env::temp_dir().join(format!(
                    "lacho-gh-{}-{}",
                    repo.replace('/', "-"),
                    uuid::Uuid::new_v4()
                ));
                dir
            }
        };
        let url = Self::clone_url(repo, token)?;
        // Update the existing clone. `reset --hard` keeps untracked `node_modules`
        // and bundler caches. A failed fetch falls back to a fresh clone.
        if dest.join(".git").is_dir() {
            let updated = async {
                Self::git(&["remote", "set-url", "origin", &url], Some(&dest)).await?;
                Self::git(&["fetch", "--depth", "1", "origin", git_ref], Some(&dest)).await?;
                Self::git(&["reset", "--hard", "FETCH_HEAD"], Some(&dest)).await?;
                Ok::<(), anyhow::Error>(())
            }
            .await;
            if let Err(e) = updated {
                tracing::warn!("in-place fetch of {repo}@{git_ref} failed ({e:#}); cloning again");
                tokio::fs::remove_dir_all(&dest)
                    .await
                    .with_context(|| format!("clean checkout dest {}", dest.display()))?;
                Self::clone_fresh(&dest, &url, git_ref, repo).await?;
            }
        } else {
            if dest.exists() {
                tokio::fs::remove_dir_all(&dest)
                    .await
                    .with_context(|| format!("clean checkout dest {}", dest.display()))?;
            }
            Self::clone_fresh(&dest, &url, git_ref, repo).await?;
        }

        let root = req
            .root
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("");
        let project_root: PathBuf = if root.is_empty() {
            dest.clone()
        } else {
            let cleaned = root.trim_start_matches("./").trim_matches('/');
            if cleaned.contains("..") {
                bail!("git_root must not contain '..'");
            }
            dest.join(cleaned)
        };

        if !project_root.is_dir() {
            bail!("git_root {:?} not found in {}@{}", root, repo, git_ref);
        }
        let has_index = project_root.join("index.js").is_file();
        let has_pkg = project_root.join("package.json").is_file();
        if !has_index && !has_pkg {
            bail!(
                "project must contain package.json or index.js under {}",
                project_root.display()
            );
        }

        Ok(Checkout {
            label: if root.is_empty() {
                format!("github:{repo}@{git_ref}")
            } else {
                format!("github:{repo}@{git_ref}:{root}")
            },
            project_root,
        })
    }
}
