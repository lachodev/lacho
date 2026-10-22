//! The output directory a Rust program already names for its UI.
//!
//! `ServeDir`, `rust_embed`'s `folder`, and `include_dir!` are paths
//! relative to the crate. A Go runtime reads its own source the same way
//! and passes those paths to `lacho_web::locate`.

use std::path::{Component, Path, PathBuf};

const MARKERS: &[&str] = &[
    "folder =",
    "ServeDir::new(",
    "include_dir!(",
    "include_dir::include_dir!(",
];

/// Output directories named in this project's Rust sources, relative to
/// `project`. Workspace members are crates, not the UI.
pub fn named_outputs(project: &Path) -> Vec<PathBuf> {
    let mut crates = vec![project.to_path_buf()];
    crates.extend(workspace_crates(project));
    let mut out = Vec::new();
    for krate in crates {
        for file in rust_files(&krate) {
            let Ok(text) = std::fs::read_to_string(&file) else {
                continue;
            };
            for rel in paths_in(&text) {
                if let Some(path) = resolve(&krate, project, &rel) {
                    if !out.contains(&path) {
                        out.push(path);
                    }
                }
            }
        }
    }
    out
}

pub fn output_beside(project: &Path, crate_dir: &Path, ui_root: &Path) -> Option<PathBuf> {
    for file in rust_files(crate_dir) {
        let Ok(text) = std::fs::read_to_string(&file) else {
            continue;
        };
        for rel in paths_in(&text) {
            let Some(rel_path) = resolve(crate_dir, project, &rel) else {
                continue;
            };
            let abs = project.join(&rel_path);
            if abs.parent() == Some(ui_root) {
                return Some(abs);
            }
        }
    }
    None
}

pub fn locate(project: &Path) -> Option<lacho_web::UiProject> {
    lacho_web::locate(project, &named_outputs(project))
}

fn paths_in(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut rest = text;
    while let Some(start) = earliest(rest) {
        rest = &rest[start..];
        let Some(after) = MARKERS.iter().find_map(|m| rest.strip_prefix(m)) else {
            rest = &rest[1..];
            continue;
        };
        let after = after.trim_start();
        if let Some(lit) = string_lit(after) {
            let lit = lit
                .trim()
                .trim_start_matches("$CARGO_MANIFEST_DIR/")
                .trim_start_matches("./");
            if !lit.is_empty() {
                out.push(lit.to_string());
            }
        }
        rest = &after[1.min(after.len())..];
    }
    out
}

fn earliest(text: &str) -> Option<usize> {
    MARKERS.iter().filter_map(|m| text.find(m)).min()
}

fn string_lit(text: &str) -> Option<&str> {
    let bytes = text.as_bytes();
    let quote = *bytes.first()?;
    if quote != b'"' && quote != b'\'' {
        return None;
    }
    let mut i = 1;
    while i < bytes.len() {
        if bytes[i] == b'\\' {
            i += 2;
            continue;
        }
        if bytes[i] == quote {
            return Some(&text[1..i]);
        }
        i += 1;
    }
    None
}

/// `rel` is relative to the crate directory. The result is relative to the project.
fn resolve(crate_dir: &Path, project: &Path, rel: &str) -> Option<PathBuf> {
    let crate_rel = crate_dir.strip_prefix(project).ok()?;
    let mut parts: Vec<std::ffi::OsString> = crate_rel
        .components()
        .filter_map(|c| match c {
            Component::Normal(s) => Some(s.to_os_string()),
            _ => None,
        })
        .collect();
    for c in Path::new(rel).components() {
        match c {
            Component::CurDir => {}
            Component::ParentDir => {
                parts.pop()?;
            }
            Component::Normal(s) => parts.push(s.to_os_string()),
            Component::RootDir | Component::Prefix(_) => return None,
        }
    }
    Some(parts.iter().collect())
}

fn workspace_crates(project: &Path) -> Vec<PathBuf> {
    let text = std::fs::read_to_string(project.join("Cargo.toml")).unwrap_or_default();
    let mut found = Vec::new();
    for member in workspace_members(&text) {
        if let Some(prefix) = member.strip_suffix("/*") {
            let dir = project.join(prefix);
            let Ok(entries) = std::fs::read_dir(&dir) else {
                continue;
            };
            for entry in entries.flatten() {
                if entry.path().join("Cargo.toml").is_file() {
                    found.push(entry.path());
                }
            }
        } else {
            let dir = project.join(&member);
            if dir.join("Cargo.toml").is_file() {
                found.push(dir);
            }
        }
    }
    found
}

fn workspace_members(text: &str) -> Vec<String> {
    let mut in_workspace = false;
    let mut members = String::new();
    let mut collecting = false;
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with('[') {
            if collecting {
                break;
            }
            in_workspace = trimmed == "[workspace]";
            continue;
        }
        if !in_workspace {
            continue;
        }
        if !collecting {
            let Some(rest) = trimmed.strip_prefix("members") else {
                continue;
            };
            let rest = rest.trim_start().trim_start_matches('=').trim_start();
            if let Some(rest) = rest.strip_prefix('[') {
                collecting = true;
                members.push_str(rest);
                if rest.contains(']') {
                    break;
                }
            }
        } else {
            members.push_str(trimmed);
            if trimmed.contains(']') {
                break;
            }
        }
    }
    let mut out = Vec::new();
    for piece in members.split(',') {
        let piece = piece.trim().trim_end_matches(']').trim();
        let Some(piece) = piece.strip_prefix('"').or_else(|| piece.strip_prefix('\'')) else {
            continue;
        };
        let Some(piece) = piece.strip_suffix('"').or_else(|| piece.strip_suffix('\'')) else {
            continue;
        };
        if !piece.is_empty() {
            out.push(piece.to_string());
        }
    }
    out
}

fn rust_files(crate_dir: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let build = crate_dir.join("build.rs");
    if build.is_file() {
        out.push(build);
    }
    walk(&crate_dir.join("src"), &mut out);
    out
}

fn walk(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(ty) = entry.file_type() else {
            continue;
        };
        if ty.is_dir() {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if name != "target" && name != "node_modules" {
                walk(&path, out);
            }
        } else if path.extension().is_some_and(|e| e == "rs") {
            out.push(path);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp() -> PathBuf {
        let d = std::env::temp_dir().join(format!("lacho-spa-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn write(path: &Path, body: &str) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, body).unwrap();
    }

    #[test]
    fn servedir_names_the_ui() {
        let root = tmp();
        write(
            &root.join("src/main.rs"),
            r#"fn main() { ServeDir::new("frontend/dist"); }"#,
        );
        write(&root.join("frontend/package.json"), "{}");
        let ui = locate(&root).unwrap();
        assert_eq!(ui.root, root.join("frontend"));
        assert_eq!(ui.output, root.join("frontend/dist"));
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_workspace_member_path_stays_inside_the_project() {
        let root = tmp();
        write(
            &root.join("Cargo.toml"),
            "[workspace]\nmembers = [\"crates/*\"]\n",
        );
        write(
            &root.join("crates/app/Cargo.toml"),
            "[package]\nname = \"app\"\n",
        );
        write(
            &root.join("crates/app/src/web.rs"),
            "#[folder = \"../../packages/web/dist\"]\n",
        );
        write(&root.join("packages/web/package.json"), "{}");
        write(&root.join("frontend/package.json"), "{}");
        let ui = locate(&root).unwrap();
        assert_eq!(ui.root, root.join("packages/web"));
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn include_dir_strips_the_manifest_dir_prefix() {
        let root = tmp();
        write(
            &root.join("src/main.rs"),
            r#"const D: Dir = include_dir!("$CARGO_MANIFEST_DIR/ui/dist");"#,
        );
        write(&root.join("ui/package.json"), "{}");
        let ui = locate(&root).unwrap();
        assert_eq!(ui.root, root.join("ui"));
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn no_named_path_does_not_pick_a_folder() {
        let root = tmp();
        write(&root.join("src/main.rs"), "fn main() {}\n");
        write(&root.join("web/package.json"), "{}");
        write(&root.join("frontend/package.json"), "{}");
        write(&root.join("client/package.json"), "{}");
        write(&root.join("ui/package.json"), "{}");
        assert!(locate(&root).is_none());
        std::fs::remove_dir_all(root).unwrap();
    }
}
