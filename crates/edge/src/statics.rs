//! Static files from a release's `static/`: `.br`/`.gz` sidecars, ETag/304,
//! immutable caching for hashed names, clean URLs and SPA fallback.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

pub const IMMUTABLE: &str = "public, max-age=31536000, immutable";
pub const REVALIDATE: &str = "no-cache";

#[derive(Debug)]
pub struct StaticFile {
    pub path: PathBuf,
    pub len: u64,
    pub content_type: &'static str,
    pub encoding: Option<&'static str>,
    pub cache_control: &'static str,
    pub etag: String,
}

/// The static route a request path names, trying `/index.html`, `.html` and
/// `/index.html` under directories.
pub fn lookup<'a>(routes: &'a HashSet<String>, raw_path: &str) -> Option<&'a str> {
    let path = decode_path(raw_path)?;
    let mut candidates = Vec::with_capacity(3);
    if path.ends_with('/') {
        candidates.push(format!("{path}index.html"));
    } else {
        candidates.push(path.clone());
        candidates.push(format!("{path}.html"));
        candidates.push(format!("{path}/index.html"));
    }
    candidates
        .into_iter()
        .find_map(|c| routes.get(&c).map(String::as_str))
}

/// Paths that look like page navigations fall back to `/index.html`.
pub fn spa_fallback<'a>(routes: &'a HashSet<String>, raw_path: &str) -> Option<&'a str> {
    let last = raw_path.rsplit('/').next().unwrap_or("");
    if last.contains('.') {
        return None;
    }
    routes.get("/index.html").map(String::as_str)
}

/// Open `route` under `dir`, choosing a precompressed sidecar the client accepts.
pub fn open(dir: &Path, route: &str, accept_encoding: &str) -> std::io::Result<StaticFile> {
    let rel = route.trim_start_matches('/');
    let path = dir.join(rel);
    let content_type = content_type(rel);
    let cache_control = if lacho_core::assets::is_hashed_name(rel) {
        IMMUTABLE
    } else {
        REVALIDATE
    };
    for (enc, ext) in [("br", "br"), ("gzip", "gz")] {
        if !accepts(accept_encoding, enc) {
            continue;
        }
        let side = PathBuf::from(format!("{}.{ext}", path.display()));
        if let Ok(meta) = std::fs::metadata(&side) {
            if meta.is_file() {
                return Ok(StaticFile {
                    etag: etag(&meta, Some(ext)),
                    len: meta.len(),
                    path: side,
                    content_type,
                    encoding: Some(enc),
                    cache_control,
                });
            }
        }
    }
    let meta = std::fs::metadata(&path)?;
    if !meta.is_file() {
        return Err(std::io::ErrorKind::NotFound.into());
    }
    Ok(StaticFile {
        etag: etag(&meta, None),
        len: meta.len(),
        path,
        content_type,
        encoding: None,
        cache_control,
    })
}

/// Whether the release ships a sidecar for this file (the `Vary` header then matters).
pub fn has_variants(dir: &Path, route: &str) -> bool {
    let p = dir.join(route.trim_start_matches('/'));
    ["br", "gz"]
        .iter()
        .any(|ext| Path::new(&format!("{}.{ext}", p.display())).is_file())
}

pub fn not_modified(if_none_match: Option<&str>, etag: &str) -> bool {
    let Some(header) = if_none_match else {
        return false;
    };
    header
        .split(',')
        .map(str::trim)
        .any(|t| t == "*" || t.trim_start_matches("W/") == etag)
}

fn etag(meta: &std::fs::Metadata, ext: Option<&str>) -> String {
    let mtime = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    match ext {
        Some(ext) => format!("\"{:x}-{mtime:x}-{ext}\"", meta.len()),
        None => format!("\"{:x}-{mtime:x}\"", meta.len()),
    }
}

fn accepts(header: &str, coding: &str) -> bool {
    header.split(',').any(|part| {
        let mut it = part.split(';');
        let name = it.next().unwrap_or("").trim();
        if !name.eq_ignore_ascii_case(coding) {
            return false;
        }
        !it.any(|p| matches!(p.trim().strip_prefix("q="), Some(q) if q.trim().parse::<f32>().map(|q| q <= 0.0).unwrap_or(false)))
    })
}

fn decode_path(raw: &str) -> Option<String> {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hex = std::str::from_utf8(&bytes[i + 1..i + 3]).ok()?;
            out.push(u8::from_str_radix(hex, 16).ok()?);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    let s = String::from_utf8(out).ok()?;
    if !s.starts_with('/') || s.contains('\0') || s.split('/').any(|seg| seg == "..") {
        return None;
    }
    Some(s)
}

pub fn content_type(rel: &str) -> &'static str {
    let ext = rel
        .rsplit_once('.')
        .map(|(_, e)| e.to_ascii_lowercase())
        .unwrap_or_default();
    match ext.as_str() {
        "html" | "htm" => "text/html; charset=utf-8",
        "css" => "text/css; charset=utf-8",
        "js" | "mjs" | "cjs" => "text/javascript; charset=utf-8",
        "json" | "map" => "application/json",
        "webmanifest" => "application/manifest+json",
        "txt" => "text/plain; charset=utf-8",
        "csv" => "text/csv; charset=utf-8",
        "xml" => "application/xml",
        "svg" => "image/svg+xml",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "avif" => "image/avif",
        "ico" => "image/x-icon",
        "woff" => "font/woff",
        "woff2" => "font/woff2",
        "ttf" => "font/ttf",
        "otf" => "font/otf",
        "wasm" => "application/wasm",
        "pdf" => "application/pdf",
        "mp4" => "video/mp4",
        "webm" => "video/webm",
        "mp3" => "audio/mpeg",
        "zip" => "application/zip",
        _ => "application/octet-stream",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn set(items: &[&str]) -> HashSet<String> {
        items.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn clean_urls_and_index_files() {
        let r = set(&["/index.html", "/about.html", "/docs/index.html", "/a b.png"]);
        assert_eq!(lookup(&r, "/"), Some("/index.html"));
        assert_eq!(lookup(&r, "/about"), Some("/about.html"));
        assert_eq!(lookup(&r, "/docs"), Some("/docs/index.html"));
        assert_eq!(lookup(&r, "/docs/"), Some("/docs/index.html"));
        assert_eq!(lookup(&r, "/a%20b.png"), Some("/a b.png"));
        assert_eq!(lookup(&r, "/../index.html"), None);
        assert_eq!(lookup(&r, "/missing"), None);
        assert_eq!(spa_fallback(&r, "/app/settings"), Some("/index.html"));
        assert_eq!(spa_fallback(&r, "/missing.js"), None);
    }

    #[test]
    fn encodings_and_etags() {
        assert!(accepts("gzip, deflate, br", "br"));
        assert!(accepts("br;q=1.0, gzip;q=0.5", "gzip"));
        assert!(!accepts("br;q=0, gzip", "br"));
        assert!(!accepts("identity", "gzip"));
        assert!(not_modified(Some("W/\"a\", \"b\""), "\"b\""));
        assert!(!not_modified(Some("\"a\""), "\"b\""));
        assert!(!not_modified(None, "\"b\""));

        let dir = std::env::temp_dir().join(format!("lacho-static-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("app.js"), "x".repeat(2000)).unwrap();
        std::fs::write(dir.join("app.js.br"), "br").unwrap();
        let f = open(&dir, "/app.js", "gzip, br").unwrap();
        assert_eq!((f.encoding, f.len), (Some("br"), 2));
        let f = open(&dir, "/app.js", "").unwrap();
        assert_eq!((f.encoding, f.len), (None, 2000));
        assert!(has_variants(&dir, "/app.js"));
        let _ = std::fs::remove_dir_all(dir);
    }
}
