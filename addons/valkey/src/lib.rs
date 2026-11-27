//! Standalone WASI Valkey-compatible RESP addon.
//!
//! Built as its own `lacho-valkey.wasm`. The host instantiates it beside the
//! app guest and preopens the app's valkey directory at `/data`.
//!
//! Generic addon ABI (all `extern "C"`, little-endian lengths):
//!
//! - `lacho_addon_open() -> i32`
//! - `lacho_addon_call(in_ptr, in_len, out_ptr, out_cap) -> i32`
//! - `lacho_addon_close() / lacho_addon_abandon() / alloc / free`
//!
//! Methods (decoded from the generic call packet):
//! - `wire` args: `{ bytes: bytes }` — RESP in, RESP out (fake client)
//! - `save` — `rdbSave` to `/data/dump.rdb`, then close the fd

use std::path::Path;
use std::slice;
use std::sync::Mutex;

use anyhow::{anyhow, bail, Result};
use lacho_addon_protocol::{decode_call, encode_reply, Call, Reply, Value};

mod cmd;
mod rdb;
mod resp;
mod store;

use store::Store;

const RDB_PATH: &str = "/valkey/dump.rdb";

struct Engine {
    booted: bool,
    store: Store,
}

impl Engine {
    fn new() -> Self {
        Self {
            booted: false,
            store: Store::default(),
        }
    }
}

static ENGINE: Mutex<Option<Engine>> = Mutex::new(None);

fn with_engine<T>(f: impl FnOnce(&mut Engine) -> Result<T>) -> Result<T> {
    let mut guard = ENGINE.lock().map_err(|_| anyhow!("engine lock poisoned"))?;
    let engine = guard.as_mut().ok_or_else(|| anyhow!("not open"))?;
    f(engine)
}

fn open_engine() -> Result<()> {
    let mut guard = ENGINE.lock().map_err(|_| anyhow!("engine lock poisoned"))?;
    if guard.is_none() {
        *guard = Some(Engine::new());
    }
    let engine = guard.as_mut().expect("engine just inserted");
    if engine.booted {
        // Post-snap restore: heap already has the dataset. Do not rdbLoad.
        return Ok(());
    }
    let path = Path::new(RDB_PATH);
    if path.is_file() {
        rdb::load(path, &mut engine.store)?;
        eprintln!("[lacho-valkey] rdbLoad {RDB_PATH}");
    }
    engine.booted = true;
    eprintln!("[lacho-valkey] open");
    Ok(())
}

fn close_engine() -> Result<()> {
    let mut guard = ENGINE.lock().map_err(|_| anyhow!("engine lock poisoned"))?;
    *guard = None;
    Ok(())
}

fn abandon_engine() -> Result<()> {
    // No RDB fd is kept open except during save/load. Dataset stays in the heap.
    let mut guard = ENGINE.lock().map_err(|_| anyhow!("engine lock poisoned"))?;
    if let Some(engine) = guard.as_mut() {
        engine.booted = true;
    }
    Ok(())
}

fn save_rdb() -> Result<()> {
    with_engine(|engine| {
        rdb::save(Path::new(RDB_PATH), &mut engine.store)?;
        eprintln!("[lacho-valkey] rdbSave {RDB_PATH}");
        Ok(())
    })
}

fn wire_bytes(input: &[u8]) -> Result<Vec<u8>> {
    with_engine(|engine| {
        let (frames, consumed) = resp::parse_all(input).map_err(|e| anyhow!("{e}"))?;
        if consumed != input.len() && frames.is_empty() {
            bail!("incomplete RESP");
        }
        let mut out = Vec::new();
        for frame in frames {
            let args = frame
                .into_cmd_args()
                .ok_or_else(|| anyhow!("command must be a RESP array"))?;
            let reply = cmd::dispatch(&mut engine.store, &args);
            out.extend_from_slice(&resp::encode(&reply));
        }
        Ok(out)
    })
}

fn value_bytes(value: &Value) -> Option<&[u8]> {
    match value {
        Value::Bytes(b) | Value::Text(b) => Some(b),
        _ => None,
    }
}

fn handle_call(call: &Call) -> Result<Value> {
    match call.method.as_str() {
        "wire" => {
            let bytes = call
                .args
                .map_get("bytes")
                .and_then(value_bytes)
                .ok_or_else(|| anyhow!("wire requires bytes"))?;
            let reply = wire_bytes(bytes)?;
            Ok(Value::Bytes(reply))
        }
        "save" => {
            save_rdb()?;
            Ok(Value::Null)
        }
        other => bail!("unknown valkey method `{other}`"),
    }
}

fn write_out(out_ptr: *mut u8, out_cap: u32, bytes: &[u8]) -> i32 {
    if out_ptr.is_null() || bytes.len() > out_cap as usize {
        return -4;
    }
    unsafe {
        slice::from_raw_parts_mut(out_ptr, bytes.len()).copy_from_slice(bytes);
    }
    bytes.len() as i32
}

fn encode_error(message: impl Into<String>) -> Vec<u8> {
    encode_reply(&Reply::Err(message.into())).unwrap_or_default()
}

#[no_mangle]
pub extern "C" fn lacho_addon_open() -> i32 {
    match open_engine() {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("[lacho-valkey] open failed: {e:#}");
            -3
        }
    }
}

#[no_mangle]
pub extern "C" fn lacho_addon_close() -> i32 {
    match close_engine() {
        Ok(()) => 0,
        Err(_) => -3,
    }
}

#[no_mangle]
pub extern "C" fn lacho_addon_abandon() -> i32 {
    match abandon_engine() {
        Ok(()) => 0,
        Err(_) => -3,
    }
}

#[no_mangle]
pub extern "C" fn lacho_addon_call(
    in_ptr: *const u8,
    in_len: u32,
    out_ptr: *mut u8,
    out_cap: u32,
) -> i32 {
    if in_ptr.is_null() || in_len == 0 {
        return write_out(out_ptr, out_cap, &encode_error("empty request"));
    }
    if ENGINE.lock().ok().and_then(|g| g.as_ref().map(|_| ())).is_none() {
        return -2;
    }

    let input = unsafe { slice::from_raw_parts(in_ptr, in_len as usize) };
    let call = match decode_call(input) {
        Ok(call) => call,
        Err(e) => return write_out(out_ptr, out_cap, &encode_error(format!("bad packet: {e}"))),
    };

    let reply = match handle_call(&call) {
        Ok(value) => Reply::Ok(value),
        Err(e) => Reply::Err(format!("{e:#}")),
    };
    match encode_reply(&reply) {
        Ok(bytes) => write_out(out_ptr, out_cap, &bytes),
        Err(e) => write_out(
            out_ptr,
            out_cap,
            &encode_error(format!("encode reply: {e}")),
        ),
    }
}

/// RESP in, RESP out. Pointers are this module's memory. Address 0 is valid.
/// Returns 0, 2 when `out_cap` is short (`*n_out` = needed), or -1.
#[no_mangle]
pub unsafe extern "C" fn lacho_valkey_wire(
    _id: i32,
    in_ptr: i32,
    in_len: i32,
    out_ptr: i32,
    out_cap: i32,
    n_out: i32,
) -> i32 {
    if in_ptr < 0 || in_len < 0 || out_ptr < 0 || out_cap < 0 || n_out < 0 {
        return -1;
    }
    if open_engine().is_err() {
        return -1;
    }
    let input = if in_len == 0 {
        Vec::new()
    } else {
        guest_bytes(in_ptr, in_len)
    };
    // The caller retries a short buffer with the same bytes: hand back the
    // kept reply instead of running the commands (INCR, SET...) again.
    let kept = PENDING.lock().ok().and_then(|mut g| g.take()).and_then(|(k, reply)| (k == input).then_some(reply));
    let reply = match kept {
        Some(reply) => reply,
        None => match wire_bytes(&input) {
            Ok(bytes) => bytes,
            Err(_) => return -1,
        },
    };
    guest_write(n_out, &(reply.len() as i32).to_le_bytes());
    if reply.len() > out_cap as usize {
        if let Ok(mut g) = PENDING.lock() {
            *g = Some((input, reply));
        }
        return 2;
    }
    guest_write(out_ptr, &reply);
    0
}

/// One reply that did not fit, for the caller's immediate retry. Any other
/// call drops it.
static PENDING: Mutex<Option<(Vec<u8>, Vec<u8>)>> = Mutex::new(None);

fn guest_bytes(ptr: i32, len: i32) -> Vec<u8> {
    let mut out = vec![0u8; len as usize];
    unsafe {
        let src = std::hint::black_box(ptr as u32) as *const u8;
        for (i, byte) in out.iter_mut().enumerate() {
            *byte = std::ptr::read_volatile(src.add(i));
        }
    }
    out
}

fn guest_write(ptr: i32, bytes: &[u8]) {
    unsafe {
        let dst = std::hint::black_box(ptr as u32) as *mut u8;
        for (i, byte) in bytes.iter().enumerate() {
            std::ptr::write_volatile(dst.add(i), *byte);
        }
    }
}

#[no_mangle]
pub extern "C" fn lacho_addon_alloc(size: u32) -> *mut u8 {
    let mut buf = Vec::<u8>::with_capacity(size as usize);
    let ptr = buf.as_mut_ptr();
    std::mem::forget(buf);
    ptr
}

#[no_mangle]
pub unsafe extern "C" fn lacho_addon_free(ptr: *mut u8, size: u32) {
    if ptr.is_null() {
        return;
    }
    let _ = Vec::from_raw_parts(ptr, 0, size as usize);
}
