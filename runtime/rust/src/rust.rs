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
    let socket = is_socket_guest(root);
    let _lock = socket.then(|| LockRestore::capture(&root.join("Cargo.lock")));
    if !socket && root.join("Cargo.lock").is_file() {
        cmd.arg("--locked");
    }
    if socket {
        let shim = prepare_tokio_shim(cfg, target_dir, root).await?;
        cmd.arg("--config").arg(format!(
            "patch.crates-io.tokio.path={}",
            serde_json::to_string(&shim.to_string_lossy())?
        ));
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
                    let kinds = msg["target"]["kind"].as_array();
                    let wanted = if socket {
                        kinds.is_some_and(|k| k.iter().any(|k| k == "bin"))
                    } else {
                        kinds.is_some_and(|k| k.iter().any(|k| k == "cdylib"))
                    };
                    if ours && wanted {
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
            "{} has no {} target",
            lacho_core::builder::rel(root, &manifest),
            if socket {
                "bin (src/main.rs)"
            } else {
                "cdylib; add `[lib] crate-type = [\"cdylib\"]`"
            }
        ),
        _ => bail!(
            "{} builds more than one wasm target",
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

/// A bin whose crate is not a cdylib. The host runs `_start` and answers
/// `tokio::net`. A cdylib keeps the existing guest exports.
fn copy_dir(from: &Path, to: &Path) -> anyhow::Result<()> {
    std::fs::create_dir_all(to)?;
    for entry in std::fs::read_dir(from).with_context(|| format!("read {}", from.display()))? {
        let entry = entry?;
        let dest = to.join(entry.file_name());
        if entry.file_type()?.is_dir() {
            copy_dir(&entry.path(), &dest)?;
        } else {
            std::fs::copy(entry.path(), dest)?;
        }
    }
    Ok(())
}

fn is_socket_guest(root: &Path) -> bool {
    let manifest = std::fs::read_to_string(root.join("Cargo.toml")).unwrap_or_default();
    !manifest.contains("cdylib") && root.join("src/main.rs").is_file()
}

struct LockRestore {
    path: PathBuf,
    bytes: Option<Vec<u8>>,
}

impl LockRestore {
    fn capture(path: &Path) -> Self {
        Self {
            path: path.to_path_buf(),
            bytes: std::fs::read(path).ok(),
        }
    }
}

impl Drop for LockRestore {
    fn drop(&mut self) {
        match &self.bytes {
            Some(bytes) => {
                let _ = std::fs::write(&self.path, bytes);
            }
            None => {
                let _ = std::fs::remove_file(&self.path);
            }
        }
    }
}

async fn prepare_tokio_shim(
    cfg: &RustConfig,
    target_dir: &Path,
    root: &Path,
) -> anyhow::Result<PathBuf> {
    let (version, tokio_src) = tokio_source(cfg, root).await?;
    let upstream = target_dir.join(format!("tokio-real-{version}"));
    if !upstream.join("src/lib.rs").is_file() {
        copy_dir(&tokio_src, &upstream)?;
        let manifest_path = upstream.join("Cargo.toml");
        let manifest = std::fs::read_to_string(&manifest_path)?;
        let manifest = manifest.replacen("name = \"tokio\"", "name = \"tokio_real\"", 2);
        std::fs::write(&manifest_path, manifest)?;
    }
    let dest = target_dir.join("lacho-tokio");
    if dest.exists() {
        tokio::fs::remove_dir_all(&dest).await.ok();
    }
    let src = dest.join("src");
    tokio::fs::create_dir_all(&src).await?;
    let shim_src = Path::new(env!("CARGO_MANIFEST_DIR")).join("shims/tokio-shim/src");
    for entry in
        std::fs::read_dir(&shim_src).with_context(|| format!("read {}", shim_src.display()))?
    {
        let entry = entry?;
        if entry.path().extension().is_some_and(|ext| ext == "rs") {
            tokio::fs::copy(entry.path(), src.join(entry.file_name())).await?;
        }
    }
    tokio::fs::copy(
        Path::new(env!("CARGO_MANIFEST_DIR")).join("shims/src/lib.rs"),
        src.join("classify.rs"),
    )
    .await?;
    let manifest = format!(
        r#"[package]
name = "tokio"
version = "{version}"
edition = "2021"
publish = false

[workspace]

[features]
default = []
fs = []
full = ["fs", "io-std", "io-util", "macros", "net", "parking_lot", "process", "rt", "rt-multi-thread", "signal", "sync", "time"]
io-std = []
io-uring = []
io-util = ["tokio_real/io-util"]
macros = ["tokio_real/macros", "dep:tokio-macros"]
net = ["tokio_real/io-util"]
parking_lot = []
process = []
rt = ["tokio_real/rt"]
rt-multi-thread = ["rt"]
schedule-latency = []
signal = []
sync = ["tokio_real/sync"]
taskdump = []
test-util = ["rt", "sync", "time"]
time = ["tokio_real/time"]

[dependencies]
tokio_real = {{ path = {}, default-features = false }}
tokio-macros = {{ version = "2", optional = true }}
"#,
        serde_json::to_string(&upstream.to_string_lossy())?
    );
    tokio::fs::write(dest.join("Cargo.toml"), manifest).await?;
    Ok(dest)
}

async fn tokio_source(cfg: &RustConfig, root: &Path) -> anyhow::Result<(String, PathBuf)> {
    let mut cmd = tokio::process::Command::new(&cfg.cargo);
    cmd.env_clear();
    for k in KEEP_ENV {
        if let Some(v) = std::env::var_os(k) {
            cmd.env(k, v);
        }
    }
    cmd.args([
        "metadata",
        "--format-version",
        "1",
        "--filter-platform",
        TARGET,
        "--manifest-path",
    ])
    .arg(root.join("Cargo.toml"))
    .stdin(Stdio::null())
    .stdout(Stdio::piped())
    .stderr(Stdio::piped());
    let out = cmd.output().await.context("cargo metadata")?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr);
        bail!("cargo metadata failed:\n{err}");
    }
    let meta: serde_json::Value =
        serde_json::from_slice(&out.stdout).context("parse cargo metadata")?;
    let resolved: std::collections::HashSet<&str> = meta["resolve"]["nodes"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|n| n["id"].as_str())
        .collect();
    let pkg = meta["packages"]
        .as_array()
        .and_then(|packages| {
            packages.iter().find(|p| {
                p["name"].as_str() == Some("tokio")
                    && p["id"].as_str().is_some_and(|id| resolved.contains(id))
            })
        })
        .context("the app does not depend on tokio")?;
    let version = pkg["version"]
        .as_str()
        .context("tokio version")?
        .to_string();
    let manifest = PathBuf::from(pkg["manifest_path"].as_str().context("tokio manifest")?);
    let src = manifest.parent().context("tokio source")?.to_path_buf();
    Ok((version, src))
}
