//! The Rust language runtime, and the registry that runs a build.
//!
//! The host runs a WebAssembly guest and does not know which language
//! produced it. Each language implements [`Language`] and is registered on
//! [`SourceBuilder`]. This crate registers Rust. The browser UI is built by
//! `lacho-web` for whichever language claimed the server: this crate reads
//! an output path out of the Rust source when the program names one, and
//! `lacho-web` builds that folder.

mod rust;
mod spa;

use std::{path::PathBuf, sync::Arc, time::Instant};

use anyhow::{bail, Context};
use async_trait::async_trait;
use lacho_core::builder::{
    BuildOutput, BuildRequest, Builder, CompileRequest, Language, PrebuiltBuilder, ProjectFile,
    UiPaths,
};
use lacho_runtime::DeployOptions;
use lacho_web::UiProject;

pub use lacho_web::PUBLIC_ENV_PREFIXES;
pub use rust::RustConfig;

/// Files of a plain site that are never served.
const SITE_SKIP: &[&str] = &[".git", "lacho.json", "node_modules", "target"];

pub struct SourceBuilder {
    cache: PathBuf,
    npm: lacho_web::Npm,
    /// First match claims a server directory.
    languages: Vec<Arc<dyn Language>>,
}

struct RustLanguage {
    cache: PathBuf,
    cfg: Option<RustConfig>,
}

impl SourceBuilder {
    pub fn new(cache: PathBuf) -> Self {
        let rust = Arc::new(RustLanguage {
            cache: cache.clone(),
            cfg: None,
        });
        Self {
            npm: lacho_web::Npm::new(&cache),
            cache,
            languages: vec![rust],
        }
    }

    /// Allow `Cargo.toml` projects. Cargo runs build scripts and proc
    /// macros from the project, so this is off unless configured.
    pub fn with_rust(self, cfg: RustConfig) -> Self {
        let cache = self.cache.clone();
        self.language(Arc::new(RustLanguage {
            cache,
            cfg: Some(cfg),
        }))
    }

    /// Register a language. The same `id` replaces the earlier one and
    /// keeps its place. A new id is asked after the ones already registered.
    pub fn language(mut self, language: Arc<dyn Language>) -> Self {
        let id = language.id();
        if let Some(slot) = self.languages.iter().position(|lang| lang.id() == id) {
            self.languages[slot] = language;
        } else {
            self.languages.push(language);
        }
        self
    }
}

#[async_trait]
impl Language for RustLanguage {
    fn id(&self) -> &'static str {
        "rust"
    }

    fn claims(&self, dir: &std::path::Path) -> bool {
        dir.join("Cargo.toml").is_file()
    }

    fn locate_ui(&self, project: &std::path::Path) -> Option<UiPaths> {
        spa::locate(project).map(|ui| UiPaths {
            root: ui.root,
            output: ui.output,
        })
    }

    fn ui_output(
        &self,
        project: &std::path::Path,
        server: &std::path::Path,
        ui_root: &std::path::Path,
    ) -> Option<PathBuf> {
        spa::output_beside(project, server, ui_root)
    }

    async fn compile(&self, req: CompileRequest<'_>) -> anyhow::Result<()> {
        let Some(cfg) = &self.cfg else {
            bail!(
                "this server does not build Rust guests; deploy a compiled guest.wasm (lacho.json \"guest\")"
            );
        };
        let target = self.cache.join("rust").join(req.app_id);
        tokio::fs::create_dir_all(&target).await?;
        rust::build(cfg, &target, req.dir, req.stage, req.log, req.on_log).await
    }
}

#[async_trait]
impl Builder for SourceBuilder {
    async fn build(&self, req: BuildRequest<'_>) -> anyhow::Result<BuildOutput> {
        let root = req.project_root;
        let project = ProjectFile::load(root).await?;
        let server_rel = chosen(project.server.as_deref(), req.server);
        let ui_rel = chosen(project.ui.as_deref(), req.ui);
        if server_rel.is_some() || ui_rel.is_some() {
            return self.build_named(req, &project, server_rel, ui_rel).await;
        }
        let html = root.join("index.html").is_file();
        let node = root.join("package.json").is_file();
        let server = self.which(root);
        // A root `index.html` is the UI. Otherwise a registered language
        // may name a directory (ServeDir, rust_embed).
        let ui = if html {
            None
        } else {
            self.languages.iter().find_map(|lang| lang.locate_ui(root))
        };
        if ui.is_none()
            && node
            && !html
            && server.is_none()
            && project.guest.is_none()
            && project.static_dir.is_none()
        {
            let built = root.join("guest.wasm").is_file()
                || ["dist", "build", "out"]
                    .iter()
                    .any(|dir| root.join(dir).is_dir());
            if !built {
                bail!(
                    "this server does not run Node. An app is a Rust axum guest (Cargo.toml, src/main.rs, tokio::net::TcpListener::bind, axum::serve), a static site (index.html), or a browser frontend (index.html and package.json). Set the web directory when index.html is not at the project root. Built files can be guest.wasm, dist/, build/, or out/, or named in lacho.json"
                );
            }
        }
        if project.guest.is_some()
            || project.static_dir.is_some()
            || (ui.is_none() && !html && server.is_none())
        {
            return PrebuiltBuilder.build(req).await;
        }

        let static_dir = req.stage.join("static");
        let mut log = String::new();
        let mut built_ui = false;
        if html && node {
            self.install(root, &mut log).await?;
            lacho_web::build(root, &static_dir, req.env, &mut log).await?;
            built_ui = true;
        } else if html {
            copy_site(root, &static_dir).await?;
            log.push_str("static: ./\n");
        } else if let Some(ui) = ui {
            built_ui = self
                .build_ui(
                    root,
                    &ui_project(ui),
                    &static_dir,
                    req.env,
                    server.is_some(),
                    &mut log,
                )
                .await?;
        } else if root.join("public").is_dir() {
            lacho_core::builder::copy_dir(&root.join("public"), &static_dir).await?;
            log.push_str("static: public/\n");
        }

        let spa = project.spa.unwrap_or(built_ui && server.is_none());
        // A root `index.html` is the site itself; only a UI directory beside
        // the program gives way to it.
        if server.is_some() && !html {
            guest_owns_root(&static_dir, spa, &mut log).await?;
        }
        if let Some(idx) = server {
            self.compile(idx, root, req.stage, req.app_id, &mut log, req.on_log)
                .await?;
            lacho_core::builder::stage_files(root, &project, req.stage, &mut log).await?;
        }

        Ok(BuildOutput {
            options: DeployOptions {
                spa,
                static_prefixes: project.static_prefixes,
                guest_prefixes: project.guest_prefixes,
                not_found: project.not_found,
            },
            cdn: project.cdn.unwrap_or(true),
            log,
        })
    }
}

fn ui_project(ui: UiPaths) -> UiProject {
    UiProject {
        root: ui.root,
        output: ui.output,
    }
}

fn chosen<'a>(file: Option<&'a str>, passed: Option<&'a str>) -> Option<&'a str> {
    file.map(str::trim)
        .filter(|s| !s.is_empty())
        .or_else(|| passed.map(str::trim).filter(|s| !s.is_empty()))
}

impl SourceBuilder {
    async fn install(&self, root: &std::path::Path, log: &mut String) -> anyhow::Result<()> {
        let t = Instant::now();
        if let Some(n) = self.npm.install(root).await? {
            log.push_str(&format!(
                "npm: {} package(s), {} fetched{}{} in {}\n",
                n.packages,
                n.fetched,
                if n.reused_tree { ", tree reused" } else { "" },
                if n.skipped_native > 0 {
                    format!(", {} native skipped", n.skipped_native)
                } else {
                    String::new()
                },
                lacho_web::elapsed(t)
            ));
        }
        Ok(())
    }

    async fn build_named(
        &self,
        req: BuildRequest<'_>,
        project: &ProjectFile,
        server_rel: Option<&str>,
        ui_rel: Option<&str>,
    ) -> anyhow::Result<BuildOutput> {
        let root = req.project_root;
        // An empty server is the project root. The language decides whether
        // that directory is a program. A web directory does not turn it into
        // a static site.
        let server = match server_rel {
            Some(rel) => {
                let dir = lacho_core::builder::inside(root, rel)?;
                let idx = self
                    .which(&dir)
                    .ok_or_else(|| anyhow::anyhow!("{rel} has no server this host can build"))?;
                Some((dir, idx))
            }
            None => self.which(root).map(|idx| (root.to_path_buf(), idx)),
        };
        let ui_project = match ui_rel {
            Some(rel) => {
                let ui_root = lacho_core::builder::inside(root, rel)?;
                let output = server
                    .as_ref()
                    .and_then(|(dir, idx)| self.languages[*idx].ui_output(root, dir, &ui_root))
                    .unwrap_or_else(|| default_ui_output(&ui_root));
                Some(UiProject {
                    root: ui_root,
                    output,
                })
            }
            None => None,
        };
        let static_dir = req.stage.join("static");
        let mut log = String::new();
        let mut built_ui = false;
        if let Some(ui) = &ui_project {
            built_ui = self
                .build_ui(root, ui, &static_dir, req.env, server.is_some(), &mut log)
                .await?;
        }
        let has_server = server.is_some();
        let spa = project.spa.unwrap_or(built_ui && !has_server);
        if has_server {
            guest_owns_root(&static_dir, spa, &mut log).await?;
        }
        if let Some((dir, idx)) = server {
            self.compile(idx, &dir, req.stage, req.app_id, &mut log, req.on_log)
                .await?;
        }
        Ok(BuildOutput {
            options: DeployOptions {
                spa,
                static_prefixes: project.static_prefixes.clone(),
                guest_prefixes: project.guest_prefixes.clone(),
                not_found: project.not_found.clone(),
            },
            cdn: project.cdn.unwrap_or(true),
            log,
        })
    }

    /// Write the UI into the directory the program names, then copy it to
    /// the stage. The language compile runs after this, so an embed sees
    /// the built files.
    async fn build_ui(
        &self,
        project: &std::path::Path,
        ui: &UiProject,
        static_dir: &std::path::Path,
        env: &std::collections::HashMap<String, String>,
        server: bool,
        log: &mut String,
    ) -> anyhow::Result<bool> {
        let rel_root = lacho_core::builder::rel(project, &ui.root);
        if ui.root.join("index.html").is_file() {
            self.install(&ui.root, log).await?;
            lacho_web::build(&ui.root, &ui.output, env, log).await?;
            lacho_core::builder::copy_dir(&ui.output, static_dir).await?;
            log.push_str(&format!("ui: {rel_root}/\n"));
            return Ok(true);
        }
        if ui.output.join("index.html").is_file() {
            lacho_core::builder::copy_dir(&ui.output, static_dir).await?;
            log.push_str(&format!("ui: {rel_root}/ (already built)\n"));
            return Ok(true);
        }
        if server {
            log.push_str(&format!("ui: {rel_root}/ has no index.html\n"));
            return Ok(false);
        }
        bail!("{rel_root}/ has no index.html");
    }

    fn which(&self, dir: &std::path::Path) -> Option<usize> {
        self.languages.iter().position(|lang| lang.claims(dir))
    }

    async fn compile(
        &self,
        idx: usize,
        dir: &std::path::Path,
        stage: &std::path::Path,
        app_id: &str,
        log: &mut String,
        on_log: Option<&(dyn Fn(&str) + Send + Sync)>,
    ) -> anyhow::Result<()> {
        self.languages[idx]
            .compile(CompileRequest {
                app_id,
                dir,
                stage,
                log,
                on_log,
            })
            .await
    }
}

async fn copy_site(root: &std::path::Path, dst: &std::path::Path) -> anyhow::Result<()> {
    tokio::fs::create_dir_all(dst).await?;
    let mut entries = tokio::fs::read_dir(root).await?;
    while let Some(e) = entries.next_entry().await? {
        let name = e.file_name();
        let name = name.to_string_lossy();
        if name.starts_with('.') || SITE_SKIP.contains(&name.as_ref()) {
            continue;
        }
        let ty = e.file_type().await?;
        if ty.is_dir() {
            lacho_core::builder::copy_dir(&e.path(), &dst.join(&*name)).await?;
        } else if ty.is_file() {
            tokio::fs::copy(e.path(), dst.join(&*name)).await?;
        }
    }
    Ok(())
}

/// The edge serves a static file before the guest. Without `spa` the program
/// owns every page, so a staged root `index.html` would answer `/` in its
/// place. The other UI files stay static.
async fn guest_owns_root(
    static_dir: &std::path::Path,
    spa: bool,
    log: &mut String,
) -> anyhow::Result<()> {
    let index = static_dir.join("index.html");
    if spa || !index.is_file() {
        return Ok(());
    }
    tokio::fs::remove_file(&index)
        .await
        .with_context(|| format!("remove {}", index.display()))?;
    log.push_str("static: index.html left to the program (not a spa)\n");
    Ok(())
}

fn default_ui_output(ui_root: &std::path::Path) -> std::path::PathBuf {
    let text = std::fs::read_to_string(ui_root.join("package.json")).unwrap_or_default();
    ui_root.join(if text.contains("react-scripts") {
        "build"
    } else {
        "dist"
    })
}
