//! Deploy artifacts on disk.
//!
//! ```text
//! {app}/releases/{deploy_id}/manifest.json
//!                            guest.wasm     prepared (snapshot exports added)
//!                            guest.cwasm    precompiled for this engine
//!                            vfs-chunks/    read-only files for lacho_host::vfs_read
//!                            static/        files the edge serves without the guest
//! {app}/current -> releases/{deploy_id}
//! ```
//!
//! A deploy is staged, validated and compiled in its own release directory,
//! then `current` is swapped with one atomic rename. A failed deploy never
//! touches the live release.

use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};

use crate::WasmtimeResult;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use wasmtime::{Engine, Linker, Module};

use crate::guest::{self, HostState};
use crate::snapshot;

pub const MANIFEST_VERSION: u32 = 2;
const CURRENT: &str = "current";
const RELEASES: &str = "releases";
/// Releases kept besides `current`, newest first.
const KEEP_PREVIOUS: usize = 1;

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct GuestManifest {
    /// SHA-256 of the prepared module. Snapshots must match it.
    pub runtime_id: String,
    pub wasm_bytes: u64,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct Manifest {
    pub version: u32,
    pub deploy_id: String,
    pub deployed_at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub guest: Option<GuestManifest>,
    #[serde(default)]
    pub vfs_chunks: bool,
    #[serde(default)]
    pub static_dir: bool,
    /// Unknown non-file paths serve `index.html` (single-page apps).
    #[serde(default)]
    pub spa: bool,
    /// Path prefixes always served from `static/`, never the guest.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub static_prefixes: Vec<String>,
    /// With `spa`, these prefixes are handled by the guest. Other page navigations serve `index.html`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub guest_prefixes: Vec<String>,
    /// File under `static/` served with 404 for misses.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub not_found: Option<String>,
}

/// Static-serving options recorded with a deploy.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct DeployOptions {
    #[serde(default)]
    pub spa: bool,
    #[serde(default)]
    pub static_prefixes: Vec<String>,
    #[serde(default)]
    pub guest_prefixes: Vec<String>,
    #[serde(default)]
    pub not_found: Option<String>,
}

pub fn current_dir(app_dir: &Path) -> PathBuf {
    app_dir.join(CURRENT)
}

pub fn read_manifest(app_dir: &Path) -> Result<Option<Manifest>> {
    let path = current_dir(app_dir).join("manifest.json");
    match fs::read(&path) {
        Ok(bytes) => {
            let m: Manifest = serde_json::from_slice(&bytes)
                .with_context(|| format!("parse {}", path.display()))?;
            if m.version != MANIFEST_VERSION {
                bail!(
                    "{} has manifest version {}, expected {MANIFEST_VERSION}",
                    path.display(),
                    m.version
                );
            }
            Ok(Some(m))
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e).with_context(|| format!("read {}", path.display())),
    }
}

/// Move a staged build into a new release and make it current.
///
/// `stage` may contain `guest.wasm`, `vfs-chunks/` and `static/`. At least one
/// of `guest.wasm` or `static/` is required. The stage directory is consumed.
pub(crate) fn install(
    engine: &Engine,
    linker: &Linker<HostState>,
    app_dir: &Path,
    deploy_id: &str,
    stage: &Path,
    opts: &DeployOptions,
    attached: &[String],
) -> Result<Manifest> {
    if !valid_deploy_id(deploy_id) {
        bail!("invalid deploy id `{deploy_id}`");
    }
    let releases = app_dir.join(RELEASES);
    fs::create_dir_all(&releases).with_context(|| format!("create {}", releases.display()))?;
    let release = releases.join(deploy_id);
    if release.exists() {
        fs::remove_dir_all(&release).with_context(|| format!("remove {}", release.display()))?;
    }
    fs::create_dir_all(&release)?;

    let built = (|| -> Result<Manifest> {
        let guest_src = stage.join("guest.wasm");
        let guest = match take_built(engine, linker, stage, &release, attached)? {
            Some(guest) => Some(guest),
            None if guest_src.is_file() => Some(compile_guest(engine, linker, &guest_src, &release, attached)?),
            None if stage.join(GUEST_RAW).is_file() => Some(compile_guest(engine, linker, &stage.join(GUEST_RAW), &release, attached)?),
            None => None,
        };
        let vfs_chunks = move_dir(&stage.join("vfs-chunks"), &release.join("vfs-chunks"))?;
        if vfs_chunks && !release.join("vfs-chunks/index.json").is_file() {
            bail!("vfs-chunks/ has no index.json");
        }
        let static_dir = move_dir(&stage.join("static"), &release.join("static"))?;
        move_dir(&stage.join(FILES), &release.join(FILES))?;
        if guest.is_none() && !static_dir {
            bail!("deploy has neither guest.wasm nor static/");
        }
        if let Some(nf) = &opts.not_found {
            if !static_dir
                || !release
                    .join("static")
                    .join(nf.trim_start_matches('/'))
                    .is_file()
            {
                bail!("not_found page `{nf}` is not in static/");
            }
        }
        if opts.spa && !release.join("static/index.html").is_file() {
            bail!("spa deploy needs static/index.html");
        }
        let manifest = Manifest {
            version: MANIFEST_VERSION,
            deploy_id: deploy_id.to_string(),
            deployed_at: chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
            guest,
            vfs_chunks,
            static_dir,
            spa: opts.spa,
            static_prefixes: opts.static_prefixes.clone(),
            guest_prefixes: opts.guest_prefixes.clone(),
            not_found: opts.not_found.clone(),
        };
        fs::write(
            release.join("manifest.json"),
            serde_json::to_vec_pretty(&manifest)?,
        )?;
        Ok(manifest)
    })();

    let manifest = match built {
        Ok(m) => m,
        Err(e) => {
            let _ = fs::remove_dir_all(&release);
            return Err(e);
        }
    };
    swap_current(app_dir, deploy_id)?;
    put_files(&release.join(FILES), &app_dir.join(FILES))
        .context("put the release's files in the app's folder")?;
    // The memory image belongs to the previous program.
    let _ = snapshot::invalidate(app_dir);
    prune_releases(app_dir, deploy_id);
    Ok(manifest)
}

/// The program's files in a release (`lacho.json` `files`), and the app's
/// own folder the program sees as `.`.
const FILES: &str = "files";

/// Replace each top-level entry of the release's files in the app's folder.
/// What the program wrote elsewhere (`storage/`, a database file) stays.
fn put_files(release_files: &Path, app_files: &Path) -> Result<()> {
    if !release_files.is_dir() {
        return Ok(());
    }
    fs::create_dir_all(app_files)?;
    for entry in fs::read_dir(release_files)? {
        let entry = entry?;
        let to = app_files.join(entry.file_name());
        match fs::symlink_metadata(&to) {
            Ok(m) if m.is_dir() => fs::remove_dir_all(&to)?,
            Ok(_) => fs::remove_file(&to)?,
            Err(_) => {}
        }
        if entry.file_type()?.is_dir() {
            copy_dir(&entry.path(), &to)?;
        } else {
            fs::copy(entry.path(), &to)?;
        }
    }
    Ok(())
}

/// Raw guest as built, kept so a policy change can re-link engines.
const GUEST_RAW: &str = "guest.raw.wasm";
/// Addon kinds the release's guest.wasm was stitched for.
const MERGED_FOR: &str = "merged.json";

fn compile_guest(
    engine: &Engine,
    linker: &Linker<HostState>,
    src: &Path,
    release: &Path,
    attached: &[String],
) -> Result<GuestManifest> {
    let raw = fs::read(src).with_context(|| format!("read {}", src.display()))?;
    compile_raw(engine, linker, raw, release, attached)
}

/// A component-model binary (layer 1), not a core module.
fn is_component(wasm: &[u8]) -> bool {
    wasm.len() >= 8 && wasm[..4] == *b"\0asm" && wasm[4..8] == [0x0d, 0x00, 0x01, 0x00]
}

/// The guest as it runs: the engines in `attached` linked in, on the app's
/// shared memory, with the exports an image needs.
fn prepare_raw(raw: &[u8], attached: &[String]) -> Result<Vec<u8>> {
    if is_component(raw) {
        bail!("guest.wasm is a WASI component; Lacho runs core wasm modules (wasm32-wasip1)");
    }
    let raw = raw.to_vec();
    let stitched = match crate::merge::find_toolchain() {
        Some(tc) => crate::merge::prepare_shared_guest(&raw, &tc, attached)
            .with_context(|| format!("prepare shared-memory guest from {}", tc.display()))?,
        None => {
            if !attached.is_empty() {
                tracing::warn!("no engine builds found (LACHO_TOOLCHAIN, .toolchain, or addons beside the binary); engines keep their own memories");
            }
            raw
        }
    };
    // A threads build (merged or not) imports the app's shared memory, of the
    // app memory's type.
    let stitched = if crate::merge::imports_shared_memory_bytes(&stitched)? {
        crate::merge::share_memory(&stitched)?
    } else {
        stitched
    };
    snapshot::with_snapshot_exports(&stitched).context("prepare guest module")
}

fn sorted(attached: &[String]) -> Vec<String> {
    let mut attached = attached.to_vec();
    attached.sort();
    attached.dedup();
    attached
}

fn compile_raw(
    engine: &Engine,
    linker: &Linker<HostState>,
    raw: Vec<u8>,
    release: &Path,
    attached: &[String],
) -> Result<GuestManifest> {
    let attached = sorted(attached);
    let prepared = prepare_raw(&raw, &attached)?;
    fs::write(release.join(GUEST_RAW), &raw)?;
    fs::write(release.join(MERGED_FOR), serde_json::to_vec(&attached)?)?;
    let module = Module::from_binary(engine, &prepared).wt().context("compile guest module")?;
    guest::validate_module(linker, &module)?;
    let runtime_id = hex::encode(Sha256::digest(&prepared));
    fs::write(release.join("guest.wasm"), &prepared)?;
    fs::write(
        release.join("guest.cwasm"),
        module.serialize().wt().context("serialize compiled guest")?,
    )?;
    Ok(GuestManifest {
        runtime_id,
        wasm_bytes: prepared.len() as u64,
    })
}

/// A guest built somewhere else ([`package_guest`]): its linked module and,
/// when `native` is set, its compiled code, taken as they are when they were
/// linked for the app's engines and compiled for this server. `None` when
/// they were not: the server links and compiles it again.
///
/// Compiled code runs as it is, so only the operator's deploys may bring it
/// (the upload drops it otherwise).
fn take_built(
    engine: &Engine,
    linker: &Linker<HostState>,
    stage: &Path,
    release: &Path,
    attached: &[String],
) -> Result<Option<GuestManifest>> {
    let (prepared, raw, merged, native) =
        (stage.join(BUILT_GUEST), stage.join(GUEST_RAW), stage.join(MERGED_FOR), stage.join("guest.cwasm"));
    if !prepared.is_file() || !raw.is_file() || !merged.is_file() {
        return Ok(None);
    }
    let linked_for: Vec<String> = serde_json::from_slice(&fs::read(&merged)?).context("read merged.json")?;
    let engines = fs::read_to_string(stage.join(ENGINES_ID)).unwrap_or_default();
    if engines.trim() != crate::merge::engines_id() {
        tracing::info!("built guest was linked with other engine builds than this server's: linking it again here");
        return Ok(None);
    }
    if linked_for != sorted(attached) {
        tracing::info!("built guest was linked for {linked_for:?}, the app has {attached:?}: linking it again here");
        return Ok(None);
    }
    let bytes = fs::read(&prepared)?;
    let module = if native.is_file() {
        // SAFETY: compiled code only reaches a stage from the operator (the
        // upload removes it for anyone else); Wasmtime refuses code compiled
        // by another version, configuration or CPU.
        match unsafe { Module::deserialize_file(engine, &native) } {
            Ok(m) => Some(m),
            Err(e) => {
                tracing::info!("built guest's compiled code does not fit this server ({e:#}): compiling it here");
                None
            }
        }
    } else {
        None
    };
    let module = match module {
        Some(m) => m,
        None => Module::from_binary(engine, &bytes).wt().context("compile guest module")?,
    };
    guest::validate_module(linker, &module)?;
    fs::copy(&raw, release.join(GUEST_RAW))?;
    fs::copy(&merged, release.join(MERGED_FOR))?;
    fs::write(release.join("guest.wasm"), &bytes)?;
    fs::write(release.join("guest.cwasm"), module.serialize().wt().context("serialize compiled guest")?)?;
    Ok(Some(GuestManifest {
        runtime_id: hex::encode(Sha256::digest(&bytes)),
        wasm_bytes: bytes.len() as u64,
    }))
}

/// A linked guest in a built package (`lacho build`), beside `guest.raw.wasm`.
pub const BUILT_GUEST: &str = "guest.linked.wasm";
/// The engine builds a packaged guest was linked with ([`crate::merge::engines_id`]).
const ENGINES_ID: &str = "engines.id";

/// Link `raw` for `attached` and compile it for `engine`'s target, into
/// `out`, as a deploy on the server would: what `lacho build` packs.
pub fn package_guest(engine: &Engine, raw: &[u8], attached: &[String], out: &Path) -> Result<()> {
    let attached = sorted(attached);
    let prepared = prepare_raw(raw, &attached)?;
    let native = engine.precompile_module(&prepared).wt().context("compile guest module")?;
    fs::write(out.join(GUEST_RAW), raw)?;
    fs::write(out.join(MERGED_FOR), serde_json::to_vec(&attached)?)?;
    fs::write(out.join(BUILT_GUEST), &prepared)?;
    fs::write(out.join("guest.cwasm"), native)?;
    fs::write(out.join(ENGINES_ID), crate::merge::engines_id())?;
    Ok(())
}

/// Re-link the current release's guest when the app's attached addons changed
/// since it was stitched. Returns true when guest.wasm was rebuilt (the old
/// memory image no longer matches the layout and is dropped).
pub(crate) fn restitch_if_needed(
    engine: &Engine,
    linker: &Linker<HostState>,
    app_dir: &Path,
    attached: &[String],
) -> Result<bool> {
    let dir = current_dir(app_dir);
    let raw_path = dir.join(GUEST_RAW);
    if !raw_path.is_file() {
        return Ok(false);
    }
    let mut want: Vec<String> = attached.to_vec();
    want.sort();
    want.dedup();
    let had: Vec<String> = fs::read(dir.join(MERGED_FOR))
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default();
    if had == want {
        return Ok(false);
    }
    let raw = fs::read(&raw_path).with_context(|| format!("read {}", raw_path.display()))?;
    let guest = compile_raw(engine, linker, raw, &dir, &want)?;
    let path = dir.join("manifest.json");
    let mut manifest: Manifest = serde_json::from_slice(&fs::read(&path)?)?;
    manifest.guest = Some(guest);
    fs::write(&path, serde_json::to_vec_pretty(&manifest)?)?;
    let _ = snapshot::invalidate(app_dir);
    tracing::info!("{}: re-linked guest engines for {want:?}", app_dir.display());
    Ok(true)
}

/// Load the current release's compiled guest. Recompiles when the cached
/// artifact was built by another engine version.
pub(crate) fn load_module(engine: &Engine, app_dir: &Path) -> Result<Module> {
    let dir = current_dir(app_dir);
    let cwasm = dir.join("guest.cwasm");
    // SAFETY: guest.cwasm is only ever written by `compile_guest` above from a
    // module this engine compiled; wasmtime rejects artifacts from other
    // versions or configs.
    match unsafe { Module::deserialize_file(engine, &cwasm) } {
        Ok(m) => Ok(m),
        Err(e) => {
            tracing::info!("{}: recompiling guest ({e:#})", app_dir.display());
            let prepared = fs::read(dir.join("guest.wasm"))
                .with_context(|| format!("read {}", dir.join("guest.wasm").display()))?;
            let module = Module::from_binary(engine, &prepared)?;
            if let Ok(bytes) = module.serialize() {
                let tmp = dir.join("guest.cwasm.tmp");
                if fs::write(&tmp, bytes).is_ok() {
                    let _ = fs::rename(&tmp, &cwasm);
                }
            }
            Ok(module)
        }
    }
}

fn swap_current(app_dir: &Path, deploy_id: &str) -> Result<()> {
    let link = current_dir(app_dir);
    let tmp = app_dir.join(format!("{CURRENT}.tmp"));
    let _ = fs::remove_file(&tmp);
    #[cfg(unix)]
    std::os::unix::fs::symlink(Path::new(RELEASES).join(deploy_id), &tmp)
        .with_context(|| format!("symlink {}", tmp.display()))?;
    fs::rename(&tmp, &link).with_context(|| format!("swap {}", link.display()))?;
    Ok(())
}

fn prune_releases(app_dir: &Path, keep: &str) {
    let Ok(entries) = fs::read_dir(app_dir.join(RELEASES)) else {
        return;
    };
    let mut others: Vec<(std::time::SystemTime, PathBuf)> = entries
        .flatten()
        .filter(|e| e.file_name().to_string_lossy() != keep)
        .filter_map(|e| {
            let modified = e.metadata().and_then(|m| m.modified()).ok()?;
            Some((modified, e.path()))
        })
        .collect();
    others.sort_by(|a, b| b.0.cmp(&a.0));
    for (_, path) in others.into_iter().skip(KEEP_PREVIOUS) {
        let _ = fs::remove_dir_all(path);
    }
}

/// Rename `src` into `dst`, copying when they are on different filesystems.
fn move_dir(src: &Path, dst: &Path) -> Result<bool> {
    if !src.is_dir() {
        return Ok(false);
    }
    if fs::rename(src, dst).is_err() {
        copy_dir(src, dst)?;
    }
    Ok(true)
}

pub(crate) fn copy_dir(src: &Path, dst: &Path) -> Result<()> {
    fs::create_dir_all(dst).with_context(|| format!("create {}", dst.display()))?;
    for entry in fs::read_dir(src).with_context(|| format!("read {}", src.display()))? {
        let entry = entry?;
        let from = entry.path();
        let to = dst.join(entry.file_name());
        if entry.file_type()?.is_dir() {
            copy_dir(&from, &to)?;
        } else {
            fs::copy(&from, &to)
                .with_context(|| format!("copy {} -> {}", from.display(), to.display()))?;
        }
    }
    Ok(())
}

pub fn valid_deploy_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 128
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.')
        && !id.starts_with('.')
}

/// Files the app owns. Addon directories and `image/<kind>.snap` stay; each
/// addon removes its own data.
pub(crate) fn wipe_app_owned(app_dir: &Path) -> Result<()> {
    if !app_dir.exists() {
        return Ok(());
    }
    for name in [
        "env.json",
        "env.key",
        "logs.ndjson",
        "org_id",
        "policy.json",
        "usage_limits.json",
        CURRENT,
    ] {
        let path = app_dir.join(name);
        if path.symlink_metadata().is_ok() {
            fs::remove_file(&path).with_context(|| format!("remove {}", path.display()))?;
        }
    }
    let releases = app_dir.join(RELEASES);
    if releases.exists() {
        fs::remove_dir_all(&releases).with_context(|| format!("remove {}", releases.display()))?;
    }
    let guest = snapshot::image_path(app_dir, "guest");
    if guest.exists() {
        fs::remove_file(&guest).with_context(|| format!("remove {}", guest.display()))?;
    }
    let image = app_dir.join("image");
    if image.is_dir() && fs::read_dir(&image)?.next().is_none() {
        let _ = fs::remove_dir(&image);
    }
    if app_dir.is_dir() && fs::read_dir(app_dir)?.next().is_none() {
        fs::remove_dir(app_dir).with_context(|| format!("remove {}", app_dir.display()))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "lacho-artifacts-{name}-{}-{}",
            std::process::id(),
            crate::now_ms()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn engine_and_linker() -> (Engine, Linker<HostState>) {
        let engine = crate::build_engine(4).unwrap();
        let linker = guest::build_linker(&engine).unwrap();
        (engine, linker)
    }

    #[test]
    fn static_only_deploy_swaps_current() {
        let (engine, linker) = engine_and_linker();
        let app = tmp("static");
        let stage = app.join("stage");
        fs::create_dir_all(stage.join("static")).unwrap();
        fs::write(stage.join("static/index.html"), "<h1>v1</h1>").unwrap();
        let opts = DeployOptions {
            spa: true,
            ..Default::default()
        };
        let m = install(&engine, &linker, &app, "d1", &stage, &opts, &[]).unwrap();
        assert!(m.static_dir && m.spa && m.guest.is_none());
        assert_eq!(read_manifest(&app).unwrap().unwrap().deploy_id, "d1");
        assert_eq!(
            fs::read_to_string(current_dir(&app).join("static/index.html")).unwrap(),
            "<h1>v1</h1>"
        );

        let stage = app.join("stage2");
        fs::create_dir_all(stage.join("static")).unwrap();
        fs::write(stage.join("static/index.html"), "<h1>v2</h1>").unwrap();
        install(&engine, &linker, &app, "d2", &stage, &opts, &[]).unwrap();
        assert_eq!(read_manifest(&app).unwrap().unwrap().deploy_id, "d2");
        let stage = app.join("stage3");
        fs::create_dir_all(stage.join("static")).unwrap();
        fs::write(stage.join("static/index.html"), "<h1>v3</h1>").unwrap();
        install(&engine, &linker, &app, "d3", &stage, &opts, &[]).unwrap();
        assert!(
            !app.join("releases/d1").exists(),
            "older releases are pruned"
        );
        assert!(
            app.join("releases/d2").exists(),
            "one previous release is kept"
        );
        fs::remove_dir_all(app).unwrap();
    }

    /// A guest with the exports an SDK guest has; `tag` names one more.
    fn sdk_guest(tag: &str) -> Vec<u8> {
        wat::parse_str(format!(
            r#"(module (memory (export "memory") 1)
                (func (export "cabi_realloc") (param i32 i32 i32 i32) (result i32) i32.const 0)
                (func (export "lacho_start")) (func (export "lacho_wake")) (func (export "lacho_cancel"))
                (func (export "{tag}")))"#
        ))
        .unwrap()
    }

    /// A package built for this server is installed with its compiled code
    /// as it is: nothing is compiled. One built for another CPU, or with
    /// code that does not load, is compiled here instead.
    #[test]
    fn a_built_package_is_installed_without_compiling() {
        let (engine, linker) = engine_and_linker();
        let app = tmp("built");
        let stage = app.join("stage");
        fs::create_dir_all(&stage).unwrap();
        package_guest(&engine, &sdk_guest("built_a"), &[], &stage).unwrap();
        assert!(stage.join(BUILT_GUEST).is_file() && stage.join("guest.cwasm").is_file());
        // The compiled code of another module stands in for the package's:
        // what is installed is that code, so it was not compiled again.
        let other = engine.precompile_module(&sdk_guest("built_b")).unwrap();
        fs::write(stage.join("guest.cwasm"), other).unwrap();
        install(&engine, &linker, &app, "d1", &stage, &DeployOptions::default(), &[]).unwrap();
        let installed = load_module(&engine, &app).unwrap();
        assert!(installed.get_export("built_b").is_some(), "the package's compiled code was taken as it is");

        // Built for the other CPU: compiled here, from the package's module.
        let other_cpu = if cfg!(target_arch = "x86_64") { "aarch64-unknown-linux-gnu" } else { "x86_64-unknown-linux-gnu" };
        let cross = crate::build_engine_for(1, Some(other_cpu)).unwrap();
        let stage = app.join("stage2");
        fs::create_dir_all(&stage).unwrap();
        package_guest(&cross, &sdk_guest("built_c"), &[], &stage).unwrap();
        install(&engine, &linker, &app, "d2", &stage, &DeployOptions::default(), &[]).unwrap();
        let installed = load_module(&engine, &app).unwrap();
        assert!(installed.get_export("built_c").is_some());

        // Linked for other engines than the app has: linked and compiled here.
        let stage = app.join("stage3");
        fs::create_dir_all(&stage).unwrap();
        package_guest(&engine, &sdk_guest("built_d"), &[], &stage).unwrap();
        fs::write(stage.join(MERGED_FOR), br#"["valkey"]"#).unwrap();
        fs::write(stage.join("guest.cwasm"), b"not compiled code").unwrap();
        install(&engine, &linker, &app, "d3", &stage, &DeployOptions::default(), &[]).unwrap();
        assert!(load_module(&engine, &app).unwrap().get_export("built_d").is_some());
        fs::remove_dir_all(app).unwrap();
    }

    #[test]
    fn invalid_guest_never_replaces_current() {
        let (engine, linker) = engine_and_linker();
        let app = tmp("invalid");
        let stage = app.join("stage");
        fs::create_dir_all(stage.join("static")).unwrap();
        fs::write(stage.join("static/index.html"), "ok").unwrap();
        install(
            &engine,
            &linker,
            &app,
            "good",
            &stage,
            &DeployOptions::default(),
            &[],
        )
        .unwrap();

        let bad = app.join("bad");
        fs::create_dir_all(&bad).unwrap();
        // Valid wasm without the guest exports.
        fs::write(
            bad.join("guest.wasm"),
            wat::parse_str("(module (memory (export \"memory\") 1))").unwrap(),
        )
        .unwrap();
        let err = install(
            &engine,
            &linker,
            &app,
            "bad",
            &bad,
            &DeployOptions::default(),
            &[],
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("missing export"), "{err}");
        assert_eq!(read_manifest(&app).unwrap().unwrap().deploy_id, "good");
        assert!(!app.join("releases/bad").exists());
        fs::remove_dir_all(app).unwrap();
    }

    #[test]
    fn empty_stage_is_rejected() {
        let (engine, linker) = engine_and_linker();
        let app = tmp("empty");
        let stage = app.join("stage");
        fs::create_dir_all(&stage).unwrap();
        let err = install(
            &engine,
            &linker,
            &app,
            "d1",
            &stage,
            &DeployOptions::default(),
            &[],
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("neither guest.wasm nor static"), "{err}");
        fs::remove_dir_all(app).unwrap();
    }

    #[test]
    fn deploy_ids_cannot_escape() {
        assert!(valid_deploy_id("01JABCD-xyz_1.2"));
        assert!(!valid_deploy_id("../x"));
        assert!(!valid_deploy_id(".hidden"));
        assert!(!valid_deploy_id(""));
    }

    #[test]
    fn wipe_removes_app_paths_and_keeps_addon_dirs() {
        let root = tmp("wipe");
        fs::create_dir_all(root.join("releases/d1")).unwrap();
        fs::create_dir_all(root.join("postgres/pglite")).unwrap();
        fs::create_dir_all(root.join("image")).unwrap();
        fs::write(root.join("env.json"), b"{}").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink("releases/d1", root.join("current")).unwrap();
        fs::write(root.join("image/guest.snap"), b"g").unwrap();
        fs::write(root.join("image/postgres.snap"), b"p").unwrap();
        fs::write(root.join("postgres/marker"), b"x").unwrap();

        wipe_app_owned(&root).unwrap();

        assert!(!root.join("env.json").exists());
        assert!(root.join("current").symlink_metadata().is_err());
        assert!(!root.join("releases").exists());
        assert!(!root.join("image/guest.snap").exists());
        assert!(root.join("postgres/marker").is_file());
        assert!(root.join("image/postgres.snap").is_file());
        fs::remove_dir_all(root).unwrap();
    }
}
