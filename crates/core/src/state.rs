//! App policy helpers for attached WASM addons.
//!
//! Host policy uses `addons: [{ kind, ...options }]`. There is no legacy
//! `state` field and no compatibility shim.

use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};

/// One addon attached to an app. Host only requires `kind`; other fields are
/// addon-owned options.
#[derive(Debug, Deserialize, Serialize, Clone, PartialEq)]
pub struct AddonSpec {
    pub kind: String,
    #[serde(flatten, default, skip_serializing_if = "Map::is_empty")]
    pub options: Map<String, Value>,
}

impl AddonSpec {
    pub fn new(kind: impl Into<String>) -> Self {
        Self {
            kind: kind.into(),
            options: Map::new(),
        }
    }

    pub fn validate_kind(kind: &str) -> Result<(), String> {
        match kind {
            "sqlite" | "postgres" | "valkey" => Ok(()),
            other => Err(format!("unknown addon kind `{other}`")),
        }
    }
}

pub fn addons_from_policy(policy: &Value) -> Vec<AddonSpec> {
    let Some(list) = policy.get("addons").and_then(|v| v.as_array()) else {
        return Vec::new();
    };
    list.iter()
        .cloned()
        .filter_map(|v| serde_json::from_value::<AddonSpec>(v).ok())
        .collect()
}

pub fn write_addons(policy: &mut Value, addons: &[AddonSpec]) {
    if !policy.is_object() {
        *policy = json!({});
    }
    let obj = policy.as_object_mut().expect("policy object");
    obj.remove("state");
    obj.insert(
        "addons".into(),
        serde_json::to_value(addons).expect("addons"),
    );
}

pub fn upsert_addon(policy: &mut Value, addon: AddonSpec) -> Result<Vec<AddonSpec>, String> {
    AddonSpec::validate_kind(&addon.kind)?;
    let mut addons = addons_from_policy(policy);
    if let Some(existing) = addons.iter_mut().find(|a| a.kind == addon.kind) {
        *existing = addon;
    } else {
        addons.push(addon);
    }
    write_addons(policy, &addons);
    Ok(addons)
}

pub fn patch_addon(
    policy: &mut Value,
    kind: &str,
    options: Map<String, Value>,
) -> Result<AddonSpec, String> {
    AddonSpec::validate_kind(kind)?;
    let mut addons = addons_from_policy(policy);
    let addon = addons
        .iter_mut()
        .find(|a| a.kind == kind)
        .ok_or_else(|| format!("addon `{kind}` is not attached"))?;
    for (k, v) in options {
        addon.options.insert(k, v);
    }
    let out = addon.clone();
    write_addons(policy, &addons);
    Ok(out)
}

pub fn delete_addon(policy: &mut Value, kind: &str) -> Result<Vec<AddonSpec>, String> {
    AddonSpec::validate_kind(kind)?;
    let mut addons = addons_from_policy(policy);
    let before = addons.len();
    addons.retain(|a| a.kind != kind);
    if addons.len() == before {
        return Err(format!("addon `{kind}` is not attached"));
    }
    write_addons(policy, &addons);
    Ok(addons)
}

/// Rebuild the host policy blob from API-facing app fields.
pub fn policy_from_parts(limits: &Value, addons: &[AddonSpec]) -> Value {
    let mut policy = limits.clone();
    write_addons(&mut policy, addons);
    policy
}

/// Merge create/patch limits into a host policy.
/// Missing or empty `addons` means no addons — callers must attach explicitly.
pub fn merge_policy(limits: Option<Value>) -> Value {
    let mut policy = limits.unwrap_or_else(|| json!({}));
    let addons = addons_from_policy(&policy);
    write_addons(&mut policy, &addons);
    policy
}
