//! GitHub push webhook → enqueue deploys for linked apps (path-aware).

use hmac::{Hmac, Mac};
use sha2::Sha256;
use subtle::ConstantTimeEq;

type HmacSha256 = Hmac<Sha256>;

pub fn verify_signature(secret: &str, body: &[u8], signature_header: &str) -> bool {
    let Some(sig_hex) = signature_header.strip_prefix("sha256=") else {
        return false;
    };
    let Ok(sig) = hex::decode(sig_hex) else {
        return false;
    };
    let Ok(mut mac) = HmacSha256::new_from_slice(secret.as_bytes()) else {
        return false;
    };
    mac.update(body);
    let expected = mac.finalize().into_bytes();
    expected.as_slice().ct_eq(&sig).into()
}

/// True if any changed path is under `root` (empty root = whole repo).
pub fn paths_touch_root(changed_paths: &[String], root: Option<&str>) -> bool {
    let root = root.map(str::trim).filter(|s| !s.is_empty()).unwrap_or("");
    if root.is_empty() {
        return true;
    }
    let prefix = root.trim_matches('/').to_string();
    let prefix_slash = format!("{prefix}/");
    changed_paths.iter().any(|p| {
        let p = p.trim_start_matches("./");
        p == prefix || p.starts_with(&prefix_slash)
    })
}

pub fn branch_from_ref(git_ref: &str) -> Option<&str> {
    git_ref.strip_prefix("refs/heads/")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn path_filter_monorepo() {
        let paths = vec!["apps/docs/page.vue".into(), "README.md".into()];
        assert!(paths_touch_root(&paths, Some("apps/docs")));
        assert!(!paths_touch_root(&paths, Some("apps/excel")));
        assert!(paths_touch_root(&paths, None));
        assert!(paths_touch_root(&paths, Some("")));
    }

    #[test]
    fn path_filter_exact_root_file() {
        let paths = vec!["apps/docs".into()];
        assert!(paths_touch_root(&paths, Some("apps/docs")));
    }

    #[test]
    fn verify_hmac() {
        let secret = "test-secret";
        let body = br#"{"ok":true}"#;
        let mut mac = HmacSha256::new_from_slice(secret.as_bytes()).unwrap();
        mac.update(body);
        let sig = format!("sha256={}", hex::encode(mac.finalize().into_bytes()));
        assert!(verify_signature(secret, body, &sig));
        assert!(!verify_signature(secret, body, "sha256=deadbeef"));
    }
}
