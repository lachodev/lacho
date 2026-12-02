//! The Go language runtime.
//!
//! A module with `go.mod` compiles to `guest.wasm` (`GOOS=wasip1`). The
//! program is the module root when that package is `main`, and
//! `./cmd/<module>` otherwise. `server` may name one command; the module
//! root is the directory above it that holds `go.mod`. The build replaces
//! Go's in-process `net` stand-in, so `net.Listen` and `net.Dial` call the
//! host. The host runs `_start` the same way it runs any other socket guest.
//! WASI has no zoneinfo files, so the build embeds the timezone database
//! and `time.LoadLocation` can name a zone.
//! WASI has no zoneinfo files, so the build embeds the timezone database
//! and `time.LoadLocation` can name a zone.

use std::{
    path::{Path, PathBuf},
    process::Stdio,
    time::{Duration, Instant},
};

use anyhow::{bail, Context};
use async_trait::async_trait;
use lacho_core::builder::{CompileRequest, Language};

mod embed;

const SHIM: &str = include_str!("../shim/net_fake.go");
/// The `mattn/go-sqlite3` replacement that calls the host's SQLite.
const SQLITE_SHIM: &[(&str, &str)] = &[
    ("go.mod", include_str!("../shim/sqlite3/go.mod")),
    ("driver.go", include_str!("../shim/sqlite3/driver.go")),
];
/// sbrk that skips pages an addon engine grew in the shared memory.
const MEM_WASM: &str = include_str!("../shim/mem_wasm.go");
const KEEP_ENV: &[&str] = &["PATH", "HOME", "TMPDIR"];

#[derive(Debug, Clone)]
pub struct GoConfig {
    pub go: PathBuf,
    pub timeout: Duration,
}

impl Default for GoConfig {
    fn default() -> Self {
        Self {
            go: "go".into(),
            timeout: Duration::from_secs(600),
        }
    }
}

pub struct GoLanguage {
    cache: PathBuf,
    cfg: Option<GoConfig>,
}

impl GoLanguage {
    pub fn new(cache: PathBuf, cfg: Option<GoConfig>) -> Self {
        Self { cache, cfg }
    }
}

#[async_trait]
impl Language for GoLanguage {
    fn id(&self) -> &'static str {
        "go"
    }

    fn claims(&self, dir: &Path) -> bool {
        module_root(dir).is_some() && (dir.join("go.mod").is_file() || has_go_files(dir))
    }

    async fn compile(&self, req: CompileRequest<'_>) -> anyhow::Result<()> {
        let Some(cfg) = &self.cfg else {
            bail!(
                "this server does not build Go guests; deploy a compiled guest.wasm (lacho.json \"guest\")"
            );
        };
        let module = module_root(req.dir).context("Go source is not in a module")?;
        let pkg = main_package(&module, req.dir)?;
        embed::prepare(&module, &self.cache, req.log).await?;
        let t = Instant::now();
        let goroot = goroot(&cfg.go).await?;
        let shim_dir = self.cache.join("go").join("shim");
        tokio::fs::create_dir_all(&shim_dir).await?;
        let shim = shim_dir.join("net_fake.go");
        if tokio::fs::read_to_string(&shim).await.ok().as_deref() != Some(SHIM) {
            tokio::fs::write(&shim, SHIM).await?;
        }
        let fd_unix = shim_dir.join("fd_unix.go");
        let fd_wasi = shim_dir.join("fd_wasip1.go");
        let fs_wasi = shim_dir.join("fs_wasip1.go");
        let stubs_wasm = shim_dir.join("stubs_wasm.go");
        let mem_wasm = shim_dir.join("mem_wasm.go");
        if tokio::fs::read_to_string(&mem_wasm).await.ok().as_deref() != Some(MEM_WASM) {
            tokio::fs::write(&mem_wasm, MEM_WASM).await?;
        }
        let mem_sbrk = shim_dir.join("mem_sbrk.go");
        write_mem_sbrk_overlay(&goroot, &mem_sbrk)?;
        let os_wasm = shim_dir.join("os_wasm.go");
        write_os_wasm_overlay(&goroot, &os_wasm)?;
        write_poll_overlay(&goroot, &fd_unix, &fd_wasi, &fs_wasi)?;
        write_stubs_overlay(&goroot, &stubs_wasm)?;
        let http_server = shim_dir.join("http_server.go");
        write_http_server_overlay(&goroot, &http_server)?;
        let lookup_unix = shim_dir.join("lookup_unix.go");
        write_lookup_overlay(&goroot, &lookup_unix)?;
        let overlay = shim_dir.join("overlay.json");
        let body = serde_json::json!({
            "Replace": {
                goroot.join("src/net/net_fake.go").display().to_string(): shim.display().to_string(),
                goroot.join("src/internal/poll/fd_unix.go").display().to_string(): fd_unix.display().to_string(),
                goroot.join("src/internal/poll/fd_wasip1.go").display().to_string(): fd_wasi.display().to_string(),
                goroot.join("src/syscall/fs_wasip1.go").display().to_string(): fs_wasi.display().to_string(),
                goroot.join("src/runtime/stubs_wasm.go").display().to_string(): stubs_wasm.display().to_string(),
                goroot.join("src/runtime/mem_wasm.go").display().to_string(): mem_wasm.display().to_string(),
                goroot.join("src/runtime/mem_sbrk.go").display().to_string(): mem_sbrk.display().to_string(),
                goroot.join("src/net/http/server.go").display().to_string(): http_server.display().to_string(),
                goroot.join("src/net/lookup_unix.go").display().to_string(): lookup_unix.display().to_string(),
                goroot.join("src/runtime/os_wasm.go").display().to_string(): os_wasm.display().to_string(),
            }
        });
        tokio::fs::write(&overlay, serde_json::to_vec_pretty(&body)?).await?;

        let log_path = self
            .cache
            .join("go")
            .join(format!("{}-build.log", req.app_id));
        if let Some(parent) = log_path.parent() {
            tokio::fs::create_dir_all(parent).await?;
        }
        let log_file = std::fs::File::create(&log_path)
            .with_context(|| format!("create {}", log_path.display()))?;
        let guest = req.stage.join("guest.wasm");
        let sqlite_mod = sqlite_modfile(&module, &self.cache, req.app_id)?;
        let mut cmd = tokio::process::Command::new(&cfg.go);
        cmd.env_clear();
        for key in KEEP_ENV {
            if let Some(value) = std::env::var_os(key) {
                cmd.env(key, value);
            }
        }
        cmd.env("GOOS", "wasip1")
            .env("GOARCH", "wasm")
            .env("CGO_ENABLED", "0")
            .env("GOTOOLCHAIN", "local")
            .env("GOCACHE", self.cache.join("go/build"))
            .env("GOMODCACHE", self.cache.join("go/mod"))
            .env("GOFLAGS", "-buildvcs=false")
            .current_dir(&module)
            .arg("build")
            .arg("-tags")
            .arg("timetzdata")
            .arg("-overlay")
            .arg(&overlay);
        if let Some(modfile) = &sqlite_mod {
            cmd.arg("-modfile").arg(modfile);
        }
        cmd.arg("-o")
            .arg(&guest)
            .arg(&pkg)
            .stdout(Stdio::from(log_file.try_clone()?))
            .stderr(Stdio::from(log_file));
        let mut child = cmd.spawn().with_context(|| {
            format!(
                "start {} (install Go or set [builder] go_bin)",
                cfg.go.display()
            )
        })?;
        let status = match tokio::time::timeout(cfg.timeout, child.wait()).await {
            Ok(status) => status.context("wait for go build")?,
            Err(_) => {
                let _ = child.kill().await;
                bail!("go build timed out after {}s", cfg.timeout.as_secs());
            }
        };
        if !status.success() {
            bail!(
                "go build failed ({status})\n{}",
                tail(&log_path).unwrap_or_default()
            );
        }
        let size = tokio::fs::metadata(&guest)
            .await
            .with_context(|| format!("go build wrote no {}", guest.display()))?
            .len();
        req.log.push_str(&format!(
            "go: guest.wasm ({pkg}, {} KiB) in {}\n",
            size / 1024,
            elapsed(t)
        ));
        Ok(())
    }
}

/// A module that imports `github.com/mattn/go-sqlite3` builds against the
/// host driver. The program's go.mod stays as it is.
fn sqlite_modfile(module: &Path, cache: &Path, app_id: &str) -> anyhow::Result<Option<PathBuf>> {
    let gomod = std::fs::read_to_string(module.join("go.mod")).unwrap_or_default();
    let gosum = std::fs::read_to_string(module.join("go.sum")).unwrap_or_default();
    let marker = "github.com/mattn/go-sqlite3";
    if !gomod.contains(marker) && !gosum.contains(marker) {
        return Ok(None);
    }
    let dir = cache.join("go");
    // The driver is compiled into the server and written beside the build:
    // an installed server has no checkout to point the module at.
    let shim = dir.join("lacho-sqlite3");
    std::fs::create_dir_all(&shim)?;
    for (name, text) in SQLITE_SHIM {
        let path = shim.join(name);
        if std::fs::read_to_string(&path).ok().as_deref() != Some(*text) {
            std::fs::write(&path, text).with_context(|| format!("write {}", path.display()))?;
        }
    }
    let mut body = gomod;
    if !body.ends_with('\n') {
        body.push('\n');
    }
    if !body.contains("mattn/go-sqlite3 =>") {
        body.push_str("\nreplace github.com/mattn/go-sqlite3 => ");
        body.push_str(&go_quote(&shim));
        body.push('\n');
    }
    let modfile = dir.join(format!("{app_id}-sqlite.mod"));
    std::fs::write(&modfile, body).with_context(|| format!("write {}", modfile.display()))?;
    if !gosum.is_empty() {
        let sum = dir.join(format!("{app_id}-sqlite.sum"));
        std::fs::write(&sum, gosum).with_context(|| format!("write {}", sum.display()))?;
    }
    Ok(Some(modfile))
}

fn go_quote(path: &Path) -> String {
    let text = path.display().to_string().replace('\\', "/");
    format!("\"{text}\"")
}

/// The nearest directory that contains `go.mod`, starting at `start`.
fn module_root(start: &Path) -> Option<PathBuf> {
    let mut dir = start.to_path_buf();
    loop {
        if dir.join("go.mod").is_file() {
            return Some(dir);
        }
        if !dir.pop() {
            return None;
        }
    }
}

fn has_go_files(dir: &Path) -> bool {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return false;
    };
    rd.flatten().any(|entry| is_source(&entry.file_name()))
}

fn is_source(name: &std::ffi::OsStr) -> bool {
    let Some(name) = name.to_str() else {
        return false;
    };
    name.ends_with(".go") && !name.ends_with("_test.go")
}

/// `.` when the module root is `package main`, `./cmd/<module>` when that
/// command exists, or the package `dir` names when it sits inside the module.
fn main_package(module: &Path, dir: &Path) -> anyhow::Result<String> {
    if dir != module {
        if !is_main_package(dir) {
            bail!("{} is not a Go main package", dir.display());
        }
        return package_path(module, dir);
    }
    if is_main_package(module) {
        return Ok(".".into());
    }
    let name = module_name(module)?;
    let last = name.rsplit('/').next().unwrap_or(&name);
    let preferred = format!("cmd/{last}");
    let commands = command_packages(module);
    if commands.iter().any(|cmd| cmd == &preferred) {
        return Ok(format!("./{preferred}"));
    }
    if commands.is_empty() {
        bail!("Go module {name} has no main package");
    }
    bail!(
        "Go module {name} has no program named {preferred}: {}. Set server to one of them",
        commands.join(", ")
    )
}

fn module_name(module: &Path) -> anyhow::Result<String> {
    let text = std::fs::read_to_string(module.join("go.mod"))
        .with_context(|| format!("read {}", module.join("go.mod").display()))?;
    for line in text.lines() {
        let line = line.trim();
        if let Some(name) = line.strip_prefix("module ") {
            let name = name.split_whitespace().next().unwrap_or("").trim();
            if !name.is_empty() {
                return Ok(name.to_string());
            }
        }
    }
    bail!("{} has no module path", module.join("go.mod").display());
}

fn command_packages(module: &Path) -> Vec<String> {
    let Ok(rd) = std::fs::read_dir(module.join("cmd")) else {
        return Vec::new();
    };
    let mut names = Vec::new();
    for entry in rd.flatten() {
        if !entry.file_type().map(|kind| kind.is_dir()).unwrap_or(false) {
            continue;
        }
        if !is_main_package(&entry.path()) {
            continue;
        }
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        names.push(format!("cmd/{name}"));
    }
    names.sort();
    names
}

fn is_main_package(dir: &Path) -> bool {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return false;
    };
    rd.flatten().any(|entry| {
        is_source(&entry.file_name()) && package_clause(&entry.path()).as_deref() == Some("main")
    })
}

fn package_clause(path: &Path) -> Option<String> {
    let text = std::fs::read_to_string(path).ok()?;
    let mut block = false;
    for line in text.lines() {
        let line = line.trim();
        if block {
            if line.contains("*/") {
                block = false;
            }
            continue;
        }
        if line.is_empty() || line.starts_with("//") {
            continue;
        }
        if line.starts_with("/*") {
            if !line.contains("*/") {
                block = true;
            }
            continue;
        }
        let rest = line.strip_prefix("package ")?;
        return Some(rest.split_whitespace().next()?.to_string());
    }
    None
}

fn package_path(module: &Path, dir: &Path) -> anyhow::Result<String> {
    let rel = dir
        .strip_prefix(module)
        .with_context(|| format!("{} is outside {}", dir.display(), module.display()))?;
    let mut out = String::from("./");
    let mut parts = 0;
    for component in rel.components() {
        match component {
            std::path::Component::Normal(part) => {
                if parts > 0 {
                    out.push('/');
                }
                out.push_str(&part.to_string_lossy());
                parts += 1;
            }
            _ => bail!("{} is outside {}", dir.display(), module.display()),
        }
    }
    if parts == 0 {
        return Ok(".".into());
    }
    Ok(out)
}

/// `mem_sbrk.go` with `lachoSyncBloc()` after every `lock(&memlock)`, so no
/// path computes an address from a stale `bloc` after an engine grew memory.
fn write_mem_sbrk_overlay(goroot: &Path, dest: &Path) -> anyhow::Result<()> {
    let src_path = goroot.join("src/runtime/mem_sbrk.go");
    let src = std::fs::read_to_string(&src_path)
        .with_context(|| format!("read {}", src_path.display()))?;
    let patched = patch_mem_sbrk(&src)?;
    if std::fs::read_to_string(dest).ok().as_deref() != Some(patched.as_str()) {
        std::fs::write(dest, patched).with_context(|| format!("write {}", dest.display()))?;
    }
    Ok(())
}

/// Stock `osinit` claims every page that exists at startup
/// (`blocMax = currentMemory`). With engines merged in, those pages past the
/// Go heap start belong to them (Postgres boots and grows first), so the Go
/// heap claims nothing up front and grows from `lachoAddonEnd`.
fn write_os_wasm_overlay(goroot: &Path, dest: &Path) -> anyhow::Result<()> {
    let src_path = goroot.join("src/runtime/os_wasm.go");
    let src = std::fs::read_to_string(&src_path)
        .with_context(|| format!("read {}", src_path.display()))?;
    let patched = patch_os_wasm(&src)?;
    if std::fs::read_to_string(dest).ok().as_deref() != Some(patched.as_str()) {
        std::fs::write(dest, patched).with_context(|| format!("write {}", dest.display()))?;
    }
    Ok(())
}

fn patch_os_wasm(src: &str) -> anyhow::Result<String> {
    if src.contains("lachoAddonEnd") {
        return Ok(src.to_string());
    }
    let line = "blocMax = uintptr(currentMemory()) * physPageSize";
    let Some(at) = src.find(line) else {
        bail!("os_wasm.go: no initial blocMax to patch");
    };
    let end = at + src[at..].find('\n').unwrap_or(src.len() - at);
    let mut out = String::with_capacity(src.len() + 200);
    out.push_str(&src[..end]);
    out.push_str(
        "\n\t// Lacho: engines share this memory past the Go heap start.\n\tif lachoAddonEnd != 0x4C4143484F524553 {\n\t\tblocMax = bloc\n\t}",
    );
    out.push_str(&src[end..]);
    Ok(out)
}

/// `sysReserveAlignedSbrk` aligns `bloc` before calling `sbrk` and assumes
/// `sbrk` returns that `bloc`. With engines growing the shared memory on
/// other threads `sbrk` may land after their pages, so align whatever it
/// returns (over-allocate by `align`, free the slack).
const ALIGNED_SBRK_STOCK: &str = "\t\t// Round up bloc to align, then allocate size.
\t\tp = alignUp(bloc, align)
\t\tr := sbrk(p + size - bloc)
\t\tif r == nil {
\t\t\tp, size = 0, 0
\t\t} else if l := p - uintptr(r); l > 0 {
\t\t\t// Free the area we skipped over for alignment.
\t\t\tmemFree(r, l)
\t\t\tmemCheck()
\t\t}
";
const ALIGNED_SBRK_LACHO: &str = "\t\t// Lacho: sbrk may land after pages an engine grew concurrently;
\t\t// align wherever it lands.
\t\tr := sbrk(size + align)
\t\tif r == nil {
\t\t\tp, size = 0, 0
\t\t} else {
\t\t\tp = alignUp(uintptr(r), align)
\t\t\tif l := p - uintptr(r); l > 0 {
\t\t\t\tmemFree(r, l)
\t\t\t}
\t\t\tif t := uintptr(r) + memRound(size+align) - (p + size); t > 0 {
\t\t\t\tmemFree(unsafe.Pointer(p+size), t)
\t\t\t}
\t\t\tmemCheck()
\t\t}
";

fn patch_mem_sbrk(src: &str) -> anyhow::Result<String> {
    if !src.contains("lachoSyncBloc()") && !src.contains(ALIGNED_SBRK_STOCK) {
        bail!("mem_sbrk.go: sysReserveAlignedSbrk is not the expected stock code");
    }
    let src = &src.replacen(ALIGNED_SBRK_STOCK, ALIGNED_SBRK_LACHO, 1);
    let mut out = String::with_capacity(src.len() + 256);
    let mut sites = 0;
    for line in src.split_inclusive('\n') {
        out.push_str(line);
        if line.trim() == "lock(&memlock)" && !src.contains("lachoSyncBloc()") {
            let indent: String = line.chars().take_while(|c| c.is_whitespace()).collect();
            out.push_str(&format!("{indent}lachoSyncBloc()\n"));
            sites += 1;
        }
    }
    if sites == 0 && !src.contains("lachoSyncBloc()") {
        bail!("mem_sbrk.go has no memlock sites to patch");
    }
    if !out.contains("lachoAddonEnd") {
        if !out.contains(INIT_BLOC_STOCK) {
            bail!("mem_sbrk.go: initBloc is not the expected stock code");
        }
        out = out.replacen(INIT_BLOC_STOCK, INIT_BLOC_LACHO, 1);
    }
    Ok(out)
}

/// Stock `initBloc` starts the Go heap at the end of Go's own data. With
/// engines linked into the same memory their data comes after it, and the
/// deployer writes where they end into `lachoAddonEnd`
/// (`merge::patch_addon_end` finds the variable by its initial value).
const INIT_BLOC_STOCK: &str = "func initBloc() {
\tbloc = memRound(firstmoduledata.end)
\tblocMax = bloc
}
";
const INIT_BLOC_LACHO: &str = "// lachoAddonEnd is the first byte the Go heap may use. The deployer
// overwrites this magic when an addon engine is linked into the same
// memory. Left as the magic, the heap starts at the end of Go's own data.
var lachoAddonEnd uint64 = 0x4C4143484F524553

func initBloc() {
\tbloc = memRound(firstmoduledata.end)
\tconst lachoMagic = uint64(0x4C4143484F524553)
\tif lachoAddonEnd != lachoMagic && uintptr(lachoAddonEnd) > bloc {
\t\tbloc = memRound(uintptr(lachoAddonEnd))
\t}
\tblocMax = bloc
}
";

/// `net/http` sleeps 500 ms before it closes a connection it answered with
/// an error, so the client's TCP stack reads the reply before a reset. There
/// is no TCP stack on wasip1, and the sleep runs on the program's one thread:
/// the next request would wait it out.
const RST_DELAY_STOCK: &str = "var rstAvoidanceDelay = 500 * time.Millisecond\n";
const RST_SLEEP_STOCK: &str = "\ttime.Sleep(rstAvoidanceDelay)\n";
const RST_SLEEP_LACHO: &str = "\t// Lacho: no TCP stack on wasip1, and the sleep would hold the next request.
\tif runtime.GOOS != \"wasip1\" {
\t\ttime.Sleep(rstAvoidanceDelay)
\t}
";

fn patch_http_server(src: &str) -> anyhow::Result<String> {
    if src.contains("if runtime.GOOS != \"wasip1\" {\n\t\ttime.Sleep(rstAvoidanceDelay)") {
        return Ok(src.to_string());
    }
    if src.matches(RST_SLEEP_STOCK).count() != 1 || src.matches(RST_DELAY_STOCK).count() != 1 {
        bail!("net/http/server.go: the sleep before a close is not the expected stock code");
    }
    // The net shim reaches the delay by name (`net_fake.go` sets it to 0).
    let named = format!("//go:linkname rstAvoidanceDelay\n{RST_DELAY_STOCK}");
    Ok(src
        .replacen(RST_DELAY_STOCK, &named, 1)
        .replacen(RST_SLEEP_STOCK, RST_SLEEP_LACHO, 1))
}

const LOOKUP_HOST_STOCK: &str = "func (r *Resolver) lookupHost(ctx context.Context, host string) (addrs []string, err error) {
\torder, conf := systemConf().hostLookupOrder(r, host)
\tif order == hostLookupCgo {
\t\treturn cgoLookupHost(ctx, host)
\t}
\treturn r.goLookupHostOrder(ctx, host, order, conf)
}";

const LOOKUP_IP_STOCK: &str = "func (r *Resolver) lookupIP(ctx context.Context, network, host string) (addrs []IPAddr, err error) {
\torder, conf := systemConf().hostLookupOrder(r, host)
\tif order == hostLookupCgo {
\t\treturn cgoLookupIP(ctx, network, host)
\t}
\tips, _, err := r.goLookupIPCNAMEOrder(ctx, network, host, order, conf)
\treturn ips, err
}";

/// No name service here, and none is needed: a connection's address is not
/// used, its bytes say where it goes (a TLS server name, an HTTP request's
/// host). A name gets one address, as in the Rust guests.
const LOOKUP_LACHO: &str = "func (r *Resolver) lookupHost(ctx context.Context, host string) (addrs []string, err error) {
\tif host == \"localhost\" {
\t\treturn []string{\"127.0.0.1\"}, nil
\t}
\treturn []string{\"0.0.0.0\"}, nil
}

func (r *Resolver) lookupIP(ctx context.Context, network, host string) (addrs []IPAddr, err error) {
\tif host == \"localhost\" {
\t\treturn []IPAddr{{IP: IPv4(127, 0, 0, 1)}}, nil
\t}
\treturn []IPAddr{{IP: IPv4zero}}, nil
}";

fn patch_lookup(src: &str) -> anyhow::Result<String> {
    if src.matches(LOOKUP_HOST_STOCK).count() != 1 || src.matches(LOOKUP_IP_STOCK).count() != 1 {
        bail!("net/lookup_unix.go: lookupHost or lookupIP is not the expected stock code");
    }
    Ok(src
        .replacen(LOOKUP_IP_STOCK, "", 1)
        .replacen(LOOKUP_HOST_STOCK, LOOKUP_LACHO, 1))
}

fn write_lookup_overlay(goroot: &Path, dest: &Path) -> anyhow::Result<()> {
    let src_path = goroot.join("src/net/lookup_unix.go");
    let src = std::fs::read_to_string(&src_path)
        .with_context(|| format!("read {}", src_path.display()))?;
    let patched = patch_lookup(&src)?;
    if std::fs::read_to_string(dest).ok().as_deref() != Some(patched.as_str()) {
        std::fs::write(dest, patched).with_context(|| format!("write {}", dest.display()))?;
    }
    Ok(())
}

fn write_http_server_overlay(goroot: &Path, dest: &Path) -> anyhow::Result<()> {
    let src_path = goroot.join("src/net/http/server.go");
    let src = std::fs::read_to_string(&src_path)
        .with_context(|| format!("read {}", src_path.display()))?;
    let patched = patch_http_server(&src)?;
    if std::fs::read_to_string(dest).ok().as_deref() != Some(patched.as_str()) {
        std::fs::write(dest, patched).with_context(|| format!("write {}", dest.display()))?;
    }
    Ok(())
}

/// The net shim's poller asks the runtime when Go's next timer is due, so
/// its wait in the host ends then: Go runs timers only while it schedules.
const TIMER_WAIT_GO: &str = r#"
// Nanoseconds until the next timer is due: 0 when one is due now, -1 when
// no timer is waiting.
//
//go:linkname lachoTimerWait
func lachoTimerWait() int64 {
	next := timeSleepUntil()
	if next == maxWhen {
		return -1
	}
	if wait := next - nanotime(); wait > 0 {
		return wait
	}
	return 0
}
"#;

fn write_stubs_overlay(goroot: &Path, dest: &Path) -> anyhow::Result<()> {
    let src_path = goroot.join("src/runtime/stubs_wasm.go");
    let src = std::fs::read_to_string(&src_path)
        .with_context(|| format!("read {}", src_path.display()))?;
    let mut patched = if src.contains("func lachoIdlePause()") {
        src
    } else {
        let with_import = if src.contains("import \"internal/runtime/sys\"") {
            src
        } else {
            src.replacen(
                "package runtime\n",
                "package runtime\n\nimport (\n\t\"internal/runtime/sys\"\n\t_ \"unsafe\"\n)\n",
                1,
            )
        };
        format!(
            "{with_import}\n//go:linkname lachoIdlePause\nfunc lachoIdlePause() {{\n\tpause(sys.GetCallerSP() - 16)\n}}\n"
        )
    };
    if !patched.contains("func lachoTimerWait()") {
        patched.push_str(TIMER_WAIT_GO);
    }
    if std::fs::read_to_string(dest).ok().as_deref() != Some(patched.as_str()) {
        std::fs::write(dest, patched).with_context(|| format!("write {}", dest.display()))?;
    }
    Ok(())
}

fn write_poll_overlay(
    goroot: &Path,
    fd_unix: &Path,
    fd_wasi: &Path,
    fs_wasi: &Path,
) -> anyhow::Result<()> {
    let unix_src = std::fs::read_to_string(goroot.join("src/internal/poll/fd_unix.go"))
        .with_context(|| format!("read {}", goroot.join("src/internal/poll/fd_unix.go").display()))?;
    let wasi_src = std::fs::read_to_string(goroot.join("src/internal/poll/fd_wasip1.go"))
        .with_context(|| {
            format!(
                "read {}",
                goroot.join("src/internal/poll/fd_wasip1.go").display()
            )
        })?;
    let fs_src = std::fs::read_to_string(goroot.join("src/syscall/fs_wasip1.go"))
        .with_context(|| format!("read {}", goroot.join("src/syscall/fs_wasip1.go").display()))?;
    let unix = patch_fd_unix(&unix_src)?;
    let wasi = patch_fd_wasip1(&wasi_src)?;
    let fs = patch_fs_wasip1(&fs_src)?;
    if std::fs::read_to_string(fd_unix).ok().as_deref() != Some(unix.as_str()) {
        std::fs::write(fd_unix, unix).with_context(|| format!("write {}", fd_unix.display()))?;
    }
    if std::fs::read_to_string(fd_wasi).ok().as_deref() != Some(wasi.as_str()) {
        std::fs::write(fd_wasi, wasi).with_context(|| format!("write {}", fd_wasi.display()))?;
    }
    if std::fs::read_to_string(fs_wasi).ok().as_deref() != Some(fs.as_str()) {
        std::fs::write(fs_wasi, fs).with_context(|| format!("write {}", fs_wasi.display()))?;
    }
    Ok(())
}

fn patch_fs_wasip1(src: &str) -> anyhow::Result<String> {
    let pairs = [
        (
            "func Open(path string, openmode int, perm uint32) (int, error) {\n\tif path == \"\" {\n\t\treturn -1, EINVAL\n\t}\n\tdirFd, pathPtr, pathLen := preparePath(path)\n\treturn openat(dirFd, pathPtr, pathLen, openmode, perm)\n}",
            "func Open(path string, openmode int, perm uint32) (int, error) {\n\tif path == \"\" {\n\t\treturn -1, EINVAL\n\t}\n\tst, _ := lachoCall(5, path, nil)\n\tdirFd, pathPtr, pathLen := preparePath(path)\n\tfd, err := openat(dirFd, pathPtr, pathLen, openmode, perm)\n\tlachoNoteOpen(fd, err, openmode, st)\n\treturn fd, err\n}",
        ),
        (
            "func Stat(path string, st *Stat_t) error {\n\tif path == \"\" {\n\t\treturn EINVAL\n\t}\n\tdirFd, pathPtr, pathLen := preparePath(path)\n\terrno := path_filestat_get(dirFd, LOOKUP_SYMLINK_FOLLOW, pathPtr, pathLen, unsafe.Pointer(st))\n\tsetDefaultMode(st)\n\treturn errnoErr(errno)\n}",
            "func Stat(path string, st *Stat_t) error {\n\treturn lachoStat(path, st)\n}",
        ),
        (
            "func Lstat(path string, st *Stat_t) error {\n\tif path == \"\" {\n\t\treturn EINVAL\n\t}\n\tdirFd, pathPtr, pathLen := preparePath(path)\n\terrno := path_filestat_get(dirFd, 0, pathPtr, pathLen, unsafe.Pointer(st))\n\tsetDefaultMode(st)\n\treturn errnoErr(errno)\n}",
            "func Lstat(path string, st *Stat_t) error {\n\treturn lachoStat(path, st)\n}",
        ),
        (
            "func Unlink(path string) error {\n\tif path == \"\" {\n\t\treturn EINVAL\n\t}\n\tdirFd, pathPtr, pathLen := preparePath(path)\n\terrno := path_unlink_file(dirFd, pathPtr, pathLen)\n\treturn errnoErr(errno)\n}",
            "func Unlink(path string) error {\n\t_, err := lachoCall(8, path, nil)\n\treturn err\n}",
        ),
        (
            "func Rmdir(path string) error {\n\tif path == \"\" {\n\t\treturn EINVAL\n\t}\n\tdirFd, pathPtr, pathLen := preparePath(path)\n\terrno := path_remove_directory(dirFd, pathPtr, pathLen)\n\treturn errnoErr(errno)\n}",
            "func Rmdir(path string) error {\n\t_, err := lachoCall(9, path, nil)\n\treturn err\n}",
        ),
        (
            "func Rename(from, to string) error {\n\tif from == \"\" || to == \"\" {\n\t\treturn EINVAL\n\t}\n\toldDirFd, oldPathPtr, oldPathLen := preparePath(from)\n\tnewDirFd, newPathPtr, newPathLen := preparePath(to)\n\terrno := path_rename(\n\t\toldDirFd,\n\t\toldPathPtr,\n\t\toldPathLen,\n\t\tnewDirFd,\n\t\tnewPathPtr,\n\t\tnewPathLen,\n\t)\n\treturn errnoErr(errno)\n}",
            "func Rename(from, to string) error {\n\tif from == \"\" || to == \"\" {\n\t\treturn EINVAL\n\t}\n\t_, err := lachoCall(7, from, []byte(to))\n\treturn err\n}",
        ),
    ];
    let mut out = src.to_string();
    for (from, to) in pairs {
        if !out.contains(from) {
            bail!("Go wasip1 fs source has no expected function");
        }
        out = out.replacen(from, to, 1);
    }
    let imports = "import (\n\t\"internal/stringslite\"\n\t\"runtime\"\n\t\"structs\"\n\t\"unsafe\"\n)";
    if !out.contains(imports) {
        bail!("Go wasip1 fs source has an unexpected import block");
    }
    let out = out.replacen(
        imports,
        "import (\n\t\"internal/stringslite\"\n\t\"runtime\"\n\t\"structs\"\n\t\"sync\"\n\t\"unsafe\"\n)",
        1,
    );
    Ok(format!("{out}\n{SYSCALL_IO}"))
}

const SYSCALL_IO: &str = r#"
//go:wasmimport lacho_host file_io
func lachoFileIO(op int32, path *byte, pathLen int32, off int64, in *byte, inLen int32, readLen int32, nOut *int32) int32

//go:wasmimport lacho_host io_poll
func lachoIOPoll(id int32, out *byte, outCap int32, nOut *int32) int32

//go:linkname lachoRegister net.lachoRegister
func lachoRegister(id int32) chan struct{}

// The stat Open already took, kept for the first Fstat of a read-only fd.
// internal/poll takes it (and drops it on write or close).
var lachoOpenStats struct {
	sync.Mutex
	m map[int][]byte
}

func lachoNoteOpen(fd int, err error, openmode int, st []byte) {
	if err != nil || len(st) < 17 || openmode&(O_WRONLY|O_RDWR|O_CREAT|O_TRUNC|O_APPEND) != 0 {
		return
	}
	lachoOpenStats.Lock()
	if lachoOpenStats.m == nil {
		lachoOpenStats.m = make(map[int][]byte)
	}
	lachoOpenStats.m[fd] = st
	lachoOpenStats.Unlock()
}

//go:linkname lachoTakeOpenStat
func lachoTakeOpenStat(fd int) []byte {
	lachoOpenStats.Lock()
	st := lachoOpenStats.m[fd]
	delete(lachoOpenStats.m, fd)
	lachoOpenStats.Unlock()
	return st
}

func lachoStat(path string, st *Stat_t) error {
	if path == "" {
		return EINVAL
	}
	raw, err := lachoCall(5, path, nil)
	if err != nil {
		return err
	}
	if st == nil {
		return nil
	}
	if len(raw) < 17 {
		return EIO
	}
	if raw[0] == 2 {
		st.Filetype = FILETYPE_DIRECTORY
	} else {
		st.Filetype = FILETYPE_REGULAR_FILE
	}
	st.Size = lachoU64(raw[1:9])
	st.Mtime = lachoU64(raw[9:17])
	st.Atime = st.Mtime
	st.Ctime = st.Mtime
	st.Nlink = 1
	setDefaultMode(st)
	return nil
}

func lachoU64(b []byte) uint64 {
	var n uint64
	for i := 0; i < 8 && i < len(b); i++ {
		n |= uint64(b[i]) << (8 * i)
	}
	return n
}

func lachoCall(op int32, path string, input []byte) ([]byte, error) {
	if path == "" {
		return nil, EINVAL
	}
	pb := []byte(path)
	scratch := byte(0)
	in := &scratch
	inLen := int32(0)
	if len(input) > 0 {
		in = &input[0]
		inLen = int32(len(input))
	}
	var n int32
	rc := lachoFileIO(op, &pb[0], int32(len(pb)), 0, in, inLen, 0, &n)
	if rc < 0 {
		return nil, ENOENT
	}
	id := n
	buf := make([]byte, 256)
	for {
		var got int32
		rc = lachoIOPoll(id, &buf[0], int32(len(buf)), &got)
		if rc == 3 {
			<-lachoRegister(id)
			continue
		}
		if rc == 2 {
			if got <= 0 || got > 16*1024*1024 {
				return nil, EIO
			}
			buf = make([]byte, got)
			continue
		}
		if rc != 0 {
			return nil, ENOENT
		}
		return append([]byte(nil), buf[:got]...), nil
	}
}
"#;

fn patch_fd_unix(src: &str) -> anyhow::Result<String> {
    let pread = if src.contains("n, err = syscall.Pread(fd.Sysfd, p, off)") {
        (
            "n, err = syscall.Pread(fd.Sysfd, p, off)",
            "n, err = lachoPread(fd, p, off)",
        )
    } else if src.contains("return syscall.Pread(fd.Sysfd, p, off)") {
        (
            "return syscall.Pread(fd.Sysfd, p, off)",
            "return lachoPread(fd, p, off)",
        )
    } else {
        bail!("Go poll source has no pread call");
    };
    let pairs = [
        (
            "func (fd *FD) Close() error {\n\tif !fd.fdmu.increfAndClose() {",
            "func (fd *FD) Close() error {\n\tlachoForget(fd)\n\tif !fd.fdmu.increfAndClose() {",
        ),
        (
            "n, err := ignoringEINTRIO(syscall.Read, fd.Sysfd, p)",
            "n, err := lachoRead(fd, p)",
        ),
        (
            "n, err := ignoringEINTRIO(syscall.Write, fd.Sysfd, p[nn:max])",
            "n, err := lachoWrite(fd, p[nn:max])",
        ),
        (
            "return ignoringEINTRIO(syscall.Write, fd.Sysfd, p)",
            "return lachoWrite(fd, p)",
        ),
        pread,
        (
            "n, err := syscall.Pwrite(fd.Sysfd, p[nn:max], off+int64(nn))",
            "n, err := lachoPwrite(fd, p[nn:max], off+int64(nn))",
        ),
        (
            "\t\treturn syscall.Fstat(fd.Sysfd, s)",
            "\t\tif fd.isFile && fd.Path != \"\" {\n\t\t\treturn lachoFstat(fd, s)\n\t\t}\n\t\treturn syscall.Fstat(fd.Sysfd, s)",
        ),
    ];
    let mut out = src.to_string();
    for (from, to) in pairs {
        if !out.contains(from) {
            bail!("Go poll source has no `{from}`");
        }
        out = out.replacen(from, to, 1);
    }
    Ok(out)
}

fn patch_fd_wasip1(src: &str) -> anyhow::Result<String> {
    let from = "import (\n\t\"internal/byteorder\"\n\t\"sync/atomic\"\n\t\"syscall\"\n\t\"unsafe\"\n)";
    if !src.contains(from) {
        bail!("Go wasip1 poll source has an unexpected import block");
    }
    let patched = src.replacen(
        from,
        "import (\n\t\"internal/byteorder\"\n\t\"sync\"\n\t\"sync/atomic\"\n\t\"syscall\"\n\t\"unsafe\"\n)",
        1,
    );
    let dir_from = "func (fd *FD) ReadDirent(buf []byte) (int, error) {\n\tn, err := fd.ReadDir(buf, fd.Dircookie)";
    let dir_to = "func (fd *FD) ReadDirent(buf []byte) (int, error) {\n\tif fd.Path != \"\" {\n\t\treturn lachoReadDirent(fd, buf)\n\t}\n\tn, err := fd.ReadDir(buf, fd.Dircookie)";
    if !patched.contains(dir_from) {
        bail!("Go wasip1 poll source has no ReadDirent");
    }
    let patched = patched.replacen(dir_from, dir_to, 1);
    Ok(format!("{patched}\n{POLL_IO}"))
}

const POLL_IO: &str = r#"
//go:wasmimport lacho_host file_io
func lachoFileIO(op int32, path *byte, pathLen int32, off int64, in *byte, inLen int32, readLen int32, nOut *int32) int32

//go:wasmimport lacho_host io_poll
func lachoIOPoll(id int32, out *byte, outCap int32, nOut *int32) int32

//go:linkname lachoRegister net.lachoRegister
func lachoRegister(id int32) chan struct{}

//go:linkname lachoTakeOpenStat syscall.lachoTakeOpenStat
func lachoTakeOpenStat(fd int) []byte

var lachoFileOff sync.Map

// Offset where the last read came back short. The host fills a read up to
// its length unless the file ends, so the next read at that offset is end of
// file without asking again. It holds for that one read only, so a reader
// waiting for appended data still reaches the host.
var lachoEOF sync.Map

// The host fills at most this much per read; a longer read is not a hint.
const lachoMaxRead = 8 << 20

func lachoForget(fd *FD) {
	lachoFileOff.Delete(fd.Sysfd)
	lachoEOF.Delete(fd.Sysfd)
	lachoTakeOpenStat(fd.Sysfd)
	lachoDirs.Delete(fd.Sysfd)
}

func lachoAtEOF(fd *FD, off int64) bool {
	v, ok := lachoEOF.LoadAndDelete(fd.Sysfd)
	return ok && v.(int64) == off
}

func lachoRead(fd *FD, p []byte) (int, error) {
	if !fd.isFile || fd.Path == "" || len(p) == 0 {
		return ignoringEINTRIO(syscall.Read, fd.Sysfd, p)
	}
	off := lachoOffset(fd)
	if lachoAtEOF(fd, off) {
		return 0, nil
	}
	return lachoFile(fd, 1, p, off, false)
}

func lachoWrite(fd *FD, p []byte) (int, error) {
	if !fd.isFile || fd.Path == "" || len(p) == 0 {
		return ignoringEINTRIO(syscall.Write, fd.Sysfd, p)
	}
	n, err := lachoFile(fd, 2, p, lachoOffset(fd), true)
	return n, err
}

func lachoPread(fd *FD, p []byte, off int64) (int, error) {
	if !fd.isFile || fd.Path == "" || len(p) == 0 {
		return syscall.Pread(fd.Sysfd, p, off)
	}
	if lachoAtEOF(fd, off) {
		return 0, nil
	}
	return lachoFile(fd, 3, p, off, false)
}

func lachoPwrite(fd *FD, p []byte, off int64) (int, error) {
	if !fd.isFile || fd.Path == "" || len(p) == 0 {
		return syscall.Pwrite(fd.Sysfd, p, off)
	}
	return lachoFile(fd, 4, p, off, true)
}

func lachoOffset(fd *FD) int64 {
	off, _ := lachoFileOff.Load(fd.Sysfd)
	n, _ := off.(int64)
	return n
}

func lachoFile(fd *FD, op int32, p []byte, off int64, write bool) (int, error) {
	path := []byte(fd.Path)
	scratch := byte(0)
	in := &scratch
	inLen := int32(0)
	readLen := int32(len(p))
	if write {
		in = &p[0]
		inLen = int32(len(p))
		readLen = 0
	}
	var n int32
	rc := lachoFileIO(op, &path[0], int32(len(path)), off, in, inLen, readLen, &n)
	if rc < 0 {
		return 0, syscall.EIO
	}
	id := n
	buf := make([]byte, len(p))
	for {
		var got int32
		rc = lachoIOPoll(id, &buf[0], int32(len(buf)), &got)
		if rc == 3 {
			<-lachoRegister(id)
			continue
		}
		if rc == 2 {
			if got <= 0 || got > 16*1024*1024 {
				return 0, syscall.EIO
			}
			buf = make([]byte, got)
			continue
		}
		if rc != 0 {
			return 0, syscall.EIO
		}
		if write {
			lachoEOF.Delete(fd.Sysfd)
			lachoTakeOpenStat(fd.Sysfd)
			lachoFileOff.Store(fd.Sysfd, off+int64(len(p)))
			return len(p), nil
		}
		if got > int32(len(p)) {
			got = int32(len(p))
		}
		copy(p, buf[:got])
		if got < readLen && readLen <= lachoMaxRead {
			lachoEOF.Store(fd.Sysfd, off+int64(got))
		}
		lachoFileOff.Store(fd.Sysfd, off+int64(got))
		return int(got), nil
	}
}

func lachoFstat(fd *FD, st *syscall.Stat_t) error {
	if raw := lachoTakeOpenStat(fd.Sysfd); raw != nil {
		return lachoFillStat(raw, st)
	}
	raw, err := lachoBytes(fd.Path, 5, nil)
	if err != nil {
		return err
	}
	return lachoFillStat(raw, st)
}

func lachoFillStat(raw []byte, st *syscall.Stat_t) error {
	if len(raw) < 17 {
		return syscall.EIO
	}
	if raw[0] == 2 {
		st.Filetype = syscall.FILETYPE_DIRECTORY
	} else {
		st.Filetype = syscall.FILETYPE_REGULAR_FILE
	}
	st.Size = lachoU64(raw[1:9])
	st.Mtime = lachoU64(raw[9:17])
	st.Atime = st.Mtime
	st.Ctime = st.Mtime
	st.Nlink = 1
	if st.Filetype == syscall.FILETYPE_DIRECTORY {
		st.Mode = 0o700
	} else {
		st.Mode = 0o600
	}
	return nil
}

func lachoU64(b []byte) uint64 {
	var n uint64
	for i := 0; i < 8 && i < len(b); i++ {
		n |= uint64(b[i]) << (8 * i)
	}
	return n
}

type lachoEnt struct {
	name string
	kind byte
}

var lachoDirs sync.Map

func lachoReadDirent(fd *FD, buf []byte) (int, error) {
	var ents []lachoEnt
	if fd.Dircookie == 0 {
		raw, err := lachoBytes(fd.Path, 6, nil)
		if err != nil {
			return 0, err
		}
		ents = lachoParseList(raw)
		lachoDirs.Store(fd.Sysfd, ents)
	} else if v, ok := lachoDirs.Load(fd.Sysfd); ok {
		ents = v.([]lachoEnt)
	}
	i := int(fd.Dircookie)
	if i < 0 || i >= len(ents) {
		return 0, nil
	}
	n := 0
	for i < len(ents) {
		rec := lachoDirent(ents[i], uint64(i+1))
		if n+len(rec) > len(buf) {
			if n == 0 {
				return 0, syscall.EINVAL
			}
			break
		}
		copy(buf[n:], rec)
		n += len(rec)
		i++
	}
	fd.Dircookie = syscall.Dircookie(i)
	return n, nil
}

func lachoParseList(raw []byte) []lachoEnt {
	var out []lachoEnt
	i := 0
	for i+3 <= len(raw) {
		n := int(raw[i]) | int(raw[i+1])<<8
		i += 2
		if n < 0 || i+n+1 > len(raw) {
			break
		}
		out = append(out, lachoEnt{name: string(raw[i : i+n]), kind: raw[i+n]})
		i += n + 1
	}
	return out
}

func lachoDirent(ent lachoEnt, next uint64) []byte {
	nb := []byte(ent.name)
	rec := make([]byte, 24+len(nb))
	for i := 0; i < 8; i++ {
		rec[i] = byte(next >> (8 * i))
	}
	rec[8] = 1
	n := uint32(len(nb))
	rec[16] = byte(n)
	rec[17] = byte(n >> 8)
	rec[18] = byte(n >> 16)
	rec[19] = byte(n >> 24)
	rec[20] = byte(syscall.FILETYPE_REGULAR_FILE)
	if ent.kind == 2 {
		rec[20] = byte(syscall.FILETYPE_DIRECTORY)
	}
	copy(rec[24:], nb)
	return rec
}

func lachoBytes(path string, op int32, input []byte) ([]byte, error) {
	if path == "" {
		return nil, syscall.EINVAL
	}
	pb := []byte(path)
	scratch := byte(0)
	in := &scratch
	inLen := int32(0)
	if len(input) > 0 {
		in = &input[0]
		inLen = int32(len(input))
	}
	var n int32
	rc := lachoFileIO(op, &pb[0], int32(len(pb)), 0, in, inLen, 0, &n)
	if rc < 0 {
		return nil, syscall.ENOENT
	}
	id := n
	buf := make([]byte, 256)
	for {
		var got int32
		rc = lachoIOPoll(id, &buf[0], int32(len(buf)), &got)
		if rc == 3 {
			<-lachoRegister(id)
			continue
		}
		if rc == 2 {
			if got <= 0 || got > 16*1024*1024 {
				return nil, syscall.EIO
			}
			buf = make([]byte, got)
			continue
		}
		if rc != 0 {
			return nil, syscall.ENOENT
		}
		return append([]byte(nil), buf[:got]...), nil
	}
}
"#;

async fn goroot(go: &Path) -> anyhow::Result<PathBuf> {
    let mut cmd = tokio::process::Command::new(go);
    cmd.env_clear();
    for key in KEEP_ENV {
        if let Some(value) = std::env::var_os(key) {
            cmd.env(key, value);
        }
    }
    cmd.args(["env", "GOROOT"]);
    let out = cmd
        .output()
        .await
        .with_context(|| format!("run {} env GOROOT", go.display()))?;
    if !out.status.success() {
        bail!(
            "{} env GOROOT failed ({})\n{}",
            go.display(),
            out.status,
            String::from_utf8_lossy(&out.stderr)
        );
    }
    let path = String::from_utf8(out.stdout).context("GOROOT is not utf-8")?;
    let path = PathBuf::from(path.trim());
    if !path.join("src/net/net_fake.go").is_file() {
        bail!("GOROOT {} has no src/net/net_fake.go", path.display());
    }
    Ok(path)
}

fn tail(path: &Path) -> anyhow::Result<String> {
    let bytes = std::fs::read(path).unwrap_or_default();
    let start = bytes.len().saturating_sub(4 << 10);
    Ok(String::from_utf8_lossy(&bytes[start..]).into_owned())
}

fn elapsed(t: Instant) -> String {
    let ms = t.elapsed().as_millis();
    if ms >= 1000 {
        format!("{:.1}s", ms as f64 / 1000.0)
    } else {
        format!("{ms}ms")
    }
}

#[cfg(test)]
mod patch_tests {
    use super::*;

    /// A stock Go tree gets what the engines need: where the Go heap may
    /// start, and no sleep before a close. A tree that already has them is
    /// left as it is; one that looks different is refused.
    #[test]
    fn a_stock_go_runtime_is_patched() {
        let stock = format!("package runtime\n{ALIGNED_SBRK_STOCK}\tlock(&memlock)\n{INIT_BLOC_STOCK}");
        let patched = patch_mem_sbrk(&stock).unwrap();
        assert!(patched.contains("var lachoAddonEnd uint64 = 0x4C4143484F524553"));
        assert!(patched.contains("bloc = memRound(uintptr(lachoAddonEnd))"));
        assert!(patched.contains("\tlock(&memlock)\n\tlachoSyncBloc()\n"));
        assert_eq!(patched.matches("func initBloc()").count(), 1);
        assert!(patch_mem_sbrk(&stock.replace("blocMax = bloc", "blocMax = 0")).is_err());

        let stock = "package http\n\nvar rstAvoidanceDelay = 500 * time.Millisecond\n\nfunc f() {\n\ttime.Sleep(rstAvoidanceDelay)\n}\n";
        let patched = patch_http_server(stock).unwrap();
        assert!(patched.contains("//go:linkname rstAvoidanceDelay\nvar rstAvoidanceDelay = 500 * time.Millisecond\n"));
        assert!(patched.contains("\tif runtime.GOOS != \"wasip1\" {\n\t\ttime.Sleep(rstAvoidanceDelay)\n\t}\n"));
        assert_eq!(patch_http_server(&patched).unwrap(), patched);
        assert!(patch_http_server("package http\n").is_err());
    }
}

