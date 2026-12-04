mod units;
mod usage;

pub use units::{format_byte_size, format_duration_ms, parse_byte_size, parse_duration_ms};
pub use usage::{OnLimit, UsageLimits};

use anyhow::Result;
use serde::{Deserialize, Serialize};

/// Per-app runtime policy. Nested groups; omit what you don't override.
/// Memory and CPU quotas are [`UsageLimits`], not policy.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct AppLimits {
    #[serde(default, skip_serializing_if = "HttpLimits::is_empty")]
    pub http: HttpLimits,
    #[serde(default, skip_serializing_if = "DeployLimits::is_empty")]
    pub deploy: DeployLimits,
    #[serde(default, skip_serializing_if = "LifecycleLimits::is_empty")]
    pub lifecycle: LifecycleLimits,
    #[serde(default, skip_serializing_if = "EgressLimits::is_empty")]
    pub egress: EgressLimits,
    /// WASM addons running beside this app. An empty list means none; several may
    /// run side by side. Omit the field to get the host defaults.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub addons: Option<Vec<AddonSpec>>,
}

/// One WASM addon attached to an app. The host only reads `kind` — everything
/// else is the addon's own configuration, parsed by the addon itself.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct AddonSpec {
    pub kind: String,
    #[serde(flatten, default, skip_serializing_if = "serde_json::Map::is_empty")]
    pub options: serde_json::Map<String, serde_json::Value>,
}

impl AddonSpec {
    pub fn new(kind: &str) -> Self {
        Self {
            kind: kind.to_string(),
            options: serde_json::Map::new(),
        }
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct HttpLimits {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub request_size: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub response_size: Option<String>,
    /// Wall-clock budget for one request inside the guest.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub timeout: Option<String>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct DeployLimits {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub artifact_size: Option<String>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct LifecycleLimits {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub idle_before_sleep: Option<String>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct EgressLimits {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub enabled: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub timeout: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_response_size: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub requests_per_minute: Option<u32>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub blocked_hosts: Vec<String>,
}

macro_rules! impl_is_empty {
    ($t:ty { $($f:ident),* $(,)? }) => {
        impl $t {
            pub fn is_empty(&self) -> bool {
                true $(&& self.$f.is_none())*
            }
        }
    };
}

impl_is_empty!(HttpLimits {
    request_size,
    response_size,
    timeout
});
impl_is_empty!(DeployLimits { artifact_size });
impl_is_empty!(LifecycleLimits { idle_before_sleep });

impl EgressLimits {
    pub fn is_empty(&self) -> bool {
        self.enabled.is_none()
            && self.timeout.is_none()
            && self.max_response_size.is_none()
            && self.requests_per_minute.is_none()
            && self.blocked_hosts.is_empty()
    }
}

impl AppLimits {
    pub fn is_empty(&self) -> bool {
        self.http.is_empty()
            && self.deploy.is_empty()
            && self.lifecycle.is_empty()
            && self.egress.is_empty()
            && self.addons.is_none()
    }
}

/// Resolved policy the runtime enforces.
#[derive(Clone, Debug)]
pub struct EffectiveLimits {
    pub deploy_artifact: u64,
    pub http_request: u64,
    pub http_response: u64,
    pub request_timeout_ms: u64,
    pub idle_before_sleep_ms: u64,
    pub boot_timeout_ms: u64,
    pub egress_enabled: bool,
    pub egress_timeout_ms: u64,
    pub egress_max_response: u64,
    /// Outbound requests an app may start per minute. `None`: no limit.
    pub egress_requests_per_minute: Option<u32>,
    pub egress_blocked_hosts: Vec<String>,
    /// Addons to run beside the app, in declaration order.
    pub addons: Vec<AddonSpec>,
}

/// Human-readable effective policy.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct ResolvedLimits {
    pub http: HttpResolved,
    pub deploy: DeployResolved,
    pub lifecycle: LifecycleResolved,
    pub egress: EgressResolved,
    pub addons: Vec<AddonSpec>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct HttpResolved {
    pub request_size: String,
    pub response_size: String,
    pub timeout: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct DeployResolved {
    pub artifact_size: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct LifecycleResolved {
    pub idle_before_sleep: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct EgressResolved {
    pub enabled: bool,
    pub timeout: String,
    pub max_response_size: String,
    /// `None`: no limit.
    pub requests_per_minute: Option<u32>,
    pub blocked_hosts: Vec<String>,
}

impl EffectiveLimits {
    pub fn builtin_defaults() -> Self {
        Self {
            deploy_artifact: 64 * 1024 * 1024,
            http_request: 4 * 1024 * 1024,
            http_response: 4 * 1024 * 1024,
            request_timeout_ms: 30_000,
            idle_before_sleep_ms: 15 * 1000,
            boot_timeout_ms: 180_000,
            egress_enabled: true,
            egress_timeout_ms: 5_000,
            egress_max_response: 4 * 1024 * 1024,
            egress_requests_per_minute: None,
            egress_blocked_hosts: Vec::new(),
            // No addons unless the app policy attaches them explicitly.
            addons: Vec::new(),
        }
    }

    pub fn merge(mut base: Self, over: &AppLimits) -> Result<Self> {
        if let Some(ref v) = over.http.request_size {
            base.http_request = parse_byte_size(v)?;
        }
        if let Some(ref v) = over.http.response_size {
            base.http_response = parse_byte_size(v)?;
        }
        if let Some(ref v) = over.http.timeout {
            base.request_timeout_ms = parse_duration_ms(v)?;
        }
        if let Some(ref v) = over.deploy.artifact_size {
            base.deploy_artifact = parse_byte_size(v)?;
        }
        if let Some(ref v) = over.lifecycle.idle_before_sleep {
            base.idle_before_sleep_ms = parse_duration_ms(v)?;
        }
        if let Some(v) = over.egress.enabled {
            base.egress_enabled = v;
        }
        if let Some(ref v) = over.egress.timeout {
            base.egress_timeout_ms = parse_duration_ms(v)?;
        }
        if let Some(ref v) = over.egress.max_response_size {
            base.egress_max_response = parse_byte_size(v)?;
        }
        if let Some(v) = over.egress.requests_per_minute {
            base.egress_requests_per_minute = Some(v);
        }
        if !over.egress.blocked_hosts.is_empty() {
            base.egress_blocked_hosts = over.egress.blocked_hosts.clone();
        }
        // A declared addon list replaces the host defaults outright, so an
        // empty list is a real answer: this app runs no addons.
        if let Some(ref specs) = over.addons {
            base.addons = specs.clone();
        }
        Ok(base)
    }

    pub fn to_resolved(&self) -> ResolvedLimits {
        ResolvedLimits {
            http: HttpResolved {
                request_size: format_byte_size(self.http_request),
                response_size: format_byte_size(self.http_response),
                timeout: format_duration_ms(self.request_timeout_ms),
            },
            deploy: DeployResolved {
                artifact_size: format_byte_size(self.deploy_artifact),
            },
            lifecycle: LifecycleResolved {
                idle_before_sleep: format_duration_ms(self.idle_before_sleep_ms),
            },
            egress: EgressResolved {
                enabled: self.egress_enabled,
                timeout: format_duration_ms(self.egress_timeout_ms),
                max_response_size: format_byte_size(self.egress_max_response),
                requests_per_minute: self.egress_requests_per_minute,
                blocked_hosts: self.egress_blocked_hosts.clone(),
            },
            addons: self.addons.clone(),
        }
    }
}

/// `[defaults]` in lacho.toml.
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DefaultsFile {
    #[serde(default)]
    pub http: HttpLimits,
    #[serde(default)]
    pub deploy: DeployLimits,
    /// Default addon set for apps that declare none. Each entry's extra keys
    /// are handed to that addon untouched.
    #[serde(default)]
    pub addons: Option<Vec<AddonSpec>>,
    #[serde(default)]
    pub lifecycle: LifecycleLimits,
    #[serde(default)]
    pub egress: EgressLimits,
    #[serde(default)]
    pub internal: InternalFile,
}

/// Engine knobs operators rarely touch.
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InternalFile {
    pub boot_timeout: Option<String>,
}

impl DefaultsFile {
    pub fn resolve(&self) -> Result<EffectiveLimits> {
        let over = AppLimits {
            http: self.http.clone(),
            deploy: self.deploy.clone(),
            lifecycle: self.lifecycle.clone(),
            egress: self.egress.clone(),
            addons: self.addons.clone(),
        };
        let mut target = EffectiveLimits::merge(EffectiveLimits::builtin_defaults(), &over)?;
        if let Some(ref v) = self.internal.boot_timeout {
            target.boot_timeout_ms = parse_duration_ms(v)?;
        }
        Ok(target)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_override_keeps_defaults() {
        let base = EffectiveLimits::builtin_defaults();
        let merged = EffectiveLimits::merge(base.clone(), &AppLimits::default()).unwrap();
        assert_eq!(merged.http_request, base.http_request);
        assert_eq!(merged.request_timeout_ms, 30_000);
        assert!(merged.addons.is_empty());
    }

    #[test]
    fn declared_empty_addon_list_replaces_defaults() {
        let mut base = EffectiveLimits::builtin_defaults();
        base.addons = vec![AddonSpec::new("sqlite")];
        let over = AppLimits {
            addons: Some(vec![]),
            ..Default::default()
        };
        assert!(EffectiveLimits::merge(base, &over)
            .unwrap()
            .addons
            .is_empty());
    }

    #[test]
    fn http_timeout_override() {
        let over: AppLimits = serde_json::from_str(r#"{"http":{"timeout":"5s"}}"#).unwrap();
        let merged = EffectiveLimits::merge(EffectiveLimits::builtin_defaults(), &over).unwrap();
        assert_eq!(merged.request_timeout_ms, 5_000);
    }

    #[test]
    fn defaults_file_applies_internal_settings() {
        let file: DefaultsFile = toml::from_str(
            r#"
            [http]
            request_size = "8mb"
            [internal]
            boot_timeout = "5s"
            "#,
        )
        .unwrap();
        let resolved = file.resolve().unwrap();
        assert_eq!(resolved.http_request, 8 * 1024 * 1024);
        assert_eq!(resolved.boot_timeout_ms, 5_000);
    }
}
