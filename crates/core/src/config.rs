use std::net::SocketAddr;
use std::path::PathBuf;

/// Control-plane settings, built by the binary from `lacho.toml`.
#[derive(Clone)]
pub struct Config {
    /// `{data_dir}/lacho.db`, `{data_dir}/artifacts/`, `{data_dir}/tls/`.
    pub data_dir: PathBuf,
    pub max_upload_bytes: usize,
    pub sources: crate::source::SourceRegistry,
    pub public_base: String,
    pub public_url_scheme: String,
    /// Port in public URLs when the edge is not on 80/443.
    pub public_port: Option<u16>,
    /// CNAME resolvers. Empty = Hickory default (public DNS).
    pub dns_nameservers: Vec<SocketAddr>,
    /// Certificate issuer: `self_signed` or `acme`.
    pub tls_mode: String,
    pub acme: Option<crate::certs::AcmeConfig>,
    /// UDP bind for the ACME DNS-01 TXT zone (`acme.{public_base}`). None = DNS-01 off.
    pub acme_dns_listen: Option<SocketAddr>,
    /// Operator Bearer. Not an org token and not stored in the database.
    pub platform_key: String,
    /// Who may create organizations: `open`, `invite`, or `admin`.
    /// `open` lets any signed-in user create one. The other two leave that to the platform key.
    pub org_creation: String,
    pub github_app: crate::github_app::GithubAppConfig,
    /// Outgoing mail (`[mail]`). Unset: sign-in links are not mailed.
    pub mail: Option<crate::mail::Mailer>,
    /// Hashed static assets are uploaded here at deploy time.
    pub cdn: Option<crate::cdn::CdnConfig>,
    /// Where addon and platform backups are written. Unset means backup is off.
    pub backup: Option<crate::s3::BackupStore>,
    /// Apps declared in `lacho.toml` (the dashboard). Protected from deletion.
    pub system_apps: Vec<SystemApp>,
}

#[derive(Clone, Debug)]
pub struct SystemApp {
    pub app_id: String,
    pub name: String,
    /// Extra hostnames routed to this app besides `{app_id}.{public_base}`.
    pub hosts: Vec<String>,
    /// Project directory deployed on first start when the app has no release.
    pub source: Option<PathBuf>,
}

impl Config {
    pub fn database_path(&self) -> PathBuf {
        self.data_dir.join("lacho.db")
    }

    pub fn database_url(&self) -> String {
        format!("sqlite:{}", self.database_path().display())
    }

    pub fn tls_dir(&self) -> PathBuf {
        self.data_dir.join("tls")
    }

    /// Local folder, when that is the backup destination.
    pub fn backup_dir(&self) -> Option<&std::path::Path> {
        match &self.backup {
            Some(crate::s3::BackupStore::Dir(path)) => Some(path),
            _ => None,
        }
    }

    /// Folder path or `s3://bucket/prefix`. Empty when backup is off.
    pub fn backup_location(&self) -> Option<String> {
        self.backup.as_ref().map(crate::s3::BackupStore::location)
    }

    /// Signed-in users may `POST /v1/orgs` and get a personal org on signup.
    pub fn users_may_create_orgs(&self) -> bool {
        self.org_creation == "open"
    }

    /// This server answers only on this machine or a test domain
    /// (`localhost`, `*.localhost`, `*.test`, a loopback address): no one
    /// else can reach it.
    pub fn is_local(&self) -> bool {
        let base = self.public_base.trim().trim_end_matches('.').to_ascii_lowercase();
        base == "localhost"
            || base.ends_with(".localhost")
            || base.ends_with(".test")
            || base.parse::<std::net::IpAddr>().is_ok_and(|ip| ip.is_loopback())
    }

    pub fn is_system_app(&self, app_id: &str) -> bool {
        self.system_apps.iter().any(|a| a.app_id == app_id)
    }

    pub fn public_host_for_app(&self, app_id: &str) -> String {
        format!("{app_id}.{}", self.public_base)
    }

    pub fn public_url_for_app(&self, app_id: &str) -> String {
        self.public_url_from_host(None, app_id)
    }

    /// Where people sign in: the first system app's first host.
    pub fn dashboard_url(&self) -> Option<String> {
        let app = self.system_apps.first()?;
        Some(self.public_url_from_host(app.hosts.first().map(String::as_str), &app.app_id))
    }

    pub fn public_url_from_host(&self, public_host: Option<&str>, app_id: &str) -> String {
        let host = public_host
            .filter(|host| !host.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| self.public_host_for_app(app_id));
        match self.public_port {
            Some(port) => format!("{}://{host}:{port}/", self.public_url_scheme),
            None => format!("{}://{host}/", self.public_url_scheme),
        }
    }
}
