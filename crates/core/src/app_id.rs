//! DNS-safe tenant slug for `{app_id}.{public_base}` URLs.

pub const MAX_APP_ID_LEN: usize = 63;

const RESERVED: &[&str] = &[
    "admin", "api", "app", "apps", "assets", "blog", "cdn", "control", "deploy", "docs", "edge",
    "health", "host", "mail", "metrics", "ns", "routing", "static", "status", "www",
];

pub fn validate_app_id(app_id: &str) -> bool {
    validate_app_id_reason(app_id).is_ok()
}

/// Full tenant validation (shape + reserved). Used by public create/patch routes.
pub fn validate_app_id_reason(app_id: &str) -> Result<(), &'static str> {
    validate_app_id_shape(app_id)?;
    if is_reserved_app_id(app_id) {
        return Err("app_id is reserved");
    }
    Ok(())
}

/// DNS label shape only — used when creating first-party seeded apps (`api`, …).
pub fn validate_app_id_shape(app_id: &str) -> Result<(), &'static str> {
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

pub fn is_reserved_app_id(app_id: &str) -> bool {
    RESERVED.contains(&app_id)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_valid_shapes_including_reserved() {
        assert!(validate_app_id_shape("api").is_ok());
        assert!(validate_app_id_shape("dashboard").is_ok());
        assert!(validate_app_id_shape("todo").is_ok());
    }

    #[test]
    fn accepts_valid_slugs() {
        for id in ["todo", "a", "appid2-prod", "my-cool-app", "x9"] {
            assert!(validate_app_id(id), "{id}");
        }
        assert!(validate_app_id(&"a".repeat(63)));
    }

    #[test]
    fn rejects_invalid_slugs() {
        assert!(!validate_app_id(""));
        assert!(!validate_app_id("-todo"));
        assert!(!validate_app_id("todo-"));
        assert!(!validate_app_id("Todo"));
        assert!(!validate_app_id("todo_app"));
        assert!(!validate_app_id("todo.prod"));
        assert!(!validate_app_id("www"));
        assert!(!validate_app_id("api"));
        assert!(!validate_app_id(&"a".repeat(64)));
    }

    #[test]
    fn rejects_with_clear_reasons() {
        assert_eq!(validate_app_id_reason(""), Err("app_id required"));
        assert_eq!(
            validate_app_id_reason(&"a".repeat(64)),
            Err("app_id too long (max 63 characters for DNS subdomain label)")
        );
        assert_eq!(
            validate_app_id_reason("-todo"),
            Err("app_id must start with a lowercase letter or digit")
        );
        assert_eq!(
            validate_app_id_reason("todo-"),
            Err("app_id must end with a lowercase letter or digit")
        );
        assert_eq!(validate_app_id_reason("api"), Err("app_id is reserved"));
    }
}
