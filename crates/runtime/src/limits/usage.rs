//! Neutral usage limits. Every field is optional; `None` means unlimited.
//!
//! The same record applies to an org and to an app. An app limit can never be
//! looser than its org's: the effective value is the tighter of the two.

use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum OnLimit {
    /// 429 with `Retry-After` until the window resets.
    #[default]
    Throttle,
    /// The app is put to sleep and answers 503 until the period resets.
    Pause,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct UsageLimits {
    /// Peak linear memory (guest + addons). Org: shared pool. App: per-app cap.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memory_bytes: Option<u64>,
    /// Fuel per calendar month (UTC).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cpu_per_period: Option<u64>,
    /// Warm memory GB-hours per period, in thousandths.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gb_hours_milli_per_period: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub requests_per_minute: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub egress_per_minute: Option<u32>,
    /// Outbound response bytes per period.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub egress_bytes_per_period: Option<u64>,
    /// Addon data on disk (all addons of the app, or all apps of the org).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disk_bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub on_limit: Option<OnLimit>,
}

fn tighter<T: Ord + Copy>(a: Option<T>, b: Option<T>) -> Option<T> {
    match (a, b) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (a, None) => a,
        (None, b) => b,
    }
}

impl UsageLimits {
    pub fn is_empty(&self) -> bool {
        *self == Self::default()
    }

    /// The tighter of `self` and `other` for every field. `on_limit` prefers `self`.
    pub fn tighten(&self, other: &UsageLimits) -> UsageLimits {
        UsageLimits {
            memory_bytes: tighter(self.memory_bytes, other.memory_bytes),
            cpu_per_period: tighter(self.cpu_per_period, other.cpu_per_period),
            gb_hours_milli_per_period: tighter(
                self.gb_hours_milli_per_period,
                other.gb_hours_milli_per_period,
            ),
            requests_per_minute: tighter(self.requests_per_minute, other.requests_per_minute),
            egress_per_minute: tighter(self.egress_per_minute, other.egress_per_minute),
            egress_bytes_per_period: tighter(
                self.egress_bytes_per_period,
                other.egress_bytes_per_period,
            ),
            disk_bytes: tighter(self.disk_bytes, other.disk_bytes),
            on_limit: self.on_limit.or(other.on_limit),
        }
    }

    /// Fields where `self` (an app) asks for more than `org` allows.
    pub fn exceeds(&self, org: &UsageLimits) -> Vec<&'static str> {
        fn over<T: Ord>(app: Option<T>, org: Option<T>) -> bool {
            match (app, org) {
                (Some(a), Some(o)) => a > o,
                (None, Some(_)) => false,
                _ => false,
            }
        }
        let mut out = Vec::new();
        if over(self.memory_bytes, org.memory_bytes) {
            out.push("memory_bytes");
        }
        if over(self.cpu_per_period, org.cpu_per_period) {
            out.push("cpu_per_period");
        }
        if over(
            self.gb_hours_milli_per_period,
            org.gb_hours_milli_per_period,
        ) {
            out.push("gb_hours_milli_per_period");
        }
        if over(self.requests_per_minute, org.requests_per_minute) {
            out.push("requests_per_minute");
        }
        if over(self.egress_per_minute, org.egress_per_minute) {
            out.push("egress_per_minute");
        }
        if over(self.egress_bytes_per_period, org.egress_bytes_per_period) {
            out.push("egress_bytes_per_period");
        }
        if over(self.disk_bytes, org.disk_bytes) {
            out.push("disk_bytes");
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_is_unlimited() {
        assert!(UsageLimits::default().is_empty());
        let json = serde_json::to_string(&UsageLimits::default()).unwrap();
        assert_eq!(json, "{}");
    }

    #[test]
    fn tighten_takes_the_smaller_bound() {
        let app = UsageLimits {
            memory_bytes: Some(64),
            requests_per_minute: None,
            on_limit: Some(OnLimit::Pause),
            ..Default::default()
        };
        let org = UsageLimits {
            memory_bytes: Some(128),
            requests_per_minute: Some(100),
            on_limit: Some(OnLimit::Throttle),
            ..Default::default()
        };
        let eff = app.tighten(&org);
        assert_eq!(eff.memory_bytes, Some(64));
        assert_eq!(eff.requests_per_minute, Some(100));
        assert_eq!(eff.on_limit, Some(OnLimit::Pause));
    }

    #[test]
    fn exceeds_reports_fields_above_org() {
        let app = UsageLimits {
            memory_bytes: Some(256),
            cpu_per_period: Some(10),
            ..Default::default()
        };
        let org = UsageLimits {
            memory_bytes: Some(128),
            cpu_per_period: Some(100),
            ..Default::default()
        };
        assert_eq!(app.exceeds(&org), vec!["memory_bytes"]);
        assert!(app.exceeds(&UsageLimits::default()).is_empty());
    }
}
