//! Reuse one guest `cabi_realloc` slot for host→guest copies.
//!
//! The guest copies its input out before the call returns; the next call
//! overwrites it. The slot only grows, so steady-state requests do not allocate in the guest
//! and a guest allocator that never returns memory does not leak per request.

use anyhow::{bail, Context, Result};

use crate::WasmtimeResult;
use wasmtime::{Store, TypedFunc};

use crate::HostState;

pub fn need_grow(ptr: i32, cap: i32, needed: i32) -> bool {
    ptr == 0 || needed > cap
}

pub fn next_cap(cap: i32, needed: i32) -> i32 {
    needed.max(cap).max(1)
}

pub fn ensure_store(
    realloc: &TypedFunc<(i32, i32, i32, i32), i32>,
    store: &mut Store<HostState>,
    needed: i32,
) -> Result<i32> {
    let (ptr, cap) = {
        let data = store.data();
        (data.cabi_xfer_ptr, data.cabi_xfer_cap)
    };
    if !need_grow(ptr, cap, needed) {
        return Ok(ptr);
    }
    let new_cap = next_cap(cap, needed);
    let new_ptr = realloc
        .call(&mut *store, (ptr, cap, 1, new_cap))
        .wt().context("cabi_realloc grow xfer slot")?;
    if new_ptr == 0 {
        bail!("cabi_realloc returned null for xfer slot");
    }
    let data = store.data_mut();
    data.cabi_xfer_ptr = new_ptr;
    data.cabi_xfer_cap = new_cap;
    Ok(new_ptr)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reuses_slot_when_payload_fits() {
        assert!(!need_grow(64, 4096, 100));
        assert_eq!(next_cap(4096, 100), 4096);
    }

    #[test]
    fn grows_from_empty() {
        assert!(need_grow(0, 0, 80));
        assert_eq!(next_cap(0, 80), 80);
    }

    #[test]
    fn grows_when_payload_exceeds_cap() {
        assert!(need_grow(64, 32, 80));
        assert_eq!(next_cap(32, 80), 80);
    }
}
