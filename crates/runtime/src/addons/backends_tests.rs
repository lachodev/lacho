//! Postgres with a backend per connection, through the path a guest's
//! connections take: `AddonBundle::run_op` with the connection named.

use std::path::PathBuf;
use std::sync::mpsc;
use std::sync::atomic::Ordering;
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

/// A connection that starts (its backend attaches, then loads what its
/// first statement needs) shares the engine as a running statement does:
/// the other connections are answered meanwhile, not after the start. The
/// starting backend's file calls are made slow here, on its turn, as code
/// that runs slowly on a busy machine; the start then takes seconds.
#[test]
fn a_starting_connection_does_not_hold_up_the_others() {
    let Some(app) = App::cold("slowstart") else { return };
    let b = app.conn(1);
    assert_eq!(b.rows("SELECT pg_backend_pid()"), s(&["2"]));
    let pool = app.bundle.pg.as_ref().expect("postgres pool");
    // The next connection's backend is the one of slot 2 (pid 3).
    pool.slow_file_calls_on_turn(2, Duration::from_millis(2));
    let began = Instant::now();
    let starting = app.conn(2).spawn("SELECT pg_backend_pid()");
    let mut answered = 0;
    let mut worst = Duration::ZERO;
    let answer = loop {
        if let Ok(answer) = starting.try_recv() {
            break answer;
        }
        let asked = Instant::now();
        assert_eq!(b.rows("SELECT 1"), s(&["1"]));
        worst = worst.max(asked.elapsed());
        answered += 1;
    };
    let start = began.elapsed();
    pool.slow_file_calls_on_turn(2, Duration::ZERO);
    assert_eq!((answer.error, answer.rows), (None, s(&["3"])));
    assert!(start >= Duration::from_millis(1000), "the start made few file calls: {start:?}");
    assert!(answered >= 5, "{answered} answers while a connection started");
    assert!(worst < Duration::from_millis(500), "a fast query waited {worst:?} for a connection to start");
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

#[test]
fn an_idle_backend_told_to_terminate_lets_go_of_its_locks_at_once() {
    let Some(app) = App::cold("terminate-idle") else { return };
    let (a, b, c) = (app.conn(1), app.conn(2), app.conn(3));
    a.rows("CREATE TABLE t (id int PRIMARY KEY, v int)");
    a.rows("INSERT INTO t VALUES (1, 0)");
    a.rows("BEGIN");
    a.rows("UPDATE t SET v = 1 WHERE id = 1");
    let pid = a.rows("SELECT pg_backend_pid()").remove(0);
    // C waits for A's row lock; A sits idle in its transaction.
    let waiting = c.spawn("UPDATE t SET v = 2 WHERE id = 1 RETURNING v");
    assert!(waiting.recv_timeout(Duration::from_millis(500)).is_err(), "C waits for A");
    assert_eq!(b.rows(&format!("SELECT pg_terminate_backend({pid})")), s(&["t"]));
    // As a backend waiting for its client: it ends now, not at its next
    // statement, and its transaction and locks go with it.
    let answer = waiting.recv_timeout(Duration::from_secs(10)).expect("C gets the row once A is gone");
    assert_eq!((answer.error, answer.rows), (None, s(&["2"])));
    assert_eq!(b.rows(&format!("SELECT count(*) FROM pg_stat_activity WHERE pid = {pid}")), s(&["0"]));
    assert_eq!(a.fails("SELECT 1"), "57P01");
    assert_eq!(a.rows("SELECT v FROM t"), s(&["2"]), "A carries on with a new backend");
}

#[test]
fn a_backend_that_signals_itself_takes_the_signal_at_once() {
    let Some(app) = App::cold("signal-self") else { return };
    let (a, b) = (app.conn(1), app.conn(2));
    // Cancelling itself cancels the statement that sent it.
    assert_eq!(a.fails("SELECT pg_cancel_backend(pg_backend_pid()), pg_sleep(5)"), "57014");
    assert_eq!(a.rows("SELECT 1"), s(&["1"]));
    // Terminating itself ends it there, with its locks.
    a.rows("SELECT pg_advisory_lock(42)");
    let waiting = b.spawn("SELECT pg_advisory_lock(42)");
    assert!(waiting.recv_timeout(Duration::from_millis(500)).is_err(), "B waits for A");
    assert_eq!(a.fails("SELECT pg_terminate_backend(pg_backend_pid())"), "57P01");
    let answer = waiting.recv_timeout(Duration::from_secs(10)).expect("B gets the lock once A is gone");
    assert_eq!(answer.error, None);
    assert_eq!(a.rows("SELECT 1"), s(&["1"]), "A carries on with a new backend");
}

#[test]
fn a_cancel_sent_to_an_idle_backend_cancels_nothing() {
    let Some(app) = App::cold("cancel-idle") else { return };
    let (a, b) = (app.conn(1), app.conn(2));
    let pid = a.rows("SELECT pg_backend_pid()").remove(0);
    assert_eq!(b.rows(&format!("SELECT pg_cancel_backend({pid})")), s(&["t"]));
    // Nothing ran when it came: the next statement is not cancelled.
    assert_eq!(a.rows("SELECT 1"), s(&["1"]));
    a.rows("BEGIN");
    assert_eq!(b.rows(&format!("SELECT pg_cancel_backend({pid})")), s(&["t"]));
    assert_eq!(a.rows("SELECT 2"), s(&["2"]));
    assert_eq!(a.sql("COMMIT").status, Some('I'));
}

/// Recursion with no end stops at `max_stack_depth` with an error, as
/// Postgres promises, and the backend is sound after it.
#[test]
fn runaway_recursion_ends_in_an_error() {
    let Some(app) = App::cold("stack-depth") else { return };
    let (a, b) = (app.conn(1), app.conn(2));
    a.rows("CREATE TABLE t (id int PRIMARY KEY, v text)");
    a.rows("INSERT INTO t SELECT g, 'row ' || g FROM generate_series(1, 1000) g");
    a.rows("CREATE FUNCTION down(n int) RETURNS int LANGUAGE plpgsql AS $$ BEGIN RETURN down(n + 1); END $$");
    assert_eq!(a.fails("SELECT down(0)"), "54001");
    a.rows("CREATE FUNCTION sql_down(n int) RETURNS int LANGUAGE sql AS 'SELECT sql_down(n + 1)'");
    assert_eq!(a.fails("SELECT sql_down(0)"), "54001");
    // Nothing of A's or anyone's was overwritten.
    assert_eq!(a.rows("SELECT count(*) FROM t WHERE v = 'row ' || id"), s(&["1000"]));
    assert_eq!(a.rows("SELECT v FROM t WHERE id = 777"), s(&["row 777"]));
    assert_eq!(b.rows("SELECT sum(id)::text FROM t"), s(&["500500"]));
    assert_eq!(a.rows("SHOW work_mem"), b.rows("SHOW work_mem"));
}

/// What Postgres' isolation test subxid-overflow runs: a hundred nested
/// PL/pgSQL calls, each with an exception block (a subtransaction).
#[test]
fn a_hundred_nested_calls_with_subtransactions_run() {
    let Some(app) = App::cold("nested-subxacts") else { return };
    let a = app.conn(1);
    a.rows("CREATE TABLE subxids (subx int, val int)");
    a.rows("INSERT INTO subxids VALUES (0, 0)");
    a.rows(
        "CREATE FUNCTION gen_subxids(n int) RETURNS void LANGUAGE plpgsql AS $$
         BEGIN
           IF n <= 0 THEN UPDATE subxids SET val = 1 WHERE subx = 0; RETURN;
           ELSE PERFORM gen_subxids(n - 1); RETURN;
           END IF;
         EXCEPTION WHEN raise_exception THEN NULL;
         END $$",
    );
    a.rows("BEGIN");
    assert_eq!(a.sql("SELECT gen_subxids(100)").error, None);
    a.rows("COMMIT");
    assert_eq!(a.rows("SELECT val FROM subxids WHERE subx = 0"), s(&["1"]));
}

/// The startup packet and the password message of a client, as libpq sends
/// them: what the backend answered to both.
fn connect(conn: &Conn, settings: &[(&str, &str)]) -> Answer {
    let mut body = 196608u32.to_be_bytes().to_vec();
    for (name, value) in [("user", "postgres"), ("database", "template1")].iter().chain(settings) {
        body.extend_from_slice(name.as_bytes());
        body.push(0);
        body.extend_from_slice(value.as_bytes());
        body.push(0);
    }
    body.push(0);
    let mut packet = (body.len() as u32 + 4).to_be_bytes().to_vec();
    packet.extend_from_slice(&body);
    let first = conn.wire(packet);
    if first.error.is_some() {
        return first;
    }
    conn.wire(message(b'p', b"md5a4f1e2b3c4d5e6f708192a3b4c5d6e7f\0"))
}

/// The `BackendKeyData` (pid, secret key) in a startup reply.
fn backend_key(reply: &[u8]) -> Option<(u32, u32)> {
    let mut rest = reply;
    while rest.len() >= 5 {
        let len = u32::from_be_bytes(rest[1..5].try_into().unwrap()) as usize;
        if rest[0] == b'K' && len == 12 {
            return Some((u32::from_be_bytes(rest[5..9].try_into().unwrap()), u32::from_be_bytes(rest[9..13].try_into().unwrap())));
        }
        rest = &rest[1 + len..];
    }
    None
}

/// A connection from the app is in without a password: the reply to its
/// startup packet is the whole welcome, down to ReadyForQuery. (A client
/// with no password configured, such as a default `tokio-postgres` or
/// `sqlx` setup, gives up when it is asked for one.)
#[test]
fn a_connection_is_in_without_a_password() {
    let Some(app) = App::cold("no-password") else { return };
    let a = app.conn(1);
    let mut body = 196608u32.to_be_bytes().to_vec();
    for (name, value) in [("user", "postgres"), ("database", "postgres")] {
        body.extend_from_slice(name.as_bytes());
        body.push(0);
        body.extend_from_slice(value.as_bytes());
        body.push(0);
    }
    body.push(0);
    let mut packet = (body.len() as u32 + 4).to_be_bytes().to_vec();
    packet.extend_from_slice(&body);
    let reply = call(&app.bundle, "wire", vec![("bytes".into(), Value::Bytes(packet)), ("conn".into(), Value::Integer(1))]).unwrap();
    // AuthenticationOk first; no request for a password anywhere.
    assert_eq!(&reply[..9], &[b'R', 0, 0, 0, 8, 0, 0, 0, 0], "the reply starts with AuthenticationOk");
    let mut kinds = Vec::new();
    let mut rest = &reply[..];
    while rest.len() >= 5 {
        let len = u32::from_be_bytes(rest[1..5].try_into().unwrap()) as usize;
        kinds.push(rest[0]);
        rest = &rest[1 + len..];
    }
    assert_eq!(kinds.iter().filter(|k| **k == b'R').count(), 1, "one authentication message");
    assert!(backend_key(&reply).is_some(), "the welcome has the backend's key");
    assert_eq!(parse(&reply).status, Some('I'), "and ends ready for a query");
    assert_eq!(a.rows("SELECT current_user"), s(&["postgres"]));
}

/// A client that prefers TLS asks for it before its startup packet (libpq
/// and `sqlx` with a TLS feature do by default). It is told no, as a
/// Postgres without TLS tells it, and goes on in the clear on that connection.
#[test]
fn a_request_for_tls_is_declined_and_the_connection_goes_on() {
    let Some(app) = App::cold("tls-request") else { return };
    let a = app.conn(1);
    for request in [80877103u32, 80877104] {
        let mut packet = 8u32.to_be_bytes().to_vec();
        packet.extend_from_slice(&request.to_be_bytes());
        let reply = call(&app.bundle, "wire", vec![("bytes".into(), Value::Bytes(packet)), ("conn".into(), Value::Integer(1))]).unwrap();
        assert_eq!(reply, b"N", "request {request}");
    }
    let answer = connect(&a, &[]);
    assert_eq!((answer.error, answer.status), (None, Some('I')));
    assert_eq!(a.rows("SELECT 1"), s(&["1"]));
}

/// A client's cancel request, on a connection of its own as libpq, pgx and
/// psycopg send it, stops the statement of the backend it names, and only
/// with that backend's secret key.
#[test]
fn a_cancel_request_stops_the_statement_it_names() {
    let Some(app) = App::cold("cancel-request") else { return };
    let a = app.conn(1);
    let mut body = 196608u32.to_be_bytes().to_vec();
    for (name, value) in [("user", "postgres"), ("database", "template1")] {
        body.extend_from_slice(name.as_bytes());
        body.push(0);
        body.extend_from_slice(value.as_bytes());
        body.push(0);
    }
    body.push(0);
    let mut packet = (body.len() as u32 + 4).to_be_bytes().to_vec();
    packet.extend_from_slice(&body);
    let first = call(&app.bundle, "wire", vec![("bytes".into(), Value::Bytes(packet)), ("conn".into(), Value::Integer(1))]).unwrap();
    let mut startup = first.clone();
    if parse(&first).status.is_none() {
        startup.extend(call(&app.bundle, "wire", vec![("bytes".into(), Value::Bytes(message(b'p', b"md5a4f1e2b3c4d5e6f708192a3b4c5d6e7f\0"))), ("conn".into(), Value::Integer(1))]).unwrap());
    }
    let (pid, key) = backend_key(&startup).expect("the startup reply has the backend's key");
    assert_eq!(a.rows("SELECT pg_backend_pid()"), s(&[&pid.to_string()]));
    let cancel = |conn: u32, key: u32| {
        let mut packet = vec![0, 0, 0, 16, 0x04, 0xd2, 0x16, 0x2e];
        packet.extend_from_slice(&pid.to_be_bytes());
        packet.extend_from_slice(&key.to_be_bytes());
        let reply = call(&app.bundle, "wire", vec![("bytes".into(), Value::Bytes(packet)), ("conn".into(), Value::Integer(conn as i64))]).unwrap();
        // The server answers a cancel request with nothing and closes.
        assert!(reply.is_empty(), "a cancel request got an answer: {:?}", String::from_utf8_lossy(&reply));
        app.conn(conn).hang_up();
    };
    // A wrong key does nothing.
    let sleeping = a.spawn("SELECT pg_sleep(3)");
    std::thread::sleep(Duration::from_millis(300));
    cancel(2, key ^ 1);
    let answer = sleeping.recv_timeout(Duration::from_secs(20)).expect("the sleep ended");
    assert_eq!(answer.error, None, "cancelled with a wrong key");
    // The right one stops it.
    let started = Instant::now();
    let sleeping = a.spawn("SELECT pg_sleep(30)");
    std::thread::sleep(Duration::from_millis(300));
    cancel(3, key);
    let answer = sleeping.recv_timeout(Duration::from_secs(20)).expect("the cancelled sleep ended");
    assert_eq!(answer.error.as_deref(), Some("57014"), "the statement was cancelled");
    assert!(started.elapsed() < Duration::from_secs(10), "cancelled late: {:?}", started.elapsed());
    // The connection goes on.
    assert_eq!(a.rows("SELECT 1"), s(&["1"]));
}

#[test]
fn startup_settings_apply_and_stay_with_their_connection() {
    let Some(app) = App::cold("startup-settings") else { return };
    // The server's settings, as every backend starts with them.
    let names = ["DateStyle", "TimeZone", "application_name", "work_mem", "statement_timeout"];
    let server: Vec<Vec<String>> = names.iter().map(|n| rows_on_leader(&app, &format!("SHOW {n}"))).collect();
    assert_ne!(server[0], s(&["Postgres, MDY"]));
    assert_ne!(server[3], s(&["8MB"]));
    let a = app.conn(1);
    let answer = connect(
        &a,
        &[
            ("DateStyle", "Postgres, MDY"),
            ("TimeZone", "America/Los_Angeles"),
            ("application_name", "app-a"),
            ("options", "-c work_mem=8MB --statement_timeout=5s"),
        ],
    );
    assert_eq!((answer.error, answer.status), (None, Some('I')));
    assert_eq!(a.rows("SELECT '2008-12-23'::date::text"), s(&["12-23-2008"]));
    assert_eq!(a.rows("SHOW TimeZone"), s(&["America/Los_Angeles"]));
    assert_eq!(a.rows("SHOW application_name"), s(&["app-a"]));
    assert_eq!(a.rows("SHOW work_mem"), s(&["8MB"]));
    assert_eq!(a.rows("SHOW statement_timeout"), s(&["5s"]));
    // RESET goes back to what the connection started with.
    a.rows("SET DateStyle = 'ISO, DMY'");
    a.rows("RESET DateStyle");
    assert_eq!(a.rows("SHOW DateStyle"), s(&["Postgres, MDY"]));
    let pid = a.rows("SELECT pg_backend_pid()");
    a.terminate();

    // The next connection on that backend starts from the server's settings.
    let b = app.conn(2);
    let answer = connect(&b, &[]);
    assert_eq!((answer.error, answer.status), (None, Some('I')));
    assert_eq!(b.rows("SELECT pg_backend_pid()"), pid, "the same backend");
    for (name, value) in names.iter().zip(&server) {
        assert_eq!(&b.rows(&format!("SHOW {name}")), value, "{name}");
    }
    b.rows("RESET ALL");
    assert_eq!(b.rows("SHOW DateStyle"), server[0]);
}

#[test]
fn a_bad_startup_setting_ends_the_connection() {
    let Some(app) = App::cold("startup-bad") else { return };
    let a = app.conn(1);
    assert_eq!(connect(&a, &[("no_such_setting", "1")]).error.as_deref(), Some("42704"));
    assert_eq!(connect(&app.conn(2), &[("DateStyle", "nonsense")]).error.as_deref(), Some("22023"));
    // The backends that refused them are replaced; the next one works.
    let c = app.conn(3);
    assert_eq!(connect(&c, &[]).error, None);
    assert_eq!(c.rows("SELECT 1"), s(&["1"]));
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
        crate::snapshot::commit_image(path, bytes, crate::snapshot::never_cancel()).unwrap();
    }
    let memory = app.memory_image();
    let (engine, module, dir) = (app.engine.clone(), app.module.clone(), app.dir.clone());
    std::mem::forget(app);

    let app = App::wake(engine, module, dir, Some(&memory));
    assert_eq!(app.conn(1).rows("SELECT count(*) FROM t"), s(&["1"]));
}

/// Named time zones work: the engine has its time zone database.
#[test]
fn a_connection_uses_a_named_time_zone() {
    let Some(app) = App::cold("tz") else { return };
    let a = app.conn(1);
    assert_eq!(a.rows("SHOW TimeZone"), s(&["UTC"]));
    a.rows("SET TIME ZONE 'Europe/Istanbul'");
    assert_eq!(a.rows("SELECT '2026-01-01 00:00:00+00'::timestamptz::text"), s(&["2026-01-01 03:00:00+03"]));
    a.rows("SET TIME ZONE 'America/New_York'");
    assert_eq!(a.rows("SELECT '2026-07-01 12:00:00+00'::timestamptz::text"), s(&["2026-07-01 08:00:00-04"]));
    assert_eq!(rows_on_leader(&app, "SELECT count(*) > 300 FROM pg_timezone_names"), s(&["t"]));
}

/// An app's time zone files are its own. Its SQL can write anywhere in its
/// directory, a zone file too, and that changes no file of the toolchain's,
/// which the other apps got theirs from.
#[test]
fn an_apps_time_zone_files_are_its_own() {
    let Some(app) = App::cold("tz-own") else { return };
    let a = app.conn(1);
    let zone = "share/postgresql/timezone/Antarctica/Troll";
    let ours = app.dir.join("postgres/pglite").join(zone);
    let theirs = crate::merge::find_toolchain().unwrap().join(crate::merge::POSTGRES_OWN_PREFIX).join(zone);
    let before = std::fs::read(&theirs).unwrap();
    assert_eq!(std::fs::read(&ours).unwrap(), before);
    // Checked before the write: a shared file would be changed for good.
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        assert_eq!(std::fs::metadata(&ours).unwrap().nlink(), 1, "the app's zone file has another name");
    }
    assert_eq!(a.sql(&format!("COPY (SELECT 'the app wrote this') TO '/tmp/pglite/{zone}'")).error, None);
    assert_eq!(std::fs::read(&ours).unwrap(), b"the app wrote this\n");
    assert_eq!(std::fs::read(&theirs).unwrap(), before);
}

/// A backend that exits leaves its heap to the next one: the app's memory
/// does not grow with every exit, and that holds after a sleep and wake.
#[test]
fn exited_backends_leave_their_heap_to_the_next_ones() {
    fn exits(app: &App, a: &Conn, n: usize) {
        for _ in 0..n {
            let pid = a.rows("SELECT pg_backend_pid()").remove(0);
            rows_on_leader(app, &format!("SELECT pg_terminate_backend({pid})"));
            assert_eq!(a.fails("SELECT 1"), "57P01");
            assert_eq!(a.rows("SELECT count(*) FROM items WHERE name LIKE 'item 1%'"), s(&["1111"]));
        }
    }
    let Some(app) = App::cold("heaps") else { return };
    let mem = |app: &App| app.memory.memory.data().len();
    rows_on_leader(&app, "CREATE TABLE items (id int PRIMARY KEY, name text)");
    rows_on_leader(&app, "INSERT INTO items SELECT g, 'item ' || g FROM generate_series(1, 2000) g");
    let a = app.conn(1);
    exits(&app, &a, 3);
    let before = mem(&app);
    exits(&app, &a, 10);
    let grown = mem(&app) - before;
    assert!(grown <= 1 << 20, "10 backend exits grew the memory by {} KiB", grown / 1024);

    app.bundle.flush_files().expect("flush");
    let images = app
        .bundle
        .dump_all(&app.dir, "deploy", crate::snapshot::never_cancel())
        .expect("dump")
        .expect("no backend is inside a call");
    for (path, bytes) in &images {
        crate::snapshot::commit_image(path, bytes, crate::snapshot::never_cancel()).unwrap();
    }
    let memory = app.memory_image();
    let (engine, module, dir) = (app.engine.clone(), app.module.clone(), app.dir.clone());
    std::mem::forget(app);
    let app = App::wake(engine, module, dir, Some(&memory));
    let a = app.conn(1);
    exits(&app, &a, 2);
    let before = mem(&app);
    exits(&app, &a, 10);
    let grown = mem(&app) - before;
    assert!(grown <= 1 << 20, "after a wake, 10 backend exits grew the memory by {} KiB", grown / 1024);
}

/// A connection whose client hung up while it waited for a lock does not
/// wait on: its statement is cancelled, the app can sleep, and the lock
/// holder's open transaction comes through sleep and wake.
#[test]
fn a_hung_up_waiter_lets_the_app_sleep() {
    let Some(app) = App::cold("waiter") else { return };
    let (a, b) = (app.conn(1), app.conn(2));
    a.rows("CREATE TABLE t (id int PRIMARY KEY, v int)");
    a.rows("INSERT INTO t VALUES (1, 1)");
    a.rows("BEGIN");
    a.rows("UPDATE t SET v = 2 WHERE id = 1");
    let waiting = b.spawn("UPDATE t SET v = 3 WHERE id = 1");
    std::thread::sleep(Duration::from_millis(300));
    assert!(waiting.try_recv().is_err(), "B waits for A's row lock");
    let dump = |app: &App| app.bundle.dump_all(&app.dir, "deploy", crate::snapshot::never_cancel()).expect("dump");
    assert!(dump(&app).is_none(), "no image while a backend is inside a call");

    // B's client goes away.
    b.hang_up();
    let answer = waiting.recv_timeout(Duration::from_secs(5)).expect("B's wait ends once its client is gone");
    assert_eq!(answer.error.as_deref(), Some("57014"), "B's statement is cancelled");

    app.bundle.flush_files().expect("flush");
    let images = dump(&app).expect("the app can be imaged now");
    for (path, bytes) in &images {
        crate::snapshot::commit_image(path, bytes, crate::snapshot::never_cancel()).unwrap();
    }
    let memory = app.memory_image();
    let (engine, module, dir) = (app.engine.clone(), app.module.clone(), app.dir.clone());
    std::mem::forget(app);
    let app = App::wake(engine, module, dir, Some(&memory));
    let a = app.conn(1);
    assert_eq!(a.rows("SELECT v FROM t"), s(&["2"]), "A is still inside its transaction");
    assert_eq!(a.sql("COMMIT").status, Some('I'));
    // The next connections are not touched by B's cancel.
    for id in 3..6 {
        assert_eq!(app.conn(id).rows("SELECT v FROM t"), s(&["2"]));
    }
}

/// Load: six connections move money between accounts at once while two
/// check the books. Every snapshot sums to the same total, every transfer
/// commits exactly once, and no error but a deadlock (retried) shows up.
#[test]
fn concurrent_transfers_keep_the_books_balanced() {
    const WRITERS: u32 = 6;
    const TRANSFERS: u32 = 150;
    const ACCOUNTS: u32 = 100;
    let Some(app) = App::cold("load") else { return };
    rows_on_leader(&app, "CREATE TABLE accounts (id int PRIMARY KEY, balance bigint NOT NULL)");
    rows_on_leader(&app, &format!("INSERT INTO accounts SELECT g, 1000 FROM generate_series(1, {ACCOUNTS}) g"));
    rows_on_leader(&app, "CREATE TABLE transfers (writer int, n int, PRIMARY KEY (writer, n))");
    let total = (ACCOUNTS * 1000).to_string();
    let done = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let started = Instant::now();
    let writers: Vec<_> = (0..WRITERS)
        .map(|w| {
            let c = app.conn(w + 1);
            std::thread::spawn(move || {
                let mut seed = 0x9e37_79b9u32.wrapping_mul(w + 1);
                let mut next = || {
                    seed ^= seed << 13;
                    seed ^= seed >> 17;
                    seed ^= seed << 5;
                    seed
                };
                let (mut deadlocks, mut worst) = (0, Duration::ZERO);
                for n in 0..TRANSFERS {
                    let (from, to, amount) = (next() % ACCOUNTS + 1, next() % ACCOUNTS + 1, next() % 50 + 1);
                    loop {
                        let began = Instant::now();
                        let sql = format!(
                            "BEGIN; UPDATE accounts SET balance = balance - {amount} WHERE id = {from}; \
                             UPDATE accounts SET balance = balance + {amount} WHERE id = {to}; \
                             INSERT INTO transfers VALUES ({w}, {n}); COMMIT;"
                        );
                        let answer = c.sql(&sql);
                        worst = worst.max(began.elapsed());
                        match answer.error.as_deref() {
                            None => break,
                            Some("40P01") => {
                                deadlocks += 1;
                                assert_eq!(c.sql("ROLLBACK").error, None);
                            }
                            Some(e) => panic!("writer {w}, transfer {n}: {e}"),
                        }
                    }
                }
                (deadlocks, worst)
            })
        })
        .collect();
    let readers: Vec<_> = (0..2)
        .map(|r| {
            let (c, done, total) = (app.conn(100 + r), Arc::clone(&done), total.clone());
            std::thread::spawn(move || {
                let mut checks = 0;
                while !done.load(Ordering::Acquire) {
                    let answer = c.sql("BEGIN ISOLATION LEVEL REPEATABLE READ; SELECT sum(balance)::text FROM accounts; COMMIT;");
                    assert_eq!(answer.error, None);
                    assert_eq!(answer.rows, vec![total.clone()], "a snapshot that does not add up");
                    checks += 1;
                }
                checks
            })
        })
        .collect();
    let mut deadlocks = 0;
    let mut worst = Duration::ZERO;
    for w in writers {
        let (d, t) = w.join().expect("writer");
        deadlocks += d;
        worst = worst.max(t);
    }
    let took = started.elapsed();
    done.store(true, Ordering::Release);
    let checks: u32 = readers.into_iter().map(|r| r.join().expect("reader")).sum();
    let transfers = WRITERS * TRANSFERS;
    eprintln!(
        "load: {transfers} transfers in {took:.2?} ({:.0}/s), {deadlocks} deadlocks retried, slowest {worst:.2?}; {checks} snapshot checks",
        transfers as f64 / took.as_secs_f64()
    );
    assert_eq!(rows_on_leader(&app, "SELECT sum(balance)::text FROM accounts"), vec![total]);
    assert_eq!(rows_on_leader(&app, "SELECT count(*) FROM transfers"), vec![transfers.to_string()]);
    assert!(checks > 0);
}

/// Past the last backend a connection waits for one, as a client of a
/// connection pool waits, instead of failing: it is served as soon as
/// another connection closes.
#[test]
fn a_connection_past_the_last_backend_waits_for_one() {
    let Some(app) = App::cold("full") else { return };
    let conns: Vec<_> = (1..=super::backends::MAX_BACKENDS as u32).map(|id| app.conn(id)).collect();
    for conn in &conns {
        // Inside a transaction a connection keeps its backend.
        conn.rows("BEGIN");
    }
    let waiting = app.conn(100).spawn("SELECT 1");
    std::thread::sleep(Duration::from_millis(500));
    assert!(waiting.try_recv().is_err(), "answered while every backend served another connection");
    conns[0].terminate();
    let answer = waiting.recv_timeout(Duration::from_secs(10)).expect("served once a backend was free");
    assert_eq!((answer.error, answer.rows), (None, s(&["1"])));
}

/// A normal close, with or without a Terminate, inside a transaction or
/// not, resets the session without a notice or warning (Postgres would log
/// each one: a log line per connection), and what was left open is rolled
/// back.
#[test]
fn closing_a_connection_draws_no_warning() {
    let Some(app) = App::cold("quiet-close") else { return };
    let pool = app.bundle.pg.as_ref().expect("postgres backends");
    app.conn(1).rows("CREATE TABLE t (v int)");
    let before = pool.reset_notices();
    let mut id = 2;
    let mut next = || {
        id += 1;
        app.conn(id)
    };
    // Idle, then hung up / terminated.
    let c = next();
    c.rows("SELECT 1");
    c.hang_up();
    let c = next();
    c.rows("SELECT 1");
    c.terminate();
    // Inside a transaction.
    let c = next();
    c.rows("BEGIN");
    c.rows("INSERT INTO t VALUES (1)");
    c.hang_up();
    let c = next();
    c.rows("BEGIN");
    c.rows("INSERT INTO t VALUES (2)");
    c.terminate();
    // Inside a failed transaction.
    let c = next();
    c.rows("BEGIN");
    c.fails("SELECT * FROM missing");
    c.hang_up();
    // A transaction opened in the same packet as the Terminate.
    let c = next();
    let mut bytes = super::pgwire::encode_query("BEGIN; INSERT INTO t VALUES (3)");
    bytes.extend_from_slice(&[b'X', 0, 0, 0, 4]);
    c.wire(bytes);
    // Never used.
    let c = next();
    c.hang_up();
    assert_eq!(pool.reset_notices() - before, 0, "a session reset drew a notice or warning");
    let c = next();
    assert_eq!(c.rows("SELECT count(*) FROM t"), s(&["0"]), "what a closed connection left open is rolled back");
    assert_eq!(c.sql("SELECT 1").status, Some('I'));
}

/// initdb's SQL runs with initdb's settings: the system views and the SQL
/// functions of `system_functions.sql` are in `pg_catalog`, nothing is in
/// `public` (on the engine before: every view and 80 functions were in
/// `public`, and `round(numeric)` had initdb's placeholder body).
#[test]
fn a_new_cluster_has_its_catalog_in_pg_catalog() {
    let Some(app) = App::cold("catalog") else { return };
    let a = app.conn(1);
    assert_eq!(a.rows("SELECT count(*) FROM pg_class WHERE relnamespace = 'public'::regnamespace"), s(&["0"]));
    assert_eq!(a.rows("SELECT count(*) FROM pg_proc WHERE pronamespace = 'public'::regnamespace"), s(&["0"]));
    assert_eq!(a.rows("SELECT to_regclass('pg_catalog.pg_roles') IS NOT NULL"), s(&["t"]));
    assert_eq!(a.rows("SELECT to_regclass('pg_catalog.pg_stat_activity') IS NOT NULL"), s(&["t"]));
    // Every SQL function of the catalog has its body.
    assert_eq!(
        a.rows("SELECT count(*) FROM pg_proc WHERE prosrc = 'see system_functions.sql' AND prosqlbody IS NULL"),
        s(&["0"])
    );
    assert_eq!(a.rows("SELECT round(1.5::numeric)"), s(&["2"]));
    assert_eq!(a.rows("SELECT lpad('a', 3)"), s(&["  a"]));
    a.rows("CREATE TABLE sized (v int)");
    assert_eq!(a.rows("SELECT pg_relation_size('sized')"), s(&["0"]));
    // The leader sees the same catalog, with a backend's search path.
    assert_eq!(rows_on_leader(&app, "SELECT round(2.5::numeric)"), s(&["3"]));
}

/// Going idle, a backend reports its state to `pg_stat_activity` and its
/// statistics to shared memory, as `PostgresMain` does before
/// ReadyForQuery: another connection sees them (on the engine before: never;
/// function calls stayed 0 and an idle session showed `active`).
#[test]
fn an_idle_backend_reports_its_state_and_statistics() {
    let Some(app) = App::cold("idle-report") else { return };
    let (a, b) = (app.conn(1), app.conn(2));
    a.rows("CREATE FUNCTION f() RETURNS void LANGUAGE plpgsql AS $$BEGIN END;$$");
    a.rows("CREATE TABLE counted (v int)");
    a.rows("SET track_functions = 'all'");
    a.rows("SELECT f()");
    a.rows("SELECT f()");
    a.rows("INSERT INTO counted VALUES (1), (2), (3)");
    let pid = a.rows("SELECT pg_backend_pid()");
    // A flush on demand, then the next time it goes idle.
    a.rows("SELECT pg_stat_force_next_flush()");
    b.rows("SET stats_fetch_consistency = 'none'");
    assert_eq!(b.rows("SELECT calls FROM pg_stat_user_functions WHERE funcname = 'f'"), s(&["2"]));
    assert_eq!(b.rows("SELECT n_tup_ins FROM pg_stat_user_tables WHERE relname = 'counted'"), s(&["3"]));
    assert_eq!(b.rows(&format!("SELECT state FROM pg_stat_activity WHERE pid = {}", pid[0])), s(&["idle"]));
    a.rows("BEGIN");
    assert_eq!(b.rows(&format!("SELECT state FROM pg_stat_activity WHERE pid = {}", pid[0])), s(&["idle in transaction"]));
    a.rows("ROLLBACK");
}

/// Backends run with a backend's settings, not initdb's or a debug run's:
/// the planner may use every plan, system tables are protected, an error
/// is an error, the log has no DEBUG or connection lines (on the engine
/// before: `enable_seqscan` off, `allow_system_table_mods` on,
/// `log_min_messages` debug1, `log_connections` on).
#[test]
fn backends_run_with_a_backends_settings() {
    let Some(app) = App::cold("backend-settings") else { return };
    let a = app.conn(1);
    let expect = [
        ("enable_seqscan", "on"),
        ("enable_hashjoin", "on"),
        ("allow_system_table_mods", "off"),
        ("exit_on_error", "off"),
        ("log_min_messages", "warning"),
        ("log_connections", "off"),
        ("log_disconnections", "off"),
    ];
    for (name, value) in expect {
        assert_eq!(a.rows(&format!("SHOW {name}")), s(&[value]), "connection: {name}");
        assert_eq!(rows_on_leader(&app, &format!("SHOW {name}")), s(&[value]), "leader: {name}");
    }
    a.rows("CREATE TABLE small (id int PRIMARY KEY, v int)");
    a.rows("INSERT INTO small SELECT x, x FROM generate_series(1, 3) x");
    a.rows("ANALYZE small");
    let plan = a.rows("EXPLAIN (COSTS OFF) SELECT * FROM small");
    assert_eq!(plan, s(&["Seq Scan on small"]));
    // System catalogs take no DDL (a superuser may still UPDATE them, as in
    // Postgres since 12: that is not what the switch guards).
    assert_eq!(a.fails("ALTER TABLE pg_catalog.pg_class ADD COLUMN lacho_probe int"), "42501");
    assert_eq!(a.rows("SELECT count(*) FROM pg_attribute WHERE attname = 'lacho_probe'"), s(&["0"]));
}

/// Reading the system's locales (what initdb does at an app's first start)
/// draws no warning: there are no pipes, and the list is a plain file.
#[test]
fn reading_the_system_locales_draws_no_warning() {
    let Some(app) = App::cold("locales") else { return };
    let c = app.conn(1);
    let reply = call(
        &app.bundle,
        "wire",
        vec![
            ("bytes".into(), Value::Bytes(super::pgwire::encode_query("SELECT pg_import_system_collations('pg_catalog') >= 0"))),
            ("conn".into(), Value::Integer(c.id as i64)),
        ],
    )
    .unwrap();
    let answer = parse(&reply);
    assert_eq!((answer.error, answer.rows), (None, s(&["t"])));
    let mut rest = &reply[..];
    while rest.len() >= 5 {
        let len = u32::from_be_bytes(rest[1..5].try_into().unwrap()) as usize;
        assert_ne!(rest[0], b'N', "a notice: {}", String::from_utf8_lossy(&rest[5..1 + len]));
        rest = &rest[1 + len..];
    }
}

/// A connection that hangs up while it waits for a backend leaves the
/// line: the one after it gets the next free backend.
#[test]
fn a_waiting_connection_that_hangs_up_leaves_the_line() {
    let Some(app) = App::cold("waitline") else { return };
    let conns: Vec<_> = (1..=super::backends::MAX_BACKENDS as u32).map(|id| app.conn(id)).collect();
    for conn in &conns {
        conn.rows("BEGIN");
    }
    let first = app.conn(100).spawn("SELECT 1");
    std::thread::sleep(Duration::from_millis(300));
    let second = app.conn(101).spawn("SELECT 2");
    std::thread::sleep(Duration::from_millis(300));
    app.conn(100).hang_up();
    let gave_up = first.recv_timeout(Duration::from_secs(10)).expect("the hung-up connection stopped waiting");
    assert_eq!(gave_up.error.as_deref(), Some("08006"));
    conns[0].terminate();
    let answer = second.recv_timeout(Duration::from_secs(10)).expect("the next in line was served");
    assert_eq!((answer.error, answer.rows), (None, s(&["2"])));
}

/// Ten connections in a transaction at once, as a Node `pg` pool opens by
/// default under load: every one has a backend of its own.
#[test]
fn ten_connections_in_transactions_at_once_have_a_backend_each() {
    let Some(app) = App::cold("ten") else { return };
    let conns: Vec<_> = (1..=10u32).map(|id| app.conn(id)).collect();
    let mut pids = Vec::new();
    for conn in &conns {
        conn.rows("BEGIN");
        pids.push(conn.rows("SELECT pg_backend_pid()").remove(0));
    }
    pids.sort();
    pids.dedup();
    assert_eq!(pids.len(), 10, "{pids:?}");
    for conn in &conns {
        conn.rows("COMMIT");
    }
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
        crate::snapshot::commit_image(path, bytes, crate::snapshot::never_cancel()).unwrap();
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
        crate::snapshot::commit_image(path, bytes, crate::snapshot::never_cancel()).unwrap();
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
            "TimeZone=UTC configuration file".to_string(),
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

/// Postgres' own isolation suite (`src/test/isolation`) against the pool,
/// through a TCP bridge: each TCP connection is a guest connection.
/// Needs the native `pg_isolation_regress` built from our Postgres source;
/// `LACHO_PG_ISOLATION` is its directory (src/test/isolation of that build).
/// The results are in `LACHO_PG_ISOLATION/output_iso`.
#[test]
#[ignore = "needs the native isolation tester: LACHO_PG_ISOLATION"]
fn postgres_isolation_suite() {
    use std::io::{Read, Write};
    use std::net::{TcpListener, TcpStream};
    let Ok(iso) = std::env::var("LACHO_PG_ISOLATION") else { return };
    let Some(app) = App::cold("isolation-suite") else { return };
    let bundle = Arc::clone(&app.bundle);
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let next_conn = Arc::new(std::sync::atomic::AtomicU32::new(1000));

    /// Complete protocol messages at the start of `buf` (the first one a
    /// startup packet when `started` is false): their length.
    fn complete(buf: &[u8], mut started: bool) -> (usize, bool) {
        let mut at = 0;
        loop {
            let (head, len) = if started {
                if buf.len() < at + 5 {
                    break;
                }
                (1, u32::from_be_bytes(buf[at + 1..at + 5].try_into().unwrap()) as usize)
            } else {
                if buf.len() < at + 4 {
                    break;
                }
                (0, u32::from_be_bytes(buf[at..at + 4].try_into().unwrap()) as usize)
            };
            if buf.len() < at + head + len {
                break;
            }
            at += head + len;
            started = true;
        }
        (at, started)
    }

    /// An ErrorResponse with severity FATAL or PANIC among the replies.
    fn fatal_in(bytes: &[u8]) -> bool {
        let mut at = 0;
        while at + 5 <= bytes.len() {
            let len = u32::from_be_bytes(bytes[at + 1..at + 5].try_into().unwrap()) as usize;
            let end = (at + 1 + len).min(bytes.len());
            if bytes[at] == b'E' {
                let mut f = at + 5;
                while f < end && bytes[f] != 0 {
                    let kind = bytes[f];
                    let stop = bytes[f + 1..end].iter().position(|&b| b == 0).map_or(end, |p| f + 1 + p);
                    if kind == b'V' && matches!(&bytes[f + 1..stop], b"FATAL" | b"PANIC") {
                        return true;
                    }
                    f = stop + 1;
                }
            }
            at = end;
        }
        false
    }

    fn serve(mut tcp: TcpStream, bundle: Arc<AddonBundle>, conn: u32) {
        let c = Conn { bundle: Arc::clone(&bundle), id: conn };
        let (mut buf, mut started, mut chunk) = (Vec::new(), false, [0u8; 65536]);
        loop {
            let n = match tcp.read(&mut chunk) {
                Ok(0) | Err(_) => break,
                Ok(n) => n,
            };
            buf.extend_from_slice(&chunk[..n]);
            // A cancel request: its own connection, nothing else on it.
            if !started && buf.len() >= 16 && buf[..8] == [0, 0, 0, 16, 0x04, 0xd2, 0x16, 0x2e] {
                let pid = u32::from_be_bytes(buf[8..12].try_into().unwrap());
                let _ = call(&bundle, "wire", vec![("bytes".into(), Value::Bytes(super::pgwire::encode_query(&format!("SELECT pg_cancel_backend({pid})"))))]);
                return;
            }
            let (len, now_started) = complete(&buf, started);
            if len == 0 {
                continue;
            }
            started = now_started;
            let messages: Vec<u8> = buf.drain(..len).collect();
            let terminate = messages.last_chunk::<5>().is_some_and(|m| m == &[b'X', 0, 0, 0, 4]);
            let reply = call(&bundle, "wire", vec![("bytes".into(), Value::Bytes(messages)), ("conn".into(), Value::Integer(conn as i64))]);
            match reply {
                Ok(bytes) => {
                    if tcp.write_all(&bytes).is_err() {
                        break;
                    }
                    // Postgres closes the connection after a FATAL error; a
                    // guest's socket reads end of stream there (it does after
                    // every reply), a TCP client only when it is closed.
                    if fatal_in(&bytes) {
                        break;
                    }
                }
                Err(e) => {
                    eprintln!("bridge: connection {conn}: {e}");
                    break;
                }
            }
            if terminate {
                return;
            }
        }
        c.hang_up();
    }

    {
        let bundle = Arc::clone(&bundle);
        let next_conn = Arc::clone(&next_conn);
        std::thread::spawn(move || {
            for tcp in listener.incoming().flatten() {
                let conn = next_conn.fetch_add(1, Ordering::Relaxed);
                let bundle = Arc::clone(&bundle);
                std::thread::spawn(move || serve(tcp, bundle, conn));
            }
        });
    }
    let schedule = std::env::var("LACHO_PG_ISOLATION_SCHEDULE").unwrap_or_else(|_| format!("{iso}/isolation_schedule"));
    let mut cmd = std::process::Command::new(format!("{iso}/pg_isolation_regress"));
    cmd.current_dir(&iso)
        .args(["--use-existing", "--host=127.0.0.1", &format!("--port={port}"), "--dbname=template1"])
        .arg(format!("--inputdir={iso}"))
        .arg(format!("--outputdir={iso}/output_iso"))
        .arg(format!("--schedule={schedule}"))
        .env("PGSSLMODE", "disable")
        .env("PGGSSENCMODE", "disable")
        .env("PGPASSWORD", "lacho")
        .env("PGUSER", "postgres")
        .env("PGCONNECT_TIMEOUT", "30");
    let out = cmd.output().expect("run pg_isolation_regress");
    let text = String::from_utf8_lossy(&out.stdout);
    for line in text.lines() {
        eprintln!("{line}");
    }
    eprintln!("{}", String::from_utf8_lossy(&out.stderr));
}

/// Times of the installed engine, for comparing builds on one machine:
/// `cargo test -p lacho-runtime --lib postgres_engine_timings -- --ignored --nocapture`.
#[test]
#[ignore = "a measurement, not a check"]
fn postgres_engine_timings() {
    fn median(mut v: Vec<Duration>) -> Duration {
        v.sort();
        v[v.len() / 2]
    }
    fn timed(f: impl FnOnce()) -> Duration {
        let began = Instant::now();
        f();
        began.elapsed()
    }
    let Some(app) = App::cold("timings") else { return };
    let size = std::fs::metadata(crate::merge::find_toolchain().unwrap().join(crate::merge::POSTGRES_OWN_WASM)).unwrap().len();
    eprintln!("TIMING engine size {size} bytes");

    // A backend's start: a new connection's first statement.
    app.conn(50).rows("SELECT 1");
    let before = app.memory.memory.data_size();
    let starts: Vec<Duration> = (1..=5u32).map(|id| timed(|| assert_eq!(app.conn(id).rows("SELECT 1"), s(&["1"])))).collect();
    eprintln!("TIMING connection start (attach + first statement) median {:?} all {starts:?}", median(starts.clone()));
    // What one more backend adds to the app's memory: its parked static
    // range, its C stack (reserved; pages it never touched stay unbacked)
    // and its heap.
    let grown = app.memory.memory.data_size() - before;
    eprintln!("TIMING memory per backend {} KiB (of which C stack reserved {} KiB)", grown / 5 / 1024, super::backends::STACK_BYTES / 1024);
    for id in 1..=5u32 {
        app.conn(id).terminate();
    }

    let a = app.conn(10);
    a.rows("SELECT 1");
    let trips: Vec<Duration> = (0..2000).map(|_| timed(|| assert_eq!(a.rows("SELECT 1"), s(&["1"])))).collect();
    let mean = trips.iter().sum::<Duration>() / trips.len() as u32;
    eprintln!("TIMING SELECT 1 round trip median {:?} mean {mean:?}", median(trips));

    let counts: Vec<Duration> = (0..3)
        .map(|_| timed(|| assert_eq!(a.rows("SELECT count(*) FROM generate_series(1, 30000000)"), s(&["30000000"]))))
        .collect();
    eprintln!("TIMING count of 30M generate_series median {:?} all {counts:?}", median(counts.clone()));

    a.rows("CREATE TABLE w (id int PRIMARY KEY, v text)");
    let commits = timed(|| {
        for i in 0..2000 {
            a.rows(&format!("INSERT INTO w VALUES ({i}, 'row {i}')"));
        }
    });
    eprintln!("TIMING 2000 inserts, a commit each: {commits:?} ({:?} per commit)", commits / 2000);
    let batch = timed(|| {
        a.rows("INSERT INTO w SELECT g, 'row ' || g FROM generate_series(10000, 209999) g");
    });
    eprintln!("TIMING 200000 rows in one insert: {batch:?}");
    let update = timed(|| {
        a.rows("UPDATE w SET v = v || '!'");
    });
    eprintln!("TIMING update of 202000 rows: {update:?}");
}

/// The messages between the host and Postgres never touch the disk: a
/// statement waits for no file call there, however busy the disk is.
#[test]
fn statements_pass_through_memory_not_files() {
    let Some(app) = App::cold("wiremem") else { return };
    let (a, b) = (app.conn(1), app.conn(2));
    a.rows("CREATE TABLE w (id int)");
    b.rows("INSERT INTO w VALUES (1)");
    assert_eq!(rows_on_leader(&app, "SELECT count(*) FROM w"), s(&["1"]));
    let wire_files_on_disk = |dir: &std::path::Path| -> Vec<String> {
        let mut found = Vec::new();
        for entry in walk(dir) {
            let name = entry.file_name().unwrap().to_string_lossy().to_string();
            if name.starts_with(".s.PGSQL.5432") && !name.ends_with(".lock") && !name.ends_with(".opts") {
                found.push(name);
            }
        }
        found
    };
    assert_eq!(wire_files_on_disk(&app.dir), Vec::<String>::new());
}

fn walk(dir: &std::path::Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let path = entry.path();
        if path.is_dir() {
            out.extend(walk(&path));
        } else {
            out.push(path);
        }
    }
    out
}
