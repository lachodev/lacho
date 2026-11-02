//! `pnpm-lock.yaml` (v9) laid out the way pnpm does it: every package in
//! `node_modules/.pnpm/<key>/node_modules/<name>` with its dependencies
//! linked next to it, direct dependencies linked at the top, and every
//! package also hoisted into `.pnpm/node_modules` for undeclared imports.
//! All links are relative, so the tree can live anywhere.

use std::collections::{BTreeMap, HashMap, HashSet};

use anyhow::{bail, Context};
use serde::Deserialize;
use sha2::Digest;

use crate::npm::{Package, Plan};

const REGISTRY: &str = "https://registry.npmjs.org";

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Lock {
    lockfile_version: String,
    #[serde(default)]
    importers: BTreeMap<String, Importer>,
    #[serde(default)]
    packages: HashMap<String, PackageMeta>,
    #[serde(default)]
    snapshots: BTreeMap<String, Snapshot>,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct Importer {
    #[serde(default)]
    dependencies: BTreeMap<String, Spec>,
    #[serde(default)]
    dev_dependencies: BTreeMap<String, Spec>,
    #[serde(default)]
    optional_dependencies: BTreeMap<String, Spec>,
}

#[derive(Deserialize)]
struct Spec {
    version: String,
}

#[derive(Deserialize)]
struct PackageMeta {
    resolution: Resolution,
    #[serde(default)]
    os: Option<serde_yaml_ng::Value>,
    #[serde(default)]
    cpu: Option<serde_yaml_ng::Value>,
}

#[derive(Deserialize)]
struct Resolution {
    integrity: Option<String>,
    tarball: Option<String>,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct Snapshot {
    #[serde(default)]
    dependencies: BTreeMap<String, String>,
    #[serde(default)]
    optional_dependencies: BTreeMap<String, String>,
}

fn yaml_strings(v: &Option<serde_yaml_ng::Value>) -> Vec<String> {
    match v {
        None => Vec::new(),
        Some(serde_yaml_ng::Value::String(s)) => vec![s.clone()],
        Some(serde_yaml_ng::Value::Sequence(items)) => items
            .iter()
            .filter_map(|i| i.as_str().map(str::to_string))
            .collect(),
        Some(_) => vec!["*".into()],
    }
}

pub(crate) fn plan(bytes: &[u8]) -> anyhow::Result<Plan> {
    let lock: Lock = serde_yaml_ng::from_slice(bytes).context("parse pnpm-lock.yaml")?;
    if !lock.lockfile_version.starts_with("9.") {
        bail!(
            "pnpm-lock.yaml v{} is not supported; regenerate it with pnpm 9 or newer",
            lock.lockfile_version
        );
    }
    let native = |key: &str| {
        lock.packages.get(strip_peers(key)).is_some_and(|m| {
            (m.os.is_some() || m.cpu.is_some())
                && !crate::npm::platform_matches(
                    &yaml_strings(&m.os),
                    &yaml_strings(&m.cpu),
                    crate::npm::host_os(),
                    crate::npm::host_cpu(),
                )
        })
    };
    let installed = |key: &str| lock.snapshots.contains_key(key) && !native(key);

    let mut plan = Plan::default();
    let mut hoisted = HashSet::new();
    for (key, snap) in &lock.snapshots {
        let base = strip_peers(key);
        if native(key) {
            plan.skipped_native += 1;
            continue;
        }
        let (name, version) =
            split_key(base).with_context(|| format!("pnpm-lock.yaml: bad key {key}"))?;
        let meta = lock
            .packages
            .get(base)
            .with_context(|| format!("pnpm-lock.yaml: no package entry for {base}"))?;
        let sri = meta.resolution.integrity.as_deref().with_context(|| {
            format!("{base}: only registry packages with an integrity hash are supported")
        })?;
        let url = meta
            .resolution
            .tarball
            .clone()
            .unwrap_or_else(|| default_tarball(name, version));
        let dir = format!("node_modules/.pnpm/{}/node_modules", store_dir(key));
        plan.packages
            .push(Package::new(format!("{dir}/{name}"), url, sri)?);
        if hoisted.insert(name.to_string()) {
            let link = format!("node_modules/.pnpm/node_modules/{name}");
            let target = format!("{dir}/{name}");
            plan.links.push((link.clone(), relative(&link, &target)));
        }
        for (dep, v) in snap.dependencies.iter().chain(&snap.optional_dependencies) {
            if v.starts_with("link:") {
                continue;
            }
            let (dkey, dname) = dep_key(dep, v);
            if !installed(&dkey) {
                continue;
            }
            let link = format!("{dir}/{dep}");
            let target = format!(
                "node_modules/.pnpm/{}/node_modules/{dname}",
                store_dir(&dkey)
            );
            plan.links.push((link.clone(), relative(&link, &target)));
        }
    }

    let root = lock.importers.get(".").map(|i| {
        i.dependencies
            .iter()
            .chain(&i.dev_dependencies)
            .chain(&i.optional_dependencies)
    });
    for (dep, spec) in root.into_iter().flatten() {
        let link = format!("node_modules/{dep}");
        if let Some(path) = spec.version.strip_prefix("link:") {
            plan.outside_links.push((link, path.to_string()));
            continue;
        }
        let (dkey, dname) = dep_key(dep, &spec.version);
        if !installed(&dkey) {
            continue;
        }
        let target = format!(
            "node_modules/.pnpm/{}/node_modules/{dname}",
            store_dir(&dkey)
        );
        plan.links.push((link.clone(), relative(&link, &target)));
    }
    for (link, _) in plan.links.iter().chain(&plan.outside_links) {
        crate::npm::check_key(link)?;
    }
    Ok(plan)
}

/// `react-dom@19.0.0(react@19.0.0)` -> `react-dom@19.0.0`.
fn strip_peers(key: &str) -> &str {
    key.split_once('(').map_or(key, |(k, _)| k)
}

/// `@scope/name@1.2.3` -> (`@scope/name`, `1.2.3`).
fn split_key(key: &str) -> Option<(&str, &str)> {
    let at = key[1..].find('@')? + 1;
    Some((&key[..at], &key[at + 1..]))
}

/// Snapshot key and real package name for a dependency entry. Aliases
/// (`string-width-cjs: string-width@4.2.3`) carry the full key.
fn dep_key(dep: &str, version: &str) -> (String, String) {
    let aliased = version.starts_with('@')
        || version
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_alphabetic());
    if aliased {
        if let Some((name, _)) = split_key(strip_peers(version)) {
            return (version.to_string(), name.to_string());
        }
    }
    (format!("{dep}@{version}"), dep.to_string())
}

fn default_tarball(name: &str, version: &str) -> String {
    let base = name.rsplit('/').next().unwrap_or(name);
    format!("{REGISTRY}/{name}/-/{base}-{version}.tgz")
}

/// Directory name under `.pnpm` for a snapshot key.
fn store_dir(key: &str) -> String {
    let flat: String = key
        .chars()
        .map(|c| match c {
            '/' => '+',
            '(' | ')' => '_',
            c => c,
        })
        .collect();
    if flat.len() <= 120 {
        return flat;
    }
    let hash = hex::encode(&sha2::Sha256::digest(key.as_bytes())[..16]);
    format!(
        "{}_{hash}",
        &flat[..flat.char_indices().nth(80).map_or(flat.len(), |(i, _)| i)]
    )
}

/// Path from the directory holding `link` to `target`; both are relative
/// to the same root.
fn relative(link: &str, target: &str) -> String {
    let from: Vec<&str> = link.split('/').collect();
    let from = &from[..from.len() - 1];
    let to: Vec<&str> = target.split('/').collect();
    let common = from.iter().zip(&to).take_while(|(a, b)| a == b).count();
    let mut parts: Vec<&str> = std::iter::repeat_n("..", from.len() - common).collect();
    parts.extend(&to[common..]);
    parts.join("/")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys_and_paths() {
        assert_eq!(
            split_key("@types/react@19.0.0"),
            Some(("@types/react", "19.0.0"))
        );
        assert_eq!(
            strip_peers("react-dom@19.0.0(react@19.0.0)"),
            "react-dom@19.0.0"
        );
        assert_eq!(
            dep_key("react", "19.0.0"),
            ("react@19.0.0".into(), "react".into())
        );
        assert_eq!(
            dep_key("string-width-cjs", "string-width@4.2.3"),
            ("string-width@4.2.3".into(), "string-width".into())
        );
        assert_eq!(
            default_tarball("@scope/pkg", "1.0.0"),
            "https://registry.npmjs.org/@scope/pkg/-/pkg-1.0.0.tgz"
        );
        assert_eq!(store_dir("@a/b@1.0.0(c@2.0.0)"), "@a+b@1.0.0_c@2.0.0_");
        assert_eq!(
            relative(
                "node_modules/@scope/x",
                "node_modules/.pnpm/y/node_modules/@scope/x"
            ),
            "../.pnpm/y/node_modules/@scope/x"
        );
        assert_eq!(
            relative(
                "node_modules/react",
                "node_modules/.pnpm/r/node_modules/react"
            ),
            ".pnpm/r/node_modules/react"
        );
    }
}
