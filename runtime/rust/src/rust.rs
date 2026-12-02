//! Rust guests: `cargo build --target wasm32-wasip1` into a per-app target
//! directory that survives deploys, so rebuilds only compile what changed.
//! Cargo runs with a scrubbed environment; app secrets never reach it.

use std::{
    path::{Path, PathBuf},
    process::Stdio,
    time::{Duration, Instant},
};

use anyhow::{bail, Context};
use tokio::io::{AsyncBufReadExt, BufReader};

/// Every Rust guest is a WASI preview 1 core module importing `lacho_host.*`.
/// A socket guest (a normal `src/main.rs` bin) imports it like a Go guest, so
/// the engines the app attached link into it and its memory image can sleep
/// and wake. A cdylib (SDK) guest uses the `submit`/`finish` task imports the
/// host serves to core modules.
const TARGET: &str = "wasm32-wasip1";
/// Socket guests are built with threads: `std::thread::spawn` starts another
/// thread of the app's one module on its shared memory (`wasi.thread-spawn`).
const SOCKET_TARGET: &str = "wasm32-wasip1-threads";
// The shim sources are compiled into the server: an installed server has no
// checkout to copy them from.
const HOST_API_RS: &str = include_str!("../shims/src/host_api.rs");
const CLASSIFY_RS: &str = include_str!("../shims/src/lib.rs");
const SOCKET2_SHIM_RS: &str = include_str!("../shims/socket2-shim/src/lib.rs");
const WASITE_SHIM_RS: &str = include_str!("../shims/wasite-shim/src/lib.rs");
/// What `tokio-postgres` puts in front of everything its socket connect
/// needs, in its manifest and its sources: on wasm32 the crate assumes there
/// are no sockets and leaves the code out, and its default feature set
/// (`runtime`) then does not compile.
const NOT_WASM32: &str = r#"cfg(not(target_arch = "wasm32"))"#;
const LIBSQLITE3_SHIM: &[(&str, &str)] = &[
    ("lib.rs", include_str!("../shims/libsqlite3-sys/src/lib.rs")),
    ("error.rs", include_str!("../shims/libsqlite3-sys/src/error.rs")),
];
const TOKIO_SHIM: &[(&str, &str)] = &[
    ("builder.rs", include_str!("../shims/tokio-shim/src/builder.rs")),
    ("exec.rs", include_str!("../shims/tokio-shim/src/exec.rs")),
    ("fs.rs", include_str!("../shims/tokio-shim/src/fs.rs")),
    ("file_host.rs", include_str!("../shims/tokio-shim/src/file_host.rs")),
    ("host.rs", include_str!("../shims/tokio-shim/src/host.rs")),
    ("lib.rs", include_str!("../shims/tokio-shim/src/lib.rs")),
    ("park.rs", include_str!("../shims/tokio-shim/src/park.rs")),
    ("process.rs", include_str!("../shims/tokio-shim/src/process.rs")),
    ("tcp.rs", include_str!("../shims/tokio-shim/src/tcp.rs")),
    ("time.rs", include_str!("../shims/tokio-shim/src/time.rs")),
];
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
    /// WASI libc headers and libraries for crates with C code (`ring`, a C
    /// allocator). Without one, those crates do not compile for wasm.
    pub wasi_sysroot: Option<PathBuf>,
    /// An LLVM `bin` with `clang` and `llvm-ar` for those crates: a system
    /// `ar` (macOS's) writes wasm objects into an archive the linker cannot
    /// read.
    pub llvm_bin: Option<PathBuf>,
}

impl Default for RustConfig {
    fn default() -> Self {
        Self {
            cargo: "cargo".into(),
            sdk: None,
            timeout: Duration::from_secs(600),
            wasi_sysroot: wasi_sysroot_from_env(),
            llvm_bin: llvm_bin_from_env(),
        }
    }
}

/// `LACHO_LLVM_BIN`, else the first of: wasi-sdk's `bin`, a `PATH` entry, or
/// Homebrew's LLVM, that has `llvm-ar`.
fn llvm_bin_from_env() -> Option<PathBuf> {
    if let Some(dir) = std::env::var_os("LACHO_LLVM_BIN") {
        return Some(PathBuf::from(dir));
    }
    let sdk = std::env::var_os("WASI_SDK_PATH")
        .map(PathBuf::from)
        .into_iter()
        .chain([PathBuf::from("/opt/wasi-sdk")])
        .map(|sdk| sdk.join("bin"));
    let path: Vec<PathBuf> = std::env::var_os("PATH")
        .map(|p| std::env::split_paths(&p).collect())
        .unwrap_or_default();
    let brew = ["/opt/homebrew/opt/llvm/bin", "/usr/local/opt/llvm/bin"].map(PathBuf::from);
    sdk.chain(path)
        .chain(brew)
        .find(|dir| dir.join("llvm-ar").is_file())
}

/// `LACHO_WASI_SYSROOT` or `WASI_SYSROOT`, else the one a wasi-sdk install
/// ships (`WASI_SDK_PATH`, or `/opt/wasi-sdk`).
fn wasi_sysroot_from_env() -> Option<PathBuf> {
    let named = ["LACHO_WASI_SYSROOT", "WASI_SYSROOT"]
        .iter()
        .filter_map(|k| std::env::var_os(k))
        .map(PathBuf::from);
    let sdk = std::env::var_os("WASI_SDK_PATH")
        .map(PathBuf::from)
        .into_iter()
        .chain([PathBuf::from("/opt/wasi-sdk")])
        .map(|sdk| sdk.join("share/wasi-sysroot"));
    named.chain(sdk).find(|dir| dir.join("include").is_dir())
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
    if let Some(sysroot) = &cfg.wasi_sysroot {
        // The `cc` crate passes it to clang as `--sysroot`.
        cmd.env("WASI_SYSROOT", sysroot);
    }
    if let Some(bin) = &cfg.llvm_bin {
        // For the program's target only: the build machine's own C keeps its
        // compiler.
        let target = if socket { SOCKET_TARGET } else { TARGET }.replace('-', "_");
        cmd.env(format!("AR_{target}"), bin.join("llvm-ar"));
        if bin.join("clang").is_file() {
            cmd.env(format!("CC_{target}"), bin.join("clang"));
        }
    }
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
    // `tokio-postgres` connects through socket2, behind a gate that hides
    // it on wasm32: the gate is taken off, and socket2 is the shim.
    let tokio_postgres = meta
        .as_ref()
        .and_then(|meta| resolved_pkg(meta, "tokio-postgres"))
        .filter(|(_, src)| gated_off_wasm32(src));
    // (Its socket2 is then no dependency of the program's target yet: the
    // one Cargo has for the build machine's side names the version.)
    let socket2_real = meta
        .as_ref()
        .and_then(|meta| any_pkg(meta, "socket2", socket2.as_ref().map(|(v, _)| v.as_str())));
    let socket2 = socket2.or_else(|| {
        tokio_postgres.as_ref().map(|_| {
            let version = socket2_real.as_ref().map_or("0.6.0", |(v, _)| v.as_str());
            (version.to_string(), PathBuf::new())
        })
    });
    let home = meta
        .as_ref()
        .and_then(|meta| resolved_pkg(meta, "home"))
        .filter(|(_, src)| home_is_unix_only(src));
    // rustls-native-certs has no store to read on wasm32.
    let native_certs = meta
        .as_ref()
        .and_then(|meta| resolved_pkg(meta, "rustls-native-certs"))
        .filter(|(_, src)| native_certs_lack_wasi(src));
    // crossterm (tables and prompts in a console) has no terminal on wasm32.
    let crossterm = meta
        .as_ref()
        .and_then(|meta| resolved_pkg(meta, "crossterm"))
        .filter(|(_, src)| crossterm_lacks_wasi(src));
    // symlink (tracing-appender's latest-log link) knows Unix and Windows.
    let symlink = meta
        .as_ref()
        .and_then(|meta| resolved_pkg(meta, "symlink"))
        .filter(|(_, src)| symlink_lacks_wasi(src));
    // wasite 1 reads the environment through WASI preview 2.
    let wasite = meta
        .as_ref()
        .and_then(|meta| resolved_pkg(meta, "wasite"))
        .filter(|(version, _)| !version.starts_with("0."));
    let sqlite = meta
        .as_ref()
        .and_then(|meta| resolved_pkg(meta, "libsqlite3-sys"));
    // The shims are `[patch]`ed in, which rewrites Cargo.lock: put it back.
    let host_api = socket
        || socket2.is_some()
        || sqlite.is_some()
        || wasite.is_some()
        || home.is_some()
        || native_certs.is_some()
        || crossterm.is_some()
        || symlink.is_some();
    let _lock = host_api.then(|| LockRestore::capture(&root.join("Cargo.lock")));
    if !host_api && root.join("Cargo.lock").is_file() {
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
        let real = socket2_real
            .as_ref()
            .filter(|(v, _)| *v == version)
            .map(|(_, src)| src.as_path());
        let shim = prepare_socket2_shim(target_dir, &version, real).await?;
        cmd.arg("--config").arg(format!(
            "patch.crates-io.socket2.path={}",
            serde_json::to_string(&shim.to_string_lossy())?
        ));
        if let Some((version, src)) = &tokio_postgres {
            let patched = prepare_tokio_postgres(target_dir, version, src, &shim)?;
            cmd.arg("--config").arg(format!(
                "patch.crates-io.tokio-postgres.path={}",
                serde_json::to_string(&patched.to_string_lossy())?
            ));
        }
    }
    if let Some((version, src)) = &home {
        let patched = prepare_home(target_dir, version, src)?;
        cmd.arg("--config").arg(format!(
            "patch.crates-io.home.path={}",
            serde_json::to_string(&patched.to_string_lossy())?
        ));
    }
    if let Some((version, src)) = &native_certs {
        let patched = prepare_native_certs(target_dir, version, src)?;
        cmd.arg("--config").arg(format!(
            "patch.crates-io.rustls-native-certs.path={}",
            serde_json::to_string(&patched.to_string_lossy())?
        ));
    }
    if let Some((version, src)) = &crossterm {
        let patched = prepare_crossterm(target_dir, version, src)?;
        cmd.arg("--config").arg(format!(
            "patch.crates-io.crossterm.path={}",
            serde_json::to_string(&patched.to_string_lossy())?
        ));
    }
    if let Some((version, src)) = &symlink {
        let patched = prepare_symlink(target_dir, version, src)?;
        cmd.arg("--config").arg(format!(
            "patch.crates-io.symlink.path={}",
            serde_json::to_string(&patched.to_string_lossy())?
        ));
    }
    if let Some((version, _)) = wasite {
        let shim = prepare_wasite_shim(target_dir, &version).await?;
        cmd.arg("--config").arg(format!(
            "patch.crates-io.wasite.path={}",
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
    let mut flags = Vec::new();
    if socket {
        flags.push("-C".to_string());
        flags.push("link-arg=--wrap=opendir".to_string());
        flags.push("-C".to_string());
        flags.push("link-arg=--wrap=readdir".to_string());
        flags.push("-C".to_string());
        flags.push("link-arg=--wrap=closedir".to_string());
    }
    if socket {
        let (sysroot, wrapper, rustc) = prepare_file_std(target_dir).await?;
        // Cargo does not watch the sources of `-Zbuild-std` crates: a std
        // built before the patches changed would stay. The patches' version
        // in the flags makes a change rebuild std and what is built on it.
        flags.push("-C".to_string());
        flags.push(format!("metadata={FILE_STD_STAMP}"));
        // The host enters `lacho_resume` after an idle pause and resets the shadow
        // stack pointer, so both are exported.
        flags.push("-C".to_string());
        flags.push("link-arg=--export=lacho_resume".to_string());
        flags.push("-C".to_string());
        flags.push("link-arg=--export=__stack_pointer".to_string());
        // The host unwinds a parked guest thread into a heap buffer for an
        // idle image and puts its thread-local storage back on wake.
        for export in ["malloc", "free", "__tls_base"] {
            flags.push("-C".to_string());
            flags.push(format!("link-arg=--export={export}"));
        }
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
    let threads = socket && {
        let bytes = tokio::fs::read(wasm).await?;
        contains(&bytes, b"thread-spawn") && contains(&bytes, b"wasi_thread_start")
    };
    if threads {
        let t = Instant::now();
        asyncify(wasm, &stage.join("guest.wasm")).await?;
        log.push_str(&format!("rust: threads can park for idle images ({})\n", lacho_web::elapsed(t)));
    } else {
        tokio::fs::copy(wasm, stage.join("guest.wasm"))
            .await
            .with_context(|| format!("copy {}", wasm.display()))?;
    }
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
    tokio::fs::write(dest.join("src/lib.rs"), HOST_API_RS).await?;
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
    // Tokio under two more names: `tokio_real` beneath the shim in the
    // program, `tokio_host` whole on the build machine's side. (Cargo takes
    // one package under two names in one crate for a mistake, so two copies.)
    let copy = |name: &str, dir: &str| -> anyhow::Result<PathBuf> {
        let upstream = target_dir.join(format!("{dir}-{version}"));
        if !upstream.join("src/lib.rs").is_file() {
            copy_dir(tokio_src, &upstream)?;
            let manifest_path = upstream.join("Cargo.toml");
            let manifest = std::fs::read_to_string(&manifest_path)?;
            let manifest = manifest.replacen("name = \"tokio\"", &format!("name = \"{name}\""), 2);
            std::fs::write(&manifest_path, manifest)?;
        }
        Ok(upstream)
    };
    let upstream = copy("tokio_real", "tokio-real")?;
    let host = copy("tokio_host", "tokio-host")?;
    let dest = target_dir.join("lacho-tokio");
    if dest.exists() {
        tokio::fs::remove_dir_all(&dest).await.ok();
    }
    let src = dest.join("src");
    tokio::fs::create_dir_all(&src).await?;
    for (name, text) in TOKIO_SHIM {
        tokio::fs::write(src.join(name), text).await?;
    }
    tokio::fs::write(src.join("classify.rs"), CLASSIFY_RS).await?;
    let manifest = format!(
        r#"[package]
name = "tokio"
version = "{version}"
edition = "2021"
publish = false

[workspace]

# `tokio_real` is Tokio under the shim, in the program (wasi). `tokio_host`
# is the same Tokio, whole, in what Cargo builds for the build machine.
[features]
default = []
fs = ["tokio_host/fs"]
full = ["fs", "io-std", "io-util", "macros", "net", "parking_lot", "process", "rt", "rt-multi-thread", "signal", "sync", "time"]
io-std = ["tokio_host/io-std"]
io-uring = []
io-util = ["tokio_real/io-util", "tokio_host/io-util"]
macros = ["tokio_real/macros", "dep:tokio-macros", "tokio_host/macros"]
net = ["tokio_real/io-util", "tokio_host/net"]
parking_lot = ["tokio_host/parking_lot"]
process = ["tokio_host/process"]
rt = ["tokio_real/rt", "tokio_host/rt"]
rt-multi-thread = ["rt", "tokio_host/rt-multi-thread"]
schedule-latency = []
signal = ["tokio_host/signal"]
sync = ["tokio_real/sync", "tokio_host/sync"]
taskdump = []
test-util = ["rt", "sync", "time", "tokio_host/test-util"]
time = ["tokio_real/time", "tokio_host/time"]

[dependencies]
tokio-macros = {{ version = "2", optional = true }}

[target.'cfg(target_os = "wasi")'.dependencies]
tokio_real = {{ path = {path}, default-features = false }}
bytes = "1"
lacho-platform-host = {{ path = "../lacho-platform-host" }}

[target.'cfg(not(target_os = "wasi"))'.dependencies]
tokio_host = {{ path = {host}, default-features = false }}
"#,
        path = serde_json::to_string(&upstream.to_string_lossy())?,
        host = serde_json::to_string(&host.to_string_lossy())?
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
    for (name, text) in LIBSQLITE3_SHIM {
        tokio::fs::write(src.join(name), text).await?;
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

/// `real`: the crate's own source, when Cargo has it. The program (wasi) is
/// built against the shim; what Cargo builds for the build machine itself (a
/// proc macro's dependencies: Tokio's sockets there use socket2) gets the
/// crate as it is.
async fn prepare_socket2_shim(
    target_dir: &Path,
    version: &str,
    real: Option<&Path>,
) -> anyhow::Result<PathBuf> {
    let dest = target_dir.join("lacho-socket2");
    if dest.exists() {
        tokio::fs::remove_dir_all(&dest).await.ok();
    }
    let src = dest.join("src");
    tokio::fs::create_dir_all(&src).await?;
    tokio::fs::write(src.join("wasi.rs"), SOCKET2_SHIM_RS).await?;
    tokio::fs::write(src.join("classify.rs"), CLASSIFY_RS).await?;
    let (host_use, host_feature, host_dep) = match real {
        Some(real) => {
            let upstream = target_dir.join(format!("socket2-real-{version}"));
            if !upstream.join("src/lib.rs").is_file() {
                copy_dir(real, &upstream)?;
                let manifest_path = upstream.join("Cargo.toml");
                let manifest = std::fs::read_to_string(&manifest_path)?;
                let manifest = manifest.replacen("name = \"socket2\"", "name = \"socket2_real\"", 2);
                std::fs::write(&manifest_path, manifest)?;
            }
            (
                "#[cfg(not(target_os = \"wasi\"))]\npub use socket2_real::*;\n",
                "\"socket2_real/all\"",
                format!(
                    "\n[target.'cfg(not(target_os = \"wasi\"))'.dependencies]\nsocket2_real = {{ path = {} }}\n",
                    serde_json::to_string(&upstream.to_string_lossy())?
                ),
            )
        }
        None => ("", "", String::new()),
    };
    tokio::fs::write(
        src.join("lib.rs"),
        format!("#[cfg(target_os = \"wasi\")]\nmod wasi;\n#[cfg(target_os = \"wasi\")]\npub use wasi::*;\n{host_use}"),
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
all = [{host_feature}]

[target.'cfg(target_os = "wasi")'.dependencies]
lacho-platform-host = {{ path = "../lacho-platform-host" }}
{host_dep}"#
    );
    tokio::fs::write(dest.join("Cargo.toml"), manifest).await?;
    Ok(dest)
}

/// The source of package `name` wherever Cargo has it for this program, the
/// newest when there are several: also one no dependency of the program's
/// own target uses (it is then a dependency of the build machine's side).
fn any_pkg(meta: &serde_json::Value, name: &str, version: Option<&str>) -> Option<(String, PathBuf)> {
    let mut found: Vec<(String, PathBuf)> = meta["packages"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|p| p["name"].as_str() == Some(name) && p["source"].as_str().is_some_and(|s| s.starts_with("registry+")))
        .filter_map(|p| {
            let manifest = PathBuf::from(p["manifest_path"].as_str()?);
            Some((p["version"].as_str()?.to_string(), manifest.parent()?.to_path_buf()))
        })
        .collect();
    if let Some(version) = version {
        if let Some(exact) = found.iter().find(|(v, _)| v == version) {
            return Some(exact.clone());
        }
    }
    let key = |v: &str| -> Vec<u64> { v.split(|c: char| !c.is_ascii_digit()).filter_map(|n| n.parse().ok()).collect() };
    found.sort_by_key(|(v, _)| key(v));
    found.pop()
}

async fn prepare_wasite_shim(target_dir: &Path, version: &str) -> anyhow::Result<PathBuf> {
    let dest = target_dir.join("lacho-wasite");
    if dest.exists() {
        tokio::fs::remove_dir_all(&dest).await.ok();
    }
    let src = dest.join("src");
    tokio::fs::create_dir_all(&src).await?;
    tokio::fs::write(src.join("lib.rs"), WASITE_SHIM_RS).await?;
    let manifest = format!(
        r#"[package]
name = "wasite"
version = "{version}"
edition = "2021"
publish = false

[workspace]

[dependencies]
"#
    );
    tokio::fs::write(dest.join("Cargo.toml"), manifest).await?;
    Ok(dest)
}

/// This `tokio-postgres` leaves its socket connect out on wasm32.
fn gated_off_wasm32(src: &Path) -> bool {
    std::fs::read_to_string(src.join("Cargo.toml")).is_ok_and(|manifest| manifest.contains(NOT_WASM32))
}

/// A copy of `tokio-postgres` whose socket connect is compiled on wasm32
/// too, against the socket2 shim. Nothing else in the crate changes: it
/// dials with `tokio::net::TcpStream`, as it does everywhere.
fn prepare_tokio_postgres(
    target_dir: &Path,
    version: &str,
    src: &Path,
    socket2: &Path,
) -> anyhow::Result<PathBuf> {
    let dest = target_dir.join(format!("lacho-tokio-postgres-{version}"));
    if dest.exists() {
        std::fs::remove_dir_all(&dest).ok();
    }
    copy_dir(src, &dest)?;
    let manifest_path = dest.join("Cargo.toml");
    let manifest = std::fs::read_to_string(&manifest_path)?;
    std::fs::write(
        &manifest_path,
        ungate_tokio_postgres_manifest(&manifest, socket2)?,
    )?;
    replace_in_sources(&dest, NOT_WASM32, "cfg(all())")?;
    Ok(dest)
}

/// Replace `from` with `to` in every Rust source of the crate at `dest`.
fn replace_in_sources(dest: &Path, from: &str, to: &str) -> anyhow::Result<()> {
    let mut sources = vec![dest.join("src")];
    while let Some(dir) = sources.pop() {
        for entry in std::fs::read_dir(&dir)? {
            let path = entry?.path();
            if path.is_dir() {
                sources.push(path);
            } else if path.extension().is_some_and(|e| e == "rs") {
                let text = std::fs::read_to_string(&path)?;
                if text.contains(from) {
                    std::fs::write(&path, text.replace(from, to))?;
                }
            }
        }
    }
    Ok(())
}

/// `home` finds the home folder on Unix and Windows and does not compile
/// anywhere else. `sqlx` calls it to look for `~/.pgpass`. Its Unix answer
/// (`std::env::home_dir`) is right here too: the folder, or none.
const HOME_UNIX_ONLY: &str = "#[cfg(unix)]\nfn home_dir_inner()";
const HOME_HERE_TOO: &str = "#[cfg(any(unix, target_os = \"wasi\"))]\nfn home_dir_inner()";

fn home_is_unix_only(src: &Path) -> bool {
    std::fs::read_to_string(src.join("src/lib.rs")).is_ok_and(|lib| lib.contains(HOME_UNIX_ONLY))
}

/// A copy of `home` that compiles for the program too.
fn prepare_home(target_dir: &Path, version: &str, src: &Path) -> anyhow::Result<PathBuf> {
    let dest = target_dir.join(format!("lacho-home-{version}"));
    if dest.exists() {
        std::fs::remove_dir_all(&dest).ok();
    }
    copy_dir(src, &dest)?;
    replace_in_sources(&dest, HOME_UNIX_ONLY, HOME_HERE_TOO)?;
    Ok(dest)
}

const NATIVE_CERTS_MACOS: &str = "#[cfg(target_os = \"macos\")]\nuse macos as platform;\n";

/// The program's certificate store on wasm32: Mozilla's roots, as a browser
/// has them. The program's TLS (the AWS SDK's client, reqwest) checks servers
/// against them; the host only passes the bytes through.
const NATIVE_CERTS_WASI: &str = r#"
#[cfg(target_os = "wasi")]
mod platform {
    pub(crate) fn load_native_certs() -> crate::CertificateResult {
        crate::CertificateResult {
            certs: webpki_root_certs::TLS_SERVER_ROOT_CERTS.to_vec(),
            errors: Vec::new(),
        }
    }
}
"#;

fn native_certs_lack_wasi(src: &Path) -> bool {
    std::fs::read_to_string(src.join("src/lib.rs")).is_ok_and(|lib| {
        lib.contains(NATIVE_CERTS_MACOS) && !lib.contains("target_os = \"wasi\"")
    })
}

/// A copy of `rustls-native-certs` with a store on wasm32.
fn prepare_native_certs(target_dir: &Path, version: &str, src: &Path) -> anyhow::Result<PathBuf> {
    let dest = target_dir.join(format!("lacho-rustls-native-certs-{version}"));
    if dest.exists() {
        std::fs::remove_dir_all(&dest).ok();
    }
    copy_dir(src, &dest)?;
    replace_in_sources(
        &dest,
        NATIVE_CERTS_MACOS,
        &format!("{NATIVE_CERTS_MACOS}{NATIVE_CERTS_WASI}"),
    )?;
    let manifest_path = dest.join("Cargo.toml");
    let mut manifest = std::fs::read_to_string(&manifest_path)?;
    manifest.push_str(
        "\n[target.'cfg(target_os = \"wasi\")'.dependencies.webpki-root-certs]\nversion = \"1\"\n",
    );
    std::fs::write(&manifest_path, manifest)?;
    Ok(dest)
}

const CROSSTERM_RAW_UNIX: &str = "    #[cfg(unix)]\n    {\n        Ok(sys::is_raw_mode_enabled())\n    }";
const CROSSTERM_RAW_HERE_TOO: &str =
    "    #[cfg(any(unix, target_os = \"wasi\"))]\n    {\n        Ok(sys::is_raw_mode_enabled())\n    }";

/// A program on wasm32 writes to a log, not a terminal: no raw mode, and the
/// size a terminal has when it does not say.
const CROSSTERM_WASI: &str = r#"
#[cfg(target_os = "wasi")]
#[cfg(feature = "events")]
pub use self::wasi::supports_keyboard_enhancement;
#[cfg(target_os = "wasi")]
pub(crate) use self::wasi::{
    disable_raw_mode, enable_raw_mode, is_raw_mode_enabled, size, window_size,
};

#[cfg(target_os = "wasi")]
mod wasi {
    use std::io;

    use crate::terminal::WindowSize;

    fn no_terminal() -> io::Error {
        io::Error::new(io::ErrorKind::Unsupported, "no terminal on wasm32")
    }

    pub(crate) fn is_raw_mode_enabled() -> bool {
        false
    }

    pub(crate) fn enable_raw_mode() -> io::Result<()> {
        Err(no_terminal())
    }

    pub(crate) fn disable_raw_mode() -> io::Result<()> {
        Ok(())
    }

    pub(crate) fn size() -> io::Result<(u16, u16)> {
        Ok((80, 24))
    }

    pub(crate) fn window_size() -> io::Result<WindowSize> {
        Err(no_terminal())
    }

    #[cfg(feature = "events")]
    pub fn supports_keyboard_enhancement() -> io::Result<bool> {
        Ok(false)
    }
}
"#;

/// A crossterm source with its line endings as `\n` (it ships `\r\n`).
fn read_lf(path: &Path) -> std::io::Result<String> {
    Ok(std::fs::read_to_string(path)?.replace("\r\n", "\n"))
}

fn crossterm_lacks_wasi(src: &Path) -> bool {
    let terminal = read_lf(&src.join("src/terminal.rs"));
    let sys = read_lf(&src.join("src/terminal/sys.rs"));
    matches!((terminal, sys), (Ok(t), Ok(s)) if t.contains(CROSSTERM_RAW_UNIX) && !s.contains("wasi"))
}

/// A copy of `crossterm` whose terminal functions compile for the program.
fn prepare_crossterm(target_dir: &Path, version: &str, src: &Path) -> anyhow::Result<PathBuf> {
    let dest = target_dir.join(format!("lacho-crossterm-{version}"));
    if dest.exists() {
        std::fs::remove_dir_all(&dest).ok();
    }
    copy_dir(src, &dest)?;
    let terminal = dest.join("src/terminal.rs");
    let text = read_lf(&terminal)?.replace(CROSSTERM_RAW_UNIX, CROSSTERM_RAW_HERE_TOO);
    std::fs::write(&terminal, text)?;
    let sys = dest.join("src/terminal/sys.rs");
    let text = read_lf(&sys)? + CROSSTERM_WASI;
    std::fs::write(&sys, text)?;
    Ok(dest)
}

const SYMLINK_PLATFORMS: &str = "#[cfg(any(target_os = \"redox\", unix, windows))]";
const SYMLINK_PLATFORMS_WASI: &str =
    "#[cfg(any(target_os = \"redox\", unix, windows, target_os = \"wasi\"))]";
const SYMLINK_WASI: &str = r#"
#[cfg(target_os = "wasi")]
mod internal {
    pub use std::fs::remove_file as remove_symlink_dir;
    pub use std::fs::remove_file as remove_symlink_auto;
    pub use std::os::wasi::fs::{
        symlink_path as symlink_auto, symlink_path as symlink_dir, symlink_path as symlink_file,
    };
}
"#;

fn symlink_lacks_wasi(src: &Path) -> bool {
    std::fs::read_to_string(src.join("src/lib.rs"))
        .is_ok_and(|lib| lib.contains(SYMLINK_PLATFORMS) && !lib.contains("wasi"))
}

/// A copy of `symlink` with WASI's symlinks.
fn prepare_symlink(target_dir: &Path, version: &str, src: &Path) -> anyhow::Result<PathBuf> {
    let dest = target_dir.join(format!("lacho-symlink-{version}"));
    if dest.exists() {
        std::fs::remove_dir_all(&dest).ok();
    }
    copy_dir(src, &dest)?;
    let lib = dest.join("src/lib.rs");
    // `symlink_path` is not stable on WASI yet; socket guests build with
    // RUSTC_BOOTSTRAP (for `-Zbuild-std`), so the feature can be named.
    let text = "#![cfg_attr(target_os = \"wasi\", feature(wasi_ext))]\n".to_string()
        + &std::fs::read_to_string(&lib)?.replace(SYMLINK_PLATFORMS, SYMLINK_PLATFORMS_WASI)
        + SYMLINK_WASI;
    std::fs::write(&lib, text)?;
    Ok(dest)
}

/// The manifest with its not-on-wasm32 dependencies (socket2) as plain
/// dependencies, and socket2 taken from `socket2` (the shim's folder).
fn ungate_tokio_postgres_manifest(manifest: &str, socket2: &Path) -> anyhow::Result<String> {
    let header = format!("[target.'{NOT_WASM32}'.dependencies");
    if !manifest.contains(&header) {
        bail!("tokio-postgres: its manifest gates wasm32 in a way this build does not know");
    }
    let mut out = String::new();
    let mut in_socket2 = false;
    for line in manifest.lines() {
        if line.starts_with('[') {
            in_socket2 = false;
        }
        if let Some(rest) = line.strip_prefix(&header) {
            // `[target.'cfg(..)'.dependencies.socket2]` or
            // `[target.'cfg(..)'.dependencies]` with `socket2 = ..` under it.
            in_socket2 = rest == ".socket2]";
            out.push_str(&format!("[dependencies{rest}\n"));
            continue;
        }
        if in_socket2 && line.trim_start().starts_with("version") {
            out.push_str(&format!(
                "path = {}\n",
                serde_json::to_string(&socket2.to_string_lossy())?
            ));
            continue;
        }
        if line.trim_start().starts_with("socket2 =") || line.trim_start().starts_with("socket2=") {
            out.push_str(&format!(
                "socket2 = {{ path = {}, features = [\"all\"] }}\n",
                serde_json::to_string(&socket2.to_string_lossy())?
            ));
            continue;
        }
        out.push_str(line);
        out.push('\n');
    }
    Ok(out)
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

const FILE_STD_STAMP: &str = "lacho-std-file-12";

/// Socket guests build std from a private sysroot copy so `std::fs` reads and
/// writes park on the host instead of blocking inside `libc::read`.
async fn prepare_file_std(target_dir: &Path) -> anyhow::Result<(PathBuf, PathBuf, PathBuf)> {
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
        patch_std_file(
            &real.join("lib/rustlib/src/rust/library/std/src/sys/sync/futex/wasm.rs"),
            &dest.join("lib/rustlib/src/rust/library/std/src/sys/sync/futex/wasm.rs"),
            patch_futex_wasm,
        )?;
        patch_std_file(
            &real.join("lib/rustlib/src/rust/library/std/src/sys/thread/unix.rs"),
            &dest.join("lib/rustlib/src/rust/library/std/src/sys/thread/unix.rs"),
            patch_thread_sleep,
        )?;
        patch_std_file(
            &real.join("lib/rustlib/src/rust/library/std/src/sys/net/connection/wasip1.rs"),
            &dest.join("lib/rustlib/src/rust/library/std/src/sys/net/connection/wasip1.rs"),
            patch_net_lookup,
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
    Ok((dest, wrapper, rustc))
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
            "rust-src is not installed for {} (rustup component add rust-src)",
            path.display()
        );
    }
    // std is built from source, but the link takes wasi-libc from the
    // target's own files. Without them the link fails with no word why.
    if !path.join("lib/rustlib").join(SOCKET_TARGET).join("lib/self-contained").is_dir() {
        bail!(
            "the {SOCKET_TARGET} target is not installed for {} (rustup target add {SOCKET_TARGET})",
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

fn contains(hay: &[u8], needle: &[u8]) -> bool {
    hay.windows(needle.len()).any(|w| w == needle)
}

/// A guest thread parks only in `lacho_host.futex_wait`. Asyncify makes every
/// function that can reach it able to unwind its frames into memory and
/// rewind them, so the host can take an idle image with threads parked and
/// enter them again after a wake. Functions that cannot reach it are left
/// as they are.
async fn asyncify(input: &Path, output: &Path) -> anyhow::Result<()> {
    let (input, output) = (input.to_path_buf(), output.to_path_buf());
    tokio::task::spawn_blocking(move || {
        let mut opts = wasm_opt::OptimizationOptions::new_opt_level_2();
        opts.passes.add_default_passes = false;
        opts.all_features()
            .debug_info(false)
            .add_pass(wasm_opt::Pass::Asyncify)
            .set_pass_arg("asyncify-imports", "lacho_host.futex_wait");
        opts.run(&input, &output)
            .map_err(|e| anyhow::anyhow!("asyncify {}: {e}", input.display()))
    })
    .await
    .context("asyncify task")?
}

/// Every blocking wait of a guest thread goes through the host: it parks that
/// thread only, the host can end it when the app stops, and it is the one
/// place a parked thread sits when the app sleeps.
fn patch_futex_wasm(src: &str) -> anyhow::Result<String> {
    let from = r#"    let timeout = timeout.and_then(|t| t.as_nanos().try_into().ok()).unwrap_or(-1);
    unsafe {
        wasm::memory_atomic_wait32(
            futex as *const Atomic<u32> as *mut i32,
            expected as i32,
            timeout,
        ) < 2
    }"#;
    let to = r#"    let timeout = timeout.and_then(|t| t.as_nanos().try_into().ok()).unwrap_or(-1);
    #[link(wasm_import_module = "lacho_host")]
    unsafe extern "C" {
        #[link_name = "futex_wait"]
        fn lacho_futex_wait(addr: *mut i32, expected: i32, timeout_ns: i64) -> i32;
    }
    unsafe { lacho_futex_wait(futex as *const Atomic<u32> as *mut i32, expected as i32, timeout) < 2 }"#;
    if !src.contains(from) {
        bail!("std wasm futex has an unexpected futex_wait");
    }
    Ok(src.replacen(from, to, 1))
}

/// `std::thread::sleep` parks on the host's futex wait too, so a sleeping
/// guest thread sits where the host can unwind it for an idle image.
fn patch_thread_sleep(src: &str) -> anyhow::Result<String> {
    let from = "pub fn sleep(dur: Duration) {\n    cfg_select! {\n        // Any unix that has clock_nanosleep";
    let to = r#"pub fn sleep(dur: Duration) {
    #[cfg(all(target_os = "wasi", target_feature = "atomics"))]
    {
        #[link(wasm_import_module = "lacho_host")]
        unsafe extern "C" {
            #[link_name = "futex_wait"]
            fn lacho_futex_wait(addr: *mut i32, expected: i32, timeout_ns: i64) -> i32;
        }
        let mut word = 0i32;
        let start = crate::time::Instant::now();
        loop {
            let left = dur.saturating_sub(start.elapsed());
            if left.is_zero() {
                return;
            }
            let ns = left.as_nanos().min(i64::MAX as u128) as i64;
            unsafe { lacho_futex_wait(&mut word, 0, ns) };
        }
    }
    #[allow(unreachable_code)]
    cfg_select! {
        // Any unix that has clock_nanosleep"#;
    if !src.contains(from) {
        bail!("std thread sleep has an unexpected shape");
    }
    Ok(src.replacen(from, to, 1))
}

const STD_LOOKUP_UNSUPPORTED: &str = "pub struct LookupHost(!);

impl Iterator for LookupHost {
    type Item = SocketAddr;
    fn next(&mut self) -> Option<SocketAddr> {
        self.0
    }
}

pub fn lookup_host(_host: &str, _port: u16) -> io::Result<LookupHost> {
    unsupported()
}";

/// A name's address on wasm32, as the tokio shim's `lookup_host` gives it:
/// one address, with the port. A connection's address is not used; its
/// bytes say where it goes (a TLS server name, an HTTP request's host).
const STD_LOOKUP_ONE: &str = "pub struct LookupHost(Option<SocketAddr>);

impl Iterator for LookupHost {
    type Item = SocketAddr;
    fn next(&mut self) -> Option<SocketAddr> {
        self.0.take()
    }
}

pub fn lookup_host(host: &str, port: u16) -> io::Result<LookupHost> {
    let ip = if host == \"localhost\" {
        crate::net::IpAddr::V4(Ipv4Addr::LOCALHOST)
    } else {
        host.parse().unwrap_or(crate::net::IpAddr::V4(Ipv4Addr::UNSPECIFIED))
    };
    Ok(LookupHost(Some(SocketAddr::new(ip, port))))
}";

/// `std::net` names resolve on wasm32 (reqwest and hyper look names up
/// with std before they connect).
fn patch_net_lookup(src: &str) -> anyhow::Result<String> {
    if !src.contains(STD_LOOKUP_UNSUPPORTED) {
        bail!("std's wasip1 lookup_host is not as this build knows it");
    }
    Ok(src.replace(STD_LOOKUP_UNSUPPORTED, STD_LOOKUP_ONE))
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
            "        #[cfg(target_os = \"wasi\")]\n        let lacho_stat = lacho_prepare(path);\n        let fd = cvt_r(|| unsafe { open64(path.as_ptr(), flags, opts.mode as c_int) })?;\n        #[cfg(target_os = \"wasi\")]\n        crate::sys::fd::note_open(fd, path, lacho_stat.filter(|_| flags & (libc::O_WRONLY | libc::O_CREAT | libc::O_TRUNC | libc::O_APPEND) == 0));\n        Ok(File(unsafe { FileDesc::from_raw_fd(fd) }))",
        ),
        (
            "    pub fn file_attr(&self) -> io::Result<FileAttr> {\n        let fd = self.as_raw_fd();",
            "    pub fn file_attr(&self) -> io::Result<FileAttr> {\n        let fd = self.as_raw_fd();\n        #[cfg(target_os = \"wasi\")]\n        if let Some(stat) = crate::sys::fd::lacho_take_open_stat(fd) {\n            return Ok(lacho_attr_from(&stat));\n        }\n        #[cfg(target_os = \"wasi\")]\n        if let Some(path) = crate::sys::fd::lacho_path_of(fd) {\n            return lacho_attr(&path);\n        }",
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
        (
            "    pub fn truncate(&self, size: u64) -> io::Result<()> {",
            "    pub fn truncate(&self, size: u64) -> io::Result<()> {\n        #[cfg(target_os = \"wasi\")]\n        crate::sys::fd::lacho_note_write(self.as_raw_fd());",
        ),
        (
            "    pub fn write_vectored(&self, bufs: &[IoSlice<'_>]) -> io::Result<usize> {\n        self.0.write_vectored(bufs)",
            "    pub fn write_vectored(&self, bufs: &[IoSlice<'_>]) -> io::Result<usize> {\n        #[cfg(target_os = \"wasi\")]\n        if crate::sys::fd::lacho_tracked(self.as_raw_fd()) {\n            return match bufs.iter().find(|b| !b.is_empty()) {\n                Some(buf) => self.0.write(buf),\n                None => Ok(0),\n            };\n        }\n        self.0.write_vectored(bufs)",
        ),
        (
            "    pub fn read_vectored(&self, bufs: &mut [IoSliceMut<'_>]) -> io::Result<usize> {\n        self.0.read_vectored(bufs)",
            "    pub fn read_vectored(&self, bufs: &mut [IoSliceMut<'_>]) -> io::Result<usize> {\n        #[cfg(target_os = \"wasi\")]\n        if crate::sys::fd::lacho_tracked(self.as_raw_fd()) {\n            return match bufs.iter_mut().find(|b| !b.is_empty()) {\n                Some(buf) => self.0.read(buf),\n                None => Ok(0),\n            };\n        }\n        self.0.read_vectored(bufs)",
        ),
        (
            "    pub fn seek(&self, pos: SeekFrom) -> io::Result<u64> {",
            "    pub fn seek(&self, pos: SeekFrom) -> io::Result<u64> {\n        #[cfg(target_os = \"wasi\")]\n        if let Some(done) = crate::sys::fd::lacho_seek(self.as_raw_fd(), pos) {\n            return done;\n        }",
        ),
        (
            "    pub fn write_at(&self, buf: &[u8], offset: u64) -> io::Result<usize> {\n        self.0.write_at(buf, offset)",
            "    pub fn write_at(&self, buf: &[u8], offset: u64) -> io::Result<usize> {\n        #[cfg(target_os = \"wasi\")]\n        crate::sys::fd::lacho_note_write(self.as_raw_fd());\n        self.0.write_at(buf, offset)",
        ),
        (
            "    pub fn write_vectored_at(&self, bufs: &[IoSlice<'_>], offset: u64) -> io::Result<usize> {\n        self.0.write_vectored_at(bufs, offset)",
            "    pub fn write_vectored_at(&self, bufs: &[IoSlice<'_>], offset: u64) -> io::Result<usize> {\n        #[cfg(target_os = \"wasi\")]\n        crate::sys::fd::lacho_note_write(self.as_raw_fd());\n        self.0.write_vectored_at(bufs, offset)",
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
/// Stat before open (the slow part parks, the open then does not). The bytes
/// are kept for the first `metadata` of a read-only file.
#[cfg(target_os = "wasi")]
fn lacho_prepare(path: &CStr) -> Option<[u8; 17]> {
    let bytes = path.to_bytes();
    let mut buf = [0u8; 17];
    let n = unsafe { lacho_file_stat(bytes.as_ptr(), bytes.len(), buf.as_mut_ptr(), buf.len()) };
    (n >= 17).then_some(buf)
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
    Ok(lacho_attr_from(&buf))
}

#[cfg(target_os = "wasi")]
fn lacho_attr_from(buf: &[u8; 17]) -> FileAttr {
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
    FileAttr::from_stat64(stat)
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
        /// The stat `open` took, for the first metadata call.
        stat: Option<[u8; 17]>,
        /// Offset where the last read came back short: the next read there is
        /// end of file without asking the host. Once only.
        eof: i64,
    }

    struct Table {
        lock: AtomicBool,
        rows: UnsafeCell<[Row; 64]>,
    }

    unsafe impl Sync for Table {}

    static TABLE: Table = Table {
        lock: AtomicBool::new(false),
        rows: UnsafeCell::new(
            [Row { fd: 0, offset: 0, len: 0, live: false, path: [0; 384], stat: None, eof: -1 }; 64],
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

    /// The host fills a read up to its length unless the file ends, up to this.
    const MAX_FILL: usize = 8 << 20;

    fn with_row<R>(fd: i32, f: impl FnOnce(&mut Row) -> R) -> Option<R> {
        lock();
        let out = unsafe {
            let rows = &mut *TABLE.rows.get();
            rows.iter_mut().find(|row| row.live && row.fd == fd).map(f)
        };
        unlock();
        out
    }

    pub fn take_open_stat(fd: i32) -> Option<[u8; 17]> {
        with_row(fd, |row| row.stat.take()).flatten()
    }

    fn at_eof(fd: i32, offset: i64) -> bool {
        with_row(fd, |row| core::mem::replace(&mut row.eof, -1) == offset).unwrap_or(false)
    }

    fn note_read(fd: i32, offset: i64, asked: usize, got: usize) {
        if got < asked && asked <= MAX_FILL {
            with_row(fd, |row| row.eof = offset + got as i64);
        }
    }

    pub fn note_write(fd: i32) {
        with_row(fd, |row| {
            row.eof = -1;
            row.stat = None;
        });
    }

    pub fn note_open(fd: i32, path: &CStr, stat: Option<[u8; 17]>) {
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
                row.stat = stat;
                row.eof = -1;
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
        if at_eof(fd, offset) {
            return Some(Ok(0));
        }
        let rc = unsafe { lacho_file_read(path.as_ptr(), n, offset, buf, len) };
        if rc < 0 {
            return Some(Err(io::Error::other("file read failed")));
        }
        note_read(fd, offset, len, rc as usize);
        bump(fd, rc as i64);
        Some(Ok(rc as usize))
    }

    pub fn try_write(fd: i32, buf: *const u8, len: usize) -> Option<io::Result<usize>> {
        let (path, n, offset) = take(fd)?;
        note_write(fd);
        let rc = unsafe { lacho_file_write(path.as_ptr(), n, offset, buf, len) };
        if rc < 0 {
            return Some(Err(io::Error::other("file write failed")));
        }
        bump(fd, rc as i64);
        Some(Ok(rc as usize))
    }

    pub fn try_pread(fd: i32, buf: *mut u8, len: usize, offset: u64) -> Option<io::Result<usize>> {
        let (path, n, _) = take(fd)?;
        if at_eof(fd, offset as i64) {
            return Some(Ok(0));
        }
        let rc = unsafe { lacho_file_read(path.as_ptr(), n, offset as i64, buf, len) };
        if rc < 0 {
            return Some(Err(io::Error::other("file read failed")));
        }
        note_read(fd, offset as i64, len, rc as usize);
        Some(Ok(rc as usize))
    }

    pub fn path_of(fd: i32) -> Option<Vec<u8>> {
        let (path, n, _) = take(fd)?;
        Some(path[..n].to_vec())
    }

    pub fn tracked(fd: i32) -> bool {
        with_row(fd, |_| ()).is_some()
    }

    unsafe extern "C" {
        fn lacho_file_stat(path: *const u8, path_len: usize, buf: *mut u8, buf_len: usize) -> isize;
    }

    /// Reads and writes of a tracked file go at its row's offset, so a seek
    /// moves that offset.
    pub fn seek(fd: i32, pos: crate::io::SeekFrom) -> Option<io::Result<u64>> {
        let (path, n, offset) = take(fd)?;
        let to = match pos {
            crate::io::SeekFrom::Start(at) => i64::try_from(at).ok(),
            crate::io::SeekFrom::Current(by) => offset.checked_add(by),
            crate::io::SeekFrom::End(by) => {
                let mut stat = [0u8; 17];
                let got = unsafe { lacho_file_stat(path.as_ptr(), n, stat.as_mut_ptr(), stat.len()) };
                if got < 17 {
                    return Some(Err(io::Error::other("file stat failed")));
                }
                let mut size = [0u8; 8];
                size.copy_from_slice(&stat[1..9]);
                i64::try_from(u64::from_le_bytes(size)).ok().and_then(|size| size.checked_add(by))
            }
        };
        let Some(to) = to.filter(|to| *to >= 0) else {
            return Some(Err(io::Error::from_raw_os_error(libc::EINVAL)));
        };
        with_row(fd, |row| row.offset = to);
        Some(Ok(to as u64))
    }
}

#[cfg(target_os = "wasi")]
pub fn note_open(fd: RawFd, path: &core::ffi::CStr, stat: Option<[u8; 17]>) {
    lacho_file::note_open(fd, path, stat);
}

#[cfg(target_os = "wasi")]
pub fn lacho_take_open_stat(fd: i32) -> Option<[u8; 17]> {
    lacho_file::take_open_stat(fd)
}

/// A write that does not go through the table drops its hints.
#[cfg(target_os = "wasi")]
pub fn lacho_note_write(fd: i32) {
    lacho_file::note_write(fd);
}

#[cfg(target_os = "wasi")]
pub fn lacho_path_of(fd: i32) -> Option<Vec<u8>> {
    lacho_file::path_of(fd)
}

#[cfg(target_os = "wasi")]
pub fn lacho_tracked(fd: i32) -> bool {
    lacho_file::tracked(fd)
}

#[cfg(target_os = "wasi")]
pub fn lacho_seek(fd: i32, pos: crate::io::SeekFrom) -> Option<io::Result<u64>> {
    lacho_file::seek(fd, pos)
}
"#;

#[cfg(test)]
mod shim_tests {
    /// Every file of the tokio shim is compiled into the server: a file added
    /// to the folder and not to the list would be missing from app builds.
    #[test]
    fn tokio_postgres_gets_its_socket_connect_back() {
        let manifest = r#"[package]
name = "tokio-postgres"
version = "0.7.18"

[dependencies.whoami]
version = "2.0.1"

[target.'cfg(not(target_arch = "wasm32"))'.dependencies.socket2]
version = "0.6"
features = ["all"]
"#;
        let out =
            super::ungate_tokio_postgres_manifest(manifest, std::path::Path::new("/shims/socket2")).unwrap();
        assert!(
            out.contains("[dependencies.socket2]\npath = \"/shims/socket2\"\nfeatures = [\"all\"]\n"),
            "{out}"
        );
        assert!(!out.contains("wasm32"), "{out}");
        assert!(out.contains("[dependencies.whoami]\nversion = \"2.0.1\"\n"), "{out}");
        // A manifest that gates wasm32 some other way is not guessed at.
        assert!(super::ungate_tokio_postgres_manifest("[package]\nname = \"tokio-postgres\"\n", std::path::Path::new("/s")).is_err());
    }

    #[test]
    fn home_compiles_for_the_program() {
        let lib = "pub fn home_dir() {}\n\n#[cfg(windows)]\nuse windows::home_dir_inner;\n\n#[cfg(unix)]\nfn home_dir_inner() -> Option<PathBuf> {\n    std::env::home_dir()\n}\n";
        assert!(lib.contains(super::HOME_UNIX_ONLY));
        let patched = lib.replace(super::HOME_UNIX_ONLY, super::HOME_HERE_TOO);
        assert!(patched.contains("#[cfg(any(unix, target_os = \"wasi\"))]\nfn home_dir_inner()"));
        assert!(patched.contains("#[cfg(windows)]\nuse windows::home_dir_inner;"));
    }

    #[test]
    fn every_tokio_shim_file_is_in_the_server() {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("shims/tokio-shim/src");
        let mut on_disk: Vec<String> = std::fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .filter(|name| name.ends_with(".rs"))
            .collect();
        on_disk.sort();
        let mut listed: Vec<&str> = super::TOKIO_SHIM.iter().map(|(name, _)| *name).collect();
        listed.sort();
        assert_eq!(listed, on_disk);
    }

    /// A fake crate at a fresh temp folder with `files` in it.
    fn fake_crate(name: &str, files: &[(&str, &str)]) -> std::path::PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("lacho-fake-{name}-{}-{nanos}", std::process::id()));
        for (path, text) in files {
            let path = dir.join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        }
        dir
    }

    #[test]
    fn native_certs_get_a_store_on_wasi() {
        let lib = "#[cfg(target_os = \"macos\")]\nmod macos;\n#[cfg(target_os = \"macos\")]\nuse macos as platform;\n\npub fn load_native_certs() {}\n";
        let src = fake_crate("certs", &[("src/lib.rs", lib), ("Cargo.toml", "[package]\nname = \"rustls-native-certs\"\n")]);
        assert!(super::native_certs_lack_wasi(&src));
        let out = super::prepare_native_certs(&src.with_extension("out"), "0.8.5", &src).unwrap();
        let lib = std::fs::read_to_string(out.join("src/lib.rs")).unwrap();
        assert!(lib.contains("use macos as platform;\n\n#[cfg(target_os = \"wasi\")]\nmod platform {"), "{lib}");
        assert!(lib.contains("webpki_root_certs::TLS_SERVER_ROOT_CERTS"), "{lib}");
        let manifest = std::fs::read_to_string(out.join("Cargo.toml")).unwrap();
        assert!(
            manifest.ends_with("[target.'cfg(target_os = \"wasi\")'.dependencies.webpki-root-certs]\nversion = \"1\"\n"),
            "{manifest}"
        );
        assert!(!super::native_certs_lack_wasi(&out), "patched once");
        let _ = std::fs::remove_dir_all(src.with_extension("out"));
        let _ = std::fs::remove_dir_all(src);
    }

    #[test]
    fn crossterm_with_crlf_gets_a_terminal_on_wasi() {
        // crossterm ships its sources with `\r\n`.
        let terminal = "pub fn is_raw_mode_enabled() -> io::Result<bool> {\r\n    #[cfg(unix)]\r\n    {\r\n        Ok(sys::is_raw_mode_enabled())\r\n    }\r\n\r\n    #[cfg(windows)]\r\n    {\r\n        sys::is_raw_mode_enabled()\r\n    }\r\n}\r\n";
        let sys = "#[cfg(unix)]\r\nmod unix;\r\n";
        let src = fake_crate("crossterm", &[("src/terminal.rs", terminal), ("src/terminal/sys.rs", sys)]);
        assert!(super::crossterm_lacks_wasi(&src));
        let out = super::prepare_crossterm(&src.with_extension("out"), "0.29.0", &src).unwrap();
        let terminal = std::fs::read_to_string(out.join("src/terminal.rs")).unwrap();
        assert!(terminal.contains(super::CROSSTERM_RAW_HERE_TOO), "{terminal}");
        let sys = std::fs::read_to_string(out.join("src/terminal/sys.rs")).unwrap();
        assert!(sys.starts_with("#[cfg(unix)]\nmod unix;\n"), "{sys}");
        assert!(sys.contains("mod wasi {"), "{sys}");
        assert!(!super::crossterm_lacks_wasi(&out), "patched once");
        let _ = std::fs::remove_dir_all(src.with_extension("out"));
        let _ = std::fs::remove_dir_all(src);
    }

    #[test]
    fn symlink_gets_wasi_links() {
        let lib = "//! Symlinks.\n\n#[cfg(any(target_os = \"redox\", unix))]\nmod internal {}\n\n#[cfg(any(target_os = \"redox\", unix, windows))]\npub fn symlink_file() {}\n";
        let src = fake_crate("symlink", &[("src/lib.rs", lib)]);
        assert!(super::symlink_lacks_wasi(&src));
        let out = super::prepare_symlink(&src.with_extension("out"), "0.1.0", &src).unwrap();
        let lib = std::fs::read_to_string(out.join("src/lib.rs")).unwrap();
        assert!(lib.starts_with("#![cfg_attr(target_os = \"wasi\", feature(wasi_ext))]\n//! Symlinks."), "{lib}");
        assert!(lib.contains(super::SYMLINK_PLATFORMS_WASI), "{lib}");
        assert!(lib.contains("symlink_path as symlink_file"), "{lib}");
        assert!(!super::symlink_lacks_wasi(&out), "patched once");
        let _ = std::fs::remove_dir_all(src.with_extension("out"));
        let _ = std::fs::remove_dir_all(src);
    }
}
