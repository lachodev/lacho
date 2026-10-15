use std::env;

use anyhow::{bail, Context};
use serde::de::DeserializeOwned;

/// Parse TOML after resolving `${NAME}` references in string values.
///
/// `$${NAME}` produces the literal string `${NAME}`. Missing variables,
/// malformed references, and non-Unicode values are configuration errors.
pub fn from_str<T>(text: &str) -> anyhow::Result<T>
where
    T: DeserializeOwned,
{
    let mut value: toml::Value = toml::from_str(text).context("parse TOML")?;
    resolve_value(&mut value, "", &lookup_env)?;
    value.try_into().context("decode TOML")
}

/// Read and resolve one top-level TOML string without resolving unrelated keys.
pub fn string(text: &str, key: &str) -> anyhow::Result<Option<String>> {
    let value: toml::Value = toml::from_str(text).context("parse TOML")?;
    let Some(value) = value.get(key) else {
        return Ok(None);
    };
    let mut value = value.clone();
    resolve_value(&mut value, key, &lookup_env)?;
    match value {
        toml::Value::String(value) => Ok(Some(value)),
        _ => bail!("config key {key}: expected a string"),
    }
}

fn lookup_env(name: &str) -> anyhow::Result<String> {
    match env::var(name) {
        Ok(value) => Ok(value),
        Err(env::VarError::NotPresent) => bail!("is not set"),
        Err(env::VarError::NotUnicode(_)) => bail!("is not valid Unicode"),
    }
}

fn resolve_value(
    value: &mut toml::Value,
    path: &str,
    lookup: &impl Fn(&str) -> anyhow::Result<String>,
) -> anyhow::Result<()> {
    match value {
        toml::Value::String(string) => {
            *string = resolve_string(string, path, lookup)?;
        }
        toml::Value::Array(values) => {
            for (index, value) in values.iter_mut().enumerate() {
                resolve_value(value, &format!("{path}[{index}]"), lookup)?;
            }
        }
        toml::Value::Table(table) => {
            for (key, value) in table {
                let child = if path.is_empty() {
                    key.clone()
                } else {
                    format!("{path}.{key}")
                };
                resolve_value(value, &child, lookup)?;
            }
        }
        _ => {}
    }
    Ok(())
}

fn resolve_string(
    input: &str,
    path: &str,
    lookup: &impl Fn(&str) -> anyhow::Result<String>,
) -> anyhow::Result<String> {
    let mut output = String::with_capacity(input.len());
    let mut offset = 0;

    while let Some(relative) = input[offset..].find('$') {
        let start = offset + relative;
        output.push_str(&input[offset..start]);

        if input[start..].starts_with("$${") {
            let body_start = start + 3;
            let Some(relative_end) = input[body_start..].find('}') else {
                bail!("config key {path}: unterminated escaped environment reference");
            };
            let end = body_start + relative_end;
            output.push_str("${");
            output.push_str(&input[body_start..end]);
            output.push('}');
            offset = end + 1;
            continue;
        }

        if input[start..].starts_with("${") {
            let body_start = start + 2;
            let Some(relative_end) = input[body_start..].find('}') else {
                bail!("config key {path}: unterminated environment reference");
            };
            let end = body_start + relative_end;
            let name = &input[body_start..end];
            if !valid_env_name(name) {
                bail!("config key {path}: invalid environment variable name {name:?}");
            }
            let replacement = lookup(name)
                .with_context(|| format!("config key {path}: environment variable {name}"))?;
            output.push_str(&replacement);
            offset = end + 1;
            continue;
        }

        output.push('$');
        offset = start + 1;
    }

    output.push_str(&input[offset..]);
    Ok(output)
}

fn valid_env_name(name: &str) -> bool {
    let mut chars = name.chars();
    matches!(chars.next(), Some('A'..='Z' | 'a'..='z' | '_'))
        && chars.all(|character| character.is_ascii_alphanumeric() || character == '_')
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde::Deserialize;

    #[derive(Debug, Deserialize, PartialEq)]
    struct Config {
        secret: String,
        nested: Nested,
    }

    #[derive(Debug, Deserialize, PartialEq)]
    struct Nested {
        values: Vec<String>,
    }

    #[test]
    fn resolves_string_values_recursively() {
        let mut value: toml::Value = toml::from_str(
            r#"
secret = "${SECRET}"
[nested]
values = ["prefix-${TOKEN}", "$${LITERAL}"]
"#,
        )
        .unwrap();

        resolve_value(&mut value, "", &|name| match name {
            "SECRET" => Ok("s3cr3t".into()),
            "TOKEN" => Ok("abc".into()),
            _ => unreachable!(),
        })
        .unwrap();

        let config: Config = value.try_into().unwrap();
        assert_eq!(
            config,
            Config {
                secret: "s3cr3t".into(),
                nested: Nested {
                    values: vec!["prefix-abc".into(), "${LITERAL}".into()]
                }
            }
        );
    }

    #[test]
    fn missing_variable_identifies_config_key() {
        let error = resolve_string("${MISSING}", "orch.shared_token", &|name| {
            bail!("{name} is not set")
        })
        .unwrap_err()
        .to_string();

        assert!(error.contains("orch.shared_token"));
        assert!(error.contains("MISSING"));
    }

    #[test]
    fn rejects_malformed_reference() {
        assert!(resolve_string("${NO-DASH}", "secret", &|_| unreachable!()).is_err());
        assert!(resolve_string("${UNCLOSED", "secret", &|_| unreachable!()).is_err());
    }
}
