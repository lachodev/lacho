//! `lacho.toml`: the one config file. `${NAME}` in any string reads the environment.

use std::collections::HashMap;
use std::fs;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};
use lacho_core::certs::{resolve_acme_directory, AcmeConfig};
use lacho_core::github_app::GithubAppConfig;
use lacho_core::source::{SourceRegistry, SourcesConfig};
use lacho_core::{Config, SystemApp};
use lacho_runtime::limits::{parse_byte_size, parse_duration_ms, DefaultsFile};
use lacho_runtime::{EgressBlocklistConfig, EgressConfig, RuntimeConfig};
use serde::Deserialize;

/// Hosts no app may reach, whatever `[runtime.egress]` says.
const ALWAYS_BLOCKED: &[&str] = &[
    "169.254.169.254",
    "metadata.google.internal",
    "metadata.azure.com",
    "localhost",
    "127.0.0.1",
    "::1",
];

pub struct Settings {
    pub path: PathBuf,
    pub core: Config,
    pub runtime: RuntimeConfig,
    pub listen: Listen,
    pub builder: Builder,
    /// Extension libraries. Empty means no listeners.
    pub extensions: Vec<PathBuf>,
}

#[derive(Clone, Debug)]
pub struct Builder {
    pub cache: PathBuf,
    /// Set when `[builder] rust = true`.
    pub rust: Option<lacho_builder::RustConfig>,
    /// Set when `[builder] go = true`.
    pub go: Option<lacho_go::GoConfig>,
}

#[derive(Clone, Debug)]
pub struct Listen {
    /// Plain-HTTP API on loopback for the CLI and MCP stdio on the same box.
    pub api: Option<SocketAddr>,
    pub http: Option<SocketAddr>,
    pub https: Option<SocketAddr>,
    pub redirect_https: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct File {
    #[serde(default = "default_data_dir")]
    data_dir: PathBuf,
    #[serde(default = "default_public_base")]
    public_base: String,
    #[serde(default = "default_scheme")]
    public_url_scheme: String,
    /// Port shown in public URLs when the edge is not on 80/443.
    public_port: Option<u16>,
    /// Empty = generated once into `{data_dir}/platform.key`.
    #[serde(default)]
    platform_key: String,
    /// `open` (default), `invite`, or `admin`.
    #[serde(default = "default_org_creation")]
    org_creation: String,
    #[serde(default = "default_max_upload")]
    max_upload: String,
    #[serde(default)]
    listen: ListenFile,
    #[serde(default)]
    dns: DnsFile,
    #[serde(default)]
    tls: TlsFile,
    #[serde(default)]
    github_app: GithubAppConfig,
    /// Outgoing mail for sign-in links.
    #[serde(default)]
    mail: Option<lacho_core::mail::MailConfig>,
    cdn: Option<lacho_core::cdn::CdnConfig>,
    #[serde(default)]
    backup: Option<BackupFile>,
    #[serde(default)]
    sources: SourcesConfig,
    /// Addon kind → wasm file. Unlisted kinds do not exist.
    #[serde(default)]
    addons: HashMap<String, PathBuf>,
    #[serde(default)]
    runtime: RuntimeFile,
    #[serde(default)]
    builder: BuilderFile,
    #[serde(default)]
    defaults: DefaultsFile,
    /// Apps the platform owns (the dashboard). Protected from deletion.
    #[serde(default)]
    apps: Vec<SystemAppFile>,
    /// Shared libraries that register for engine events.
    #[serde(default)]
    extensions: Vec<PathBuf>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ListenFile {
    #[serde(default = "default_api_listen")]
    api: String,
    #[serde(default)]
    http: String,
    #[serde(default)]
    https: String,
    #[serde(default)]
    redirect_https: bool,
}

impl Default for ListenFile {
    fn default() -> Self {
        Self {
            api: default_api_listen(),
            http: String::new(),
            https: String::new(),
            redirect_https: false,
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct BackupFile {
    #[serde(default)]
    dir: Option<PathBuf>,
    #[serde(default)]
    s3: Option<lacho_core::s3::BackupS3>,
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct DnsFile {
    /// CNAME/A resolvers for custom-domain checks. Empty = public DNS.
    #[serde(default)]
    nameservers: Vec<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct TlsFile {
    /// `self_signed` or `acme`.
    #[serde(default = "default_tls_mode")]
    mode: String,
    #[serde(default)]
    acme: AcmeFile,
}

impl Default for TlsFile {
    fn default() -> Self {
        Self {
            mode: default_tls_mode(),
            acme: AcmeFile::default(),
        }
    }
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct AcmeFile {
    /// `letsencrypt`, `letsencrypt-staging` or a directory URL.
    #[serde(default)]
    directory: String,
    #[serde(default)]
    email: String,
    #[serde(default)]
    agree_tos: bool,
    #[serde(default)]
    account_credentials: Option<PathBuf>,
    #[serde(default)]
    dns: AcmeDnsFile,
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct AcmeDnsFile {
    /// UDP bind answering TXT on `acme.{public_base}` for wildcard certificates.
    #[serde(default)]
    listen: String,
    #[serde(default)]
    propagation_wait_secs: u64,
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct RuntimeFile {
    max_instances: Option<u32>,
    warm_max: Option<usize>,
    /// Total guest memory on this host, e.g. `"16gb"`. Unset = no host cap.
    memory: Option<String>,
    #[serde(default)]
    egress: EgressFile,
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct BuilderFile {
    /// Build `Cargo.toml` projects. Cargo runs the project's build
    /// scripts and proc macros on this host.
    #[serde(default)]
    rust: bool,
    /// Cargo binary; default `cargo` on `PATH`.
    cargo: Option<PathBuf>,
    /// No longer read: Rust apps are normal programs and need no SDK. Still
    /// accepted, so a file that sets it keeps loading.
    sdk: Option<PathBuf>,
    /// Per-build limit for cargo, e.g. `"10m"`.
    rust_timeout: Option<String>,
    /// WASI sysroot (wasi-sdk's `share/wasi-sysroot`) for crates with C
    /// code; default `LACHO_WASI_SYSROOT`, `WASI_SYSROOT`, or `/opt/wasi-sdk`.
    wasi_sysroot: Option<PathBuf>,
    /// LLVM `bin` with `clang` and `llvm-ar` for those crates; default
    /// `LACHO_LLVM_BIN`, wasi-sdk's `bin`, or the first `llvm-ar` on `PATH`.
    llvm_bin: Option<PathBuf>,
    /// Build `go.mod` projects.
    #[serde(default)]
    go: bool,
    /// Go binary; default `go` on `PATH`.
    go_bin: Option<PathBuf>,
    /// Per-build limit for `go build`, e.g. `"10m"`.
    go_timeout: Option<String>,
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct EgressFile {
    #[serde(default)]
    blocked_hosts: Vec<String>,
    /// Comma or whitespace separated, usually `"${LACHO_ADDITIONAL_BLOCK}"`.
    #[serde(default)]
    additional_block: String,
    #[serde(default)]
    blocklist_files: Vec<PathBuf>,
    #[serde(default)]
    blocklist_urls: Vec<String>,
    blocklist_refresh: Option<String>,
    /// `host:port` origins apps may reach even when private or blocked.
    #[serde(default)]
    allow: Vec<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SystemAppFile {
    id: String,
    name: Option<String>,
    #[serde(default)]
    hosts: Vec<String>,
    /// Project directory. Deployed on first start when the app has no release.
    source: Option<PathBuf>,
}

fn default_data_dir() -> PathBuf {
    PathBuf::from("data")
}
fn default_public_base() -> String {
    "localhost".into()
}
fn default_scheme() -> String {
    "https".into()
}
fn default_max_upload() -> String {
    "512mb".into()
}
fn default_api_listen() -> String {
    "127.0.0.1:3001".into()
}
fn default_tls_mode() -> String {
    "self_signed".into()
}
fn default_org_creation() -> String {
    "open".into()
}

fn org_creation(raw: &str) -> Result<String> {
    let mode = raw.trim().to_ascii_lowercase();
    if matches!(mode.as_str(), "open" | "invite" | "admin") {
        Ok(mode)
    } else {
        bail!("org_creation must be open, invite or admin");
    }
}

/// `--config`, then `$LACHO_CONFIG`, then `./lacho.toml`, then `/etc/lacho/lacho.toml`.
pub fn locate(flag: Option<PathBuf>) -> Result<PathBuf> {
    if let Some(p) = flag.or_else(|| std::env::var_os("LACHO_CONFIG").map(PathBuf::from)) {
        return Ok(p);
    }
    for p in ["lacho.toml", "/etc/lacho/lacho.toml"] {
        if Path::new(p).is_file() {
            return Ok(PathBuf::from(p));
        }
    }
    bail!("no lacho.toml: pass --config, set LACHO_CONFIG, or create ./lacho.toml")
}

impl Settings {
    pub fn load(path: &Path) -> Result<Self> {
        let text = fs::read_to_string(path).with_context(|| format!("read {}", path.display()))?;
        let base = path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        let base = base.canonicalize().unwrap_or_else(|_| base.to_path_buf());
        Self::parse(&text, &base)
            .with_context(|| format!("config {}", path.display()))
            .map(|mut s| {
                s.path = path.to_path_buf();
                s
            })
    }

    pub fn parse(text: &str, base: &Path) -> Result<Self> {
        let file: File = lacho_config::from_str(text)?;
        let at = |p: &Path| {
            if p.is_absolute() {
                p.to_path_buf()
            } else {
                base.join(p)
            }
        };
        let data_dir = at(&file.data_dir);
        let public_base = file
            .public_base
            .trim()
            .trim_end_matches('.')
            .to_ascii_lowercase();
        if public_base.is_empty() {
            bail!("public_base is empty");
        }
        let addr = |key: &str, raw: &str| -> Result<Option<SocketAddr>> {
            let raw = raw.trim();
            if raw.is_empty() {
                return Ok(None);
            }
            raw.parse()
                .map(Some)
                .with_context(|| format!("{key}: invalid address {raw:?}"))
        };

        let tls_mode = file.tls.mode.trim().to_string();
        let (acme, acme_dns_listen) = match tls_mode.as_str() {
            "self_signed" => (None, None),
            "acme" => {
                let a = &file.tls.acme;
                if a.email.trim().is_empty() {
                    bail!("[tls.acme].email is required with mode = \"acme\"");
                }
                let directory = if a.directory.trim().is_empty() {
                    "letsencrypt"
                } else {
                    a.directory.trim()
                };
                let acme = AcmeConfig {
                    directory_url: resolve_acme_directory(directory),
                    email: a.email.trim().to_string(),
                    account_credentials_path: a
                        .account_credentials
                        .as_deref()
                        .map(at)
                        .unwrap_or_else(|| data_dir.join("acme-account.json")),
                    agree_tos: a.agree_tos,
                    public_base: public_base.clone(),
                    dns_propagation_wait: std::time::Duration::from_secs(
                        match a.dns.propagation_wait_secs {
                            0 => 20,
                            n => n,
                        },
                    ),
                };
                (Some(acme), addr("[tls.acme.dns].listen", &a.dns.listen)?)
            }
            other => bail!("[tls].mode must be \"self_signed\" or \"acme\", got {other:?}"),
        };

        let dns_nameservers = file
            .dns
            .nameservers
            .iter()
            .map(|s| {
                let s = s.trim();
                s.parse::<SocketAddr>()
                    .or_else(|_| format!("{s}:53").parse())
                    .with_context(|| format!("[dns].nameservers: invalid address {s:?}"))
            })
            .collect::<Result<Vec<_>>>()?;

        let mut system_apps = Vec::new();
        for app in file.apps {
            lacho_core::app_id::validate_app_id_shape(&app.id)
                .map_err(|e| anyhow::anyhow!("[[apps]] {:?}: {e}", app.id))?;
            system_apps.push(SystemApp {
                name: app.name.unwrap_or_else(|| app.id.clone()),
                hosts: app
                    .hosts
                    .into_iter()
                    .map(|h| h.trim().to_ascii_lowercase())
                    .filter(|h| !h.is_empty())
                    .collect(),
                source: app.source.as_ref().map(|p| {
                    let p = at(p);
                    p.canonicalize().unwrap_or(p)
                }),
                app_id: app.id,
            });
        }

        let core = Config {
            max_upload_bytes: parse_byte_size(&file.max_upload).context("max_upload")? as usize,
            sources: SourceRegistry::from_config(&file.sources, base)?,
            public_base,
            public_url_scheme: file.public_url_scheme.trim().to_string(),
            public_port: file.public_port,
            dns_nameservers,
            tls_mode,
            acme,
            acme_dns_listen,
            platform_key: file.platform_key.trim().to_string(),
            org_creation: org_creation(&file.org_creation)?,
            github_app: file.github_app,
            mail: file.mail.as_ref().map(lacho_core::mail::Mailer::new).transpose().context("[mail]")?,
            cdn: file.cdn,
            backup: file.backup.map(|b| backup_store(b, &at)).transpose()?,
            system_apps,
            data_dir: data_dir.clone(),
        };

        let egress = &file.runtime.egress;
        let mut static_hosts: Vec<String> = ALWAYS_BLOCKED.iter().map(|s| s.to_string()).collect();
        static_hosts.extend(egress.blocked_hosts.iter().cloned());
        static_hosts.extend(
            egress
                .additional_block
                .split(|c: char| c == ',' || c.is_whitespace())
                .filter(|s| !s.is_empty())
                .map(str::to_string),
        );
        static_hosts.push(core.public_base.clone());
        let runtime = RuntimeConfig {
            data_root: data_dir.join("apps"),
            max_instances: file.runtime.max_instances.unwrap_or(lacho_runtime::DEFAULT_MAX_INSTANCES),
            warm_max: file.runtime.warm_max.unwrap_or(2_000),
            host_memory_bytes: file
                .runtime
                .memory
                .as_deref()
                .map(parse_byte_size)
                .transpose()
                .context("[runtime].memory")?,
            defaults: file.defaults.resolve().context("[defaults]")?,
            egress: EgressConfig {
                blocklist: EgressBlocklistConfig {
                    config_base: base.to_path_buf(),
                    static_hosts,
                    files: egress.blocklist_files.iter().map(|p| at(p)).collect(),
                    urls: egress.blocklist_urls.clone(),
                    refresh_ms: parse_duration_ms(
                        egress.blocklist_refresh.as_deref().unwrap_or("6h"),
                    )
                    .context("[runtime.egress].blocklist_refresh")?,
                },
                allow: egress.allow.clone(),
            },
            addon_wasm: file
                .addons
                .into_iter()
                .filter(|(kind, path)| !kind.trim().is_empty() && !path.as_os_str().is_empty())
                .map(|(kind, path)| (kind, at(&path)))
                .collect(),
            module_cache: Some(data_dir.join("cache").join("modules")),
        };

        let listen = Listen {
            api: addr("[listen].api", &file.listen.api)?,
            http: addr("[listen].http", &file.listen.http)?,
            https: addr("[listen].https", &file.listen.https)?,
            redirect_https: file.listen.redirect_https,
        };
        let b = &file.builder;
        let rust = if b.rust {
            let mut cfg = lacho_builder::RustConfig::default();
            if let Some(c) = &b.cargo {
                cfg.cargo = if c.components().count() > 1 {
                    at(c)
                } else {
                    c.clone()
                };
            }
            if b.sdk.is_some() {
                tracing::warn!("[builder] sdk is no longer used (Rust apps need no SDK); remove it");
            }
            if let Some(dir) = &b.wasi_sysroot {
                cfg.wasi_sysroot = Some(at(dir));
            }
            if let Some(dir) = &b.llvm_bin {
                cfg.llvm_bin = Some(at(dir));
            }
            if let Some(t) = &b.rust_timeout {
                cfg.timeout = std::time::Duration::from_millis(
                    parse_duration_ms(t).context("[builder].rust_timeout")?,
                );
            }
            Some(cfg)
        } else {
            None
        };
        let go = if b.go {
            let mut cfg = lacho_go::GoConfig::default();
            if let Some(bin) = &b.go_bin {
                cfg.go = if bin.components().count() > 1 {
                    at(bin)
                } else {
                    bin.clone()
                };
            }
            if let Some(t) = &b.go_timeout {
                cfg.timeout = std::time::Duration::from_millis(
                    parse_duration_ms(t).context("[builder].go_timeout")?,
                );
            }
            Some(cfg)
        } else {
            None
        };
        let builder = Builder {
            cache: data_dir.join("cache").join("builder"),
            rust,
            go,
        };
        Ok(Self {
            path: PathBuf::new(),
            core,
            runtime,
            listen,
            builder,
            extensions: file.extensions.iter().map(|p| at(p)).collect(),
        })
    }

    /// The configured platform key, or the one generated on first start.
    pub fn ensure_platform_key(&mut self) -> Result<Option<String>> {
        if !self.core.platform_key.is_empty() {
            return Ok(None);
        }
        let path = self.core.data_dir.join("platform.key");
        if let Ok(key) = fs::read_to_string(&path) {
            self.core.platform_key = key.trim().to_string();
            return Ok(None);
        }
        fs::create_dir_all(&self.core.data_dir)?;
        let key = format!("lacho_plat_{}", hex::encode(rand::random::<[u8; 24]>()));
        write_private(&path, &key)?;
        self.core.platform_key = key.clone();
        Ok(Some(key))
    }
}

fn backup_store(
    file: BackupFile,
    at: impl Fn(&Path) -> PathBuf,
) -> Result<lacho_core::s3::BackupStore> {
    use lacho_core::s3::BackupStore;
    match (file.dir, file.s3) {
        (Some(dir), None) => Ok(BackupStore::Dir(at(&dir))),
        (None, Some(s3)) => {
            s3.check()?;
            Ok(BackupStore::S3(s3))
        }
        (Some(_), Some(_)) => bail!("[backup] sets dir and s3; pick one"),
        (None, None) => bail!("[backup] needs dir or s3"),
    }
}

pub fn write_private(path: &Path, contents: &str) -> Result<()> {
    use std::io::Write;
    let mut opts = fs::OpenOptions::new();
    opts.write(true).create(true).truncate(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut opts, 0o600);
    let mut f = opts
        .open(path)
        .with_context(|| format!("write {}", path.display()))?;
    f.write_all(contents.as_bytes())?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_file_gets_working_defaults() {
        let s = Settings::parse("", Path::new("/srv/lacho")).unwrap();
        assert_eq!(s.core.data_dir, Path::new("/srv/lacho/data"));
        assert_eq!(s.runtime.data_root, Path::new("/srv/lacho/data/apps"));
        assert_eq!(s.core.public_base, "localhost");
        assert_eq!(s.core.org_creation, "open");
        assert_eq!(s.core.tls_mode, "self_signed");
        assert!(s.core.backup_dir().is_none());
        assert_eq!(s.listen.api, Some("127.0.0.1:3001".parse().unwrap()));
        assert!(s.listen.http.is_none());
        assert!(s
            .runtime
            .egress
            .blocklist
            .static_hosts
            .iter()
            .any(|h| h == "169.254.169.254"));
    }

    #[test]
    fn full_file_parses() {
        let text = r#"
data_dir = "/var/lib/lacho"
public_base = "Lacho.Dev"
platform_key = "plat"
org_creation = "invite"
max_upload = "64mb"

[listen]
http = "0.0.0.0:80"
https = "0.0.0.0:443"
redirect_https = true

[dns]
nameservers = ["1.1.1.1"]

[tls]
mode = "acme"
[tls.acme]
email = "ops@example.com"
agree_tos = true
[tls.acme.dns]
listen = "0.0.0.0:53"

[addons]
sqlite = "addons/lacho-sqlite.wasm"

[runtime]
memory = "8gb"
[runtime.egress]
additional_block = "a.test, b.test"

[builder]
rust = true
go = false

[defaults.http]
request_size = "4mb"

[backup]
dir = "/var/backups/lacho"

[[apps]]
id = "dashboard"
name = "Dashboard"
hosts = ["lacho.dev"]
source = "dashboard"
"#;
        let s = Settings::parse(text, Path::new("/etc/lacho")).unwrap();
        assert_eq!(s.core.public_base, "lacho.dev");
        assert_eq!(s.core.org_creation, "invite");
        assert_eq!(s.core.max_upload_bytes, 64 << 20);
        assert_eq!(
            s.core.dns_nameservers,
            vec!["1.1.1.1:53".parse::<SocketAddr>().unwrap()]
        );
        assert!(s.core.acme.is_some());
        assert_eq!(s.core.acme_dns_listen, Some("0.0.0.0:53".parse().unwrap()));
        assert_eq!(
            s.runtime.addon_wasm["sqlite"],
            Path::new("/etc/lacho/addons/lacho-sqlite.wasm")
        );
        assert_eq!(s.runtime.host_memory_bytes, Some(8 << 30));
        let blocked = &s.runtime.egress.blocklist.static_hosts;
        assert!(blocked.iter().any(|h| h == "b.test") && blocked.iter().any(|h| h == "lacho.dev"));
        assert_eq!(s.core.system_apps[0].hosts, vec!["lacho.dev"]);
        assert_eq!(
            s.core.system_apps[0].source.as_deref(),
            Some(Path::new("/etc/lacho/dashboard"))
        );
        assert!(s.listen.redirect_https);
        assert!(s.builder.rust.is_some());
        assert!(s.builder.go.is_none());
        assert_eq!(s.core.backup_dir(), Some(Path::new("/var/backups/lacho")));
    }

    #[test]
    fn unknown_keys_and_bad_modes_fail() {
        assert!(Settings::parse("nope = 1", Path::new("/")).is_err());
        assert!(Settings::parse("[tls]\nmode = \"magic\"", Path::new("/")).is_err());
        assert!(
            Settings::parse("[tls]\nmode = \"acme\"", Path::new("/")).is_err(),
            "acme needs an email"
        );
        assert!(Settings::parse("org_creation = \"anyone\"", Path::new("/")).is_err());
        assert!(Settings::parse("[backup]\n", Path::new("/")).is_err());
        assert!(Settings::parse(
            "[backup]\ndir = \"/tmp/b\"\n[backup.s3]\nendpoint = \"https://s3.example.com\"\nbucket = \"b\"\naccess_key = \"a\"\nsecret_key = \"s\"\n",
            Path::new("/")
        )
        .is_err());
    }

    #[test]
    fn s3_backup_parses() {
        let text = r#"
[backup.s3]
endpoint = "https://s3.example.com"
bucket = "lacho"
access_key = "key"
secret_key = "secret"
prefix = "prod"
"#;
        let s = Settings::parse(text, Path::new("/etc/lacho")).unwrap();
        assert!(s.core.backup_dir().is_none());
        assert_eq!(s.core.backup_location().as_deref(), Some("s3://lacho/prod"));
    }

    #[test]
    fn platform_key_is_generated_once() {
        let dir = tempfile::tempdir().unwrap();
        let text = format!("data_dir = {:?}", dir.path().display().to_string());
        let mut s = Settings::parse(&text, dir.path()).unwrap();
        let key = s.ensure_platform_key().unwrap().expect("generated");
        let mut again = Settings::parse(&text, dir.path()).unwrap();
        assert_eq!(again.ensure_platform_key().unwrap(), None);
        assert_eq!(again.core.platform_key, key);
    }
}
