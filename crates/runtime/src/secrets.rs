//! Per-app encrypted env (`env.json`, sealed with the app's `env.key`).

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

use anyhow::{bail, Context, Result};
use serde::Serialize;

use crate::env_crypto;

pub const MAX_ENV_KEYS: usize = 64;

fn env_path(app_dir: &Path) -> PathBuf {
    app_dir.join("env.json")
}

fn key_path(app_dir: &Path) -> PathBuf {
    app_dir.join("env.key")
}

/// Install the app's env key. A different key for an app that already has one is refused.
pub fn install_key(app_dir: &Path, raw: &str) -> Result<()> {
    let incoming = env_crypto::parse_key(raw)?;
    let path = key_path(app_dir);
    if path.exists() {
        let existing = env_crypto::parse_key(
            &fs::read_to_string(&path).with_context(|| format!("read {}", path.display()))?,
        )?;
        if existing != incoming {
            bail!("environment key mismatch");
        }
        return Ok(());
    }
    fs::create_dir_all(app_dir).with_context(|| format!("create {}", app_dir.display()))?;
    restrict(app_dir, 0o700)?;
    write_private(&path, raw.trim().as_bytes())
}

pub fn has_key(app_dir: &Path) -> bool {
    key_path(app_dir).is_file()
}

fn load_key(app_dir: &Path) -> Result<[u8; 32]> {
    let path = key_path(app_dir);
    let raw = fs::read_to_string(&path).with_context(|| format!("read {}", path.display()))?;
    env_crypto::parse_key(&raw).with_context(|| format!("invalid key at {}", path.display()))
}

pub fn load(app_dir: &Path, app_id: &str) -> Result<HashMap<String, String>> {
    let path = env_path(app_dir);
    match fs::read(&path) {
        Ok(bytes) => {
            let key = load_key(app_dir)?;
            env_crypto::decrypt(&key, app_id, &bytes)
                .with_context(|| format!("invalid {}", path.display()))
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(HashMap::new()),
        Err(e) => Err(e).with_context(|| format!("read {}", path.display())),
    }
}

fn persist(app_dir: &Path, app_id: &str, env: &HashMap<String, String>) -> Result<()> {
    if env.is_empty() {
        return clear(app_dir);
    }
    let key = load_key(app_dir)?;
    let bytes = env_crypto::encrypt_to_json(&key, app_id, env).context("encrypt env")?;
    write_private(&env_path(app_dir), &bytes)
}

/// Add or update keys. Omitted keys stay.
pub fn merge(app_dir: &Path, app_id: &str, incoming: HashMap<String, String>) -> Result<usize> {
    for k in incoming.keys() {
        if !valid_env_name(k) {
            bail!("invalid env name `{k}`");
        }
    }
    let mut env = load(app_dir, app_id)?;
    env.extend(incoming);
    if env.len() > MAX_ENV_KEYS {
        bail!("too many env keys ({} > {MAX_ENV_KEYS})", env.len());
    }
    persist(app_dir, app_id, &env)?;
    Ok(env.len())
}

/// Remove `keys`, or every key when `keys` is empty.
pub fn remove(app_dir: &Path, app_id: &str, keys: &[String]) -> Result<usize> {
    if keys.is_empty() {
        clear(app_dir)?;
        return Ok(0);
    }
    let mut env = load(app_dir, app_id)?;
    for k in keys {
        env.remove(k);
    }
    persist(app_dir, app_id, &env)?;
    Ok(env.len())
}

fn clear(app_dir: &Path) -> Result<()> {
    let path = env_path(app_dir);
    if path.exists() {
        fs::remove_file(&path).with_context(|| format!("remove {}", path.display()))?;
    }
    Ok(())
}

#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
pub struct EnvMeta {
    pub keys: Vec<String>,
    pub updated_at: Option<String>,
}

pub fn meta(app_dir: &Path) -> Result<EnvMeta> {
    let path = env_path(app_dir);
    if !path.exists() {
        return Ok(EnvMeta {
            keys: vec![],
            updated_at: None,
        });
    }
    let bytes = fs::read(&path).with_context(|| format!("read {}", path.display()))?;
    let mut keys = env_crypto::list_keys(&bytes)?;
    keys.sort();
    let updated_at = fs::metadata(&path)
        .ok()
        .and_then(|m| m.modified().ok())
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .and_then(|d| chrono::DateTime::from_timestamp(d.as_secs() as i64, 0))
        .map(|t| t.to_rfc3339_opts(chrono::SecondsFormat::Secs, true));
    Ok(EnvMeta { keys, updated_at })
}

pub fn valid_env_name(name: &str) -> bool {
    let mut chars = name.chars();
    matches!(chars.next(), Some(c) if c.is_ascii_alphabetic() || c == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
        && name.len() <= 128
}

fn write_private(path: &Path, bytes: &[u8]) -> Result<()> {
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(".tmp");
    let tmp = PathBuf::from(tmp);
    fs::write(&tmp, bytes).with_context(|| format!("write {}", tmp.display()))?;
    restrict(&tmp, 0o600)?;
    fs::rename(&tmp, path).with_context(|| format!("rename {}", path.display()))
}

fn restrict(path: &Path, mode: u32) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(mode))
            .with_context(|| format!("chmod {}", path.display()))?;
    }
    let _ = mode;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dir() -> PathBuf {
        use std::sync::atomic::{AtomicU64, Ordering};
        static N: AtomicU64 = AtomicU64::new(0);
        let d = std::env::temp_dir().join(format!(
            "lacho-secrets-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }

    fn key() -> String {
        env_crypto::generate_key()
    }

    #[test]
    fn merge_remove_and_meta() {
        let d = dir();
        install_key(&d, &key()).unwrap();
        let n = merge(
            &d,
            "app",
            HashMap::from([("A".into(), "1".into()), ("B".into(), "2".into())]),
        )
        .unwrap();
        assert_eq!(n, 2);
        merge(&d, "app", HashMap::from([("A".into(), "3".into())])).unwrap();
        let env = load(&d, "app").unwrap();
        assert_eq!(env["A"], "3");
        assert_eq!(env["B"], "2");
        assert_eq!(meta(&d).unwrap().keys, vec!["A", "B"]);
        assert_eq!(remove(&d, "app", &["A".into()]).unwrap(), 1);
        assert_eq!(remove(&d, "app", &[]).unwrap(), 0);
        assert!(load(&d, "app").unwrap().is_empty());
        fs::remove_dir_all(d).unwrap();
    }

    #[test]
    fn key_mismatch_is_refused() {
        let d = dir();
        install_key(&d, &key()).unwrap();
        assert!(install_key(&d, &key()).is_err());
        fs::remove_dir_all(d).unwrap();
    }

    #[test]
    fn env_is_bound_to_app_id() {
        let d = dir();
        install_key(&d, &key()).unwrap();
        merge(&d, "app", HashMap::from([("A".into(), "1".into())])).unwrap();
        assert!(load(&d, "other").is_err());
        fs::remove_dir_all(d).unwrap();
    }

    #[test]
    fn env_names_are_validated() {
        assert!(valid_env_name("DATABASE_URL"));
        assert!(valid_env_name("_x1"));
        assert!(!valid_env_name("1X"));
        assert!(!valid_env_name("A-B"));
        assert!(!valid_env_name(""));
    }
}
