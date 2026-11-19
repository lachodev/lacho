//! Postgres with a backend per connection, through the path a guest's
//! connections take: `AddonBundle::run_op` with the connection named.

use std::path::PathBuf;
use std::sync::mpsc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use lacho_addon_protocol::{decode_reply, encode_call, Call, Reply, Value};

use super::{AddonBundle, AddonModules, AppMemory, MemoryGate};
use crate::limits::AddonSpec;
use crate::memory_budget::AppMemoryBudget;

/// What came back for one statement.
#[derive(Debug, Default)]
struct Answer {
    /// First column of every row.
    rows: Vec<String>,
    /// SQLSTATE of an error.
    error: Option<String>,
    /// `I` idle, `T` in a transaction, `E` in a failed one.
    status: Option<char>,
    /// Payloads of NOTIFY messages delivered with this reply.
    notified: Vec<String>,
}

fn parse(mut bytes: &[u8]) -> Answer {
    let mut answer = Answer::default();
    while bytes.len() >= 5 {
        let kind = bytes[0];
        let len = u32::from_be_bytes(bytes[1..5].try_into().unwrap()) as usize;
        let body = &bytes[5..1 + len];
        match kind {
            b'D' => {
                let n = i32::from_be_bytes(body[2..6].try_into().unwrap());
                answer.rows.push(if n < 0 {
                    "NULL".into()
                } else {
                    String::from_utf8_lossy(&body[6..6 + n as usize]).into_owned()
                });
            }
            b'E' => {
                for field in body.split(|b| *b == 0).filter(|f| !f.is_empty()) {
                    if field[0] == b'C' {
                        answer.error = Some(String::from_utf8_lossy(&field[1..]).into_owned());
                    }
                }
            }
            b'Z' => answer.status = Some(body[0] as char),
            b'A' => {
                let mut parts = body[4..].split(|b| *b == 0);
                let _channel = parts.next();
                answer.notified.push(String::from_utf8_lossy(parts.next().unwrap_or_default()).into_owned());
            }
            _ => {}
        }
        bytes = &bytes[1 + len..];
    }
    answer
}

/// An app with Postgres attached: the engines of a trivial guest.
struct App {
    bundle: Arc<AddonBundle>,
    engine: wasmtime::Engine,
    module: wasmtime::Module,
    memory: AppMemory,
    dir: PathBuf,
}

fn threaded_module() -> Option<Vec<u8>> {
    static MODULE: std::sync::OnceLock<Option<Vec<u8>>> = std::sync::OnceLock::new();
    MODULE
        .get_or_init(|| {
            let toolchain = crate::merge::find_toolchain()?;
            let pg = std::fs::read(toolchain.join(crate::merge::POSTGRES_OWN_WASM)).ok()?;
            let guest = wat::parse_str(r#"(module (memory (export "memory") 2))"#).unwrap();
            let threaded = crate::merge::threaded_with_postgres(&guest, &pg).expect("link postgres into a guest");
            // As a deploy does: images need to see the module's globals.
            Some(crate::snapshot::with_snapshot_exports(&threaded).expect("snapshot exports"))
        })
        .clone()
}

impl App {
    fn dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("lacho-pg-backends-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    /// A cold app. `None` when the toolchain has no Postgres build.
    fn cold(name: &str) -> Option<Self> {
        let Some(threaded) = threaded_module() else {
            eprintln!("skip: {} is not in the toolchain", crate::merge::POSTGRES_OWN_WASM);
            return None;
        };
        // One compile of the module for every test here.
        static COMPILED: std::sync::OnceLock<(wasmtime::Engine, wasmtime::Module)> = std::sync::OnceLock::new();
        let (engine, module) = COMPILED
            .get_or_init(|| {
                let engine = crate::build_engine(64).unwrap();
                let module = wasmtime::Module::from_binary(&engine, &threaded).expect("threaded module");
                (engine, module)
            })
            .clone();
        let dir = Self::dir(name);
        Some(Self::wake(engine, module, dir, None))
    }

    /// Wake on `image` (the app's memory at its last sleep), or cold.
    fn wake(engine: wasmtime::Engine, module: wasmtime::Module, dir: PathBuf, image: Option<&[u8]>) -> Self {
        let min = crate::guest::shared_memory_min(&module);
        let pages = image.map(|bytes| (bytes.len() / 65536) as u64).unwrap_or(min).max(min);
        let memory = wasmtime::SharedMemory::new(
            &engine,
            wasmtime::MemoryType::shared(pages as u32, crate::merge::SHARED_MAX_PAGES as u32),
        )
        .unwrap();
        if let Some(bytes) = image {
            // SAFETY: nothing runs on this memory yet.
            unsafe { std::ptr::copy_nonoverlapping(bytes.as_ptr(), memory.data().as_ptr() as *mut u8, bytes.len()) };
        }
        let memory = AppMemory { memory, gate: MemoryGate::open() };
        let bundle = AddonBundle::wake_shared(
            &engine,
            &module,
            "test-runtime",
            &AddonModules::default(),
            &dir,
            "test-app",
            &[AddonSpec::new("postgres")],
            &AppMemoryBudget::new(2 << 30),
            &memory,
            image.is_some(),
        )
        .expect("wake postgres");
        Self { bundle: Arc::new(bundle), engine, module, memory, dir }
    }

    /// The app's memory, as its image would hold it.
    fn memory_image(&self) -> Vec<u8> {
        let data = self.memory.memory.data();
        let mut bytes = vec![0u8; data.len()];
        // SAFETY: every engine is idle (the caller dumped them).
        unsafe { std::ptr::copy_nonoverlapping(data.as_ptr() as *const u8, bytes.as_mut_ptr(), bytes.len()) };
        bytes
    }

    fn conn(&self, id: u32) -> Conn {
        Conn { bundle: Arc::clone(&self.bundle), id }
    }
}

impl Drop for App {
    fn drop(&mut self) {
        self.bundle.prepare_drop();
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// One guest connection.
#[derive(Clone)]
struct Conn {
    bundle: Arc<AddonBundle>,
    id: u32,
}

fn call(bundle: &AddonBundle, method: &str, args: Vec<(String, Value)>) -> Result<Vec<u8>, String> {
    let packet = encode_call(&Call { method: method.into(), args: Value::Map(args) }).unwrap();
    let payload = lacho_guest_io::abi::encode_addon_op("postgres", &packet);
    let (reply, _) = bundle.run_op(&payload);
    match decode_reply(&reply?).map_err(|e| e.to_string())? {
        Reply::Ok(Value::Bytes(bytes) | Value::Text(bytes)) => Ok(bytes),
        Reply::Ok(_) => Ok(Vec::new()),
        Reply::Err(e) => Err(e),
    }
}

impl Conn {
    fn wire(&self, bytes: Vec<u8>) -> Answer {
        let reply = call(
            &self.bundle,
            "wire",
            vec![("bytes".into(), Value::Bytes(bytes)), ("conn".into(), Value::Integer(self.id as i64))],
        )
        .unwrap_or_else(|e| panic!("connection {}: {e}", self.id));
        parse(&reply)
    }

    fn sql(&self, sql: &str) -> Answer {
        self.wire(super::pgwire::encode_query(sql))
    }

    /// Rows of a statement that must succeed.
    fn rows(&self, sql: &str) -> Vec<String> {
        let answer = self.sql(sql);
        assert_eq!(answer.error, None, "connection {}: {sql}", self.id);
        answer.rows
    }

    /// The SQLSTATE of a statement that must fail.
    fn fails(&self, sql: &str) -> String {
        self.sql(sql).error.unwrap_or_else(|| panic!("connection {}: `{sql}` did not fail", self.id))
    }

    /// The Terminate message a client sends before it closes.
    fn terminate(&self) {
        self.wire(vec![b'X', 0, 0, 0, 4]);
    }

    fn hang_up(&self) {
        call(&self.bundle, "hangup", vec![("conn".into(), Value::Integer(self.id as i64))]).unwrap();
    }

    /// Run `sql` on a thread of its own; the answer arrives on the channel.
    fn spawn(&self, sql: &'static str) -> mpsc::Receiver<Answer> {
        let (tx, rx) = mpsc::channel();
        let conn = self.clone();
        std::thread::spawn(move || {
            let _ = tx.send(conn.sql(sql));
        });
        rx
    }
}

fn s(values: &[&str]) -> Vec<String> {
    values.iter().map(|v| v.to_string()).collect()
}

#[test]
fn every_connection_has_its_own_transaction_and_session() {
    let Some(app) = App::cold("isolation") else { return };
    let (a, b, c) = (app.conn(1), app.conn(2), app.conn(3));
    a.rows("CREATE TABLE t (id int PRIMARY KEY, v text)");
    a.rows("INSERT INTO t VALUES (1, 'a')");
    assert_eq!(b.rows("SELECT v FROM t"), s(&["a"]), "one database for every connection");

    // Three backends, each a process to Postgres.
    let pids = [a.rows("SELECT pg_backend_pid()"), b.rows("SELECT pg_backend_pid()"), c.rows("SELECT pg_backend_pid()")];
    assert!(pids[0] != pids[1] && pids[1] != pids[2] && pids[0] != pids[2], "{pids:?}");

    assert_eq!(a.sql("BEGIN").status, Some('T'));
    a.rows("INSERT INTO t VALUES (2, 'a, open')");
    // The other connection is not inside A's transaction, and answers.
    let answer = b.sql("SELECT count(*) FROM t");
    assert_eq!((answer.rows, answer.status), (s(&["1"]), Some('I')));
    b.rows("BEGIN");
    b.rows("INSERT INTO t VALUES (3, 'b, open')");
    assert_eq!(a.rows("SELECT count(*) FROM t"), s(&["2"]));
    assert_eq!(b.rows("SELECT count(*) FROM t"), s(&["2"]));
    a.rows("COMMIT");
    assert_eq!(b.rows("SELECT count(*) FROM t"), s(&["3"]));
    b.rows("ROLLBACK");
    assert_eq!(c.rows("SELECT id FROM t ORDER BY id"), s(&["1", "2"]));

    a.rows("SET application_name = 'conn-a'");
    assert_eq!(b.rows("SHOW application_name"), s(&[""]));
    a.rows("PREPARE q AS SELECT 10");
    assert_eq!(b.fails("EXECUTE q"), "26000");
    assert_eq!(a.rows("EXECUTE q"), s(&["10"]));
    a.rows("CREATE TEMP TABLE scratch (x int)");
    assert_eq!(b.fails("SELECT * FROM scratch"), "42P01");
}

#[test]
fn a_connection_waits_for_a_row_lock_and_nobody_else_does() {
    let Some(app) = App::cold("lockwait") else { return };
    let (a, b, c) = (app.conn(1), app.conn(2), app.conn(3));
    a.rows("CREATE TABLE t (id int PRIMARY KEY, v int)");
    a.rows("INSERT INTO t VALUES (1, 0), (2, 0)");
    a.rows("BEGIN");
    a.rows("UPDATE t SET v = 1 WHERE id = 1");

    // B wants the row A holds: it waits inside its call.
    let waiting = b.spawn("UPDATE t SET v = v + 10 WHERE id = 1");
    std::thread::sleep(Duration::from_millis(300));
    assert!(waiting.try_recv().is_err(), "B must wait for A's row lock");

    // Everybody else goes on meanwhile: C, and A itself.
    let began = Instant::now();
    assert_eq!(c.rows("SELECT 1"), s(&["1"]));
    assert_eq!(c.rows("UPDATE t SET v = 5 WHERE id = 2 RETURNING v"), s(&["5"]));
    assert_eq!(a.rows("SELECT v FROM t WHERE id = 1"), s(&["1"]));
    assert!(began.elapsed() < Duration::from_secs(2), "a waiting backend held the others up");
    assert_eq!(c.rows("SELECT count(*) FROM pg_locks WHERE NOT granted"), s(&["1"]));

    a.rows("COMMIT");
    let answer = waiting.recv_timeout(Duration::from_secs(10)).expect("B goes on when A commits");
    assert_eq!(answer.error, None);
    assert_eq!(c.rows("SELECT v FROM t WHERE id = 1"), s(&["11"]));
}

#[test]
fn a_deadlock_is_found_and_one_side_gives_way() {
    let Some(app) = App::cold("deadlock") else { return };
    let (a, b) = (app.conn(1), app.conn(2));
    a.rows("CREATE TABLE t (id int PRIMARY KEY, v int)");
    a.rows("INSERT INTO t VALUES (1, 0), (2, 0)");
    a.rows("BEGIN");
    b.rows("BEGIN");
    a.rows("UPDATE t SET v = 1 WHERE id = 1");
    b.rows("UPDATE t SET v = 2 WHERE id = 2");
    let a_waits = a.spawn("UPDATE t SET v = 1 WHERE id = 2");
    std::thread::sleep(Duration::from_millis(200));
    let b_waits = b.spawn("UPDATE t SET v = 2 WHERE id = 1");
    // deadlock_timeout is one second.
    let first = a_waits.recv_timeout(Duration::from_secs(15)).expect("A's statement ends");
    let second = b_waits.recv_timeout(Duration::from_secs(15)).expect("B's statement ends");
    let errors: Vec<_> = [&first, &second].iter().filter_map(|x| x.error.clone()).collect();
    assert_eq!(errors, ["40P01"], "exactly one side is the deadlock victim: {first:?} {second:?}");
}

#[test]
fn timeouts_and_cancel_reach_a_running_backend() {
    let Some(app) = App::cold("timeouts") else { return };
    let (a, b) = (app.conn(1), app.conn(2));

    // statement_timeout ends a statement that sleeps, and one that computes.
    a.rows("SET statement_timeout = 300");
    let began = Instant::now();
    assert_eq!(a.fails("SELECT pg_sleep(30)"), "57014");
    assert_eq!(a.fails("SELECT count(*) FROM generate_series(1, 2000000000)"), "57014");
    assert!(began.elapsed() < Duration::from_secs(10), "{:?}", began.elapsed());
    a.rows("SET statement_timeout = 0");

    // lock_timeout ends a wait for a lock.
    a.rows("CREATE TABLE t (id int PRIMARY KEY)");
    a.rows("INSERT INTO t VALUES (1)");
    a.rows("BEGIN");
    a.rows("SELECT * FROM t WHERE id = 1 FOR UPDATE");
    b.rows("SET lock_timeout = 300");
    assert_eq!(b.fails("SELECT * FROM t WHERE id = 1 FOR UPDATE"), "55P03");
    a.rows("COMMIT");

    // pg_cancel_backend from another connection.
    let pid = a.rows("SELECT pg_backend_pid()").remove(0);
    let sleeping = a.spawn("SELECT pg_sleep(30)");
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(b.rows(&format!("SELECT pg_cancel_backend({pid})")), s(&["t"]));
    let answer = sleeping.recv_timeout(Duration::from_secs(10)).expect("the sleeping statement is cancelled");
    assert_eq!(answer.error.as_deref(), Some("57014"));
    // The connection is still good.
    assert_eq!(a.rows("SELECT 1"), s(&["1"]));
}

#[test]
fn a_slow_query_shares_the_engine_with_other_connections() {
    let Some(app) = App::cold("slow") else { return };
    let (a, b) = (app.conn(1), app.conn(2));
    b.rows("SELECT 1");
    let slow = a.spawn("SELECT count(*) FROM generate_series(1, 30000000)");
    std::thread::sleep(Duration::from_millis(100));
    let mut answered = 0;
    let mut worst = Duration::ZERO;
    while slow.try_recv().is_err() && answered < 200 {
        let began = Instant::now();
        assert_eq!(b.rows("SELECT 1"), s(&["1"]));
        worst = worst.max(began.elapsed());
        answered += 1;
    }
    assert!(answered >= 5, "the slow query left no room: {answered} answers");
    assert!(worst < Duration::from_millis(500), "a fast query waited {worst:?} behind a slow one");
}

/// A backend that sits in a slow file call (deleting a query's temp file,
/// a sync to disk) does not hold the turn: the other connections answer
/// meanwhile. The calls are made slow here; a 600 MB temp file takes that
/// long to delete by itself.
#[test]
fn a_slow_file_call_of_one_backend_does_not_hold_up_the_others() {
    let Some(app) = App::cold("slowfile") else { return };
    let (a, b) = (app.conn(1), app.conn(2));
    b.rows("SELECT 1");
    // The series does not fit in memory: it goes to a temp file, which is
    // deleted when the query ends.
    a.rows("SET work_mem = '64kB'");
    // A backend's pid is its slot plus one.
    let slot: usize = a.rows("SELECT pg_backend_pid()")[0].parse::<usize>().unwrap() - 1;
    let stall = Duration::from_millis(1500);
    app.bundle.pg.as_ref().expect("postgres pool").slow_file_calls(slot, stall);
    let began = Instant::now();
    let slow = a.spawn("SELECT count(*) FROM generate_series(1, 300000)");
    let mut answered = 0;
    let mut worst = Duration::ZERO;
    let answer = loop {
        if let Ok(answer) = slow.try_recv() {
            break answer;
        }
        let asked = Instant::now();
        assert_eq!(b.rows("SELECT 1"), s(&["1"]));
        worst = worst.max(asked.elapsed());
        answered += 1;
    };
    app.bundle.pg.as_ref().expect("postgres pool").slow_file_calls(slot, Duration::ZERO);
    assert_eq!((answer.error, answer.rows), (None, s(&["300000"])));
    assert!(began.elapsed() >= stall, "the query made no slow file call: {:?}", began.elapsed());
    assert!(answered >= 5, "{answered} answers while a backend was in a file call");
    assert!(worst < Duration::from_millis(500), "a fast query waited {worst:?} for another backend's file call");
}

#[test]
fn a_closed_connection_gives_its_backend_to_the_next_one() {
    let Some(app) = App::cold("close") else { return };
    let a = app.conn(1);
    a.rows("CREATE TABLE t (id int)");
    a.rows("PREPARE q AS SELECT 1");
    a.rows("SET application_name = 'first'");
    a.rows("BEGIN");
    a.rows("INSERT INTO t VALUES (1)");
    let pid = a.rows("SELECT pg_backend_pid()");
    a.terminate();

    // The next connection gets the same backend with nothing left in it.
    let b = app.conn(2);
    assert_eq!(b.rows("SELECT pg_backend_pid()"), pid);
    assert_eq!(b.fails("EXECUTE q"), "26000");
    assert_eq!(b.rows("SHOW application_name"), s(&[""]));
    assert_eq!(b.rows("SELECT count(*) FROM t"), s(&["0"]), "the open transaction was rolled back");

    // A connection that vanishes without a word.
    b.rows("BEGIN");
    b.rows("INSERT INTO t VALUES (2)");
    b.hang_up();
    let c = app.conn(3);
    assert_eq!(c.rows("SELECT pg_backend_pid()"), pid);
    assert_eq!(c.rows("SELECT count(*) FROM t"), s(&["0"]));
}

#[test]
fn a_terminated_backend_leaves_and_its_connection_gets_a_new_one() {
    let Some(app) = App::cold("terminate") else { return };
    let (a, b) = (app.conn(1), app.conn(2));
    a.rows("CREATE TABLE t (id int PRIMARY KEY)");
    a.rows("BEGIN");
    a.rows("INSERT INTO t VALUES (1)");
    let pid = a.rows("SELECT pg_backend_pid()").remove(0);
    assert_eq!(b.rows(&format!("SELECT pg_terminate_backend({pid})")), s(&["t"]));

    // A's next statement finds the backend told to go: FATAL, and its
    // transaction and locks are gone.
    assert_eq!(a.fails("SELECT 1"), "57P01");
    assert_eq!(b.rows("SELECT count(*) FROM t"), s(&["0"]));
    assert_eq!(b.rows(&format!("SELECT count(*) FROM pg_stat_activity WHERE pid = {pid}")), s(&["0"]));
    assert_eq!(b.rows("INSERT INTO t VALUES (1) RETURNING id"), s(&["1"]), "no lock of the dead backend is left");

    // The connection carries on with a new backend.
    assert_eq!(a.rows("SELECT count(*) FROM t"), s(&["1"]));
}

/// A backend that exited is replaced in its slot at once: right after the
/// exit nothing else ran, so the slot's static memory is still the dead
/// backend's and has to be replaced, not swapped.
#[test]
fn an_exited_backend_is_replaced_in_its_slot_at_once() {
    let Some(app) = App::cold("replace") else { return };
    let a = app.conn(1);
    for round in 0..3 {
        let pid = a.rows("SELECT pg_backend_pid()").remove(0);
        // Killed from the host's own connection; nothing runs on another
        // backend before the next statement.
        assert_eq!(rows_on_leader(&app, &format!("SELECT pg_terminate_backend({pid})")), s(&["t"]));
        assert_eq!(a.fails("SELECT 1"), "57P01", "round {round}");
        assert_eq!(a.rows("SELECT 1"), s(&["1"]), "round {round}: a new backend in the same slot");
    }
    // And a new connection in a slot whose backend just exited.
    let pid = a.rows("SELECT pg_backend_pid()").remove(0);
    rows_on_leader(&app, &format!("SELECT pg_terminate_backend({pid})"));
    let _ = a.sql("SELECT 1");
    a.hang_up();
    assert_eq!(app.conn(2).rows("SELECT 1"), s(&["1"]));
}

/// A backend that exits in the middle of a call leaves none of its open
/// files behind: the app's image holds the file table, and a wake reopens
/// every file in it.
#[test]
fn an_app_sleeps_and_wakes_after_a_backend_exited() {
    let Some(app) = App::cold("exit-sleep") else { return };
    let a = app.conn(1);
    a.rows("CREATE TABLE t (id int)");
    a.rows("INSERT INTO t VALUES (1)");
    let pid = a.rows("SELECT pg_backend_pid()").remove(0);
    rows_on_leader(&app, &format!("SELECT pg_terminate_backend({pid})"));
    assert_eq!(a.fails("SELECT 1"), "57P01");

    app.bundle.flush_files().expect("flush");
    let images = app
        .bundle
        .dump_all(&app.dir, "deploy", crate::snapshot::never_cancel())
        .expect("dump")
        .expect("no backend is inside a call");
    for (path, bytes) in &images {
        crate::snapshot::write_image(path, bytes, crate::snapshot::never_cancel()).unwrap();
    }
    let memory = app.memory_image();
    let (engine, module, dir) = (app.engine.clone(), app.module.clone(), app.dir.clone());
    std::mem::forget(app);

    let app = App::wake(engine, module, dir, Some(&memory));
    assert_eq!(app.conn(1).rows("SELECT count(*) FROM t"), s(&["1"]));
}

#[test]
fn connections_past_the_last_backend_are_refused() {
    let Some(app) = App::cold("full") else { return };
    let conns: Vec<_> = (1..=super::backends::MAX_BACKENDS as u32).map(|id| app.conn(id)).collect();
    for conn in &conns {
        // Inside a transaction a connection keeps its backend.
        conn.rows("BEGIN");
    }
    let extra = app.conn(100);
    assert_eq!(extra.fails("SELECT 1"), "53300");
    conns[0].terminate();
    assert_eq!(extra.rows("SELECT 1"), s(&["1"]));
}

#[test]
fn notify_reaches_a_listening_connection() {
    let Some(app) = App::cold("notify") else { return };
    let (a, b) = (app.conn(1), app.conn(2));
    a.rows("LISTEN news");
    b.rows("NOTIFY news, 'hello'");
    let answer = a.sql("SELECT 1");
    assert_eq!(answer.notified, s(&["hello"]));
}

#[test]
fn sessions_survive_sleep_and_wake() {
    let Some(app) = App::cold("sleep") else { return };
    let (a, b) = (app.conn(1), app.conn(2));
    a.rows("CREATE TABLE t (id int PRIMARY KEY, v text)");
    a.rows("INSERT INTO t VALUES (1, 'committed')");
    a.rows("PREPARE q AS SELECT v FROM t WHERE id = $1");
    b.rows("BEGIN");
    b.rows("INSERT INTO t VALUES (2, 'open at sleep')");
    b.rows("SET application_name = 'conn-b'");

    // Sleep: flush, image every engine, keep the memory.
    app.bundle.flush_files().expect("flush");
    let images = app
        .bundle
        .dump_all(&app.dir, "deploy", crate::snapshot::never_cancel())
        .expect("dump")
        .expect("no backend is inside a call");
    for (path, bytes) in &images {
        crate::snapshot::write_image(path, bytes, crate::snapshot::never_cancel()).unwrap();
    }
    let memory = app.memory_image();
    let (engine, module, dir) = (app.engine.clone(), app.module.clone(), app.dir.clone());
    // The slot is dropped without a shutdown: its files stay as the image
    // has them.
    std::mem::forget(app);

    let app = App::wake(engine, module, dir, Some(&memory));
    let (a, b) = (app.conn(1), app.conn(2));
    assert_eq!(a.rows("EXECUTE q(1)"), s(&["committed"]), "a prepared statement survives");
    assert_eq!(a.rows("SELECT count(*) FROM t"), s(&["1"]));
    assert_eq!(b.rows("SHOW application_name"), s(&["conn-b"]));
    assert_eq!(b.rows("SELECT count(*) FROM t"), s(&["2"]), "B is still inside its transaction");
    assert_eq!(b.sql("COMMIT").status, Some('I'));
    assert_eq!(a.rows("SELECT count(*) FROM t"), s(&["2"]));
    // And a connection that is new after the wake.
    assert_eq!(app.conn(3).rows("SELECT v FROM t WHERE id = 2"), s(&["open at sleep"]));
}

/// Extended-protocol messages, as a driver sends them.
fn message(kind: u8, body: &[u8]) -> Vec<u8> {
    let mut out = vec![kind];
    out.extend_from_slice(&((body.len() + 4) as u32).to_be_bytes());
    out.extend_from_slice(body);
    out
}

fn parse_message(statement: &str, sql: &str) -> Vec<u8> {
    let mut body = Vec::new();
    body.extend_from_slice(statement.as_bytes());
    body.push(0);
    body.extend_from_slice(sql.as_bytes());
    body.push(0);
    body.extend_from_slice(&0u16.to_be_bytes());
    message(b'P', &body)
}

fn bind_message(portal: &str, statement: &str) -> Vec<u8> {
    let mut body = Vec::new();
    for name in [portal, statement] {
        body.extend_from_slice(name.as_bytes());
        body.push(0);
    }
    // No parameter formats, no parameters, no result formats.
    body.extend_from_slice(&[0, 0, 0, 0, 0, 0]);
    message(b'B', &body)
}

fn execute_message(portal: &str, max_rows: u32) -> Vec<u8> {
    let mut body = portal.as_bytes().to_vec();
    body.push(0);
    body.extend_from_slice(&max_rows.to_be_bytes());
    message(b'E', &body)
}

fn sync_message() -> Vec<u8> {
    message(b'S', &[])
}

/// A named portal of the extended protocol, half read, goes on reading after
/// the app slept and woke.
#[test]
fn a_named_portal_survives_sleep_and_wake() {
    let Some(app) = App::cold("portal") else { return };
    let a = app.conn(1);
    a.rows("CREATE TABLE t (id int PRIMARY KEY)");
    a.rows("INSERT INTO t SELECT generate_series(1, 5)");
    a.rows("BEGIN");
    let first = a.wire(
        [parse_message("ids", "SELECT id FROM t ORDER BY id"), bind_message("p", "ids"), execute_message("p", 2), sync_message()].concat(),
    );
    assert_eq!((first.error, first.rows, first.status), (None, s(&["1", "2"]), Some('T')));

    app.bundle.flush_files().expect("flush");
    let images = app
        .bundle
        .dump_all(&app.dir, "deploy", crate::snapshot::never_cancel())
        .expect("dump")
        .expect("no backend is inside a call");
    for (path, bytes) in &images {
        crate::snapshot::write_image(path, bytes, crate::snapshot::never_cancel()).unwrap();
    }
    let memory = app.memory_image();
    let (engine, module, dir) = (app.engine.clone(), app.module.clone(), app.dir.clone());
    std::mem::forget(app);

    let app = App::wake(engine, module, dir, Some(&memory));
    let a = app.conn(1);
    let next = a.wire([execute_message("p", 2), sync_message()].concat());
    assert_eq!((next.error, next.rows, next.status), (None, s(&["3", "4"]), Some('T')), "the portal goes on");
    let rest = a.wire([execute_message("p", 0), sync_message()].concat());
    assert_eq!((rest.error, rest.rows), (None, s(&["5"])));
    // The prepared statement is there too.
    let again = a.wire([bind_message("q", "ids"), execute_message("q", 1), sync_message()].concat());
    assert_eq!((again.error, again.rows), (None, s(&["1"])));
    assert_eq!(a.sql("COMMIT").status, Some('I'));
}

/// Every backend keeps its own copy of the module's writable static memory,
/// from `pgl_private_start` on. Data before it would be one copy for all of
/// them: the marker must be the first byte of .data (the last data segment).
#[test]
fn the_private_range_starts_at_the_first_writable_byte() {
    let Some(toolchain) = crate::merge::find_toolchain() else { return };
    let Ok(wasm) = std::fs::read(toolchain.join(crate::merge::POSTGRES_OWN_WASM)) else {
        eprintln!("skip: {} is not in the toolchain", crate::merge::POSTGRES_OWN_WASM);
        return;
    };
    let mut last = None;
    for payload in wasmparser::Parser::new(0).parse_all(&wasm) {
        if let wasmparser::Payload::DataSection(reader) = payload.unwrap() {
            for data in reader {
                let data = data.unwrap();
                if let wasmparser::DataKind::Active { offset_expr, .. } = data.kind {
                    if let Ok(wasmparser::Operator::I32Const { value }) = offset_expr.get_operators_reader().read() {
                        last = Some((value as u32, data.data[..4].to_vec()));
                    }
                }
            }
        }
    }
    let (at, first) = last.expect("postgres has data segments");
    assert_eq!(first, [0x50, 0x4c, 0, 0], ".data at {at:#x} does not start with pgl_private_start_marker");
}

/// `postgresql.conf` and `ALTER SYSTEM` reach every backend. Attached
/// backends run with the leader's settings, as an exec'd child of a
/// postmaster does, so a change that needs a restart waits for one.
#[test]
fn the_config_file_reaches_every_backend() {
    let settings = "SELECT name || '=' || setting || ' ' || source FROM pg_settings \
                    WHERE name IN ('max_connections', 'maintenance_work_mem', 'max_wal_size', 'TimeZone') ORDER BY name";
    // Every one from a config file (`postgresql.conf`, `ALTER SYSTEM`'s
    // `postgresql.auto.conf`), none a default.
    let want = |max_connections: &str| {
        vec![
            // The build has no time zone database: GMT, from the host's settings.
            "TimeZone=GMT configuration file".to_string(),
            "maintenance_work_mem=16384 configuration file".to_string(),
            format!("max_connections={max_connections} configuration file"),
            "max_wal_size=1024 configuration file".to_string(),
        ]
    };
    let Some(app) = App::cold("config") else { return };
    assert_eq!(rows_on_leader(&app, settings), want("16"), "first boot, the leader");
    assert_eq!(app.conn(1).rows(settings), want("16"), "first boot, an attached backend");

    app.conn(1).rows("ALTER SYSTEM SET max_connections = 20");
    // A backend that attaches now runs with the leader's 16 (it would not
    // attach at all with 20: its shared memory is sized for 16).
    assert_eq!(app.conn(2).rows("SHOW max_connections"), s(&["16"]), "needs a restart");

    let (engine, module, dir) = (app.engine.clone(), app.module.clone(), app.dir.clone());
    app.bundle.prepare_drop();
    std::mem::forget(app);
    let app = App::wake(engine, module, dir, None);
    assert_eq!(rows_on_leader(&app, settings), want("20"), "after a restart, the leader");
    assert_eq!(app.conn(1).rows(settings), want("20"), "after a restart, an attached backend");
}

fn rows_on_leader(app: &App, sql: &str) -> Vec<String> {
    let reply = call(&app.bundle, "wire", vec![("bytes".into(), Value::Bytes(super::pgwire::encode_query(sql)))]).unwrap();
    let answer = parse(&reply);
    assert_eq!(answer.error, None, "leader: {sql}");
    answer.rows
}

/// A connection runs with Postgres' default `search_path`: what it creates
/// goes to `public`, and a session reset comes back to it.
#[test]
fn a_connection_creates_its_tables_in_public() {
    let Some(app) = App::cold("public") else { return };
    let (a, b) = (app.conn(1), app.conn(2));
    assert_eq!(a.rows("SHOW search_path"), s(&["\"$user\", public"]));
    a.rows("CREATE TABLE made_here (id int)");
    assert_eq!(a.rows("SELECT schemaname FROM pg_tables WHERE tablename = 'made_here'"), s(&["public"]));
    assert_eq!(b.rows("SELECT count(*) FROM public.made_here"), s(&["0"]));
    b.rows("SET search_path TO pg_catalog");
    b.rows("DISCARD ALL");
    assert_eq!(b.rows("SHOW search_path"), s(&["\"$user\", public"]), "a reset comes back to the default");
    // The host's own statements (the leader) see the same tables.
    assert_eq!(rows_on_leader(&app, "SELECT count(*) FROM made_here"), s(&["0"]));
}
