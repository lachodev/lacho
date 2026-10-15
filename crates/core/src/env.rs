use std::collections::HashMap;

pub fn validate_env_key(key: &str) -> Result<(), &'static str> {
    if key.is_empty() {
        return Err("env key required");
    }
    if key.len() > 128 {
        return Err("env key too long (max 128)");
    }
    let mut chars = key.chars();
    let first = chars.next().unwrap();
    if !first.is_ascii_uppercase() && first != '_' {
        return Err("env key must start with A-Z or _");
    }
    for c in chars {
        if !(c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_') {
            return Err("env key may only contain A-Z, 0-9, and _");
        }
    }
    Ok(())
}

pub fn validate_env_map(env: &HashMap<String, String>) -> anyhow::Result<()> {
    const MAX_KEYS: usize = 64;
    const MAX_VALUE: usize = 32 * 1024;
    if env.len() > MAX_KEYS {
        anyhow::bail!("too many env keys (max {MAX_KEYS})");
    }
    for (k, v) in env {
        validate_env_key(k).map_err(|reason| anyhow::anyhow!("invalid key {k:?}: {reason}"))?;
        if v.len() > MAX_VALUE {
            anyhow::bail!("env value for {k} too long (max {MAX_VALUE} bytes)");
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_valid_keys() {
        assert!(validate_env_key("DATABASE_URL").is_ok());
        assert!(validate_env_key("_PRIVATE").is_ok());
    }

    #[test]
    fn rejects_invalid_keys() {
        assert!(validate_env_key("bad-key").is_err());
        assert!(validate_env_map(&HashMap::from([("bad".into(), "x".into())])).is_err());
    }
}
