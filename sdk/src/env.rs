//! App environment variables (set with `lacho env set`).
//!
//! Loaded once per fresh boot, before `init`. Values are also exported to
//! the process, so `std::env::var` works too.

use std::cell::RefCell;
use std::collections::HashMap;

thread_local! {
    static ENV: RefCell<HashMap<String, String>> = RefCell::new(HashMap::new());
}

pub fn get(name: &str) -> Option<String> {
    ENV.with(|e| e.borrow().get(name).cloned())
}

/// `get(name)` or an error naming the missing variable.
pub fn require(name: &str) -> Result<String, MissingEnv> {
    get(name).ok_or_else(|| MissingEnv(name.to_string()))
}

pub fn all() -> HashMap<String, String> {
    ENV.with(|e| e.borrow().clone())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MissingEnv(pub String);

impl std::fmt::Display for MissingEnv {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "environment variable {} is not set", self.0)
    }
}

impl std::error::Error for MissingEnv {}

pub(crate) fn install_json(bytes: &[u8]) -> Result<(), serde_json::Error> {
    let map: HashMap<String, String> = if bytes.is_empty() {
        HashMap::new()
    } else {
        serde_json::from_slice(bytes)?
    };
    for (k, v) in &map {
        std::env::set_var(k, v);
    }
    ENV.with(|e| *e.borrow_mut() = map);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn json_env_is_installed() {
        install_json(br#"{"LACHO_SDK_TEST_A":"1"}"#).unwrap();
        assert_eq!(get("LACHO_SDK_TEST_A").as_deref(), Some("1"));
        assert_eq!(std::env::var("LACHO_SDK_TEST_A").unwrap(), "1");
        assert!(require("LACHO_SDK_TEST_MISSING").is_err());
        assert!(install_json(b"[1]").is_err());
    }
}
