//! Which directory is the browser UI, and where its built files go.

use std::path::{Component, Path, PathBuf};

/// A UI project and the directory its HTML and scripts are written to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UiProject {
    /// Directory that contains `package.json`.
    pub root: PathBuf,
    /// Built files, inside the project (`frontend/dist`, `web/build`, …).
    pub output: PathBuf,
}

const OUTPUTS: &[&str] = &["dist", "build", "out", "public"];

/// `outputs` are directories the program already names, relative to
/// `project` (`frontend/dist`, `packages/web/dist`). The first one whose
/// parent has a `package.json` is the UI. A folder name alone is not a path.
pub fn locate(project: &Path, outputs: &[PathBuf]) -> Option<UiProject> {
    for output in outputs {
        let Some(output) = normalize(project, output) else {
            continue;
        };
        let Some(root) = output.parent() else {
            continue;
        };
        if root.join("package.json").is_file() {
            return Some(UiProject {
                root: root.to_path_buf(),
                output,
            });
        }
    }
    None
}

/// Join `rel` onto `project`, refusing absolute paths and `..` that leaves it.
fn normalize(project: &Path, rel: &Path) -> Option<PathBuf> {
    if rel.is_absolute() {
        return None;
    }
    let mut parts = Vec::new();
    for c in rel.components() {
        match c {
            Component::CurDir => {}
            Component::ParentDir => {
                parts.pop()?;
            }
            Component::Normal(s) => parts.push(s.to_os_string()),
            Component::RootDir | Component::Prefix(_) => return None,
        }
    }
    let name = parts.last()?.to_string_lossy();
    if !OUTPUTS.contains(&name.as_ref()) {
        return None;
    }
    let mut path = project.to_path_buf();
    for part in parts {
        path.push(part);
    }
    Some(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp() -> PathBuf {
        let d = std::env::temp_dir().join(format!("lacho-ui-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn pkg(dir: &Path) {
        std::fs::create_dir_all(dir).unwrap();
        std::fs::write(dir.join("package.json"), "{}").unwrap();
    }

    #[test]
    fn named_output_wins_over_a_conventional_folder() {
        let root = tmp();
        pkg(&root.join("frontend"));
        pkg(&root.join("packages/web"));
        let ui = locate(&root, &[PathBuf::from("packages/web/dist")]).unwrap();
        assert_eq!(ui.root, root.join("packages/web"));
        assert_eq!(ui.output, root.join("packages/web/dist"));
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn an_unnamed_folder_is_not_the_ui() {
        let root = tmp();
        pkg(&root.join("client"));
        pkg(&root.join("frontend"));
        pkg(&root.join("web"));
        pkg(&root.join("ui"));
        assert!(locate(&root, &[]).is_none());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_path_that_leaves_the_project_is_ignored() {
        let root = tmp();
        pkg(&root.join("frontend"));
        assert!(locate(&root, &[PathBuf::from("../frontend/dist")]).is_none());
        std::fs::remove_dir_all(root).unwrap();
    }
}
