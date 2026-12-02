//! Turn a checked-out project into a runtime stage directory
//! (`guest.wasm`, `static/`, `vfs-chunks/`).

use std::path::{Path, PathBuf};

use anyhow::{bail, Context};
use async_trait::async_trait;
use lacho_runtime::DeployOptions;
use serde::Deserialize;

pub struct BuildRequest<'a> {
    pub org_id: &'a str,
    pub app_id: &'a str,
    pub deploy_id: &'a str,
    pub project_root: &'a Path,
    /// Empty directory to fill.
    pub stage: &'a Path,
    pub env: &'a std::collections::HashMap<String, String>,
    /// Server directory from the app. `lacho.json` wins when it names one.
    pub server: Option<&'a str>,
    /// Web directory from the app. `lacho.json` wins when it names one.
    pub ui: Option<&'a str>,
    /// Called with each build line as the tool prints it.
    pub on_log: Option<&'a (dyn Fn(&str) + Send + Sync)>,
}

#[derive(Debug)]
pub struct BuildOutput {
    pub options: DeployOptions,
    /// Upload hashed assets to the platform CDN when one is configured.
    pub cdn: bool,
    /// Tool output kept with the deploy record.
    pub log: String,
}

#[async_trait]
pub trait Builder: Send + Sync {
    async fn build(&self, req: BuildRequest<'_>) -> anyhow::Result<BuildOutput>;
}

/// A directory the program already names as its browser UI, and the
/// directory the built files are written to.
#[derive(Debug, Clone)]
pub struct UiPaths {
    pub root: PathBuf,
    pub output: PathBuf,
}

/// One language compile. `dir` is the server program. `stage` receives
/// `guest.wasm`.
pub struct CompileRequest<'a> {
    pub app_id: &'a str,
    pub dir: &'a Path,
    pub stage: &'a Path,
    pub log: &'a mut String,
    pub on_log: Option<&'a (dyn Fn(&str) + Send + Sync)>,
}

/// A language that compiles a server program to `guest.wasm`.
///
/// The host registers these in order. The first one whose `claims` matches
/// a directory compiles it. The web builder is not a language: the host
/// calls it for the UI directory, then calls `compile` when a language
/// claimed the server.
#[async_trait]
pub trait Language: Send + Sync {
    fn id(&self) -> &'static str;

    /// `dir` is a server program in this language.
    fn claims(&self, dir: &Path) -> bool;

    /// A UI directory named in this language's source, if any.
    fn locate_ui(&self, _project: &Path) -> Option<UiPaths> {
        None
    }

    /// Output directory this server source names beside `ui_root`.
    fn ui_output(&self, _project: &Path, _server: &Path, _ui_root: &Path) -> Option<PathBuf> {
        None
    }

    async fn compile(&self, req: CompileRequest<'_>) -> anyhow::Result<()>;
}

/// Static directories tried in order when `lacho.json` names none.
pub const ASSET_DIR_CANDIDATES: &[&str] = &["dist", "build", "out", "public"];

/// Optional `lacho.json` at the project root.
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProjectFile {
    /// Compiled guest module, relative to the project root.
    #[serde(default)]
    pub guest: Option<String>,
    /// Directory served as static files.
    #[serde(default, rename = "static")]
    pub static_dir: Option<String>,
    /// Unknown paths get `index.html`. Defaults to off for prebuilt
    /// output and to on for frontend builds without a guest.
    #[serde(default)]
    pub spa: Option<bool>,
    #[serde(default)]
    pub static_prefixes: Vec<String>,
    /// Prefixes the guest handles when `spa` is on. Page navigations serve `index.html`.
    #[serde(default)]
    pub guest_prefixes: Vec<String>,
    #[serde(default)]
    pub not_found: Option<String>,
    /// `false` keeps this app's assets off the platform CDN.
    #[serde(default)]
    pub cdn: Option<bool>,
    /// Directory of the server program, relative to the project root.
    #[serde(default)]
    pub server: Option<String>,
    /// Directory of the web project, relative to the project root.
    #[serde(default)]
    pub ui: Option<String>,
    /// Project files the program reads while it runs (templates, a build
    /// manifest), relative to the project root. They go into the app's
    /// folder, at the same paths, when the release goes live. Default for a
    /// program: `resources/` and `public/`, those present.
    #[serde(default)]
    pub files: Option<Vec<String>>,
}

/// Where a build puts the files of `ProjectFile::files`.
pub const STAGE_FILES: &str = "files";
/// What a program gets when `lacho.json` names no files.
const DEFAULT_FILES: &[&str] = &["resources", "public"];

/// Copy the files the program reads at runtime into `stage/files`.
pub async fn stage_files(
    root: &Path,
    project: &ProjectFile,
    stage: &Path,
    log: &mut String,
) -> anyhow::Result<()> {
    let named = project.files.is_some();
    let list: Vec<String> = match &project.files {
        Some(list) => list.clone(),
        None => DEFAULT_FILES.iter().map(|s| s.to_string()).collect(),
    };
    let mut copied = Vec::new();
    for entry in &list {
        let src = inside(root, entry)?;
        let rel_path = rel(root, &src);
        let dst = stage.join(STAGE_FILES).join(&rel_path);
        if src.is_dir() {
            copy_dir(&src, &dst).await?;
        } else if src.is_file() {
            if let Some(parent) = dst.parent() {
                tokio::fs::create_dir_all(parent).await?;
            }
            tokio::fs::copy(&src, &dst)
                .await
                .with_context(|| format!("copy {}", src.display()))?;
        } else if named {
            bail!("lacho.json files: {entry} is not in the project");
        } else {
            continue;
        }
        copied.push(rel_path);
    }
    if !copied.is_empty() {
        log.push_str(&format!("files: {}\n", copied.join(", ")));
    }
    Ok(())
}

impl ProjectFile {
    pub async fn load(root: &Path) -> anyhow::Result<Self> {
        let path = root.join("lacho.json");
        match tokio::fs::read(&path).await {
            Ok(bytes) => {
                serde_json::from_slice(&bytes).with_context(|| format!("parse {}", path.display()))
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(e) => Err(e).with_context(|| format!("read {}", path.display())),
        }
    }
}

/// Deploys output that was built elsewhere: a `guest.wasm`, a static
/// directory, or both. Nothing runs on the server besides copying.
pub struct PrebuiltBuilder;

#[async_trait]
impl Builder for PrebuiltBuilder {
    async fn build(&self, req: BuildRequest<'_>) -> anyhow::Result<BuildOutput> {
        let project = ProjectFile::load(req.project_root).await?;
        let mut log = String::new();

        let guest = match &project.guest {
            Some(p) => Some(inside(req.project_root, p)?),
            None => Some(req.project_root.join("guest.wasm")).filter(|p| p.is_file()),
        };
        if let Some(src) = &guest {
            if !src.is_file() {
                bail!("guest module {} not found", src.display());
            }
            tokio::fs::copy(src, req.stage.join("guest.wasm"))
                .await
                .with_context(|| format!("copy {}", src.display()))?;
            log.push_str(&format!("guest: {}\n", rel(req.project_root, src)));
            stage_files(req.project_root, &project, req.stage, &mut log).await?;
        }

        let static_src = match &project.static_dir {
            Some(p) => Some(inside(req.project_root, p)?),
            None => ASSET_DIR_CANDIDATES
                .iter()
                .map(|c| req.project_root.join(c))
                .find(|p| p.is_dir()),
        };
        if let Some(src) = &static_src {
            if !src.is_dir() {
                bail!("static directory {} not found", src.display());
            }
            copy_dir(src, &req.stage.join("static")).await?;
            log.push_str(&format!("static: {}/\n", rel(req.project_root, src)));
        }

        if guest.is_none() && static_src.is_none() {
            bail!(
                "nothing to deploy: no guest.wasm and no static directory ({}) in {}. An app is a Rust axum guest, a static site (index.html), or a browser frontend (index.html and package.json)",
                ASSET_DIR_CANDIDATES.join(", "),
                req.project_root.display()
            );
        }

        Ok(BuildOutput {
            options: DeployOptions {
                spa: project.spa.unwrap_or(false),
                static_prefixes: project.static_prefixes,
                guest_prefixes: project.guest_prefixes,
                not_found: project.not_found,
            },
            cdn: project.cdn.unwrap_or(true),
            log,
        })
    }
}

/// Resolve `rel` under `root`, refusing paths that escape it.
pub fn inside(root: &Path, rel: &str) -> anyhow::Result<PathBuf> {
    let rel = Path::new(rel.trim_start_matches("./"));
    if rel.is_absolute()
        || rel
            .components()
            .any(|c| matches!(c, std::path::Component::ParentDir))
    {
        bail!("path {} must stay inside the project", rel.display());
    }
    Ok(root.join(rel))
}

pub fn rel(root: &Path, p: &Path) -> String {
    p.strip_prefix(root).unwrap_or(p).display().to_string()
}

/// `src` into `dst`, without its installed packages and git history (a
/// build installs its own). `dist`, `target` and the like stay: an upload
/// may bring its app already built there.
pub async fn copy_source(src: &Path, dst: &Path) -> anyhow::Result<()> {
    fn copy(src: &Path, dst: &Path) -> anyhow::Result<()> {
        std::fs::create_dir_all(dst).with_context(|| format!("create {}", dst.display()))?;
        for entry in std::fs::read_dir(src).with_context(|| format!("read {}", src.display()))? {
            let entry = entry?;
            let name = entry.file_name();
            if matches!(name.to_str(), Some("node_modules" | ".git")) {
                continue;
            }
            let ty = entry.file_type()?;
            let to = dst.join(&name);
            if ty.is_dir() {
                copy(&entry.path(), &to)?;
            } else if ty.is_file() {
                std::fs::copy(entry.path(), &to).with_context(|| format!("copy {}", entry.path().display()))?;
            }
        }
        Ok(())
    }
    let (src, dst) = (src.to_path_buf(), dst.to_path_buf());
    tokio::task::spawn_blocking(move || copy(&src, &dst)).await.context("copy task panicked")?
}

pub async fn copy_dir(src: &Path, dst: &Path) -> anyhow::Result<()> {
    let (src, dst) = (src.to_path_buf(), dst.to_path_buf());
    tokio::task::spawn_blocking(move || copy_dir_blocking(&src, &dst))
        .await
        .context("copy task panicked")?
}

fn copy_dir_blocking(src: &Path, dst: &Path) -> anyhow::Result<()> {
    std::fs::create_dir_all(dst).with_context(|| format!("create {}", dst.display()))?;
    for entry in std::fs::read_dir(src).with_context(|| format!("read {}", src.display()))? {
        let entry = entry?;
        let ty = entry.file_type()?;
        let to = dst.join(entry.file_name());
        if ty.is_dir() {
            copy_dir_blocking(&entry.path(), &to)?;
        } else if ty.is_file() {
            std::fs::copy(entry.path(), &to)
                .with_context(|| format!("copy {}", entry.path().display()))?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("lacho-builder-{name}-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    async fn run(root: &Path) -> anyhow::Result<(BuildOutput, PathBuf)> {
        let stage = root.join(".stage");
        std::fs::create_dir_all(&stage).unwrap();
        let env = Default::default();
        let out = PrebuiltBuilder
            .build(BuildRequest {
                org_id: "o",
                app_id: "a",
                deploy_id: "d",
                project_root: root,
                stage: &stage,
                env: &env,
                server: None,
                ui: None,
                on_log: None,
            })
            .await?;
        Ok((out, stage))
    }

    #[tokio::test]
    async fn picks_dist_by_default() {
        let root = tmp("dist");
        std::fs::create_dir_all(root.join("dist/assets")).unwrap();
        std::fs::write(root.join("dist/index.html"), "<h1>hi</h1>").unwrap();
        std::fs::write(root.join("dist/assets/a.js"), "1").unwrap();
        let (out, stage) = run(&root).await.unwrap();
        assert!(stage.join("static/index.html").is_file());
        assert!(stage.join("static/assets/a.js").is_file());
        assert!(!stage.join("guest.wasm").exists());
        assert!(!out.options.spa);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn project_file_names_guest_and_spa() {
        let root = tmp("file");
        std::fs::create_dir_all(root.join("target/web")).unwrap();
        std::fs::write(root.join("target/app.wasm"), b"\0asm").unwrap();
        std::fs::write(root.join("target/web/index.html"), "x").unwrap();
        std::fs::write(
            root.join("lacho.json"),
            r#"{"guest":"target/app.wasm","static":"target/web","spa":true}"#,
        )
        .unwrap();
        let (out, stage) = run(&root).await.unwrap();
        assert!(stage.join("guest.wasm").is_file());
        assert!(stage.join("static/index.html").is_file());
        assert!(out.options.spa);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn refuses_escape_and_empty_projects() {
        let root = tmp("bad");
        std::fs::write(root.join("lacho.json"), r#"{"static":"../etc"}"#).unwrap();
        assert!(run(&root)
            .await
            .unwrap_err()
            .to_string()
            .contains("inside the project"));
        std::fs::remove_file(root.join("lacho.json")).unwrap();
        assert!(run(&root)
            .await
            .unwrap_err()
            .to_string()
            .contains("nothing to deploy"));
        std::fs::remove_dir_all(root).unwrap();
    }
}
