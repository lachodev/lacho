//! A built package: what `lacho build` makes, so a deploy installs a build
//! instead of building one. It is the stage a build on the server fills
//! (`static/`, `vfs-chunks/`), with the guest already linked and compiled
//! (`guest.raw.wasm`, `guest.linked.wasm`, `merged.json`, `guest.cwasm`),
//! and `lacho-package.json` saying how it was built.

use std::path::Path;

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};

use crate::builder::BuildOutput;

pub const FILE: &str = "lacho-package.json";
pub const FORMAT: u32 = 1;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Package {
    pub format: u32,
    /// The Lacho that built it (`LACHO_BUILD`): a server takes only its own.
    pub lacho: String,
    /// The target triple its guest was compiled for.
    pub target: String,
    /// The engines linked into its guest.
    pub addons: Vec<String>,
    pub options: lacho_runtime::DeployOptions,
    #[serde(default)]
    pub cdn: bool,
    #[serde(default)]
    pub log: String,
}

/// The package in `root`, when `root` is one. `Err` when it is one this
/// server does not take.
pub fn read(root: &Path) -> Result<Option<Package>> {
    let path = root.join(FILE);
    let bytes = match std::fs::read(&path) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e).with_context(|| format!("read {}", path.display())),
    };
    let p: Package = serde_json::from_slice(&bytes).with_context(|| format!("parse {FILE}"))?;
    if p.format != FORMAT {
        bail!("{FILE} has format {}, this server takes {FORMAT}", p.format);
    }
    if p.lacho != lacho_runtime::LACHO_BUILD {
        bail!(
            "this package was built by Lacho {}, the server is Lacho {}: build it with the same Lacho, or deploy the source",
            p.lacho,
            lacho_runtime::LACHO_BUILD
        );
    }
    Ok(Some(p))
}

/// Fill `stage` from the package in `root`, as a build would.
pub async fn stage(root: &Path, stage: &Path, p: &Package) -> Result<BuildOutput> {
    crate::builder::copy_dir(root, stage).await?;
    let _ = tokio::fs::remove_file(stage.join(FILE)).await;
    Ok(BuildOutput { options: p.options.clone(), cdn: p.cdn, log: p.log.clone() })
}

/// Drop the compiled code from an unpacked package: only the operator may
/// deploy code that runs as it is. The guest is compiled on the server.
pub fn drop_native(root: &Path) {
    if root.join(FILE).is_file() {
        let _ = std::fs::remove_file(root.join("guest.cwasm"));
    }
}

/// The target triple of this machine, as `lacho build --target` takes it.
pub fn host_target() -> String {
    let arch = std::env::consts::ARCH;
    match std::env::consts::OS {
        "linux" => format!("{arch}-unknown-linux-gnu"),
        "macos" => format!("{arch}-apple-darwin"),
        os => format!("{arch}-unknown-{os}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_package_loses_its_compiled_code() {
        let dir = std::env::temp_dir().join(format!("lacho-package-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("guest.cwasm"), b"code").unwrap();
        drop_native(&dir);
        assert!(dir.join("guest.cwasm").is_file(), "not a package: left alone");
        std::fs::write(dir.join(FILE), b"{}").unwrap();
        drop_native(&dir);
        assert!(!dir.join("guest.cwasm").exists(), "a package from anyone but the operator brings no code");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_package_from_another_lacho_is_refused() {
        let dir = std::env::temp_dir().join(format!("lacho-package-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        assert!(read(&dir).unwrap().is_none());
        let mut p = Package {
            format: FORMAT,
            lacho: "0.0.1+other".into(),
            target: host_target(),
            addons: vec![],
            options: Default::default(),
            cdn: false,
            log: String::new(),
        };
        std::fs::write(dir.join(FILE), serde_json::to_vec(&p).unwrap()).unwrap();
        let err = read(&dir).unwrap_err().to_string();
        assert!(err.contains("built by Lacho 0.0.1+other"), "{err}");
        p.lacho = lacho_runtime::LACHO_BUILD.into();
        std::fs::write(dir.join(FILE), serde_json::to_vec(&p).unwrap()).unwrap();
        assert!(read(&dir).unwrap().is_some());
        let _ = std::fs::remove_dir_all(dir);
    }
}
