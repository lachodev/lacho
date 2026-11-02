//! Fill `//go:embed` paths that are build outputs.
//!
//! A file that is already in the module is left alone. A missing directory
//! beside a web project is that project's build. A missing `name.min.js`
//! beside `name.js` is that file, minified. Anything else stops the build
//! and names the path.

use std::{
    collections::HashMap,
    path::{Path, PathBuf},
};

use anyhow::{bail, Context};

pub async fn prepare(module: &Path, cache: &Path, log: &mut String) -> anyhow::Result<()> {
    let embeds = embed_paths(module);
    for (path, _) in embeds {
        if present(&path) {
            continue;
        }
        let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
        if name.contains('*') || name.contains('?') || name.contains('[') {
            bail!("Go embed {} is missing", rel(module, &path));
        }
        if minify_sibling(&path).await? {
            log.push_str(&format!("go: embed {}\n", rel(module, &path)));
            continue;
        }
        if let Some(web) = path.parent().filter(|dir| dir.join("index.html").is_file()) {
            if web.join("package.json").is_file() {
                lacho_web::Npm::new(cache).install(web).await?;
            }
            let env = HashMap::new();
            lacho_web::build(web, &path, &env, log).await?;
            log.push_str(&format!("go: embed {}\n", rel(module, &path)));
            continue;
        }
        bail!("Go embed {} is missing", rel(module, &path));
    }
    Ok(())
}

fn embed_paths(module: &Path) -> Vec<(PathBuf, String)> {
    let mut out = Vec::new();
    let mut dirs = vec![module.to_path_buf()];
    while let Some(dir) = dirs.pop() {
        let Ok(rd) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in rd.flatten() {
            let path = entry.path();
            let name = entry.file_name();
            let Some(name) = name.to_str() else {
                continue;
            };
            if name.starts_with('.') || matches!(name, "vendor" | "node_modules" | "testdata" | "dist") {
                continue;
            }
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            if kind.is_dir() {
                dirs.push(path);
                continue;
            }
            if !name.ends_with(".go") || name.ends_with("_test.go") {
                continue;
            }
            let Ok(text) = std::fs::read_to_string(&path) else {
                continue;
            };
            for line in text.lines() {
                let Some(rest) = line.trim_start().strip_prefix("//go:embed") else {
                    continue;
                };
                if !rest.is_empty() && !rest.starts_with(char::is_whitespace) {
                    continue;
                }
                let base = path.parent().unwrap_or(&dir);
                for pattern in patterns(rest) {
                    let bare = pattern.strip_prefix("all:").unwrap_or(&pattern);
                    if bare.contains('*') || bare.contains('?') || bare.contains('[') {
                        if !glob_matches(base, bare) {
                            out.push((base.join(bare), pattern));
                        }
                        continue;
                    }
                    out.push((base.join(bare), pattern));
                }
            }
        }
    }
    out
}

fn patterns(rest: &str) -> Vec<String> {
    let b = rest.as_bytes();
    let mut i = 0;
    let mut out = Vec::new();
    while i < b.len() {
        while i < b.len() && b[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= b.len() {
            break;
        }
        if b[i] == b'"' || b[i] == b'`' {
            let q = b[i];
            i += 1;
            let s = i;
            while i < b.len() && b[i] != q {
                i += 1;
            }
            out.push(rest[s..i].to_string());
            if i < b.len() {
                i += 1;
            }
        } else {
            let s = i;
            while i < b.len() && !b[i].is_ascii_whitespace() {
                i += 1;
            }
            out.push(rest[s..i].to_string());
        }
    }
    out
}

fn present(path: &Path) -> bool {
    if path.is_file() {
        return true;
    }
    if !path.is_dir() {
        return false;
    }
    let mut dirs = vec![path.to_path_buf()];
    while let Some(dir) = dirs.pop() {
        let Ok(rd) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in rd.flatten() {
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            if kind.is_file() {
                return true;
            }
            if kind.is_dir() {
                dirs.push(entry.path());
            }
        }
    }
    false
}

fn glob_matches(base: &Path, pattern: &str) -> bool {
    let full = base.join(pattern);
    let Some(parent) = full.parent() else {
        return false;
    };
    let Some(name) = full.file_name().and_then(|n| n.to_str()) else {
        return false;
    };
    let Ok(rd) = std::fs::read_dir(parent) else {
        return false;
    };
    rd.flatten().any(|entry| {
        entry
            .file_name()
            .to_str()
            .is_some_and(|got| glob_one(name, got))
    })
}

fn glob_one(pattern: &str, name: &str) -> bool {
    let p: Vec<char> = pattern.chars().collect();
    let n: Vec<char> = name.chars().collect();
    fn rec(p: &[char], n: &[char]) -> bool {
        match (p.first(), n.first()) {
            (None, None) => true,
            (Some('*'), _) => rec(&p[1..], n) || (!n.is_empty() && rec(p, &n[1..])),
            (Some('?'), Some(_)) => rec(&p[1..], &n[1..]),
            (Some(a), Some(b)) if a == b => rec(&p[1..], &n[1..]),
            _ => false,
        }
    }
    rec(&p, &n)
}

async fn minify_sibling(path: &Path) -> anyhow::Result<bool> {
    let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
        return Ok(false);
    };
    let Some(stem) = name.strip_suffix(".min.js") else {
        return Ok(false);
    };
    let src = path.with_file_name(format!("{stem}.js"));
    if !src.is_file() {
        return Ok(false);
    }
    lacho_web::minify_file(&src, path)
        .await
        .with_context(|| format!("minify {}", src.display()))?;
    Ok(true)
}

fn rel(module: &Path, path: &Path) -> String {
    path.strip_prefix(module)
        .unwrap_or(path)
        .to_string_lossy()
        .replace('\\', "/")
}
