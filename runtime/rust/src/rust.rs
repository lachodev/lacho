//! Rust guests: `cargo build --target wasm32-wasip3` into a per-app target
//! directory that survives deploys, so rebuilds only compile what changed.
//! Cargo runs with a scrubbed environment; app secrets never reach it.

use std::{
    path::{Path, PathBuf},
    process::Stdio,
    time::{Duration, Instant},
};

use anyhow::{bail, Context};
use tokio::io::{AsyncBufReadExt, BufReader};

const TARGET: &str = "wasm32-wasip3";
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
    on_log: Option<&(dyn Fn(&str) + Send + Sync)>,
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
    let meta = if socket {
        Some(cargo_metadata(cfg, root).await?)
    } else {
        None
    };
    let socket2 = meta.as_ref().and_then(|meta| resolved_pkg(meta, "socket2"));
    let sqlite = meta
        .as_ref()
        .and_then(|meta| resolved_pkg(meta, "libsqlite3-sys"));
    let random = meta
        .as_ref()
        .map(|meta| resolved_versions(meta, "getrandom"))
        .unwrap_or_default();
    let host_api = socket || socket2.is_some() || sqlite.is_some();
    let patched = host_api || random.iter().any(|v| v.starts_with("0.2.") || v.starts_with("0.3."));
    let _lock = patched.then(|| LockRestore::capture(&root.join("Cargo.lock")));
    if !patched && root.join("Cargo.lock").is_file() {
        cmd.arg("--locked");
    }
    if host_api {
        prepare_host_api(target_dir).await?;
    }
    if socket {
        let tokio_pkg = meta
            .as_ref()
            .and_then(|meta| resolved_pkg(meta, "tokio"))
            .context("the app does not depend on tokio")?;
        let shim = prepare_tokio_shim(target_dir, &tokio_pkg.0, &tokio_pkg.1).await?;
        cmd.arg("--config").arg(format!(
            "patch.crates-io.tokio.path={}",
            serde_json::to_string(&shim.to_string_lossy())?
        ));
    }
    if let Some((version, _)) = socket2 {
        let shim = prepare_socket2_shim(target_dir, &version).await?;
        cmd.arg("--config").arg(format!(
            "patch.crates-io.socket2.path={}",
            serde_json::to_string(&shim.to_string_lossy())?
        ));
    }
    if let Some((version, _)) = sqlite {
        let shim = prepare_libsqlite3_shim(target_dir, &version).await?;
        cmd.arg("--config").arg(format!(
            "patch.crates-io.libsqlite3-sys.path={}",
            serde_json::to_string(&shim.to_string_lossy())?
        ));
    }
    for version in &random {
        let Some(which) = (if version.starts_with("0.2.") {
            Some("02")
        } else if version.starts_with("0.3.") {
            Some("03")
        } else {
            None
        }) else {
            continue;
        };
        let shim = prepare_getrandom_shim(target_dir, version, which).await?;
        let key = format!("getrandom{which}");
        cmd.arg("--config").arg(format!(
            "patch.crates-io.{key}.package=\"getrandom\""
        ));
        cmd.arg("--config").arg(format!(
            "patch.crates-io.{key}.path={}",
            serde_json::to_string(&shim.to_string_lossy())?
        ));
    }
    let (thread_obj, thread_start) = prepare_thread_shim(target_dir).await?;
    let rustflags = serde_json::to_string(&vec![
        "-C".to_string(),
        format!("link-arg={}", thread_obj.display()),
        "-C".to_string(),
        format!("link-arg={}", thread_start.display()),
        "-C".to_string(),
        "link-arg=--wrap=__wasilibc_futex_wait".to_string(),
        "-C".to_string(),
        "link-arg=--wrap=__wasilibc_futex_wake".to_string(),
    ])?;
    cmd.arg("--config")
        .arg(format!("target.{TARGET}.rustflags={rustflags}"));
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
    let stderr = child.stderr.take().unwrap();
    let manifest_real = std::fs::canonicalize(&manifest).unwrap_or(manifest.clone());

    // Both pipes have to be drained together. Reading stdout to the end first
    // fills the stderr pipe and cargo blocks until the deadline.
    let run = async {
        let stdout_read = async {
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
            anyhow::Ok((wasm, diagnostics))
        };
        let stderr_read = async {
            let mut lines = BufReader::new(stderr).lines();
            let mut err = String::new();
            while let Some(line) = lines.next_line().await? {
                if let Some(on_log) = on_log {
                    on_log(&line);
                }
                if err.len() < MAX_LOG {
                    err.push_str(&line);
                    err.push('\n');
                }
            }
            anyhow::Ok(err)
        };
        let ((wasm, diagnostics), err) = tokio::try_join!(stdout_read, stderr_read)?;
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
        lacho_web::elapsed(t)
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

async fn prepare_host_api(target_dir: &Path) -> anyhow::Result<()> {
    let dest = target_dir.join("lacho-platform-host");
    if dest.join("src/lib.rs").is_file() {
        return Ok(());
    }
    tokio::fs::create_dir_all(dest.join("src")).await?;
    tokio::fs::copy(
        Path::new(env!("CARGO_MANIFEST_DIR")).join("shims/src/host_api.rs"),
        dest.join("src/lib.rs"),
    )
    .await?;
    tokio::fs::write(
        dest.join("Cargo.toml"),
        r#"[package]
name = "lacho-platform-host"
version = "0.1.0"
edition = "2021"
publish = false

[workspace]

[dependencies]
wit-bindgen = "0.63"
"#,
    )
    .await?;
    Ok(())
}

async fn prepare_tokio_shim(
    target_dir: &Path,
    version: &str,
    tokio_src: &Path,
) -> anyhow::Result<PathBuf> {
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
lacho-platform-host = {{ path = "../lacho-platform-host" }}
"#,
        serde_json::to_string(&upstream.to_string_lossy())?
    );
    tokio::fs::write(dest.join("Cargo.toml"), manifest).await?;
    Ok(dest)
}

async fn prepare_libsqlite3_shim(target_dir: &Path, version: &str) -> anyhow::Result<PathBuf> {
    let dest = target_dir.join("lacho-libsqlite3-sys");
    if dest.exists() {
        tokio::fs::remove_dir_all(&dest).await.ok();
    }
    let src = dest.join("src");
    tokio::fs::create_dir_all(&src).await?;
    let shim_src = Path::new(env!("CARGO_MANIFEST_DIR")).join("shims/libsqlite3-sys/src");
    for name in ["lib.rs", "error.rs"] {
        tokio::fs::copy(shim_src.join(name), src.join(name)).await?;
    }
    let manifest = format!(
        r#"[package]
name = "libsqlite3-sys"
version = "{version}"
edition = "2021"
publish = false

[workspace]

[lib]
name = "libsqlite3_sys"

[features]
default = []
bundled = []
bundled_bindings = []
pkg-config = []
vcpkg = []
bundled-sqlcipher = []
bundled-sqlcipher-vendored-openssl = []
bundled-windows = []
buildtime_bindgen = []
in_gecko = []
loadable_extension = []
preupdate_hook = []
session = []
sqlcipher = []
unlock_notify = []
wasm32-wasi-vfs = []
with-asan = []

[dependencies]
lacho-platform-host = {{ path = "../lacho-platform-host" }}
"#
    );
    tokio::fs::write(dest.join("Cargo.toml"), manifest).await?;
    Ok(dest)
}

/// `std::thread::spawn` calls `pthread_create`. The wasip3 libc stub returns
/// ENOTSUP. This object replaces that stub and parks on the component-model
/// thread primitives instead of an OS thread.
async fn prepare_thread_shim(target_dir: &Path) -> anyhow::Result<(PathBuf, PathBuf)> {
    let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("shims/thread/src/lib.rs");
    let start_src = Path::new(env!("CARGO_MANIFEST_DIR")).join("shims/thread/src/start.s");
    let obj = target_dir.join("lacho-thread.o");
    let start = target_dir.join("lacho-thread-start.o");
    let src_time = std::fs::metadata(&src)?.modified()?;
    let start_time = std::fs::metadata(&start_src)?.modified()?;
    let fresh = |path: &Path, src_mtime| match std::fs::metadata(path) {
        Ok(meta) => meta.modified().is_ok_and(|t| t >= src_mtime),
        Err(_) => false,
    };
    if fresh(&obj, src_time) && fresh(&start, start_time) {
        return Ok((obj, start));
    }
    tokio::fs::create_dir_all(target_dir).await?;
    compile_thread_obj(&obj, &src).await?;
    compile_thread_start(&start, &start_src).await?;
    Ok((obj, start))
}

async fn compile_thread_obj(obj: &Path, src: &Path) -> anyhow::Result<()> {
    let mut cmd = tokio::process::Command::new("rustc");
    cmd.env_clear();
    for k in KEEP_ENV {
        if let Some(v) = std::env::var_os(k) {
            cmd.env(k, v);
        }
    }
    cmd.args([
        "--target",
        TARGET,
        "--edition",
        "2021",
        "--crate-type",
        "lib",
        "--emit",
        "obj",
        "-C",
        "panic=abort",
        "-o",
    ])
    .arg(obj)
    .arg(src)
    .stdin(Stdio::null())
    .stdout(Stdio::piped())
    .stderr(Stdio::piped());
    let out = cmd.output().await.context("rustc thread shim")?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr);
        bail!("thread shim failed to compile:\n{err}");
    }
    Ok(())
}

/// The thread entry has to run before any Rust prologue. `start.s` asks the
/// WASI task hook for a stack and thread-local storage, then calls the body.
async fn compile_thread_start(obj: &Path, src: &Path) -> anyhow::Result<()> {
    let mut cmd = tokio::process::Command::new("clang");
    cmd.env_clear();
    for k in KEEP_ENV {
        if let Some(v) = std::env::var_os(k) {
            cmd.env(k, v);
        }
    }
    cmd.args(["--target=wasm32-unknown-unknown", "-c", "-o"])
        .arg(obj)
        .arg(src)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let out = cmd.output().await.context("clang thread entry")?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr);
        bail!("thread entry failed to assemble:\n{err}");
    }
    Ok(())
}

/// `getrandom` 0.2 calls preview 1 `random_get`. 0.3.4 does not compile on
/// preview 3 at all. 0.4 already imports `wasi:random/random@0.3.0`, so it
/// stays as published. The two older lines are replaced with that same import.
async fn prepare_getrandom_shim(
    target_dir: &Path,
    version: &str,
    which: &str,
) -> anyhow::Result<PathBuf> {
    let dest = target_dir.join(format!("lacho-getrandom{which}"));
    if dest.exists() {
        tokio::fs::remove_dir_all(&dest).await.ok();
    }
    let src = dest.join("src");
    tokio::fs::create_dir_all(&src).await?;
    let shim_src = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join(format!("shims/getrandom{which}/src/lib.rs"));
    tokio::fs::copy(&shim_src, src.join("lib.rs")).await?;
    let features = if which == "02" {
        "custom = []\njs = []\nlinux_disable_fallback = []\nrdrand = []\nrustc-dep-of-std = []\nstd = []\ntest-in-browser = []\n"
    } else {
        "std = []\nwasm_js = []\n"
    };
    let manifest = format!(
        r#"[package]
name = "getrandom"
version = "{version}"
edition = "2021"
publish = false

[workspace]

[features]
{features}
"#
    );
    tokio::fs::write(dest.join("Cargo.toml"), manifest).await?;
    Ok(dest)
}

async fn prepare_socket2_shim(target_dir: &Path, version: &str) -> anyhow::Result<PathBuf> {
    let dest = target_dir.join("lacho-socket2");
    if dest.exists() {
        tokio::fs::remove_dir_all(&dest).await.ok();
    }
    let src = dest.join("src");
    tokio::fs::create_dir_all(&src).await?;
    let shim_src = Path::new(env!("CARGO_MANIFEST_DIR")).join("shims/socket2-shim/src/lib.rs");
    tokio::fs::copy(&shim_src, src.join("lib.rs")).await?;
    tokio::fs::copy(
        Path::new(env!("CARGO_MANIFEST_DIR")).join("shims/src/lib.rs"),
        src.join("classify.rs"),
    )
    .await?;
    let manifest = format!(
        r#"[package]
name = "socket2"
version = "{version}"
edition = "2021"
publish = false

[workspace]

[features]
all = []

[dependencies]
lacho-platform-host = {{ path = "../lacho-platform-host" }}
"#
    );
    tokio::fs::write(dest.join("Cargo.toml"), manifest).await?;
    Ok(dest)
}

fn resolved_versions(meta: &serde_json::Value, name: &str) -> Vec<String> {
    let resolved: std::collections::HashSet<&str> = meta["resolve"]["nodes"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|n| n["id"].as_str())
        .collect();
    let mut versions: Vec<String> = meta["packages"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|p| {
            p["name"].as_str() == Some(name) && p["id"].as_str().is_some_and(|id| resolved.contains(id))
        })
        .filter_map(|p| p["version"].as_str().map(str::to_string))
        .collect();
    versions.sort();
    versions.dedup();
    versions
}

fn resolved_pkg(meta: &serde_json::Value, name: &str) -> Option<(String, PathBuf)> {
    let resolved: std::collections::HashSet<&str> = meta["resolve"]["nodes"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|n| n["id"].as_str())
        .collect();
    let pkg = meta["packages"].as_array().and_then(|packages| {
        packages.iter().find(|p| {
            p["name"].as_str() == Some(name)
                && p["id"].as_str().is_some_and(|id| resolved.contains(id))
        })
    })?;
    let version = pkg["version"].as_str()?.to_string();
    let manifest = PathBuf::from(pkg["manifest_path"].as_str()?);
    let src = manifest.parent()?.to_path_buf();
    Some((version, src))
}

async fn cargo_metadata(cfg: &RustConfig, root: &Path) -> anyhow::Result<serde_json::Value> {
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
    serde_json::from_slice(&out.stdout).context("parse cargo metadata")
}
