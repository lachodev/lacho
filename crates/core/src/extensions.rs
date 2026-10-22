//! Dynamic plugins from `lacho.toml`. A library exports `lacho_plugin_init`
//! and registers through the same hooks and UI slots as an in-process plugin.
//! The host keeps every registration. It does not recognize event names.

use std::collections::HashMap;
use std::ffi::{c_char, CStr, CString};
use std::path::Path;
use std::sync::{Arc, Mutex};

use anyhow::{Context, Result};
use libloading::{Library, Symbol};

use crate::plugins::UiContribution;

type HookFn = unsafe extern "C" fn(*const c_char, *const c_char) -> *const c_char;
type InitFn = unsafe extern "C" fn(*const PluginApi);

#[repr(C)]
struct PluginApi {
    register_id: extern "C" fn(*const c_char),
    register_hook: extern "C" fn(*const c_char, HookFn),
    register_ui: extern "C" fn(*const c_char, *const c_char),
}

struct Pending {
    id: Option<String>,
    hooks: HashMap<String, Vec<HookFn>>,
    ui: Vec<UiContribution>,
}

static LOADING: Mutex<Option<Pending>> = Mutex::new(None);

fn pending() -> Option<std::sync::MutexGuard<'static, Option<Pending>>> {
    LOADING.lock().ok()
}

extern "C" fn register_id(id: *const c_char) {
    let Some(text) = c_str(id) else {
        return;
    };
    if let Some(mut slot) = pending() {
        if let Some(pending) = slot.as_mut() {
            pending.id = Some(text);
        }
    }
}

extern "C" fn register_hook(event: *const c_char, hook: HookFn) {
    let Some(event) = c_str(event) else {
        return;
    };
    if event.is_empty() {
        return;
    }
    if let Some(mut slot) = pending() {
        if let Some(pending) = slot.as_mut() {
            pending.hooks.entry(event).or_default().push(hook);
        }
    }
}

extern "C" fn register_ui(slot_name: *const c_char, source: *const c_char) {
    let (Some(slot_name), Some(source)) = (c_str(slot_name), c_str(source)) else {
        return;
    };
    if slot_name.is_empty() {
        return;
    }
    if let Some(mut slot) = pending() {
        if let Some(pending) = slot.as_mut() {
            pending.ui.push(UiContribution {
                slot: slot_name,
                source,
            });
        }
    }
}

fn c_str(ptr: *const c_char) -> Option<String> {
    if ptr.is_null() {
        return None;
    }
    Some(
        unsafe { CStr::from_ptr(ptr) }
            .to_string_lossy()
            .into_owned(),
    )
}

struct Inner {
    _libs: Vec<Library>,
    ids: Vec<String>,
    hooks: HashMap<String, Vec<HookFn>>,
    ui: Vec<UiContribution>,
}

/// Plugins loaded from disk. Cheap to clone.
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
                ids: Vec::new(),
                hooks: HashMap::new(),
                ui: Vec::new(),
            }),
        }
    }

    /// Load each library and keep it mapped for the life of the process.
    pub fn load(paths: &[impl AsRef<Path>]) -> Result<Self> {
        let mut libs = Vec::new();
        let mut ids = Vec::new();
        let mut hooks: HashMap<String, Vec<HookFn>> = HashMap::new();
        let mut ui = Vec::new();
        for path in paths {
            let path = path.as_ref();
            let lib = unsafe { Library::new(path) }
                .with_context(|| format!("load plugin {}", path.display()))?;
            let init: Symbol<InitFn> = unsafe { lib.get(b"lacho_plugin_init\0") }
                .with_context(|| format!("{} has no lacho_plugin_init", path.display()))?;
            {
                let mut slot = LOADING.lock().unwrap_or_else(|e| e.into_inner());
                *slot = Some(Pending {
                    id: None,
                    hooks: HashMap::new(),
                    ui: Vec::new(),
                });
            }
            let api = PluginApi {
                register_id,
                register_hook,
                register_ui,
            };
            unsafe { init(&api) };
            let found = LOADING
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .take()
                .unwrap_or(Pending {
                    id: None,
                    hooks: HashMap::new(),
                    ui: Vec::new(),
                });
            let id = found.id.unwrap_or_else(|| {
                path.file_stem()
                    .map(|s| s.to_string_lossy().into_owned())
                    .unwrap_or_else(|| "plugin".into())
            });
            tracing::info!(
                path = %path.display(),
                id,
                hooks = found.hooks.values().map(Vec::len).sum::<usize>(),
                "loaded plugin"
            );
            ids.push(id);
            for (event, list) in found.hooks {
                hooks.entry(event).or_default().extend(list);
            }
            ui.extend(found.ui);
            libs.push(lib);
        }
        Ok(Self {
            inner: Arc::new(Inner {
                _libs: libs,
                ids,
                hooks,
                ui,
            }),
        })
    }

    pub fn ids(&self) -> &[String] {
        &self.inner.ids
    }

    pub fn ui(&self) -> &[UiContribution] {
        &self.inner.ui
    }

    /// Run every hook registered for `event`. The first message rejects the call.
    /// `left` and `right` are the two strings the caller chose to pass.
    pub fn call(&self, event: &str, left: &str, right: &str) -> Result<(), String> {
        let Some(hooks) = self.inner.hooks.get(event) else {
            return Ok(());
        };
        let left = CString::new(left).map_err(|_| "hook argument".to_string())?;
        let right = CString::new(right).map_err(|_| "hook argument".to_string())?;
        for hook in hooks {
            let message = unsafe { hook(left.as_ptr(), right.as_ptr()) };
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
    fn no_plugin_allows_every_event() {
        let ext = Extensions::new();
        assert!(ext.call("before_mcp", "platform", "").is_ok());
        assert!(ext.call("before_create_org", "acme", "").is_ok());
        assert!(ext.call("anything", "left", "right").is_ok());
    }
}
