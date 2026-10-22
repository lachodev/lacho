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
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};

use anyhow::{bail, Context, Result};

use crate::WasmtimeResult;

/// Copy this many bytes then re-check cancel so a large dump cannot sit on a request.
const DUMP_CHUNK: usize = 256 * 1024;
use serde::{Deserialize, Serialize};
use wasmtime::{Engine, Extern, Global, Instance, Memory, Module, Mutability, Store, Val};

const MAGIC: &[u8; 8] = b"LCHSNAP2";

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
    for idx in &mutable_defined {
        if !existing.contains_key(&(3, *idx)) {
            extras.push((format!("__lacho_global_{idx}"), 3, *idx));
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

fn sha256_hex(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    let dig = Sha256::digest(bytes);
    dig.iter().map(|b| format!("{b:02x}")).collect()
}

/// Read wasm from disk, inject snapshot exports, compile.
/// Returns `(module, runtime_id)` where `runtime_id` is SHA-256 of prepared bytes.
pub fn module_from_file(engine: &Engine, path: &Path) -> Result<(Module, String)> {
    let bytes = fs::read(path).with_context(|| format!("read {}", path.display()))?;
    let prepared = with_snapshot_exports(&bytes)
        .with_context(|| format!("inject snapshot exports into {}", path.display()))?;
    let runtime_id = sha256_hex(&prepared);
    let module = Module::from_binary(engine, &prepared)
        .wt().with_context(|| format!("compile wasm module {}", path.display()))?;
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
    let stem = format!("{}-{engine_key:016x}", sha256_hex(&bytes));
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

pub fn never_cancel() -> &'static AtomicBool {
    static NEVER: AtomicBool = AtomicBool::new(false);
    &NEVER
}

fn cancelled(flag: &AtomicBool) -> bool {
    flag.load(Ordering::Relaxed)
}

/// Copy exported memories + mutable globals into a buffer. Does not touch disk.
/// Checks `cancel` between chunks so inbound traffic can abort.
pub fn dump<T>(
    store: &mut Store<T>,
    instance: &Instance,
    meta: &SnapshotMeta,
    cancel: &AtomicBool,
) -> Result<DumpResult> {
    if cancelled(cancel) {
        return Ok(DumpResult::Cancelled);
    }
    let mut out = Vec::new();
    out.extend_from_slice(MAGIC);

    let meta_bytes = serde_json::to_vec(meta).context("encode snapshot meta")?;
    out.extend_from_slice(&(meta_bytes.len() as u32).to_le_bytes());
    out.extend_from_slice(&meta_bytes);

    let mut memories: Vec<(String, Memory)> = Vec::new();
    let mut globals: Vec<(String, Global)> = Vec::new();
    let exports: Vec<(String, Extern)> = instance
        .exports(&mut *store)
        .map(|e| (e.name().to_string(), e.into_extern()))
        .collect();
    for (name, ext) in exports {
        match ext {
            Extern::Memory(m) => memories.push((name, m)),
            Extern::Global(g) if g.ty(&*store).mutability() == Mutability::Var => {
                globals.push((name, g));
            }
            _ => {}
        }
    }

    out.extend_from_slice(&(memories.len() as u32).to_le_bytes());
    for (name, mem) in &memories {
        if cancelled(cancel) {
            return Ok(DumpResult::Cancelled);
        }
        append_str(&mut out, name);
        let pages = mem.size(&*store);
        let data = mem.data(&*store);
        out.extend_from_slice(&pages.to_le_bytes());
        out.extend_from_slice(&(data.len() as u64).to_le_bytes());
        let mut offset = 0usize;
        while offset < data.len() {
            if cancelled(cancel) {
                return Ok(DumpResult::Cancelled);
            }
            let end = (offset + DUMP_CHUNK).min(data.len());
            out.extend_from_slice(&data[offset..end]);
            offset = end;
        }
    }

    out.extend_from_slice(&(globals.len() as u32).to_le_bytes());
    for (name, g) in &globals {
        if cancelled(cancel) {
            return Ok(DumpResult::Cancelled);
        }
        append_str(&mut out, name);
        append_val(&mut out, &g.get(&mut *store))?;
    }

    Ok(DumpResult::Bytes(out))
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
    if &magic != MAGIC {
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
    if &magic != MAGIC {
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
        let mut bytes = vec![0u8; byte_len];
        f.read_exact(&mut bytes)?;

        let mem = instance
            .get_memory(&mut *store, &name)
            .with_context(|| format!("snapshot memory `{name}` missing on instance"))?;
        let cur = mem.size(&*store);
        if pages > cur {
            mem.grow(&mut *store, pages - cur)
                .wt().with_context(|| format!("grow memory `{name}` to {pages} pages"))?;
        }
        let dst = mem.data_mut(&mut *store);
        if bytes.len() > dst.len() {
            bail!(
                "snapshot memory `{name}` is {} bytes but instance only has {}",
                bytes.len(),
                dst.len()
            );
        }
        dst[..bytes.len()].copy_from_slice(&bytes);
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

fn append_str(out: &mut Vec<u8>, s: &str) {
    let b = s.as_bytes();
    out.extend_from_slice(&(b.len() as u32).to_le_bytes());
    out.extend_from_slice(b);
}

fn append_val(out: &mut Vec<u8>, val: &Val) -> Result<()> {
    match val {
        Val::I32(v) => {
            out.push(0);
            out.extend_from_slice(&v.to_le_bytes());
        }
        Val::I64(v) => {
            out.push(1);
            out.extend_from_slice(&v.to_le_bytes());
        }
        Val::F32(v) => {
            out.push(2);
            out.extend_from_slice(&v.to_le_bytes());
        }
        Val::F64(v) => {
            out.push(3);
            out.extend_from_slice(&v.to_le_bytes());
        }
        Val::V128(v) => {
            out.push(4);
            out.extend_from_slice(&v.as_u128().to_le_bytes());
        }
        other => bail!("cannot snapshot global value {other:?}"),
    }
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
        assert_eq!(with_snapshot_exports(&prepared).unwrap(), prepared);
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
