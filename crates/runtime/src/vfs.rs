//! Deploy-time VFS. Guest reads go through `OP_VFS`.
//!
//! Raw bytes live in `blobs.bin`, metadata in `index.json` (version 3).
//! The host maps the blob file and slices only the requested path.
use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};
use lacho_guest_io::abi;
use serde::Deserialize;

pub const VFS_INDEX_VERSION: u32 = 3;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct VfsIndex {
    version: u32,
    #[serde(default)]
    dirs: Vec<String>,
    blob: String,
    #[serde(default)]
    files: Vec<VfsBlobFile>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct VfsBlobFile {
    path: String,
    offset: u64,
    size: u64,
}

#[derive(Clone, Copy)]
struct FileSpan {
    offset: u64,
    size: u64,
}

enum VfsBlob {
    Mapped(memmap2::Mmap),
    Empty,
}

impl VfsBlob {
    fn get(&self, offset: u64, size: u64) -> Option<&[u8]> {
        let bytes: &[u8] = match self {
            VfsBlob::Mapped(m) => m.as_ref(),
            VfsBlob::Empty => &[],
        };
        let start = usize::try_from(offset).ok()?;
        let end = start.checked_add(usize::try_from(size).ok()?)?;
        bytes.get(start..end)
    }
}

pub struct VfsStore {
    files: HashMap<String, FileSpan>,
    dirs: HashSet<String>,
    blob: VfsBlob,
}

pub fn load_vfs_store(chunks_dir: &Path) -> Result<VfsStore> {
    let index_path = chunks_dir.join("index.json");
    let index_text = std::fs::read_to_string(&index_path)
        .with_context(|| format!("read vfs index {}", index_path.display()))?;
    let index: VfsIndex = serde_json::from_str(&index_text)
        .with_context(|| format!("parse vfs index {}", index_path.display()))?;
    if index.version != VFS_INDEX_VERSION {
        bail!(
            "vfs index version {} is not supported (expected {VFS_INDEX_VERSION})",
            index.version
        );
    }
    if index.blob.is_empty() || index.blob.contains('/') || index.blob.contains("..") {
        bail!("vfs blob name {:?} is invalid", index.blob);
    }
    let blob_path = chunks_dir.join(&index.blob);
    let blob =
        map_blob(&blob_path).with_context(|| format!("map vfs blob {}", blob_path.display()))?;
    let mut files = HashMap::with_capacity(index.files.len());
    let mut dirs: HashSet<String> = index.dirs.iter().map(|d| normalize_vfs_path(d)).collect();
    for entry in index.files {
        if blob.get(entry.offset, entry.size).is_none() {
            bail!("vfs file {} points outside the blob", entry.path);
        }
        insert_span(&mut files, &mut dirs, entry.path, entry.offset, entry.size)?;
    }
    Ok(VfsStore { files, dirs, blob })
}

fn map_blob(path: &Path) -> Result<VfsBlob> {
    let file = File::open(path).with_context(|| format!("open {}", path.display()))?;
    let len = file
        .metadata()
        .with_context(|| format!("stat {}", path.display()))?
        .len();
    if len == 0 {
        return Ok(VfsBlob::Empty);
    }
    // SAFETY: deploy blobs are immutable for as long as this mapping is held.
    let mmap = unsafe { memmap2::MmapOptions::new().map(&file) }
        .with_context(|| format!("mmap {}", path.display()))?;
    Ok(VfsBlob::Mapped(mmap))
}

fn insert_span(
    files: &mut HashMap<String, FileSpan>,
    dirs: &mut HashSet<String>,
    path: String,
    offset: u64,
    size: u64,
) -> Result<()> {
    let key = normalize_vfs_path(&path);
    if key.is_empty() {
        bail!("vfs file path is empty");
    }
    let mut parent = PathBuf::from(&key);
    while let Some(p) = parent.parent() {
        let s = p.to_string_lossy();
        if s.is_empty() || s == "/" {
            dirs.insert("/".into());
            break;
        }
        dirs.insert(s.replace('\\', "/"));
        parent = p.to_path_buf();
    }
    files.insert(key, FileSpan { offset, size });
    Ok(())
}

pub fn resolve_vfs_path<'a>(store: &'a VfsStore, path: &str) -> Option<&'a [u8]> {
    let key = normalize_vfs_path(path);
    let span = store.files.get(&key)?;
    store.blob.get(span.offset, span.size)
}

pub fn vfs_path_exists(store: &VfsStore, path: &str) -> bool {
    let key = normalize_vfs_path(path);
    store.files.contains_key(&key) || store.dirs.contains(&key)
}

pub fn list_vfs_children(store: &VfsStore, path: &str) -> Option<Vec<String>> {
    let prefix = normalize_vfs_path(path);
    if store.files.contains_key(&prefix) {
        return None;
    }
    let search = if prefix == "/" {
        "/".to_string()
    } else {
        format!("{prefix}/")
    };
    let mut names = HashSet::new();
    for dir in &store.dirs {
        if dir == &prefix {
            continue;
        }
        let rest = if prefix == "/" {
            dir.trim_start_matches('/')
        } else if let Some(r) = dir.strip_prefix(&search) {
            r
        } else {
            continue;
        };
        if let Some(name) = rest.split('/').next() {
            if !name.is_empty() {
                names.insert(name.to_string());
            }
        }
    }
    for key in store.files.keys() {
        if key == &prefix {
            continue;
        }
        let rest = if prefix == "/" {
            key.trim_start_matches('/')
        } else if let Some(r) = key.strip_prefix(&search) {
            r
        } else {
            continue;
        };
        if let Some(name) = rest.split('/').next() {
            if !name.is_empty() {
                names.insert(name.to_string());
            }
        }
    }
    if names.is_empty() && !store.dirs.contains(&prefix) {
        return None;
    }
    let mut out: Vec<String> = names.into_iter().collect();
    out.sort();
    Some(out)
}

fn normalize_vfs_path(path: &str) -> String {
    let mut s = path.replace('\\', "/");
    if !s.starts_with('/') {
        s.insert(0, '/');
    }
    s.split('/')
        .filter(|p| !p.is_empty())
        .fold(String::new(), |acc, part| {
            if acc.is_empty() {
                format!("/{part}")
            } else {
                format!("{acc}/{part}")
            }
        })
}

/// Run one `OP_VFS` payload: a mode byte, then the path.
pub(crate) fn run_vfs(store: Option<&VfsStore>, payload: &[u8]) -> (i32, Vec<u8>) {
    let Some(store) = store else {
        return (abi::STATUS_NOT_FOUND, Vec::new());
    };
    let (Some(&mode), Ok(path)) = (
        payload.first(),
        std::str::from_utf8(payload.get(1..).unwrap_or(&[])),
    ) else {
        return (abi::STATUS_ERROR, b"bad vfs request".to_vec());
    };
    let found = |hit: bool| {
        if hit {
            abi::STATUS_OK
        } else {
            abi::STATUS_NOT_FOUND
        }
    };
    match mode {
        abi::VFS_READ => match resolve_vfs_path(store, path) {
            Some(bytes) => (abi::STATUS_OK, bytes.to_vec()),
            None => (abi::STATUS_NOT_FOUND, Vec::new()),
        },
        abi::VFS_LIST => match list_vfs_children(store, path) {
            Some(names) => (abi::STATUS_OK, names.join("\n").into_bytes()),
            None => (abi::STATUS_NOT_FOUND, Vec::new()),
        },
        abi::VFS_EXISTS => (found(vfs_path_exists(store, path)), Vec::new()),
        _ => (abi::STATUS_ERROR, b"unknown vfs mode".to_vec()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::fs;

    #[test]
    fn ops_read_list_and_check_paths() {
        let dir = tempfile_dir("ops");
        fs::write(dir.join("blobs.bin"), b"hi").unwrap();
        write_index(
            &dir,
            json!({ "version": 3, "blob": "blobs.bin", "files": [{ "path": "/a/b.txt", "offset": 0, "size": 2 }] }),
        );
        let store = load_vfs_store(&dir).unwrap();
        let op = |mode: u8, path: &str| run_vfs(Some(&store), &[&[mode], path.as_bytes()].concat());
        assert_eq!(
            op(abi::VFS_READ, "/a/b.txt"),
            (abi::STATUS_OK, b"hi".to_vec())
        );
        assert_eq!(op(abi::VFS_READ, "/a").0, abi::STATUS_NOT_FOUND);
        assert_eq!(op(abi::VFS_LIST, "/a"), (abi::STATUS_OK, b"b.txt".to_vec()));
        assert_eq!(op(abi::VFS_EXISTS, "/a").0, abi::STATUS_OK);
        assert_eq!(op(abi::VFS_EXISTS, "/nope").0, abi::STATUS_NOT_FOUND);
        assert_eq!(run_vfs(None, &[abi::VFS_READ]).0, abi::STATUS_NOT_FOUND);
    }

    fn write_index(dir: &Path, index: serde_json::Value) {
        fs::write(dir.join("index.json"), serde_json::to_vec(&index).unwrap()).unwrap();
    }

    #[test]
    fn loads_blob_without_decoding_unrelated_bytes() {
        let dir = tempfile_dir("blob");
        let hello = b"hello v3";
        let png = [0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a];
        let mut blob = Vec::new();
        blob.extend_from_slice(hello);
        blob.extend_from_slice(&png);
        fs::write(dir.join("blobs.bin"), &blob).unwrap();
        write_index(
            &dir,
            json!({
                "version": 3,
                "dirs": ["/", "/app"],
                "blob": "blobs.bin",
                "files": [
                    { "path": "/app.txt", "offset": 0, "size": hello.len() },
                    { "path": "/app/icon.png", "offset": hello.len(), "size": png.len() }
                ]
            }),
        );

        let store = load_vfs_store(&dir).unwrap();
        assert_eq!(store.files.len(), 2);
        assert_eq!(resolve_vfs_path(&store, "/app.txt").unwrap(), hello);
        assert_eq!(resolve_vfs_path(&store, "app/icon.png").unwrap(), &png);
        assert!(vfs_path_exists(&store, "/app"));
        assert!(!vfs_path_exists(&store, "/missing"));
        assert_eq!(
            list_vfs_children(&store, "/").unwrap(),
            vec!["app".to_string(), "app.txt".to_string()]
        );
        assert_eq!(
            list_vfs_children(&store, "/app").unwrap(),
            vec!["icon.png".to_string()]
        );
        assert!(list_vfs_children(&store, "/app.txt").is_none());
    }

    #[test]
    fn rejects_old_versions_and_unknown_fields() {
        let dir = tempfile_dir("old");
        fs::write(dir.join("blobs.bin"), b"x").unwrap();
        write_index(&dir, json!({ "version": 2, "blob": "blobs.bin" }));
        assert!(load_vfs_store(&dir).is_err());
        write_index(
            &dir,
            json!({ "version": 3, "blob": "blobs.bin", "dataChunks": ["data-000.json"] }),
        );
        assert!(load_vfs_store(&dir).is_err());
    }

    #[test]
    fn rejects_spans_outside_blob_and_escaping_blob_names() {
        let dir = tempfile_dir("bounds");
        fs::write(dir.join("blobs.bin"), b"abc").unwrap();
        write_index(
            &dir,
            json!({
                "version": 3,
                "blob": "blobs.bin",
                "files": [{ "path": "/a", "offset": 2, "size": 5 }]
            }),
        );
        assert!(load_vfs_store(&dir).is_err());
        write_index(&dir, json!({ "version": 3, "blob": "../blobs.bin" }));
        assert!(load_vfs_store(&dir).is_err());
    }

    #[test]
    fn empty_blob_is_allowed() {
        let dir = tempfile_dir("empty");
        fs::write(dir.join("blobs.bin"), b"").unwrap();
        write_index(
            &dir,
            json!({
                "version": 3,
                "blob": "blobs.bin",
                "files": [{ "path": "/empty", "offset": 0, "size": 0 }]
            }),
        );
        let store = load_vfs_store(&dir).unwrap();
        assert_eq!(resolve_vfs_path(&store, "/empty").unwrap(), b"");
    }

    fn tempfile_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("lacho-vfs-{}-{}", name, std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }
}
