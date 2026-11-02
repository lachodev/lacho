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
            _ => {}
        }
    }
    Ok(out)
}

fn identity(n: u32, shift: u32) -> Vec<u32> {
    (0..n).map(|i| i + shift).collect()
}

/// One module. The addon's export satisfies `lacho_host.{host_import}`.
pub fn merge_into(
    guest: &[u8],
    addon: &[u8],
    host_import: &str,
    export_name: &str,
) -> Result<Vec<u8>> {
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

    let mut maps = Maps {
        guest_side: true,
        func: [g_func, s_func],
        global: [g_global, s_global],
        ty: [g_ty, s_ty],
        table: [g_table, s_table],
        memory: [g_memory, s_memory],
        data: [g_data, s_data],
        elem: [g_elem, s_elem],
    };

    let mut types = TypeSection::new();
    let mut funcs = FunctionSection::new();
    let mut tables = TableSection::new();
    let mut globals = GlobalSection::new();
    let mut exports = ExportSection::new();
    let mut elements = ElementSection::new();
    let mut code = CodeSection::new();
    let mut data = DataSection::new();

    encode_side(&mut maps, true, guest, &mut types, &mut tables, &mut globals, &mut elements, &mut code, &mut data, &mut exports, true)?;
    encode_side(&mut maps, false, addon, &mut types, &mut tables, &mut globals, &mut elements, &mut code, &mut data, &mut exports, false)?;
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

    let mut module = Module::new();
    module.section(&types);
    module.section(&imports);
    module.section(&funcs);
    if g.defined_tables + s.defined_tables + g.table_imports + s.table_imports > 0 {
        module.section(&tables);
    }
    module.section(&memories);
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
    Ok(module.finish())
}

pub fn merge_sqlite(guest: &[u8], sqlite: &[u8]) -> Result<Vec<u8>> {
    merge_into(guest, sqlite, "sqlite_exec", "lacho_sqlite_query")
}

pub fn merge_valkey(guest: &[u8], valkey: &[u8]) -> Result<Vec<u8>> {
    merge_into(guest, valkey, "valkey_wire", "lacho_valkey_wire")
}

pub fn merge_postgres(guest: &[u8], postgres: &[u8]) -> Result<Vec<u8>> {
    merge_into(guest, postgres, "postgres_wire", "lacho_postgres_wire")
}

/// Bytes before Postgres data / CMA buffer in the stock pglite wasm.
const PG_DATA_BASE: u64 = 2 * 1024 * 1024;
const PG_BUFFER_SIZE: u64 = 2 * 1024 * 1024;

/// Default gap so Postgres sits above a guest + placed SQLite + Valkey.
pub const POSTGRES_PLACE_DELTA: u64 = 8 * 1024 * 1024;

/// Import memory, slide data/stack above `delta`, keep the 2MB CMA size, move
/// the buffer to `1 + delta`. Appends `lacho_postgres_wire` (CMA, no host hop).
pub fn place_postgres(wasm: &[u8], delta: u64) -> Result<Vec<u8>> {
    let imported = import_defined_memory(wasm, "env")?;
    let old_min = memory_min_pages(&imported)?.unwrap_or(78);
    let hi = old_min * PAGE;
    let slid = slide_placed(&imported, delta, PG_DATA_BASE, hi)?;
    let fixed = patch_postgres_buffer(&slid, delta)?;
    append_postgres_wire(&fixed, delta)
}

fn memory_min_pages(wasm: &[u8]) -> Result<Option<u64>> {
    for payload in Parser::new(0).parse_all(wasm) {
        match payload? {
            Payload::MemorySection(section) => {
                for memory in section {
                    return Ok(Some(memory?.initial));
                }
            }
            Payload::ImportSection(imports) => {
                for group in imports {
                    for item in group?.into_iter() {
                        let (_, import) = item?;
                        if let TypeRef::Memory(memory) = import.ty {
                            return Ok(Some(memory.initial));
                        }
                    }
                }
            }
            _ => {}
        }
    }
    Ok(None)
}

/// Turn a defined memory into `module.memory` import. Indices stay put.
pub fn import_defined_memory(wasm: &[u8], module: &str) -> Result<Vec<u8>> {
    let mut defined: Option<wasmparser::MemoryType> = None;
    for payload in Parser::new(0).parse_all(wasm) {
        let Payload::MemorySection(memories) = payload? else {
            continue;
        };
        for memory in memories {
            if defined.is_some() {
                bail!("more than one memory");
            }
            defined = Some(memory?);
        }
    }
    let Some(defined) = defined else {
        return Ok(wasm.to_vec());
    };

    let mut imports = ImportSection::new();
    let mut saw_import = false;
    for payload in Parser::new(0).parse_all(wasm) {
        let Payload::ImportSection(section) = payload? else {
            continue;
        };
        saw_import = true;
        for group in section {
            for item in group?.into_iter() {
                let (_, import) = item?;
                let ty = match import.ty {
                    TypeRef::Func(idx) | TypeRef::FuncExact(idx) => {
                        wasm_encoder::EntityType::Function(idx)
                    }
                    TypeRef::Memory(memory) => wasm_encoder::EntityType::Memory(MemoryType {
                        minimum: memory.initial,
                        maximum: memory.maximum,
                        memory64: memory.memory64,
                        shared: memory.shared,
                        page_size_log2: memory.page_size_log2,
                    }),
                    TypeRef::Global(g) => wasm_encoder::EntityType::Global(
                        wasm_encoder::reencode::utils::global_type(
                            &mut Identity,
                            g,
                        )
                        .map_err(|e| anyhow!("{e}"))?,
                    ),
                    TypeRef::Table(t) => wasm_encoder::EntityType::Table(
                        wasm_encoder::reencode::utils::table_type(&mut Identity, t)
                            .map_err(|e| anyhow!("{e}"))?,
                    ),
                    TypeRef::Tag(_) => bail!("tag imports"),
                };
                imports.import(import.module, import.name, ty);
            }
        }
    }
    if !saw_import {
        bail!("module has no import section");
    }
    imports.import(
        module,
        "memory",
        wasm_encoder::EntityType::Memory(MemoryType {
            minimum: defined.initial,
            maximum: defined.maximum,
            memory64: defined.memory64,
            shared: defined.shared,
            page_size_log2: defined.page_size_log2,
        }),
    );

    let mut out = Module::new();
    for payload in Parser::new(0).parse_all(wasm) {
        let payload = payload?;
        let Some((id, range)) = payload.as_section() else {
            continue;
        };
        if id == 5 {
            continue;
        }
        if id == 2 {
            out.section(&imports);
            continue;
        }
        let range = range.start as usize..range.end as usize;
        out.section(&wasm_encoder::RawSection {
            id,
            data: &wasm[range],
        });
    }
    Ok(out.finish())
}

struct Identity;
impl Reencode for Identity {
    type Error = String;
}

/// After a slide of `[PG_DATA_BASE, hi)`, restore CMA size and move base to `1+delta`.
fn patch_postgres_buffer(wasm: &[u8], delta: u64) -> Result<Vec<u8>> {
    let size_idx = export_func(wasm, "get_buffer_size")?
        .ok_or_else(|| anyhow!("get_buffer_size"))?;
    let addr_idx = export_func(wasm, "get_buffer_addr")?
        .ok_or_else(|| anyhow!("get_buffer_addr"))?;
    let import_funcs = count_func_imports(wasm)?;
    let mut bodies = function_bodies(wasm)?;
    let size_local = (size_idx - import_funcs) as usize;
    let addr_local = (addr_idx - import_funcs) as usize;
    // Stock bodies use a frame + call; replace with straight-line CMA math so the
    // base can grow past a 1-byte LEB immediate.
    bodies[size_local] = encode_buffer_size_body();
    bodies[addr_local] = encode_buffer_addr_body(size_idx, delta)?;
    replace_code_section(wasm, &bodies)
}

fn encode_buffer_size_body() -> Vec<u8> {
    let mut body = vec![0]; // no locals
    body.push(0x41);
    body.extend(sleb128(PG_BUFFER_SIZE as i32));
    body.push(0x0b);
    body
}

fn encode_buffer_addr_body(size_idx: u32, delta: u64) -> Result<Vec<u8>> {
    // (channel: i32) -> i32 = channel * size(channel) + (1 + delta)
    let mut body = vec![0];
    body.extend_from_slice(&[0x20, 0x00]); // local.get 0
    body.extend_from_slice(&[0x20, 0x00]); // local.get 0
    body.push(0x10); // call get_buffer_size
    write_uleb(&mut body, size_idx);
    body.push(0x6c); // i32.mul
    body.push(0x41);
    body.extend(sleb128((1 + delta) as i32));
    body.push(0x6a); // i32.add
    body.push(0x0b);
    Ok(body)
}

fn export_func(wasm: &[u8], name: &str) -> Result<Option<u32>> {
    for payload in Parser::new(0).parse_all(wasm) {
        let Payload::ExportSection(exports) = payload? else {
            continue;
        };
        for export in exports {
            let export = export?;
            if export.name == name && matches!(export.kind, wasmparser::ExternalKind::Func) {
                return Ok(Some(export.index));
            }
        }
    }
    Ok(None)
}

fn count_func_imports(wasm: &[u8]) -> Result<u32> {
    let mut n = 0u32;
    for payload in Parser::new(0).parse_all(wasm) {
        let Payload::ImportSection(imports) = payload? else {
            continue;
        };
        for group in imports {
            for item in group?.into_iter() {
                let (_, import) = item?;
                if matches!(import.ty, TypeRef::Func(_) | TypeRef::FuncExact(_)) {
                    n += 1;
                }
            }
        }
    }
    Ok(n)
}

fn function_bodies(wasm: &[u8]) -> Result<Vec<Vec<u8>>> {
    let mut out = Vec::new();
    for payload in Parser::new(0).parse_all(wasm) {
        let Payload::CodeSectionEntry(body) = payload? else {
            continue;
        };
        out.push(body.as_bytes().to_vec());
    }
    Ok(out)
}

fn rewrite_i32_const(body: &mut [u8], from: i32, to: i32) -> Result<()> {
    let from_b = sleb128(from);
    let to_b = sleb128(to);
    if from_b.len() != to_b.len() {
        bail!("const width {from} -> {to}");
    }
    let mut i = 0;
    let mut hits = 0;
    while i + 1 + from_b.len() <= body.len() {
        if body[i] == 0x41 && body[i + 1..i + 1 + from_b.len()] == *from_b {
            body[i + 1..i + 1 + to_b.len()].copy_from_slice(&to_b);
            hits += 1;
            i += 1 + to_b.len();
            continue;
        }
        i += 1;
    }
    if hits == 0 {
        bail!("i32.const {from} not found");
    }
    Ok(())
}

fn sleb128(mut value: i32) -> Vec<u8> {
    let mut out = Vec::new();
    loop {
        let mut byte = (value as u8) & 0x7f;
        value >>= 7;
        let done = (value == 0 && byte & 0x40 == 0) || (value == -1 && byte & 0x40 != 0);
        if !done {
            byte |= 0x80;
        }
        out.push(byte);
        if done {
            break;
        }
    }
    out
}

fn replace_code_section(wasm: &[u8], bodies: &[Vec<u8>]) -> Result<Vec<u8>> {
    let mut raw = Vec::new();
    write_uleb(&mut raw, bodies.len() as u32);
    for body in bodies {
        write_uleb(&mut raw, body.len() as u32);
        raw.extend_from_slice(body);
    }
    let mut out = Module::new();
    for payload in Parser::new(0).parse_all(wasm) {
        let payload = payload?;
        let Some((id, range)) = payload.as_section() else {
            continue;
        };
        let range = range.start as usize..range.end as usize;
        if id == 10 {
            out.section(&wasm_encoder::RawSection { id: 10, data: &raw });
            continue;
        }
        out.section(&wasm_encoder::RawSection {
            id,
            data: &wasm[range],
        });
    }
    Ok(out.finish())
}

fn write_uleb(out: &mut Vec<u8>, mut n: u32) {
    loop {
        let mut b = (n & 0x7f) as u8;
        n >>= 7;
        if n != 0 {
            b |= 0x80;
        }
        out.push(b);
        if n == 0 {
            break;
        }
    }
}

fn encode_valty(ty: wasmparser::ValType) -> Result<wasm_encoder::ValType> {
    Ok(match ty {
        wasmparser::ValType::I32 => wasm_encoder::ValType::I32,
        wasmparser::ValType::I64 => wasm_encoder::ValType::I64,
        wasmparser::ValType::F32 => wasm_encoder::ValType::F32,
        wasmparser::ValType::F64 => wasm_encoder::ValType::F64,
        wasmparser::ValType::V128 => wasm_encoder::ValType::V128,
        wasmparser::ValType::Ref(r) => wasm_encoder::ValType::Ref(
            wasm_encoder::reencode::utils::ref_type(&mut Identity, r).map_err(|e| anyhow!("{e}"))?,
        ),
    })
}

/// CMA wire export: copy request to `1+delta`, pump interactive_*, copy reply out.
fn append_postgres_wire(wasm: &[u8], delta: u64) -> Result<Vec<u8>> {
    let use_wire = export_func(wasm, "use_wire")?.ok_or_else(|| anyhow!("use_wire"))?;
    let write = export_func(wasm, "interactive_write")?
        .ok_or_else(|| anyhow!("interactive_write"))?;
    let one = export_func(wasm, "interactive_one")?.ok_or_else(|| anyhow!("interactive_one"))?;
    let read = export_func(wasm, "interactive_read")?
        .ok_or_else(|| anyhow!("interactive_read"))?;
    let import_funcs = count_func_imports(wasm)?;
    let defined = {
        let mut n = 0u32;
        for payload in Parser::new(0).parse_all(wasm) {
            if let Payload::FunctionSection(section) = payload? {
                n = section.count();
            }
        }
        n
    };
    let wire_index = import_funcs + defined;
    let buffer = (1 + delta) as i32;

    // (id, in, len, out, cap, n_out) -> i32
    let mut types = TypeSection::new();
    let mut type_count = 0u32;
    for payload in Parser::new(0).parse_all(wasm) {
        match payload? {
            Payload::TypeSection(section) => {
                type_count = section.count();
                for ty in section.into_iter_err_on_gc_types() {
                    let f = ty.map_err(|e| anyhow!("{e}"))?;
                    let params: Vec<_> = f
                        .params()
                        .iter()
                        .copied()
                        .map(encode_valty)
                        .collect::<Result<_>>()?;
                    let results: Vec<_> = f
                        .results()
                        .iter()
                        .copied()
                        .map(encode_valty)
                        .collect::<Result<_>>()?;
                    types.ty().function(params, results);
                }
            }
            _ => {}
        }
    }
    let wire_ty = type_count;
    types.ty().function(
        vec![
            wasm_encoder::ValType::I32,
            wasm_encoder::ValType::I32,
            wasm_encoder::ValType::I32,
            wasm_encoder::ValType::I32,
            wasm_encoder::ValType::I32,
            wasm_encoder::ValType::I32,
        ],
        vec![wasm_encoder::ValType::I32],
    );

    let mut funcs = FunctionSection::new();
    for payload in Parser::new(0).parse_all(wasm) {
        if let Payload::FunctionSection(section) = payload? {
            for ty in section {
                funcs.function(ty?);
            }
        }
    }
    funcs.function(wire_ty);

    // locals: 0=id 1=in 2=len 3=out 4=cap 5=n_out, then reply_len
    let mut wire = Function::new([(1, wasm_encoder::ValType::I32)]);
    // if len < 0 || out_cap < 0 || n_out < 0 → -1
    wire.instruction(&Instruction::LocalGet(2));
    wire.instruction(&Instruction::I32Const(0));
    wire.instruction(&Instruction::I32LtS);
    wire.instruction(&Instruction::LocalGet(4));
    wire.instruction(&Instruction::I32Const(0));
    wire.instruction(&Instruction::I32LtS);
    wire.instruction(&Instruction::I32Or);
    wire.instruction(&Instruction::LocalGet(5));
    wire.instruction(&Instruction::I32Const(0));
    wire.instruction(&Instruction::I32LtS);
    wire.instruction(&Instruction::I32Or);
    wire.instruction(&Instruction::If(wasm_encoder::BlockType::Empty));
    wire.instruction(&Instruction::I32Const(-1));
    wire.instruction(&Instruction::Return);
    wire.instruction(&Instruction::End);
    // use_wire(1)
    wire.instruction(&Instruction::I32Const(1));
    wire.instruction(&Instruction::Call(use_wire));
    // memory.copy(buffer, in, len)
    wire.instruction(&Instruction::I32Const(buffer));
    wire.instruction(&Instruction::LocalGet(1));
    wire.instruction(&Instruction::LocalGet(2));
    wire.instruction(&Instruction::MemoryCopy { src_mem: 0, dst_mem: 0 });
    // interactive_write(len)
    wire.instruction(&Instruction::LocalGet(2));
    wire.instruction(&Instruction::Call(write));
    // interactive_one()
    wire.instruction(&Instruction::Call(one));
    // reply_len = interactive_read()
    wire.instruction(&Instruction::Call(read));
    wire.instruction(&Instruction::LocalSet(6));
    // *n_out = reply_len
    wire.instruction(&Instruction::LocalGet(5));
    wire.instruction(&Instruction::LocalGet(6));
    wire.instruction(&Instruction::I32Store(wasm_encoder::MemArg {
        offset: 0,
        align: 2,
        memory_index: 0,
    }));
    // if reply_len > cap → 2
    wire.instruction(&Instruction::LocalGet(6));
    wire.instruction(&Instruction::LocalGet(4));
    wire.instruction(&Instruction::I32GtU);
    wire.instruction(&Instruction::If(wasm_encoder::BlockType::Empty));
    wire.instruction(&Instruction::I32Const(2));
    wire.instruction(&Instruction::Return);
    wire.instruction(&Instruction::End);
    // memory.copy(out, buffer+1+len, reply_len)
    wire.instruction(&Instruction::LocalGet(3));
    wire.instruction(&Instruction::I32Const(buffer));
    wire.instruction(&Instruction::I32Const(1));
    wire.instruction(&Instruction::I32Add);
    wire.instruction(&Instruction::LocalGet(2));
    wire.instruction(&Instruction::I32Add);
    wire.instruction(&Instruction::LocalGet(6));
    wire.instruction(&Instruction::MemoryCopy { src_mem: 0, dst_mem: 0 });
    wire.instruction(&Instruction::I32Const(0));
    wire.instruction(&Instruction::End);

    let mut code = CodeSection::new();
    for payload in Parser::new(0).parse_all(wasm) {
        if let Payload::CodeSectionEntry(body) = payload? {
            let mut locals = Vec::new();
            for local in body.get_locals_reader()? {
                let (count, ty) = local?;
                locals.push((count, encode_valty(ty)?));
            }
            let mut func = Function::new(locals);
            let mut ops = body.get_operators_reader()?;
            while !ops.eof() {
                let op = ops.read()?;
                let inst = wasm_encoder::reencode::utils::instruction(&mut Identity, op)
                    .map_err(|e| anyhow!("{e}"))?;
                func.instruction(&inst);
            }
            code.function(&func);
        }
    }
    code.function(&wire);

    let mut exports = ExportSection::new();
    for payload in Parser::new(0).parse_all(wasm) {
        if let Payload::ExportSection(section) = payload? {
            for export in section {
                let export = export?;
                let kind = match export.kind {
                    wasmparser::ExternalKind::Func | wasmparser::ExternalKind::FuncExact => {
                        wasm_encoder::ExportKind::Func
                    }
                    wasmparser::ExternalKind::Table => wasm_encoder::ExportKind::Table,
                    wasmparser::ExternalKind::Memory => wasm_encoder::ExportKind::Memory,
                    wasmparser::ExternalKind::Global => wasm_encoder::ExportKind::Global,
                    wasmparser::ExternalKind::Tag => bail!("tag export"),
                };
                exports.export(export.name, kind, export.index);
            }
        }
    }
    exports.export(
        "lacho_postgres_wire",
        wasm_encoder::ExportKind::Func,
        wire_index,
    );

    let mut out = Module::new();
    for payload in Parser::new(0).parse_all(wasm) {
        let payload = payload?;
        let Some((id, range)) = payload.as_section() else {
            continue;
        };
        let range = range.start as usize..range.end as usize;
        match id {
            1 => {
                out.section(&types);
            }
            3 => {
                out.section(&funcs);
            }
            7 => {
                out.section(&exports);
            }
            10 => {
                out.section(&code);
            }
            _ => {
                out.section(&wasm_encoder::RawSection {
                    id,
                    data: &wasm[range],
                });
            }
        }
    }
    Ok(out.finish())
}

/// Stitch placed addons into a guest. HTTP stays a host `exchange`.
pub fn stitch(
    guest: &[u8],
    sqlite: Option<&[u8]>,
    valkey: Option<&[u8]>,
    postgres: Option<&[u8]>,
) -> Result<Vec<u8>> {
    let mut out = guest.to_vec();
    let mut have_sql = false;
    let mut have_vk = false;
    let mut have_pg = false;
    if let Some(sql) = sqlite {
        if crate::link::imports_sqlite_exec(&out) {
            out = merge_sqlite(&out, sql)?;
            have_sql = true;
        }
    }
    if let Some(vk) = valkey {
        if imports_named(&out, "valkey_wire") {
            out = merge_valkey(&out, vk)?;
            have_vk = true;
        }
    }
    if let Some(pg) = postgres {
        if imports_named(&out, "postgres_wire") {
            out = merge_postgres(&out, pg)?;
            have_pg = true;
        }
    }
    let end = guest_static_end(&out)?;
    // Addon region ends after the highest placed engine. Valkey sits at 4MiB with
    // ~81 pages; Postgres (when present) starts at 8MiB. Patch Go's heap base.
    let addon_end = if have_pg {
        POSTGRES_PLACE_DELTA + PG_DATA_BASE + PG_BUFFER_SIZE
    } else if have_vk {
        6 * 1024 * 1024
    } else if have_sql {
        2 * 1024 * 1024
    } else {
        end
    };
    let _ = patch_addon_end(&mut out, addon_end.max(end));
    Ok(out)
}

/// Read placed addon wasms from a toolchain dir and stitch them into `guest`.
///
/// Postgres is not stitched yet: sliding its absolute addresses without a
/// reloc section corrupts dlmalloc. It stays a sibling instance until a
/// relocatable pglite build exists.
pub fn stitch_with_toolchain(guest: &[u8], toolchain: &std::path::Path) -> Result<Vec<u8>> {
    let sqlite = read_opt(toolchain.join("lacho-sqlite.placed.wasm"));
    let valkey = read_opt(toolchain.join("lacho-valkey.placed.wasm"));
    stitch(guest, sqlite.as_deref(), valkey.as_deref(), None)
}

fn read_opt(path: std::path::PathBuf) -> Option<Vec<u8>> {
    std::fs::read(path).ok()
}

/// True when this guest already contains a stitched engine export.
pub fn has_merged_engine(wasm: &[u8], export: &str) -> bool {
    export_func(wasm, export).ok().flatten().is_some()
}

/// Locate `.toolchain` next to the binary or via `LACHO_TOOLCHAIN`.
pub fn find_toolchain() -> Option<std::path::PathBuf> {
    if let Ok(path) = std::env::var("LACHO_TOOLCHAIN") {
        let path = std::path::PathBuf::from(path);
        if path.is_dir() {
            return Some(path);
        }
    }
    let exe = std::env::current_exe().ok()?;
    for dir in exe.ancestors().take(8) {
        let tc = dir.join(".toolchain");
        if tc.join("lacho-sqlite.placed.wasm").is_file()
            || tc.join("lacho-sqlite.wasm").is_file()
            || tc.join("lacho-postgres.wasm").is_file()
        {
            return Some(tc);
        }
    }
    None
}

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
    export_this: bool,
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
            Payload::ExportSection(section) if export_this => {
                for export in section {
                    let export = export?;
                    let kind = maps
                        .export_kind(export.kind)
                        .map_err(|e| anyhow::anyhow!("{e}"))?;
                    let index = maps
                        .external_index(export.kind, export.index)
                        .map_err(|e| anyhow::anyhow!("{e}"))?;
                    exports.export(export.name, kind, index);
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

/// Move a placed addon's absolute addresses up by `delta` bytes.
/// `lo..hi` is the addon's old address range (data, stack, and heap).
pub fn slide_placed(wasm: &[u8], delta: u64, lo: u64, hi: u64) -> Result<Vec<u8>> {
    let mut module = Module::new();
    let mut slide = Slide {
        delta: i32::try_from(delta).context("slide delta")?,
        lo: i32::try_from(lo).context("slide lo")?,
        hi: i32::try_from(hi).context("slide hi")?,
    };
    wasm_encoder::reencode::utils::parse_core_module(
        &mut slide,
        &mut module,
        wasmparser::Parser::new(0),
        wasm,
    )
        .map_err(|e| anyhow!("{e:?}"))?;
    Ok(module.finish())
}

struct Slide {
    delta: i32,
    lo: i32,
    hi: i32,
}

impl Reencode for Slide {
    type Error = String;

    fn instruction<'a>(
        &mut self,
        arg: wasmparser::Operator<'a>,
    ) -> Result<wasm_encoder::Instruction<'a>, ReError<String>> {
        let arg = match arg {
            wasmparser::Operator::I32Const { value } if value >= self.lo && value < self.hi => {
                wasmparser::Operator::I32Const {
                    value: value.wrapping_add(self.delta),
                }
            }
            other => other,
        };
        wasm_encoder::reencode::utils::instruction(self, arg)
    }

    fn memory_type(
        &mut self,
        memory_ty: wasmparser::MemoryType,
    ) -> Result<MemoryType, ReError<String>> {
        let mut ty = wasm_encoder::reencode::utils::memory_type(self, memory_ty);
        let pages = (self.delta as u64).div_ceil(PAGE);
        ty.minimum = ty.minimum.saturating_add(pages);
        if let Some(max) = ty.maximum.as_mut() {
            *max = (*max).max(ty.minimum);
        }
        Ok(ty)
    }

    fn parse_data(
        &mut self,
        data: &mut DataSection,
        datum: wasmparser::Data<'_>,
    ) -> Result<(), ReError<String>> {
        let mut bytes = datum.data.to_vec();
        let lo = self.lo as u32;
        let hi = self.hi as u32;
        let delta = self.delta as u32;
        let mut i = 0;
        while i + 4 <= bytes.len() {
            let value = u32::from_le_bytes(bytes[i..i + 4].try_into().unwrap());
            if value >= lo && value < hi {
                bytes[i..i + 4].copy_from_slice(&value.wrapping_add(delta).to_le_bytes());
            }
            i += 4;
        }
        match datum.kind {
            wasmparser::DataKind::Active {
                memory_index,
                offset_expr,
            } => {
                data.active(
                    self.memory_index(memory_index)?,
                    &self.const_expr(offset_expr)?,
                    bytes,
                );
            }
            wasmparser::DataKind::Passive => {
                data.passive(bytes);
            }
        }
        Ok(())
    }
}

/// Link the relocatable SQLite object so its data starts at `global_base`.
pub fn place_sqlite(wasm_ld: &std::path::Path, reloc: &[u8], global_base: u64) -> Result<Vec<u8>> {
    let dir = std::env::temp_dir().join(format!("lacho-place-{}", std::process::id()));
    std::fs::create_dir_all(&dir)?;
    let input = dir.join("sqlite.reloc.wasm");
    let output = dir.join("sqlite.placed.wasm");
    std::fs::write(&input, reloc)?;
    let status = std::process::Command::new(wasm_ld)
        .arg("--import-memory")
        .arg("--export-memory")
        .arg("--export-all")
        .arg("--no-entry")
        .arg("--allow-undefined")
        .arg(format!("--global-base={global_base}"))
        .arg("--stack-size=65536")
        .arg("-o")
        .arg(&output)
        .arg(&input)
        .status()
        .with_context(|| format!("run {}", wasm_ld.display()))?;
    if !status.success() {
        bail!("wasm-ld failed ({status})");
    }
    let bytes = std::fs::read(&output)?;
    let _ = std::fs::remove_dir_all(&dir);
    Ok(bytes)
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
        assert!(!crate::link::imports_sqlite_exec(&merged));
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
        assert!(!crate::link::imports_sqlite_exec(&merged));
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

    #[test]
    fn placed_postgres_buffer_moves_above_delta() {
        let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../.toolchain/lacho-postgres.wasm");
        let Ok(bytes) = std::fs::read(&path) else {
            eprintln!("skip: postgres wasm");
            return;
        };
        let placed = place_postgres(&bytes, POSTGRES_PLACE_DELTA).expect("place");
        std::fs::write(
            PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                .join("../../.toolchain/lacho-postgres.placed.wasm"),
            &placed,
        )
        .ok();
        let engine = Engine::default();
        let module = WtModule::from_binary(&engine, &placed).expect("validate placed postgres");
        assert!(module.get_export("lacho_postgres_wire").is_some());
        let dir = std::env::temp_dir().join(format!("lacho-pg-place-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let mut builder = WasiCtxBuilder::new();
        builder
            .preopened_dir(&dir, "/tmp", FsPerms::ReadWrite)
            .unwrap();
        let mut linker = Linker::<State>::new(&engine);
        p1::add_to_linker_sync(&mut linker, |state| &mut state.wasi).unwrap();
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
        let size = instance
            .get_typed_func::<(i32,), i32>(&mut store, "get_buffer_size")
            .unwrap()
            .call(&mut store, (0,))
            .unwrap();
        assert_eq!(size, PG_BUFFER_SIZE as i32);
        let addr = instance
            .get_typed_func::<(i32,), i32>(&mut store, "get_buffer_addr")
            .unwrap()
            .call(&mut store, (0,))
            .unwrap();
        assert_eq!(addr, (1 + POSTGRES_PLACE_DELTA) as i32);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn import_memory_postgres_still_boots() {
        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../.toolchain");
        let Ok(raw) = std::fs::read(root.join("lacho-postgres.wasm")) else {
            eprintln!("skip: postgres wasm");
            return;
        };
        let prefix = root.join("pglite-prefix");
        if !prefix.is_dir() {
            eprintln!("skip: pglite-prefix");
            return;
        }
        let imported = import_defined_memory(&raw, "env").expect("import");
        let engine = Engine::default();
        let module = WtModule::from_binary(&engine, &imported).expect("validate import");
        let dir = std::env::temp_dir().join(format!("lacho-pg-import-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        crate::addons::pglite::prepare_data_dir(&dir, Some(&prefix)).expect("prepare");
        let mut builder = WasiCtxBuilder::new();
        crate::addons::pglite::apply_wasi(&mut builder, &dir).expect("wasi");
        let mut linker = Linker::<State>::new(&engine);
        p1::add_to_linker_sync(&mut linker, |state| &mut state.wasi).unwrap();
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
        crate::addons::pglite::open(&mut store, &instance, &dir, false)
            .expect("import-memory postgres must boot; slide is what breaks it");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn one_wasm_merges_sqlite_and_valkey_for_deploy() {
        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../.toolchain");
        let Ok(sqlite) = std::fs::read(root.join("lacho-sqlite.placed.wasm")) else {
            eprintln!("skip: placed sqlite");
            return;
        };
        let Ok(valkey) = std::fs::read(root.join("lacho-valkey.placed.wasm")) else {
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
              (import "lacho_host" "postgres_wire"
                (func $pg (param i32 i32 i32 i32 i32 i32) (result i32)))
              (memory (export "memory") 1)
              (func (export "ok") (result i32)
                i32.const 0))
            "#,
        )
        .expect("wat");
        let merged = stitch_with_toolchain(
            &guest,
            &root,
        )
        .unwrap_or_else(|_| stitch(&guest, Some(&sqlite), Some(&valkey), None).expect("stitch"));
        assert!(!imports_named(&merged, "sqlite_exec"));
        assert!(!imports_named(&merged, "valkey_wire"));
        // Postgres stays a host import until a relocatable pglite exists.
        assert!(imports_named(&merged, "postgres_wire"));
        assert!(has_merged_engine(&merged, "lacho_sqlite_query"));
        assert!(has_merged_engine(&merged, "lacho_valkey_wire"));
        assert!(!has_merged_engine(&merged, "lacho_postgres_wire"));
        let mut memories = 0;
        for payload in wasmparser::Parser::new(0).parse_all(&merged) {
            if let Ok(wasmparser::Payload::MemorySection(section)) = payload {
                memories += section.count();
            }
        }
        assert_eq!(memories, 1);
        let engine = Engine::default();
        WtModule::from_binary(&engine, &merged).expect("validate stitched module");
    }
}
