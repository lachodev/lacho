//! Engines linked into the guest module (one wasm, one memory).
//!
//! Each engine's exports carry a prefix (`sqlite:`, `valkey:`, `pg:`). The
//! host calls them on the engine's own thread, an instance of the module on
//! the app's shared memory ([`super::instance`]).

/// Export prefix of a merged engine kind.
pub fn prefix(kind: &str) -> Option<&'static str> {
    match kind {
        "sqlite" => Some(crate::merge::SQLITE_EXPORT_PREFIX),
        "valkey" => Some(crate::merge::VALKEY_EXPORT_PREFIX),
        "postgres" => Some(crate::merge::PG_EXPORT_PREFIX),
        _ => None,
    }
}
