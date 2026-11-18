//! `libsqlite3-sys` for this target. There is no C engine. `prepare` and
//! `step` keep the statement in this process and the host runs it on the
//! sqlite addon.

#![allow(non_snake_case, non_camel_case_types, clippy::all)]

use std::ffi::{CStr, CString};
use std::os::raw::{c_char, c_int, c_void};
use std::sync::Mutex;

mod error;
pub use error::*;

pub const SQLITE_OK: i32 = 0;
pub const SQLITE_ERROR: i32 = 1;
pub const SQLITE_INTERNAL: i32 = 2;
pub const SQLITE_PERM: i32 = 3;
pub const SQLITE_ABORT: i32 = 4;
pub const SQLITE_BUSY: i32 = 5;
pub const SQLITE_LOCKED: i32 = 6;
pub const SQLITE_NOMEM: i32 = 7;
pub const SQLITE_READONLY: i32 = 8;
pub const SQLITE_INTERRUPT: i32 = 9;
pub const SQLITE_IOERR: i32 = 10;
pub const SQLITE_CORRUPT: i32 = 11;
pub const SQLITE_NOTFOUND: i32 = 12;
pub const SQLITE_FULL: i32 = 13;
pub const SQLITE_CANTOPEN: i32 = 14;
pub const SQLITE_PROTOCOL: i32 = 15;
pub const SQLITE_EMPTY: i32 = 16;
pub const SQLITE_SCHEMA: i32 = 17;
pub const SQLITE_TOOBIG: i32 = 18;
pub const SQLITE_CONSTRAINT: i32 = 19;
pub const SQLITE_MISMATCH: i32 = 20;
pub const SQLITE_MISUSE: i32 = 21;
pub const SQLITE_NOLFS: i32 = 22;
pub const SQLITE_AUTH: i32 = 23;
pub const SQLITE_FORMAT: i32 = 24;
pub const SQLITE_RANGE: i32 = 25;
pub const SQLITE_NOTADB: i32 = 26;
pub const SQLITE_NOTICE: i32 = 27;
pub const SQLITE_WARNING: i32 = 28;
pub const SQLITE_ROW: i32 = 100;
pub const SQLITE_DONE: i32 = 101;
pub const SQLITE_IOERR_READ: i32 = SQLITE_IOERR | (1 << 8);
pub const SQLITE_OK_LOAD_PERMANENTLY: i32 = 256;
pub const SQLITE_BUSY_RECOVERY: i32 = 261;
pub const SQLITE_LOCKED_SHAREDCACHE: i32 = 262;
pub const SQLITE_READONLY_RECOVERY: i32 = 264;
pub const SQLITE_CORRUPT_VTAB: i32 = 267;
pub const SQLITE_CANTOPEN_NOTEMPDIR: i32 = 270;
pub const SQLITE_CONSTRAINT_CHECK: i32 = 275;
pub const SQLITE_NOTICE_RECOVER_WAL: i32 = 283;
pub const SQLITE_WARNING_AUTOINDEX: i32 = 284;
pub const SQLITE_ABORT_ROLLBACK: i32 = 516;
pub const SQLITE_BUSY_SNAPSHOT: i32 = 517;
pub const SQLITE_READONLY_CANTLOCK: i32 = 520;
pub const SQLITE_IOERR_SHORT_READ: i32 = 522;
pub const SQLITE_CANTOPEN_ISDIR: i32 = 526;
pub const SQLITE_CONSTRAINT_COMMITHOOK: i32 = 531;
pub const SQLITE_NOTICE_RECOVER_ROLLBACK: i32 = 539;
pub const SQLITE_IOERR_WRITE: i32 = 778;
pub const SQLITE_READONLY_ROLLBACK: i32 = 776;
pub const SQLITE_CANTOPEN_FULLPATH: i32 = 782;
pub const SQLITE_CONSTRAINT_FOREIGNKEY: i32 = 787;
pub const SQLITE_READONLY_DBMOVED: i32 = 1032;
pub const SQLITE_IOERR_FSYNC: i32 = 1034;
pub const SQLITE_CANTOPEN_CONVPATH: i32 = 1038;
pub const SQLITE_CONSTRAINT_FUNCTION: i32 = 1043;
pub const SQLITE_IOERR_DIR_FSYNC: i32 = 1290;
pub const SQLITE_CONSTRAINT_NOTNULL: i32 = 1299;
pub const SQLITE_IOERR_TRUNCATE: i32 = 1546;
pub const SQLITE_CONSTRAINT_PRIMARYKEY: i32 = 1555;
pub const SQLITE_IOERR_FSTAT: i32 = 1802;
pub const SQLITE_CONSTRAINT_TRIGGER: i32 = 1811;
pub const SQLITE_IOERR_UNLOCK: i32 = 2058;
pub const SQLITE_CONSTRAINT_UNIQUE: i32 = 2067;
pub const SQLITE_IOERR_RDLOCK: i32 = 2314;
pub const SQLITE_CONSTRAINT_VTAB: i32 = 2323;
pub const SQLITE_IOERR_DELETE: i32 = 2570;
pub const SQLITE_CONSTRAINT_ROWID: i32 = 2579;
pub const SQLITE_IOERR_BLOCKED: i32 = 2826;
pub const SQLITE_IOERR_NOMEM: i32 = 3082;
pub const SQLITE_IOERR_ACCESS: i32 = 3338;
pub const SQLITE_IOERR_CHECKRESERVEDLOCK: i32 = 3594;
pub const SQLITE_IOERR_LOCK: i32 = 3850;
pub const SQLITE_IOERR_CLOSE: i32 = 4106;
pub const SQLITE_IOERR_DIR_CLOSE: i32 = 4362;
pub const SQLITE_IOERR_SHMOPEN: i32 = 4618;
pub const SQLITE_IOERR_SHMSIZE: i32 = 4874;
pub const SQLITE_IOERR_SHMLOCK: i32 = 5130;
pub const SQLITE_IOERR_SHMMAP: i32 = 5386;
pub const SQLITE_IOERR_SEEK: i32 = 5642;
pub const SQLITE_IOERR_DELETE_NOENT: i32 = 5898;
pub const SQLITE_IOERR_MMAP: i32 = 6154;
pub const SQLITE_IOERR_GETTEMPPATH: i32 = 6410;
pub const SQLITE_IOERR_CONVPATH: i32 = 6666;
pub const SQLITE_IOERR_VNODE: i32 = 6922;
pub const SQLITE_IOERR_AUTH: i32 = 7178;
pub const SQLITE_AUTH_USER: i32 = 279;
pub const SQLITE_OPEN_READONLY: i32 = 1;
pub const SQLITE_OPEN_READWRITE: i32 = 2;
pub const SQLITE_OPEN_CREATE: i32 = 4;
pub const SQLITE_OPEN_URI: i32 = 64;
pub const SQLITE_OPEN_MEMORY: i32 = 128;
pub const SQLITE_OPEN_NOMUTEX: i32 = 32768;
pub const SQLITE_OPEN_FULLMUTEX: i32 = 65536;
pub const SQLITE_OPEN_SHAREDCACHE: i32 = 0x0002_0000;
pub const SQLITE_OPEN_PRIVATECACHE: i32 = 0x0004_0000;
pub const SQLITE_PREPARE_PERSISTENT: u32 = 1;
pub const SQLITE_DETERMINISTIC: i32 = 0x800;
pub const SQLITE_DESERIALIZE_FREEONCLOSE: u32 = 1;
pub const SQLITE_DESERIALIZE_RESIZEABLE: u32 = 2;
pub const SQLITE_DESERIALIZE_READONLY: u32 = 4;
// Authorizer action codes and return values, as in sqlite3.h.
pub const SQLITE_DENY: i32 = 1;
pub const SQLITE_IGNORE: i32 = 2;
pub const SQLITE_COPY: i32 = 0;
pub const SQLITE_CREATE_INDEX: i32 = 1;
pub const SQLITE_CREATE_TABLE: i32 = 2;
pub const SQLITE_CREATE_TEMP_INDEX: i32 = 3;
pub const SQLITE_CREATE_TEMP_TABLE: i32 = 4;
pub const SQLITE_CREATE_TEMP_TRIGGER: i32 = 5;
pub const SQLITE_CREATE_TEMP_VIEW: i32 = 6;
pub const SQLITE_CREATE_TRIGGER: i32 = 7;
pub const SQLITE_CREATE_VIEW: i32 = 8;
pub const SQLITE_DELETE: i32 = 9;
pub const SQLITE_DROP_INDEX: i32 = 10;
pub const SQLITE_DROP_TABLE: i32 = 11;
pub const SQLITE_DROP_TEMP_INDEX: i32 = 12;
pub const SQLITE_DROP_TEMP_TABLE: i32 = 13;
pub const SQLITE_DROP_TEMP_TRIGGER: i32 = 14;
pub const SQLITE_DROP_TEMP_VIEW: i32 = 15;
pub const SQLITE_DROP_TRIGGER: i32 = 16;
pub const SQLITE_DROP_VIEW: i32 = 17;
pub const SQLITE_INSERT: i32 = 18;
pub const SQLITE_PRAGMA: i32 = 19;
pub const SQLITE_READ: i32 = 20;
pub const SQLITE_SELECT: i32 = 21;
pub const SQLITE_TRANSACTION: i32 = 22;
pub const SQLITE_UPDATE: i32 = 23;
pub const SQLITE_ATTACH: i32 = 24;
pub const SQLITE_DETACH: i32 = 25;
pub const SQLITE_ALTER_TABLE: i32 = 26;
pub const SQLITE_REINDEX: i32 = 27;
pub const SQLITE_ANALYZE: i32 = 28;
pub const SQLITE_CREATE_VTABLE: i32 = 29;
pub const SQLITE_DROP_VTABLE: i32 = 30;
pub const SQLITE_FUNCTION: i32 = 31;
pub const SQLITE_SAVEPOINT: i32 = 32;
pub const SQLITE_RECURSIVE: i32 = 33;
pub const SQLITE_INTEGER: i32 = 1;
pub const SQLITE_FLOAT: i32 = 2;
pub const SQLITE_TEXT: i32 = 3;
pub const SQLITE_BLOB: i32 = 4;
pub const SQLITE_NULL: i32 = 5;
pub const SQLITE_UTF8: i32 = 1;
pub const SQLITE_UTF16LE: i32 = 2;
pub const SQLITE_UTF16BE: i32 = 3;
pub const SQLITE_DIRECTONLY: i32 = 0x0008_0000;
pub const SQLITE_SUBTYPE: i32 = 0x0010_0000;
pub const SQLITE_INNOCUOUS: i32 = 0x0020_0000;
pub const SQLITE_TRACE_STMT: u32 = 1;
pub const SQLITE_TRACE_PROFILE: u32 = 2;
pub const SQLITE_TRACE_ROW: u32 = 4;
pub const SQLITE_TRACE_CLOSE: u32 = 8;
pub const SQLITE_LIMIT_LENGTH: i32 = 0;
pub const SQLITE_LIMIT_SQL_LENGTH: i32 = 1;
pub const SQLITE_LIMIT_COLUMN: i32 = 2;
pub const SQLITE_LIMIT_EXPR_DEPTH: i32 = 3;
pub const SQLITE_LIMIT_COMPOUND_SELECT: i32 = 4;
pub const SQLITE_LIMIT_VDBE_OP: i32 = 5;
pub const SQLITE_LIMIT_FUNCTION_ARG: i32 = 6;
pub const SQLITE_LIMIT_ATTACHED: i32 = 7;
pub const SQLITE_LIMIT_LIKE_PATTERN_LENGTH: i32 = 8;
pub const SQLITE_LIMIT_VARIABLE_NUMBER: i32 = 9;
pub const SQLITE_LIMIT_TRIGGER_DEPTH: i32 = 10;
pub const SQLITE_LIMIT_WORKER_THREADS: i32 = 11;

pub type sqlite3_int64 = i64;
pub type sqlite3_uint64 = u64;
pub type sqlite3_destructor_type = Option<unsafe extern "C" fn(*mut c_void)>;

#[repr(C)]
#[derive(Debug, Copy, Clone)]
pub struct sqlite3 {
    _unused: [u8; 0],
}
#[repr(C)]
#[derive(Debug, Copy, Clone)]
pub struct sqlite3_stmt {
    _unused: [u8; 0],
}
#[repr(C)]
#[derive(Debug, Copy, Clone)]
pub struct sqlite3_value {
    _unused: [u8; 0],
}
#[repr(C)]
#[derive(Debug, Copy, Clone)]
pub struct sqlite3_context {
    _unused: [u8; 0],
}
#[repr(C)]
#[derive(Debug, Copy, Clone)]
pub struct sqlite3_blob {
    _unused: [u8; 0],
}

pub type sqlite3_filename = *const c_char;

#[repr(C)]
pub struct sqlite3_api_routines {
    _unused: [u8; 0],
}

pub const SQLITE_DBCONFIG_ENABLE_FKEY: i32 = 1002;
pub const SQLITE_DBCONFIG_ENABLE_TRIGGER: i32 = 1003;
pub const SQLITE_DBCONFIG_ENABLE_FTS3_TOKENIZER: i32 = 1004;
pub const SQLITE_DBCONFIG_ENABLE_LOAD_EXTENSION: i32 = 1005;
pub const SQLITE_DBCONFIG_DEFENSIVE: i32 = 1010;
pub const SQLITE_DBCONFIG_WRITABLE_SCHEMA: i32 = 1011;
pub const SQLITE_DBCONFIG_DQS_DML: i32 = 1013;
pub const SQLITE_DBCONFIG_DQS_DDL: i32 = 1014;
pub const SQLITE_DBCONFIG_ENABLE_VIEW: i32 = 1015;
pub const SQLITE_DBCONFIG_TRUSTED_SCHEMA: i32 = 1017;

pub unsafe fn sqlite3_auto_extension(
    _: Option<
        unsafe extern "C" fn(
            *mut sqlite3,
            *mut *mut c_char,
            *const sqlite3_api_routines,
        ) -> c_int,
    >,
) -> c_int {
    SQLITE_OK
}

pub unsafe fn sqlite3_cancel_auto_extension(
    _: Option<
        unsafe extern "C" fn(
            *mut sqlite3,
            *mut *mut c_char,
            *const sqlite3_api_routines,
        ) -> c_int,
    >,
) -> c_int {
    0
}

pub unsafe fn sqlite3_reset_auto_extension() {}

pub unsafe fn sqlite3_busy_handler(
    _: *mut sqlite3,
    _: Option<unsafe extern "C" fn(*mut c_void, c_int) -> c_int>,
    _: *mut c_void,
) -> c_int {
    SQLITE_OK
}

pub unsafe fn sqlite3_db_config(
    _: *mut sqlite3,
    _: c_int,
    _: c_int,
    out: *const c_int,
) -> c_int {
    if !out.is_null() {
        *(out as *mut c_int) = 1;
    }
    SQLITE_OK
}

pub unsafe fn sqlite3_db_cacheflush(_: *mut sqlite3) -> c_int {
    SQLITE_OK
}

#[must_use]
pub fn SQLITE_STATIC() -> sqlite3_destructor_type {
    None
}

#[must_use]
pub fn SQLITE_TRANSIENT() -> sqlite3_destructor_type {
    Some(unsafe { std::mem::transmute::<isize, unsafe extern "C" fn(*mut c_void)>(-1) })
}

const VERSION: &CStr = c"3.44.0";

struct Db {
    errmsg: CString,
    errcode: i32,
    changes: i64,
    total_changes: i64,
    last_insert_rowid: i64,
    filename: CString,
    autocommit: bool,
}

struct Stmt {
    db: *mut sqlite3,
    sql: String,
    sql_c: CString,
    names: Vec<Option<CString>>,
    params: Vec<Cell>,
    columns: Vec<CString>,
    types: Vec<c_int>,
    rows: Vec<Vec<Cell>>,
    values: Vec<Option<Box<SqlValue>>>,
    row_at: usize,
    started: bool,
    failed: bool,
}

#[derive(Clone)]
struct SqlValue {
    cell: Cell,
}

#[derive(Clone)]
enum Cell {
    Null,
    Int(i64),
    Real(f64),
    Text(Vec<u8>),
    Blob(Vec<u8>),
}

fn heap() -> &'static Mutex<Vec<Vec<u8>>> {
    static HEAP: std::sync::LazyLock<Mutex<Vec<Vec<u8>>>> =
        std::sync::LazyLock::new(|| Mutex::new(Vec::new()));
    &HEAP
}

fn db_mut(ptr: *mut sqlite3) -> &'static mut Db {
    unsafe { &mut *(ptr as *mut Db) }
}

fn stmt_mut(ptr: *mut sqlite3_stmt) -> &'static mut Stmt {
    unsafe { &mut *(ptr as *mut Stmt) }
}

fn cstring(bytes: &[u8]) -> CString {
    CString::new(bytes).unwrap_or_else(|_| CString::new("").unwrap())
}

pub unsafe fn sqlite3_libversion() -> *const c_char {
    VERSION.as_ptr()
}

pub unsafe fn sqlite3_libversion_number() -> c_int {
    3044000
}

pub unsafe fn sqlite3_threadsafe() -> c_int {
    1
}

pub unsafe fn sqlite3_open(filename: *const c_char, pp_db: *mut *mut sqlite3) -> c_int {
    sqlite3_open_v2(filename, pp_db, SQLITE_OPEN_READWRITE | SQLITE_OPEN_CREATE, std::ptr::null())
}

pub unsafe fn sqlite3_open_v2(
    filename: *const c_char,
    pp_db: *mut *mut sqlite3,
    _flags: c_int,
    _vfs: *const c_char,
) -> c_int {
    if pp_db.is_null() {
        return SQLITE_MISUSE;
    }
    let name = if filename.is_null() {
        cstring(b"")
    } else {
        CStr::from_ptr(filename).to_owned()
    };
    let db = Box::new(Db {
        errmsg: cstring(b"not an error"),
        errcode: SQLITE_OK,
        changes: 0,
        total_changes: 0,
        last_insert_rowid: 0,
        filename: name,
        autocommit: true,
    });
    *pp_db = Box::into_raw(db) as *mut sqlite3;
    SQLITE_OK
}

pub unsafe fn sqlite3_exec(
    db: *mut sqlite3,
    sql: *const c_char,
    _callback: Option<
        unsafe extern "C" fn(*mut c_void, c_int, *mut *mut c_char, *mut *mut c_char) -> c_int,
    >,
    _arg: *mut c_void,
    _errmsg: *mut *mut c_char,
) -> c_int {
    if db.is_null() || sql.is_null() {
        return SQLITE_MISUSE;
    }
    let bytes = CStr::from_ptr(sql).to_bytes();
    let mut offset = 0usize;
    while offset < bytes.len() {
        let mut stmt = std::ptr::null_mut();
        let mut tail = std::ptr::null();
        let rc = sqlite3_prepare_v2(
            db,
            sql.add(offset),
            (bytes.len() - offset) as c_int,
            &mut stmt,
            &mut tail,
        );
        if rc != SQLITE_OK {
            return rc;
        }
        if !stmt.is_null() {
            loop {
                match sqlite3_step(stmt) {
                    SQLITE_ROW => continue,
                    SQLITE_DONE => break,
                    other => {
                        sqlite3_finalize(stmt);
                        return other;
                    }
                }
            }
            sqlite3_finalize(stmt);
        }
        if tail.is_null() {
            break;
        }
        let next = (tail as usize).saturating_sub(sql as usize);
        if next <= offset || next > bytes.len() {
            break;
        }
        offset = next;
    }
    SQLITE_OK
}

pub unsafe fn sqlite3_bind_text64(
    stmt: *mut sqlite3_stmt,
    index: c_int,
    ptr: *const c_char,
    n: u64,
    dtor: sqlite3_destructor_type,
    _encoding: u8,
) -> c_int {
    sqlite3_bind_text(stmt, index, ptr, n as c_int, dtor)
}

pub unsafe fn sqlite3_bind_blob64(
    stmt: *mut sqlite3_stmt,
    index: c_int,
    ptr: *const c_void,
    n: u64,
    dtor: sqlite3_destructor_type,
) -> c_int {
    sqlite3_bind_blob(stmt, index, ptr, n as c_int, dtor)
}

pub unsafe fn sqlite3_create_function_v2(
    _: *mut sqlite3,
    _: *const c_char,
    _: c_int,
    _: c_int,
    _: *mut c_void,
    _: Option<unsafe extern "C" fn(*mut sqlite3_context, c_int, *mut *mut sqlite3_value)>,
    _: Option<unsafe extern "C" fn(*mut sqlite3_context, c_int, *mut *mut sqlite3_value)>,
    _: Option<unsafe extern "C" fn(*mut sqlite3_context)>,
    _: Option<unsafe extern "C" fn(*mut c_void)>,
) -> c_int {
    SQLITE_OK
}

pub unsafe fn sqlite3_create_collation_v2(
    _: *mut sqlite3,
    _: *const c_char,
    _: c_int,
    _: *mut c_void,
    _: Option<
        unsafe extern "C" fn(*mut c_void, c_int, *const c_void, c_int, *const c_void) -> c_int,
    >,
    _: Option<unsafe extern "C" fn(*mut c_void)>,
) -> c_int {
    SQLITE_OK
}

pub unsafe fn sqlite3_serialize(
    _: *mut sqlite3,
    _: *const c_char,
    size: *mut i64,
    _: u32,
) -> *mut u8 {
    if !size.is_null() {
        *size = 0;
    }
    std::ptr::null_mut()
}

pub unsafe fn sqlite3_deserialize(
    _: *mut sqlite3,
    _: *const c_char,
    _: *mut u8,
    _: i64,
    _: i64,
    _: u32,
) -> c_int {
    SQLITE_OK
}

pub unsafe fn sqlite3_context_db_handle(_: *mut sqlite3_context) -> *mut sqlite3 {
    std::ptr::null_mut()
}

pub unsafe fn sqlite3_user_data(_: *mut sqlite3_context) -> *mut c_void {
    std::ptr::null_mut()
}

pub unsafe fn sqlite3_aggregate_context(_: *mut sqlite3_context, _: c_int) -> *mut c_void {
    std::ptr::null_mut()
}

pub unsafe fn sqlite3_result_error(_: *mut sqlite3_context, _: *const c_char, _: c_int) {}
pub unsafe fn sqlite3_result_error_code(_: *mut sqlite3_context, _: c_int) {}
pub unsafe fn sqlite3_result_text(
    _: *mut sqlite3_context,
    _: *const c_char,
    _: c_int,
    _: sqlite3_destructor_type,
) {
}
pub unsafe fn sqlite3_result_blob(
    _: *mut sqlite3_context,
    _: *const c_void,
    _: c_int,
    _: sqlite3_destructor_type,
) {
}
pub unsafe fn sqlite3_result_int(_: *mut sqlite3_context, _: c_int) {}
pub unsafe fn sqlite3_result_int64(_: *mut sqlite3_context, _: i64) {}
pub unsafe fn sqlite3_result_double(_: *mut sqlite3_context, _: f64) {}
pub unsafe fn sqlite3_result_null(_: *mut sqlite3_context) {}

pub unsafe fn sqlite3_column_database_name(_: *mut sqlite3_stmt, _: c_int) -> *const c_char {
    std::ptr::null()
}
pub unsafe fn sqlite3_column_table_name(_: *mut sqlite3_stmt, _: c_int) -> *const c_char {
    std::ptr::null()
}
pub unsafe fn sqlite3_column_origin_name(_: *mut sqlite3_stmt, _: c_int) -> *const c_char {
    std::ptr::null()
}
pub unsafe fn sqlite3_table_column_metadata(
    _: *mut sqlite3,
    _: *const c_char,
    _: *const c_char,
    _: *const c_char,
    _: *mut *const c_char,
    _: *mut *const c_char,
    _: *mut c_int,
    _: *mut c_int,
    _: *mut c_int,
) -> c_int {
    SQLITE_ERROR
}

pub unsafe fn sqlite3_load_extension(
    _: *mut sqlite3,
    _: *const c_char,
    _: *const c_char,
    _: *mut *mut c_char,
) -> c_int {
    SQLITE_ERROR
}

pub unsafe fn sqlite3_unlock_notify(
    _: *mut sqlite3,
    _: Option<unsafe extern "C" fn(*mut *mut c_void, c_int)>,
    _: *mut c_void,
) -> c_int {
    SQLITE_OK
}

pub unsafe fn sqlite3_progress_handler(
    _: *mut sqlite3,
    _: c_int,
    _: Option<unsafe extern "C" fn(*mut c_void) -> c_int>,
    _: *mut c_void,
) {
}

pub unsafe fn sqlite3_commit_hook(
    _: *mut sqlite3,
    _: Option<unsafe extern "C" fn(*mut c_void) -> c_int>,
    _: *mut c_void,
) -> *mut c_void {
    std::ptr::null_mut()
}

pub unsafe fn sqlite3_rollback_hook(
    _: *mut sqlite3,
    _: Option<unsafe extern "C" fn(*mut c_void)>,
    _: *mut c_void,
) -> *mut c_void {
    std::ptr::null_mut()
}

pub unsafe fn sqlite3_update_hook(
    _: *mut sqlite3,
    _: Option<unsafe extern "C" fn(*mut c_void, c_int, *const c_char, *const c_char, i64)>,
    _: *mut c_void,
) -> *mut c_void {
    std::ptr::null_mut()
}

// The engine runs in the sqlite addon, which never calls back into the guest.
// Clearing a callback succeeds (drivers clear every hook on close). Setting
// one fails, so an app that relies on an authorizer or tracer finds out
// instead of running without it.

pub unsafe fn sqlite3_set_authorizer(
    _: *mut sqlite3,
    x_auth: Option<
        unsafe extern "C" fn(
            *mut c_void,
            c_int,
            *const c_char,
            *const c_char,
            *const c_char,
            *const c_char,
        ) -> c_int,
    >,
    _: *mut c_void,
) -> c_int {
    if x_auth.is_some() {
        SQLITE_ERROR
    } else {
        SQLITE_OK
    }
}

pub unsafe fn sqlite3_trace_v2(
    _: *mut sqlite3,
    _: u32,
    x_callback: Option<unsafe extern "C" fn(u32, *mut c_void, *mut c_void, *mut c_void) -> c_int>,
    _: *mut c_void,
) -> c_int {
    if x_callback.is_some() {
        SQLITE_ERROR
    } else {
        SQLITE_OK
    }
}

pub unsafe fn sqlite3_collation_needed(
    _: *mut sqlite3,
    _: *mut c_void,
    callback: Option<unsafe extern "C" fn(*mut c_void, *mut sqlite3, c_int, *const c_char)>,
) -> c_int {
    if callback.is_some() {
        SQLITE_ERROR
    } else {
        SQLITE_OK
    }
}

/// No previous hook was ever set, so there is none to return.
pub unsafe fn sqlite3_wal_hook(
    _: *mut sqlite3,
    _: Option<unsafe extern "C" fn(*mut c_void, *mut sqlite3, *const c_char, c_int) -> c_int>,
    _: *mut c_void,
) -> *mut c_void {
    std::ptr::null_mut()
}

/// The addon's compile-time limits (SQLite defaults). A new value is not
/// sent to the addon, which keeps enforcing these.
pub unsafe fn sqlite3_limit(_: *mut sqlite3, id: c_int, _new_val: c_int) -> c_int {
    match id {
        SQLITE_LIMIT_LENGTH => 1_000_000_000,
        SQLITE_LIMIT_SQL_LENGTH => 1_000_000_000,
        SQLITE_LIMIT_COLUMN => 2000,
        SQLITE_LIMIT_EXPR_DEPTH => 1000,
        SQLITE_LIMIT_COMPOUND_SELECT => 500,
        SQLITE_LIMIT_VDBE_OP => 250_000_000,
        SQLITE_LIMIT_FUNCTION_ARG => 127,
        SQLITE_LIMIT_ATTACHED => 10,
        SQLITE_LIMIT_LIKE_PATTERN_LENGTH => 50_000,
        SQLITE_LIMIT_VARIABLE_NUMBER => 32_766,
        SQLITE_LIMIT_TRIGGER_DEPTH => 1000,
        SQLITE_LIMIT_WORKER_THREADS => 0,
        _ => -1,
    }
}

/// Incremental blob I/O needs a cursor held open in the engine across
/// calls. Read the column with a query instead.
pub unsafe fn sqlite3_blob_open(
    _: *mut sqlite3,
    _: *const c_char,
    _: *const c_char,
    _: *const c_char,
    _: sqlite3_int64,
    _: c_int,
    pp_blob: *mut *mut sqlite3_blob,
) -> c_int {
    if !pp_blob.is_null() {
        *pp_blob = std::ptr::null_mut();
    }
    SQLITE_ERROR
}

pub unsafe fn sqlite3_blob_close(_: *mut sqlite3_blob) -> c_int {
    SQLITE_OK
}

pub unsafe fn sqlite3_blob_bytes(_: *mut sqlite3_blob) -> c_int {
    0
}

pub unsafe fn sqlite3_blob_read(_: *mut sqlite3_blob, _: *mut c_void, _: c_int, _: c_int) -> c_int {
    SQLITE_ERROR
}

pub unsafe fn sqlite3_malloc64(n: u64) -> *mut c_void {
    sqlite3_malloc(n.min(i32::MAX as u64) as c_int)
}

pub unsafe fn sqlite3_close(db: *mut sqlite3) -> c_int {
    if !db.is_null() {
        drop(Box::from_raw(db as *mut Db));
    }
    SQLITE_OK
}

pub unsafe fn sqlite3_extended_result_codes(_db: *mut sqlite3, _on: c_int) -> c_int {
    SQLITE_OK
}

pub unsafe fn sqlite3_busy_timeout(_db: *mut sqlite3, _ms: c_int) -> c_int {
    SQLITE_OK
}

pub unsafe fn sqlite3_errcode(db: *mut sqlite3) -> c_int {
    if db.is_null() {
        SQLITE_MISUSE
    } else {
        db_mut(db).errcode
    }
}

pub unsafe fn sqlite3_extended_errcode(db: *mut sqlite3) -> c_int {
    sqlite3_errcode(db)
}

pub unsafe fn sqlite3_errmsg(db: *mut sqlite3) -> *const c_char {
    if db.is_null() {
        c"out of memory".as_ptr()
    } else {
        db_mut(db).errmsg.as_ptr()
    }
}

pub unsafe fn sqlite3_errstr(code: c_int) -> *const c_char {
    match code & 0xff {
        SQLITE_OK => c"not an error".as_ptr(),
        SQLITE_ROW => c"another row available".as_ptr(),
        SQLITE_DONE => c"no more rows available".as_ptr(),
        _ => c"sql error".as_ptr(),
    }
}

pub unsafe fn sqlite3_error_offset(_db: *mut sqlite3) -> c_int {
    -1
}

pub unsafe fn sqlite3_prepare_v2(
    db: *mut sqlite3,
    z_sql: *const c_char,
    n_byte: c_int,
    pp_stmt: *mut *mut sqlite3_stmt,
    pz_tail: *mut *const c_char,
) -> c_int {
    sqlite3_prepare_v3(db, z_sql, n_byte, 0, pp_stmt, pz_tail)
}

pub unsafe fn sqlite3_prepare_v3(
    db: *mut sqlite3,
    z_sql: *const c_char,
    n_byte: c_int,
    _flags: u32,
    pp_stmt: *mut *mut sqlite3_stmt,
    pz_tail: *mut *const c_char,
) -> c_int {
    if pp_stmt.is_null() || db.is_null() {
        return SQLITE_MISUSE;
    }
    *pp_stmt = std::ptr::null_mut();
    let bytes = sql_bytes(z_sql, n_byte);
    let (empty, end) = statement_end(bytes);
    if !pz_tail.is_null() {
        *pz_tail = z_sql.add(end);
    }
    if empty {
        return SQLITE_OK;
    }
    let sql = String::from_utf8_lossy(&bytes[..end]).into_owned();
    let (count, names) = placeholders(&sql);
    let mut params = Vec::with_capacity(count as usize + 1);
    params.push(Cell::Null);
    for _ in 0..count {
        params.push(Cell::Null);
    }
    let stmt = Box::new(Stmt {
        db,
        sql_c: cstring(sql.as_bytes()),
        sql,
        names,
        params,
        columns: Vec::new(),
        types: Vec::new(),
        rows: Vec::new(),
        values: Vec::new(),
        row_at: 0,
        started: false,
        failed: false,
    });
    *pp_stmt = Box::into_raw(stmt) as *mut sqlite3_stmt;
    SQLITE_OK
}

pub unsafe fn sqlite3_sql(stmt: *mut sqlite3_stmt) -> *const c_char {
    if stmt.is_null() {
        std::ptr::null()
    } else {
        stmt_mut(stmt).sql_c.as_ptr()
    }
}

pub unsafe fn sqlite3_expanded_sql(stmt: *mut sqlite3_stmt) -> *mut c_char {
    if stmt.is_null() {
        return std::ptr::null_mut();
    }
    let bytes = stmt_mut(stmt).sql_c.as_bytes_with_nul().to_vec();
    let ptr = sqlite3_malloc(bytes.len() as c_int) as *mut u8;
    if ptr.is_null() {
        return std::ptr::null_mut();
    }
    std::ptr::copy_nonoverlapping(bytes.as_ptr(), ptr, bytes.len());
    ptr as *mut c_char
}

pub unsafe fn sqlite3_column_int(stmt: *mut sqlite3_stmt, index: c_int) -> c_int {
    sqlite3_column_int64(stmt, index) as c_int
}

pub unsafe fn sqlite3_finalize(stmt: *mut sqlite3_stmt) -> c_int {
    if !stmt.is_null() {
        drop(Box::from_raw(stmt as *mut Stmt));
    }
    SQLITE_OK
}

pub unsafe fn sqlite3_reset(stmt: *mut sqlite3_stmt) -> c_int {
    if stmt.is_null() {
        return SQLITE_MISUSE;
    }
    let stmt = stmt_mut(stmt);
    stmt.started = false;
    stmt.failed = false;
    stmt.rows.clear();
    stmt.values.clear();
    stmt.row_at = 0;
    stmt.columns.clear();
    stmt.types.clear();
    SQLITE_OK
}

pub unsafe fn sqlite3_step(raw: *mut sqlite3_stmt) -> c_int {
    if raw.is_null() {
        return SQLITE_MISUSE;
    }
    let stmt = stmt_mut(raw);
    if !stmt.started {
        let params = encode_params(&stmt.params);
        let reply = match host_exec(stmt.sql.as_bytes(), &params) {
            Ok(reply) => reply,
            Err(message) => {
                fail(stmt, &message);
                return SQLITE_ERROR;
            }
        };
        stmt.started = true;
        if let Err(message) = apply_reply(stmt, &reply) {
            fail(stmt, &message);
            return SQLITE_ERROR;
        }
    }
    if stmt.failed {
        return SQLITE_ERROR;
    }
    if stmt.row_at < stmt.rows.len() {
        stmt.row_at += 1;
        SQLITE_ROW
    } else {
        SQLITE_DONE
    }
}

pub unsafe fn sqlite3_bind_null(stmt: *mut sqlite3_stmt, index: c_int) -> c_int {
    bind(stmt, index, Cell::Null)
}

pub unsafe fn sqlite3_bind_int(stmt: *mut sqlite3_stmt, index: c_int, value: c_int) -> c_int {
    sqlite3_bind_int64(stmt, index, value as i64)
}

pub unsafe fn sqlite3_bind_int64(stmt: *mut sqlite3_stmt, index: c_int, value: i64) -> c_int {
    bind(stmt, index, Cell::Int(value))
}

pub unsafe fn sqlite3_bind_double(stmt: *mut sqlite3_stmt, index: c_int, value: f64) -> c_int {
    bind(stmt, index, Cell::Real(value))
}

pub unsafe fn sqlite3_bind_text(
    stmt: *mut sqlite3_stmt,
    index: c_int,
    ptr: *const c_char,
    n: c_int,
    dtor: sqlite3_destructor_type,
) -> c_int {
    let bytes = owned_text(ptr, n, dtor);
    bind(stmt, index, Cell::Text(with_nul(bytes)))
}

pub unsafe fn sqlite3_bind_blob(
    stmt: *mut sqlite3_stmt,
    index: c_int,
    ptr: *const c_void,
    n: c_int,
    dtor: sqlite3_destructor_type,
) -> c_int {
    let bytes = owned_bytes(ptr, n, dtor);
    bind(stmt, index, Cell::Blob(bytes))
}

pub unsafe fn sqlite3_bind_zeroblob(stmt: *mut sqlite3_stmt, index: c_int, n: c_int) -> c_int {
    let n = n.max(0) as usize;
    bind(stmt, index, Cell::Blob(vec![0; n]))
}

pub unsafe fn sqlite3_bind_pointer(
    stmt: *mut sqlite3_stmt,
    index: c_int,
    _ptr: *mut c_void,
    _name: *const c_char,
    dtor: sqlite3_destructor_type,
) -> c_int {
    if let Some(dtor) = dtor {
        if !is_transient(dtor) {
            dtor(_ptr);
        }
    }
    bind(stmt, index, Cell::Null)
}

pub unsafe fn sqlite3_bind_parameter_count(stmt: *mut sqlite3_stmt) -> c_int {
    if stmt.is_null() {
        0
    } else {
        stmt_mut(stmt).params.len().saturating_sub(1) as c_int
    }
}

pub unsafe fn sqlite3_bind_parameter_name(stmt: *mut sqlite3_stmt, index: c_int) -> *const c_char {
    if stmt.is_null() || index <= 0 {
        return std::ptr::null();
    }
    match stmt_mut(stmt).names.get(index as usize) {
        Some(Some(name)) => name.as_ptr(),
        _ => std::ptr::null(),
    }
}

pub unsafe fn sqlite3_bind_parameter_index(stmt: *mut sqlite3_stmt, name: *const c_char) -> c_int {
    if stmt.is_null() || name.is_null() {
        return 0;
    }
    let wanted = CStr::from_ptr(name);
    for (i, slot) in stmt_mut(stmt).names.iter().enumerate().skip(1) {
        if slot.as_ref().is_some_and(|n| n.as_c_str() == wanted) {
            return i as c_int;
        }
    }
    0
}

pub unsafe fn sqlite3_clear_bindings(stmt: *mut sqlite3_stmt) -> c_int {
    if stmt.is_null() {
        return SQLITE_MISUSE;
    }
    for cell in &mut stmt_mut(stmt).params {
        *cell = Cell::Null;
    }
    SQLITE_OK
}

pub unsafe fn sqlite3_column_count(stmt: *mut sqlite3_stmt) -> c_int {
    if stmt.is_null() {
        0
    } else {
        ensure_columns(stmt_mut(stmt));
        stmt_mut(stmt).columns.len() as c_int
    }
}

pub unsafe fn sqlite3_column_name(stmt: *mut sqlite3_stmt, index: c_int) -> *const c_char {
    if stmt.is_null() || index < 0 {
        return std::ptr::null();
    }
    ensure_columns(stmt_mut(stmt));
    match stmt_mut(stmt).columns.get(index as usize) {
        Some(name) => name.as_ptr(),
        None => std::ptr::null(),
    }
}

pub unsafe fn sqlite3_column_decltype(stmt: *mut sqlite3_stmt, index: c_int) -> *const c_char {
    if stmt.is_null() || index < 0 {
        return std::ptr::null();
    }
    ensure_columns(stmt_mut(stmt));
    match stmt_mut(stmt).types.get(index as usize).copied() {
        Some(SQLITE_INTEGER) => c"INTEGER".as_ptr(),
        Some(SQLITE_FLOAT) => c"REAL".as_ptr(),
        Some(SQLITE_TEXT) => c"TEXT".as_ptr(),
        Some(SQLITE_BLOB) => c"BLOB".as_ptr(),
        _ => std::ptr::null(),
    }
}

pub unsafe fn sqlite3_column_type(stmt: *mut sqlite3_stmt, index: c_int) -> c_int {
    match cell(stmt, index) {
        Some(cell) => cell_type(cell),
        None if !stmt.is_null() && index >= 0 => stmt_mut(stmt)
            .types
            .get(index as usize)
            .copied()
            .unwrap_or(SQLITE_NULL),
        None => SQLITE_NULL,
    }
}

pub unsafe fn sqlite3_column_int64(stmt: *mut sqlite3_stmt, index: c_int) -> i64 {
    match cell(stmt, index) {
        Some(Cell::Int(n)) => *n,
        Some(Cell::Real(n)) => *n as i64,
        _ => 0,
    }
}

pub unsafe fn sqlite3_column_double(stmt: *mut sqlite3_stmt, index: c_int) -> f64 {
    match cell(stmt, index) {
        Some(Cell::Real(n)) => *n,
        Some(Cell::Int(n)) => *n as f64,
        _ => 0.0,
    }
}

pub unsafe fn sqlite3_column_text(stmt: *mut sqlite3_stmt, index: c_int) -> *const u8 {
    match cell(stmt, index) {
        Some(Cell::Text(bytes)) | Some(Cell::Blob(bytes)) if !bytes.is_empty() => bytes.as_ptr(),
        _ => std::ptr::null(),
    }
}

pub unsafe fn sqlite3_column_blob(stmt: *mut sqlite3_stmt, index: c_int) -> *const c_void {
    sqlite3_column_text(stmt, index) as *const c_void
}

pub unsafe fn sqlite3_column_value(stmt: *mut sqlite3_stmt, index: c_int) -> *mut sqlite3_value {
    if stmt.is_null() || index < 0 {
        return std::ptr::null_mut();
    }
    let cell = match cell(stmt, index) {
        Some(cell) => cell.clone(),
        None => Cell::Null,
    };
    let stmt = stmt_mut(stmt);
    let slot = index as usize;
    if stmt.values.len() <= slot {
        stmt.values.resize_with(slot + 1, || None);
    }
    stmt.values[slot] = Some(Box::new(SqlValue { cell }));
    stmt.values[slot].as_deref_mut().unwrap() as *mut SqlValue as *mut sqlite3_value
}

pub unsafe fn sqlite3_value_type(value: *mut sqlite3_value) -> c_int {
    match value_cell(value) {
        Some(Cell::Int(_)) => SQLITE_INTEGER,
        Some(Cell::Real(_)) => SQLITE_FLOAT,
        Some(Cell::Text(_)) => SQLITE_TEXT,
        Some(Cell::Blob(_)) => SQLITE_BLOB,
        _ => SQLITE_NULL,
    }
}

pub unsafe fn sqlite3_value_int(value: *mut sqlite3_value) -> c_int {
    sqlite3_value_int64(value) as c_int
}

pub unsafe fn sqlite3_value_int64(value: *mut sqlite3_value) -> i64 {
    match value_cell(value) {
        Some(Cell::Int(n)) => *n,
        Some(Cell::Real(n)) => *n as i64,
        _ => 0,
    }
}

pub unsafe fn sqlite3_value_double(value: *mut sqlite3_value) -> f64 {
    match value_cell(value) {
        Some(Cell::Real(n)) => *n,
        Some(Cell::Int(n)) => *n as f64,
        _ => 0.0,
    }
}

pub unsafe fn sqlite3_value_text(value: *mut sqlite3_value) -> *const u8 {
    match value_cell(value) {
        Some(Cell::Text(bytes)) | Some(Cell::Blob(bytes)) if !bytes.is_empty() => bytes.as_ptr(),
        _ => std::ptr::null(),
    }
}

pub unsafe fn sqlite3_value_blob(value: *mut sqlite3_value) -> *const c_void {
    sqlite3_value_text(value) as *const c_void
}

pub unsafe fn sqlite3_value_bytes(value: *mut sqlite3_value) -> c_int {
    match value_cell(value) {
        Some(Cell::Text(bytes)) => bytes.len().saturating_sub(1) as c_int,
        Some(Cell::Blob(bytes)) => bytes.len() as c_int,
        _ => 0,
    }
}

pub unsafe fn sqlite3_value_dup(value: *mut sqlite3_value) -> *mut sqlite3_value {
    if value.is_null() {
        return std::ptr::null_mut();
    }
    Box::into_raw(Box::new((*(value as *const SqlValue)).clone())) as *mut sqlite3_value
}

pub unsafe fn sqlite3_value_free(value: *mut sqlite3_value) {
    if !value.is_null() {
        drop(Box::from_raw(value as *mut SqlValue));
    }
}

fn value_cell(value: *mut sqlite3_value) -> Option<&'static Cell> {
    if value.is_null() {
        None
    } else {
        Some(unsafe { &(*(value as *const SqlValue)).cell })
    }
}

pub unsafe fn sqlite3_column_bytes(stmt: *mut sqlite3_stmt, index: c_int) -> c_int {
    match cell(stmt, index) {
        Some(Cell::Text(bytes)) => bytes.len().saturating_sub(1) as c_int,
        Some(Cell::Blob(bytes)) => bytes.len() as c_int,
        _ => 0,
    }
}

pub unsafe fn sqlite3_changes(db: *mut sqlite3) -> c_int {
    sqlite3_changes64(db) as c_int
}

pub unsafe fn sqlite3_changes64(db: *mut sqlite3) -> i64 {
    if db.is_null() {
        0
    } else {
        db_mut(db).changes
    }
}

pub unsafe fn sqlite3_total_changes(db: *mut sqlite3) -> c_int {
    sqlite3_total_changes64(db) as c_int
}

pub unsafe fn sqlite3_total_changes64(db: *mut sqlite3) -> i64 {
    if db.is_null() {
        0
    } else {
        db_mut(db).total_changes
    }
}

pub unsafe fn sqlite3_last_insert_rowid(db: *mut sqlite3) -> i64 {
    if db.is_null() {
        0
    } else {
        db_mut(db).last_insert_rowid
    }
}

pub unsafe fn sqlite3_get_autocommit(db: *mut sqlite3) -> c_int {
    if db.is_null() || db_mut(db).autocommit {
        1
    } else {
        0
    }
}

pub unsafe fn sqlite3_db_handle(stmt: *mut sqlite3_stmt) -> *mut sqlite3 {
    if stmt.is_null() {
        std::ptr::null_mut()
    } else {
        stmt_mut(stmt).db
    }
}

pub unsafe fn sqlite3_db_filename(db: *mut sqlite3, _name: *const c_char) -> *const c_char {
    if db.is_null() {
        std::ptr::null()
    } else {
        db_mut(db).filename.as_ptr()
    }
}

pub unsafe fn sqlite3_db_name(db: *mut sqlite3, index: c_int) -> *const c_char {
    if db.is_null() || index != 0 {
        std::ptr::null()
    } else {
        c"main".as_ptr()
    }
}

pub unsafe fn sqlite3_db_readonly(_db: *mut sqlite3, _name: *const c_char) -> c_int {
    0
}

pub unsafe fn sqlite3_stmt_readonly(stmt: *mut sqlite3_stmt) -> c_int {
    if stmt.is_null() {
        return 0;
    }
    let sql = stmt_mut(stmt).sql.trim_start().to_ascii_uppercase();
    i32::from(sql.starts_with("SELECT") || sql.starts_with("PRAGMA") || sql.starts_with("WITH"))
}

pub unsafe fn sqlite3_stmt_isexplain(_stmt: *mut sqlite3_stmt) -> c_int {
    0
}

pub unsafe fn sqlite3_stmt_busy(stmt: *mut sqlite3_stmt) -> c_int {
    if stmt.is_null() {
        0
    } else {
        i32::from(stmt_mut(stmt).started)
    }
}

pub unsafe fn sqlite3_stmt_status(_stmt: *mut sqlite3_stmt, _kind: c_int, _reset: c_int) -> c_int {
    0
}

pub unsafe fn sqlite3_interrupt(_db: *mut sqlite3) {}

pub unsafe fn sqlite3_is_interrupted(_db: *mut sqlite3) -> c_int {
    0
}

pub unsafe fn sqlite3_next_stmt(_db: *mut sqlite3, _stmt: *mut sqlite3_stmt) -> *mut sqlite3_stmt {
    std::ptr::null_mut()
}

pub unsafe fn sqlite3_txn_state(db: *mut sqlite3, _schema: *const c_char) -> c_int {
    if db.is_null() || db_mut(db).autocommit {
        0
    } else {
        1
    }
}

pub unsafe fn sqlite3_malloc(n: c_int) -> *mut c_void {
    if n < 0 {
        return std::ptr::null_mut();
    }
    let mut bytes = Vec::with_capacity(n as usize);
    bytes.resize(n as usize, 0);
    let ptr = bytes.as_mut_ptr() as *mut c_void;
    heap().lock().unwrap_or_else(|e| e.into_inner()).push(bytes);
    ptr
}

pub unsafe fn sqlite3_free(ptr: *mut c_void) {
    if ptr.is_null() {
        return;
    }
    let mut heap = heap().lock().unwrap_or_else(|e| e.into_inner());
    if let Some(i) = heap.iter().position(|b| b.as_ptr() as *mut c_void == ptr) {
        heap.swap_remove(i);
    }
}

fn bind(stmt: *mut sqlite3_stmt, index: c_int, cell: Cell) -> c_int {
    if stmt.is_null() || index <= 0 {
        return SQLITE_RANGE;
    }
    let stmt = unsafe { stmt_mut(stmt) };
    let index = index as usize;
    if index >= stmt.params.len() {
        return SQLITE_RANGE;
    }
    stmt.params[index] = cell;
    SQLITE_OK
}

fn cell(stmt: *mut sqlite3_stmt, index: c_int) -> Option<&'static Cell> {
    if stmt.is_null() || index < 0 {
        return None;
    }
    let stmt = unsafe { stmt_mut(stmt) };
    if stmt.row_at == 0 {
        return None;
    }
    stmt.rows
        .get(stmt.row_at - 1)?
        .get(index as usize)
}

fn fail(stmt: &mut Stmt, message: &str) {
    stmt.failed = true;
    let db = unsafe { db_mut(stmt.db) };
    db.errcode = SQLITE_ERROR;
    db.errmsg = cstring(message.as_bytes());
}

fn apply_reply(stmt: &mut Stmt, reply: &[u8]) -> Result<(), String> {
    if reply.is_empty() {
        return Err("empty sqlite reply".into());
    }
    let mut i = 0usize;
    if reply[0] == 1 {
        i = 1;
        let message = read_blob(reply, &mut i).unwrap_or_else(|_| b"sql error".to_vec());
        return Err(String::from_utf8_lossy(&message).into_owned());
    }
    i = 1;
    let changes = read_i64(reply, &mut i)?;
    let rowid = read_i64(reply, &mut i)?;
    let ncols = read_u32(reply, &mut i)? as usize;
    let mut columns = Vec::with_capacity(ncols);
    for _ in 0..ncols {
        let name = read_blob(reply, &mut i)?;
        columns.push(cstring(&name));
    }
    let nrows = read_u32(reply, &mut i)? as usize;
    let mut rows = Vec::with_capacity(nrows);
    for _ in 0..nrows {
        let mut row = Vec::with_capacity(ncols);
        for _ in 0..ncols {
            row.push(read_cell(reply, &mut i)?);
        }
        rows.push(row);
    }
    let query = !columns.is_empty();
    let db = unsafe { db_mut(stmt.db) };
    db.errcode = SQLITE_OK;
    db.errmsg = cstring(b"not an error");
    if !query {
        db.total_changes += changes.max(0);
        db.changes = changes.max(0);
        if rowid != 0 {
            db.last_insert_rowid = rowid;
        }
        let word = first_word(&stmt.sql);
        if word == "BEGIN" {
            db.autocommit = false;
        } else if word == "COMMIT" || word == "END" || word == "ROLLBACK" {
            db.autocommit = true;
        }
    }
    stmt.types = rows
        .first()
        .map(|row| row.iter().map(cell_type).collect())
        .unwrap_or_default();
    stmt.columns = columns;
    stmt.rows = rows;
    stmt.values.clear();
    stmt.row_at = 0;
    Ok(())
}

/// sqlx reads column names after prepare and before the first step. Run a
/// returning statement once so those names exist, then drop the rows. The
/// real step runs the statement again with the bound parameters.
fn ensure_columns(stmt: &mut Stmt) {
    if stmt.started || stmt.failed || !stmt.columns.is_empty() || !returns_rows(&stmt.sql) {
        return;
    }
    let params = encode_params(&stmt.params);
    let Ok(reply) = host_exec(stmt.sql.as_bytes(), &params) else {
        return;
    };
    if apply_reply(stmt, &reply).is_err() {
        return;
    }
    stmt.rows.clear();
    stmt.values.clear();
    stmt.row_at = 0;
}

fn returns_rows(sql: &str) -> bool {
    match first_word(sql).as_str() {
        "SELECT" | "WITH" | "VALUES" | "EXPLAIN" => true,
        "PRAGMA" => !sql.contains('='),
        _ => false,
    }
}

fn cell_type(cell: &Cell) -> c_int {
    match cell {
        Cell::Int(_) => SQLITE_INTEGER,
        Cell::Real(_) => SQLITE_FLOAT,
        Cell::Text(_) => SQLITE_TEXT,
        Cell::Blob(_) => SQLITE_BLOB,
        Cell::Null => SQLITE_NULL,
    }
}

fn first_word(sql: &str) -> String {
    sql.split(|c: char| c.is_whitespace() || c == ';')
        .find(|w| !w.is_empty())
        .unwrap_or("")
        .to_ascii_uppercase()
}

fn host_exec(sql: &[u8], params: &[u8]) -> Result<Vec<u8>, String> {
    let id = match lacho_platform_host::sqlite_exec(sql, params).map_err(|_| "sqlite call failed")? {
        lacho_platform_host::HostBytes::Ready(bytes) => return Ok(bytes),
        lacho_platform_host::HostBytes::Pending(id) => id,
    };
    loop {
        match lacho_platform_host::io_poll(id).map_err(|_| "sqlite call failed")? {
            lacho_platform_host::HostBytes::Ready(bytes) => return Ok(bytes),
            lacho_platform_host::HostBytes::Pending(_) => unsafe { lacho_wait_job(id) },
        }
    }
}

unsafe extern "C" {
    /// The tokio shim: the main thread runs its other tasks meanwhile, another
    /// guest thread blocks on this job.
    fn lacho_wait_job(id: i32);
}

fn encode_params(params: &[Cell]) -> Vec<u8> {
    let mut out = Vec::new();
    let n = params.len().saturating_sub(1) as u32;
    out.extend_from_slice(&n.to_le_bytes());
    for cell in params.iter().skip(1) {
        match cell {
            Cell::Null => out.push(0),
            Cell::Int(n) => {
                out.push(1);
                out.extend_from_slice(&n.to_le_bytes());
            }
            Cell::Real(n) => {
                out.push(2);
                out.extend_from_slice(&n.to_le_bytes());
            }
            Cell::Text(bytes) => {
                out.push(3);
                let body = bytes.strip_suffix(&[0]).unwrap_or(bytes);
                out.extend_from_slice(&(body.len() as u32).to_le_bytes());
                out.extend_from_slice(body);
            }
            Cell::Blob(bytes) => {
                out.push(4);
                out.extend_from_slice(&(bytes.len() as u32).to_le_bytes());
                out.extend_from_slice(bytes);
            }
        }
    }
    out
}

fn read_cell(bytes: &[u8], i: &mut usize) -> Result<Cell, String> {
    let kind = *bytes.get(*i).ok_or("truncated cell")?;
    *i += 1;
    Ok(match kind {
        0 => Cell::Null,
        1 => Cell::Int(read_i64(bytes, i)?),
        2 => Cell::Real(f64::from_le_bytes(
            read_n::<8>(bytes, i)?.try_into().unwrap(),
        )),
        3 => Cell::Text(with_nul(read_blob(bytes, i)?)),
        4 => Cell::Blob(read_blob(bytes, i)?),
        _ => return Err("unknown cell".into()),
    })
}

fn read_u32(bytes: &[u8], i: &mut usize) -> Result<u32, String> {
    Ok(u32::from_le_bytes(
        read_n::<4>(bytes, i)?.try_into().unwrap(),
    ))
}

fn read_i64(bytes: &[u8], i: &mut usize) -> Result<i64, String> {
    Ok(i64::from_le_bytes(
        read_n::<8>(bytes, i)?.try_into().unwrap(),
    ))
}

fn read_blob(bytes: &[u8], i: &mut usize) -> Result<Vec<u8>, String> {
    let n = read_u32(bytes, i)? as usize;
    let end = i.checked_add(n).ok_or("truncated blob")?;
    let slice = bytes.get(*i..end).ok_or("truncated blob")?;
    *i = end;
    Ok(slice.to_vec())
}

fn read_n<const N: usize>(bytes: &[u8], i: &mut usize) -> Result<[u8; N], String> {
    let end = i.checked_add(N).ok_or("truncated")?;
    let slice = bytes.get(*i..end).ok_or("truncated")?;
    *i = end;
    let mut out = [0u8; N];
    out.copy_from_slice(slice);
    Ok(out)
}

fn with_nul(mut bytes: Vec<u8>) -> Vec<u8> {
    bytes.push(0);
    bytes
}

unsafe fn owned_text(ptr: *const c_char, n: c_int, dtor: sqlite3_destructor_type) -> Vec<u8> {
    let bytes = if ptr.is_null() {
        Vec::new()
    } else if n < 0 {
        CStr::from_ptr(ptr).to_bytes().to_vec()
    } else {
        std::slice::from_raw_parts(ptr as *const u8, n as usize).to_vec()
    };
    call_dtor(ptr as *mut c_void, dtor);
    bytes
}

unsafe fn owned_bytes(ptr: *const c_void, n: c_int, dtor: sqlite3_destructor_type) -> Vec<u8> {
    let bytes = if ptr.is_null() || n <= 0 {
        Vec::new()
    } else {
        std::slice::from_raw_parts(ptr as *const u8, n as usize).to_vec()
    };
    call_dtor(ptr as *mut c_void, dtor);
    bytes
}

unsafe fn call_dtor(ptr: *mut c_void, dtor: sqlite3_destructor_type) {
    if let Some(dtor) = dtor {
        if !is_transient(dtor) {
            dtor(ptr);
        }
    }
}

fn is_transient(dtor: unsafe extern "C" fn(*mut c_void)) -> bool {
    unsafe { std::mem::transmute::<_, usize>(dtor) == usize::MAX }
}

unsafe fn sql_bytes<'a>(ptr: *const c_char, n: c_int) -> &'a [u8] {
    if ptr.is_null() {
        return b"";
    }
    if n < 0 {
        CStr::from_ptr(ptr).to_bytes()
    } else {
        std::slice::from_raw_parts(ptr as *const u8, n as usize)
    }
}

/// Byte index just past the first statement. `empty` when that statement has
/// no SQL (whitespace or a bare `;`).
fn statement_end(sql: &[u8]) -> (bool, usize) {
    let mut i = 0usize;
    let mut saw = false;
    while i < sql.len() {
        match sql[i] {
            b' ' | b'\t' | b'\n' | b'\r' | 0x0c => i += 1,
            b'-' if sql.get(i + 1) == Some(&b'-') => {
                i += 2;
                while i < sql.len() && sql[i] != b'\n' {
                    i += 1;
                }
            }
            b'/' if sql.get(i + 1) == Some(&b'*') => {
                i += 2;
                while i + 1 < sql.len() && !(sql[i] == b'*' && sql[i + 1] == b'/') {
                    i += 1;
                }
                i = (i + 2).min(sql.len());
            }
            b'\'' | b'"' | b'`' => {
                saw = true;
                let quote = sql[i];
                i += 1;
                while i < sql.len() {
                    if sql[i] == quote {
                        i += 1;
                        if sql.get(i) == Some(&quote) {
                            i += 1;
                            continue;
                        }
                        break;
                    }
                    i += 1;
                }
            }
            b';' => return (!saw, i + 1),
            _ => {
                saw = true;
                i += 1;
            }
        }
    }
    (!saw, sql.len())
}

fn placeholders(sql: &str) -> (i32, Vec<Option<CString>>) {
    let bytes = sql.as_bytes();
    let mut i = 0usize;
    let mut count = 0i32;
    let mut names: Vec<Option<CString>> = vec![None];
    let mut next = 1i32;
    while i < bytes.len() {
        match bytes[i] {
            b'\'' | b'"' | b'`' => {
                let quote = bytes[i];
                i += 1;
                while i < bytes.len() {
                    if bytes[i] == quote {
                        i += 1;
                        if bytes.get(i) == Some(&quote) {
                            i += 1;
                            continue;
                        }
                        break;
                    }
                    i += 1;
                }
            }
            b'?' => {
                i += 1;
                let start = i;
                while i < bytes.len() && bytes[i].is_ascii_digit() {
                    i += 1;
                }
                let index = if start == i {
                    let n = next;
                    next += 1;
                    n
                } else {
                    let n: i32 = std::str::from_utf8(&bytes[start..i]).unwrap_or("0").parse().unwrap_or(0);
                    next = next.max(n + 1);
                    n
                };
                ensure(&mut names, &mut count, index);
            }
            b':' | b'@' | b'$' => {
                let start = i;
                i += 1;
                while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                    i += 1;
                }
                if i == start + 1 {
                    continue;
                }
                let name = cstring(&bytes[start..i]);
                if let Some(existing) = names.iter().position(|n| n.as_ref() == Some(&name)) {
                    let _ = existing;
                    continue;
                }
                let index = next;
                next += 1;
                ensure(&mut names, &mut count, index);
                names[index as usize] = Some(name);
            }
            _ => i += 1,
        }
    }
    (count, names)
}

fn ensure(names: &mut Vec<Option<CString>>, count: &mut i32, index: i32) {
    if index <= 0 {
        return;
    }
    *count = (*count).max(index);
    while names.len() <= index as usize {
        names.push(None);
    }
}
