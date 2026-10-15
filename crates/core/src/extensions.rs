//! Extensions loaded from `lacho.toml`. Each library exports
//! `lacho_extension_init` and registers for events the engine already has.
//! With no libraries, every event allows the call.

use std::ffi::{c_char, CStr, CString};
use std::path::Path;
use std::sync::{Arc, Mutex};

use anyhow::{Context, Result};
use libloading::{Library, Symbol};

type HookFn = unsafe extern "C" fn(*const c_char, *const c_char) -> *const c_char;
type InitFn = unsafe extern "C" fn(extern "C" fn(*const c_char, HookFn));

static LOADING: Mutex<Option<Vec<HookFn>>> = Mutex::new(None);

extern "C" fn register(event: *const c_char, hook: HookFn) {
    if event.is_null() {
        return;
    }
    let name = unsafe { CStr::from_ptr(event) }.to_string_lossy();
    if name != "before_mcp" {
        tracing::warn!("extension registered unknown event `{name}`");
        return;
    }
    if let Ok(mut slot) = LOADING.lock() {
        if let Some(hooks) = slot.as_mut() {
            hooks.push(hook);
        }
    }
}

struct Inner {
    _libs: Vec<Library>,
    before_mcp: Vec<HookFn>,
}

/// Listeners installed at process start. Cheap to clone.
#[derive(Clone)]
pub struct Extensions {
    inner: Arc<Inner>,
}

impl Default for Extensions {
    fn default() -> Self {
        Self::new()
    }
}

impl Extensions {
    pub fn new() -> Self {
        Self {
            inner: Arc::new(Inner {
                _libs: Vec::new(),
                before_mcp: Vec::new(),
            }),
        }
    }

    /// Load each library and keep it mapped for the life of the process.
    pub fn load(paths: &[impl AsRef<Path>]) -> Result<Self> {
        let mut libs = Vec::new();
        let mut before_mcp = Vec::new();
        for path in paths {
            let path = path.as_ref();
            let lib = unsafe { Library::new(path) }
                .with_context(|| format!("load extension {}", path.display()))?;
            let init: Symbol<InitFn> = unsafe { lib.get(b"lacho_extension_init\0") }
                .with_context(|| format!("{} has no lacho_extension_init", path.display()))?;
            {
                let mut slot = LOADING.lock().unwrap_or_else(|e| e.into_inner());
                *slot = Some(Vec::new());
            }
            unsafe { init(register) };
            let found = LOADING
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .take()
                .unwrap_or_default();
            tracing::info!(path = %path.display(), hooks = found.len(), "loaded extension");
            before_mcp.extend(found);
            libs.push(lib);
        }
        Ok(Self {
            inner: Arc::new(Inner {
                _libs: libs,
                before_mcp,
            }),
        })
    }

    /// `kind` is `platform`, `user`, or `key`. `org_id` is set for an organization key.
    /// The first listener that returns a message rejects the call.
    pub fn before_mcp(&self, kind: &str, org_id: Option<&str>) -> Result<(), String> {
        let kind = CString::new(kind).map_err(|_| "caller kind".to_string())?;
        let org = CString::new(org_id.unwrap_or("")).map_err(|_| "org id".to_string())?;
        for hook in &self.inner.before_mcp {
            let message = unsafe { hook(kind.as_ptr(), org.as_ptr()) };
            if message.is_null() {
                continue;
            }
            let text = unsafe { CStr::from_ptr(message) }
                .to_string_lossy()
                .into_owned();
            if !text.is_empty() {
                return Err(text);
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn no_extension_allows_every_caller() {
        let ext = Extensions::new();
        assert!(ext.before_mcp("platform", None).is_ok());
        assert!(ext.before_mcp("user", None).is_ok());
        assert!(ext.before_mcp("key", Some("acme")).is_ok());
    }
}
