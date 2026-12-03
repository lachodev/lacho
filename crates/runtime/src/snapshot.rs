//! Generic Wasmtime instance snapshots.
//!
//! Isolation is at the **WASM instance** level: dump linear memories and
//! mutable exported globals to a file, then reload them into a freshly
//! instantiated copy of the same module. Any core-wasm instance works.
//!
//! Host-side state (WASI fd tables, host imports) is **not** in this file.
//! Remount that on wake separately (preopens, sibling addons, etc.).
//!
//! LLVM/Rust WASI modules keep `__stack_pointer` as a **non-exported** mutable
//! global. Memory-only restore without that global produced
//! `indirect call type mismatch` after idle cold-wake. [`with_snapshot_exports`]
//! rewrites module bytes so every mutable global (and the funcref table) is
//! exported before compile.
//!
//! Snapshots are only valid for the **exact** module bytes they were taken
//! against. [`SnapshotMeta::runtime_id`] is a hash of the prepared runtime
//! module; a rebuilt module never restores an older image.

use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

use anyhow::{bail, Context, Result};

use crate::WasmtimeResult;

/// Copy this many bytes then re-check cancel so a large dump cannot sit on a request.
const DUMP_CHUNK: usize = 256 * 1024;
use serde::{Deserialize, Serialize};
use wasmtime::{
    AsContext, AsContextMut, Engine, Extern, Func, Global, Instance, Memory, Module, Mutability,
    Ref, Store, Table, Val,
};

/// Memories hold only their non-zero pages (runs of them).
const MAGIC: &[u8; 8] = b"LCHSNAP3";
/// Memories hold every byte. Still read: images written before.
const MAGIC_FULL: &[u8; 8] = b"LCHSNAP2";
/// The unit of a memory image: a wasm page.
const IMAGE_PAGE: usize = 65536;

/// Small host-side integers that must travel with the memory image
/// (e.g. guest pointers the host cached after first boot).
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct SnapshotMeta {
    #[serde(default)]
    pub deploy_id: String,
    /// SHA-256 (hex) of the prepared runtime module bytes at save time.
    #[serde(default)]
    pub runtime_id: String,
    #[serde(default)]
    pub labels: HashMap<String, i64>,
    /// WASI files that were open when this image was taken. Empty for guests
    /// and for addons whose files are rebound by `lacho_addon_open`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub file_table: Vec<SavedFd>,
}

/// One WASI file-table entry stored beside a heap image.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct SavedFd {
    pub number: u32,
    #[serde(flatten)]
    pub kind: SavedFdKind,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SavedFdKind {
    Stdin,
    Stdout,
    Stderr,
    Directory {
        host_path: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        guest_path: Option<String>,
        read: bool,
        write: bool,
    },
    File {
        host_path: String,
        offset: u64,
        read: bool,
        write: bool,
        append: bool,
    },
}

impl SavedFd {
    pub fn from_wasi(fd: wasmtime_wasi::p1::SavedFd) -> Self {
        let kind = match fd.kind {
            wasmtime_wasi::p1::SavedFdKind::Stdin => SavedFdKind::Stdin,
            wasmtime_wasi::p1::SavedFdKind::Stdout => SavedFdKind::Stdout,
            wasmtime_wasi::p1::SavedFdKind::Stderr => SavedFdKind::Stderr,
            wasmtime_wasi::p1::SavedFdKind::Directory {
                host_path,
                guest_path,
                read,
                write,
            } => SavedFdKind::Directory {
                host_path: host_path.display().to_string(),
                guest_path,
                read,
                write,
            },
            wasmtime_wasi::p1::SavedFdKind::File {
                host_path,
                offset,
                read,
                write,
                append,
            } => SavedFdKind::File {
                host_path: host_path.display().to_string(),
                offset,
                read,
                write,
                append,
            },
        };
        Self {
            number: fd.number,
            kind,
        }
    }

    pub fn to_wasi(&self) -> wasmtime_wasi::p1::SavedFd {
        let kind = match &self.kind {
            SavedFdKind::Stdin => wasmtime_wasi::p1::SavedFdKind::Stdin,
            SavedFdKind::Stdout => wasmtime_wasi::p1::SavedFdKind::Stdout,
            SavedFdKind::Stderr => wasmtime_wasi::p1::SavedFdKind::Stderr,
            SavedFdKind::Directory {
                host_path,
                guest_path,
                read,
                write,
            } => wasmtime_wasi::p1::SavedFdKind::Directory {
                host_path: host_path.into(),
                guest_path: guest_path.clone(),
                read: *read,
                write: *write,
            },
            SavedFdKind::File {
                host_path,
                offset,
                read,
                write,
                append,
            } => wasmtime_wasi::p1::SavedFdKind::File {
                host_path: host_path.into(),
                offset: *offset,
                read: *read,
                write: *write,
                append: *append,
            },
        };
        wasmtime_wasi::p1::SavedFd {
            number: self.number,
            kind,
        }
    }
}

impl SnapshotMeta {
    pub fn label(&self, key: &str) -> Option<i64> {
        self.labels.get(key).copied()
    }

    pub fn set_label(&mut self, key: &str, value: i64) {
        self.labels.insert(key.to_string(), value);
    }
}

/// Rewrite `wasm` so snapshot code can see every mutable global and the
/// funcref table. Idempotent if those exports already exist.
pub fn with_snapshot_exports(wasm: &[u8]) -> Result<Vec<u8>> {
    if wasm.len() < 8 || &wasm[0..4] != b"\0asm" {
        bail!("not a wasm module");
    }

    let mut imported_globals = 0u32;
    let mut mutable_defined: Vec<u32> = Vec::new();
    let mut table_count = 0u32;
    let mut existing: HashMap<(u8, u32), String> = HashMap::new();
    let mut sections: Vec<(u8, Vec<u8>)> = Vec::new();

    for payload in wasmparser::Parser::new(0).parse_all(wasm) {
        let payload = payload.context("parse wasm for snapshot exports")?;
        match payload {
            wasmparser::Payload::Version { .. } | wasmparser::Payload::End(_) => {}
            wasmparser::Payload::ImportSection(reader) => {
                let range = reader.range();
                sections.push((2, wasm[range.start..range.end].to_vec()));
                for imp in reader {
                    let imp = imp.context("read import")?;
                    if let wasmparser::TypeRef::Global(_) = imp.ty {
                        imported_globals += 1;
                    }
                }
            }
            wasmparser::Payload::TableSection(reader) => {
                let range = reader.range();
                sections.push((4, wasm[range.start..range.end].to_vec()));
                table_count = reader.count();
            }
            wasmparser::Payload::GlobalSection(reader) => {
                let range = reader.range();
                sections.push((6, wasm[range.start..range.end].to_vec()));
                for (i, g) in reader.into_iter().enumerate() {
                    let g = g.context("read global")?;
                    if g.ty.mutable {
                        mutable_defined.push(imported_globals + i as u32);
                    }
                }
            }
            wasmparser::Payload::ExportSection(reader) => {
                let range = reader.range();
                sections.push((7, wasm[range.start..range.end].to_vec()));
                for export in reader {
                    let export = export.context("read export")?;
                    let kind = match export.kind {
                        wasmparser::ExternalKind::Func => 0u8,
                        wasmparser::ExternalKind::Table => 1,
                        wasmparser::ExternalKind::Memory => 2,
                        wasmparser::ExternalKind::Global => 3,
                        wasmparser::ExternalKind::Tag => 4,
                    };
                    existing.insert((kind, export.index), export.name.to_string());
                }
            }
            other => {
                if let Some((id, range)) = other.as_section() {
                    sections.push((id, wasm[range.start..range.end].to_vec()));
                }
            }
        }
    }

    let mut extras: Vec<(String, u8, u32)> = Vec::new();
    if table_count > 0 && !existing.contains_key(&(1, 0)) {
        extras.push(("__indirect_function_table".to_string(), 1, 0));
    }
    // Engines linked into the guest bring their own funcref tables; the image
    // must hold every table, not just the guest's.
    for t in 1..table_count {
        if !existing.contains_key(&(1, t)) {
            extras.push((format!("__lacho_table_{t}"), 1, t));
        }
    }
    for idx in &mutable_defined {
        if !existing.contains_key(&(3, *idx)) {
            extras.push((format!("__lacho_global_{idx}"), 3, *idx));
        }
    }
    if let Some(idx) = resume_func_index(wasm) {
        if idx < function_count(wasm) && !existing.values().any(|n| n == "lacho_resume") {
            extras.push(("lacho_resume".to_string(), 0, idx));
        }
    }
    if let Some(idx) = func_index_named(wasm, "net.ioPoller") {
        if idx < function_count(wasm) && !existing.values().any(|n| n == "lacho_poller") {
            extras.push(("lacho_poller".to_string(), 0, idx));
        }
    }
    let nfuncs = function_count(wasm);
    for i in 0..nfuncs {
        let name = format!("__lacho_fn_{i}");
        if !existing.values().any(|n| n == &name) {
            extras.push((name, 0, i));
        }
    }
    if extras.is_empty() {
        return Ok(wasm.to_vec());
    }

    let old_export_body = sections
        .iter()
        .find(|(id, _)| *id == 7)
        .map(|(_, body)| body.as_slice())
        .unwrap_or(&[]);
    let (old_count, old_entries) = if old_export_body.is_empty() {
        (0u32, &[][..])
    } else {
        read_leb128(old_export_body)?
    };
    let new_count = old_count
        .checked_add(extras.len() as u32)
        .context("export count overflow")?;

    let mut export_payload = Vec::new();
    write_leb128(&mut export_payload, new_count);
    export_payload.extend_from_slice(old_entries);
    for (name, kind, index) in &extras {
        write_leb128(&mut export_payload, name.len() as u32);
        export_payload.extend_from_slice(name.as_bytes());
        export_payload.push(*kind);
        write_leb128(&mut export_payload, *index);
    }

    let mut out = Vec::with_capacity(wasm.len() + export_payload.len() + 32);
    out.extend_from_slice(&wasm[0..8]); // magic + version

    let has_export_section = sections.iter().any(|(id, _)| *id == 7);
    if has_export_section {
        for (id, body) in &sections {
            if *id == 7 {
                write_section(&mut out, 7, &export_payload);
            } else {
                write_section(&mut out, *id, body);
            }
        }
    } else {
        // Insert export after global (6), else after table (4), else before custom (0)/end.
        let mut inserted = false;
        for (id, body) in &sections {
            if !inserted && (*id > 7 || *id == 0) {
                write_section(&mut out, 7, &export_payload);
                inserted = true;
            }
            write_section(&mut out, *id, body);
        }
        if !inserted {
            write_section(&mut out, 7, &export_payload);
        }
    }
    Ok(out)
}

/// Go's scheduler loop. A restored `_start` guest continues here instead of `main`.
fn resume_func_index(wasm: &[u8]) -> Option<u32> {
    func_index_named(wasm, "wasm_pc_f_loop")
}

fn func_index_named(wasm: &[u8], want: &str) -> Option<u32> {
    for payload in wasmparser::Parser::new(0).parse_all(wasm) {
        let Ok(payload) = payload else { return None };
        let wasmparser::Payload::CustomSection(section) = payload else {
            continue;
        };
        if section.name() != "name" {
            continue;
        }
        let reader = wasmparser::BinaryReader::new(section.data(), section.data_offset());
        let names = wasmparser::NameSectionReader::new(reader);
        for part in names {
            let Ok(wasmparser::Name::Function(map)) = part else {
                continue;
            };
            for naming in map {
                let Ok(naming) = naming else { continue };
                if naming.name == want {
                    return Some(naming.index);
                }
            }
        }
    }
    None
}

/// Point Go's `wasm_pc_f_loop` at `net.ioPoller` so a restored guest can wait
/// again. Pause leaves a PC that is not a live table slot.
pub fn patch_go_resume_pc<T>(store: &mut Store<T>, instance: &Instance) -> Result<()> {
    let Some(poller) = instance.get_func(&mut *store, "lacho_poller") else {
        return Ok(());
    };
    let Some(table) = instance.get_table(&mut *store, "__indirect_function_table") else {
        return Ok(());
    };
    let Some(spg) = instance.get_global(&mut *store, "__lacho_global_0") else {
        return Ok(());
    };
    let raw = poller.to_raw(&mut *store) as usize;
    let size = table.size(&store.as_context());
    let mut pc_f = None;
    for i in 0..size {
        if let Some(Ref::Func(Some(f))) = table.get(&mut *store, i) {
            if f.to_raw(&mut *store) as usize == raw {
                pc_f = Some(i as u32);
                break;
            }
        }
    }
    let Some(pc_f) = pc_f else {
        bail!("ioPoller is not in the funcref table");
    };
    let Val::I32(sp) = spg.get(&mut *store) else {
        return Ok(());
    };
    let addr = (sp as u32).saturating_sub(8) as usize;
    if let Some(shared) = instance.get_shared_memory(&mut *store, "memory") {
        let cells = shared.data();
        if addr + 6 > cells.len() {
            bail!("SP-8 is outside guest memory");
        }
        let mut patch = [0u8; 6];
        patch[2..6].copy_from_slice(&pc_f.to_le_bytes());
        // SAFETY: restore runs before any thread of this memory executes.
        unsafe {
            std::ptr::copy_nonoverlapping(patch.as_ptr(), (cells.as_ptr() as *mut u8).add(addr), 6);
        }
        return Ok(());
    }
    let mem = instance
        .get_memory(&mut *store, "memory")
        .context("guest memory")?;
    let data = mem.data_mut(&mut *store);
    if addr + 6 > data.len() {
        bail!("SP-8 is outside guest memory");
    }
    data[addr..addr + 2].copy_from_slice(&0u16.to_le_bytes());
    data[addr + 2..addr + 6].copy_from_slice(&pc_f.to_le_bytes());
    Ok(())
}

fn function_count(wasm: &[u8]) -> u32 {
    let mut n = 0u32;
    for payload in wasmparser::Parser::new(0).parse_all(wasm) {
        let Ok(payload) = payload else { return n };
        match payload {
            wasmparser::Payload::ImportSection(reader) => {
                for imp in reader.into_iter().flatten() {
                    if matches!(imp.ty, wasmparser::TypeRef::Func(_)) {
                        n += 1;
                    }
                }
            }
            wasmparser::Payload::FunctionSection(reader) => {
                n = n.saturating_add(reader.count());
            }
            _ => {}
        }
    }
    n
}

fn sha256_hex(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    let dig = Sha256::digest(bytes);
    dig.iter().map(|b| format!("{b:02x}")).collect()
}

/// Read wasm from disk, inject snapshot exports, compile.
/// Returns `(module, runtime_id)` where `runtime_id` is SHA-256 of prepared bytes.
pub fn module_from_file(engine: &Engine, path: &Path) -> Result<(Module, String)> {
    let bytes = fs::read(path).with_context(|| format!("read {}", path.display()))?;
    module_from_bytes(engine, &bytes)
        .with_context(|| format!("compile wasm module {}", path.display()))
}

/// Compile `bytes` after injecting snapshot exports. `runtime_id` is the hash
/// of the prepared module, so a patched Postgres image does not match a snap
/// taken from a different `shared_buffers`.
pub fn module_from_bytes(engine: &Engine, bytes: &[u8]) -> Result<(Module, String)> {
    let prepared = with_snapshot_exports(bytes).context("inject snapshot exports")?;
    let runtime_id = sha256_hex(&prepared);
    let module = Module::from_binary(engine, &prepared)
        .wt()
        .context("compile wasm module")?;
    Ok((module, runtime_id))
}

pub fn module_from_bytes_cached(
    engine: &Engine,
    bytes: &[u8],
    cache: Option<&Path>,
) -> Result<(Module, String)> {
    let Some(cache) = cache else {
        return module_from_bytes(engine, bytes);
    };
    let engine_key = {
        use std::hash::{Hash, Hasher};
        let mut h = std::collections::hash_map::DefaultHasher::new();
        engine.precompile_compatibility_hash().hash(&mut h);
        h.finish()
    };
    const PREPARE_GEN: u32 = 2;
    let stem = format!("{}-{engine_key:016x}-p{PREPARE_GEN}", sha256_hex(bytes));
    let cwasm = cache.join(format!("{stem}.cwasm"));
    let id_file = cache.join(format!("{stem}.id"));
    if let (Ok(id), true) = (fs::read_to_string(&id_file), cwasm.is_file()) {
        if let Ok(module) = unsafe { Module::deserialize_file(engine, &cwasm) } {
            return Ok((module, id.trim().to_string()));
        }
    }
    let (module, runtime_id) = module_from_bytes(engine, bytes)?;
    if fs::create_dir_all(cache).is_ok() {
        if let Ok(serialized) = module.serialize() {
            let tmp = cache.join(format!("{stem}.{}.tmp", std::process::id()));
            if fs::write(&tmp, serialized).is_ok() && fs::rename(&tmp, &cwasm).is_ok() {
                let _ = fs::write(&id_file, &runtime_id);
            }
            let _ = fs::remove_file(&tmp);
        }
    }
    Ok((module, runtime_id))
}

/// Like [`module_from_file`], reusing a compiled artifact from `cache` when
/// this engine built one for the same bytes.
pub fn module_from_file_cached(
    engine: &Engine,
    path: &Path,
    cache: Option<&Path>,
) -> Result<(Module, String)> {
    let Some(cache) = cache else {
        return module_from_file(engine, path);
    };
    let bytes = fs::read(path).with_context(|| format!("read {}", path.display()))?;
    let engine_key = {
        use std::hash::{Hash, Hasher};
        let mut h = std::collections::hash_map::DefaultHasher::new();
        engine.precompile_compatibility_hash().hash(&mut h);
        h.finish()
    };
    // Bump when `with_snapshot_exports` changes so old `.cwasm` is not reused.
    const PREPARE_GEN: u32 = 2;
    let stem = format!("{}-{engine_key:016x}-p{PREPARE_GEN}", sha256_hex(&bytes));
    let cwasm = cache.join(format!("{stem}.cwasm"));
    let id_file = cache.join(format!("{stem}.id"));
    if let (Ok(id), true) = (fs::read_to_string(&id_file), cwasm.is_file()) {
        // SAFETY: only this function writes `cache`, from modules compiled by an
        // engine with the same compatibility hash; wasmtime still rejects
        // artifacts it cannot load.
        if let Ok(module) = unsafe { Module::deserialize_file(engine, &cwasm) } {
            return Ok((module, id.trim().to_string()));
        }
    }
    let (module, runtime_id) = module_from_file(engine, path)?;
    if fs::create_dir_all(cache).is_ok() {
        if let Ok(serialized) = module.serialize() {
            let tmp = cache.join(format!("{stem}.{}.tmp", std::process::id()));
            if fs::write(&tmp, serialized).is_ok() && fs::rename(&tmp, &cwasm).is_ok() {
                let _ = fs::write(&id_file, &runtime_id);
            }
            let _ = fs::remove_file(&tmp);
        }
    }
    Ok((module, runtime_id))
}

pub enum DumpResult {
    Bytes(Vec<u8>),
    Cancelled,
}

/// An image on its way to disk: bytes in memory, or already written to
/// its staging file ([`staging_path`]) by [`dump_to_file`].
pub enum Image {
    Bytes(Vec<u8>),
    Staged(PathBuf),
}

/// Where an image is written before it takes its name.
pub fn staging_path(path: &Path) -> PathBuf {
    path.with_extension("snap.tmp")
}

/// [`dump`], written straight to `path`'s staging file instead of a buffer:
/// an app's memory image is tens of MB, and a buffer of it per app going to
/// sleep at once is what a small server cannot hold. `None` when cancelled.
pub fn dump_to_file<T: 'static>(
    store: &mut impl AsContextMut<Data = T>,
    instance: &Instance,
    meta: &SnapshotMeta,
    cancel: &AtomicBool,
    path: &Path,
) -> Result<Option<Image>> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).with_context(|| format!("create {}", parent.display()))?;
    }
    let tmp = staging_path(path);
    let file = File::create(&tmp).with_context(|| format!("create {}", tmp.display()))?;
    let mut out = std::io::BufWriter::with_capacity(DUMP_CHUNK, file);
    let written = dump_into(store, instance, meta, cancel, true, &mut out).and_then(|done| {
        let file = out.into_inner().map_err(|e| anyhow::anyhow!("write {}: {}", tmp.display(), e.error()))?;
        file.sync_data().ok();
        Ok(done)
    });
    match written {
        Ok(true) => Ok(Some(Image::Staged(tmp))),
        Ok(false) => {
            let _ = fs::remove_file(&tmp);
            Ok(None)
        }
        Err(e) => {
            let _ = fs::remove_file(&tmp);
            Err(e)
        }
    }
}

/// Give `image` its name at `path`. `false` when cancelled (nothing named).
pub fn commit_image(path: &Path, image: &Image, cancel: &AtomicBool) -> Result<bool> {
    match image {
        Image::Bytes(bytes) => write_image(path, bytes, cancel),
        Image::Staged(tmp) => {
            if cancelled(cancel) {
                let _ = fs::remove_file(tmp);
                return Ok(false);
            }
            fs::rename(tmp, path).with_context(|| format!("rename into {}", path.display()))?;
            Ok(true)
        }
    }
}

impl Image {
    /// A staged image that will not be committed: its file goes.
    pub fn discard(self) {
        if let Image::Staged(tmp) = self {
            let _ = fs::remove_file(tmp);
        }
    }
}

pub fn never_cancel() -> &'static AtomicBool {
    static NEVER: AtomicBool = AtomicBool::new(false);
    &NEVER
}

fn cancelled(flag: &AtomicBool) -> bool {
    flag.load(Ordering::Relaxed)
}

/// Copy exported memories + mutable globals into a buffer. Does not touch disk.
/// Checks `cancel` between chunks so inbound traffic can abort.
#[cfg(test)]
pub fn dump<T: 'static>(
    store: &mut impl AsContextMut<Data = T>,
    instance: &Instance,
    meta: &SnapshotMeta,
    cancel: &AtomicBool,
) -> Result<DumpResult> {
    dump_parts(store, instance, meta, cancel, true)
}

/// [`dump`], optionally without memories: an engine on the app's shared
/// memory keeps only its globals, tables and fds; the bytes are in the app's
/// image.
pub fn dump_parts<T: 'static>(
    store: &mut impl AsContextMut<Data = T>,
    instance: &Instance,
    meta: &SnapshotMeta,
    cancel: &AtomicBool,
    with_memory: bool,
) -> Result<DumpResult> {
    let mut out = Vec::new();
    Ok(match dump_into(store, instance, meta, cancel, with_memory, &mut out)? {
        true => DumpResult::Bytes(out),
        false => DumpResult::Cancelled,
    })
}

/// The image of [`dump_parts`], written into `out` as it is read: the
/// memory's pages go from the memory to `out` with no copy of the whole
/// between. `false` when cancelled.
fn dump_into<T: 'static, W: Write>(
    store: &mut impl AsContextMut<Data = T>,
    instance: &Instance,
    meta: &SnapshotMeta,
    cancel: &AtomicBool,
    with_memory: bool,
    out: &mut W,
) -> Result<bool> {
    if cancelled(cancel) {
        return Ok(false);
    }
    out.write_all(MAGIC)?;

    let meta_bytes = serde_json::to_vec(meta).context("encode snapshot meta")?;
    out.write_all(&(meta_bytes.len() as u32).to_le_bytes())?;
    out.write_all(&meta_bytes)?;

    let mut memories: Vec<(String, Memory)> = Vec::new();
    let mut shared: Vec<(String, wasmtime::SharedMemory)> = Vec::new();
    let mut globals: Vec<(String, Global)> = Vec::new();
    let mut tables: Vec<(String, Table)> = Vec::new();
    let mut funcs: Vec<(String, Func)> = Vec::new();
    let exports: Vec<(String, Extern)> = instance
        .exports(&mut *store)
        .map(|e| (e.name().to_string(), e.into_extern()))
        .collect();
    for (name, ext) in exports {
        match ext {
            Extern::Memory(m) if with_memory => memories.push((name, m)),
            Extern::SharedMemory(m) if with_memory => shared.push((name, m)),
            Extern::Table(t) => {
                let ty = t.ty(&store.as_context());
                let ht = ty.element().heap_type();
                if ht.is_func() || ht.is_concrete_func() || ht.is_no_func() {
                    tables.push((name, t));
                }
            }
            Extern::Func(f) => funcs.push((name, f)),
            Extern::Global(g) if g.ty(&store.as_context()).mutability() == Mutability::Var => {
                globals.push((name, g));
            }
            _ => {}
        }
    }
    let mut func_raw = HashMap::new();
    for (name, f) in &funcs {
        let Some(idx) = name.strip_prefix("__lacho_fn_") else {
            continue;
        };
        let Ok(idx) = idx.parse::<u32>() else { continue };
        func_raw.insert(f.to_raw(&mut *store) as usize, idx);
    }

    out.write_all(&((memories.len() + shared.len()) as u32).to_le_bytes())?;
    for (name, mem) in &memories {
        let ctx = store.as_context();
        let pages = mem.size(&ctx);
        let data = mem.data(&ctx);
        if !append_memory(out, name, pages, data, cancel)? {
            return Ok(false);
        }
    }
    for (name, mem) in &shared {
        // SAFETY: every store on this memory is parked (idle dump), so
        // nothing writes while we read it.
        let data = unsafe { std::slice::from_raw_parts(mem.data().as_ptr() as *const u8, mem.data().len()) };
        if !append_memory(out, name, mem.size(), data, cancel)? {
            return Ok(false);
        }
    }

    out.write_all(&(globals.len() as u32).to_le_bytes())?;
    for (name, g) in &globals {
        if cancelled(cancel) {
            return Ok(false);
        }
        append_str(out, name)?;
        append_val(out, &g.get(&mut *store))?;
    }

    out.write_all(&(tables.len() as u32).to_le_bytes())?;
    for (name, table) in &tables {
        if cancelled(cancel) {
            return Ok(false);
        }
        append_str(out, name)?;
        let size = table.size(&store.as_context());
        out.write_all(&size.to_le_bytes())?;
        for i in 0..size {
            let slot = match table.get(&mut *store, i) {
                Some(Ref::Func(None)) | None => u32::MAX,
                Some(Ref::Func(Some(f))) => func_raw
                    .get(&(f.to_raw(&mut *store) as usize))
                    .copied()
                    .unwrap_or(u32::MAX),
                Some(_) => u32::MAX,
            };
            out.write_all(&slot.to_le_bytes())?;
        }
    }

    Ok(true)
}

/// Every byte of `page` is zero.
fn all_zero(page: &[u8]) -> bool {
    // SAFETY: any bytes are valid u128s; align_to splits off what is not aligned.
    let (head, words, tail) = unsafe { page.align_to::<u128>() };
    head.iter().all(|b| *b == 0) && words.iter().all(|w| *w == 0) && tail.iter().all(|b| *b == 0)
}

/// Runs of `data`'s non-zero pages, as (offset, length).
fn nonzero_runs(data: &[u8]) -> Vec<(usize, usize)> {
    let mut runs: Vec<(usize, usize)> = Vec::new();
    for (i, page) in data.chunks(IMAGE_PAGE).enumerate() {
        if all_zero(page) {
            continue;
        }
        let at = i * IMAGE_PAGE;
        match runs.last_mut() {
            Some((start, len)) if *start + *len == at => *len += page.len(),
            _ => runs.push((at, page.len())),
        }
    }
    runs
}

/// One memory of an image: its size, then only its runs of non-zero pages.
/// `false` when cancelled.
fn append_memory<W: Write>(out: &mut W, name: &str, pages: u64, data: &[u8], cancel: &AtomicBool) -> Result<bool> {
    if cancelled(cancel) {
        return Ok(false);
    }
    append_str(out, name)?;
    out.write_all(&pages.to_le_bytes())?;
    out.write_all(&(data.len() as u64).to_le_bytes())?;
    let runs = nonzero_runs(data);
    out.write_all(&(runs.len() as u64).to_le_bytes())?;
    for (at, len) in runs {
        out.write_all(&(at as u64).to_le_bytes())?;
        out.write_all(&(len as u64).to_le_bytes())?;
        let mut offset = at;
        while offset < at + len {
            if cancelled(cancel) {
                return Ok(false);
            }
            let end = (offset + DUMP_CHUNK).min(at + len);
            out.write_all(&data[offset..end])?;
            offset = end;
        }
    }
    Ok(true)
}

/// Zero `dst`, writing only the pages that are not zero already.
fn zero_pages(dst: &mut [u8]) {
    for page in dst.chunks_mut(IMAGE_PAGE) {
        if !all_zero(page) {
            page.fill(0);
        }
    }
}

/// Zero `dst`, a range of the app's shared memory (anonymous pages of this
/// process, page aligned), without backing it. Reading a page to see whether
/// it is zero would back it.
///
/// On Linux the pages are dropped where they are: an anonymous page reads as
/// zero again, and the memory stays the one mapping it was. Fresh zero pages
/// mapped over the range, as on other systems, stay a mapping of their own
/// there: a wake with 512 gaps made 1,024 mappings of 1, and a process may
/// have 65,530.
pub(crate) fn unback(dst: &mut [u8]) {
    if dst.is_empty() {
        return;
    }
    #[cfg(target_os = "linux")]
    {
        // SAFETY: `dst` is mapped, page aligned (wasm pages on a page-aligned
        // base) and nothing runs on it.
        let rc = unsafe { libc::madvise(dst.as_mut_ptr() as *mut libc::c_void, dst.len(), libc::MADV_DONTNEED) };
        if rc == 0 {
            return;
        }
        tracing::warn!("restore: drop pages: {}", std::io::Error::last_os_error());
    }
    #[cfg(all(unix, not(target_os = "linux")))]
    {
        // SAFETY: `dst` is mapped, read-write, page aligned (wasm pages on
        // a page-aligned base) and nothing runs on it during a restore.
        let at = unsafe {
            libc::mmap(
                dst.as_mut_ptr() as *mut libc::c_void,
                dst.len(),
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_FIXED | libc::MAP_PRIVATE | libc::MAP_ANON,
                -1,
                0,
            )
        };
        if at == dst.as_mut_ptr() as *mut libc::c_void {
            return;
        }
        tracing::warn!("restore: map zero pages: {}", std::io::Error::last_os_error());
    }
    zero_pages(dst);
}

/// Keep huge pages off `dst`, the app's shared memory. Where the host turns
/// them on for every mapping, reading one 64 KiB page of an image backs up
/// to 2 MiB around it: a wake of 4 pages backed 41.
fn no_huge_pages(dst: &mut [u8]) {
    #[cfg(target_os = "linux")]
    if !dst.is_empty() {
        // SAFETY: advice on mapped memory; it changes no byte. A kernel
        // built without huge pages refuses it, and has none to keep off.
        unsafe { libc::madvise(dst.as_mut_ptr() as *mut libc::c_void, dst.len(), libc::MADV_NOHUGEPAGE) };
    }
    #[cfg(not(target_os = "linux"))]
    let _ = dst;
}

/// Read one memory of an image into `dst` (the memory, at least `byte_len`
/// long): every byte up to `byte_len` ends as the image has it.
fn read_memory(f: &mut File, full: bool, byte_len: usize, dst: &mut [u8], name: &str, shared: bool) -> Result<()> {
    let zero = if shared { unback } else { zero_pages };
    if byte_len > dst.len() {
        bail!("snapshot memory `{name}` is {byte_len} bytes but the instance has {}", dst.len());
    }
    if shared {
        no_huge_pages(dst);
    }
    if full {
        return f.read_exact(&mut dst[..byte_len]).with_context(|| format!("read memory `{name}`"));
    }
    let runs = read_u64(f)?;
    let mut done = 0usize;
    for _ in 0..runs {
        let at = read_u64(f)? as usize;
        let len = read_u64(f)? as usize;
        let end = at.checked_add(len).filter(|end| *end <= byte_len && at >= done);
        let Some(end) = end else {
            bail!("snapshot memory `{name}`: run {at}+{len} outside {done}..{byte_len}");
        };
        zero(&mut dst[done..at]);
        f.read_exact(&mut dst[at..end]).with_context(|| format!("read memory `{name}`"))?;
        done = end;
    }
    zero(&mut dst[done..byte_len]);
    Ok(())
}

/// Write a dumped image. Returns `false` if cancelled (tmp removed, `path` untouched).
pub fn write_image(path: &Path, bytes: &[u8], cancel: &AtomicBool) -> Result<bool> {
    if cancelled(cancel) {
        return Ok(false);
    }
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).with_context(|| format!("create {}", parent.display()))?;
    }
    let tmp = path.with_extension("snap.tmp");
    {
        let mut f = File::create(&tmp).with_context(|| format!("create {}", tmp.display()))?;
        let mut offset = 0usize;
        while offset < bytes.len() {
            if cancelled(cancel) {
                drop(f);
                let _ = fs::remove_file(&tmp);
                return Ok(false);
            }
            let end = (offset + DUMP_CHUNK).min(bytes.len());
            f.write_all(&bytes[offset..end])?;
            offset = end;
        }
        if cancelled(cancel) {
            drop(f);
            let _ = fs::remove_file(&tmp);
            return Ok(false);
        }
        f.sync_data().ok();
    }
    if cancelled(cancel) {
        let _ = fs::remove_file(&tmp);
        return Ok(false);
    }
    fs::rename(&tmp, path).with_context(|| format!("rename into {}", path.display()))?;
    Ok(true)
}

/// Read snapshot metadata without touching the instance (safe reject path).
pub fn peek_meta(path: &Path) -> Result<SnapshotMeta> {
    let mut f = File::open(path).with_context(|| format!("open {}", path.display()))?;
    let mut magic = [0u8; 8];
    f.read_exact(&mut magic)?;
    if &magic != MAGIC && &magic != MAGIC_FULL {
        bail!("bad snapshot magic at {}", path.display());
    }
    let meta_len = read_u32(&mut f)? as usize;
    let mut meta_bytes = vec![0u8; meta_len];
    f.read_exact(&mut meta_bytes)?;
    serde_json::from_slice(&meta_bytes).context("decode snapshot meta")
}

/// Overwrite instance memories/globals from a snapshot file.
/// Returns the metadata recorded at save time.
pub fn restore<T>(store: &mut Store<T>, instance: &Instance, path: &Path) -> Result<SnapshotMeta> {
    let mut f = File::open(path).with_context(|| format!("open {}", path.display()))?;
    let mut magic = [0u8; 8];
    f.read_exact(&mut magic)?;
    let full = &magic == MAGIC_FULL;
    if &magic != MAGIC && !full {
        bail!("bad snapshot magic at {}", path.display());
    }

    let meta_len = read_u32(&mut f)? as usize;
    let mut meta_bytes = vec![0u8; meta_len];
    f.read_exact(&mut meta_bytes)?;
    let meta: SnapshotMeta = serde_json::from_slice(&meta_bytes).context("decode snapshot meta")?;

    let mem_count = read_u32(&mut f)? as usize;
    for _ in 0..mem_count {
        let name = read_str(&mut f)?;
        let pages = read_u64(&mut f)?;
        let byte_len = read_u64(&mut f)? as usize;

        if let Some(mem) = instance.get_shared_memory(&mut *store, &name) {
            let cur = mem.size();
            if pages > cur {
                mem.grow(pages - cur)
                    .wt().with_context(|| format!("grow shared memory `{name}` to {pages} pages"))?;
            }
            // SAFETY: restore runs before any instance on this memory executes.
            let dst = unsafe { std::slice::from_raw_parts_mut(mem.data().as_ptr() as *mut u8, mem.data().len()) };
            read_memory(&mut f, full, byte_len, dst, &name, true)?;
            continue;
        }
        let mem = instance
            .get_memory(&mut *store, &name)
            .with_context(|| format!("snapshot memory `{name}` missing on instance"))?;
        let cur = mem.size(&*store);
        if pages > cur {
            mem.grow(&mut *store, pages - cur)
                .wt().with_context(|| format!("grow memory `{name}` to {pages} pages"))?;
        }
        read_memory(&mut f, full, byte_len, mem.data_mut(&mut *store), &name, false)?;
        // Leave any grown-but-unused tail zeroed (grow already zeroes).
    }

    let global_count = read_u32(&mut f)? as usize;
    if global_count == 0 {
        // Modules we snapshot always have at least `__stack_pointer`. A snap
        // with zero globals is unsafe to apply over a live heap image.
        bail!(
            "snapshot at {} has no mutable globals (incomplete image)",
            path.display()
        );
    }
    for _ in 0..global_count {
        let name = read_str(&mut f)?;
        let val = read_val(&mut f)?;
        let g = instance
            .get_global(&mut *store, &name)
            .with_context(|| format!("snapshot global `{name}` missing on instance"))?;
        g.set(&mut *store, val)
            .wt().with_context(|| format!("set global `{name}`"))?;
    }

    let mut table_len = [0u8; 4];
    match f.read_exact(&mut table_len) {
        Ok(()) => {
            let table_count = u32::from_le_bytes(table_len) as usize;
            for _ in 0..table_count {
                let name = read_str(&mut f)?;
                let size = read_u64(&mut f)?;
                let table = instance
                    .get_table(&mut *store, &name)
                    .with_context(|| format!("snapshot table `{name}` missing on instance"))?;
                let cur = table.size(&*store);
                if size > cur {
                    table
                        .grow(&mut *store, size - cur, Ref::Func(None))
                        .wt()
                        .with_context(|| format!("grow table `{name}` to {size}"))?;
                }
                for i in 0..size {
                    let idx = read_u32(&mut f)?;
                    let val = if idx == u32::MAX {
                        Ref::Func(None)
                    } else {
                        let fname = format!("__lacho_fn_{idx}");
                        let f = instance.get_func(&mut *store, &fname).with_context(|| {
                            format!("snapshot function `{fname}` missing on instance")
                        })?;
                        Ref::Func(Some(f))
                    };
                    table
                        .set(&mut *store, i, val)
                        .wt()
                        .with_context(|| format!("set table `{name}`[{i}]"))?;
                }
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => {}
        Err(e) => return Err(e).context("read snapshot tables"),
    }

    Ok(meta)
}

pub fn image_path(durable_dir: &Path, name: &str) -> std::path::PathBuf {
    durable_dir.join("image").join(format!("{name}.snap"))
}

/// Uncompressed snap bytes on disk (guest + addons). Restore cost ≈ this size.
pub fn image_bytes_on_disk(durable_dir: &Path) -> u64 {
    let dir = durable_dir.join("image");
    let Ok(entries) = fs::read_dir(&dir) else {
        return 0;
    };
    let mut n = 0u64;
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|s| s.to_str()) != Some("snap") {
            continue;
        }
        if let Ok(meta) = entry.metadata() {
            n = n.saturating_add(meta.len());
        }
    }
    n
}

/// Remove the guest image only. Addon images and data stay.
pub fn invalidate_guest(durable_dir: &Path) -> Result<()> {
    let path = image_path(durable_dir, "guest");
    match fs::remove_file(&path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e).with_context(|| format!("remove {}", path.display())),
    }
}

/// Marks a set of images an app has already woken from.
const SPENT: &str = "spent";

/// The app is waking from its images. Its engines live in the memory image,
/// and from here on their files move ahead of it: restoring these images a
/// second time would take the databases back in time. Only a new set, written
/// at the next sleep ([`mark_fresh`]), may be restored.
pub fn mark_spent(durable_dir: &Path) -> Result<()> {
    let path = durable_dir.join("image").join(SPENT);
    let file = fs::File::create(&path).with_context(|| format!("create {}", path.display()))?;
    // Any way the host process ends is covered once the file exists. A power
    // cut is covered once it is on disk, which must not hold the wake up.
    crate::workers::Workers::shared().spawn(Box::new(move || {
        let _ = file.sync_all();
        if let Some(dir) = path.parent().and_then(|d| fs::File::open(d).ok()) {
            let _ = dir.sync_all();
        }
    }));
    Ok(())
}

/// The images under `durable_dir` were restored once already.
pub fn is_spent(durable_dir: &Path) -> bool {
    durable_dir.join("image").join(SPENT).exists()
}

/// A complete new set of images is in `image_dir`.
pub fn mark_fresh(image_dir: &Path) -> Result<()> {
    let path = image_dir.join(SPENT);
    match fs::remove_file(&path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e).with_context(|| format!("remove {}", path.display())),
    }
}

/// Remove every image (guest and addons).
pub fn invalidate(durable_dir: &Path) -> Result<()> {
    let dir = durable_dir.join("image");
    if dir.exists() {
        fs::remove_dir_all(&dir).with_context(|| format!("remove {}", dir.display()))?;
    }
    Ok(())
}

fn write_section(out: &mut Vec<u8>, id: u8, body: &[u8]) {
    out.push(id);
    write_leb128(out, body.len() as u32);
    out.extend_from_slice(body);
}

fn write_leb128(out: &mut Vec<u8>, mut value: u32) {
    loop {
        let mut byte = (value & 0x7f) as u8;
        value >>= 7;
        if value != 0 {
            byte |= 0x80;
        }
        out.push(byte);
        if value == 0 {
            break;
        }
    }
}

fn read_leb128(data: &[u8]) -> Result<(u32, &[u8])> {
    let mut result = 0u32;
    let mut shift = 0u32;
    let mut i = 0usize;
    loop {
        if i >= data.len() {
            bail!("truncated leb128");
        }
        let byte = data[i];
        i += 1;
        result |= u32::from(byte & 0x7f) << shift;
        if byte & 0x80 == 0 {
            return Ok((result, &data[i..]));
        }
        shift += 7;
        if shift > 28 {
            bail!("leb128 too long");
        }
    }
}

fn append_str<W: Write>(out: &mut W, s: &str) -> std::io::Result<()> {
    let b = s.as_bytes();
    out.write_all(&(b.len() as u32).to_le_bytes())?;
    out.write_all(b)
}

fn append_val<W: Write>(out: &mut W, val: &Val) -> Result<()> {
    let (tag, bytes): (u8, Vec<u8>) = match val {
        Val::I32(v) => (0, v.to_le_bytes().to_vec()),
        Val::I64(v) => (1, v.to_le_bytes().to_vec()),
        Val::F32(v) => (2, v.to_le_bytes().to_vec()),
        Val::F64(v) => (3, v.to_le_bytes().to_vec()),
        Val::V128(v) => (4, v.as_u128().to_le_bytes().to_vec()),
        other => bail!("cannot snapshot global value {other:?}"),
    };
    out.write_all(&[tag])?;
    out.write_all(&bytes)?;
    Ok(())
}

fn read_str(f: &mut File) -> Result<String> {
    let len = read_u32(f)? as usize;
    let mut b = vec![0u8; len];
    f.read_exact(&mut b)?;
    String::from_utf8(b).context("snapshot name utf8")
}

fn read_u32(f: &mut File) -> Result<u32> {
    let mut b = [0u8; 4];
    f.read_exact(&mut b)?;
    Ok(u32::from_le_bytes(b))
}

fn read_u64(f: &mut File) -> Result<u64> {
    let mut b = [0u8; 8];
    f.read_exact(&mut b)?;
    Ok(u64::from_le_bytes(b))
}

fn read_val(f: &mut File) -> Result<Val> {
    let mut kind = [0u8; 1];
    f.read_exact(&mut kind)?;
    Ok(match kind[0] {
        0 => {
            let mut b = [0u8; 4];
            f.read_exact(&mut b)?;
            Val::I32(i32::from_le_bytes(b))
        }
        1 => {
            let mut b = [0u8; 8];
            f.read_exact(&mut b)?;
            Val::I64(i64::from_le_bytes(b))
        }
        2 => {
            let mut b = [0u8; 4];
            f.read_exact(&mut b)?;
            Val::F32(u32::from_le_bytes(b))
        }
        3 => {
            let mut b = [0u8; 8];
            f.read_exact(&mut b)?;
            Val::F64(u64::from_le_bytes(b))
        }
        4 => {
            let mut b = [0u8; 16];
            f.read_exact(&mut b)?;
            Val::V128(u128::from_le_bytes(b).into())
        }
        k => bail!("unknown snapshot val kind {k}"),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use wasmtime::{Config, Engine, Linker, Store};

    /// An app's module: a shared memory and a mutable global, both exported.
    fn shared_app(pages: u32) -> (Store<()>, Instance, wasmtime::SharedMemory) {
        static ENGINE: std::sync::OnceLock<(Engine, Module)> = std::sync::OnceLock::new();
        let (engine, module) = ENGINE
            .get_or_init(|| {
                let mut config = Config::new();
                config.wasm_threads(true);
                config.shared_memory(true);
                let engine = Engine::new(&config).unwrap();
                let wasm = wat::parse_str(
                    r#"(module
                        (import "env" "memory" (memory 1 65536 shared))
                        (export "memory" (memory 0))
                        (global (export "g") (mut i32) (i32.const 0)))"#,
                )
                .unwrap();
                let module = Module::from_binary(&engine, &wasm).unwrap();
                (engine, module)
            })
            .clone();
        let memory = wasmtime::SharedMemory::new(&engine, wasmtime::MemoryType::shared(pages, 65536)).unwrap();
        let mut store = Store::new(&engine, ());
        let mut linker = Linker::new(&engine);
        linker.define(&mut store, "env", "memory", memory.clone()).unwrap();
        let instance = linker.instantiate(&mut store, &module).unwrap();
        (store, instance, memory)
    }

    fn bytes_of(memory: &wasmtime::SharedMemory) -> &mut [u8] {
        // SAFETY: tests only: nothing runs on the memory.
        unsafe { std::slice::from_raw_parts_mut(memory.data().as_ptr() as *mut u8, memory.data().len()) }
    }

    fn image_of(store: &mut Store<()>, instance: &Instance) -> Vec<u8> {
        match dump(store, instance, &SnapshotMeta::default(), never_cancel()).unwrap() {
            DumpResult::Bytes(bytes) => bytes,
            DumpResult::Cancelled => unreachable!(),
        }
    }

    /// The same image in the format before (every byte), as old images on
    /// disk have it.
    fn full_image_of(store: &mut Store<()>, instance: &Instance, memory: &wasmtime::SharedMemory) -> Vec<u8> {
        let mut out = MAGIC_FULL.to_vec();
        let meta = serde_json::to_vec(&SnapshotMeta::default()).unwrap();
        out.extend_from_slice(&(meta.len() as u32).to_le_bytes());
        out.extend_from_slice(&meta);
        out.extend_from_slice(&1u32.to_le_bytes());
        append_str(&mut out, "memory").unwrap();
        out.extend_from_slice(&memory.size().to_le_bytes());
        out.extend_from_slice(&(memory.data().len() as u64).to_le_bytes());
        out.extend_from_slice(bytes_of(memory));
        out.extend_from_slice(&1u32.to_le_bytes());
        append_str(&mut out, "g").unwrap();
        let g = instance.get_global(&mut *store, "g").unwrap();
        append_val(&mut out, &g.get(&mut *store)).unwrap();
        out.extend_from_slice(&0u32.to_le_bytes());
        out
    }

    /// Pages of `bytes` the kernel has in memory.
    #[cfg(unix)]
    fn resident_pages(bytes: &[u8]) -> usize {
        // SAFETY: no preconditions.
        let page = unsafe { libc::sysconf(libc::_SC_PAGESIZE) } as usize;
        let mut vec = vec![0 as libc::c_char; bytes.len().div_ceil(page)];
        // SAFETY: the range is mapped memory; `vec` has a byte per page.
        let rc = unsafe { libc::mincore(bytes.as_ptr() as *mut libc::c_void, bytes.len(), vec.as_mut_ptr() as *mut _) };
        assert_eq!(rc, 0, "mincore: {}", std::io::Error::last_os_error());
        vec.iter().filter(|b| **b & 1 != 0).count() * page / IMAGE_PAGE
    }

    /// Mappings of this process that hold a part of `bytes`.
    #[cfg(target_os = "linux")]
    fn mappings_of(bytes: &[u8]) -> usize {
        let (lo, hi) = (bytes.as_ptr() as usize, bytes.as_ptr() as usize + bytes.len());
        std::fs::read_to_string("/proc/self/maps")
            .unwrap()
            .lines()
            .filter(|line| {
                let range = line.split(' ').next().unwrap();
                let (start, end) = range.split_once('-').unwrap();
                let start = usize::from_str_radix(start, 16).unwrap();
                let end = usize::from_str_radix(end, 16).unwrap();
                start < hi && end > lo
            })
            .count()
    }

    fn write_image_file(bytes: &[u8]) -> (std::path::PathBuf, std::path::PathBuf) {
        let dir = tempfile_dir();
        let path = dir.join("app.snap");
        std::fs::write(&path, bytes).unwrap();
        (dir, path)
    }

    /// An image holds only the memory's non-zero pages, and restoring it over
    /// a memory with other bytes in it gives back exactly the memory it was.
    #[test]
    fn an_image_holds_only_the_pages_that_are_not_zero() {
        let (mut store, instance, memory) = shared_app(1024);
        let data = bytes_of(&memory);
        data[3 * IMAGE_PAGE + 17] = 1;
        data[500 * IMAGE_PAGE..502 * IMAGE_PAGE].fill(7);
        let last = data.len() - 1;
        data[last] = 9;
        instance.get_global(&mut store, "g").unwrap().set(&mut store, Val::I32(42)).unwrap();
        let image = image_of(&mut store, &instance);
        assert!(image.len() < 4 * IMAGE_PAGE + 4096, "image is {} bytes for 4 pages that are not zero", image.len());

        // A memory with bytes of its own where the image has zeros.
        let (mut store2, instance2, memory2) = shared_app(1024);
        bytes_of(&memory2)[10 * IMAGE_PAGE..12 * IMAGE_PAGE].fill(5);
        bytes_of(&memory2)[3 * IMAGE_PAGE] = 5;
        let (dir, path) = write_image_file(&image);
        restore(&mut store2, &instance2, &path).unwrap();
        assert!(bytes_of(&memory2) == bytes_of(&memory), "restored memory differs");
        assert_eq!(instance2.get_global(&mut store2, "g").unwrap().get(&mut store2).i32(), Some(42));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Images written before (every byte) still restore.
    #[test]
    fn a_full_image_from_before_still_restores() {
        let (mut store, instance, memory) = shared_app(64);
        bytes_of(&memory)[5 * IMAGE_PAGE..5 * IMAGE_PAGE + 100].fill(3);
        instance.get_global(&mut store, "g").unwrap().set(&mut store, Val::I32(7)).unwrap();
        let image = full_image_of(&mut store, &instance, &memory);
        let (mut store2, instance2, memory2) = shared_app(1);
        let (dir, path) = write_image_file(&image);
        restore(&mut store2, &instance2, &path).unwrap();
        assert!(bytes_of(&memory2) == bytes_of(&memory));
        assert_eq!(instance2.get_global(&mut store2, "g").unwrap().get(&mut store2).i32(), Some(7));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A woken memory has only its image's pages in RAM; its zero pages stay
    /// unbacked. The full format, for comparison, backs every page.
    #[cfg(unix)]
    #[test]
    fn a_woken_memory_backs_only_the_pages_its_image_holds() {
        // 64 MiB: enough pages to tell, light enough to run beside the
        // timing tests of this binary.
        let pages = 1024;
        let (mut store, instance, memory) = shared_app(pages);
        let data = bytes_of(&memory);
        for page in [1usize, 2, 700, 1000] {
            data[page * IMAGE_PAGE..(page + 1) * IMAGE_PAGE].fill(1);
        }
        let image = image_of(&mut store, &instance);
        let full = full_image_of(&mut store, &instance, &memory);
        let (dir, path) = write_image_file(&image);
        let full_path = dir.join("full.snap");
        std::fs::write(&full_path, &full).unwrap();

        let (mut store2, instance2, memory2) = shared_app(1);
        restore(&mut store2, &instance2, &path).unwrap();
        let resident = resident_pages(bytes_of(&memory2));
        let (mut store3, instance3, memory3) = shared_app(1);
        restore(&mut store3, &instance3, &full_path).unwrap();
        let resident_full = resident_pages(bytes_of(&memory3));
        eprintln!("woken from {pages} pages with 4 not zero: {resident} pages resident; from the full format {resident_full}");
        assert!(bytes_of(&memory2) == bytes_of(&memory));
        assert!(resident <= 8, "{resident} of {pages} pages resident after a wake");
        assert!(resident_full >= pages as usize / 2, "the full format backed only {resident_full} pages");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A woken memory is one mapping of the process, however many gaps its
    /// image has. A process may have 65,530 mappings; a gap that stayed one
    /// of its own would make every app awake cost hundreds.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_woken_memory_stays_one_mapping() {
        let pages = 1024;
        let (mut store, instance, memory) = shared_app(pages);
        let data = bytes_of(&memory);
        // Every other page is not zero: 512 runs, 512 gaps.
        for page in (0..pages as usize).step_by(2) {
            data[page * IMAGE_PAGE] = 1;
        }
        let image = image_of(&mut store, &instance);
        let (dir, path) = write_image_file(&image);

        // A memory with bytes of its own in the gaps: every gap is replaced.
        let (mut store2, instance2, memory2) = shared_app(pages);
        bytes_of(&memory2).fill(5);
        let before = mappings_of(bytes_of(&memory2));
        restore(&mut store2, &instance2, &path).unwrap();
        let after = mappings_of(bytes_of(&memory2));
        eprintln!("woken with 512 gaps: {before} mappings before, {after} after");
        assert!(bytes_of(&memory2) == bytes_of(&memory), "restored memory differs");
        assert!(after <= before, "{after} mappings after a wake with 512 gaps, {before} before");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_go_name_section_names_the_scheduler_loop() {
        let wasm = std::env::var_os("LACHO_GO_WASM");
        let Some(path) = wasm else { return };
        let bytes = fs::read(path).unwrap();
        let idx = resume_func_index(&bytes).expect("wasm_pc_f_loop");
        assert!(idx < function_count(&bytes), "{idx}");
        let prepared = with_snapshot_exports(&bytes).unwrap();
        assert!(
            prepared.windows(b"lacho_resume".len()).any(|w| w == b"lacho_resume"),
            "idx={idx} funcs={}",
            function_count(&bytes)
        );
        assert!(
            prepared.windows(b"lacho_poller".len()).any(|w| w == b"lacho_poller"),
            "net.ioPoller must be exported for idle resume"
        );
    }

    fn save<T>(store: &mut Store<T>, instance: &Instance, path: &Path, meta: &SnapshotMeta) {
        match dump(store, instance, meta, never_cancel()).unwrap() {
            DumpResult::Cancelled => unreachable!("never_cancel"),
            DumpResult::Bytes(bytes) => assert!(write_image(path, &bytes, never_cancel()).unwrap()),
        }
    }

    #[test]
    fn snapshot_exports_cover_table_and_globals_idempotently() {
        let raw = wat::parse_str(
            r#"(module
                (memory (export "memory") 1)
                (table 2 funcref)
                (global $sp (mut i32) (i32.const 1024))
                (global (mut i64) (i64.const 0))
                (func $f)
                (elem (i32.const 0) $f))"#,
        )
        .unwrap();
        let prepared = with_snapshot_exports(&raw).expect("inject exports");
        let engine = Engine::new(&Config::new()).unwrap();
        let module = Module::from_binary(&engine, &prepared).expect("compile prepared module");
        for name in ["__lacho_global_0", "__lacho_global_1"] {
            assert!(module
                .exports()
                .any(|e| e.name() == name && e.ty().global().is_some()));
        }
        assert!(module
            .exports()
            .any(|e| e.name() == "__indirect_function_table" && e.ty().table().is_some()));
        assert!(module.exports().any(|e| e.name() == "__lacho_fn_0"));
        assert_eq!(with_snapshot_exports(&prepared).unwrap(), prepared);
    }

    #[test]
    fn save_restore_includes_funcref_table() {
        let raw = wat::parse_str(
            r#"(module
                (memory (export "memory") 1)
                (table 2 funcref)
                (global (mut i32) (i32.const 0))
                (func $a)
                (func $b)
                (elem (i32.const 0) $a))"#,
        )
        .unwrap();
        let wasm = with_snapshot_exports(&raw).unwrap();
        let engine = Engine::new(&Config::new()).unwrap();
        let module = Module::from_binary(&engine, &wasm).unwrap();
        let mut store = Store::new(&engine, ());
        let instance = Linker::new(&engine)
            .instantiate(&mut store, &module)
            .unwrap();
        let table = instance
            .get_table(&mut store, "__indirect_function_table")
            .expect("table");
        let b = instance.get_func(&mut store, "__lacho_fn_1").unwrap();
        table
            .set(&mut store, 1, Ref::Func(Some(b)))
            .unwrap();
        let dir = tempfile_dir();
        let path = dir.join("table.snap");
        save(&mut store, &instance, &path, &SnapshotMeta::default());

        let mut store2 = Store::new(&engine, ());
        let instance2 = Linker::new(&engine)
            .instantiate(&mut store2, &module)
            .unwrap();
        restore(&mut store2, &instance2, &path).unwrap();
        let table2 = instance2
            .get_table(&mut store2, "__indirect_function_table")
            .unwrap();
        let want = instance2
            .get_func(&mut store2, "__lacho_fn_1")
            .unwrap()
            .to_raw(&mut store2) as usize;
        match table2.get(&mut store2, 1) {
            Some(Ref::Func(Some(f))) => {
                assert_eq!(f.to_raw(&mut store2) as usize, want)
            }
            other => panic!("slot 1: {other:?}"),
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn save_restore_includes_mut_global() {
        // (module (memory (export "memory") 1) (global (mut i32) (i32.const 7)))
        let raw: &[u8] = &[
            0x00, 0x61, 0x73, 0x6d, 0x01, 0x00, 0x00, 0x00, // header
            0x05, 0x03, 0x01, 0x00, 0x01, // memory
            0x06, 0x06, 0x01, 0x7f, 0x01, 0x41, 0x07, 0x0b, // mut i32 global = 7
            0x07, 0x0a, 0x01, 0x06, 0x6d, 0x65, 0x6d, 0x6f, 0x72, 0x79, 0x02,
            0x00, // export memory
        ];
        let wasm = with_snapshot_exports(raw).expect("inject");

        let engine = Engine::new(&Config::new()).unwrap();
        let module = Module::from_binary(&engine, &wasm).unwrap();
        let mut store = Store::new(&engine, ());
        let instance = Linker::new(&engine)
            .instantiate(&mut store, &module)
            .unwrap();
        let g = instance
            .get_global(&mut store, "__lacho_global_0")
            .expect("stack global exported");
        g.set(&mut store, Val::I32(99)).unwrap();
        let dir = tempfile_dir();
        let path = dir.join("t.snap");
        let meta = SnapshotMeta::default();
        save(&mut store, &instance, &path, &meta);

        let mut store2 = Store::new(&engine, ());
        let instance2 = Linker::new(&engine)
            .instantiate(&mut store2, &module)
            .unwrap();
        restore(&mut store2, &instance2, &path).unwrap();
        let g2 = instance2
            .get_global(&mut store2, "__lacho_global_0")
            .unwrap();
        match g2.get(&mut store2) {
            Val::I32(99) => {}
            other => panic!("expected 99, got {other:?}"),
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn meta_roundtrips_deploy_and_runtime_id() {
        let raw: &[u8] = &[
            0x00, 0x61, 0x73, 0x6d, 0x01, 0x00, 0x00, 0x00, 0x05, 0x03, 0x01, 0x00, 0x01, 0x06,
            0x06, 0x01, 0x7f, 0x01, 0x41, 0x07, 0x0b, 0x07, 0x0a, 0x01, 0x06, 0x6d, 0x65, 0x6d,
            0x6f, 0x72, 0x79, 0x02, 0x00,
        ];
        let wasm = with_snapshot_exports(raw).unwrap();
        let engine = Engine::new(&Config::new()).unwrap();
        let module = Module::from_binary(&engine, &wasm).unwrap();
        let mut store = Store::new(&engine, ());
        let instance = Linker::new(&engine)
            .instantiate(&mut store, &module)
            .unwrap();
        let dir = tempfile_dir();
        let path = dir.join("ids.snap");
        let meta = SnapshotMeta {
            deploy_id: "dep-1".into(),
            runtime_id: "abc123runtime".into(),
            labels: Default::default(),
            file_table: Vec::new(),
        };
        save(&mut store, &instance, &path, &meta);
        let peeked = peek_meta(&path).unwrap();
        assert_eq!(peeked.deploy_id, "dep-1");
        assert_eq!(peeked.runtime_id, "abc123runtime");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn dump_cancel_does_not_write() {
        let raw: &[u8] = &[
            0x00, 0x61, 0x73, 0x6d, 0x01, 0x00, 0x00, 0x00, 0x05, 0x03, 0x01, 0x00, 0x01, 0x06,
            0x06, 0x01, 0x7f, 0x01, 0x41, 0x07, 0x0b, 0x07, 0x0a, 0x01, 0x06, 0x6d, 0x65, 0x6d,
            0x6f, 0x72, 0x79, 0x02, 0x00,
        ];
        let wasm = with_snapshot_exports(raw).unwrap();
        let engine = Engine::new(&Config::new()).unwrap();
        let module = Module::from_binary(&engine, &wasm).unwrap();
        let mut store = Store::new(&engine, ());
        let instance = Linker::new(&engine)
            .instantiate(&mut store, &module)
            .unwrap();
        let cancel = AtomicBool::new(true);
        match dump(&mut store, &instance, &SnapshotMeta::default(), &cancel).unwrap() {
            DumpResult::Cancelled => {}
            DumpResult::Bytes(_) => panic!("expected cancel"),
        }
        let dir = tempfile_dir();
        let path = dir.join("no.snap");
        let written = write_image(&path, b"not-a-snap", &cancel).unwrap();
        assert!(!written);
        assert!(!path.exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn tempfile_dir() -> std::path::PathBuf {
        use std::sync::atomic::{AtomicU64, Ordering};
        static N: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "lacho-snap-test-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn compiled_modules_are_cached_per_engine() {
        let dir = std::env::temp_dir().join(format!("lacho-module-cache-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let wasm = dir.join("m.wasm");
        fs::write(
            &wasm,
            wat::parse_str(
                r#"(module (memory (export "memory") 1) (global (mut i32) (i32.const 0)))"#,
            )
            .unwrap(),
        )
        .unwrap();
        let engine = Engine::default();
        let cache = dir.join("cache");
        let (_, first) = module_from_file_cached(&engine, &wasm, Some(&cache)).unwrap();
        let written: Vec<_> = fs::read_dir(&cache)
            .unwrap()
            .filter_map(|e| e.ok())
            .collect();
        assert_eq!(written.len(), 2, "artifact and runtime id");
        let (_, again) = module_from_file_cached(&engine, &wasm, Some(&cache)).unwrap();
        assert_eq!(first, again);
        assert_eq!(first, module_from_file(&engine, &wasm).unwrap().1);
        let _ = fs::remove_dir_all(dir);
    }
}
