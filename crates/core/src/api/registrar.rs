//! Registration surface. A plugin calls these. The host does not call a plugin by name.

use std::sync::Arc;

use axum::Router;
use serde_json::{json, Value};

use super::Api;
use crate::api::op::Op;
use crate::extensions::Extensions;
use crate::plugins::{HookMap, Interceptor, Surface, UiContribution};

pub type Mount = Arc<dyn Fn(Router<Api>) -> Router<Api> + Send + Sync>;

pub struct Registrar {
    ids: Vec<String>,
    ops: Vec<Op>,
    http: Vec<Value>,
    mounts: Vec<Mount>,
    ui: Vec<UiContribution>,
    hooks: HookMap,
}

impl Registrar {
    pub fn new() -> Self {
        Self {
            ids: Vec::new(),
            ops: Vec::new(),
            http: Vec::new(),
            mounts: Vec::new(),
            ui: Vec::new(),
            hooks: HookMap::new(),
        }
    }

    pub fn id(&mut self, id: &str) {
        self.ids.push(id.to_string());
    }

    pub fn ops(&mut self, ops: Vec<Op>) {
        self.ops.extend(ops);
    }

    /// An HTTP endpoint that is not one of the JSON operations.
    pub fn http(&mut self, name: &str, method: &str, path: &str, summary: &str) {
        self.http.push(json!({
            "name": name,
            "method": method,
            "path": path,
            "summary": summary,
            "public": false,
            "http_only": true,
        }));
    }

    pub fn mount<F>(&mut self, mount: F)
    where
        F: Fn(Router<Api>) -> Router<Api> + Send + Sync + 'static,
    {
        self.mounts.push(Arc::new(mount));
    }

    pub fn ui(&mut self, slot: &str, source: &str) {
        self.ui.push(UiContribution {
            slot: slot.to_string(),
            source: source.to_string(),
        });
    }

    pub fn hook(&mut self, event: &str, hook: Interceptor) {
        self.hooks.entry(event.to_string()).or_default().push(hook);
    }

    pub fn finish(self, extensions: &Extensions) -> Built {
        let mut plugins = self.ids;
        plugins.extend(extensions.ids().iter().cloned());
        let mut ui = self.ui;
        ui.extend(extensions.ui().iter().cloned());
        Built {
            ops: self.ops,
            http: self.http,
            mounts: self.mounts,
            native_hooks: self.hooks,
            surface: Surface { plugins, ui },
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;

    #[test]
    fn ui_and_hooks_stay_on_the_registration() {
        let mut reg = Registrar::new();
        reg.ui("sidebar.usage", "UsageMeters");
        reg.hook(
            "before_create_org",
            Arc::new(|name, _| {
                if name == "nope" {
                    Err("no".into())
                } else {
                    Ok(())
                }
            }),
        );
        let built = reg.finish(&Extensions::new());
        assert_eq!(built.surface.ui[0].slot, "sidebar.usage");
        assert_eq!(built.surface.ui[0].source, "UsageMeters");
        let hook = &built.native_hooks["before_create_org"][0];
        assert!(hook("ok", "").is_ok());
        assert_eq!(hook("nope", "").unwrap_err(), "no");
    }
}

pub struct Built {
    pub ops: Vec<Op>,
    pub http: Vec<Value>,
    pub mounts: Vec<Mount>,
    pub native_hooks: HookMap,
    pub surface: Surface,
}
