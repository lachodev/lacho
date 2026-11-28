//! `LACHO_BUILD`: this Lacho's version and commit. A built package carries
//! the one it was built with; a server takes only its own.

use std::process::Command;

fn main() {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let commit = std::env::var("LACHO_COMMIT").ok().filter(|c| !c.is_empty()).or_else(|| {
        let out = Command::new("git").args(["rev-parse", "--short=7", "HEAD"]).current_dir(&root).output().ok()?;
        out.status.success().then(|| String::from_utf8_lossy(&out.stdout).trim().to_string())
    });
    let version = env!("CARGO_PKG_VERSION");
    let build = match commit {
        Some(c) if !c.is_empty() => format!("{version}+{c}"),
        _ => version.to_string(),
    };
    println!("cargo:rustc-env=LACHO_BUILD={build}");
    println!("cargo:rerun-if-env-changed=LACHO_COMMIT");
    let git = root.join(".git");
    if git.join("HEAD").is_file() {
        println!("cargo:rerun-if-changed={}", git.join("HEAD").display());
        if let Ok(head) = std::fs::read_to_string(git.join("HEAD")) {
            if let Some(r) = head.strip_prefix("ref: ") {
                println!("cargo:rerun-if-changed={}", git.join(r.trim()).display());
            }
        }
    }
}
