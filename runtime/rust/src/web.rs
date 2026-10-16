//! Frontend builds driven by `index.html`, the way Vite reads a project:
//! module scripts are bundle entries, `public/` is copied as-is, imported
//! CSS becomes one stylesheet, imported files become hashed assets, and
//! `import.meta.env` carries `MODE` plus `VITE_*` / `PUBLIC_*` variables.

use std::{
    borrow::Cow,
    collections::{BTreeMap, HashMap, HashSet},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::Instant,
};

use anyhow::{bail, Context};
use rolldown::plugin::{
    HookLoadArgs, HookLoadOutput, HookLoadReturn, HookTransformArgs, HookTransformOutput,
    HookTransformOutputMap, HookTransformReturn, HookUsage, Plugin, SharedLoadPluginContext,
    SharedTransformPluginContext,
};
use rolldown::{BundlerBuilder, BundlerOptions, InputItem, ModuleType};
use rolldown_common::bundler_options::ExperimentalOptions;
use rolldown_common::{side_effects::HookSideEffects, HashCharacters, Output, Platform};

use crate::css::{self, Assets};

const ASSET_EXTS: &[&str] = &[
    "png",
    "jpg",
    "jpeg",
    "gif",
    "svg",
    "ico",
    "webp",
    "avif",
    "bmp",
    "woff",
    "woff2",
    "eot",
    "ttf",
    "otf",
    "mp4",
    "webm",
    "ogg",
    "mp3",
    "wav",
    "flac",
    "aac",
    "pdf",
    "webmanifest",
];

/// Env prefixes exposed to browser code.
pub const PUBLIC_ENV_PREFIXES: &[&str] = &["VITE_", "PUBLIC_", "LACHO_PUBLIC_"];

#[derive(Debug, Default)]
pub struct WebBuild {
    pub chunks: usize,
    pub css_bytes: usize,
}

pub async fn build(
    root: &Path,
    out: &Path,
    env: &HashMap<String, String>,
    log: &mut String,
) -> anyhow::Result<WebBuild> {
    let t = Instant::now();
    let public = root.join("public");
    if public.is_dir() {
        lacho_core::builder::copy_dir(&public, out).await?;
    }
    let html = tokio::fs::read_to_string(root.join("index.html"))
        .await
        .context("read index.html")?;
    let page = Page::parse(&html, root)?;
    let assets = Arc::new(Assets::new(out.join("assets")));
    let env = public_env(env);
    let mut result = WebBuild::default();
    let mut head = String::new();

    let mut stylesheet = String::new();
    let mut remote = Vec::new();
    for file in &page.styles {
        let c = css::compile(file, root, &assets)?;
        remote.extend(c.remote_imports);
        stylesheet.push_str(&c.code);
    }

    if !page.scripts.is_empty() {
        let styles: Arc<Mutex<HashMap<String, css::Compiled>>> = Arc::default();
        let plugin = WebPlugin {
            root: root.to_path_buf(),
            assets: assets.clone(),
            styles: styles.clone(),
            redirects: Mutex::new(HashMap::new()),
        };
        let inputs = page
            .scripts
            .iter()
            .enumerate()
            .map(|(i, s)| InputItem {
                name: Some(if i == 0 {
                    "index".into()
                } else {
                    format!("index{i}")
                }),
                import: s.clone(),
            })
            .collect::<Vec<_>>();
        let names: Vec<String> = inputs.iter().filter_map(|i| i.name.clone()).collect();
        let mut bundler = BundlerBuilder::default()
            .with_options(BundlerOptions {
                input: Some(inputs),
                cwd: Some(root.to_path_buf()),
                dir: Some(out.join("assets").to_string_lossy().into_owned()),
                platform: Some(Platform::Browser),
                define: Some(defines(&env).into_iter().collect()),
                minify: Some(rolldown::RawMinifyOptions::Bool(true)),
                hash_characters: Some(HashCharacters::Hex),
                // Load a re-exported name from its own file. Without this, `lucide-react`
                // parses every icon module for the two icons an import names.
                experimental: Some(ExperimentalOptions {
                    lazy_barrel: Some(true),
                    ..Default::default()
                }),
                entry_filenames: Some("[name]-[hash:12].js".to_string().into()),
                chunk_filenames: Some("[name]-[hash:12].js".to_string().into()),
                asset_filenames: Some("[name]-[hash:12][extname]".to_string().into()),
                resolve: tsconfig_alias(root).map(|alias| {
                    rolldown_common::bundler_options::ResolveOptions {
                        alias: Some(alias),
                        ..Default::default()
                    }
                }),
                ..Default::default()
            })
            .with_plugins(vec![<WebPlugin as Plugin>::new_shared(plugin)])
            .build()
            .map_err(|e| anyhow::anyhow!("{e}"))?;
        let output = bundler.write().await.map_err(|e| anyhow::anyhow!("{e}"))?;
        bundler.close().await.ok();

        let chunks: Vec<_> = output
            .assets
            .iter()
            .filter_map(|o| match o {
                Output::Chunk(c) => Some(c.clone()),
                Output::Asset(_) => None,
            })
            .collect();
        result.chunks = chunks.len();

        let mut ordered: Vec<_> = names
            .iter()
            .filter_map(|n| chunks.iter().find(|c| c.is_entry && c.name.as_str() == n))
            .cloned()
            .collect();
        for c in &chunks {
            if !ordered.iter().any(|o| o.filename == c.filename) {
                ordered.push(c.clone());
            }
        }
        let styles = styles.lock().unwrap();
        let mut used = HashSet::new();
        for chunk in &ordered {
            for id in &chunk.module_ids {
                if let Some(c) = styles.get(id.as_str()) {
                    if used.insert(id.as_str().to_string()) {
                        remote.extend(c.remote_imports.iter().cloned());
                        stylesheet.push_str(&c.code);
                    }
                }
            }
        }

        let mut preloaded = HashSet::new();
        for name in &names {
            let Some(entry) = chunks
                .iter()
                .find(|c| c.is_entry && c.name.as_str() == name)
            else {
                bail!("bundle has no entry chunk for {name}");
            };
            head.push_str(&format!(
                "<script type=\"module\" crossorigin src=\"/assets/{}\"></script>",
                entry.filename
            ));
            for import in &entry.imports {
                if preloaded.insert(import.to_string()) {
                    head.push_str(&format!(
                        "<link rel=\"modulepreload\" crossorigin href=\"/assets/{import}\">"
                    ));
                }
            }
        }
    }

    if !stylesheet.is_empty() || !remote.is_empty() {
        let mut seen = HashSet::new();
        remote.retain(|r| seen.insert(r.clone()));
        let full = format!("{}{stylesheet}", remote.concat());
        let name = format!("index-{}.css", css::content_hash(full.as_bytes()));
        assets.write(&name, full.as_bytes())?;
        result.css_bytes = full.len();
        head.push_str(&format!(
            "<link rel=\"stylesheet\" crossorigin href=\"/assets/{name}\">"
        ));
    }

    let html = substitute_env(&page.render(&head), &env);
    tokio::fs::create_dir_all(out).await?;
    tokio::fs::write(out.join("index.html"), html).await?;
    log.push_str(&format!(
        "bundle: {} chunk(s), {} bytes of css in {}\n",
        result.chunks,
        result.css_bytes,
        crate::npm::elapsed(t)
    ));
    Ok(result)
}

/// Variables visible to browser code: `MODE` and friends plus public prefixes.
fn public_env(env: &HashMap<String, String>) -> BTreeMap<String, serde_json::Value> {
    let mut out = BTreeMap::new();
    for (k, v) in env {
        if PUBLIC_ENV_PREFIXES.iter().any(|p| k.starts_with(p)) {
            out.insert(k.clone(), serde_json::Value::String(v.clone()));
        }
    }
    out.insert("MODE".into(), "production".into());
    out.insert("BASE_URL".into(), "/".into());
    out.insert("PROD".into(), true.into());
    out.insert("DEV".into(), false.into());
    out.insert("SSR".into(), false.into());
    out
}

/// `@/*` in `tsconfig.json` maps to a directory, the way shadcn imports `@/components/ui/button`.
fn tsconfig_alias(root: &Path) -> Option<Vec<(String, Vec<Option<String>>)>> {
    let raw = std::fs::read_to_string(root.join("tsconfig.json")).ok()?;
    let value: serde_json::Value = serde_json::from_str(&raw).ok()?;
    let paths = value.pointer("/compilerOptions/paths")?.as_object()?;
    let mut alias = Vec::new();
    for (key, targets) in paths {
        let Some(target) = targets
            .as_array()
            .and_then(|a| a.first())
            .and_then(|v| v.as_str())
        else {
            continue;
        };
        let key = key.trim_end_matches("/*");
        let dir = target
            .trim_start_matches("./")
            .trim_end_matches("/*")
            .trim_end_matches('/');
        if key.is_empty() || dir.is_empty() {
            continue;
        }
        alias.push((
            key.to_string(),
            vec![Some(root.join(dir).to_string_lossy().into_owned())],
        ));
    }
    (!alias.is_empty()).then_some(alias)
}

fn defines(env: &BTreeMap<String, serde_json::Value>) -> Vec<(String, String)> {
    let mut d = vec![
        (
            "process.env.NODE_ENV".to_string(),
            "\"production\"".to_string(),
        ),
        (
            "import.meta.env".to_string(),
            serde_json::to_string(env).unwrap(),
        ),
    ];
    for (k, v) in env {
        d.push((format!("import.meta.env.{k}"), v.to_string()));
    }
    d
}

/// `%MODE%`, `%VITE_TITLE%` and so on in `index.html`.
fn substitute_env(html: &str, env: &BTreeMap<String, serde_json::Value>) -> String {
    let mut html = html.to_string();
    for (k, v) in env {
        let value = match v {
            serde_json::Value::String(s) => s.clone(),
            other => other.to_string(),
        };
        html = html.replace(&format!("%{k}%"), &value);
    }
    html
}

#[derive(Debug)]
struct WebPlugin {
    root: PathBuf,
    assets: Arc<Assets>,
    styles: Arc<Mutex<HashMap<String, css::Compiled>>>,
    redirects: Mutex<HashMap<PathBuf, Arc<HashMap<String, String>>>>,
}

impl Plugin for WebPlugin {
    fn name(&self) -> Cow<'static, str> {
        "lacho:web".into()
    }

    async fn load(&self, _ctx: SharedLoadPluginContext, args: &HookLoadArgs<'_>) -> HookLoadReturn {
        let (file, query) = args.id.split_once('?').unwrap_or((args.id, ""));
        let path = Path::new(file);
        let ext = path
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or("")
            .to_ascii_lowercase();
        let js = |code: String, side_effects: bool| {
            Ok(Some(HookLoadOutput {
                code: code.into(),
                module_type: Some(ModuleType::Js),
                side_effects: side_effects.then_some(HookSideEffects::NoTreeshake),
                ..Default::default()
            }))
        };
        if query == "raw" {
            let text = std::fs::read_to_string(path)?;
            return js(
                format!("export default {}", serde_json::to_string(&text)?),
                false,
            );
        }
        if ext == "css" {
            let compiled = css::compile(path, &self.root, &self.assets)?;
            if query == "inline" {
                return js(
                    format!("export default {}", serde_json::to_string(&compiled.code)?),
                    false,
                );
            }
            let code = match &compiled.exports {
                Some(map) => format!("export default {}", serde_json::to_string(map)?),
                None => "export {}".to_string(),
            };
            self.styles
                .lock()
                .unwrap()
                .insert(args.id.to_string(), compiled);
            return js(code, true);
        }
        if query == "url" || ASSET_EXTS.contains(&ext.as_str()) {
            let url = self.assets.emit(path)?;
            return js(
                format!("export default {}", serde_json::to_string(&url)?),
                false,
            );
        }
        Ok(None)
    }

    async fn transform(
        &self,
        _ctx: SharedTransformPluginContext,
        args: &HookTransformArgs<'_>,
    ) -> HookTransformReturn {
        let file = args.id.split('?').next().unwrap_or(args.id);
        if let Some(code) = crate::barrel::rewrite(
            args.code.as_ref(),
            Path::new(file),
            &self.root,
            &self.redirects,
        ) {
            return Ok(Some(HookTransformOutput {
                code: Some(code),
                map: HookTransformOutputMap::Null,
                ..Default::default()
            }));
        }
        Ok(None)
    }

    fn register_hook_usage(&self) -> HookUsage {
        HookUsage::Load | HookUsage::Transform
    }
}

/// `index.html` with its local module scripts and stylesheets pulled out.
struct Page {
    html: String,
    /// Byte ranges of removed tags, in order.
    removed: Vec<(usize, usize)>,
    scripts: Vec<String>,
    styles: Vec<PathBuf>,
}

impl Page {
    fn parse(html: &str, root: &Path) -> anyhow::Result<Self> {
        let mut page = Page {
            html: html.to_string(),
            removed: Vec::new(),
            scripts: Vec::new(),
            styles: Vec::new(),
        };
        let lower = html.to_ascii_lowercase();
        let comments = comment_ranges(&lower);
        let in_comment = |at: usize| comments.iter().any(|&(s, e)| at >= s && at < e);
        let mut at = 0;
        while let Some(found) = lower[at..].find('<') {
            let start = at + found;
            at = start + 1;
            if in_comment(start) {
                continue;
            }
            let rest = &lower[start + 1..];
            let name = if rest.starts_with("script") {
                "script"
            } else if rest.starts_with("link") {
                "link"
            } else {
                continue;
            };
            let Some(close) = lower[start..].find('>') else {
                break;
            };
            let open_end = start + close + 1;
            let attrs = attributes(&html[start + 1 + name.len()..open_end - 1]);
            let get = |k: &str| {
                attrs
                    .iter()
                    .find(|(n, _)| n == k)
                    .and_then(|(_, v)| v.as_deref())
            };
            if name == "script" {
                let Some(end) = lower[open_end..].find("</script>") else {
                    break;
                };
                let end = open_end + end + "</script>".len();
                at = end;
                let (Some("module"), Some(src)) = (get("type"), get("src")) else {
                    continue;
                };
                if let Some(local) = local_path(src) {
                    if !root.join(&local).is_file() {
                        bail!("index.html: script {src} not found");
                    }
                    page.scripts.push(format!("./{local}"));
                    page.removed.push((start, end));
                }
            } else {
                at = open_end;
                let (Some("stylesheet"), Some(href)) = (get("rel"), get("href")) else {
                    continue;
                };
                if let Some(local) = local_path(href) {
                    let file = root.join(&local);
                    if file.is_file() && !root.join("public").join(&local).is_file() {
                        page.styles.push(file);
                        page.removed.push((start, open_end));
                    }
                }
            }
        }
        Ok(page)
    }

    fn render(&self, head: &str) -> String {
        let mut html = String::with_capacity(self.html.len() + head.len());
        let mut at = 0;
        for &(s, e) in &self.removed {
            html.push_str(&self.html[at..s]);
            at = e;
        }
        html.push_str(&self.html[at..]);
        match html.to_ascii_lowercase().find("</head>") {
            Some(i) => html.insert_str(i, head),
            None => html.insert_str(0, head),
        }
        html
    }
}

fn local_path(src: &str) -> Option<String> {
    if src.contains("://") || src.starts_with("//") || src.starts_with("data:") {
        return None;
    }
    let path = src.split(['?', '#']).next()?;
    let path = path.trim_start_matches("./").trim_start_matches('/');
    (!path.is_empty() && !path.split('/').any(|s| s == "..")).then(|| path.to_string())
}

fn comment_ranges(lower: &str) -> Vec<(usize, usize)> {
    let mut out = Vec::new();
    let mut at = 0;
    while let Some(s) = lower[at..].find("<!--") {
        let s = at + s;
        let e = lower[s..]
            .find("-->")
            .map(|e| s + e + 3)
            .unwrap_or(lower.len());
        out.push((s, e));
        at = e;
    }
    out
}

fn attributes(src: &str) -> Vec<(String, Option<String>)> {
    let b = src.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < b.len() {
        while i < b.len() && (b[i].is_ascii_whitespace() || b[i] == b'/') {
            i += 1;
        }
        let ns = i;
        while i < b.len() && !b[i].is_ascii_whitespace() && b[i] != b'=' && b[i] != b'/' {
            i += 1;
        }
        if ns == i {
            break;
        }
        let name = src[ns..i].to_ascii_lowercase();
        while i < b.len() && b[i].is_ascii_whitespace() {
            i += 1;
        }
        if i < b.len() && b[i] == b'=' {
            i += 1;
            while i < b.len() && b[i].is_ascii_whitespace() {
                i += 1;
            }
            let value = if i < b.len() && (b[i] == b'"' || b[i] == b'\'') {
                let q = b[i];
                let vs = i + 1;
                i = vs;
                while i < b.len() && b[i] != q {
                    i += 1;
                }
                let v = &src[vs..i.min(b.len())];
                i += 1;
                v
            } else {
                let vs = i;
                while i < b.len() && !b[i].is_ascii_whitespace() {
                    i += 1;
                }
                &src[vs..i]
            };
            out.push((name, Some(value.to_string())));
        } else {
            out.push((name, None));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_attributes() {
        let a = attributes(r#" type="module" crossorigin src='/src/main.tsx' data-x=1 /"#);
        assert_eq!(
            a,
            vec![
                ("type".into(), Some("module".into())),
                ("crossorigin".into(), None),
                ("src".into(), Some("/src/main.tsx".into())),
                ("data-x".into(), Some("1".into())),
            ]
        );
    }

    #[test]
    fn page_extracts_local_entries_only() {
        let root = std::env::temp_dir().join(format!("lacho-page-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::create_dir_all(root.join("public")).unwrap();
        std::fs::write(root.join("src/main.ts"), "").unwrap();
        std::fs::write(root.join("src/a.css"), "").unwrap();
        std::fs::write(root.join("public/p.css"), "").unwrap();
        let html = r#"<html><head><!-- <script type="module" src="/src/old.ts"></script> -->
<link rel="stylesheet" href="/src/a.css"><link rel="stylesheet" href="/p.css">
<script src="https://cdn.example/x.js"></script></head>
<body><script type="module" src="/src/main.ts"></script></body></html>"#;
        let page = Page::parse(html, &root).unwrap();
        assert_eq!(page.scripts, ["./src/main.ts"]);
        assert_eq!(page.styles, [root.join("src/a.css")]);
        let out = page.render("<X>");
        assert!(out.contains("<X></head>"));
        assert!(out.contains("/p.css"));
        assert!(out.contains("cdn.example"));
        assert!(!out.contains("src=\"/src/main.ts\""));
        assert!(out.contains("/src/old.ts"));
        std::fs::remove_dir_all(root).unwrap();
    }
}
