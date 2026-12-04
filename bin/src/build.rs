//! `lacho build`: build an app here exactly as a deploy builds it on the
//! server, link its engines and compile it for the server's CPU, and pack
//! the result. `lacho deploy --build-here` sends that package: the server
//! installs it and compiles nothing, so it needs no Rust, Go or npm.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{bail, Context, Result};
use lacho_core::builder::{BuildRequest, Builder};
use lacho_core::package::{self, Package};

use crate::settings::Settings;

#[derive(Clone)]
pub struct BuildArgs {
    pub dir: PathBuf,
    pub out: PathBuf,
    /// The engines to link into the guest: the app's addons.
    pub addons: Vec<String>,
    /// Target triple to compile for. `None`: this machine.
    pub target: Option<String>,
    /// Name for the build cache (each app keeps its own).
    pub app: String,
}

/// The builder of `lacho.toml` when there is one, else Rust and Go from
/// `PATH`, with a cache under `~/.cache/lacho`.
fn builder(settings: Option<&Settings>) -> lacho_builder::SourceBuilder {
    let (cache, rust, go) = match settings {
        Some(s) => (s.builder.cache.clone(), s.builder.rust.clone(), s.builder.go.clone()),
        None => {
            let home = std::env::var_os("HOME").map(PathBuf::from).unwrap_or_else(std::env::temp_dir);
            (
                home.join(".cache/lacho/builder"),
                Some(lacho_builder::RustConfig::default()),
                Some(lacho_go::GoConfig::default()),
            )
        }
    };
    let mut builder = lacho_builder::SourceBuilder::new(cache.clone());
    if let Some(rust) = rust {
        builder = builder.with_rust(rust);
    }
    builder.language(Arc::new(lacho_go::GoLanguage::new(cache, go)))
}

/// An empty directory at `out`: a new one, or an old package replaced.
fn fresh_out(out: &Path) -> Result<()> {
    if out.exists() {
        let empty = std::fs::read_dir(out)?.next().is_none();
        if !empty && !out.join(package::FILE).is_file() {
            bail!("{} is not empty and holds no package: choose another --out", out.display());
        }
        std::fs::remove_dir_all(out).with_context(|| format!("remove {}", out.display()))?;
    }
    std::fs::create_dir_all(out).with_context(|| format!("create {}", out.display()))
}

pub async fn build(a: &BuildArgs, settings: Option<&Settings>) -> Result<Package> {
    let source = a.dir.canonicalize().with_context(|| format!("{}", a.dir.display()))?;
    fresh_out(&a.out)?;
    // The bundler resolves a relative output against the project it builds,
    // which is the temporary copy below: the assets would go with it.
    let out = a.out.canonicalize().with_context(|| format!("{}", a.out.display()))?;
    let a = &BuildArgs { out, dir: source.clone(), ..a.clone() };
    // Built from a copy, as the server builds a checkout: not inside
    // whatever project or workspace holds it here.
    let work = std::env::temp_dir().join(format!("lacho-build-{}", uuid::Uuid::new_v4()));
    lacho_core::builder::copy_source(&source, &work).await?;
    let result = build_in(a, &work, settings).await;
    let _ = std::fs::remove_dir_all(&work);
    result
}

async fn build_in(a: &BuildArgs, dir: &Path, settings: Option<&Settings>) -> Result<Package> {
    let dir = dir.to_path_buf();
    let target = a.target.clone().unwrap_or_else(package::host_target);
    let env = HashMap::new();
    let deploy_id = uuid::Uuid::new_v4().to_string();
    let log = |line: &str| eprintln!("{line}");
    let built = builder(settings)
        .build(BuildRequest {
            org_id: "local",
            app_id: &a.app,
            deploy_id: &deploy_id,
            project_root: &dir,
            stage: &a.out,
            env: &env,
            server: None,
            ui: None,
            on_log: Some(&log),
        })
        .await?;
    let raw_path = a.out.join("guest.wasm");
    if raw_path.is_file() {
        let (out, addons, target2) = (a.out.clone(), a.addons.clone(), target.clone());
        tokio::task::spawn_blocking(move || -> Result<()> {
            let raw = std::fs::read(&raw_path)?;
            let engine = lacho_runtime::build_engine_for(1, Some(&target2))?;
            lacho_runtime::package_guest(&engine, &raw, &addons, &out)?;
            std::fs::remove_file(&raw_path)?;
            Ok(())
        })
        .await??;
        eprintln!("guest: linked with {:?}, compiled for {target}", a.addons);
    }
    let p = Package {
        format: package::FORMAT,
        lacho: lacho_runtime::LACHO_BUILD.to_string(),
        target,
        addons: a.addons.clone(),
        options: built.options,
        cdn: built.cdn,
        log: built.log,
    };
    std::fs::write(a.out.join(package::FILE), serde_json::to_vec_pretty(&p)?)?;
    eprintln!("package: {}", a.out.display());
    Ok(p)
}

/// Build `dir` here for the server behind `c` (its Lacho, its CPU, the
/// app's addons) and send the package. The deploy's lines go to `lines`
/// when given, else to the terminal.
pub async fn deploy_here(
    c: &crate::client::Client,
    app: &str,
    dir: &Path,
    follow: bool,
    settings: Option<&Settings>,
    lines: Option<&mut Vec<String>>,
) -> Result<bool> {
    let status = c.call("system.status", Default::default()).await?;
    let server = status["lacho"].as_str().unwrap_or("");
    if server != lacho_runtime::LACHO_BUILD {
        bail!(
            "the server is Lacho {server}, this is Lacho {}: a package runs only on the Lacho that built it. Deploy without building here, or use the server's Lacho here",
            lacho_runtime::LACHO_BUILD
        );
    }
    let target = status["target"].as_str().map(str::to_string);
    let mut args = serde_json::Map::new();
    args.insert("app".into(), serde_json::json!(app));
    let listed = c.call("addons.list", args).await?;
    let addons: Vec<String> = listed["items"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|a| a["kind"].as_str().map(str::to_string))
        .collect();
    let out = std::env::temp_dir().join(format!("lacho-package-{}", uuid::Uuid::new_v4()));
    let args = BuildArgs { dir: dir.to_path_buf(), out: out.clone(), addons, target, app: app.to_string() };
    let sent = match build(&args, settings).await {
        Ok(_) => c.deploy_into(app, &out, follow, lines).await,
        Err(e) => Err(e),
    };
    let _ = std::fs::remove_dir_all(&out);
    sent
}
