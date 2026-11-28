//! Link a guest and SQLite into one Wasm module with one memory.
//!
//! `lacho_host.sqlite_exec` becomes a direct call. The SQL pointer is an
//! address in that shared memory, so nothing is copied between heaps.

use anyhow::{anyhow, bail, Context, Result};
use wasm_encoder::reencode::{Error as ReError, Reencode};
use wasm_encoder::{
    CodeSection, DataCountSection, DataSection, ElementSection, ExportSection, Function,
    FunctionSection, GlobalSection, ImportSection, Instruction, MemorySection, MemoryType, Module,
    StartSection, TableSection, TypeSection,
};
use wasmparser258 as wasmparser;
use wasmparser::{Parser, Payload, TypeRef};

const PAGE: u64 = 65536;
/// Initial value of `runtime.lachoAddonEnd` in guests built with the patched Go runtime.
const ADDON_END_MAGIC: [u8; 8] = 0x4C4143484F524553u64.to_le_bytes();

struct Maps {
    guest_side: bool,
    func: [Vec<u32>; 2],
    global: [Vec<u32>; 2],
    ty: [Vec<u32>; 2],
    table: [Vec<u32>; 2],
    memory: [Vec<u32>; 2],
    data: [Vec<u32>; 2],
    elem: [Vec<u32>; 2],
    tag: [Vec<u32>; 2],
}

impl Maps {
    fn side(&self) -> usize {
        usize::from(!self.guest_side)
    }

    fn pick(&self, kind: Kind) -> &[Vec<u32>; 2] {
        match kind {
            Kind::Func => &self.func,
            Kind::Global => &self.global,
            Kind::Ty => &self.ty,
            Kind::Table => &self.table,
            Kind::Memory => &self.memory,
            Kind::Data => &self.data,
            Kind::Elem => &self.elem,
            Kind::Tag => &self.tag,
        }
    }
}

enum Kind {
    Func,
    Global,
    Ty,
    Table,
    Memory,
    Data,
    Elem,
    Tag,
}

impl Reencode for Maps {
    type Error = String;

    fn function_index(&mut self, index: u32) -> Result<u32, ReError<String>> {
        self.at(Kind::Func, index)
    }
    fn global_index(&mut self, index: u32) -> Result<u32, ReError<String>> {
        self.at(Kind::Global, index)
    }
    fn type_index(&mut self, index: u32) -> Result<u32, ReError<String>> {
        self.at(Kind::Ty, index)
    }
    fn table_index(&mut self, index: u32) -> Result<u32, ReError<String>> {
        self.at(Kind::Table, index)
    }
    fn memory_index(&mut self, index: u32) -> Result<u32, ReError<String>> {
        self.at(Kind::Memory, index)
    }
    fn data_index(&mut self, index: u32) -> Result<u32, ReError<String>> {
        self.at(Kind::Data, index)
    }
    fn element_index(&mut self, index: u32) -> Result<u32, ReError<String>> {
        self.at(Kind::Elem, index)
    }
    fn tag_index(&mut self, index: u32) -> Result<u32, ReError<String>> {
        self.at(Kind::Tag, index)
    }
}

impl Maps {
    fn at(&self, kind: Kind, index: u32) -> Result<u32, ReError<String>> {
        self.pick(kind)[self.side()]
            .get(index as usize)
            .copied()
            .ok_or_else(|| ReError::UserError(format!("index {index}")))
    }
}

struct Scan {
    func_imports: Vec<(String, String)>,
    defined_func_types: Vec<u32>,
    type_count: u32,
    global_imports: u32,
    defined_globals: u32,
    table_imports: u32,
    defined_tables: u32,
    mem_import_min: Option<u64>,
    defined_mem: Option<wasmparser::MemoryType>,
    data_count: u32,
    elem_count: u32,
    /// Exception tags (wasm sjlj's `__c_longjmp`). Defined only; imports bail.
    defined_tags: u32,
    start: Option<u32>,
    /// Function index of `lacho_host.sqlite_exec`, if this module imports it.
    sqlite_exec: Option<u32>,
    /// Function index of `lacho_sqlite_query`, if this module exports it.
    query: Option<u32>,
}

fn scan(wasm: &[u8], host_import: &str, export_name: &str) -> Result<Scan> {
    let mut out = Scan {
        func_imports: Vec::new(),
        defined_func_types: Vec::new(),
        type_count: 0,
        global_imports: 0,
        defined_globals: 0,
        table_imports: 0,
        defined_tables: 0,
        mem_import_min: None,
        defined_mem: None,
        data_count: 0,
        elem_count: 0,
        defined_tags: 0,
        start: None,
        sqlite_exec: None,
        query: None,
    };
    for payload in Parser::new(0).parse_all(wasm) {
        match payload? {
            Payload::TypeSection(types) => {
                out.type_count = types.count();
            }
            Payload::ImportSection(imports) => {
                for group in imports {
                    for item in group?.into_iter() {
                        let (_, import) = item?;
                        match import.ty {
                            TypeRef::Func(_) | TypeRef::FuncExact(_) => {
                                if import.module == "lacho_host" && import.name == host_import {
                                    out.sqlite_exec = Some(out.func_imports.len() as u32);
                                }
                                out.func_imports
                                    .push((import.module.to_string(), import.name.to_string()));
                            }
                            TypeRef::Global(_) => out.global_imports += 1,
                            TypeRef::Table(_) => out.table_imports += 1,
                            TypeRef::Memory(memory) => {
                                out.mem_import_min = Some(memory.initial);
                            }
                            TypeRef::Tag(_) => bail!("tag imports are not merged"),
                        }
                    }
                }
            }
            Payload::FunctionSection(funcs) => {
                for ty in funcs {
                    out.defined_func_types.push(ty?);
                }
            }
            Payload::TableSection(tables) => {
                for table in tables {
                    table?;
                    out.defined_tables += 1;
                }
            }
            Payload::MemorySection(memories) => {
                for memory in memories {
                    if out.defined_mem.is_some() {
                        bail!("guest has more than one memory");
                    }
                    out.defined_mem = Some(memory?);
                }
            }
            Payload::GlobalSection(globals) => {
                out.defined_globals = globals.count();
            }
            Payload::ExportSection(exports) => {
                for export in exports {
                    let export = export?;
                    if export.name == export_name
                        && matches!(export.kind, wasmparser::ExternalKind::Func)
                    {
                        out.query = Some(export.index);
                    }
                }
            }
            Payload::StartSection { func, .. } => out.start = Some(func),
            Payload::DataSection(data) => out.data_count = data.count(),
            Payload::ElementSection(elems) => out.elem_count = elems.count(),
            Payload::TagSection(tags) => out.defined_tags = tags.count(),
            _ => {}
        }
    }
    Ok(out)
}

fn identity(n: u32, shift: u32) -> Vec<u32> {
    (0..n).map(|i| i + shift).collect()
}

/// Like [`merge_into`]; `addon_prefix` also re-exports every addon function
/// as `{prefix}{name}` so the host can drive the engine's own entry points.
pub fn merge_into_with(
    guest: &[u8],
    addon: &[u8],
    host_import: &str,
    export_name: &str,
    addon_prefix: Option<&str>,
) -> Result<Vec<u8>> {
    // Go emits up to the 100k per-module data segment limit; adding an
    // engine's segments would overflow it. Fold the guest's own first.
    let addon_data = scan(addon, host_import, export_name)?.data_count;
    let folded;
    let guest = if scan(guest, host_import, export_name)?.data_count + addon_data > MAX_DATA_SEGMENTS {
        folded = coalesce_data(guest, MAX_DATA_SEGMENTS - addon_data)?;
        &folded[..]
    } else {
        guest
    };
    let g = scan(guest, host_import, export_name)?;
    let s = scan(addon, host_import, export_name)?;
    let Some(guest_mem) = g.defined_mem else {
        bail!("guest has no memory");
    };
    if s.defined_mem.is_some() {
        bail!("addon wasm defines a memory; link it with --import-memory");
    }
    let Some(query) = s.query else {
        bail!("addon wasm does not export {export_name}");
    };
    let sqlite_min = s.mem_import_min.unwrap_or(0);

    let mut imports = ImportSection::new();
    let mut g_func = Vec::new();
    let mut s_func = Vec::new();
    let mut seen: Vec<(String, String, u32)> = Vec::new();

    for (i, (module, name)) in g.func_imports.iter().enumerate() {
        if g.sqlite_exec == Some(i as u32) {
            g_func.push(u32::MAX);
            continue;
        }
        let index = seen.len() as u32;
        seen.push((module.clone(), name.clone(), index));
        g_func.push(index);
    }
    for (module, name) in s.func_imports.iter() {
        if let Some((_, _, index)) = seen.iter().find(|(m, n, _)| m == module && n == name) {
            s_func.push(*index);
            continue;
        }
        let index = seen.len() as u32;
        seen.push((module.clone(), name.clone(), index));
        s_func.push(index);
    }
    let import_funcs = seen.len() as u32;
    for (i, ty) in g.defined_func_types.iter().enumerate() {
        let _ = ty;
        g_func.push(import_funcs + i as u32);
    }
    let guest_defined = g.defined_func_types.len() as u32;
    for i in 0..s.defined_func_types.len() {
        s_func.push(import_funcs + guest_defined + i as u32);
    }
    if let Some(slot) = g.sqlite_exec {
        let query_new = s_func
            .get(query as usize)
            .copied()
            .context("sqlite query index")?;
        g_func[slot as usize] = query_new;
    }

    let g_global = identity(g.global_imports + g.defined_globals, 0);
    let s_global = identity(
        s.global_imports + s.defined_globals,
        g.global_imports + g.defined_globals,
    );
    let g_ty = identity(g.type_count, 0);
    let s_ty = identity(s.type_count, g.type_count);
    let g_table = identity(g.table_imports + g.defined_tables, 0);
    let s_table = identity(
        s.table_imports + s.defined_tables,
        g.table_imports + g.defined_tables,
    );
    let g_memory = vec![0];
    let s_memory = vec![0];
    let g_data = identity(g.data_count, 0);
    let s_data = identity(s.data_count, g.data_count);
    let g_elem = identity(g.elem_count, 0);
    let s_elem = identity(s.elem_count, g.elem_count);
    let g_tag = identity(g.defined_tags, 0);
    let s_tag = identity(s.defined_tags, g.defined_tags);

    let mut maps = Maps {
        guest_side: true,
        func: [g_func, s_func],
        global: [g_global, s_global],
        ty: [g_ty, s_ty],
        table: [g_table, s_table],
        memory: [g_memory, s_memory],
        data: [g_data, s_data],
        elem: [g_elem, s_elem],
        tag: [g_tag, s_tag],
    };

    let mut types = TypeSection::new();
    let mut funcs = FunctionSection::new();
    let mut tables = TableSection::new();
    let mut globals = GlobalSection::new();
    let mut exports = ExportSection::new();
    let mut elements = ElementSection::new();
    let mut code = CodeSection::new();
    let mut data = DataSection::new();
    let mut tags = wasm_encoder::TagSection::new();

    encode_side(&mut maps, true, guest, &mut types, &mut tables, &mut globals, &mut elements, &mut code, &mut data, &mut exports, Some(""))?;
    encode_side(&mut maps, false, addon, &mut types, &mut tables, &mut globals, &mut elements, &mut code, &mut data, &mut exports, addon_prefix)?;
    for (side, wasm) in [(true, guest), (false, addon)] {
        maps.guest_side = side;
        for payload in Parser::new(0).parse_all(wasm) {
            if let Payload::TagSection(section) = payload? {
                maps.parse_tag_section(&mut tags, section)
                    .map_err(|e| anyhow!("{e:?}"))?;
            }
        }
    }
    // Keep the in-module entry so wake can skip a sibling addon instance.
    let query_new = maps.func[1]
        .get(query as usize)
        .copied()
        .context("addon export index")?;
    exports.export(export_name, wasm_encoder::ExportKind::Func, query_new);

    emit_imports(&mut maps, guest, addon, &g, host_import, &mut imports)?;

    for ty in &g.defined_func_types {
        funcs.function(maps.ty[0][*ty as usize]);
    }
    for ty in &s.defined_func_types {
        funcs.function(maps.ty[1][*ty as usize]);
    }

    let min_pages = guest_mem.initial.max(sqlite_min);
    let maximum = match guest_mem.maximum {
        Some(max) if max < min_pages => Some(min_pages),
        other => other,
    };
    let mut memories = MemorySection::new();
    memories.memory(MemoryType {
        minimum: min_pages,
        maximum,
        memory64: guest_mem.memory64,
        shared: guest_mem.shared,
        page_size_log2: guest_mem.page_size_log2,
    });

    let start = match (g.start, s.start) {
        (Some(gs), Some(ss)) => {
            let ty = g.type_count + s.type_count;
            types.ty().function(vec![], vec![]);
            let index = import_funcs + guest_defined + s.defined_func_types.len() as u32;
            funcs.function(ty);
            let mut trampoline = Function::new([]);
            trampoline.instruction(&Instruction::Call(maps.func[1][ss as usize]));
            trampoline.instruction(&Instruction::Call(maps.func[0][gs as usize]));
            trampoline.instruction(&Instruction::End);
            code.function(&trampoline);
            Some(index)
        }
        (Some(gs), None) => Some(maps.func[0][gs as usize]),
        (None, Some(ss)) => Some(maps.func[1][ss as usize]),
        (None, None) => None,
    };
    // A threaded module runs each engine's constructors on that engine's own
    // thread (its libc reads its own preopens there), not in the shared start.
    if let (Some(prefix), Some(ss)) = (addon_prefix, s.start) {
        exports.export(&format!("{prefix}__lacho_start"), wasm_encoder::ExportKind::Func, maps.func[1][ss as usize]);
    }
    // The guest's own start alone, for its main thread (the merged start
    // also runs the engines'). Kept through later merges.
    // Only the program's own start: after the first merge the guest side's
    // start is an engine's, and GUEST_START is already exported (or absent).
    let merged_before = ["lacho_sqlite_query", "lacho_valkey_wire", "lacho_postgres_wire"]
        .iter()
        .try_fold(false, |any, name| exports_named(guest, name).map(|hit| any || hit))?;
    if let (Some(gs), false) = (g.start, merged_before) {
        if !exports_named(guest, GUEST_START)? {
            exports.export(GUEST_START, wasm_encoder::ExportKind::Func, maps.func[0][gs as usize]);
        }
    }

    let mut module = Module::new();
    module.section(&types);
    module.section(&imports);
    module.section(&funcs);
    if g.defined_tables + s.defined_tables + g.table_imports + s.table_imports > 0 {
        module.section(&tables);
    }
    module.section(&memories);
    if g.defined_tags + s.defined_tags > 0 {
        module.section(&tags);
    }
    if g.defined_globals + s.defined_globals > 0 {
        module.section(&globals);
    }
    module.section(&exports);
    if let Some(start) = start {
        module.section(&StartSection { function_index: start });
    }
    if g.elem_count + s.elem_count > 0 {
        module.section(&elements);
    }
    let data_count = g.data_count + s.data_count;
    if data_count > 0 {
        module.section(&DataCountSection { count: data_count });
    }
    module.section(&code);
    if data_count > 0 {
        module.section(&data);
    }
    // Function names survive the merge: snapshot exports find the Go resume
    // entry and poller by name, and backtraces stay readable.
    let mut names = wasm_encoder::NameMap::new();
    let mut named: Vec<(u32, String)> = Vec::new();
    for (side, wasm, prefix) in [(0usize, guest, ""), (1usize, addon, addon_prefix.unwrap_or(""))] {
        for (old, name) in function_names(wasm)? {
            if let Some(&new) = maps.func[side].get(old as usize) {
                if new != u32::MAX {
                    named.push((new, format!("{prefix}{name}")));
                }
            }
        }
    }
    named.sort_by_key(|(i, _)| *i);
    named.dedup_by_key(|(i, _)| *i);
    for (i, name) in &named {
        names.append(*i, name);
    }
    if !named.is_empty() {
        let mut section = wasm_encoder::NameSection::new();
        section.functions(&names);
        module.section(&section);
    }
    Ok(module.finish())
}

/// `(function index, name)` from the module's `name` section.
fn function_names(wasm: &[u8]) -> Result<Vec<(u32, String)>> {
    let mut out = Vec::new();
    for payload in Parser::new(0).parse_all(wasm) {
        let Payload::CustomSection(custom) = payload? else {
            continue;
        };
        let wasmparser::KnownCustom::Name(reader) = custom.as_known() else {
            continue;
        };
        for sub in reader {
            let Ok(wasmparser::Name::Function(map)) = sub else {
                continue;
            };
            for naming in map {
                let naming = naming?;
                out.push((naming.index, naming.name.to_string()));
            }
        }
    }
    Ok(out)
}

#[cfg(test)]
pub fn merge_sqlite(guest: &[u8], sqlite: &[u8]) -> Result<Vec<u8>> {
    merge_into_with(guest, sqlite, "sqlite_exec", "lacho_sqlite_query", Some(SQLITE_EXPORT_PREFIX))
}

#[cfg(test)]
pub fn merge_valkey(guest: &[u8], valkey: &[u8]) -> Result<Vec<u8>> {
    merge_into_with(guest, valkey, "valkey_wire", "lacho_valkey_wire", Some(VALKEY_EXPORT_PREFIX))
}

/// Prefix of SQLite's own exports (`lacho_addon_open`, `lacho_addon_call`, ...).
pub const SQLITE_EXPORT_PREFIX: &str = "sqlite:";
/// Prefix of Valkey's own exports.
pub const VALKEY_EXPORT_PREFIX: &str = "valkey:";

#[cfg(test)]
pub fn merge_postgres(guest: &[u8], postgres: &[u8]) -> Result<Vec<u8>> {
    let own = rename_imports(postgres, "wasi_snapshot_preview1", PG_OWN_WASI, PG_WASI_MODULE)?;
    merge_into_with(guest, &own, "postgres_wire", "lacho_postgres_wire", Some(PG_EXPORT_PREFIX))
}

/// The engine build linked at `kind`'s band slot, when the toolchain has it.
pub fn placed_engine_path(toolchain: &std::path::Path, kind: &str) -> Option<std::path::PathBuf> {
    let name = match kind {
        "sqlite" => "lacho-sqlite.placed.wasm",
        "valkey" => "lacho-valkey.placed.wasm",
        "postgres" => POSTGRES_OWN_WASM,
        _ => return None,
    };
    let path = toolchain.join(name);
    path.is_file().then_some(path)
}

fn slot_of(kind: &str) -> Option<(u64, u64)> {
    match kind {
        "sqlite" => Some(SQLITE_SLOT),
        "valkey" => Some(VALKEY_SLOT),
        "postgres" => Some(POSTGRES_SLOT),
        _ => None,
    }
}

/// Import the guest keeps when an engine is linked for threads: the call
/// leaves the guest's thread and runs on the engine's.
const KEEP_HOST_IMPORT: &str = "__lacho_keep_host_import__";

/// Deploy a socket guest as one module for several threads: the attached
/// engines are linked in (prefixed exports `sqlite:`, `valkey:`, `pg:`), the
/// guest keeps its `sqlite_exec` / `valkey_wire` / `postgres_wire` host calls,
/// and [`thread_ready`] makes the module run on one shared memory. The app's
/// thread serves requests; each engine runs from this same module on a thread
/// of its own, so a database call never blocks the app. Unchanged when an
/// attached engine has no placed build or the guest reaches the band.
pub fn prepare_shared_guest(guest: &[u8], toolchain: &std::path::Path, attached: &[String]) -> Result<Vec<u8>> {
    let kinds: Vec<&str> = attached
        .iter()
        .map(String::as_str)
        .filter(|k| slot_of(k).is_some())
        .collect();
    if !crate::guest::wasm_is_socket_guest(guest) {
        return Ok(guest.to_vec());
    }
    if kinds.is_empty() {
        return Ok(guest.to_vec());
    }
    let mut engines = Vec::new();
    let mut end = 0u64;
    for kind in &kinds {
        let Some(path) = placed_engine_path(toolchain, kind) else {
            tracing::warn!("threads: no placed `{kind}` build; engines keep their own memories");
            return Ok(guest.to_vec());
        };
        let wasm = std::fs::read(&path)?;
        let slot = slot_of(kind).expect("slot");
        if !engine_in_slot(&wasm, slot) {
            tracing::warn!("threads: `{kind}` is not linked in its slot {slot:?}; engines keep their own memories");
            return Ok(guest.to_vec());
        }
        end = end.max(placed_end(&wasm)?);
        engines.push((*kind, wasm));
    }
    // A threads build imports its (shared) memory; the merge links engines
    // against a defined one, and `thread_ready` makes it the app's import again.
    let guest_defined;
    let guest = if imports_shared_memory_bytes(guest)? {
        guest_defined = define_memory(guest)?;
        &guest_defined[..]
    } else {
        guest
    };
    if !guest_below_band(guest)? {
        tracing::warn!("threads: guest memory reaches the engine band; engines keep their own memories");
        return Ok(guest.to_vec());
    }
    let mut out = guest.to_vec();
    for (kind, wasm) in &engines {
        out = match *kind {
            "sqlite" => merge_into_with(&out, wasm, KEEP_HOST_IMPORT, "lacho_sqlite_query", Some(SQLITE_EXPORT_PREFIX))?,
            "valkey" => merge_into_with(&out, wasm, KEEP_HOST_IMPORT, "lacho_valkey_wire", Some(VALKEY_EXPORT_PREFIX))?,
            "postgres" => {
                let pg = crate::addons::pglite::patch_shared_buffers(wasm, crate::addons::pglite::DEFAULT_SHARED_BUFFERS)?;
                let own = rename_imports(&pg, "wasi_snapshot_preview1", PG_OWN_WASI, PG_WASI_MODULE)?;
                merge_into_with(&out, &own, KEEP_HOST_IMPORT, "lacho_postgres_wire", Some(PG_EXPORT_PREFIX))?
            }
            _ => unreachable!(),
        };
    }
    let _ = patch_addon_end(&mut out, end.max(guest_static_end(guest)?));
    thread_ready(&out)
}

/// The guest's own start function in a merged module.
pub const GUEST_START: &str = "__lacho_guest_start";

fn exports_named(wasm: &[u8], name: &str) -> Result<bool> {
    for payload in Parser::new(0).parse_all(wasm) {
        if let Payload::ExportSection(section) = payload? {
            for export in section {
                if export?.name == name {
                    return Ok(true);
                }
            }
        }
    }
    Ok(false)
}

/// Turn the module's memory import into a memory it defines, same limits.
/// The reverse of [`share_memory`]; memory index 0 either way.
pub fn define_memory(wasm: &[u8]) -> Result<Vec<u8>> {
    let mut memory: Option<MemoryType> = None;
    let mut out = Module::new();
    let mut pending = false;
    for payload in Parser::new(0).parse_all(wasm) {
        let payload = payload?;
        if let Payload::ImportSection(section) = &payload {
            let mut imports = ImportSection::new();
            for group in section.clone() {
                for item in group?.into_iter() {
                    let (_, import) = item?;
                    if let TypeRef::Memory(m) = import.ty {
                        if memory.is_some() {
                            bail!("module imports more than one memory");
                        }
                        memory = Some(MemoryType {
                            minimum: m.initial,
                            maximum: m.maximum,
                            memory64: m.memory64,
                            shared: m.shared,
                            page_size_log2: m.page_size_log2,
                        });
                        continue;
                    }
                    let ty = wasm_encoder::reencode::RoundtripReencoder
                        .entity_type(import.ty)
                        .map_err(|e| anyhow!("{e:?}"))?;
                    imports.import(import.module, import.name, ty);
                }
            }
            out.section(&imports);
            pending = memory.is_some();
            continue;
        }
        let Some((id, range)) = payload.as_section() else {
            continue;
        };
        // The memory section goes after types, imports, functions and tables.
        if pending && !matches!(id, 0 | 1 | 2 | 3 | 4) {
            let mut memories = MemorySection::new();
            memories.memory(memory.expect("memory"));
            out.section(&memories);
            pending = false;
        }
        if id == 5 {
            bail!("module both imports and defines a memory");
        }
        out.section(&wasm_encoder::RawSection {
            id,
            data: &wasm[range.start as usize..range.end as usize],
        });
    }
    if memory.is_none() {
        return Ok(wasm.to_vec());
    }
    Ok(out.finish())
}

/// The module imports a shared memory (a threads build).
pub(crate) fn imports_shared_memory_bytes(wasm: &[u8]) -> Result<bool> {
    for payload in Parser::new(0).parse_all(wasm) {
        if let Payload::ImportSection(section) = payload? {
            for group in section {
                for item in group?.into_iter() {
                    let (_, import) = item?;
                    if let TypeRef::Memory(m) = import.ty {
                        return Ok(m.shared);
                    }
                }
            }
        }
    }
    Ok(false)
}

/// Pages of every app's shared memory (4 GiB, the wasm32 limit). Shared
/// memories need a maximum; the address space is reserved, not committed.
pub const SHARED_MAX_PAGES: u64 = 65536;

/// Turn the module's memory (defined, or imported non-shared) into a shared
/// `env.memory` import of at least `min_pages`. The guest and every engine of
/// an app import the same `SharedMemory`, each running on its own thread.
pub fn share_memory(wasm: &[u8]) -> Result<Vec<u8>> {
    let shared = wasm_encoder::EntityType::Memory(MemoryType {
        minimum: 0,
        maximum: Some(SHARED_MAX_PAGES),
        memory64: false,
        shared: true,
        page_size_log2: None,
    });
    let mut min = 0u64;
    let mut defined = false;
    for payload in Parser::new(0).parse_all(wasm) {
        match payload? {
            Payload::MemorySection(section) => {
                for m in section {
                    let m = m?;
                    if defined {
                        bail!("module has more than one memory");
                    }
                    defined = true;
                    min = m.initial;
                }
            }
            Payload::ImportSection(section) => {
                for group in section {
                    for item in group?.into_iter() {
                        let (_, import) = item?;
                        if let TypeRef::Memory(m) = import.ty {
                            min = m.initial;
                        }
                    }
                }
            }
            _ => {}
        }
    }
    let with_min = |ty: &wasm_encoder::EntityType| match ty {
        wasm_encoder::EntityType::Memory(m) => wasm_encoder::EntityType::Memory(MemoryType { minimum: min, ..*m }),
        other => *other,
    };
    let mut out = Module::new();
    let mut saw_imports = false;
    let mut pending_import = defined;
    for payload in Parser::new(0).parse_all(wasm) {
        let payload = payload?;
        match &payload {
            Payload::ImportSection(section) => {
                saw_imports = true;
                let mut imports = ImportSection::new();
                if pending_import {
                    imports.import("env", "memory", with_min(&shared));
                    pending_import = false;
                }
                for group in section.clone() {
                    for item in group?.into_iter() {
                        let (_, import) = item?;
                        if matches!(import.ty, TypeRef::Memory(_)) {
                            imports.import(import.module, import.name, with_min(&shared));
                            continue;
                        }
                        let ty = wasm_encoder::reencode::RoundtripReencoder
                            .entity_type(import.ty)
                            .map_err(|e| anyhow!("{e:?}"))?;
                        imports.import(import.module, import.name, ty);
                    }
                }
                out.section(&imports);
                continue;
            }
            Payload::MemorySection(_) => continue,
            Payload::FunctionSection(_) | Payload::TableSection(_) | Payload::GlobalSection(_)
                if pending_import && !saw_imports =>
            {
                // No import section: the memory import gets one of its own.
                let mut imports = ImportSection::new();
                imports.import("env", "memory", with_min(&shared));
                out.section(&imports);
                pending_import = false;
            }
            _ => {}
        }
        let Some((id, range)) = payload.as_section() else {
            continue;
        };
        out.section(&wasm_encoder::RawSection {
            id,
            data: &wasm[range.start as usize..range.end as usize],
        });
    }
    Ok(out.finish())
}

/// One module, many threads. Every thread of an app is this module
/// instantiated on the app's shared memory; only thread 0 calls
/// `__lacho_init_memory` (writes the data segments once) and `__lacho_start`
/// (the start code, once). Instantiating it again for another thread runs
/// nothing and writes nothing: that thread only gets its own stack and
/// globals over the same memory and code.
pub fn thread_ready(wasm: &[u8]) -> Result<Vec<u8>> {
    let wasm = share_memory(wasm)?;
    let mut type_count = 0u32;
    let mut func_imports = 0u32;
    let mut defined_funcs = 0u32;
    let mut start: Option<u32> = None;
    let mut segments: Vec<(u64, Vec<u8>)> = Vec::new();
    let mut passive: Vec<Vec<u8>> = Vec::new();
    for payload in Parser::new(0).parse_all(&wasm) {
        match payload? {
            Payload::TypeSection(section) => type_count = section.count(),
            Payload::ImportSection(section) => {
                for group in section {
                    for item in group?.into_iter() {
                        let (_, import) = item?;
                        if matches!(import.ty, TypeRef::Func(_) | TypeRef::FuncExact(_)) {
                            func_imports += 1;
                        }
                    }
                }
            }
            Payload::FunctionSection(section) => defined_funcs = section.count(),
            Payload::StartSection { func, .. } => start = Some(func),
            Payload::DataSection(section) => {
                for data in section {
                    let data = data?;
                    match data.kind {
                        wasmparser::DataKind::Active { memory_index: 0, offset_expr } => {
                            segments.push((const_i32(&offset_expr)?, data.data.to_vec()));
                        }
                        wasmparser::DataKind::Passive => passive.push(data.data.to_vec()),
                        _ => bail!("data for another memory"),
                    }
                }
            }
            _ => {}
        }
    }
    // Existing passive segments keep their indices; the formerly active ones follow.
    let first_active = passive.len() as u32;
    let init_ty = type_count;
    let init_index = func_imports + defined_funcs;
    let mut init = Function::new([]);
    for (i, (offset, bytes)) in segments.iter().enumerate() {
        let seg = first_active + i as u32;
        init.instruction(&Instruction::I32Const(*offset as i32));
        init.instruction(&Instruction::I32Const(0));
        init.instruction(&Instruction::I32Const(bytes.len() as i32));
        init.instruction(&Instruction::MemoryInit { mem: 0, data_index: seg });
        init.instruction(&Instruction::DataDrop(seg));
    }
    init.instruction(&Instruction::End);

    let mut out = Module::new();
    let mut data_count_written = false;
    for payload in Parser::new(0).parse_all(&wasm) {
        let payload = payload?;
        match payload {
            Payload::TypeSection(section) => {
                let mut types = TypeSection::new();
                wasm_encoder::reencode::RoundtripReencoder
                    .parse_type_section(&mut types, section)
                    .map_err(|e| anyhow!("{e:?}"))?;
                types.ty().function([], []);
                out.section(&types);
                continue;
            }
            Payload::FunctionSection(section) => {
                let mut funcs = FunctionSection::new();
                for ty in section {
                    funcs.function(ty?);
                }
                funcs.function(init_ty);
                out.section(&funcs);
                continue;
            }
            Payload::ExportSection(section) => {
                let mut exports = ExportSection::new();
                for export in section {
                    let export = export?;
                    let kind = match export.kind {
                        wasmparser::ExternalKind::Func | wasmparser::ExternalKind::FuncExact => wasm_encoder::ExportKind::Func,
                        wasmparser::ExternalKind::Table => wasm_encoder::ExportKind::Table,
                        wasmparser::ExternalKind::Memory => wasm_encoder::ExportKind::Memory,
                        wasmparser::ExternalKind::Global => wasm_encoder::ExportKind::Global,
                        wasmparser::ExternalKind::Tag => wasm_encoder::ExportKind::Tag,
                    };
                    exports.export(export.name, kind, export.index);
                }
                exports.export("__lacho_init_memory", wasm_encoder::ExportKind::Func, init_index);
                if let Some(start) = start {
                    exports.export("__lacho_start", wasm_encoder::ExportKind::Func, start);
                }
                out.section(&exports);
                continue;
            }
            Payload::StartSection { .. } => continue,
            Payload::DataCountSection { .. } => {
                out.section(&DataCountSection { count: first_active + segments.len() as u32 });
                data_count_written = true;
                continue;
            }
            Payload::CodeSectionStart { .. } => {
                if !data_count_written {
                    out.section(&DataCountSection { count: first_active + segments.len() as u32 });
                    data_count_written = true;
                }
                // Rewritten below from the entries.
                let mut code = CodeSection::new();
                for p in Parser::new(0).parse_all(&wasm) {
                    if let Payload::CodeSectionEntry(body) = p? {
                        code.raw(&wasm[body.range().start as usize..body.range().end as usize]);
                    }
                }
                code.function(&init);
                out.section(&code);
                continue;
            }
            Payload::CodeSectionEntry(_) => continue,
            Payload::DataSection(_) => {
                let mut data = DataSection::new();
                for bytes in &passive {
                    data.passive(bytes.iter().copied());
                }
                for (_, bytes) in &segments {
                    data.passive(bytes.iter().copied());
                }
                out.section(&data);
                continue;
            }
            _ => {}
        }
        let Some((id, range)) = payload.as_section() else {
            continue;
        };
        out.section(&wasm_encoder::RawSection {
            id,
            data: &wasm[range.start as usize..range.end as usize],
        });
    }
    Ok(out.finish())
}

/// Minimum pages a shared-memory module imports.
#[cfg(test)]
pub fn import_min_pages(wasm: &[u8]) -> Option<u64> {
    for payload in Parser::new(0).parse_all(wasm).flatten() {
        if let Payload::ImportSection(section) = payload {
            for group in section.into_iter().flatten() {
                for (_, import) in group.into_iter().flatten() {
                    if let TypeRef::Memory(m) = import.ty {
                        return Some(m.initial);
                    }
                }
            }
        }
    }
    None
}

/// Wasm implementation limit on data segments per module (wasmparser/engines).
const MAX_DATA_SEGMENTS: u32 = 100_000;

/// Fold active data segments (memory 0, const offsets) into at most `max`.
/// Linear memory starts zeroed, so joining neighbours and zero-filling the
/// gaps between them loads the same bytes. Passive segments keep their
/// indices meaningful (`memory.init`), so such modules are left alone.
pub fn coalesce_data(wasm: &[u8], max: u32) -> Result<Vec<u8>> {
    let mut segs: Vec<(u64, Vec<u8>)> = Vec::new();
    let mut has_count = false;
    for payload in Parser::new(0).parse_all(wasm) {
        match payload? {
            Payload::DataSection(section) => {
                for data in section {
                    let data = data?;
                    let wasmparser::DataKind::Active { memory_index: 0, offset_expr } = data.kind else {
                        bail!("guest has passive or multi-memory data; cannot fold segments");
                    };
                    segs.push((const_i32(&offset_expr)?, data.data.to_vec()));
                }
            }
            Payload::DataCountSection { .. } => has_count = true,
            _ => {}
        }
    }
    if segs.len() as u32 <= max {
        return Ok(wasm.to_vec());
    }
    segs.sort_by_key(|(at, _)| *at);
    // Grow the allowed zero gap until the run count fits.
    let mut gap = 64u64;
    let runs = loop {
        let mut runs: Vec<(u64, Vec<u8>)> = Vec::new();
        for (at, bytes) in &segs {
            match runs.last_mut() {
                Some((start, buf)) if *at <= *start + buf.len() as u64 + gap => {
                    let end = (*at - *start) as usize;
                    if end > buf.len() {
                        buf.resize(end, 0);
                    }
                    let tail = end + bytes.len();
                    if tail > buf.len() {
                        buf.resize(tail, 0);
                    }
                    // Later segments win on overlap, as in instantiation order.
                    buf[end..tail].copy_from_slice(bytes);
                }
                _ => runs.push((*at, bytes.clone())),
            }
        }
        if runs.len() as u32 <= max {
            break runs;
        }
        gap = gap.checked_mul(4).context("cannot fold data segments")?;
    };
    let mut data = DataSection::new();
    for (at, bytes) in &runs {
        data.active(0, &wasm_encoder::ConstExpr::i32_const(*at as i32), bytes.iter().copied());
    }
    let mut out = Module::new();
    for payload in Parser::new(0).parse_all(wasm) {
        let payload = payload?;
        match &payload {
            Payload::DataSection(_) => {
                out.section(&data);
                continue;
            }
            Payload::DataCountSection { .. } => {
                out.section(&DataCountSection { count: runs.len() as u32 });
                continue;
            }
            _ => {}
        }
        let Some((id, range)) = payload.as_section() else {
            continue;
        };
        out.section(&wasm_encoder::RawSection {
            id,
            data: &wasm[range.start as usize..range.end as usize],
        });
    }
    let _ = has_count;
    Ok(out.finish())
}

/// Prefix of Postgres' own exports (`pgl_initdb`, `interactive_one`, ...) in a
/// merged module.
pub const PG_EXPORT_PREFIX: &str = "pg:";
/// Import module that serves Postgres its own argv/env, apart from the guest's.
pub const PG_WASI_MODULE: &str = "lacho_pg";
const PG_OWN_WASI: &[&str] = &["args_get", "args_sizes_get", "environ_get", "environ_sizes_get"];

/// True when this Postgres build can share the guest's memory as-is: it imports
/// memory, keeps data above `PG_MIN_BASE`, and has the in-module wire export.
#[cfg(test)]
pub fn postgres_is_placed(wasm: &[u8]) -> bool {
    let Ok(s) = scan(wasm, "postgres_wire", "lacho_postgres_wire") else {
        return false;
    };
    if s.defined_mem.is_some() || s.query.is_none() || !export_global(wasm, "__heap_end") {
        return false;
    }
    matches!(data_base(wasm), Ok(Some(base)) if base >= PG_MIN_BASE)
}

fn export_global(wasm: &[u8], name: &str) -> bool {
    for payload in Parser::new(0).parse_all(wasm).flatten() {
        if let Payload::ExportSection(section) = payload {
            for e in section.into_iter().flatten() {
                if e.name == name && e.kind == wasmparser::ExternalKind::Global {
                    return true;
                }
            }
        }
    }
    false
}

const MIB: u64 = 1024 * 1024;

/// One-wasm memory layout. The guest owns `[0, ENGINE_BAND)` (its data, stack
/// and initial libc heap); each engine is linked at its slot base with its
/// libc heap ending at the slot end; the guest's grown heap starts after the
/// last engine. Built by `addons/build-placed.sh` and
/// `addons/postgres/build-pglite.sh`.
pub const ENGINE_BAND: u64 = 64 * MIB;
pub const SQLITE_SLOT: (u64, u64) = (64 * MIB, 72 * MIB);
pub const VALKEY_SLOT: (u64, u64) = (72 * MIB, 80 * MIB);
pub const POSTGRES_SLOT: (u64, u64) = (80 * MIB, 4096 * MIB);

/// Lowest address Postgres data may start at.
#[cfg(test)]
pub const PG_MIN_BASE: u64 = POSTGRES_SLOT.0;

/// Engine data and libc heap sit inside `slot`.
pub fn engine_in_slot(wasm: &[u8], slot: (u64, u64)) -> bool {
    matches!(data_base(wasm), Ok(Some(base)) if base >= slot.0)
        && export_global(wasm, "__heap_end")
        && matches!(placed_end(wasm), Ok(end) if end <= slot.1)
}

/// The guest's data, stack and initial memory stay below the engine band.
pub fn guest_below_band(guest: &[u8]) -> Result<bool> {
    let mut initial = 0u64;
    for payload in Parser::new(0).parse_all(guest) {
        if let Payload::MemorySection(section) = payload? {
            for m in section {
                initial = initial.max(m?.initial * PAGE);
            }
        }
    }
    Ok(initial <= ENGINE_BAND && guest_static_end(guest)? <= ENGINE_BAND)
}

fn data_base(wasm: &[u8]) -> Result<Option<u64>> {
    let mut lo: Option<u64> = None;
    for payload in Parser::new(0).parse_all(wasm) {
        let Payload::DataSection(section) = payload? else {
            continue;
        };
        for data in section {
            let data = data?;
            if let wasmparser::DataKind::Active { offset_expr, .. } = data.kind {
                let base = const_i32(&offset_expr)?;
                lo = Some(lo.map_or(base, |l| l.min(base)));
            }
        }
    }
    Ok(lo)
}

/// First byte past the engine's static region (its `__heap_end` export when
/// present, else the end of its initial memory). The guest heap must start here.
pub fn placed_end(wasm: &[u8]) -> Result<u64> {
    let mut heap_end_global = None;
    let mut globals: Vec<u64> = Vec::new();
    let mut mem_min = 0u64;
    for payload in Parser::new(0).parse_all(wasm) {
        match payload? {
            Payload::ImportSection(section) => {
                for group in section {
                    for item in group?.into_iter() {
                        let (_, import) = item?;
                        if let TypeRef::Memory(m) = import.ty {
                            mem_min = m.initial;
                        }
                    }
                }
            }
            Payload::GlobalSection(section) => {
                for g in section {
                    let g = g?;
                    globals.push(const_i32(&g.init_expr).unwrap_or(0));
                }
            }
            Payload::ExportSection(section) => {
                for e in section {
                    let e = e?;
                    if e.name == "__heap_end" && e.kind == wasmparser::ExternalKind::Global {
                        heap_end_global = Some(e.index);
                    }
                }
            }
            _ => {}
        }
    }
    if let Some(i) = heap_end_global {
        if let Some(v) = globals.get(i as usize) {
            return Ok(v.div_ceil(PAGE) * PAGE);
        }
    }
    Ok(mem_min * PAGE)
}

/// Move function imports `module.{names}` to `to_module.{names}`.
pub fn rename_imports(wasm: &[u8], module: &str, names: &[&str], to_module: &str) -> Result<Vec<u8>> {
    let mut out = Module::new();
    for payload in Parser::new(0).parse_all(wasm) {
        let payload = payload?;
        if let Payload::ImportSection(section) = &payload {
            let mut imports = ImportSection::new();
            for group in section.clone() {
                for item in group?.into_iter() {
                    let (_, import) = item?;
                    let ty = wasm_encoder::reencode::RoundtripReencoder
                        .entity_type(import.ty)
                        .map_err(|e| anyhow!("{e:?}"))?;
                    let m = if import.module == module && names.contains(&import.name) {
                        to_module
                    } else {
                        import.module
                    };
                    imports.import(m, import.name, ty);
                }
            }
            out.section(&imports);
            continue;
        }
        let Some((id, range)) = payload.as_section() else {
            continue;
        };
        out.section(&wasm_encoder::RawSection {
            id,
            data: &wasm[range.start as usize..range.end as usize],
        });
    }
    Ok(out.finish())
}

/// Our own pglite build, linked in place (`addons/postgres/build-pglite.sh`).
/// This build serves each connection on a backend of its own and asks the
/// host for `engine_wait` / `engine_wake` / `engine_yield`. It has a name of
/// its own, so a checkout whose host does not answer those keeps the build
/// it has (`lacho-postgres.own.wasm`).
pub const POSTGRES_OWN_WASM: &str = "lacho-postgres.backends.wasm";

/// A module for several threads from `guest` with our Postgres linked in:
/// what [`prepare_shared_guest`] makes of a socket guest with Postgres.
#[cfg(test)]
pub(crate) fn threaded_with_postgres(guest: &[u8], postgres: &[u8]) -> Result<Vec<u8>> {
    let pg = crate::addons::pglite::patch_shared_buffers(postgres, crate::addons::pglite::DEFAULT_SHARED_BUFFERS)?;
    let own = rename_imports(&pg, "wasi_snapshot_preview1", PG_OWN_WASI, PG_WASI_MODULE)?;
    let merged = merge_into_with(guest, &own, KEEP_HOST_IMPORT, "lacho_postgres_wire", Some(PG_EXPORT_PREFIX))?;
    thread_ready(&merged)
}
/// Share/lib tree that matches [`POSTGRES_OWN_WASM`].
pub const POSTGRES_OWN_PREFIX: &str = "pglite-own-prefix";

#[cfg(test)]
pub fn has_merged_engine(wasm: &[u8], export: &str) -> bool {
    for payload in Parser::new(0).parse_all(wasm).flatten() {
        if let Payload::ExportSection(section) = payload {
            for e in section.into_iter().flatten() {
                if e.name == export && e.kind == wasmparser::ExternalKind::Func {
                    return true;
                }
            }
        }
    }
    false
}

/// The folder with the engine builds that are linked into apps:
/// `LACHO_TOOLCHAIN`, else a `.toolchain` beside the binary or above it (a
/// checkout), else the installed package's `addons` beside the binary's
/// folder (`/opt/lacho/bin/lacho` and `/opt/lacho/addons`).
/// What identifies the engine builds a guest is linked with: a hash of
/// them. A guest linked somewhere else is taken as it is only when it was
/// linked with the same ones.
pub fn engines_id() -> String {
    use sha2::{Digest, Sha256};
    let mut h = Sha256::new();
    if let Some(tc) = find_toolchain() {
        for name in ["lacho-sqlite.placed.wasm", "lacho-valkey.placed.wasm", POSTGRES_OWN_WASM] {
            if let Ok(bytes) = std::fs::read(tc.join(name)) {
                h.update(name.as_bytes());
                h.update(Sha256::digest(&bytes));
            }
        }
    }
    hex::encode(h.finalize())
}

pub fn find_toolchain() -> Option<std::path::PathBuf> {
    if let Ok(path) = std::env::var("LACHO_TOOLCHAIN") {
        let path = std::path::PathBuf::from(path);
        if path.is_dir() {
            return Some(path);
        }
    }
    toolchain_of(&std::env::current_exe().ok()?)
}

fn toolchain_of(exe: &std::path::Path) -> Option<std::path::PathBuf> {
    let has_engines = |dir: &std::path::Path| {
        dir.join("lacho-sqlite.placed.wasm").is_file()
            || dir.join("lacho-sqlite.wasm").is_file()
            || dir.join("lacho-postgres.wasm").is_file()
            || dir.join(POSTGRES_OWN_WASM).is_file()
    };
    for dir in exe.ancestors().take(8) {
        let tc = dir.join(".toolchain");
        if has_engines(&tc) {
            return Some(tc);
        }
    }
    let installed = exe.parent()?.parent()?.join("addons");
    has_engines(&installed).then_some(installed)
}

#[cfg(test)]
fn imports_named(wasm: &[u8], name: &str) -> bool {
    for payload in Parser::new(0).parse_all(wasm).flatten() {
        let Payload::ImportSection(imports) = payload else {
            continue;
        };
        for group in imports {
            let Ok(group) = group else {
                continue;
            };
            for item in group.into_iter() {
                let Ok((_, import)) = item else {
                    continue;
                };
                if import.module == "lacho_host" && import.name == name {
                    return true;
                }
            }
        }
    }
    false
}

fn emit_imports(
    maps: &mut Maps,
    guest: &[u8],
    addon: &[u8],
    g: &Scan,
    host_import: &str,
    imports: &mut ImportSection,
) -> Result<()> {
    maps.guest_side = true;
    for payload in Parser::new(0).parse_all(guest) {
        let Payload::ImportSection(section) = payload? else {
            continue;
        };
        for group in section {
            for item in group?.into_iter() {
                let (_, import) = item?;
                if import.module == "lacho_host" && import.name == host_import {
                    continue;
                }
                if matches!(import.ty, TypeRef::Memory(_)) {
                    continue;
                }
                let ty = maps
                    .entity_type(import.ty)
                    .map_err(|e| anyhow::anyhow!("{e}"))?;
                imports.import(import.module, import.name, ty);
            }
        }
    }
    let guest_names: Vec<(String, String)> = g
        .func_imports
        .iter()
        .filter(|(m, n)| !(m == "lacho_host" && n == host_import))
        .map(|(m, n)| (m.clone(), n.clone()))
        .collect();
    maps.guest_side = false;
    for payload in Parser::new(0).parse_all(addon) {
        let Payload::ImportSection(section) = payload? else {
            continue;
        };
        for group in section {
            for item in group?.into_iter() {
                let (_, import) = item?;
                if matches!(import.ty, TypeRef::Memory(_)) {
                    continue;
                }
                let func = matches!(import.ty, TypeRef::Func(_) | TypeRef::FuncExact(_));
                if func
                    && guest_names
                        .iter()
                        .any(|(m, n)| m == import.module && n == import.name)
                {
                    continue;
                }
                let ty = maps
                    .entity_type(import.ty)
                    .map_err(|e| anyhow::anyhow!("{e}"))?;
                imports.import(import.module, import.name, ty);
            }
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn encode_side(
    maps: &mut Maps,
    guest_side: bool,
    wasm: &[u8],
    types: &mut TypeSection,
    tables: &mut TableSection,
    globals: &mut GlobalSection,
    elements: &mut ElementSection,
    code: &mut CodeSection,
    data: &mut DataSection,
    exports: &mut ExportSection,
    export_prefix: Option<&str>,
) -> Result<()> {
    maps.guest_side = guest_side;
    for payload in Parser::new(0).parse_all(wasm) {
        match payload? {
            Payload::TypeSection(section) => {
                maps.parse_type_section(types, section)
                    .map_err(|e| anyhow::anyhow!("{e}"))?;
            }
            Payload::TableSection(section) => {
                maps.parse_table_section(tables, section)
                    .map_err(|e| anyhow::anyhow!("{e}"))?;
            }
            Payload::GlobalSection(section) => {
                maps.parse_global_section(globals, section)
                    .map_err(|e| anyhow::anyhow!("{e}"))?;
            }
            Payload::ElementSection(section) => {
                maps.parse_element_section(elements, section)
                    .map_err(|e| anyhow::anyhow!("{e}"))?;
            }
            Payload::CodeSectionEntry(body) => {
                maps.parse_function_body(code, body)
                    .map_err(|e| anyhow::anyhow!("{e}"))?;
            }
            Payload::DataSection(section) => {
                maps.parse_data_section(data, section)
                    .map_err(|e| anyhow::anyhow!("{e}"))?;
            }
            Payload::ExportSection(section) if export_prefix.is_some() => {
                let prefix = export_prefix.unwrap_or("");
                for export in section {
                    let export = export?;
                    if !prefix.is_empty() && export.kind == wasmparser::ExternalKind::Memory {
                        continue;
                    }
                    let kind = maps
                        .export_kind(export.kind)
                        .map_err(|e| anyhow::anyhow!("{e}"))?;
                    let index = maps
                        .external_index(export.kind, export.index)
                        .map_err(|e| anyhow::anyhow!("{e}"))?;
                    exports.export(&format!("{prefix}{}", export.name), kind, index);
                }
            }
            _ => {}
        }
    }
    Ok(())
}

/// Page-aligned address just past the guest's active data.
pub fn guest_static_end(wasm: &[u8]) -> Result<u64> {
    let mut end = 0u64;
    for payload in Parser::new(0).parse_all(wasm) {
        let Payload::DataSection(section) = payload? else {
            continue;
        };
        for data in section {
            let data = data?;
            let wasmparser::DataKind::Active { offset_expr, .. } = data.kind else {
                continue;
            };
            let base = const_i32(&offset_expr)?;
            end = end.max(base + data.data.len() as u64);
        }
    }
    Ok(end.div_ceil(PAGE) * PAGE)
}

fn const_i32(expr: &wasmparser::ConstExpr) -> Result<u64> {
    let mut reader = expr.get_operators_reader();
    let op = reader.read().context("data offset")?;
    match op {
        wasmparser::Operator::I32Const { value } => Ok(value as u32 as u64),
        other => bail!("data offset is {other:?}"),
    }
}

/// Write the Go heap start. Returns false when this guest has no marker.
pub fn patch_addon_end(wasm: &mut [u8], end: u64) -> bool {
    let bytes = (end as u64).to_le_bytes();
    let mut found = false;
    let mut i = 0;
    while i + 8 <= wasm.len() {
        if wasm[i..i + 8] == ADDON_END_MAGIC {
            wasm[i..i + 8].copy_from_slice(&bytes);
            found = true;
            i += 8;
            continue;
        }
        i += 1;
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use wasmtime::{Engine, Linker, Module as WtModule, Store};
    use wasmtime_wasi::p1::{self, WasiP1Ctx};
    use wasmtime_wasi::{FsPerms, WasiCtxBuilder};

    struct State {
        wasi: WasiP1Ctx,
    }

    /// SQLite yields between its threads (`lacho_host.engine_yield`). These
    /// tests run it on one.
    fn link_yield<T: 'static>(linker: &mut Linker<T>) {
        linker.func_wrap("lacho_host", "engine_yield", || {}).unwrap();
    }

    /// What our Postgres build asks of the host about its other backends,
    /// for a Postgres that has none: nothing to yield to, nobody to wake,
    /// and a wait only passes time.
    fn link_lone_engine<T: 'static>(linker: &mut Linker<T>) {
        linker.allow_shadowing(true);
        linker.func_wrap("lacho_host", "engine_yield", || {}).unwrap();
        linker.func_wrap("lacho_host", "engine_wake", |_: i32, _: i32| -> i32 { 0 }).unwrap();
        // No account of the heap: the engine grows the memory itself.
        linker.func_wrap("lacho_host", "engine_heap", |_: i32| -> i32 { -1 }).unwrap();
        // Its depth on the native stack, as for any engine.
        linker.func_wrap("lacho_host", "engine_stack", || -> i32 { crate::native_stack::used() }).unwrap();
        linker
            .func_wrap("lacho_host", "engine_wait", |_: i32, _: i32, timeout_us: i64| -> wasmtime::Result<i32> {
                if timeout_us < 0 {
                    return Err(wasmtime::Error::msg("a lone backend waits and nothing can wake it"));
                }
                std::thread::sleep(std::time::Duration::from_micros(timeout_us as u64));
                Ok(2)
            })
            .unwrap();
    }

    #[test]
    fn one_wasm_selects_one_without_a_copy() {
        let placed_path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../.toolchain/lacho-sqlite.placed.wasm");
        let Ok(placed) = std::fs::read(&placed_path) else {
            eprintln!("skip: lacho-sqlite.placed.wasm not built");
            return;
        };
        let guest = wat::parse_str(
            r#"
            (module
              (import "lacho_host" "sqlite_exec"
                (func $sql (param i32 i32 i32 i32 i32 i32 i32) (result i32)))
              (memory (export "memory") 1)
              (data (i32.const 0) "SELECT 1")
              (func (export "run") (result i32)
                i32.const 0
                i32.const 8
                i32.const 0
                i32.const 0
                i32.const 64
                i32.const 256
                i32.const 400
                call $sql))
            "#,
        )
        .expect("wat");
        let base = guest_static_end(&guest).expect("end");
        assert_eq!(base, 65536);
        let merged = merge_sqlite(&guest, &placed).expect("merge");
        assert!(!imports_named(&merged, "sqlite_exec"));
        let mut memories = 0;
        for payload in wasmparser::Parser::new(0).parse_all(&merged) {
            if let Ok(wasmparser::Payload::MemorySection(section)) = payload {
                memories += section.count();
            }
        }
        assert_eq!(memories, 1);

        let mut config = wasmtime::Config::new();
        config.wasm_multi_memory(true);
        let engine = Engine::new(&config).expect("engine");
        let module = WtModule::from_binary(&engine, &merged).expect("validate");
        let data = std::env::temp_dir().join(format!("lacho-one-wasm-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&data);
        std::fs::create_dir_all(&data).expect("dir");
        let mut builder = WasiCtxBuilder::new();
        builder
            .preopened_dir(&data, "/sqlite", FsPerms::ReadWrite)
            .expect("preopen");
        let mut linker = Linker::<State>::new(&engine);
        p1::add_to_linker_sync(&mut linker, |state| &mut state.wasi).expect("wasi");
        link_yield(&mut linker);
        let mut store = Store::new(&engine, State { wasi: builder.build_p1() });
        let instance = linker.instantiate(&mut store, &module).expect("instantiate");
        let memory = instance.get_memory(&mut store, "memory").expect("memory");
        let run = instance
            .get_typed_func::<(), i32>(&mut store, "run")
            .expect("run");
        let rc = run.call(&mut store, ()).expect("call");
        assert_eq!(rc, 0);
        let mut buf = [0u8; 80];
        memory.read(&store, 64, &mut buf).expect("read");
        let msg = String::from_utf8_lossy(&buf);
        assert_eq!(buf[0], 0, "status {msg}");
        let _ = std::fs::remove_dir_all(&data);
    }

    #[test]
    fn placed_sqlite_selects_one() {
        let placed_path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../.toolchain/lacho-sqlite.placed.wasm");
        let Ok(bytes) = std::fs::read(&placed_path) else {
            eprintln!("skip");
            return;
        };
        let engine = Engine::default();
        let module = WtModule::from_binary(&engine, &bytes).expect("placed");
        let dir = std::env::temp_dir().join(format!("lacho-placed-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let mut builder = WasiCtxBuilder::new();
        builder
            .preopened_dir(&dir, "/sqlite", FsPerms::ReadWrite)
            .unwrap();
        let mut linker = Linker::<State>::new(&engine);
        p1::add_to_linker_sync(&mut linker, |state| &mut state.wasi).unwrap();
        link_yield(&mut linker);
        let mut store = Store::new(&engine, State { wasi: builder.build_p1() });
        let mem_ty = module
            .imports()
            .find(|i| i.module() == "env" && i.name() == "memory")
            .unwrap()
            .ty()
            .unwrap_memory()
            .clone();
        let memory = wasmtime::Memory::new(&mut store, mem_ty).unwrap();
        linker
            .define(&mut store, "env", "memory", memory)
            .unwrap();
        let instance = linker.instantiate(&mut store, &module).expect("inst");
        memory.write(&mut store, 0, b"SELECT 1").unwrap();
        let query = instance
            .get_typed_func::<(i32, i32, i32, i32, i32, i32, i32), i32>(&mut store, "lacho_sqlite_query")
            .unwrap();
        let rc = query.call(&mut store, (0, 8, 0, 0, 64, 256, 400)).unwrap();
        let mut buf = [0u8; 80];
        memory.read(&store, 64, &mut buf).unwrap();
        let msg = String::from_utf8_lossy(&buf);
        assert_eq!(rc, 0, "{msg}");
        assert_eq!(buf[0], 0, "{msg}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A reply that does not fit is kept for the caller's retry: the
    /// statement must not run twice (a second INSERT would hit the key).
    #[test]
    fn placed_sqlite_retry_does_not_run_twice() {
        let placed_path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../.toolchain/lacho-sqlite.placed.wasm");
        let Ok(bytes) = std::fs::read(&placed_path) else {
            eprintln!("skip");
            return;
        };
        let engine = Engine::default();
        let module = WtModule::from_binary(&engine, &bytes).expect("placed");
        let dir = std::env::temp_dir().join(format!("lacho-retry-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let mut builder = WasiCtxBuilder::new();
        builder.preopened_dir(&dir, "/sqlite", FsPerms::ReadWrite).unwrap();
        let mut linker = Linker::<State>::new(&engine);
        p1::add_to_linker_sync(&mut linker, |state| &mut state.wasi).unwrap();
        link_yield(&mut linker);
        let mut store = Store::new(&engine, State { wasi: builder.build_p1() });
        let mem_ty = module
            .imports()
            .find(|i| i.module() == "env" && i.name() == "memory")
            .unwrap()
            .ty()
            .unwrap_memory()
            .clone();
        let memory = wasmtime::Memory::new(&mut store, mem_ty).unwrap();
        linker.define(&mut store, "env", "memory", memory).unwrap();
        let instance = linker.instantiate(&mut store, &module).expect("inst");
        let query = instance
            .get_typed_func::<(i32, i32, i32, i32, i32, i32, i32), i32>(&mut store, "lacho_sqlite_query")
            .unwrap();
        let run = |store: &mut Store<State>, sql: &str, cap: i32| -> (i32, u8) {
            memory.write(&mut *store, 0, sql.as_bytes()).unwrap();
            let rc = query
                .call(&mut *store, (0, sql.len() as i32, 0, 0, 4096, cap, 3000))
                .unwrap();
            let mut first = [0u8; 1];
            memory.read(&*store, 4096, &mut first).unwrap();
            (rc, first[0])
        };
        assert_eq!(run(&mut store, "CREATE TABLE t (id INTEGER PRIMARY KEY)", 512).0, 0);
        let insert = "INSERT INTO t (id) VALUES (1)";
        assert_eq!(run(&mut store, insert, 1).0, 2, "short buffer");
        let (rc, status) = run(&mut store, insert, 512);
        assert_eq!((rc, status), (0, 0), "retry gets the kept reply, not a UNIQUE error");
        // A later identical statement runs again (and now fails on the key).
        assert_eq!(run(&mut store, insert, 512), (0, 1));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn one_wasm_sqlite_and_valkey() {
        let sqlite_path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../.toolchain/lacho-sqlite.placed.wasm");
        let valkey_path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../.toolchain/lacho-valkey.placed.wasm");
        let Ok(sqlite) = std::fs::read(&sqlite_path) else {
            eprintln!("skip: placed sqlite");
            return;
        };
        let Ok(valkey) = std::fs::read(&valkey_path) else {
            eprintln!("skip: placed valkey");
            return;
        };
        let guest = wat::parse_str(
            r#"
            (module
              (import "lacho_host" "sqlite_exec"
                (func $sql (param i32 i32 i32 i32 i32 i32 i32) (result i32)))
              (import "lacho_host" "valkey_wire"
                (func $vk (param i32 i32 i32 i32 i32 i32) (result i32)))
              (memory (export "memory") 1)
              (data (i32.const 0) "SELECT 1")
              (func (export "sql") (result i32)
                i32.const 0
                i32.const 8
                i32.const 0
                i32.const 0
                i32.const 64
                i32.const 256
                i32.const 400
                call $sql)
              (func (export "ping") (result i32)
                i32.const 1
                i32.const 16
                i32.const 14
                i32.const 512
                i32.const 64
                i32.const 800
                call $vk))
            "#,
        )
        .expect("wat");
        let with_sql = merge_sqlite(&guest, &sqlite).expect("merge sqlite");
        let merged = merge_valkey(&with_sql, &valkey).expect("merge valkey");
        assert!(!imports_named(&merged, "sqlite_exec"));
        let mut memories = 0;
        for payload in wasmparser::Parser::new(0).parse_all(&merged) {
            if let Ok(wasmparser::Payload::MemorySection(section)) = payload {
                memories += section.count();
            }
        }
        assert_eq!(memories, 1);

        let engine = Engine::default();
        let module = WtModule::from_binary(&engine, &merged).expect("validate");
        let dir = std::env::temp_dir().join(format!("lacho-one-both-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let mut builder = WasiCtxBuilder::new();
        builder
            .preopened_dir(&dir, "/sqlite", FsPerms::ReadWrite)
            .unwrap();
        builder
            .preopened_dir(&dir, "/valkey", FsPerms::ReadWrite)
            .unwrap();
        let mut linker = Linker::<State>::new(&engine);
        p1::add_to_linker_sync(&mut linker, |state| &mut state.wasi).unwrap();
        link_yield(&mut linker);
        let mut store = Store::new(&engine, State { wasi: builder.build_p1() });
        let instance = linker.instantiate(&mut store, &module).expect("instantiate");
        let memory = instance.get_memory(&mut store, "memory").expect("memory");
        let sql = instance
            .get_typed_func::<(), i32>(&mut store, "sql")
            .unwrap();
        assert_eq!(sql.call(&mut store, ()).unwrap(), 0);
        let mut buf = [0u8; 8];
        memory.read(&store, 64, &mut buf).unwrap();
        assert_eq!(buf[0], 0, "sqlite {}", String::from_utf8_lossy(&buf));
        memory
            .write(&mut store, 16, b"*1\r\n$4\r\nPING\r\n")
            .unwrap();
        let ping = instance
            .get_typed_func::<(), i32>(&mut store, "ping")
            .unwrap();
        assert_eq!(ping.call(&mut store, ()).unwrap(), 0);
        let mut pong = [0u8; 8];
        memory.read(&store, 512, &mut pong).unwrap();
        assert_eq!(&pong[..7], b"+PONG\r\n");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// An installed server (`/opt/lacho/bin/lacho`) finds the engines the
    /// package put in `/opt/lacho/addons`; a checkout's `.toolchain` comes
    /// first; a folder with no engine build is not one.
    #[test]
    fn an_installed_server_finds_its_engines() {
        let root = std::env::temp_dir().join(format!("lacho-toolchain-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let exe = root.join("opt/lacho/bin/lacho");
        std::fs::create_dir_all(exe.parent().unwrap()).unwrap();
        let addons = root.join("opt/lacho/addons");
        std::fs::create_dir_all(&addons).unwrap();
        assert_eq!(toolchain_of(&exe), None);
        std::fs::write(addons.join(POSTGRES_OWN_WASM), b"").unwrap();
        assert_eq!(toolchain_of(&exe), Some(addons.clone()));
        for kind in ["sqlite", "valkey"] {
            assert_eq!(placed_engine_path(&addons, kind), None);
        }
        assert_eq!(placed_engine_path(&addons, "postgres"), Some(addons.join(POSTGRES_OWN_WASM)));

        let checkout = root.join("opt/.toolchain");
        std::fs::create_dir_all(&checkout).unwrap();
        std::fs::write(checkout.join("lacho-sqlite.placed.wasm"), b"").unwrap();
        assert_eq!(toolchain_of(&exe), Some(checkout));
        let _ = std::fs::remove_dir_all(&root);
    }

    /// Our own pglite (linked with --import-memory --global-base) merged into a
    /// guest: one module, one memory, SQL over the in-module wire, guest bytes
    /// below the Postgres base untouched.
    #[test]
    fn own_postgres_runs_in_guest_memory() {
        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../.toolchain");
        let Ok(pg) = std::fs::read(root.join(POSTGRES_OWN_WASM)) else {
            eprintln!("skip: {POSTGRES_OWN_WASM} (addons/postgres/build-pglite.sh)");
            return;
        };
        let prefix = root.join(POSTGRES_OWN_PREFIX);
        if !prefix.join("share/postgresql").is_dir() {
            eprintln!("skip: own pglite prefix");
            return;
        }
        assert!(postgres_is_placed(&pg), "pglite.wasi is not placed above {PG_MIN_BASE}");
        assert!(placed_end(&pg).unwrap() > PG_MIN_BASE);

        // Guest owns [0, PG_MIN_BASE): a sentinel at 1 MiB and its I/O at 64 KiB+.
        let guest = wat::parse_str(
            r#"
            (module
              (import "lacho_host" "postgres_wire"
                (func $pg (param i32 i32 i32 i32 i32 i32) (result i32)))
              (memory (export "memory") 2)
              (data (i32.const 0x100000) "LACHO-GUEST-SENTINEL")
              (func (export "pg") (param $in i32) (param $len i32) (param $cap i32) (result i32)
                (call $pg (i32.const 7) (local.get $in) (local.get $len)
                  (i32.const 0x20000) (local.get $cap) (i32.const 0x1f000))))
            "#,
        )
        .expect("wat");
        let merged = merge_postgres(&guest, &pg).expect("merge");
        assert!(!imports_named(&merged, "postgres_wire"));
        assert!(has_merged_engine(&merged, "lacho_postgres_wire"));
        let mut memories = 0;
        for payload in wasmparser::Parser::new(0).parse_all(&merged) {
            if let Ok(wasmparser::Payload::MemorySection(section)) = payload {
                memories += section.count();
            }
        }
        assert_eq!(memories, 1);

        // Production engine config (pooling, GC heaps for wasm exceptions).
        let engine = crate::build_engine(2).expect("engine");
        let module = WtModule::from_binary(&engine, &merged).expect("validate merged");
        let dir = std::env::temp_dir().join(format!("lacho-pg-own-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        crate::addons::pglite::prepare_data_dir(&dir, Some(&prefix)).expect("prepare");
        let mut builder = WasiCtxBuilder::new();
        builder.inherit_stderr();
        builder.args(&["guest"]).env("APP_ONLY", "1");
        crate::addons::pglite::apply_mounts(&mut builder, &dir).expect("mounts");
        let mut linker = Linker::<State>::new(&engine);
        p1::add_to_linker_sync(&mut linker, |state| &mut state.wasi).unwrap();
        link_yield(&mut linker);
        crate::addons::pglite::add_own_wasi_to_linker(&mut linker).unwrap();
        link_lone_engine(&mut linker);
        let mut store = Store::new(&engine, State { wasi: builder.build_p1() });
        // Production engine has epoch interruption; give the test a deadline.
        store.set_epoch_deadline(u64::MAX / 4);
        let instance = linker.instantiate(&mut store, &module).expect("instantiate");
        crate::addons::pglite::open_prefixed(&mut store, &instance, &dir, false, PG_EXPORT_PREFIX, None)
            .expect("own postgres boots inside the guest module");
        {
            // Nothing outside the engine band may change while Postgres boots:
            // the guest region holds only its sentinel.
            let memory = instance.get_memory(&mut store, "memory").unwrap();
            let data = memory.data(&store);
            let band = ENGINE_BAND as usize;
            let mut dirty = Vec::new();
            let mut i = 0;
            while i < band.min(data.len()) {
                if data[i] != 0 && !(0x100000..0x100000 + 20).contains(&i) {
                    let start = i;
                    while i < band && data[i] != 0 {
                        i += 1;
                    }
                    dirty.push((start, i - start));
                    if dirty.len() > 20 {
                        break;
                    }
                }
                i += 1;
            }
            assert!(dirty.is_empty(), "postgres boot wrote below the engine band: {:x?}", dirty);
        }

        let memory = instance.get_memory(&mut store, "memory").unwrap();
        let call = instance
            .get_typed_func::<(i32, i32, i32), i32>(&mut store, "pg")
            .unwrap();
        let wire = |store: &mut Store<State>, msg: &[u8]| -> Vec<u8> {
            memory.write(&mut *store, 0x10000, msg).unwrap();
            let mut rc = call.call(&mut *store, (0x10000, msg.len() as i32, 16)).unwrap();
            let mut n = [0u8; 4];
            memory.read(&*store, 0x1f000, &mut n).unwrap();
            if rc == 2 {
                // too small: same request, bigger buffer, no second execution
                rc = call.call(&mut *store, (0x10000, msg.len() as i32, 0x40000)).unwrap();
                memory.read(&*store, 0x1f000, &mut n).unwrap();
            }
            assert_eq!(rc, 0, "wire rc");
            let mut reply = vec![0u8; u32::from_le_bytes(n) as usize];
            memory.read(&*store, 0x20000, &mut reply).unwrap();
            reply
        };
        let mut startup = Vec::new();
        let body = b"\x00\x03\x00\x00user\x00postgres\x00database\x00template1\x00\x00";
        startup.extend_from_slice(&((body.len() + 4) as u32).to_be_bytes());
        startup.extend_from_slice(body);
        let mut hello = wire(&mut store, &startup);
        if hello.first() == Some(&b'R') && hello.get(5..9) == Some(&[0, 0, 0, 5]) {
            // AuthenticationMD5Password: md5(md5(password + user) + salt).
            use md5::{Digest, Md5};
            let hex = |b: &[u8]| b.iter().map(|x| format!("{x:02x}")).collect::<String>();
            let inner = hex(&Md5::digest(b"passwordpostgres"));
            let mut outer = inner.into_bytes();
            outer.extend_from_slice(&hello[9..13]);
            let pass = format!("md5{}\0", hex(&Md5::digest(&outer)));
            let mut msg = vec![b'p'];
            msg.extend_from_slice(&((pass.len() + 4) as u32).to_be_bytes());
            msg.extend_from_slice(pass.as_bytes());
            hello = wire(&mut store, &msg);
        }
        assert!(hello.contains(&b'Z'), "no ReadyForQuery after startup: {hello:?}");
        let sql = b"SELECT 41 + 1 AS answer\x00";
        let mut q = vec![b'Q'];
        q.extend_from_slice(&((sql.len() + 4) as u32).to_be_bytes());
        q.extend_from_slice(sql);
        let reply = wire(&mut store, &q);
        let text = String::from_utf8_lossy(&reply);
        assert!(text.contains("answer") && text.contains("42"), "reply: {text:?}");

        // An ERROR unwinds inside Postgres (wasm sjlj): ErrorResponse, then
        // ReadyForQuery, and the same module keeps serving.
        let query = |sql: &str| {
            let mut q = vec![b'Q'];
            q.extend_from_slice(&((sql.len() + 5) as u32).to_be_bytes());
            q.extend_from_slice(sql.as_bytes());
            q.push(0);
            q
        };
        for _ in 0..3 {
            let err = wire(&mut store, &query("SELECT 1/0"));
            assert_eq!(err.first(), Some(&b'E'), "expected ErrorResponse: {:?}", String::from_utf8_lossy(&err));
            assert!(String::from_utf8_lossy(&err).contains("division by zero"));
            assert!(err.contains(&b'Z'), "no ReadyForQuery after error");
        }
        let after = wire(&mut store, &query("CREATE TABLE t (id int primary key); INSERT INTO t VALUES (1)"));
        assert!(!after.starts_with(b"E"), "{:?}", String::from_utf8_lossy(&after));
        let dup = wire(&mut store, &query("INSERT INTO t VALUES (1)"));
        assert!(String::from_utf8_lossy(&dup).contains("duplicate key"), "{:?}", String::from_utf8_lossy(&dup));
        let rows = wire(&mut store, &query("SELECT count(*) AS n FROM t"));
        assert!(String::from_utf8_lossy(&rows).contains('1'), "{:?}", String::from_utf8_lossy(&rows));

        let mut sentinel = [0u8; 20];
        memory.read(&store, 0x100000, &mut sentinel).unwrap();
        assert_eq!(&sentinel, b"LACHO-GUEST-SENTINEL", "postgres wrote into guest memory");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Folding data segments (for Go's 100k-segment guests) keeps the exact
    /// initial memory image.
    #[test]
    fn coalesced_data_loads_the_same_memory() {
        let mut wat = String::from("(module (memory (export \"memory\") 1)");
        for i in 0..200u32 {
            let at = i * 37 + (i % 7) * 300;
            wat.push_str(&format!(" (data (i32.const {at}) \"seg{i:03}\")"));
        }
        wat.push_str(" (data (i32.const 20000) \"far away\")");
        wat.push_str(" (data (i32.const 40) \"OVERRIDE\"))");
        let original = wat::parse_str(&wat).unwrap();
        let folded = coalesce_data(&original, 3).unwrap();
        let count = |w: &[u8]| {
            wasmparser::Parser::new(0)
                .parse_all(w)
                .flatten()
                .find_map(|p| match p {
                    wasmparser::Payload::DataSection(s) => Some(s.count()),
                    _ => None,
                })
                .unwrap()
        };
        assert!(count(&folded) <= 3, "{}", count(&folded));
        let image = |w: &[u8]| {
            let engine = Engine::default();
            let module = WtModule::from_binary(&engine, w).unwrap();
            let mut store = Store::new(&engine, ());
            let inst = wasmtime::Instance::new(&mut store, &module, &[]).unwrap();
            let mem = inst.get_memory(&mut store, "memory").unwrap();
            mem.data(&store).to_vec()
        };
        assert!(image(&original) == image(&folded), "memory image changed");
    }

    /// Snapshot exports find Go's resume entry by name: names must survive.
    #[test]
    fn merge_keeps_function_names() {
        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../.toolchain");
        let Ok(valkey) = std::fs::read(root.join("lacho-valkey.placed.wasm")) else {
            eprintln!("skip: placed valkey");
            return;
        };
        let guest = wat::parse_str(
            r#"
            (module
              (import "lacho_host" "valkey_wire"
                (func $vk (param i32 i32 i32 i32 i32 i32) (result i32)))
              (memory (export "memory") 1)
              (func $runtime.lachoResume (export "x") (result i32) i32.const 0))
            "#,
        )
        .unwrap();
        let merged = merge_valkey(&guest, &valkey).unwrap();
        let names = function_names(&merged).unwrap();
        assert!(names.iter().any(|(_, n)| n == "runtime.lachoResume"), "guest name lost");
    }

    /// One wasm, many threads: the app and Postgres are one merged module on
    /// one shared memory. Thread A runs the app; thread B runs Postgres from
    /// the same module. A long query on B does not stop A.
    #[test]
    fn one_module_runs_app_and_postgres_on_two_threads() {
        use std::collections::HashMap;
        use std::sync::{mpsc, Arc, Mutex};
        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../.toolchain");
        let Ok(pg) = std::fs::read(root.join(POSTGRES_OWN_WASM)) else {
            eprintln!("skip: {POSTGRES_OWN_WASM}");
            return;
        };
        let prefix = root.join(POSTGRES_OWN_PREFIX);
        // The app: calls postgres_wire (a host call that goes to thread B),
        // and a `fast` route that never touches the database.
        let guest = wat::parse_str(
            r#"
            (module
              (import "lacho_host" "postgres_wire"
                (func $pg (param i32 i32 i32 i32 i32 i32) (result i32)))
              (memory (export "memory") 2)
              (global $hits (mut i32) (i32.const 0))
              (func (export "pg") (param $id i32) (param $in i32) (param $len i32) (param $out i32) (param $cap i32) (param $n i32) (result i32)
                (call $pg (local.get $id) (local.get $in) (local.get $len) (local.get $out) (local.get $cap) (local.get $n)))
              (func (export "fast") (result i32)
                (global.set $hits (i32.add (global.get $hits) (i32.const 1)))
                (global.get $hits)))
            "#,
        )
        .unwrap();
        let own = rename_imports(&pg, "wasi_snapshot_preview1", PG_OWN_WASI, PG_WASI_MODULE).unwrap();
        // Keep the guest's postgres_wire import: the call crosses threads.
        let merged = merge_into_with(&guest, &own, "__no_such_import__", "lacho_postgres_wire", Some(PG_EXPORT_PREFIX))
            .expect("merge");
        let threaded = thread_ready(&merged).expect("thread_ready");
        let engine = crate::build_engine(4).unwrap();
        let module = WtModule::from_binary(&engine, &threaded).expect("validate threaded module");
        let min = import_min_pages(&threaded).unwrap();
        let memory = wasmtime::SharedMemory::new(&engine, wasmtime::MemoryType::shared(min as u32, SHARED_MAX_PAGES as u32)).unwrap();
        let dir = std::env::temp_dir().join(format!("lacho-threads-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        crate::addons::pglite::prepare_data_dir(&dir, prefix.is_dir().then_some(prefix.as_path())).unwrap();

        // Wire calls: thread A submits, thread B runs them, A polls.
        #[derive(Clone, Copy)]
        enum Job { Running, Done(i32) }
        type Jobs = Arc<Mutex<HashMap<i32, Job>>>;
        let jobs: Jobs = Arc::default();
        let (tx, rx) = mpsc::channel::<[i32; 6]>();

        let linker_for = |postgres_wire: Option<(Jobs, mpsc::Sender<[i32; 6]>)>| {
            let mut linker = Linker::<State>::new(&engine);
            p1::add_to_linker_sync(&mut linker, |s| &mut s.wasi).unwrap();
            crate::addons::pglite::add_own_wasi_to_linker(&mut linker).unwrap();
            link_lone_engine(&mut linker);
            match postgres_wire {
                Some((jobs, tx)) => {
                    linker
                        .func_wrap("lacho_host", "postgres_wire", move |id: i32, a: i32, b: i32, c: i32, d: i32, e: i32| -> i32 {
                            let mut jobs = jobs.lock().unwrap();
                            match jobs.get(&id).copied() {
                                Some(Job::Done(rc)) => {
                                    jobs.remove(&id);
                                    rc
                                }
                                Some(Job::Running) => 3,
                                None => {
                                    jobs.insert(id, Job::Running);
                                    tx.send([id, a, b, c, d, e]).unwrap();
                                    3
                                }
                            }
                        })
                        .unwrap();
                }
                None => {
                    linker
                        .func_wrap("lacho_host", "postgres_wire", |_: i32, _: i32, _: i32, _: i32, _: i32, _: i32| -> i32 { -1 })
                        .unwrap();
                }
            }
            linker
        };

        // Thread A: the app. Writes the data segments and runs start code once.
        let mut store_a = Store::new(&engine, State { wasi: WasiCtxBuilder::new().build_p1() });
        store_a.set_epoch_deadline(u64::MAX / 4);
        let mut linker_a = linker_for(Some((jobs.clone(), tx)));
        linker_a.define(&store_a, "env", "memory", memory.clone()).unwrap();
        let a = linker_a.instantiate(&mut store_a, &module).expect("thread A");
        a.get_typed_func::<(), ()>(&mut store_a, "__lacho_init_memory").unwrap().call(&mut store_a, ()).unwrap();

        // Thread B: Postgres, from the same module, on the same memory.
        let (engine_b, module_b, memory_b, dir_b, jobs_b) = (engine.clone(), module.clone(), memory.clone(), dir.clone(), jobs.clone());
        let linker_b = linker_for(None);
        let (ready_tx, ready_rx) = mpsc::channel::<Result<(), String>>();
        let worker = std::thread::spawn(move || {
            let mut b_wasi = WasiCtxBuilder::new();
            b_wasi.inherit_stderr();
            crate::addons::pglite::apply_mounts(&mut b_wasi, &dir_b).unwrap();
            let mut store_b = Store::new(&engine_b, State { wasi: b_wasi.build_p1() });
            store_b.set_epoch_deadline(u64::MAX / 4);
            let mut linker_b = linker_b;
            linker_b.define(&store_b, "env", "memory", memory_b).unwrap();
            let b = linker_b.instantiate(&mut store_b, &module_b).expect("thread B");
            // Postgres's constructors run on its own thread.
            b.get_typed_func::<(), ()>(&mut store_b, "pg:__lacho_start").expect("pg start export").call(&mut store_b, ()).unwrap();
            let opened = crate::addons::pglite::open_prefixed(&mut store_b, &b, &dir_b, false, PG_EXPORT_PREFIX, None)
                .map_err(|e| format!("{e:#}"));
            // The engine path production uses (file transport), then CHECKPOINT.
            let opened = opened.and_then(|()| {
                let pgdata = dir_b.join("pglite").join("base");
                let abi = crate::addons::pglite::abi_of(&mut store_b, &b, &pgdata, PG_EXPORT_PREFIX, 0).ok_or("abi")?;
                for sql in ["CREATE TABLE IF NOT EXISTS f (id int)", "INSERT INTO f VALUES (1)", "CHECKPOINT"] {
                    let req = lacho_addon_protocol::encode_call(&lacho_addon_protocol::Call {
                        method: "sql".into(),
                        args: lacho_addon_protocol::Value::Map(vec![("sql".into(), lacho_addon_protocol::Value::Text(sql.as_bytes().to_vec()))]),
                    })
                    .unwrap();
                    let reply = crate::addons::pglite::handle_call(&mut store_b, &abi, &req).map_err(|e| format!("{sql}: {e:#}"))?;
                    let text = String::from_utf8_lossy(&reply).into_owned();
                    if text.contains("PANIC") || text.contains("ERROR") {
                        return Err(format!("{sql}: {text}"));
                    }
                }
                Ok(())
            });
            let failed = opened.is_err();
            ready_tx.send(opened).unwrap();
            if failed {
                return;
            }
            let wire = b
                .get_typed_func::<(i32, i32, i32, i32, i32, i32), i32>(&mut store_b, "pg:lacho_postgres_wire")
                .unwrap();
            for [id, i, l, o, c, n] in rx {
                let rc = wire.call(&mut store_b, (id, i, l, o, c, n)).unwrap();
                jobs_b.lock().unwrap().insert(id, Job::Done(rc));
            }
        });
        ready_rx.recv().unwrap().expect("postgres boots on thread B");

        let put = |at: usize, bytes: &[u8]| unsafe {
            std::ptr::copy_nonoverlapping(bytes.as_ptr(), (memory.data().as_ptr() as *mut u8).add(at), bytes.len());
        };
        let get = |at: usize, len: usize| -> Vec<u8> {
            let mut v = vec![0u8; len];
            unsafe { std::ptr::copy_nonoverlapping((memory.data().as_ptr() as *const u8).add(at), v.as_mut_ptr(), len) };
            v
        };
        let pg_call = a.get_typed_func::<(i32, i32, i32, i32, i32, i32), i32>(&mut store_a, "pg").unwrap();
        let fast = a.get_typed_func::<(), i32>(&mut store_a, "fast").unwrap();
        let mut next_id = 0;
        // Submit a wire message from A; returns its id (replies land at 0x20000).
        let mut submit = |store: &mut Store<State>, msg: &[u8]| -> i32 {
            next_id += 1;
            put(0x10000, msg);
            let rc = pg_call.call(&mut *store, (next_id, 0x10000, msg.len() as i32, 0x20000, 0x40000, 0x1f000)).unwrap();
            assert_eq!(rc, 3, "the call goes to thread B");
            next_id
        };
        let finish = |store: &mut Store<State>, id: i32, msg: &[u8]| -> Vec<u8> {
            loop {
                let rc = pg_call.call(&mut *store, (id, 0x10000, msg.len() as i32, 0x20000, 0x40000, 0x1f000)).unwrap();
                if rc != 3 {
                    assert_eq!(rc, 0);
                    let n = u32::from_le_bytes(get(0x1f000, 4).try_into().unwrap()) as usize;
                    return get(0x20000, n);
                }
                std::thread::sleep(std::time::Duration::from_millis(1));
            }
        };
        let query = |sql: &str| {
            let mut q = vec![b'Q'];
            q.extend_from_slice(&((sql.len() + 5) as u32).to_be_bytes());
            q.extend_from_slice(sql.as_bytes());
            q.push(0);
            q
        };
        // What an idle dump runs first.
        let cp = query("CREATE TABLE IF NOT EXISTS t (id int); INSERT INTO t VALUES (1); CHECKPOINT");
        let id = submit(&mut store_a, &cp);
        let reply = finish(&mut store_a, id, &cp);
        assert!(!String::from_utf8_lossy(&reply).contains("PANIC") && reply.first() != Some(&b'E'), "{:?}", String::from_utf8_lossy(&reply));
        let sq = query("SELECT 41 + 1 AS answer");
        let id = submit(&mut store_a, &sq);
        let reply = finish(&mut store_a, id, &sq);
        assert!(String::from_utf8_lossy(&reply).contains("42"), "{:?}", String::from_utf8_lossy(&reply));

        // A slow query on thread B. Thread A keeps answering meanwhile.
        let slow = query("SELECT count(*) FROM generate_series(1, 20000000)");
        let started = std::time::Instant::now();
        let id = submit(&mut store_a, &slow);
        let mut served = 0;
        let mut worst = std::time::Duration::ZERO;
        while matches!(jobs.lock().unwrap().get(&id), Some(Job::Running)) {
            let t = std::time::Instant::now();
            served = fast.call(&mut store_a, ()).unwrap();
            worst = worst.max(t.elapsed());
        }
        let slow_took = started.elapsed();
        let reply = finish(&mut store_a, id, &slow);
        assert!(String::from_utf8_lossy(&reply).contains("20000000"), "{:?}", String::from_utf8_lossy(&reply));
        eprintln!("slow query {slow_took:?} on thread B; thread A answered {served} calls meanwhile, worst {worst:?}");
        assert!(slow_took > std::time::Duration::from_millis(200), "query was not slow enough to prove anything ({slow_took:?})");
        assert!(served > 1000, "thread A was blocked: only {served} calls during the query");
        // Blocked would mean one gap as long as the query. Scheduling noise
        // on a loaded machine is far below that.
        assert!(worst < slow_took / 10, "a call on thread A waited {worst:?} during a {slow_took:?} query");
        drop(pg_call);
        drop(store_a);
        drop(linker_a);
        let _ = worker;
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A guest's defined memory and an engine's imported one both become the
    /// app's shared `env.memory` import and validate.
    #[test]
    fn share_memory_turns_memories_into_one_shared_import() {
        let guest = wat::parse_str(
            r#"(module (import "x" "f" (func)) (memory (export "memory") 3) (data (i32.const 16) "hi")
               (func (export "_start")))"#,
        )
        .unwrap();
        let engine_wasm = wat::parse_str(r#"(module (import "env" "memory" (memory 2)) (func (export "f")))"#).unwrap();
        let no_imports = wat::parse_str(r#"(module (memory (export "memory") 1) (func (export "g")))"#).unwrap();
        let engine = crate::build_engine(2).unwrap();
        for (w, min) in [(&guest, 3), (&engine_wasm, 2), (&no_imports, 1)] {
            let shared = share_memory(w).unwrap();
            assert_eq!(import_min_pages(&shared), Some(min));
            let m = WtModule::from_binary(&engine, &shared).expect("validate shared");
            let ty = m
                .imports()
                .find(|i| i.module() == "env" && i.name() == "memory")
                .unwrap()
                .ty()
                .unwrap_memory()
                .clone();
            assert!(ty.is_shared());
        }
    }

    /// The shared-memory model: a guest (async store) and an engine (sync
    /// store, another OS thread) import one SharedMemory and see each other's
    /// writes while both run.
    #[test]
    fn guest_and_engine_threads_share_one_memory() {
        let engine = crate::build_engine(2).expect("engine");
        let mem = wasmtime::SharedMemory::new(&engine, wasmtime::MemoryType::shared(2, 1024)).unwrap();
        let wat = r#"
            (module
              (import "env" "memory" (memory 2 1024 shared))
              (func (export "put") (param i32 i32) (i32.atomic.store (local.get 0) (local.get 1)))
              (func (export "get") (param i32) (result i32) (i32.atomic.load (local.get 0)))
              (func (export "grow") (param i32) (result i32) (memory.grow (local.get 0))))
        "#;
        let module = WtModule::new(&engine, wat).unwrap();
        // Engine thread: sync store, writes 7 at 0x100 and grows memory.
        let (e2, m2, mem2) = (engine.clone(), module.clone(), mem.clone());
        let engine_thread = std::thread::spawn(move || {
            let mut store = Store::new(&e2, ());
            store.set_epoch_deadline(u64::MAX / 4);
            let inst = wasmtime::Instance::new(&mut store, &m2, &[mem2.into()]).unwrap();
            inst.get_typed_func::<(i32, i32), ()>(&mut store, "put").unwrap().call(&mut store, (0x100, 7)).unwrap();
            inst.get_typed_func::<i32, i32>(&mut store, "grow").unwrap().call(&mut store, 3).unwrap()
        });
        let old = engine_thread.join().unwrap();
        assert_eq!(old, 2);
        // Guest: async store on a tokio runtime, sees the engine's write and size.
        let rt = tokio::runtime::Builder::new_current_thread().build().unwrap();
        rt.block_on(async {
            let mut store = Store::new(&engine, ());
            store.set_epoch_deadline(u64::MAX / 4);
            let inst = wasmtime::Instance::new_async(&mut store, &module, &[mem.clone().into()]).await.unwrap();
            let got = inst.get_typed_func::<i32, i32>(&mut store, "get").unwrap().call_async(&mut store, 0x100).await.unwrap();
            assert_eq!(got, 7);
        });
        assert_eq!(mem.size(), 5);
    }
}
