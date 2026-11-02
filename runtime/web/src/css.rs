//! Stylesheets through lightningcss: `@import` inlining, `url()` assets,
//! CSS modules and minification. One file in, one minified string out.

use std::{
    collections::{BTreeMap, HashMap, HashSet},
    path::{Path, PathBuf},
    sync::Mutex,
};

use anyhow::{anyhow, bail, Context};
use lightningcss::{
    css_modules::{self, CssModuleReference},
    rules::CssRule,
    stylesheet::{MinifyOptions, ParserOptions, PrinterOptions, StyleSheet},
    traits::ToCss,
    values::url::Url,
    visit_types,
    visitor::{Visit, VisitTypes, Visitor},
};
use sha2::Digest;

/// Hashed files written next to the bundle (`/assets/name-hash.ext`).
#[derive(Debug)]
pub struct Assets {
    dir: PathBuf,
    written: Mutex<HashMap<PathBuf, String>>,
}

impl Assets {
    pub fn new(dir: PathBuf) -> Self {
        Self {
            dir,
            written: Mutex::default(),
        }
    }

    /// Copy `src` into the assets dir under a content hash; returns its URL.
    pub fn emit(&self, src: &Path) -> anyhow::Result<String> {
        if let Some(url) = self.written.lock().unwrap().get(src) {
            return Ok(url.clone());
        }
        let bytes = std::fs::read(src).with_context(|| format!("read {}", src.display()))?;
        let stem = src.file_stem().and_then(|s| s.to_str()).unwrap_or("asset");
        let name = match src.extension().and_then(|e| e.to_str()) {
            Some(ext) => format!("{stem}-{}.{ext}", content_hash(&bytes)),
            None => format!("{stem}-{}", content_hash(&bytes)),
        };
        self.write(&name, &bytes)?;
        let url = format!("/assets/{name}");
        self.written
            .lock()
            .unwrap()
            .insert(src.to_path_buf(), url.clone());
        Ok(url)
    }

    pub fn write(&self, name: &str, bytes: &[u8]) -> anyhow::Result<()> {
        std::fs::create_dir_all(&self.dir)?;
        std::fs::write(self.dir.join(name), bytes).with_context(|| format!("write assets/{name}"))
    }
}

/// 12 hex chars: edge and CDN treat the name as immutable.
pub fn content_hash(bytes: &[u8]) -> String {
    hex::encode(&sha2::Sha256::digest(bytes)[..6])
}

#[derive(Debug, Default)]
pub struct Compiled {
    pub code: String,
    /// Remote `@import`s; they must stay at the top of the final file.
    pub remote_imports: Vec<String>,
    /// Class map for `*.module.css`.
    pub exports: Option<BTreeMap<String, String>>,
}

pub fn compile(path: &Path, root: &Path, assets: &Assets) -> anyhow::Result<Compiled> {
    let mut out = Compiled::default();
    let mut seen = HashSet::new();
    let module = path
        .file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|n| n.ends_with(".module.css"));
    out.code = compile_file(path, root, assets, module, &mut seen, &mut out)?;
    Ok(out)
}

fn compile_file(
    path: &Path,
    root: &Path,
    assets: &Assets,
    module: bool,
    seen: &mut HashSet<PathBuf>,
    out: &mut Compiled,
) -> anyhow::Result<String> {
    if !seen.insert(path.to_path_buf()) {
        return Ok(String::new());
    }
    let filename = lacho_core::builder::rel(root, path);
    let mut source =
        std::fs::read_to_string(path).with_context(|| format!("read {}", path.display()))?;
    if is_tailwind_entry(&source) {
        source = tailwind(path, root, &filename)?;
    }
    let mut sheet = StyleSheet::parse(
        &source,
        ParserOptions {
            filename: filename.clone(),
            css_modules: module.then(css_modules::Config::default),
            error_recovery: true,
            ..ParserOptions::default()
        },
    )
    .map_err(|e| anyhow!("{filename}: {e}"))?;

    let dir = path.parent().unwrap_or(root);
    let mut inlined = String::new();
    let mut rules = Vec::with_capacity(sheet.rules.0.len());
    for rule in std::mem::take(&mut sheet.rules.0) {
        let CssRule::Import(import) = rule else {
            rules.push(rule);
            continue;
        };
        let spec = import.url.to_string();
        if is_remote(&spec) {
            out.remote_imports.push(format!("@import url({spec});"));
            continue;
        }
        let target = resolve(&spec, dir, root)
            .with_context(|| format!("{filename}: cannot resolve @import \"{spec}\""))?;
        let mut code = compile_file(&target, root, assets, false, seen, out)?;
        if let Some(Some(layer)) = &import.layer {
            code = format!(
                "@layer {}{{{code}}}",
                layer.to_css_string(PrinterOptions::default())?
            );
        }
        if !import.media.media_queries.is_empty() {
            code = format!(
                "@media {}{{{code}}}",
                import.media.to_css_string(PrinterOptions::default())?
            );
        }
        inlined.push_str(&code);
    }
    sheet.rules.0 = rules;

    let mut urls = UrlRewriter {
        dir,
        assets,
        error: None,
    };
    let _ = sheet.visit(&mut urls);
    if let Some(e) = urls.error {
        return Err(e.context(format!("{filename}: url()")));
    }
    sheet
        .minify(MinifyOptions::default())
        .map_err(|e| anyhow!("{filename}: {e}"))?;
    let printed = sheet
        .to_css(PrinterOptions {
            minify: true,
            ..PrinterOptions::default()
        })
        .map_err(|e| anyhow!("{filename}: {e}"))?;
    if module {
        out.exports = Some(
            printed
                .exports
                .unwrap_or_default()
                .into_iter()
                .map(|(k, v)| {
                    let mut names = vec![v.name];
                    for c in v.composes {
                        match c {
                            CssModuleReference::Local { name }
                            | CssModuleReference::Global { name } => names.push(name),
                            CssModuleReference::Dependency { name, .. } => names.push(name),
                        }
                    }
                    (k, names.join(" "))
                })
                .collect(),
        );
    }
    inlined.push_str(&printed.code);
    Ok(inlined)
}

const TAILWIND_POSTCSS: &str = r#"
import { readFileSync, writeFileSync } from "node:fs";
import postcss from "postcss";
import tailwind from "@tailwindcss/postcss";
const input = process.argv[1];
const output = process.argv[2];
const result = await postcss([tailwind()]).process(readFileSync(input, "utf8"), { from: input });
writeFileSync(output, result.css);
"#;

fn is_tailwind_entry(source: &str) -> bool {
    source.contains("@tailwind ")
        || source.contains("@import \"tailwindcss")
        || source.contains("@import 'tailwindcss")
}

/// Node prints the stack frame first. The sentence that names the failure
/// is the `Error:` line further down.
fn tailwind_detail(stderr: &str, stdout: &str) -> String {
    let lines: Vec<&str> = stderr
        .lines()
        .chain(stdout.lines())
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.contains("Browserslist"))
        .collect();
    lines
        .iter()
        .copied()
        .find(|line| line.starts_with("Error:") || line.contains("Cannot find module"))
        .or_else(|| lines.first().copied())
        .unwrap_or("tailwindcss failed")
        .to_string()
}

/// Run the lockfile's Tailwind compiler. The stylesheet is not CSS until then.
fn tailwind(input: &Path, root: &Path, filename: &str) -> anyhow::Result<String> {
    let cli = [
        root.join("node_modules/tailwindcss/lib/cli.js"),
        root.join("node_modules/@tailwindcss/cli/dist/index.mjs"),
        root.join("node_modules/tailwindcss/dist/cli.mjs"),
    ]
    .into_iter()
    .find(|path| path.is_file());
    let out = std::env::temp_dir().join(format!("lacho-tw-{}", uuid::Uuid::new_v4()));
    let result = if let Some(cli) = cli {
        std::process::Command::new("node")
            .arg(&cli)
            .arg("--input")
            .arg(input)
            .arg("--output")
            .arg(&out)
            .current_dir(root)
            .output()
    } else if root.join("node_modules/postcss/package.json").is_file()
        && root
            .join("node_modules/@tailwindcss/postcss/package.json")
            .is_file()
    {
        // Tailwind 4 projects ship the PostCSS plugin instead of a CLI.
        std::process::Command::new("node")
            .arg("--input-type=module")
            .arg("-e")
            .arg(TAILWIND_POSTCSS)
            .arg(input)
            .arg(&out)
            .current_dir(root)
            .output()
    } else {
        bail!("{filename} uses Tailwind, and the lockfile has no tailwindcss compiler")
    };
    let result = match result {
        Ok(result) => result,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            bail!("{filename} uses Tailwind, and node is not available to run tailwindcss")
        }
        Err(e) => return Err(e).context(format!("{filename}: run tailwindcss")),
    };
    let css = std::fs::read_to_string(&out).ok();
    let _ = std::fs::remove_file(&out);
    if !result.status.success() {
        let stderr = String::from_utf8_lossy(&result.stderr);
        let stdout = String::from_utf8_lossy(&result.stdout);
        bail!("{filename}: {}", tailwind_detail(&stderr, &stdout));
    }
    css.with_context(|| format!("{filename}: tailwindcss wrote no css"))
}

fn is_remote(url: &str) -> bool {
    url.starts_with("http://") || url.starts_with("https://") || url.starts_with("//")
}

/// Relative, root-absolute (`/src/x.css`) or package (`pkg/x.css`, `~pkg`).
pub fn resolve(spec: &str, dir: &Path, root: &Path) -> Option<PathBuf> {
    let spec = spec.split(['?', '#']).next().unwrap_or(spec);
    if spec.starts_with("./") || spec.starts_with("../") {
        return Some(dir.join(spec)).filter(|p| p.is_file());
    }
    if let Some(abs) = spec.strip_prefix('/') {
        return Some(root.join(abs)).filter(|p| p.is_file());
    }
    let spec = spec.strip_prefix('~').unwrap_or(spec);
    for base in dir.ancestors() {
        let candidate = base.join("node_modules").join(spec);
        if candidate.is_file() {
            return Some(candidate);
        }
        if candidate.is_dir() {
            let style = std::fs::read(candidate.join("package.json"))
                .ok()
                .and_then(|b| serde_json::from_slice::<serde_json::Value>(&b).ok())
                .and_then(|p| p["style"].as_str().map(str::to_owned));
            let file = candidate.join(style.as_deref().unwrap_or("index.css"));
            return Some(file).filter(|p| p.is_file());
        }
        if base == root.parent().unwrap_or(root) {
            break;
        }
    }
    Some(dir.join(spec)).filter(|p| p.is_file())
}

struct UrlRewriter<'a> {
    dir: &'a Path,
    assets: &'a Assets,
    error: Option<anyhow::Error>,
}

impl<'i> Visitor<'i> for UrlRewriter<'_> {
    type Error = std::convert::Infallible;

    fn visit_types(&self) -> VisitTypes {
        visit_types!(URLS)
    }

    fn visit_url(&mut self, url: &mut Url<'i>) -> Result<(), Self::Error> {
        let raw: &str = &url.url;
        if self.error.is_some()
            || raw.is_empty()
            || raw.starts_with('#')
            || raw.starts_with('/')
            || raw.starts_with("data:")
            || is_remote(raw)
        {
            return Ok(());
        }
        let (file, suffix) = match raw.find(['?', '#']) {
            Some(i) => (&raw[..i], &raw[i..]),
            None => (raw, ""),
        };
        let path = self.dir.join(file);
        if !path.is_file() {
            return Ok(());
        }
        match self.assets.emit(&path) {
            Ok(u) => url.url = format!("{u}{suffix}").into(),
            Err(e) => self.error = Some(e),
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tailwind_detail_prefers_the_error_line() {
        let stderr = "node:internal/modules/cjs/loader:1591\n  const err = new Error(message);\nError: Cannot find module '../lightningcss.darwin-arm64.node'\n";
        assert_eq!(
            tailwind_detail(stderr, ""),
            "Error: Cannot find module '../lightningcss.darwin-arm64.node'"
        );
    }

    #[test]
    fn inlines_imports_rewrites_urls_and_exports_modules() {
        let root = std::env::temp_dir().join(format!("lacho-css-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(root.join("src/img")).unwrap();
        std::fs::create_dir_all(root.join("node_modules/lib")).unwrap();
        std::fs::write(
            root.join("node_modules/lib/package.json"),
            r#"{"style":"lib.css"}"#,
        )
        .unwrap();
        std::fs::write(root.join("node_modules/lib/lib.css"), ".lib { color: red }").unwrap();
        std::fs::write(root.join("src/img/bg.png"), b"png").unwrap();
        std::fs::write(root.join("src/base.css"), "body { margin: 0px }").unwrap();
        std::fs::write(
            root.join("src/main.css"),
            "@import url(https://fonts.example/x.css);\n@import \"lib\";\n@import './base.css' screen;\n.hero { background: url(./img/bg.png) }",
        )
        .unwrap();
        std::fs::write(
            root.join("src/a.module.css"),
            ".title { color: blue } .big { composes: title; font-size: 2em }",
        )
        .unwrap();

        let assets = Assets::new(root.join("out/assets"));
        let c = compile(&root.join("src/main.css"), &root, &assets).unwrap();
        assert_eq!(
            c.remote_imports,
            ["@import url(https://fonts.example/x.css);"]
        );
        assert!(
            c.code
                .starts_with(".lib{color:red}@media screen{body{margin:0}}"),
            "{}",
            c.code
        );
        let url = format!("/assets/bg-{}.png", content_hash(b"png"));
        assert!(c.code.contains(&url), "{}", c.code);
        assert!(root.join("out").join(url.trim_start_matches('/')).is_file());

        let m = compile(&root.join("src/a.module.css"), &root, &assets).unwrap();
        let ex = m.exports.unwrap();
        assert!(ex["big"].contains(' '), "{ex:?}");
        assert!(m.code.contains(&ex["title"]));

        std::fs::write(root.join("src/tw.css"), "@import \"tailwindcss\";").unwrap();
        let err = compile(&root.join("src/tw.css"), &root, &assets)
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("Tailwind") && err.contains("tailwindcss"),
            "{err}"
        );
        std::fs::remove_dir_all(root).unwrap();
    }
}
