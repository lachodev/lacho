//! Per-app encrypted environment storage.

use std::collections::HashMap;

use aes_gcm::{
    aead::{Aead, KeyInit, Payload},
    Aes256Gcm, Nonce,
};
use anyhow::{bail, Context, Result};
use base64::{engine::general_purpose::STANDARD, Engine};
use rand::RngCore;

const VERSION: u8 = 2;
const NONCE_LEN: usize = 12;

#[derive(serde::Serialize, serde::Deserialize)]
struct OnDisk {
    v: u8,
    entries: HashMap<String, String>,
}

/// A new random app key, base64.
pub fn generate_key() -> String {
    let mut key = [0u8; 32];
    rand::thread_rng().fill_bytes(&mut key);
    STANDARD.encode(key)
}

pub fn parse_key(raw: &str) -> Result<[u8; 32]> {
    let bytes = STANDARD
        .decode(raw.trim())
        .context("app environment key must be base64")?;
    if bytes.len() != 32 {
        bail!(
            "app environment key must decode to 32 bytes, got {}",
            bytes.len()
        );
    }
    let mut key = [0u8; 32];
    key.copy_from_slice(&bytes);
    Ok(key)
}

fn seal(key: &[u8; 32], app_id: &str, plain: &str) -> Result<String> {
    let cipher = Aes256Gcm::new_from_slice(key).context("aes key")?;
    let mut nonce = [0u8; NONCE_LEN];
    rand::thread_rng().fill_bytes(&mut nonce);
    let ct = cipher
        .encrypt(
            Nonce::from_slice(&nonce),
            Payload {
                msg: plain.as_bytes(),
                aad: app_id.as_bytes(),
            },
        )
        .map_err(|_| anyhow::anyhow!("encrypt env value"))?;
    let mut blob = nonce.to_vec();
    blob.extend(ct);
    Ok(STANDARD.encode(blob))
}

fn open(key: &[u8; 32], app_id: &str, encoded: &str) -> Result<String> {
    let blob = STANDARD.decode(encoded).context("decode env ciphertext")?;
    if blob.len() < NONCE_LEN + 16 {
        bail!("ciphertext too short");
    }
    let (nonce, ct) = blob.split_at(NONCE_LEN);
    let plain = Aes256Gcm::new_from_slice(key)
        .context("aes key")?
        .decrypt(
            Nonce::from_slice(nonce),
            Payload {
                msg: ct,
                aad: app_id.as_bytes(),
            },
        )
        .map_err(|_| anyhow::anyhow!("decrypt env value"))?;
    String::from_utf8(plain).context("env value not utf-8")
}

pub fn encrypt_to_json(
    key: &[u8; 32],
    app_id: &str,
    env: &HashMap<String, String>,
) -> Result<Vec<u8>> {
    let mut entries = HashMap::new();
    for (k, v) in env {
        entries.insert(k.clone(), seal(key, app_id, v)?);
    }
    serde_json::to_vec_pretty(&OnDisk {
        v: VERSION,
        entries,
    })
    .context("serialize env.json")
}

pub fn decrypt(key: &[u8; 32], app_id: &str, bytes: &[u8]) -> Result<HashMap<String, String>> {
    let file: OnDisk = serde_json::from_slice(bytes).context("parse env.json")?;
    if file.v != VERSION {
        bail!("unsupported env.json version {}", file.v);
    }
    let mut env = HashMap::new();
    for (k, enc) in file.entries {
        env.insert(k, open(key, app_id, &enc)?);
    }
    Ok(env)
}

pub fn list_keys(bytes: &[u8]) -> Result<Vec<String>> {
    let file: OnDisk = serde_json::from_slice(bytes).context("parse env.json")?;
    if file.v != VERSION {
        bail!("unsupported env.json version {}", file.v);
    }
    let mut keys: Vec<_> = file.entries.keys().cloned().collect();
    keys.sort();
    Ok(keys)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn per_app_isolation() {
        let key = [7u8; 32];
        let env = HashMap::from([
            ("API_URL".into(), "https://api.example.com".into()),
            ("API_KEY".into(), "secret".into()),
        ]);
        let json = encrypt_to_json(&key, "app-a", &env).unwrap();
        assert_eq!(decrypt(&key, "app-a", &json).unwrap(), env);
        assert!(decrypt(&key, "app-b", &json).is_err());
        assert!(decrypt(&[8u8; 32], "app-a", &json).is_err());
        assert!(!String::from_utf8_lossy(&json).contains("secret"));
    }

    #[test]
    fn rejects_global_key_file_format() {
        let old = br#"{"v":1,"entries":{}}"#;
        assert!(decrypt(&[7u8; 32], "app-a", old).is_err());
        assert!(list_keys(old).is_err());
    }
}
