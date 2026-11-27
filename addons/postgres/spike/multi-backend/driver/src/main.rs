//! Spike: several Postgres backends in one linear memory, one shared buffer pool.
//!
//! Three instances of the same Postgres module import one memory. Backend A
//! starts as lacho starts Postgres today and creates Postgres' shared memory
//! segment. Backends B and C are fresh process images that attach to that
//! segment (`pgl_attach`) and take a PGPROC each.
//!
//! The module is linked at a fixed address, so both instances have their
//! static data, C stack and first heap page at the same place. Only one
//! backend runs at a time here; before the other runs, the driver swaps that
//! private range (`Swap`). Everything a backend allocates later comes from
//! `memory.grow`, which never hands the same pages out twice, and the shared
//! segment is one such allocation, at the same address for both.
//!
//! Run: `cargo run --release -- <pglite-mb.wasi> <pglite-own-prefix> <work dir>`

use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use wasmtime::{Config, Engine, Instance, Linker, Memory, MemoryType, Module, Result, Store, TypedFunc};
use wasmtime_wasi::p1::{self, WasiP1Ctx};
use wasmtime_wasi::{FsPerms, I32Exit, WasiCtxBuilder};

const PG_ARGS: &[&str] = &["/tmp/pglite/bin/postgres", "--single", "template1"];
const PG_ENV: &[(&str, &str)] = &[
    ("ENVIRONMENT", "wasm32_wasi_preview1"),
    ("PREFIX", "/tmp/pglite"),
    ("PGDATA", "/tmp/pglite/base"),
    ("PGSYSCONFDIR", "/tmp/pglite"),
    ("PGUSER", "postgres"),
    ("PGDATABASE", "template1"),
    ("MODE", "REACT"),
    ("REPL", "N"),
    ("TZ", "UTC"),
    ("PGTZ", "UTC"),
    ("PATH", "/tmp/pglite/bin"),
    ("PGSSLMODE", "disable"),
];

struct Host {
    wasi: WasiP1Ctx,
}

/// Where the module's private static range is: `.data` to `__heap_end`.
struct Layout {
    /// First byte of the module's data (read-only data comes first).
    base: usize,
    /// Start of `.data`: the first byte a backend writes.
    private_start: usize,
    /// End of the C stack and the first heap page (`__heap_end`).
    private_end: usize,
    min_pages: u64,
}

fn layout(wasm: &[u8]) -> Layout {
    let mut segments = Vec::new();
    let mut heap_end_global = None;
    let mut globals = Vec::new();
    let mut min_pages = 0;
    for payload in wasmparser::Parser::new(0).parse_all(wasm) {
        match payload.expect("parse wasm") {
            wasmparser::Payload::ImportSection(r) => {
                for import in r {
                    if let wasmparser::TypeRef::Memory(m) = import.expect("import").ty {
                        min_pages = m.initial;
                    }
                }
            }
            wasmparser::Payload::GlobalSection(r) => {
                for g in r {
                    let g = g.expect("global");
                    let mut ops = g.init_expr.get_operators_reader();
                    globals.push(match ops.read() {
                        Ok(wasmparser::Operator::I32Const { value }) => value as u32 as usize,
                        _ => 0,
                    });
                }
            }
            wasmparser::Payload::ExportSection(r) => {
                for e in r {
                    let e = e.expect("export");
                    if e.name == "__heap_end" {
                        heap_end_global = Some(e.index as usize);
                    }
                }
            }
            wasmparser::Payload::DataSection(r) => {
                for d in r {
                    if let wasmparser::DataKind::Active { offset_expr, .. } = d.expect("data").kind {
                        if let Ok(wasmparser::Operator::I32Const { value }) = offset_expr.get_operators_reader().read() {
                            segments.push(value as u32 as usize);
                        }
                    }
                }
            }
            _ => {}
        }
    }
    segments.sort();
    Layout {
        base: segments[0],
        // wasm-ld writes .rodata, then .data; .bss, the stack and the first
        // heap page follow without a segment.
        private_start: *segments.last().unwrap(),
        private_end: globals[heap_end_global.expect("module exports __heap_end")],
        min_pages,
    }
}

struct Backend {
    name: &'static str,
    instance: Instance,
    wire: TypedFunc<(i32, i32, i32, i32, i32, i32), i32>,
    /// Its private static range while another backend runs.
    saved: Vec<u8>,
}

/// One backend runs at a time; the private static range belongs to it.
struct Swap {
    start: usize,
    end: usize,
    current: usize,
    switches: u32,
    spent: Duration,
}

impl Swap {
    fn run(&mut self, store: &mut Store<Host>, memory: &Memory, backends: &mut [Backend], next: usize) {
        if self.current == next {
            return;
        }
        let began = Instant::now();
        let data = memory.data_mut(&mut *store);
        backends[self.current].saved.copy_from_slice(&data[self.start..self.end]);
        data[self.start..self.end].copy_from_slice(&backends[next].saved);
        self.current = next;
        self.switches += 1;
        self.spent += began.elapsed();
    }
}

#[derive(Debug, Default)]
struct Reply {
    rows: Vec<Vec<String>>,
    error: Option<String>,
    /// ReadyForQuery status: I idle, T in transaction, E failed transaction.
    status: char,
}

fn parse(mut bytes: &[u8]) -> Reply {
    let mut reply = Reply::default();
    while bytes.len() >= 5 {
        let kind = bytes[0];
        let len = u32::from_be_bytes(bytes[1..5].try_into().unwrap()) as usize;
        let body = &bytes[5..1 + len];
        match kind {
            b'D' => {
                let n = u16::from_be_bytes(body[0..2].try_into().unwrap());
                let mut at = 2;
                let mut row = Vec::new();
                for _ in 0..n {
                    let l = i32::from_be_bytes(body[at..at + 4].try_into().unwrap());
                    at += 4;
                    if l < 0 {
                        row.push("NULL".to_string());
                    } else {
                        row.push(String::from_utf8_lossy(&body[at..at + l as usize]).into_owned());
                        at += l as usize;
                    }
                }
                reply.rows.push(row);
            }
            b'E' => {
                let mut code = String::new();
                let mut message = String::new();
                for field in body.split(|b| *b == 0).filter(|f| !f.is_empty()) {
                    let text = String::from_utf8_lossy(&field[1..]).into_owned();
                    match field[0] {
                        b'C' => code = text,
                        b'M' => message = text,
                        _ => {}
                    }
                }
                reply.error = Some(format!("{code} {message}"));
            }
            b'Z' => reply.status = body[0] as char,
            _ => {}
        }
        bytes = &bytes[1 + len..];
    }
    reply
}

struct Spike {
    store: Store<Host>,
    memory: Memory,
    backends: Vec<Backend>,
    swap: Swap,
    /// Host-owned pages for requests and replies.
    scratch: usize,
    failed: u32,
}

const IN_AT: usize = 4096;
const OUT_AT: usize = 256 * 1024;
const OUT_CAP: usize = 512 * 1024;

impl Spike {
    fn sql(&mut self, who: usize, sql: &str) -> Reply {
        self.swap.run(&mut self.store, &self.memory, &mut self.backends, who);
        let mut msg = vec![b'Q'];
        msg.extend_from_slice(&(sql.len() as u32 + 5).to_be_bytes());
        msg.extend_from_slice(sql.as_bytes());
        msg.push(0);
        let (input, out, n_out) = (self.scratch + IN_AT, self.scratch + OUT_AT, self.scratch + IN_AT - 8);
        self.memory.write(&mut self.store, input, &msg).unwrap();
        let wire = self.backends[who].wire.clone();
        let rc = wire
            .call(&mut self.store, (1, input as i32, msg.len() as i32, out as i32, OUT_CAP as i32, n_out as i32))
            .unwrap_or_else(|e| panic!("{}: `{sql}` trapped: {e:?}", self.backends[who].name));
        assert_eq!(rc, 0, "lacho_postgres_wire rc");
        let mut n = [0u8; 4];
        self.memory.read(&self.store, n_out, &mut n).unwrap();
        let mut bytes = vec![0u8; u32::from_le_bytes(n) as usize];
        self.memory.read(&self.store, out, &mut bytes).unwrap();
        parse(&bytes)
    }

    /// Run `sql` on backend `who` and compare its first column, row by row.
    fn expect(&mut self, who: usize, sql: &str, want: &[&str]) {
        let reply = self.sql(who, sql);
        let got: Vec<&str> = reply.rows.iter().map(|r| r[0].as_str()).collect();
        let ok = reply.error.is_none() && got == want;
        if !ok {
            self.failed += 1;
        }
        println!(
            "[spike] {} {} > {sql}\n[spike]        = {:?} status={}{}",
            if ok { "ok  " } else { "FAIL" },
            self.backends[who].name,
            got,
            reply.status,
            reply.error.map(|e| format!(" error={e}")).unwrap_or_default(),
        );
    }

    /// Run `sql` on backend `who` and expect an error with this SQLSTATE.
    fn expect_error(&mut self, who: usize, sql: &str, sqlstate: &str) {
        let reply = self.sql(who, sql);
        let error = reply.error.unwrap_or_default();
        let ok = error.starts_with(sqlstate);
        if !ok {
            self.failed += 1;
        }
        println!(
            "[spike] {} {} > {sql}\n[spike]        = error {error:?} status={}",
            if ok { "ok  " } else { "FAIL" },
            self.backends[who].name,
            reply.status
        );
    }
}

fn copy_tree(src: &Path, dest: &Path) {
    fs::create_dir_all(dest).unwrap();
    for entry in fs::read_dir(src).unwrap() {
        let entry = entry.unwrap();
        let to = dest.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            copy_tree(&entry.path(), &to);
        } else {
            fs::copy(entry.path(), &to).unwrap();
        }
    }
}

fn wasi(data_dir: &Path) -> WasiP1Ctx {
    let mut builder = WasiCtxBuilder::new();
    builder.inherit_stdout().inherit_stderr();
    builder.allow_blocking_current_thread(true);
    builder.args(PG_ARGS);
    builder.envs(PG_ENV);
    builder.preopened_dir(data_dir, "/tmp", FsPerms::ReadWrite).unwrap();
    builder
        .preopened_dir(data_dir.join("pglite/base"), "/tmp/pglite/base", FsPerms::ReadWrite)
        .unwrap();
    builder.preopened_dir(data_dir.join("dev"), "/dev", FsPerms::ReadWrite).unwrap();
    builder.build_p1()
}

fn call0(store: &mut Store<Host>, instance: &Instance, name: &str) -> Result<()> {
    if let Ok(f) = instance.get_typed_func::<(), ()>(&mut *store, name) {
        return match f.call(&mut *store, ()) {
            Err(e) if e.downcast_ref::<I32Exit>().is_some_and(|x| x.0 == 0) => Ok(()),
            other => other,
        };
    }
    instance.get_typed_func::<(), i32>(&mut *store, name)?.call(&mut *store, ()).map(|_| ())
}

fn linker(engine: &Engine) -> Linker<Host> {
    let mut linker = Linker::new(engine);
    p1::add_to_linker_sync(&mut linker, |h: &mut Host| &mut h.wasi).unwrap();
    // What a backend asks of the host about the other backends. This driver
    // runs them one after the other on one thread: nothing ever waits.
    linker.func_wrap("lacho_host", "engine_yield", || {}).unwrap();
    linker.func_wrap("lacho_host", "engine_wake", |_: i32, _: i32| -> i32 { 0 }).unwrap();
    linker
        .func_wrap("lacho_host", "engine_wait", |_: i32, _: i32, timeout_us: i64| -> wasmtime::Result<i32> {
            if timeout_us < 0 {
                return Err(wasmtime::Error::msg("a backend waits; this driver cannot run another meanwhile"));
            }
            std::thread::sleep(Duration::from_micros(timeout_us as u64));
            Ok(2)
        })
        .unwrap();
    linker
}

/// Create the cluster on disk with one backend, as lacho does on first open.
fn init_cluster(engine: &Engine, module: &Module, layout: &Layout, data_dir: &Path) {
    let mut store = Store::new(engine, Host { wasi: wasi(data_dir) });
    let memory = Memory::new(&mut store, MemoryType::new(layout.min_pages as u32, None)).unwrap();
    let mut linker = linker(engine);
    linker.define(&store, "env", "memory", memory).unwrap();
    let instance = linker.instantiate(&mut store, module).unwrap();
    for name in ["_start", "pgl_initdb", "pgl_backend"] {
        call0(&mut store, &instance, name).unwrap_or_else(|e| panic!("init {name}: {e:?}"));
    }
    // Leave a clean cluster: the shutdown checkpoint.
    let _ = call0(&mut store, &instance, "pgl_shutdown");
}

/// One store, one memory, and an instance of the module per name. Nothing
/// has run: every instance has the image a process starts from.
fn boot(engine: &Engine, module: &Module, layout: &Layout, data_dir: &Path, names: &[&'static str]) -> Spike {
    for stale in ["postmaster.pid", ".s.PGSQL.5432.in", ".s.PGSQL.5432.out", ".s.PGSQL.5432.lock.in"] {
        let _ = fs::remove_file(data_dir.join("pglite/base").join(stale));
    }
    let mut store = Store::new(engine, Host { wasi: wasi(data_dir) });
    let memory = Memory::new(&mut store, MemoryType::new(layout.min_pages as u32, None)).unwrap();
    let mut linker = linker(engine);
    linker.define(&store, "env", "memory", memory).unwrap();
    let instances: Vec<Instance> = names.iter().map(|_| linker.instantiate(&mut store, module).unwrap()).collect();
    // Every instantiation wrote the same data segments.
    let pristine = memory.data(&store)[layout.private_start..layout.private_end].to_vec();
    let scratch = memory.grow(&mut store, 16).unwrap() as usize * 65536;
    let backends = names
        .iter()
        .zip(instances)
        .map(|(name, instance)| Backend {
            name,
            instance,
            wire: instance.get_typed_func(&mut store, "lacho_postgres_wire").unwrap(),
            saved: pristine.clone(),
        })
        .collect();
    Spike {
        store,
        memory,
        backends,
        swap: Swap { start: layout.private_start, end: layout.private_end, current: 0, switches: 0, spent: Duration::ZERO },
        scratch,
        failed: 0,
    }
}

impl Spike {
    /// Start backend 0 the way lacho starts Postgres today.
    fn start_first(&mut self) {
        self.swap.run(&mut self.store, &self.memory, &mut self.backends, 0);
        let instance = self.backends[0].instance;
        for name in ["_start", "pgl_initdb", "pgl_backend"] {
            call0(&mut self.store, &instance, name).unwrap_or_else(|e| panic!("{name}: {e:?}"));
        }
    }

    fn proc_number(&mut self, who: usize) -> i32 {
        self.swap.run(&mut self.store, &self.memory, &mut self.backends, who);
        let instance = self.backends[who].instance;
        instance.get_typed_func::<(), i32>(&mut self.store, "pgl_proc_number").unwrap().call(&mut self.store, ()).unwrap()
    }
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    if args.len() != 4 {
        eprintln!("usage: {} <pglite-mb.wasi> <pglite-own-prefix> <work dir>", args[0]);
        std::process::exit(2);
    }
    let (wasm_path, prefix, data_dir) = (PathBuf::from(&args[1]), PathBuf::from(&args[2]), PathBuf::from(&args[3]));
    let wasm = fs::read(&wasm_path).expect("read wasm");
    let layout = layout(&wasm);

    let _ = fs::remove_dir_all(&data_dir);
    copy_tree(&prefix, &data_dir.join("pglite"));
    fs::create_dir_all(data_dir.join("pglite/base")).unwrap();
    fs::create_dir_all(data_dir.join("dev")).unwrap();
    fs::write(data_dir.join("dev/urandom"), [7u8; 256]).unwrap();

    let mut config = Config::new();
    config.wasm_exceptions(true);
    let engine = Engine::new(&config).expect("engine");
    let began = Instant::now();
    let module = Module::new(&engine, &wasm).expect("compile");
    println!("[spike] compiled in {:.1}s", began.elapsed().as_secs_f64());

    init_cluster(&engine, &module, &layout, &data_dir);
    println!("[spike] cluster created");

    let mut spike = boot(&engine, &module, &layout, &data_dir, &["A", "B", "C"]);
    println!(
        "[spike] module data at {:#x}; private static range {:#x}..{:#x} ({} KiB)",
        layout.base,
        layout.private_start,
        layout.private_end,
        (layout.private_end - layout.private_start) / 1024
    );

    // Backend A: today's start. It creates the shared memory segment.
    let began = Instant::now();
    spike.start_first();
    println!("[spike] backend A started in {:.1}ms", began.elapsed().as_secs_f64() * 1000.0);
    spike.expect(0, "SELECT 1", &["1"]);
    spike.expect(0, "SHOW shared_memory_type", &["sysv"]);
    spike.expect(0, "SHOW shared_buffers", &["128MB"]);

    // Where the shared segment is, as Postgres hands it to an exec'd child.
    let params = spike.scratch;
    let a = spike.backends[0].instance;
    let size = a
        .get_typed_func::<i32, i32>(&mut spike.store, "pgl_backend_params")
        .unwrap()
        .call(&mut spike.store, params as i32)
        .unwrap();
    let mut seg = [0u8; 4];
    spike.memory.read(&spike.store, params + 4, &mut seg).unwrap();
    let seg = u32::from_le_bytes(seg) as usize;
    // The build's claim about where its writable static memory starts.
    let claimed = a.get_typed_func::<(), i32>(&mut spike.store, "pgl_private_start").unwrap().call(&mut spike.store, ()).unwrap();
    assert_eq!(claimed as usize, layout.private_start, "pgl_private_start is not the start of .data");
    let claimed = a.get_typed_func::<(), i32>(&mut spike.store, "pgl_private_end").unwrap().call(&mut spike.store, ()).unwrap();
    assert_eq!(claimed as usize, layout.private_end, "pgl_private_end is not __heap_end");
    println!("[spike] shared segment at {seg:#x} (params {size} bytes)");
    assert!(seg >= layout.private_end + 16 * 65536 && seg % 65536 == 0, "shared segment inside a private range");

    // Backends B and C: fresh process images that attach.
    let mut procs = vec![spike.proc_number(0)];
    for who in 1..spike.backends.len() {
        let began = Instant::now();
        spike.swap.run(&mut spike.store, &spike.memory, &mut spike.backends, who);
        let instance = spike.backends[who].instance;
        for name in ["_start", "pgl_initdb"] {
            call0(&mut spike.store, &instance, name).unwrap_or_else(|e| panic!("{name}: {e:?}"));
        }
        let proc = instance
            .get_typed_func::<(i32, i32), i32>(&mut spike.store, "pgl_attach")
            .unwrap()
            .call(&mut spike.store, (params as i32, who as i32))
            .unwrap_or_else(|e| panic!("pgl_attach: {e:?}"));
        println!(
            "[spike] backend {} attached in {:.1}ms",
            spike.backends[who].name,
            began.elapsed().as_secs_f64() * 1000.0
        );
        procs.push(proc);
    }
    println!("[spike] PGPROC numbers: {procs:?}");
    let mut distinct = procs.clone();
    distinct.sort();
    distinct.dedup();
    if distinct.len() != procs.len() || procs.iter().any(|p| *p < 0) {
        spike.failed += 1;
        println!("[spike] FAIL every backend must hold a PGPROC of its own");
    }

    println!("[spike] --- each backend answers");
    spike.expect(0, "SELECT 1", &["1"]);
    spike.expect(1, "SELECT 1", &["1"]);
    spike.expect(2, "SELECT 1", &["1"]);
    // The leader is pid 1; an attached backend is its slot + 1.
    spike.expect(0, "SELECT pg_backend_pid()", &["1"]);
    spike.expect(1, "SELECT pg_backend_pid()", &["2"]);
    spike.expect(2, "SELECT pg_backend_pid()", &["3"]);
    spike.expect(2, "SELECT pid FROM pg_stat_activity ORDER BY pid", &["1", "2", "3"]);

    println!("[spike] --- one buffer pool, one catalog");
    spike.expect(0, "CREATE TABLE t (id int PRIMARY KEY, v text)", &[]);
    spike.expect(0, "INSERT INTO t VALUES (1, 'from A')", &[]);
    spike.expect(1, "SELECT v FROM t WHERE id = 1", &["from A"]);
    spike.expect(1, "INSERT INTO t VALUES (2, 'from B')", &[]);
    spike.expect(0, "SELECT id FROM t ORDER BY id", &["1", "2"]);

    println!("[spike] --- a change on one backend invalidates the others' caches");
    spike.expect(1, "SELECT count(*) FROM t", &["2"]);
    spike.expect(0, "ALTER TABLE t ADD COLUMN n int DEFAULT 7", &[]);
    spike.expect(1, "SELECT n FROM t WHERE id = 1", &["7"]);
    spike.expect(2, "SELECT n FROM t WHERE id = 2", &["7"]);
    spike.expect(0, "ALTER TABLE t DROP COLUMN n", &[]);
    spike.expect_error(1, "SELECT n FROM t WHERE id = 1", "42703");
    spike.expect(0, "CREATE TABLE gone (x int)", &[]);
    spike.expect(1, "SELECT count(*) FROM gone", &["0"]);
    spike.expect(0, "DROP TABLE gone", &[]);
    spike.expect_error(1, "SELECT count(*) FROM gone", "42P01");

    println!("[spike] --- a transaction per connection");
    spike.expect(0, "BEGIN", &[]);
    spike.expect(0, "INSERT INTO t VALUES (3, 'A, not committed')", &[]);
    spike.expect(1, "SELECT count(*) FROM t", &["2"]);
    spike.expect(1, "BEGIN", &[]);
    spike.expect(1, "INSERT INTO t VALUES (4, 'B, not committed')", &[]);
    spike.expect(0, "SELECT count(*) FROM t", &["3"]);
    spike.expect(1, "SELECT count(*) FROM t", &["3"]);
    spike.expect(0, "COMMIT", &[]);
    spike.expect(1, "SELECT count(*) FROM t", &["4"]);
    spike.expect(1, "ROLLBACK", &[]);
    spike.expect(0, "SELECT id FROM t ORDER BY id", &["1", "2", "3"]);
    spike.expect(1, "SELECT id FROM t ORDER BY id", &["1", "2", "3"]);
    spike.expect(2, "SELECT id FROM t ORDER BY id", &["1", "2", "3"]);

    println!("[spike] --- session state per connection");
    spike.expect(0, "SET application_name = 'conn-a'", &[]);
    spike.expect(1, "SHOW application_name", &[""]);
    spike.expect(0, "PREPARE q AS SELECT 10", &[]);
    spike.expect_error(1, "EXECUTE q", "26000");
    spike.expect(0, "EXECUTE q", &["10"]);
    spike.expect(0, "CREATE TEMP TABLE scratch (x int)", &[]);
    spike.expect_error(1, "SELECT * FROM scratch", "42P01");

    println!("[spike] --- one lock table");
    spike.expect(0, "BEGIN", &[]);
    spike.expect(0, "SELECT id FROM t WHERE id = 1 FOR UPDATE", &["1"]);
    spike.expect_error(1, "SELECT id FROM t WHERE id = 1 FOR UPDATE NOWAIT", "55P03");
    spike.expect(1, "SELECT id FROM t WHERE id = 2 FOR UPDATE NOWAIT", &["2"]);
    // C sees A's transaction lock in the lock table.
    spike.expect(2, "SELECT count(*) FROM pg_locks WHERE locktype = 'transactionid' AND granted", &["1"]);
    spike.expect(0, "COMMIT", &[]);
    spike.expect(1, "SELECT id FROM t WHERE id = 1 FOR UPDATE NOWAIT", &["1"]);

    println!("[spike] --- a checkpoint on one backend writes the other's pages");
    spike.expect(1, "UPDATE t SET v = 'B was here' WHERE id = 3", &[]);
    spike.expect(0, "CHECKPOINT", &[]);
    spike.expect(0, "SELECT v FROM t WHERE id = 3", &["B was here"]);

    // What one switch costs, both directions, with nothing else timed.
    let (before, spent) = (spike.swap.switches, spike.swap.spent);
    for i in 0..200 {
        spike.swap.run(&mut spike.store, &spike.memory, &mut spike.backends, (i + 1) % 2);
    }
    let per = (spike.swap.spent - spent).as_secs_f64() * 1e6 / (spike.swap.switches - before) as f64;
    let began = Instant::now();
    for _ in 0..200 {
        spike.sql(0, "SELECT 1");
    }
    let same = began.elapsed().as_secs_f64() * 1e6 / 200.0;
    let began = Instant::now();
    for i in 0..200 {
        spike.sql(i % 2, "SELECT 1");
    }
    let alternating = began.elapsed().as_secs_f64() * 1e6 / 200.0;
    println!("[spike] --- cost");
    println!("[spike] one switch (save + restore {} KiB): {per:.0} us", (layout.private_end - layout.private_start) / 1024);
    println!("[spike] SELECT 1 on one backend: {same:.0} us; alternating A/B: {alternating:.0} us");
    println!("[spike] memory: {:.1} MiB", spike.memory.data_size(&spike.store) as f64 / 1048576.0);

    // A backend that leaves gives its PGPROC and locks back.
    println!("[spike] --- a backend leaves");
    spike.expect(2, "BEGIN", &[]);
    spike.expect(2, "SELECT id FROM t WHERE id = 2 FOR UPDATE", &["2"]);
    spike.swap.run(&mut spike.store, &spike.memory, &mut spike.backends, 2);
    let c = spike.backends[2].instance;
    let state = c.get_typed_func::<(), i32>(&mut spike.store, "pgl_backend_exit").unwrap().call(&mut spike.store, ()).unwrap();
    if state != 2 {
        spike.failed += 1;
        println!("[spike] FAIL backend C state after exit: {state}");
    }
    spike.expect(0, "SELECT pid FROM pg_stat_activity ORDER BY pid", &["1", "2"]);
    spike.expect(1, "SELECT id FROM t WHERE id = 2 FOR UPDATE NOWAIT", &["2"]);
    spike.backends.truncate(2);

    // Drop every backend without a shutdown, as a killed host would, and
    // open the cluster with one backend: WAL from all three is replayed.
    println!("[spike] --- after a crash, one backend recovers what all of them wrote");
    spike.expect(1, "INSERT INTO t VALUES (5, 'B, after the checkpoint')", &[]);
    spike.expect(1, "INSERT INTO t VALUES (6, 'B again, after the checkpoint')", &[]);
    spike.expect(1, "BEGIN", &[]);
    spike.expect(1, "INSERT INTO t VALUES (7, 'B, never committed')", &[]);
    let failed = spike.failed;
    drop(spike);
    let mut spike = boot(&engine, &module, &layout, &data_dir, &["A"]);
    spike.failed = failed;
    spike.start_first();
    spike.expect(0, "SELECT id FROM t ORDER BY id", &["1", "2", "3", "5", "6"]);
    spike.expect(0, "SELECT v FROM t WHERE id = 3", &["B was here"]);

    println!("[spike] {}", if spike.failed == 0 { "ALL CHECKS PASSED".to_string() } else { format!("{} CHECKS FAILED", spike.failed) });
    std::process::exit(if spike.failed == 0 { 0 } else { 1 });
}
