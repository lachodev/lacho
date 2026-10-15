//! Bearer secrets. Every credential is a random token with a type prefix;
//! only its SHA-256 is stored.

use rand::RngCore;
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;

pub const KEY_PREFIX: &str = "lacho_key_";
pub const SESSION_PREFIX: &str = "lacho_ses_";
pub const INVITE_PREFIX: &str = "lacho_inv_";
pub const LOGIN_PREFIX: &str = "lacho_lnk_";

pub fn hash_token(token: &str) -> String {
    hex::encode(Sha256::digest(token.as_bytes()))
}

/// `(token, hash, display_prefix)`.
pub fn mint(prefix: &str) -> (String, String, String) {
    let mut bytes = [0u8; 24];
    rand::thread_rng().fill_bytes(&mut bytes);
    let token = format!("{prefix}{}", hex::encode(bytes));
    let display: String = token.chars().take(prefix.len() + 6).collect();
    let hash = hash_token(&token);
    (token, hash, display)
}

pub fn constant_time_eq(a: &str, b: &str) -> bool {
    let (a, b) = (hash_token(a), hash_token(b));
    a.as_bytes().ct_eq(b.as_bytes()).unwrap_u8() == 1
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn minted_tokens_are_prefixed_and_unique() {
        let (a, ha, pa) = mint(KEY_PREFIX);
        let (b, hb, _) = mint(KEY_PREFIX);
        assert!(a.starts_with(KEY_PREFIX) && pa.starts_with(KEY_PREFIX));
        assert_ne!(a, b);
        assert_ne!(ha, hb);
        assert_eq!(hash_token(&a), ha);
        assert!(constant_time_eq(&a, &a.clone()));
        assert!(!constant_time_eq(&a, &b));
    }
}
