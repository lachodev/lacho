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

/// cdylib (SDK) guests.
const TARGET: &str = "wasm32-wasip3";
/// Socket guests (a normal `src/main.rs` bin): a WASI preview 1 core module
/// importing `lacho_host.*` like a Go guest, so the engines the app attached
/// can be linked into it and its memory image can sleep and wake.
const SOCKET_TARGET: &str = "wasm32-wasip1";
const KEEP_ENV: &[&str] = &[
    "PATH",
    "HOME",
    "CARGO_HOME",
    "RUSTUP_HOME",
    "RUSTUP_TOOLCHAIN",
    "TMPDIR",
];
/// Build log kept for the user. Large enough for a linker error after its command line.
const MAX_LOG: usize = 64 << 10;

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
    let socket = is_socket_guest(root);
    let target = if socket { SOCKET_TARGET } else { TARGET };
    cmd.env("CARGO_TARGET_DIR", target_dir)
        .env("CARGO_TERM_COLOR", "never")
        .arg("build")
        .arg("--release")
        .args(["--target", target])
        .arg("--manifest-path")
        .arg(&manifest)
        .args(["--message-format", "json-render-diagnostics"]);
    let meta = if socket {
        Some(cargo_metadata(cfg, root).await?)
    } else {
        None
    };
    let socket2 = meta.as_ref().and_then(|meta| resolved_pkg(meta, "socket2"));
    let sqlite = meta
        .as_ref()
        .and_then(|meta| resolved_pkg(meta, "libsqlite3-sys"));
    // getrandom is patched only to move preview 1 `random_get` onto preview 3;
    // on the preview 1 socket target it is native.
    let random = if socket {
        Vec::new()
    } else {
        meta.as_ref()
            .map(|meta| resolved_versions(meta, "getrandom"))
            .unwrap_or_default()
    };
    let host_api = socket || socket2.is_some() || sqlite.is_some();
    let patched = host_api
        || random
            .iter()
            .any(|v| v.starts_with("0.2.") || v.starts_with("0.3."));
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
        cmd.arg("--config")
            .arg(format!("patch.crates-io.{key}.package=\"getrandom\""));
        cmd.arg("--config").arg(format!(
            "patch.crates-io.{key}.path={}",
            serde_json::to_string(&shim.to_string_lossy())?
        ));
    }
    // Cooperative component threads (wasip3 cdylib guests) only. A preview 1
    // socket guest is single-threaded like a Go guest.
    let mut flags = Vec::new();
    if !socket {
        let thread_start = prepare_thread_shim(target_dir).await?;
        flags.extend([
            "-C".to_string(),
            format!("link-arg={}", thread_start.display()),
            "-C".to_string(),
            "link-arg=--wrap=__wasilibc_futex_wait".to_string(),
            "-C".to_string(),
            "link-arg=--wrap=__wasilibc_futex_wake".to_string(),
        ]);
    }
    if socket {
        flags.push("-C".to_string());
        flags.push("link-arg=--wrap=opendir".to_string());
        flags.push("-C".to_string());
        flags.push("link-arg=--wrap=readdir".to_string());
        flags.push("-C".to_string());
        flags.push("link-arg=--wrap=closedir".to_string());
    }
    if socket {
        let (sysroot, wrapper, rustc, _component_ld) = prepare_file_std(target_dir).await?;
        // A core module: the default wasm-ld, no component wrapper. The host
        // enters `lacho_resume` after an idle pause and resets the shadow
        // stack pointer, so both are exported.
        flags.push("-C".to_string());
        flags.push("link-arg=--export=lacho_resume".to_string());
        flags.push("-C".to_string());
        flags.push("link-arg=--export=__stack_pointer".to_string());
        cmd.env("RUSTC_BOOTSTRAP", "1")
            .env("LACHO_SYSROOT", &sysroot)
            .env("LACHO_RUSTC", &rustc)
            .env("RUSTC", &wrapper)
            .arg("-Zbuild-std=std,panic_abort");
    }
    cmd.arg("--config").arg(format!(
        "target.{target}.rustflags={}",
        serde_json::to_string(&flags)?
    ));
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
        if detail.len() > MAX_LOG && detail.contains("linking with") {
            detail.replace_range(..detail.len() - MAX_LOG, "");
        } else {
            detail.truncate(MAX_LOG);
        }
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

/// The thread entry has no Rust prologue. `start.s` asks the WASI task hook
/// for a stack, then calls the body defined in the tokio shim.
async fn prepare_thread_shim(target_dir: &Path) -> anyhow::Result<PathBuf> {
    let start_src = Path::new(env!("CARGO_MANIFEST_DIR")).join("shims/thread/src/start.s");
    let start = target_dir.join("lacho-thread-start.o");
    let start_time = std::fs::metadata(&start_src)?.modified()?;
    if std::fs::metadata(&start)
        .ok()
        .and_then(|meta| meta.modified().ok())
        .is_some_and(|t| t >= start_time)
    {
        return Ok(start);
    }
    tokio::fs::create_dir_all(target_dir).await?;
    compile_thread_start(&start, &start_src).await?;
    Ok(start)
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
    let shim_src =
        Path::new(env!("CARGO_MANIFEST_DIR")).join(format!("shims/getrandom{which}/src/lib.rs"));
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
            p["name"].as_str() == Some(name)
                && p["id"].as_str().is_some_and(|id| resolved.contains(id))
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
        // Only socket guests read metadata (to patch tokio, socket2, sqlite).
        SOCKET_TARGET,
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

const FILE_STD_STAMP: &str = "lacho-std-file-7";

/// Socket guests build std from a private sysroot copy so `std::fs` reads and
/// writes park on the host instead of blocking inside `libc::read`.
async fn prepare_file_std(target_dir: &Path) -> anyhow::Result<(PathBuf, PathBuf, PathBuf, PathBuf)> {
    let real = rustc_sysroot().await?;
    let dest = target_dir.join("lacho-sysroot");
    let stamp = dest.join("lacho-std-stamp");
    // The copy is only good for the toolchain it came from: a toolchain update
    // leaves std rlibs of another rustc beside the new ones.
    let want = format!("{FILE_STD_STAMP}\n{}", rustc_version().await?);
    if std::fs::read_to_string(&stamp).ok().as_deref() != Some(want.as_str()) {
        if dest.exists() {
            tokio::fs::remove_dir_all(&dest)
                .await
                .with_context(|| format!("remove stale {}", dest.display()))?;
        }
        {
            tokio::fs::create_dir_all(&dest).await?;
            let status = tokio::process::Command::new("rsync")
                .args(["-a", "--link-dest"])
                .arg(&real)
                .arg(format!("{}/", real.display()))
                .arg(format!("{}/", dest.display()))
                .status()
                .await
                .context("rsync the rust sysroot")?;
            if !status.success() {
                bail!("rsync of the rust sysroot failed ({status})");
            }
        }
        patch_std_file(
            &real.join("lib/rustlib/src/rust/library/std/src/sys/fd/unix.rs"),
            &dest.join("lib/rustlib/src/rust/library/std/src/sys/fd/unix.rs"),
            patch_fd_unix,
        )?;
        patch_std_file(
            &real.join("lib/rustlib/src/rust/library/std/src/sys/fs/unix.rs"),
            &dest.join("lib/rustlib/src/rust/library/std/src/sys/fs/unix.rs"),
            patch_fs_unix,
        )?;
        std::fs::write(&stamp, &want)?;
    }
    let wrapper = target_dir.join("lacho-rustc.sh");
    std::fs::write(
        &wrapper,
        "#!/bin/sh\nif [ \"$1\" = \"--print\" ] && [ \"$2\" = \"sysroot\" ]; then\n  printf '%s\\n' \"$LACHO_SYSROOT\"\n  exit 0\nfi\nexec \"$LACHO_RUSTC\" --sysroot \"$LACHO_SYSROOT\" \"$@\"\n",
    )?;
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&wrapper, std::fs::Permissions::from_mode(0o755))?;
    let rustc = real.join("bin/rustc");
    if !rustc.is_file() {
        bail!("rust sysroot has no bin/rustc");
    }
    let component_ld = find_component_ld(&real)?;
    let linker = target_dir.join("lacho-wasm-ld.py");
    let component_ld = serde_json::to_string(&component_ld.to_string_lossy().as_ref())?;
    std::fs::write(
        &linker,
        format!(
            "#!/usr/bin/env python3\nimport os, sys\nargs = []\nsrc = sys.argv[1:]\ni = 0\nwhile i < len(src):\n    if src[i] == \"--export\" and i + 1 < len(src) and src[i + 1] not in (\"__main_void\", \"cabi_realloc\"):\n        i += 2\n        continue\n    args.append(src[i])\n    i += 1\nld = {component_ld}\nos.execv(ld, [ld, *args])\n"
        ),
    )?;
    std::fs::set_permissions(&linker, std::fs::Permissions::from_mode(0o755))?;
    Ok((dest, wrapper, rustc, linker))
}

fn find_component_ld(sysroot: &Path) -> anyhow::Result<PathBuf> {
    let rustlib = sysroot.join("lib/rustlib");
    let entries = std::fs::read_dir(&rustlib)
        .with_context(|| format!("read {}", rustlib.display()))?;
    for entry in entries {
        let bin = entry?.path().join("bin/wasm-component-ld");
        if bin.is_file() {
            return Ok(bin);
        }
    }
    bail!("wasm-component-ld is not in {}", rustlib.display())
}

async fn rustc_version() -> anyhow::Result<String> {
    let mut cmd = tokio::process::Command::new("rustc");
    cmd.env_clear();
    for k in KEEP_ENV {
        if let Some(v) = std::env::var_os(k) {
            cmd.env(k, v);
        }
    }
    let out = cmd.arg("-vV").output().await.context("rustc -vV")?;
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

async fn rustc_sysroot() -> anyhow::Result<PathBuf> {
    let mut cmd = tokio::process::Command::new("rustc");
    cmd.env_clear();
    for k in KEEP_ENV {
        if let Some(v) = std::env::var_os(k) {
            cmd.env(k, v);
        }
    }
    cmd.args(["--print", "sysroot"]);
    let out = cmd.output().await.context("rustc --print sysroot")?;
    if !out.status.success() {
        bail!(
            "rustc --print sysroot failed\n{}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
    let path = PathBuf::from(String::from_utf8(out.stdout)?.trim());
    if !path.join("lib/rustlib/src/rust/library/std/src/sys/fd/unix.rs").is_file() {
        bail!(
            "rust-src is not installed for {}",
            path.display()
        );
    }
    Ok(path)
}

fn patch_std_file(
    real: &Path,
    dest: &Path,
    patch: fn(&str) -> anyhow::Result<String>,
) -> anyhow::Result<()> {
    let text = std::fs::read_to_string(real).with_context(|| format!("read {}", real.display()))?;
    let patched = patch(&text)?;
    if dest.exists() {
        std::fs::remove_file(dest).with_context(|| format!("unlink {}", dest.display()))?;
    }
    std::fs::write(dest, patched).with_context(|| format!("write {}", dest.display()))?;
    Ok(())
}

fn patch_fd_unix(src: &str) -> anyhow::Result<String> {
    let read_from = r#"    pub fn read(&self, buf: &mut [u8]) -> io::Result<usize> {
        let ret = cvt(unsafe {
            libc::read(
                self.as_raw_fd(),
                buf.as_mut_ptr() as *mut libc::c_void,
                cmp::min(buf.len(), READ_LIMIT),
            )
        })?;
        Ok(ret as usize)
    }"#;
    let read_to = r#"    pub fn read(&self, buf: &mut [u8]) -> io::Result<usize> {
        let len = cmp::min(buf.len(), READ_LIMIT);
        if let Some(done) = lacho_try_read(self.as_raw_fd(), buf.as_mut_ptr(), len) {
            return done;
        }
        let ret = cvt(unsafe {
            libc::read(
                self.as_raw_fd(),
                buf.as_mut_ptr() as *mut libc::c_void,
                len,
            )
        })?;
        Ok(ret as usize)
    }"#;
    let buf_from = r#"    pub fn read_buf(&self, mut cursor: BorrowedCursor<'_, u8>) -> io::Result<()> {
        // SAFETY: `cursor.as_mut()` starts with `cursor.capacity()` writable bytes
        let ret = cvt(unsafe {
            libc::read(
                self.as_raw_fd(),
                cursor.as_mut().as_mut_ptr().cast::<libc::c_void>(),
                cmp::min(cursor.capacity(), READ_LIMIT),
            )
        })?;

        // SAFETY: `ret` bytes were written to the initialized portion of the buffer
        unsafe {
            cursor.advance(ret as usize);
        }
        Ok(())
    }"#;
    let buf_to = r#"    pub fn read_buf(&self, mut cursor: BorrowedCursor<'_, u8>) -> io::Result<()> {
        let len = cmp::min(cursor.capacity(), READ_LIMIT);
        // SAFETY: `cursor.as_mut()` starts with `cursor.capacity()` writable bytes
        let ptr = unsafe { cursor.as_mut().as_mut_ptr().cast::<u8>() };
        if let Some(done) = lacho_try_read(self.as_raw_fd(), ptr, len) {
            let n = done?;
            // SAFETY: `n` bytes were written to the initialized portion of the buffer
            unsafe {
                cursor.advance(n);
            }
            return Ok(());
        }
        // SAFETY: `cursor.as_mut()` starts with `cursor.capacity()` writable bytes
        let ret = cvt(unsafe {
            libc::read(
                self.as_raw_fd(),
                cursor.as_mut().as_mut_ptr().cast::<libc::c_void>(),
                len,
            )
        })?;

        // SAFETY: `ret` bytes were written to the initialized portion of the buffer
        unsafe {
            cursor.advance(ret as usize);
        }
        Ok(())
    }"#;
    let write_from = r#"    pub fn write(&self, buf: &[u8]) -> io::Result<usize> {
        let ret = cvt(unsafe {
            libc::write(
                self.as_raw_fd(),
                buf.as_ptr() as *const libc::c_void,
                cmp::min(buf.len(), READ_LIMIT),
            )
        })?;
        Ok(ret as usize)
    }"#;
    let write_to = r#"    pub fn write(&self, buf: &[u8]) -> io::Result<usize> {
        let len = cmp::min(buf.len(), READ_LIMIT);
        if let Some(done) = lacho_try_write(self.as_raw_fd(), buf.as_ptr(), len) {
            return done;
        }
        let ret = cvt(unsafe {
            libc::write(
                self.as_raw_fd(),
                buf.as_ptr() as *const libc::c_void,
                len,
            )
        })?;
        Ok(ret as usize)
    }"#;
    let at_from = r#"    pub fn read_at(&self, buf: &mut [u8], offset: u64) -> io::Result<usize> {
        cvt(unsafe {
            pread64(
                self.as_raw_fd(),
                buf.as_mut_ptr() as *mut libc::c_void,
                cmp::min(buf.len(), READ_LIMIT),
                offset as off64_t, // EINVAL if offset + count overflows
            )
        })
        .map(|n| n as usize)
    }"#;
    let at_to = r#"    pub fn read_at(&self, buf: &mut [u8], offset: u64) -> io::Result<usize> {
        let len = cmp::min(buf.len(), READ_LIMIT);
        if let Some(done) = lacho_try_pread(self.as_raw_fd(), buf.as_mut_ptr(), len, offset) {
            return done;
        }
        cvt(unsafe {
            pread64(
                self.as_raw_fd(),
                buf.as_mut_ptr() as *mut libc::c_void,
                len,
                offset as off64_t, // EINVAL if offset + count overflows
            )
        })
        .map(|n| n as usize)
    }"#;
    let mut out = replace_once(src, read_from, read_to)?;
    out = replace_once(&out, buf_from, buf_to)?;
    out = replace_once(&out, write_from, write_to)?;
    out = replace_once(&out, at_from, at_to)?;
    out.push_str(FD_LACHO);
    Ok(out)
}

fn patch_fs_unix(src: &str) -> anyhow::Result<String> {
    let pairs = [
        (
            "        let fd = cvt_r(|| unsafe { open64(path.as_ptr(), flags, opts.mode as c_int) })?;\n        Ok(File(unsafe { FileDesc::from_raw_fd(fd) }))",
            "        #[cfg(target_os = \"wasi\")]\n        lacho_prepare(path);\n        let fd = cvt_r(|| unsafe { open64(path.as_ptr(), flags, opts.mode as c_int) })?;\n        #[cfg(target_os = \"wasi\")]\n        crate::sys::fd::note_open(fd, path);\n        Ok(File(unsafe { FileDesc::from_raw_fd(fd) }))",
        ),
        (
            "    pub fn file_attr(&self) -> io::Result<FileAttr> {\n        let fd = self.as_raw_fd();",
            "    pub fn file_attr(&self) -> io::Result<FileAttr> {\n        let fd = self.as_raw_fd();\n        #[cfg(target_os = \"wasi\")]\n        if let Some(path) = crate::sys::fd::lacho_path_of(fd) {\n            return lacho_attr(&path);\n        }",
        ),
        (
            "pub fn unlink(p: &CStr) -> io::Result<()> {\n    cvt(unsafe { libc::unlink(p.as_ptr()) }).map(|_| ())\n}",
            "pub fn unlink(p: &CStr) -> io::Result<()> {\n    #[cfg(target_os = \"wasi\")]\n    {\n        return lacho_remove(p, 0);\n    }\n    #[cfg(not(target_os = \"wasi\"))]\n    {\n        cvt(unsafe { libc::unlink(p.as_ptr()) }).map(|_| ())\n    }\n}",
        ),
        (
            "pub fn rename(old: &CStr, new: &CStr) -> io::Result<()> {\n    cvt(unsafe { libc::rename(old.as_ptr(), new.as_ptr()) }).map(|_| ())\n}",
            "pub fn rename(old: &CStr, new: &CStr) -> io::Result<()> {\n    #[cfg(target_os = \"wasi\")]\n    {\n        let a = old.to_bytes();\n        let b = new.to_bytes();\n        let rc = unsafe { lacho_file_rename(a.as_ptr(), a.len(), b.as_ptr(), b.len()) };\n        return if rc < 0 {\n            Err(io::Error::new(io::ErrorKind::NotFound, \"rename\"))\n        } else {\n            Ok(())\n        };\n    }\n    #[cfg(not(target_os = \"wasi\"))]\n    {\n        cvt(unsafe { libc::rename(old.as_ptr(), new.as_ptr()) }).map(|_| ())\n    }\n}",
        ),
        (
            "pub fn rmdir(p: &CStr) -> io::Result<()> {\n    cvt(unsafe { libc::rmdir(p.as_ptr()) }).map(|_| ())\n}",
            "pub fn rmdir(p: &CStr) -> io::Result<()> {\n    #[cfg(target_os = \"wasi\")]\n    {\n        return lacho_remove(p, 1);\n    }\n    #[cfg(not(target_os = \"wasi\"))]\n    {\n        cvt(unsafe { libc::rmdir(p.as_ptr()) }).map(|_| ())\n    }\n}",
        ),
        (
            "pub fn stat(p: &CStr) -> io::Result<FileAttr> {",
            "pub fn stat(p: &CStr) -> io::Result<FileAttr> {\n    #[cfg(target_os = \"wasi\")]\n    {\n        return lacho_stat_of(p);\n    }",
        ),
        (
            "pub fn lstat(p: &CStr) -> io::Result<FileAttr> {",
            "pub fn lstat(p: &CStr) -> io::Result<FileAttr> {\n    #[cfg(target_os = \"wasi\")]\n    {\n        return lacho_stat_of(p);\n    }",
        ),
    ];
    let mut out = src.to_string();
    for (from, to) in pairs {
        out = replace_once(&out, from, to)?;
    }
    out.push_str(FS_LACHO);
    Ok(out)
}

const FS_LACHO: &str = r#"
#[cfg(target_os = "wasi")]
fn lacho_prepare(path: &CStr) {
    let bytes = path.to_bytes();
    unsafe {
        lacho_file_stat(bytes.as_ptr(), bytes.len(), core::ptr::null_mut(), 0);
    }
}

#[cfg(target_os = "wasi")]
fn lacho_stat_of(p: &CStr) -> io::Result<FileAttr> {
    lacho_attr(p.to_bytes())
}

#[cfg(target_os = "wasi")]
fn lacho_attr(path: &[u8]) -> io::Result<FileAttr> {
    let mut buf = [0u8; 17];
    let n = unsafe { lacho_file_stat(path.as_ptr(), path.len(), buf.as_mut_ptr(), buf.len()) };
    if n < 17 {
        return Err(io::Error::new(io::ErrorKind::NotFound, "stat"));
    }
    let mut size_bytes = [0u8; 8];
    size_bytes.copy_from_slice(&buf[1..9]);
    let size = u64::from_le_bytes(size_bytes);
    let mut stat: stat64 = unsafe { mem::zeroed() };
    stat.st_mode = if buf[0] == 2 {
        libc::S_IFDIR | 0o755
    } else {
        libc::S_IFREG | 0o644
    };
    stat.st_size = size as _;
    Ok(FileAttr::from_stat64(stat))
}

#[cfg(target_os = "wasi")]
fn lacho_remove(p: &CStr, dir: i32) -> io::Result<()> {
    let bytes = p.to_bytes();
    let rc = unsafe { lacho_file_remove(bytes.as_ptr(), bytes.len(), dir) };
    if rc < 0 {
        Err(io::Error::new(io::ErrorKind::NotFound, "remove"))
    } else {
        Ok(())
    }
}

#[cfg(target_os = "wasi")]
unsafe extern "C" {
    fn lacho_file_stat(path: *const u8, path_len: usize, buf: *mut u8, buf_len: usize) -> isize;
    fn lacho_file_rename(
        old: *const u8,
        old_len: usize,
        new: *const u8,
        new_len: usize,
    ) -> isize;
    fn lacho_file_remove(path: *const u8, path_len: usize, dir: i32) -> isize;
}
"#;

fn replace_once(src: &str, from: &str, to: &str) -> anyhow::Result<String> {
    if !src.contains(from) {
        bail!("std source no longer matches the file hook");
    }
    Ok(src.replacen(from, to, 1))
}

const FD_LACHO: &str = r#"
fn lacho_try_read(fd: RawFd, buf: *mut u8, len: usize) -> Option<io::Result<usize>> {
    #[cfg(target_os = "wasi")]
    {
        lacho_file::try_read(fd, buf, len)
    }
    #[cfg(not(target_os = "wasi"))]
    {
        let _ = (fd, buf, len);
        None
    }
}

fn lacho_try_pread(fd: RawFd, buf: *mut u8, len: usize, offset: u64) -> Option<io::Result<usize>> {
    #[cfg(target_os = "wasi")]
    {
        lacho_file::try_pread(fd, buf, len, offset)
    }
    #[cfg(not(target_os = "wasi"))]
    {
        let _ = (fd, buf, len, offset);
        None
    }
}

fn lacho_try_write(fd: RawFd, buf: *const u8, len: usize) -> Option<io::Result<usize>> {
    #[cfg(target_os = "wasi")]
    {
        lacho_file::try_write(fd, buf, len)
    }
    #[cfg(not(target_os = "wasi"))]
    {
        let _ = (fd, buf, len);
        None
    }
}

#[cfg(target_os = "wasi")]
mod lacho_file {
    use super::io;
    use core::cell::UnsafeCell;
    use core::ffi::CStr;
    use crate::sync::atomic::{AtomicBool, Ordering};

    #[derive(Clone, Copy)]
    struct Row {
        fd: i32,
        offset: i64,
        len: u16,
        live: bool,
        path: [u8; 384],
    }

    struct Table {
        lock: AtomicBool,
        rows: UnsafeCell<[Row; 64]>,
    }

    unsafe impl Sync for Table {}

    static TABLE: Table = Table {
        lock: AtomicBool::new(false),
        rows: UnsafeCell::new(
            [Row { fd: 0, offset: 0, len: 0, live: false, path: [0; 384] }; 64],
        ),
    };

    fn lock() {
        while TABLE
            .lock
            .compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
            .is_err()
        {
            core::hint::spin_loop();
        }
    }

    fn unlock() {
        TABLE.lock.store(false, Ordering::Release);
    }

    pub fn note_open(fd: i32, path: &CStr) {
        let bytes = path.to_bytes();
        if bytes.len() > 384 {
            return;
        }
        lock();
        unsafe {
            let rows = &mut *TABLE.rows.get();
            let mut found = None;
            for i in 0..rows.len() {
                if rows[i].live && rows[i].fd == fd {
                    found = Some(i);
                    break;
                }
                if found.is_none() && !rows[i].live {
                    found = Some(i);
                }
            }
            if let Some(i) = found {
                let row = &mut rows[i];
                row.fd = fd;
                row.offset = 0;
                row.len = bytes.len() as u16;
                row.live = true;
                row.path[..bytes.len()].copy_from_slice(bytes);
            }
        }
        unlock();
    }

    fn take(fd: i32) -> Option<([u8; 384], usize, i64)> {
        lock();
        let found = unsafe {
            let rows = &*TABLE.rows.get();
            rows.iter().find(|row| row.live && row.fd == fd).map(|row| {
                let mut path = [0u8; 384];
                let n = row.len as usize;
                path[..n].copy_from_slice(&row.path[..n]);
                (path, n, row.offset)
            })
        };
        unlock();
        found
    }

    fn bump(fd: i32, n: i64) {
        if n == 0 {
            return;
        }
        lock();
        unsafe {
            let rows = &mut *TABLE.rows.get();
            if let Some(row) = rows.iter_mut().find(|row| row.live && row.fd == fd) {
                row.offset += n;
            }
        }
        unlock();
    }

    unsafe extern "C" {
        fn lacho_file_read(
            path: *const u8,
            path_len: usize,
            offset: i64,
            buf: *mut u8,
            buf_len: usize,
        ) -> isize;
        fn lacho_file_write(
            path: *const u8,
            path_len: usize,
            offset: i64,
            buf: *const u8,
            buf_len: usize,
        ) -> isize;
    }

    pub fn try_read(fd: i32, buf: *mut u8, len: usize) -> Option<io::Result<usize>> {
        let (path, n, offset) = take(fd)?;
        let rc = unsafe { lacho_file_read(path.as_ptr(), n, offset, buf, len) };
        if rc < 0 {
            return Some(Err(io::Error::other("file read failed")));
        }
        bump(fd, rc as i64);
        Some(Ok(rc as usize))
    }

    pub fn try_write(fd: i32, buf: *const u8, len: usize) -> Option<io::Result<usize>> {
        let (path, n, offset) = take(fd)?;
        let rc = unsafe { lacho_file_write(path.as_ptr(), n, offset, buf, len) };
        if rc < 0 {
            return Some(Err(io::Error::other("file write failed")));
        }
        bump(fd, rc as i64);
        Some(Ok(rc as usize))
    }

    pub fn try_pread(fd: i32, buf: *mut u8, len: usize, offset: u64) -> Option<io::Result<usize>> {
        let (path, n, _) = take(fd)?;
        let rc = unsafe { lacho_file_read(path.as_ptr(), n, offset as i64, buf, len) };
        if rc < 0 {
            return Some(Err(io::Error::other("file read failed")));
        }
        Some(Ok(rc as usize))
    }

    pub fn path_of(fd: i32) -> Option<Vec<u8>> {
        let (path, n, _) = take(fd)?;
        Some(path[..n].to_vec())
    }
}

#[cfg(target_os = "wasi")]
pub fn note_open(fd: RawFd, path: &core::ffi::CStr) {
    lacho_file::note_open(fd, path);
}

#[cfg(target_os = "wasi")]
pub fn lacho_path_of(fd: i32) -> Option<Vec<u8>> {
    lacho_file::path_of(fd)
}
"#;
