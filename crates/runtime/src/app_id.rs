//! DNS-safe slug for `/{app_id}/…` routing and durable dirs.
//!
//! Reserved names (`api`, `www`, …) are enforced on the control API for tenants.
//! The host accepts any DNS-safe id so first-party defaults apps can use those names.

pub const MAX_APP_ID_LEN: usize = 63;

pub fn validate_app_id(app_id: &str) -> bool {
    validate_app_id_reason(app_id).is_ok()
}

pub fn validate_app_id_reason(app_id: &str) -> Result<(), &'static str> {
    if app_id.is_empty() {
        return Err("app_id required");
    }
    if app_id.len() > MAX_APP_ID_LEN {
        return Err("app_id too long (max 63 characters for DNS subdomain label)");
    }
    let bytes = app_id.as_bytes();
    let first = bytes[0];
    if !first.is_ascii_lowercase() && !first.is_ascii_digit() {
        return Err("app_id must start with a lowercase letter or digit");
    }
    let last = bytes[bytes.len() - 1];
    if !last.is_ascii_lowercase() && !last.is_ascii_digit() {
        return Err("app_id must end with a lowercase letter or digit");
    }
    if bytes.len() > 1 {
        for &b in &bytes[1..bytes.len() - 1] {
            if !(b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-') {
                return Err("app_id may only contain lowercase letters, digits, and hyphens");
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_platform_reserved_names() {
        assert!(validate_app_id("api"));
        assert!(validate_app_id("dashboard"));
        assert!(validate_app_id("www"));
    }

    #[test]
    fn rejects_bad_shape() {
        assert!(!validate_app_id(""));
        assert!(!validate_app_id("-x"));
        assert!(!validate_app_id("Bad"));
    }
}
