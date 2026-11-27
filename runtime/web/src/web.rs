//! Frontend builds driven by `index.html`, the way Vite reads a project:
//! module scripts are bundle entries, `public/` is copied as-is, imported
//! CSS becomes one stylesheet, imported files become hashed assets, and
//! `import.meta.env` carries `MODE` plus `VITE_*` / `PUBLIC_*` variables,
//! and `import.meta.glob` becomes a map of `import()` calls for the files
//! that match its pattern.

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
    let mut page = Page::parse(&html, root)?;
    let vite = read_vite(root);
    if page.scripts.is_empty() {
        if let Some(vite) = &vite {
            for (name, rel) in &vite.entries {
                page.entry_names.push(name.clone());
                page.scripts.push(format!("./{rel}"));
            }
        }
    }
    if page.scripts.is_empty() && !page.missing.is_empty() {
        bail!("index.html: script {} not found", page.missing[0]);
    }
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

    let mut built = Vec::new();
    if !page.scripts.is_empty() {
        let styles: Arc<Mutex<HashMap<String, css::Compiled>>> = Arc::default();
        let failure: Arc<Mutex<Option<String>>> = Arc::default();
        let plugin = WebPlugin {
            root: root.to_path_buf(),
            assets: assets.clone(),
            styles: styles.clone(),
            redirects: Mutex::new(HashMap::new()),
            failure: failure.clone(),
        };
        let inputs = page
            .scripts
            .iter()
            .enumerate()
            .map(|(i, s)| {
                let name = page
                    .entry_names
                    .get(i)
                    .cloned()
                    .filter(|n| !n.is_empty())
                    .unwrap_or_else(|| {
                        if i == 0 {
                            "index".into()
                        } else {
                            format!("index{i}")
                        }
                    });
                InputItem {
                    name: Some(name),
                    import: s.clone(),
                }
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
            .map_err(|e| plugin_error(&failure, e))?;
        let output = bundler
            .write()
            .await
            .map_err(|e| plugin_error(&failure, e))?;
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
        built = chunks
            .iter()
            .map(|c| BuiltChunk {
                name: c.name.to_string(),
                filename: c.filename.to_string(),
                is_entry: c.is_entry,
                imports: c.imports.iter().map(|i| i.to_string()).collect(),
            })
            .collect();
    }

    let mut css_file = None;
    if !stylesheet.is_empty() || !remote.is_empty() {
        let mut seen = HashSet::new();
        remote.retain(|r| seen.insert(r.clone()));
        let full = format!("{}{stylesheet}", remote.concat());
        let name = format!("index-{}.css", css::content_hash(full.as_bytes()));
        assets.write(&name, full.as_bytes())?;
        result.css_bytes = full.len();
        css_file = Some(name.clone());
        head.push_str(&format!(
            "<link rel=\"stylesheet\" crossorigin href=\"/assets/{name}\">"
        ));
    }

    if vite.as_ref().is_some_and(|v| v.manifest) && !page.scripts.is_empty() {
        let entries: Vec<(String, String)> = page
            .scripts
            .iter()
            .enumerate()
            .map(|(i, import)| {
                let name = page
                    .entry_names
                    .get(i)
                    .cloned()
                    .filter(|n| !n.is_empty())
                    .unwrap_or_else(|| {
                        if i == 0 {
                            "index".into()
                        } else {
                            format!("index{i}")
                        }
                    });
                (import.trim_start_matches("./").to_string(), name)
            })
            .collect();
        write_manifest(out, &entries, &built, css_file.as_deref())?;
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

struct BuiltChunk {
    name: String,
    filename: String,
    is_entry: bool,
    imports: Vec<String>,
}

struct ViteProject {
    manifest: bool,
    entries: Vec<(String, String)>,
}

fn read_vite(root: &Path) -> Option<ViteProject> {
    let text = ["vite.config.ts", "vite.config.js", "vite.config.mjs", "vite.config.mts"]
        .iter()
        .find_map(|name| std::fs::read_to_string(root.join(name)).ok())?;
    let text = strip_comments(&text);
    let manifest = key_value(&text, "manifest")
        .is_some_and(|v| v.trim_start().starts_with("true"));
    let entries = vite_entries(&text, root);
    if !manifest && entries.is_empty() {
        return None;
    }
    Some(ViteProject { manifest, entries })
}

fn vite_entries(text: &str, root: &Path) -> Vec<(String, String)> {
    let from = text.find("rollupOptions").unwrap_or(0);
    let Some(value) = key_value(&text[from..], "input") else {
        return Vec::new();
    };
    let value = value.trim_start();
    if value.starts_with('{') {
        return input_object(value, root);
    }
    path_from_expr(value, root)
        .into_iter()
        .map(|rel| ("index".into(), rel))
        .collect()
}

fn input_object(src: &str, root: &Path) -> Vec<(String, String)> {
    let b = src.as_bytes();
    let mut i = 1;
    let mut depth = 1;
    let mut out = Vec::new();
    while i < b.len() && depth > 0 {
        match b[i] {
            b'{' => {
                depth += 1;
                i += 1;
            }
            b'}' => {
                depth -= 1;
                i += 1;
            }
            _ if depth != 1 || b[i].is_ascii_whitespace() || b[i] == b',' => i += 1,
            _ => {
                let key = if b[i] == b'\'' || b[i] == b'"' {
                    let q = b[i];
                    i += 1;
                    let s = i;
                    while i < b.len() && b[i] != q {
                        i += 1;
                    }
                    let key = src[s..i].to_string();
                    if i < b.len() {
                        i += 1;
                    }
                    key
                } else if b[i].is_ascii_alphabetic() || b[i] == b'_' {
                    let s = i;
                    while i < b.len() && (b[i].is_ascii_alphanumeric() || b[i] == b'_') {
                        i += 1;
                    }
                    src[s..i].to_string()
                } else {
                    i += 1;
                    continue;
                };
                while i < b.len() && b[i].is_ascii_whitespace() {
                    i += 1;
                }
                if i >= b.len() || b[i] != b':' {
                    continue;
                }
                i += 1;
                let expr_at = i;
                let mut nest: i32 = 0;
                let mut quote = None;
                while i < b.len() {
                    let c = b[i];
                    if let Some(q) = quote {
                        if c == b'\\' {
                            i += 2;
                            continue;
                        }
                        if c == q {
                            quote = None;
                        }
                        i += 1;
                        continue;
                    }
                    if c == b'\'' || c == b'"' || c == b'`' {
                        quote = Some(c);
                        i += 1;
                        continue;
                    }
                    if c == b'(' || c == b'{' || c == b'[' {
                        nest += 1;
                    } else if c == b')' || c == b'}' || c == b']' {
                        if nest == 0 && c == b'}' {
                            break;
                        }
                        nest = nest.saturating_sub(1);
                    } else if nest == 0 && c == b',' {
                        break;
                    }
                    i += 1;
                }
                if let Some(rel) = path_from_expr(&src[expr_at..i], root) {
                    out.push((key, rel));
                }
            }
        }
    }
    out
}

fn path_from_expr(expr: &str, root: &Path) -> Option<String> {
    let mut last = None;
    let b = expr.as_bytes();
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'\'' || b[i] == b'"' {
            let q = b[i];
            i += 1;
            let s = i;
            while i < b.len() && b[i] != q {
                if b[i] == b'\\' {
                    i += 1;
                }
                i += 1;
            }
            let raw = &expr[s..i.min(expr.len())];
            if i < b.len() {
                i += 1;
            }
            let rel = raw.trim_start_matches("./").trim_start_matches('/');
            if !rel.is_empty() && !rel.split('/').any(|p| p == "..") && root.join(rel).is_file() {
                last = Some(rel.to_string());
            }
        } else {
            i += 1;
        }
    }
    last
}

fn key_value<'a>(text: &'a str, key: &str) -> Option<&'a str> {
    let b = text.as_bytes();
    let k = key.as_bytes();
    let mut i = 0;
    while i + k.len() < b.len() {
        if b[i..].starts_with(k) {
            let before = i == 0 || !(b[i - 1].is_ascii_alphanumeric() || b[i - 1] == b'_');
            let mut j = i + k.len();
            while j < b.len() && b[j].is_ascii_whitespace() {
                j += 1;
            }
            if before && j < b.len() && b[j] == b':' {
                return Some(&text[j + 1..]);
            }
        }
        i += 1;
    }
    None
}

fn strip_comments(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    let mut quote = None;
    while let Some(c) = chars.next() {
        if let Some(q) = quote {
            out.push(c);
            if c == '\\' {
                if let Some(n) = chars.next() {
                    out.push(n);
                }
            } else if c == q {
                quote = None;
            }
            continue;
        }
        if c == '"' || c == '\'' || c == '`' {
            quote = Some(c);
            out.push(c);
            continue;
        }
        if c == '/' && chars.peek() == Some(&'/') {
            while let Some(n) = chars.next() {
                if n == '\n' {
                    out.push('\n');
                    break;
                }
            }
            continue;
        }
        if c == '/' && chars.peek() == Some(&'*') {
            chars.next();
            while let Some(n) = chars.next() {
                if n == '*' && chars.peek() == Some(&'/') {
                    chars.next();
                    break;
                }
            }
            continue;
        }
        out.push(c);
    }
    out
}

fn write_manifest(
    out: &Path,
    entries: &[(String, String)],
    chunks: &[BuiltChunk],
    css: Option<&str>,
) -> anyhow::Result<()> {
    let mut map = serde_json::Map::new();
    for chunk in chunks {
        if chunk.is_entry {
            let Some((src, _)) = entries.iter().find(|(_, name)| name == &chunk.name) else {
                continue;
            };
            let mut item = serde_json::Map::new();
            item.insert("file".into(), format!("assets/{}", chunk.filename).into());
            item.insert("name".into(), chunk.name.clone().into());
            item.insert("src".into(), src.clone().into());
            item.insert("isEntry".into(), true.into());
            if !chunk.imports.is_empty() {
                item.insert(
                    "imports".into(),
                    chunk
                        .imports
                        .iter()
                        .map(|file| format!("assets/{file}"))
                        .collect::<Vec<_>>()
                        .into(),
                );
            }
            if let Some(css) = css {
                item.insert("css".into(), vec![format!("assets/{css}")].into());
            }
            map.insert(src.clone(), item.into());
        } else {
            let mut item = serde_json::Map::new();
            item.insert("file".into(), format!("assets/{}", chunk.filename).into());
            item.insert("name".into(), chunk.name.clone().into());
            map.insert(format!("_{}", chunk.filename), item.into());
        }
    }
    let dir = out.join(".vite");
    std::fs::create_dir_all(&dir)?;
    std::fs::write(
        dir.join("manifest.json"),
        serde_json::to_vec_pretty(&map)?,
    )?;
    Ok(())
}

/// Minify one script in place. String text, including `{{.BaseURL}}`, stays.
pub async fn minify_file(src: &Path, dest: &Path) -> anyhow::Result<()> {
    let tmp = dest.with_extension("minify-out");
    if tmp.exists() {
        tokio::fs::remove_dir_all(&tmp).await.ok();
    }
    tokio::fs::create_dir_all(&tmp).await?;
    let mut bundler = BundlerBuilder::default()
        .with_options(BundlerOptions {
            input: Some(vec![InputItem {
                name: Some("min".into()),
                import: src.display().to_string(),
            }]),
            cwd: src.parent().map(|p| p.to_path_buf()),
            dir: Some(tmp.to_string_lossy().into_owned()),
            platform: Some(Platform::Browser),
            minify: Some(rolldown::RawMinifyOptions::Bool(true)),
            ..Default::default()
        })
        .build()
        .map_err(|e| anyhow::anyhow!("{e}"))?;
    let output = bundler.write().await.map_err(|e| anyhow::anyhow!("{e}"))?;
    bundler.close().await.ok();
    let code = output
        .assets
        .iter()
        .find_map(|item| match item {
            Output::Chunk(chunk) if chunk.is_entry => Some(chunk.code.clone()),
            _ => None,
        })
        .context("minify produced no script")?;
    if let Some(parent) = dest.parent() {
        tokio::fs::create_dir_all(parent).await?;
    }
    tokio::fs::write(dest, code.as_bytes()).await?;
    tokio::fs::remove_dir_all(&tmp).await.ok();
    Ok(())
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

fn plugin_error(failure: &Mutex<Option<String>>, err: impl std::fmt::Display) -> anyhow::Error {
    match failure.lock().unwrap().clone() {
        Some(msg) => anyhow::anyhow!(msg),
        None => anyhow::anyhow!("{err}"),
    }
}

#[derive(Debug)]
struct WebPlugin {
    root: PathBuf,
    assets: Arc<Assets>,
    styles: Arc<Mutex<HashMap<String, css::Compiled>>>,
    redirects: Mutex<HashMap<PathBuf, Arc<HashMap<String, String>>>>,
    /// The bundler hides a plugin error behind "threw an error".
    failure: Arc<Mutex<Option<String>>>,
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
            let compiled = match css::compile(path, &self.root, &self.assets) {
                Ok(compiled) => compiled,
                Err(e) => {
                    let msg = e.to_string();
                    *self.failure.lock().unwrap() = Some(msg);
                    return Err(e);
                }
            };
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
        let mut code = None;
        if let Some(rewritten) = crate::barrel::rewrite(
            args.code.as_ref(),
            Path::new(file),
            &self.root,
            &self.redirects,
        ) {
            code = Some(rewritten);
        }
        let current = code.as_deref().unwrap_or(args.code.as_ref());
        if current.contains("import.meta.glob") {
            match crate::glob::expand(current, Path::new(file), &self.root) {
                Ok(Some(expanded)) => code = Some(expanded),
                Ok(None) => {}
                Err(e) => {
                    *self.failure.lock().unwrap() = Some(e.to_string());
                    return Err(e);
                }
            }
        }
        if let Some(code) = code {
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
    /// Chunk name for each script, when the Vite config named it.
    entry_names: Vec<String>,
    /// Module scripts in `index.html` whose files are not on disk.
    missing: Vec<String>,
    styles: Vec<PathBuf>,
}

impl Page {
    fn parse(html: &str, root: &Path) -> anyhow::Result<Self> {
        let mut page = Page {
            html: html.to_string(),
            removed: Vec::new(),
            scripts: Vec::new(),
            entry_names: Vec::new(),
            missing: Vec::new(),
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
                    page.removed.push((start, end));
                    if !root.join(&local).is_file() {
                        page.missing.push(src.to_string());
                        continue;
                    }
                    page.scripts.push(format!("./{local}"));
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

    #[test]
    fn vite_input_names_the_real_file() {
        let root = std::env::temp_dir().join(format!("lacho-vite-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(root.join("src/app.js"), "console.log(1)\n").unwrap();
        std::fs::write(
            root.join("vite.config.ts"),
            "export default { build: { manifest: true, rollupOptions: { input: { app: path.resolve(__dirname, 'src/app.js') } } } }\n",
        )
        .unwrap();
        let vite = read_vite(&root).unwrap();
        assert!(vite.manifest);
        assert_eq!(vite.entries, vec![("app".into(), "src/app.js".into())]);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn minify_keeps_template_text() {
        let root = std::env::temp_dir().join(format!("lacho-min-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        let src = root.join("sdk.js");
        std::fs::write(
            &src,
            "/* drop-me */\n((window) => {\n  window.host = \"{{.BaseURL}}\";\n})(window);\n",
        )
        .unwrap();
        let dest = root.join("sdk.min.js");
        minify_file(&src, &dest).await.unwrap();
        let out = std::fs::read_to_string(&dest).unwrap();
        assert!(out.contains("{{.BaseURL}}"), "{out}");
        assert!(!out.contains("drop-me"), "{out}");
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn a_glob_is_bundled_as_imports() {
        let root = std::env::temp_dir().join(format!("lacho-glob-build-{}", uuid::Uuid::new_v4()));
        let out = root.join("dist");
        std::fs::create_dir_all(root.join("src/pages/nested")).unwrap();
        std::fs::write(
            root.join("index.html"),
            "<script type=\"module\" src=\"/src/main.js\"></script>\n",
        )
        .unwrap();
        std::fs::write(
            root.join("src/main.js"),
            "const pages = import.meta.glob('./pages/*.js')\nexport default pages['./pages/hi.js']\n",
        )
        .unwrap();
        std::fs::write(
            root.join("src/pages/hi.js"),
            "export const hi = \"glob-page-marker\"\n",
        )
        .unwrap();
        std::fs::write(
            root.join("src/pages/nested/no.js"),
            "export const hi = \"glob-skip-marker\"\n",
        )
        .unwrap();
        let mut log = String::new();
        build(&root, &out, &HashMap::new(), &mut log)
            .await
            .unwrap();
        let mut js = String::new();
        for ent in std::fs::read_dir(out.join("assets")).unwrap() {
            let path = ent.unwrap().path();
            if path.extension().is_some_and(|e| e == "js") {
                js.push_str(&std::fs::read_to_string(&path).unwrap());
            }
        }
        assert!(!js.contains("import.meta.glob"), "{js}");
        assert!(js.contains("glob-page-marker"), "{js}");
        assert!(!js.contains("glob-skip-marker"), "{js}");
        std::fs::remove_dir_all(root).unwrap();
    }
}
