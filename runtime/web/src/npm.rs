//! Install `node_modules` from `package-lock.json` or `pnpm-lock.yaml`
//! without Node.
//!
//! Tarballs land in a content-addressed store keyed by their integrity
//! hash and are verified before use. A lockfile's whole tree is kept
//! under its own hash, so a repeat deploy links one directory.
//! Install scripts never run. A package pinned to an OS or CPU is
//! installed only when it matches this machine; the host compiler loads
//! those binaries (Tailwind, SWC). The rest are skipped.

use std::{
    collections::BTreeMap,
    io::Read,
    path::{Component, Path, PathBuf},
    time::Instant,
};

use anyhow::{bail, Context};
use base64::Engine as _;
use futures_util::{StreamExt, TryStreamExt};
use serde::Deserialize;
use sha2::Digest;

const FETCH_CONCURRENCY: usize = 32;
const MAX_TARBALL_BYTES: u64 = 256 << 20;

pub struct Npm {
    store: PathBuf,
    trees: PathBuf,
    http: reqwest::Client,
}

#[derive(Debug, Default, PartialEq)]
pub struct Installed {
    pub packages: usize,
    pub fetched: usize,
    pub skipped_native: usize,
    pub reused_tree: bool,
}

#[derive(Deserialize)]
struct Lock {
    #[serde(rename = "lockfileVersion")]
    version: u32,
    #[serde(default)]
    packages: BTreeMap<String, Entry>,
}

#[derive(Deserialize)]
struct Entry {
    #[serde(default)]
    resolved: Option<String>,
    #[serde(default)]
    integrity: Option<String>,
    #[serde(default)]
    link: bool,
    #[serde(default, rename = "inBundle")]
    in_bundle: bool,
    #[serde(default)]
    os: Option<serde_json::Value>,
    #[serde(default)]
    cpu: Option<serde_json::Value>,
}

pub(crate) struct Package {
    /// Install path, e.g. `node_modules/a/node_modules/b`.
    key: String,
    url: String,
    integrity: Integrity,
}

#[derive(Clone)]
struct Integrity {
    algo: &'static str,
    digest: Vec<u8>,
}

impl Integrity {
    /// Strongest supported hash out of an SRI string.
    fn parse(sri: &str) -> anyhow::Result<Self> {
        let mut best: Option<Self> = None;
        for part in sri.split_whitespace() {
            let Some((algo, b64)) = part.split_once('-') else {
                continue;
            };
            let algo = match algo {
                "sha512" => "sha512",
                "sha1" if best.is_none() => "sha1",
                _ => continue,
            };
            let digest = base64::engine::general_purpose::STANDARD
                .decode(b64)
                .with_context(|| format!("bad integrity {sri}"))?;
            best = Some(Self { algo, digest });
        }
        best.with_context(|| format!("unsupported integrity {sri}"))
    }

    fn id(&self) -> String {
        format!("{}-{}", self.algo, hex::encode(&self.digest))
    }

    fn verify(&self, bytes: &[u8]) -> bool {
        match self.algo {
            "sha512" => sha2::Sha512::digest(bytes).as_slice() == self.digest,
            _ => sha1::Sha1::digest(bytes).as_slice() == self.digest,
        }
    }
}

impl Npm {
    pub fn new(cache: &Path) -> Self {
        let http = reqwest::Client::builder()
            .user_agent(concat!("lacho/", env!("CARGO_PKG_VERSION")))
            .connect_timeout(std::time::Duration::from_secs(10))
            .timeout(std::time::Duration::from_secs(120))
            .build()
            .expect("http client");
        Self {
            store: cache.join("npm/store"),
            trees: cache.join("npm/trees"),
            http,
        }
    }

    /// Fill `root/node_modules`. A directory the project shipped is left
    /// alone. A symlink this installer made is replaced when it points at
    /// a tree built for a different host selection.
    pub async fn install(&self, root: &Path) -> anyhow::Result<Option<Installed>> {
        let nm = root.join("node_modules");
        let link = std::fs::read_link(&nm).ok();
        let owned = link.as_ref().is_some_and(|t| t.starts_with(&self.trees));
        if !owned && (link.is_some() || nm.try_exists().unwrap_or(false)) {
            return Ok(None);
        }
        let (bytes, plan) = if let Some(bytes) = read_opt(&root.join("package-lock.json")).await? {
            let plan = npm_plan(&bytes)?;
            (bytes, plan)
        } else if let Some(bytes) = read_opt(&root.join("pnpm-lock.yaml")).await? {
            let plan = crate::pnpm::plan(&bytes)?;
            (bytes, plan)
        } else {
            if declares_dependencies(root).await? {
                let other = ["yarn.lock", "bun.lock", "bun.lockb"]
                    .into_iter()
                    .find(|f| root.join(f).exists());
                match other {
                    Some(f) => bail!(
                        "{f} is not supported; commit a package-lock.json or pnpm-lock.yaml"
                    ),
                    None => bail!("package.json has dependencies but no package-lock.json or pnpm-lock.yaml; commit the lockfile"),
                }
            }
            return Ok(None);
        };

        let mut stats = Installed {
            packages: plan.packages.len(),
            skipped_native: plan.skipped_native,
            ..Installed::default()
        };
        stats.fetched = self.fetch_all(&plan.packages).await?;

        let store = self.store.clone();
        if plan.outside_links.is_empty() {
            // `{lock}-{os}-{cpu}` so a tree built with this machine's
            // native packages is reused, and one built with them skipped is not.
            let tree = self.trees.join(format!(
                "{}-{}-{}",
                hex::encode(sha2::Sha256::digest(&bytes)),
                host_os(),
                host_cpu()
            ));
            let target = tree.join("node_modules");
            if link.as_ref() == Some(&target) {
                stats.reused_tree = true;
                return Ok(Some(stats));
            }
            if tree.join("node_modules").is_dir() {
                stats.reused_tree = true;
            } else {
                let tmp = self.trees.join(format!(".tmp-{}", uuid::Uuid::new_v4()));
                let t = tmp.clone();
                tokio::task::spawn_blocking(move || lay_out(&store, &plan, &t)).await??;
                match std::fs::rename(&tmp, &tree) {
                    Ok(()) => {}
                    Err(_) if tree.join("node_modules").is_dir() => {
                        let _ = std::fs::remove_dir_all(&tmp);
                    }
                    Err(e) => return Err(e).context("store node_modules tree"),
                }
            }
            if owned {
                std::fs::remove_file(&nm).with_context(|| format!("replace {}", nm.display()))?;
            }
            if let Err(e) = symlink_dir(&target, &nm) {
                // Another build of this folder linked the same tree meanwhile.
                if !std::fs::read_link(&nm).is_ok_and(|to| to == target) {
                    return Err(e);
                }
            }
        } else {
            let r = root.to_path_buf();
            tokio::task::spawn_blocking(move || -> anyhow::Result<()> {
                lay_out(&store, &plan, &r)?;
                for (key, target) in &plan.outside_links {
                    let dst = r.join(key);
                    let src = lacho_core::builder::inside(&r, target)?;
                    std::fs::create_dir_all(dst.parent().unwrap())?;
                    symlink_dir(&src, &dst)?;
                }
                Ok(())
            })
            .await??;
        }
        Ok(Some(stats))
    }

    async fn fetch_all(&self, packages: &[Package]) -> anyhow::Result<usize> {
        let missing: Vec<&Package> = packages
            .iter()
            .filter(|p| !self.store.join(p.integrity.id()).is_dir())
            .collect();
        tokio::fs::create_dir_all(&self.store).await?;
        let n = missing.len();
        let fetches: Vec<_> = missing.into_iter().map(|p| self.fetch(p)).collect();
        futures_util::stream::iter(fetches)
            .buffer_unordered(FETCH_CONCURRENCY)
            .try_collect::<Vec<_>>()
            .await?;
        Ok(n)
    }

    async fn fetch(&self, p: &Package) -> anyhow::Result<()> {
        let resp = self
            .http
            .get(&p.url)
            .send()
            .await
            .and_then(|r| r.error_for_status())
            .with_context(|| format!("fetch {}", p.url))?;
        if resp.content_length().is_some_and(|n| n > MAX_TARBALL_BYTES) {
            bail!("{} is larger than {} MiB", p.url, MAX_TARBALL_BYTES >> 20);
        }
        let bytes = resp
            .bytes()
            .await
            .with_context(|| format!("fetch {}", p.url))?;
        if !p.integrity.verify(&bytes) {
            bail!("{}: integrity mismatch for {}", p.key, p.url);
        }
        let dst = self.store.join(p.integrity.id());
        let tmp = self.store.join(format!(".tmp-{}", uuid::Uuid::new_v4()));
        let t = tmp.clone();
        tokio::task::spawn_blocking(move || unpack(&bytes, &t))
            .await?
            .with_context(|| format!("unpack {}", p.url))?;
        if std::fs::rename(&tmp, &dst).is_err() {
            let _ = std::fs::remove_dir_all(&tmp);
            if !dst.is_dir() {
                bail!("store {}", dst.display());
            }
        }
        Ok(())
    }
}

/// What to put where under the install root.
#[derive(Default)]
pub(crate) struct Plan {
    pub packages: Vec<Package>,
    /// `(link, target)`; the target is relative to the link's directory.
    pub links: Vec<(String, String)>,
    /// Workspace packages: `(link, target relative to the project root)`.
    pub outside_links: Vec<(String, String)>,
    pub skipped_native: usize,
}

fn npm_plan(bytes: &[u8]) -> anyhow::Result<Plan> {
    let lock: Lock = serde_json::from_slice(bytes).context("parse package-lock.json")?;
    if lock.version < 2 {
        bail!(
            "package-lock.json v{} is too old; regenerate it with npm 7 or newer",
            lock.version
        );
    }
    let mut plan = Plan::default();
    for (key, entry) in lock.packages {
        if key.is_empty() || !key.contains("node_modules/") || entry.in_bundle {
            continue;
        }
        check_key(&key)?;
        if entry.link {
            let target = entry
                .resolved
                .with_context(|| format!("{key}: link without target"))?;
            plan.outside_links.push((key, target));
            continue;
        }
        if (entry.os.is_some() || entry.cpu.is_some())
            && !platform_matches(
                &json_strings(&entry.os),
                &json_strings(&entry.cpu),
                host_os(),
                host_cpu(),
            )
        {
            plan.skipped_native += 1;
            continue;
        }
        let url = entry
            .resolved
            .with_context(|| format!("{key}: no resolved URL"))?;
        let sri = entry
            .integrity
            .with_context(|| format!("{key}: no integrity hash"))?;
        plan.packages.push(Package::new(key, url, &sri)?);
    }
    Ok(plan)
}

impl Package {
    pub(crate) fn new(key: String, url: String, sri: &str) -> anyhow::Result<Self> {
        check_key(&key)?;
        if !url.starts_with("https://") && !url.starts_with("http://") {
            bail!("{key}: only registry tarballs are supported, got {url}");
        }
        Ok(Self {
            integrity: Integrity::parse(sri).with_context(|| key.clone())?,
            key,
            url,
        })
    }
}

async fn read_opt(path: &Path) -> anyhow::Result<Option<Vec<u8>>> {
    match tokio::fs::read(path).await {
        Ok(b) => Ok(Some(b)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e).with_context(|| format!("read {}", path.display())),
    }
}

async fn declares_dependencies(root: &Path) -> anyhow::Result<bool> {
    let Ok(bytes) = tokio::fs::read(root.join("package.json")).await else {
        return Ok(false);
    };
    let pkg: serde_json::Value = serde_json::from_slice(&bytes).context("parse package.json")?;
    Ok(["dependencies", "devDependencies", "optionalDependencies"]
        .iter()
        .any(|k| pkg[k].as_object().is_some_and(|m| !m.is_empty())))
}

pub(crate) fn check_key(key: &str) -> anyhow::Result<()> {
    if Path::new(key)
        .components()
        .any(|c| !matches!(c, Component::Normal(_)))
    {
        bail!("bad package path {key} in lockfile");
    }
    Ok(())
}

/// Unpack an npm tarball, dropping its top-level directory (`package/`).
fn unpack(tgz: &[u8], dst: &Path) -> anyhow::Result<()> {
    std::fs::create_dir_all(dst)?;
    let mut archive = tar::Archive::new(flate2::read::GzDecoder::new(tgz));
    for entry in archive.entries()? {
        let mut entry = entry?;
        let path = entry.path()?.into_owned();
        let mut parts = path.components();
        parts.next();
        let rel: PathBuf = parts.as_path().to_path_buf();
        if rel.as_os_str().is_empty()
            || rel.components().any(|c| !matches!(c, Component::Normal(_)))
        {
            continue;
        }
        let out = dst.join(&rel);
        match entry.header().entry_type() {
            tar::EntryType::Directory => std::fs::create_dir_all(&out)?,
            tar::EntryType::Regular | tar::EntryType::Continuous => {
                if let Some(parent) = out.parent() {
                    std::fs::create_dir_all(parent)?;
                }
                let mut buf = Vec::with_capacity(entry.size() as usize);
                entry.read_to_end(&mut buf)?;
                std::fs::write(&out, buf)?;
            }
            _ => {}
        }
    }
    Ok(())
}

/// Hard-link packages from the store into `root`, then add the links.
fn lay_out(store: &Path, plan: &Plan, root: &Path) -> anyhow::Result<()> {
    // Parents before children: npm nests packages inside each other.
    let mut order: Vec<&Package> = plan.packages.iter().collect();
    order.sort_by_key(|p| p.key.matches("node_modules/").count());
    let workers = std::thread::available_parallelism()
        .map_or(4, |n| n.get())
        .min(16);
    let mut depth_start = 0;
    while depth_start < order.len() {
        let depth = order[depth_start].key.matches("node_modules/").count();
        let depth_end = order[depth_start..]
            .iter()
            .position(|p| p.key.matches("node_modules/").count() != depth)
            .map_or(order.len(), |i| depth_start + i);
        let level = &order[depth_start..depth_end];
        let next = std::sync::atomic::AtomicUsize::new(0);
        std::thread::scope(|s| -> anyhow::Result<()> {
            let handles: Vec<_> = (0..workers.min(level.len()))
                .map(|_| {
                    s.spawn(|| -> anyhow::Result<()> {
                        loop {
                            let i = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                            let Some(p) = level.get(i) else { return Ok(()) };
                            link_tree(&store.join(p.integrity.id()), &root.join(&p.key))
                                .with_context(|| format!("install {}", p.key))?;
                        }
                    })
                })
                .collect();
            for h in handles {
                h.join()
                    .map_err(|_| anyhow::anyhow!("install worker panicked"))??;
            }
            Ok(())
        })?;
        depth_start = depth_end;
    }
    for (link, target) in &plan.links {
        let at = root.join(link);
        if at.symlink_metadata().is_ok() {
            continue;
        }
        std::fs::create_dir_all(at.parent().unwrap())?;
        symlink_dir(Path::new(target), &at)?;
    }
    Ok(())
}

fn link_tree(src: &Path, dst: &Path) -> anyhow::Result<()> {
    std::fs::create_dir_all(dst)?;
    for entry in std::fs::read_dir(src)? {
        let entry = entry?;
        let to = dst.join(entry.file_name());
        let ty = entry.file_type()?;
        if ty.is_dir() {
            link_tree(&entry.path(), &to)?;
        } else if ty.is_file() && std::fs::hard_link(entry.path(), &to).is_err() {
            std::fs::copy(entry.path(), &to)?;
        }
    }
    Ok(())
}

fn symlink_dir(src: &Path, dst: &Path) -> anyhow::Result<()> {
    #[cfg(unix)]
    std::os::unix::fs::symlink(src, dst)
        .with_context(|| format!("link {} -> {}", dst.display(), src.display()))?;
    #[cfg(not(unix))]
    link_tree(src, dst)?;
    Ok(())
}

pub fn elapsed(t: Instant) -> String {
    format!("{}ms", t.elapsed().as_millis())
}

/// Node's `process.platform` for this machine.
pub(crate) fn host_os() -> &'static str {
    match std::env::consts::OS {
        "macos" => "darwin",
        "windows" => "win32",
        other => other,
    }
}

/// Node's `process.arch` for this machine.
pub(crate) fn host_cpu() -> &'static str {
    match std::env::consts::ARCH {
        "aarch64" => "arm64",
        "x86_64" => "x64",
        "x86" => "ia32",
        other => other,
    }
}

/// npm's os/cpu check. An empty list matches. `!name` excludes that name.
/// A positive list matches when one entry is the host.
pub(crate) fn platform_matches(os: &[String], cpu: &[String], host_os: &str, host_cpu: &str) -> bool {
    list_matches(os, host_os) && list_matches(cpu, host_cpu)
}

fn list_matches(list: &[String], value: &str) -> bool {
    if list.is_empty() || (list.len() == 1 && list[0] == "any") {
        return true;
    }
    let mut positive = false;
    for item in list {
        if let Some(name) = item.strip_prefix('!') {
            if name == value {
                return false;
            }
        } else {
            positive = true;
            if item == value {
                return true;
            }
        }
    }
    !positive
}

fn json_strings(v: &Option<serde_json::Value>) -> Vec<String> {
    match v {
        None => Vec::new(),
        Some(serde_json::Value::String(s)) => vec![s.clone()],
        Some(serde_json::Value::Array(items)) => items
            .iter()
            .filter_map(|i| i.as_str().map(str::to_string))
            .collect(),
        Some(_) => vec!["*".into()],
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn integrity_prefers_sha512() {
        let sha1 = base64::engine::general_purpose::STANDARD.encode(sha1::Sha1::digest(b"x"));
        let sha512 = base64::engine::general_purpose::STANDARD.encode(sha2::Sha512::digest(b"x"));
        let i = Integrity::parse(&format!("sha1-{sha1} sha512-{sha512}")).unwrap();
        assert_eq!(i.algo, "sha512");
        assert!(i.verify(b"x"));
        assert!(!i.verify(b"y"));
        assert!(Integrity::parse("md5-AAAA").is_err());
    }

    #[test]
    fn npm_plan_keeps_the_host_native_package() {
        let lock = r#"{
            "lockfileVersion": 3,
            "packages": {
                "node_modules/lightningcss-darwin-arm64": {
                    "resolved": "https://registry.npmjs.org/lightningcss-darwin-arm64/-/lightningcss-darwin-arm64-1.32.0.tgz",
                    "integrity": "sha512-RzeG9Ju5bag2Bv1/lwlVJvBE3q6TtXskdZLLCyfg5pt+HLz9BqlICO7LZM7VHNTTn/5PRhHFBSjk5lc4cmscPQ==",
                    "os": ["darwin"],
                    "cpu": ["arm64"]
                },
                "node_modules/lightningcss-linux-x64-gnu": {
                    "resolved": "https://registry.npmjs.org/lightningcss-linux-x64-gnu/-/lightningcss-linux-x64-gnu-1.32.0.tgz",
                    "integrity": "sha512-RzeG9Ju5bag2Bv1/lwlVJvBE3q6TtXskdZLLCyfg5pt+HLz9BqlICO7LZM7VHNTTn/5PRhHFBSjk5lc4cmscPQ==",
                    "os": ["linux"],
                    "cpu": ["x64"]
                }
            }
        }"#;
        let plan = npm_plan(lock.as_bytes()).unwrap();
        let keys: Vec<&str> = plan.packages.iter().map(|p| p.key.as_str()).collect();
        let darwin = platform_matches(
            &["darwin".into()],
            &["arm64".into()],
            host_os(),
            host_cpu(),
        );
        let linux = platform_matches(
            &["linux".into()],
            &["x64".into()],
            host_os(),
            host_cpu(),
        );
        assert_eq!(keys.iter().any(|k| k.ends_with("darwin-arm64")), darwin);
        assert_eq!(keys.iter().any(|k| k.ends_with("linux-x64-gnu")), linux);
        assert_eq!(plan.skipped_native, usize::from(!darwin) + usize::from(!linux));
        assert_eq!(keys.len() + plan.skipped_native, 2);
    }

    #[test]
    fn rejects_escaping_keys() {
        assert!(check_key("node_modules/a").is_ok());
        assert!(check_key("node_modules/../../etc").is_err());
        assert!(check_key("/node_modules/a").is_err());
    }
}
