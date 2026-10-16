//! The Rust language runtime.
//!
//! The host runs a WebAssembly guest, keeps the app's files, and answers
//! a connection with an addon. This crate is the piece that knows the
//! program is Rust: it compiles the guest, bundles a browser frontend
//! (`index.html` and `package.json`), and the shims in `shims/` sit under
//! the program's own sockets and files.
//!
//! A project with `index.html` and `package.json` gets its lockfile
//! installed and is bundled with rolldown and lightningcss. A project
//! with `Cargo.toml` is compiled to a wasm guest. Both together make a
//! hybrid app. A bare `index.html` site is served as-is. Anything that
//! names its output in `lacho.json`, or has no sources, is deployed as
//! prebuilt output.

mod barrel;
mod css;
mod npm;
mod pnpm;
mod rust;
mod web;

use std::{path::PathBuf, time::Instant};

use anyhow::bail;
use async_trait::async_trait;
use lacho_core::builder::{BuildOutput, BuildRequest, Builder, PrebuiltBuilder, ProjectFile};
use lacho_runtime::DeployOptions;

pub(crate) use lacho_core::builder::{inside, rel};
pub use rust::RustConfig;
pub use web::PUBLIC_ENV_PREFIXES;

/// Files of a plain site that are never served.
const SITE_SKIP: &[&str] = &[".git", "lacho.json", "node_modules", "target"];

pub struct SourceBuilder {
    cache: PathBuf,
    npm: npm::Npm,
    rust: Option<RustConfig>,
}

impl SourceBuilder {
    pub fn new(cache: PathBuf) -> Self {
        let http = reqwest::Client::builder()
            .user_agent(concat!("lacho/", env!("CARGO_PKG_VERSION")))
            .connect_timeout(std::time::Duration::from_secs(10))
            .timeout(std::time::Duration::from_secs(120))
            .build()
            .expect("http client");
        Self {
            npm: npm::Npm::new(&cache, http),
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
        let html = root.join("index.html").is_file();
        let node = root.join("package.json").is_file();
        let cargo = root.join("Cargo.toml").is_file();
        if node && !html && !cargo && project.guest.is_none() && project.static_dir.is_none() {
            let built = root.join("guest.wasm").is_file()
                || ["dist", "build", "out"]
                    .iter()
                    .any(|dir| root.join(dir).is_dir());
            if !built {
                bail!(
                    "this server does not run Node. An app is a Rust axum guest (Cargo.toml, src/main.rs, tokio::net::TcpListener::bind, axum::serve), a static site (index.html), or a browser frontend (index.html and package.json). Built files can be guest.wasm, dist/, build/, or out/, or named in lacho.json"
                );
            }
        }
        if project.guest.is_some() || project.static_dir.is_some() || !(html || cargo) {
            return PrebuiltBuilder.build(req).await;
        }

        let static_dir = req.stage.join("static");
        let mut log = String::new();
        if html && node {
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
                    npm::elapsed(t)
                ));
            }
            web::build(root, &static_dir, req.env, &mut log).await?;
        } else if html {
            copy_site(root, &static_dir).await?;
            log.push_str("static: ./\n");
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
            rust::build(cfg, &target, root, req.stage, &mut log).await?;
        }

        Ok(BuildOutput {
            options: DeployOptions {
                spa: project.spa.unwrap_or(html && node && !cargo),
                static_prefixes: project.static_prefixes,
                guest_prefixes: project.guest_prefixes,
                not_found: project.not_found,
            },
            cdn: project.cdn.unwrap_or(true),
            log,
        })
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
