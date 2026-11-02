//! Turn a guest's `lacho_host.sqlite_exec` import into a Wasm call.
//!
//! The guest heap becomes an imported memory so a glue module can see it.
//! Glue copies the SQL into the SQLite instance and calls `lacho_sqlite_query`.
//! The host is not on that path.

use anyhow::{bail, Result};
use wasm_encoder::{
    CodeSection, EntityType, Function, ImportSection, Instruction, MemArg, MemoryType, Module,
    RawSection, ValType,
};
use wasmparser::{Parser, Payload, TypeRef};

const GUEST_MEM: &str = "lacho_mem";
const SQLITE: &str = "sqlite";

/// True when this guest imports `lacho_host.sqlite_exec`.
pub fn imports_sqlite_exec(wasm: &[u8]) -> bool {
    wasmparser::Parser::new(0)
        .parse_all(wasm)
        .flatten()
        .any(|payload| match payload {
            Payload::ImportSection(imports) => imports.into_iter().flatten().any(|import| {
                import.module == "lacho_host" && import.name == "sqlite_exec"
            }),
            _ => false,
        })
}

/// Replace the guest's defined memory with an import of `lacho_mem.memory`.
/// Function indices stay put. Returns the original bytes when the guest does
/// not import sqlite.
pub fn import_guest_memory(wasm: &[u8]) -> Result<Vec<u8>> {
    if !imports_sqlite_exec(wasm) {
        return Ok(wasm.to_vec());
    }
    let mut defined: Option<wasmparser::MemoryType> = None;
    for payload in Parser::new(0).parse_all(wasm) {
        let Payload::MemorySection(memories) = payload? else {
            continue;
        };
        for memory in memories {
            let memory = memory?;
            if defined.is_some() {
                bail!("guest has more than one memory");
            }
            defined = Some(memory);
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
        for import in section {
            let import = import?;
            let ty = match import.ty {
                TypeRef::Func(idx) => EntityType::Function(idx),
                TypeRef::Memory(memory) => EntityType::Memory(encode_memory(memory)),
                other => bail!(
                    "guest import {}.{} has an unsupported type {other:?}",
                    import.module,
                    import.name
                ),
            };
            imports.import(import.module, import.name, ty);
        }
    }
    if !saw_import {
        bail!("sqlite guest has no import section");
    }
    imports.import(GUEST_MEM, "memory", EntityType::Memory(encode_memory(defined)));

    let mut module = Module::new();
    for payload in Parser::new(0).parse_all(wasm) {
        let payload = payload?;
        let Some((id, range)) = payload.as_section() else {
            continue;
        };
        let range = range.start as usize..range.end as usize;
        if id == 5 {
            continue;
        }
        if id == 2 {
            module.section(&imports);
            continue;
        }
        module.section(&RawSection {
            id,
            data: &wasm[range],
        });
    }
    Ok(module.finish())
}

fn encode_memory(memory: wasmparser::MemoryType) -> MemoryType {
    MemoryType {
        minimum: memory.initial,
        maximum: memory.maximum,
        memory64: memory.memory64,
        shared: memory.shared,
        page_size_log2: memory.page_size_log2,
    }
}

/// Glue between the guest heap (memory 0) and SQLite (memory 1).
///
/// Export `sqlite_exec` has the guest import's signature. Imports:
/// `lacho_mem.memory`, `sqlite.memory`, `sqlite.lacho_addon_alloc`,
/// `sqlite.lacho_sqlite_query`, `sqlite.lacho_addon_free`.
pub fn sqlite_glue_wasm() -> Vec<u8> {
    let mut types = wasm_encoder::TypeSection::new();
    types.ty().function(vec![ValType::I32], vec![ValType::I32]);
    types.ty().function(
        vec![ValType::I32; 7],
        vec![ValType::I32],
    );
    types.ty().function(vec![ValType::I32, ValType::I32], vec![]);

    let mut imports = ImportSection::new();
    imports.import(
        GUEST_MEM,
        "memory",
        EntityType::Memory(MemoryType {
            minimum: 1,
            maximum: None,
            memory64: false,
            shared: false,
            page_size_log2: None,
        }),
    );
    imports.import(
        SQLITE,
        "memory",
        EntityType::Memory(MemoryType {
            minimum: 1,
            maximum: None,
            memory64: false,
            shared: false,
            page_size_log2: None,
        }),
    );
    imports.import(SQLITE, "lacho_addon_alloc", EntityType::Function(0));
    imports.import(SQLITE, "lacho_sqlite_query", EntityType::Function(1));
    imports.import(SQLITE, "lacho_addon_free", EntityType::Function(2));

    let mut funcs = wasm_encoder::FunctionSection::new();
    funcs.function(1);

    let mut exports = wasm_encoder::ExportSection::new();
    exports.export("sqlite_exec", wasm_encoder::ExportKind::Func, 3);

    let mut func = Function::new([
        (1, ValType::I32),
        (1, ValType::I32),
        (1, ValType::I32),
        (1, ValType::I32),
        (1, ValType::I32),
        (1, ValType::I32),
    ]);
    // locals: 7 sql_dst, 8 params_dst, 9 out_dst, 10 n_dst, 11 rc, 12 n
    let body = [
        Instruction::LocalGet(1),
        Instruction::Call(0),
        Instruction::LocalTee(7),
        Instruction::I32Eqz,
        Instruction::If(wasm_encoder::BlockType::Empty),
        Instruction::I32Const(-1),
        Instruction::Return,
        Instruction::End,
        Instruction::LocalGet(7),
        Instruction::LocalGet(0),
        Instruction::LocalGet(1),
        Instruction::MemoryCopy { src_mem: 0, dst_mem: 1 },
        Instruction::LocalGet(3),
        Instruction::I32Eqz,
        Instruction::If(wasm_encoder::BlockType::Empty),
        Instruction::I32Const(0),
        Instruction::LocalSet(8),
        Instruction::Else,
        Instruction::LocalGet(3),
        Instruction::Call(0),
        Instruction::LocalTee(8),
        Instruction::I32Eqz,
        Instruction::If(wasm_encoder::BlockType::Empty),
        Instruction::LocalGet(7),
        Instruction::LocalGet(1),
        Instruction::Call(2),
        Instruction::I32Const(-1),
        Instruction::Return,
        Instruction::End,
        Instruction::LocalGet(8),
        Instruction::LocalGet(2),
        Instruction::LocalGet(3),
        Instruction::MemoryCopy { src_mem: 0, dst_mem: 1 },
        Instruction::End,
        Instruction::LocalGet(5),
        Instruction::Call(0),
        Instruction::LocalTee(9),
        Instruction::I32Eqz,
        Instruction::If(wasm_encoder::BlockType::Empty),
        Instruction::LocalGet(7),
        Instruction::LocalGet(1),
        Instruction::Call(2),
        Instruction::I32Const(-1),
        Instruction::Return,
        Instruction::End,
        Instruction::I32Const(4),
        Instruction::Call(0),
        Instruction::LocalTee(10),
        Instruction::I32Eqz,
        Instruction::If(wasm_encoder::BlockType::Empty),
        Instruction::LocalGet(7),
        Instruction::LocalGet(1),
        Instruction::Call(2),
        Instruction::LocalGet(9),
        Instruction::LocalGet(5),
        Instruction::Call(2),
        Instruction::I32Const(-1),
        Instruction::Return,
        Instruction::End,
        Instruction::LocalGet(7),
        Instruction::LocalGet(1),
        Instruction::LocalGet(8),
        Instruction::LocalGet(3),
        Instruction::LocalGet(9),
        Instruction::LocalGet(5),
        Instruction::LocalGet(10),
        Instruction::Call(1),
        Instruction::LocalSet(11),
        Instruction::LocalGet(10),
        Instruction::I32Load(MemArg {
            offset: 0,
            align: 2,
            memory_index: 1,
        }),
        Instruction::LocalSet(12),
        Instruction::LocalGet(11),
        Instruction::I32Eqz,
        Instruction::If(wasm_encoder::BlockType::Empty),
        Instruction::LocalGet(4),
        Instruction::LocalGet(9),
        Instruction::LocalGet(12),
        Instruction::MemoryCopy { src_mem: 1, dst_mem: 0 },
        Instruction::End,
        Instruction::LocalGet(6),
        Instruction::LocalGet(12),
        Instruction::I32Store(MemArg {
            offset: 0,
            align: 2,
            memory_index: 0,
        }),
        Instruction::LocalGet(7),
        Instruction::LocalGet(1),
        Instruction::Call(2),
        Instruction::LocalGet(3),
        Instruction::I32Eqz,
        Instruction::If(wasm_encoder::BlockType::Empty),
        Instruction::Else,
        Instruction::LocalGet(8),
        Instruction::LocalGet(3),
        Instruction::Call(2),
        Instruction::End,
        Instruction::LocalGet(9),
        Instruction::LocalGet(5),
        Instruction::Call(2),
        Instruction::LocalGet(10),
        Instruction::I32Const(4),
        Instruction::Call(2),
        Instruction::LocalGet(11),
        Instruction::End,
    ];
    for instruction in body {
        func.instruction(&instruction);
    }
    let mut code = CodeSection::new();
    code.function(&func);
    let mut module = Module::new();
    module.section(&types);
    module.section(&imports);
    module.section(&funcs);
    module.section(&exports);
    module.section(&code);
    module.finish()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::WasmtimeResult;
    use std::path::PathBuf;
    use wasmtime::{Engine, Linker, Module, Store};
    use wasmtime_wasi::p1::{self, WasiP1Ctx};
    use wasmtime_wasi::{FsPerms, WasiCtxBuilder};

    struct State {
        wasi: WasiP1Ctx,
    }

    #[test]
    fn linked_sqlite_exec_selects_one() {
        let wasm_path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../.toolchain/lacho-sqlite.wasm")
            .canonicalize()
            .unwrap_or_else(|_| {
                PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../.toolchain/lacho-sqlite.wasm")
            });
        let Ok(sqlite_bytes) = std::fs::read(&wasm_path) else {
            eprintln!("skip: lacho-sqlite.wasm not built");
            return;
        };
        if !sqlite_bytes.windows(18).any(|w| w == b"lacho_sqlite_query") {
            eprintln!("skip: sqlite wasm has no lacho_sqlite_query");
            return;
        }

        let guest_wat = r#"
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
        "#;
        let guest = wat::parse_str(guest_wat).expect("wat");
        let linked = import_guest_memory(&guest).expect("link");
        assert!(imports_sqlite_exec(&linked));
        assert!(linked.windows(9).any(|w| w == b"lacho_mem"));

        let mut config = wasmtime::Config::new();
        config.wasm_multi_memory(true);
        let engine = Engine::new(&config).expect("engine");
        let sqlite = Module::from_binary(&engine, &sqlite_bytes).expect("sqlite");
        let glue = Module::from_binary(&engine, &sqlite_glue_wasm()).expect("glue");
        let guest = Module::from_binary(&engine, &linked).expect("guest");

        let data = std::env::temp_dir().join(format!("lacho-link-sqlite-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&data);
        std::fs::create_dir_all(&data).expect("data dir");
        let mut builder = WasiCtxBuilder::new();
        builder
            .preopened_dir(&data, "/sqlite", FsPerms::ReadWrite)
            .expect("preopen");
        let mut linker = Linker::<State>::new(&engine);
        p1::add_to_linker_sync(&mut linker, |state| &mut state.wasi)
            .expect("wasi");
        let mut store = Store::new(&engine, State { wasi: builder.build_p1() });
        let sqlite_instance = linker
            .instantiate(&mut store, &sqlite)
            .wt()
            .expect("instantiate sqlite");
        let sqlite_memory = sqlite_instance
            .get_memory(&mut store, "memory")
            .expect("sqlite memory");
        linker
            .define(&mut store, SQLITE, "memory", sqlite_memory)
            .expect("define sqlite memory");
        for name in ["lacho_addon_alloc", "lacho_sqlite_query", "lacho_addon_free"] {
            let func = sqlite_instance
                .get_func(&mut store, name)
                .unwrap_or_else(|| panic!("missing {name}"));
            linker
                .define(&mut store, SQLITE, name, func)
                .unwrap_or_else(|e| panic!("define {name}: {e}"));
        }
        let guest_memory_ty = guest
            .imports()
            .find(|import| import.module() == GUEST_MEM && import.name() == "memory")
            .expect("guest memory import")
            .ty()
            .unwrap_memory()
            .clone();
        let guest_memory = wasmtime::Memory::new(&mut store, guest_memory_ty).expect("guest memory");
        linker
            .define(&mut store, GUEST_MEM, "memory", guest_memory)
            .expect("define guest memory");
        let glue_instance = linker.instantiate(&mut store, &glue).expect("glue");
        let sqlite_exec = glue_instance
            .get_func(&mut store, "sqlite_exec")
            .expect("sqlite_exec");
        linker
            .define(&mut store, "lacho_host", "sqlite_exec", sqlite_exec)
            .expect("define sqlite_exec");
        let guest_instance = linker.instantiate(&mut store, &guest).expect("guest");
        let run = guest_instance
            .get_typed_func::<(), i32>(&mut store, "run")
            .expect("run");
        let rc = run.call(&mut store, ()).expect("call");
        assert_eq!(rc, 0, "sqlite_exec rc");
        let memory = guest_instance
            .get_memory(&mut store, "memory")
            .expect("guest memory export");
        let mut buf = [0u8; 16];
        memory.read(&store, 64, &mut buf).expect("read");
        assert_eq!(buf[0], 0, "row status {buf:?}");
        let _ = std::fs::remove_dir_all(&data);
    }
}
