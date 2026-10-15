//! Rust guests: `cargo build --target wasm32-wasip1` into a per-app target
//! directory that survives deploys, so rebuilds only compile what changed.
//! Cargo runs with a scrubbed environment; app secrets never reach it.

use std::{
    path::{Path, PathBuf},
    process::Stdio,
    time::{Duration, Instant},
};

use anyhow::{bail, Context};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, BufReader};

const TARGET: &str = "wasm32-wasip1";
const KEEP_ENV: &[&str] = &[
    "PATH",
    "HOME",
    "CARGO_HOME",
    "RUSTUP_HOME",
    "RUSTUP_TOOLCHAIN",
    "TMPDIR",
];
const MAX_LOG: usize = 16 << 10;

#[derive(Debug, Clone)]
pub struct RustConfig {
    pub cargo: PathBuf,
    /// Local `lacho-sdk` checkout patched over the crates.io one.
    pub sdk: Option<PathBuf>,
    pub timeout: Duration,
}

impl Default for RustConfig {
    fn default() -> Self {
        Self {
            cargo: "cargo".into(),
            sdk: None,
            timeout: Duration::from_secs(600),
        }
    }
}

pub async fn build(
    cfg: &RustConfig,
    target_dir: &Path,
    root: &Path,
    stage: &Path,
    log: &mut String,
) -> anyhow::Result<()> {
    let t = Instant::now();
    let manifest = root.join("Cargo.toml");
    let mut cmd = tokio::process::Command::new(&cfg.cargo);
    cmd.env_clear();
    for k in KEEP_ENV {
        if let Some(v) = std::env::var_os(k) {
            cmd.env(k, v);
        }
    }
    cmd.env("CARGO_TARGET_DIR", target_dir)
        .env("CARGO_TERM_COLOR", "never")
        .arg("build")
        .arg("--release")
        .args(["--target", TARGET])
        .arg("--manifest-path")
        .arg(&manifest)
        .args(["--message-format", "json-render-diagnostics"]);
    if root.join("Cargo.lock").is_file() {
        cmd.arg("--locked");
    }
    if let Some(sdk) = &cfg.sdk {
        cmd.arg("--config").arg(format!(
            "patch.crates-io.lacho-sdk.path={}",
            serde_json::to_string(&sdk.to_string_lossy())?
        ));
    }
    cmd.current_dir(root)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);

    let mut child = cmd
        .spawn()
        .with_context(|| format!("run {}", cfg.cargo.display()))?;
    let stdout = child.stdout.take().unwrap();
    let mut stderr = child.stderr.take().unwrap();
    let manifest_real = std::fs::canonicalize(&manifest).unwrap_or(manifest.clone());

    let run = async {
        let mut lines = BufReader::new(stdout).lines();
        let mut wasm = Vec::new();
        let mut diagnostics = String::new();
        while let Some(line) = lines.next_line().await? {
            let Ok(msg) = serde_json::from_str::<serde_json::Value>(&line) else {
                continue;
            };
            match msg["reason"].as_str() {
                Some("compiler-message") => {
                    if let Some(r) = msg["message"]["rendered"].as_str() {
                        if diagnostics.len() < MAX_LOG {
                            diagnostics.push_str(r);
                        }
                    }
                }
                Some("compiler-artifact") => {
                    let ours = msg["manifest_path"]
                        .as_str()
                        .map(|p| std::fs::canonicalize(p).unwrap_or(p.into()) == manifest_real)
                        .unwrap_or(false);
                    let cdylib = msg["target"]["kind"]
                        .as_array()
                        .is_some_and(|k| k.iter().any(|k| k == "cdylib"));
                    if ours && cdylib {
                        for f in msg["filenames"].as_array().into_iter().flatten() {
                            if let Some(f) = f.as_str().filter(|f| f.ends_with(".wasm")) {
                                wasm.push(PathBuf::from(f));
                            }
                        }
                    }
                }
                _ => {}
            }
        }
        let mut err = String::new();
        stderr.read_to_string(&mut err).await?;
        let status = child.wait().await?;
        anyhow::Ok((status, wasm, diagnostics, err))
    };
    let (status, wasm, diagnostics, err) = match tokio::time::timeout(cfg.timeout, run).await {
        Ok(r) => r?,
        Err(_) => bail!("cargo build timed out after {}s", cfg.timeout.as_secs()),
    };
    if !status.success() {
        let mut detail = if diagnostics.is_empty() {
            err
        } else {
            diagnostics
        };
        detail.truncate(MAX_LOG);
        bail!("cargo build failed:\n{detail}");
    }
    let wasm = match wasm.as_slice() {
        [one] => one,
        [] => bail!(
            "{} has no cdylib target; add `[lib] crate-type = [\"cdylib\"]`",
            lacho_core::builder::rel(root, &manifest)
        ),
        _ => bail!(
            "{} builds more than one cdylib",
            lacho_core::builder::rel(root, &manifest)
        ),
    };
    tokio::fs::copy(wasm, stage.join("guest.wasm"))
        .await
        .with_context(|| format!("copy {}", wasm.display()))?;
    let size = tokio::fs::metadata(stage.join("guest.wasm")).await?.len();
    log.push_str(&format!(
        "rust: {} ({} KiB) in {}\n",
        wasm.file_name().unwrap_or_default().to_string_lossy(),
        size / 1024,
        crate::npm::elapsed(t)
    ));
    Ok(())
}
