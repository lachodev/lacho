//! The Rust language runtime.
//!
//! The host runs a WebAssembly guest and does not know which language
//! produced it. This crate compiles a Rust guest. The browser UI is built
//! by `lacho-web`: this crate reads an output path out of the Rust source
//! when the program names one, and `lacho-web` builds that folder. A Go
//! runtime does the same with its own source.

mod rust;
mod spa;

use std::{path::PathBuf, time::Instant};

use anyhow::bail;
use async_trait::async_trait;
use lacho_core::builder::{BuildOutput, BuildRequest, Builder, PrebuiltBuilder, ProjectFile};
use lacho_runtime::DeployOptions;
use lacho_web::UiProject;

pub use lacho_web::PUBLIC_ENV_PREFIXES;
pub use rust::RustConfig;

/// Files of a plain site that are never served.
const SITE_SKIP: &[&str] = &[".git", "lacho.json", "node_modules", "target"];

pub struct SourceBuilder {
    cache: PathBuf,
    npm: lacho_web::Npm,
    rust: Option<RustConfig>,
}

impl SourceBuilder {
    pub fn new(cache: PathBuf) -> Self {
        Self {
            npm: lacho_web::Npm::new(&cache),
            cache,
            rust: None,
        }
    }

    /// Allow `Cargo.toml` projects. Cargo runs build scripts and proc
    /// macros from the project, so this is off unless configured.
    pub fn with_rust(mut self, cfg: RustConfig) -> Self {
        self.rust = Some(cfg);
        self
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
        let cargo = root.join("Cargo.toml").is_file();
        // A root `index.html` is the UI. Otherwise only a directory the
        // program already names (ServeDir, rust_embed) is the UI.
        let ui = if html { None } else { spa::locate(root) };
        if ui.is_none()
            && node
            && !html
            && !cargo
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
            || (ui.is_none() && !html && !cargo)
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
        } else if let Some(ui) = &ui {
            built_ui = self
                .build_ui(root, ui, &static_dir, req.env, cargo, &mut log)
                .await?;
        } else if root.join("public").is_dir() {
            lacho_core::builder::copy_dir(&root.join("public"), &static_dir).await?;
            log.push_str("static: public/\n");
        }

        if cargo {
            let Some(cfg) = &self.rust else {
                bail!("this server does not build Rust guests; deploy a compiled guest.wasm (lacho.json \"guest\")");
            };
            let target = self.cache.join("rust").join(req.app_id);
            tokio::fs::create_dir_all(&target).await?;
            rust::build(cfg, &target, root, req.stage, &mut log, req.on_log).await?;
        }

        Ok(BuildOutput {
            options: DeployOptions {
                spa: project.spa.unwrap_or(built_ui && !cargo),
                static_prefixes: project.static_prefixes,
                guest_prefixes: project.guest_prefixes,
                not_found: project.not_found,
            },
            cdn: project.cdn.unwrap_or(true),
            log,
        })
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
        let server_dir = match server_rel {
            Some(rel) => {
                let dir = lacho_core::builder::inside(root, rel)?;
                if !dir.join("Cargo.toml").is_file() {
                    bail!("{rel} has no Cargo.toml");
                }
                Some(dir)
            }
            None => None,
        };
        let ui_project = match ui_rel {
            Some(rel) => {
                let ui_root = lacho_core::builder::inside(root, rel)?;
                let output = server_dir
                    .as_ref()
                    .and_then(|crate_dir| spa::output_beside(root, crate_dir, &ui_root))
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
                .build_ui(
                    root,
                    ui,
                    &static_dir,
                    req.env,
                    server_dir.is_some(),
                    &mut log,
                )
                .await?;
        }
        if let Some(dir) = &server_dir {
            let Some(cfg) = &self.rust else {
                bail!("this server does not build Rust guests; deploy a compiled guest.wasm (lacho.json \"guest\")");
            };
            let target = self.cache.join("rust").join(req.app_id);
            tokio::fs::create_dir_all(&target).await?;
            rust::build(cfg, &target, dir, req.stage, &mut log, req.on_log).await?;
        }
        Ok(BuildOutput {
            options: DeployOptions {
                spa: project.spa.unwrap_or(built_ui && server_dir.is_none()),
                static_prefixes: project.static_prefixes.clone(),
                guest_prefixes: project.guest_prefixes.clone(),
                not_found: project.not_found.clone(),
            },
            cdn: project.cdn.unwrap_or(true),
            log,
        })
    }

    /// Write the UI into the directory the program names, then copy it to
    /// the stage. Cargo runs after this, so an embed sees the built files.
    async fn build_ui(
        &self,
        project: &std::path::Path,
        ui: &UiProject,
        static_dir: &std::path::Path,
        env: &std::collections::HashMap<String, String>,
        cargo: bool,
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
        if cargo {
            log.push_str(&format!("ui: {rel_root}/ has no index.html\n"));
            return Ok(false);
        }
        bail!("{rel_root}/ has no index.html");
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

fn default_ui_output(ui_root: &std::path::Path) -> std::path::PathBuf {
    let text = std::fs::read_to_string(ui_root.join("package.json")).unwrap_or_default();
    ui_root.join(if text.contains("react-scripts") {
        "build"
    } else {
        "dist"
    })
}
