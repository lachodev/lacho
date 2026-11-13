//! Engines linked into the guest module (one wasm, one memory).
//!
//! SQLite and Valkey keep their `lacho_addon_*` ABI under a prefix
//! (`sqlite:`, `valkey:`); Postgres is driven by [`super::pglite`]. The host
//! calls these on the guest's own store: before the guest starts, from inside
//! its `wait` import (gateway / console packets), and before an idle dump.

use std::path::Path;

use anyhow::{bail, Context, Result};
use wasmtime::{AsContextMut, Instance};

use crate::WasmtimeResult;

/// Export prefix of a merged engine kind.
pub fn prefix(kind: &str) -> Option<&'static str> {
    match kind {
        "sqlite" => Some(crate::merge::SQLITE_EXPORT_PREFIX),
        "valkey" => Some(crate::merge::VALKEY_EXPORT_PREFIX),
        "postgres" => Some(crate::merge::PG_EXPORT_PREFIX),
        _ => None,
    }
}

/// Engine kinds linked into `module`.
pub fn kinds(module: &wasmtime::Module) -> Vec<&'static str> {
    // A threaded module runs each engine on a thread of its own, not in
    // the guest's calls.
    if crate::merge::is_threaded(module) {
        return Vec::new();
    }
    crate::merge::merged_kinds_of(module.exports().map(|e| e.name().to_string()))
}

/// Data directory and WASI mount the engine expects (same as its sibling).
pub fn mount(kind: &str) -> String {
    format!("/{kind}")
}

/// One addon-protocol packet to a merged `lacho_addon_*` engine (SQLite,
/// Valkey). Same contract as the sibling's `call_packet`.
pub async fn call_packet<S>(mut store: S, instance: &Instance, kind: &str, request: &[u8]) -> Result<Vec<u8>>
where
    S: AsContextMut,
    S::Data: Send,
{
    let p = prefix(kind).with_context(|| format!("no merged engine `{kind}`"))?;
    let name = |f: &str| format!("{p}{f}");
    let open = instance
        .get_typed_func::<(), i32>(&mut store, &name("lacho_addon_open"))
        .wt()?;
    let rc = open.call_async(&mut store, ()).await.wt().context("lacho_addon_open")?;
    if rc != 0 {
        bail!("{kind}: lacho_addon_open returned {rc}");
    }
    let alloc = instance
        .get_typed_func::<(u32,), i32>(&mut store, &name("lacho_addon_alloc"))
        .wt()?;
    let free = instance
        .get_typed_func::<(i32, u32), ()>(&mut store, &name("lacho_addon_free"))
        .wt()?;
    let call = instance
        .get_typed_func::<(i32, i32, i32, i32), i32>(&mut store, &name("lacho_addon_call"))
        .wt()?;
    let memory = instance
        .get_memory(&mut store, "memory")
        .context("merged guest has no memory")?;
    let in_len = u32::try_from(request.len()).context("addon request too large")?;
    let mut out_cap: u32 = 256 * 1024;
    for _ in 0..4 {
        let in_ptr = alloc.call_async(&mut store, (in_len.max(1),)).await.wt()?;
        if in_ptr == 0 {
            bail!("{kind}: alloc returned null");
        }
        memory.write(&mut store, in_ptr as u32 as usize, request)?;
        let out_ptr = alloc.call_async(&mut store, (out_cap,)).await.wt()?;
        if out_ptr == 0 {
            let _ = free.call_async(&mut store, (in_ptr, in_len.max(1))).await;
            bail!("{kind}: alloc returned null for response");
        }
        let n = call
            .call_async(&mut store, (in_ptr, in_len as i32, out_ptr, out_cap as i32))
            .await
            .wt()
            .with_context(|| format!("{kind}: lacho_addon_call trapped"))?;
        let _ = free.call_async(&mut store, (in_ptr, in_len.max(1))).await;
        if n == -4 {
            let _ = free.call_async(&mut store, (out_ptr, out_cap)).await;
            out_cap = out_cap.saturating_mul(2);
            continue;
        }
        if n < 0 {
            let _ = free.call_async(&mut store, (out_ptr, out_cap)).await;
            bail!("{kind}: lacho_addon_call returned {n}");
        }
        let mut out = vec![0u8; n as usize];
        memory.read(&store, out_ptr as u32 as usize, &mut out)?;
        let _ = free.call_async(&mut store, (out_ptr, out_cap)).await;
        return Ok(out);
    }
    bail!("{kind}: response exceeded growth retries")
}

/// Any merged engine: Postgres through its wire, the others by packet.
pub async fn handle<S>(store: S, instance: &Instance, durable: &Path, kind: &str, request: &[u8]) -> Result<Vec<u8>>
where
    S: AsContextMut,
    S::Data: Send,
{
    if kind == "postgres" {
        let pgdata = durable.join("postgres").join("pglite").join("base");
        return super::pglite::merged_handle_call(store, instance, &pgdata, request).await;
    }
    call_packet(store, instance, kind, request).await
}

/// Push durable bytes before the guest image is dumped or dropped: Valkey
/// `save`, SQLite `checkpoint` (when supported), Postgres `CHECKPOINT`.
pub async fn flush_all<S>(mut store: S, instance: &Instance, durable: &Path, kinds: &[&str]) -> Vec<String>
where
    S: AsContextMut,
    S::Data: Send,
{
    let mut errors = Vec::new();
    for kind in kinds {
        let result = match *kind {
            "postgres" => {
                let pgdata = durable.join("postgres").join("pglite").join("base");
                super::pglite::merged_cma_wire(&mut store, instance, &pgdata, &super::pglite::encode_checkpoint())
                    .await
                    .map(|_| ())
            }
            "valkey" | "sqlite" => {
                let method = if *kind == "valkey" { "save" } else { "checkpoint" };
                let packet = lacho_addon_protocol::encode_call(&lacho_addon_protocol::Call {
                    method: method.into(),
                    args: lacho_addon_protocol::Value::Null,
                });
                match packet {
                    Ok(packet) => call_packet(&mut store, instance, kind, &packet).await.map(|_| ()),
                    Err(e) => Err(anyhow::anyhow!("{e}")),
                }
            }
            _ => Ok(()),
        };
        if let Err(e) = result {
            errors.push(format!("{kind}: {e:#}"));
        }
    }
    errors
}
