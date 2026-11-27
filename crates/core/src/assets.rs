//! Static output: precompressed `.br`/`.gz` sidecars and the route list the
//! edge serves without waking the guest.

use std::collections::HashSet;
use std::io::Write;
use std::path::{Path, PathBuf};

use anyhow::Context;

const MIN_COMPRESS_SIZE: u64 = 860;
const COMPRESSIBLE_EXTENSIONS: &[&str] = &[
    "css",
    "csv",
    "htm",
    "html",
    "js",
    "json",
    "map",
    "mjs",
    "cjs",
    "svg",
    "txt",
    "wasm",
    "webmanifest",
    "xml",
];

pub async fn precompress_assets(root: &Path) -> anyhow::Result<()> {
    let mut dirs_to_visit = vec![root.to_path_buf()];
    let mut compressed_files = 0usize;

    while let Some(current_dir) = dirs_to_visit.pop() {
        let mut entries = tokio::fs::read_dir(&current_dir)
            .await
            .with_context(|| format!("read asset directory {}", current_dir.display()))?;
        while let Some(entry) = entries.next_entry().await? {
            let path = entry.path();
            let metadata = entry.metadata().await?;
            if metadata.is_dir() {
                dirs_to_visit.push(path);
                continue;
            }
            if !metadata.is_file()
                || metadata.len() < MIN_COMPRESS_SIZE
                || !is_compressible_asset(&path)
            {
                continue;
            }

            let source = tokio::fs::read(&path)
                .await
                .with_context(|| format!("read asset for compression {}", path.display()))?;
            let (brotli, gzip) = tokio::task::spawn_blocking(move || compress_asset(&source))
                .await
                .context("join asset compression task")??;

            write_sidecar(&path, "br", brotli).await?;
            write_sidecar(&path, "gz", gzip).await?;
            compressed_files += 1;
        }
    }

    tracing::info!(
        root = %root.display(),
        files = compressed_files,
        "precompressed static assets"
    );
    Ok(())
}

fn is_compressible_asset(path: &Path) -> bool {
    path.extension()
        .and_then(|extension| extension.to_str())
        .map(|extension| {
            COMPRESSIBLE_EXTENSIONS
                .iter()
                .any(|candidate| extension.eq_ignore_ascii_case(candidate))
        })
        .unwrap_or(false)
}

fn compress_asset(source: &[u8]) -> anyhow::Result<(Option<Vec<u8>>, Option<Vec<u8>>)> {
    let mut brotli = Vec::new();
    {
        let mut writer = brotli::CompressorWriter::new(&mut brotli, 64 * 1024, 9, 22);
        writer.write_all(source).context("brotli compress asset")?;
    }

    let mut gzip_writer = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::best());
    gzip_writer
        .write_all(source)
        .context("gzip compress asset")?;
    let gzip = gzip_writer.finish().context("finish gzip asset")?;

    Ok((
        (brotli.len() < source.len()).then_some(brotli),
        (gzip.len() < source.len()).then_some(gzip),
    ))
}

async fn write_sidecar(
    path: &Path,
    extension: &str,
    contents: Option<Vec<u8>>,
) -> anyhow::Result<()> {
    let sidecar = PathBuf::from(format!("{}.{}", path.display(), extension));
    match contents {
        Some(contents) => tokio::fs::write(&sidecar, contents)
            .await
            .with_context(|| format!("write compressed asset {}", sidecar.display()))?,
        None => {
            if let Err(error) = tokio::fs::remove_file(&sidecar).await {
                if error.kind() != std::io::ErrorKind::NotFound {
                    return Err(error)
                        .with_context(|| format!("remove stale asset {}", sidecar.display()));
                }
            }
        }
    }
    Ok(())
}

/// Bundler output like `index-B3x9kQ2a.js` or `app.3f9a12bc.css`: safe to
/// cache forever because the name changes with the content.
pub fn is_hashed_name(path: &str) -> bool {
    let name = path.rsplit('/').next().unwrap_or(path);
    let Some((stem, _)) = name.rsplit_once('.') else {
        return false;
    };
    stem.split(['-', '.', '_']).skip(1).any(|seg| {
        (8..=64).contains(&seg.len())
            && seg.chars().all(|c| c.is_ascii_alphanumeric())
            && seg
                .chars()
                .any(|c| c.is_ascii_digit() || c.is_ascii_uppercase())
    })
}

pub async fn discover_static_routes(public_dir: &Path) -> anyhow::Result<Vec<String>> {
    let mut routes = Vec::new();
    let mut dirs_to_visit = vec![public_dir.to_path_buf()];

    while let Some(current_dir) = dirs_to_visit.pop() {
        let mut entries = tokio::fs::read_dir(&current_dir).await?;
        while let Some(entry) = entries.next_entry().await? {
            let name = entry.file_name();
            let name_str = name.to_string_lossy();
            if name_str.starts_with('.') {
                continue;
            }
            let metadata = entry.metadata().await?;
            if metadata.is_dir() {
                dirs_to_visit.push(entry.path());
            } else {
                if let Ok(rel_path) = entry.path().strip_prefix(public_dir) {
                    routes.push(format!(
                        "/{}",
                        rel_path.to_string_lossy().replace('\\', "/")
                    ));
                }
            }
        }
    }
    Ok(routes)
}

/// Go/Mustache field markup (`{{ .Page }}`, `{{.CsrfToken}}`). A finished
/// SPA shell does not have this. Vue `{{ msg }}` does not match.
pub fn is_server_template(bytes: &[u8]) -> bool {
    let text = std::str::from_utf8(bytes).unwrap_or("");
    text.contains("{{.") || text.contains("{{ .")
}

/// Drop HTML the guest must render. A template `index.html` in `static/`
/// would otherwise hide `/` from the guest.
pub fn guest_static_files(dir: &Path, files: Vec<String>) -> HashSet<String> {
    files
        .into_iter()
        .filter(|route| {
            let lower = route.to_ascii_lowercase();
            if !lower.ends_with(".html") && !lower.ends_with(".htm") {
                return true;
            }
            let path = dir.join(route.trim_start_matches('/'));
            match std::fs::read(&path) {
                Ok(bytes) if is_server_template(&bytes) => false,
                _ => true,
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::{guest_static_files, is_hashed_name, is_server_template};

    #[test]
    fn hashed_names() {
        assert!(is_hashed_name("/assets/index-B3x9kQ2a.js"));
        assert!(is_hashed_name("app.3f9a12bc.css"));
        assert!(!is_hashed_name("/index.html"));
        assert!(!is_hashed_name("app-features.js"));
        assert!(!is_hashed_name("logo.png"));
    }

    #[test]
    fn server_templates() {
        assert!(is_server_template(br#"window.__PAGE_DATA__ = {{ .PageDataJSON }};"#));
        assert!(is_server_template(b"<meta content=\"{{.CsrfToken}}\">"));
        assert!(!is_server_template(b"<div id=\"root\"></div>"));
        assert!(!is_server_template(b"<p>{{ msg }}</p>"));
    }

    #[test]
    fn guest_drops_template_html() {
        let dir = std::env::temp_dir().join(format!("lacho-tpl-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("assets")).unwrap();
        std::fs::write(
            dir.join("index.html"),
            "window.__PAGE_DATA__ = {{ .PageDataJSON }};",
        )
        .unwrap();
        std::fs::write(dir.join("about.html"), "<h1>about</h1>").unwrap();
        std::fs::write(dir.join("assets/app.js"), "ok").unwrap();
        let files = guest_static_files(
            &dir,
            vec![
                "/index.html".into(),
                "/about.html".into(),
                "/assets/app.js".into(),
            ],
        );
        assert!(!files.contains("/index.html"));
        assert!(files.contains("/about.html"));
        assert!(files.contains("/assets/app.js"));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
