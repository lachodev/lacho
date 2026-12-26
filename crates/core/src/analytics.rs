//! Built-in web analytics.
//!
//! An app with analytics on gets `<script defer src="/_lacho/a.js">` in its
//! HTML. The script posts page views and custom events to `/_lacho/e` on the
//! app's own host. The edge hands each event to [`Analytics::record`], which
//! queues it for one writer task.
//!
//! No cookies, nothing stored in the browser, and no IP address kept. A
//! visitor is `hash(daily salt, app, ip, user agent)`; the salt changes every
//! UTC day and old salts are deleted, so a visitor cannot be followed from
//! one day to the next. A visit (session) ends after 30 idle minutes.
//!
//! Data lives in `{data_dir}/analytics.db`, apart from the platform database.
//! Countries need a MaxMind-format country database (for example DB-IP's free
//! "IP to Country Lite") at `{data_dir}/geoip/*.mmdb`.

use std::collections::HashMap;
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, RwLock};

use rand::RngCore;
use serde::Serialize;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use sqlx::sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePoolOptions};
use sqlx::SqlitePool;
use tokio::sync::mpsc;

/// The tracker the edge serves at `/_lacho/a.js`.
pub const SCRIPT: &str = include_str!("analytics.js");
/// Tag added to HTML pages of apps with analytics on.
pub const TAG: &str = "<script defer src=\"/_lacho/a.js\"></script>";
pub const SCRIPT_PATH: &str = "/_lacho/a.js";
pub const EVENT_PATH: &str = "/_lacho/e";
/// Largest event body the edge reads.
pub const MAX_EVENT_BYTES: usize = 8 * 1024;

const SESSION_IDLE_SECS: i64 = 30 * 60;
const QUEUE: usize = 10_000;
const MAX_PATH: usize = 512;
const MAX_NAME: usize = 120;
const MAX_PROPS: usize = 2048;

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS sessions (
    id INTEGER PRIMARY KEY,
    app_id TEXT NOT NULL,
    visitor INTEGER NOT NULL,
    start_ts INTEGER NOT NULL,
    end_ts INTEGER NOT NULL,
    pageviews INTEGER NOT NULL DEFAULT 0,
    events INTEGER NOT NULL DEFAULT 0,
    entry_path TEXT,
    exit_path TEXT,
    source TEXT,
    referrer TEXT,
    utm_medium TEXT,
    utm_campaign TEXT,
    country TEXT,
    device TEXT,
    browser TEXT,
    os TEXT,
    browser_version TEXT,
    os_version TEXT
);
CREATE INDEX IF NOT EXISTS sessions_app_start ON sessions(app_id, start_ts);
CREATE INDEX IF NOT EXISTS sessions_visitor ON sessions(app_id, visitor, end_ts);
CREATE TABLE IF NOT EXISTS events (
    app_id TEXT NOT NULL,
    ts INTEGER NOT NULL,
    session_id INTEGER NOT NULL,
    visitor INTEGER NOT NULL,
    name TEXT NOT NULL,
    path TEXT NOT NULL,
    props TEXT
);
CREATE INDEX IF NOT EXISTS events_app_ts ON events(app_id, ts);
CREATE INDEX IF NOT EXISTS events_session ON events(session_id);
CREATE TABLE IF NOT EXISTS salts (
    day INTEGER PRIMARY KEY,
    salt BLOB NOT NULL
);
";

/// One event as the edge saw it.
#[derive(Clone, Debug)]
pub struct Hit {
    pub app_id: String,
    /// The request's host, to tell internal referrers apart.
    pub host: String,
    pub ip: Option<IpAddr>,
    pub user_agent: String,
    /// The JSON the script posted.
    pub body: Vec<u8>,
    pub ts: i64,
}

/// What a hit becomes once parsed.
#[derive(Clone, Debug, PartialEq)]
struct Event {
    app_id: String,
    ts: i64,
    visitor: i64,
    kind: Kind,
    path: String,
    source: Option<String>,
    referrer: Option<String>,
    utm_medium: Option<String>,
    utm_campaign: Option<String>,
    country: Option<String>,
    device: Option<String>,
    browser: Option<String>,
    os: Option<String>,
    browser_version: Option<String>,
    os_version: Option<String>,
}

#[derive(Clone, Debug, PartialEq)]
enum Kind {
    Pageview,
    /// The tab was hidden: extends the visit, records nothing.
    Leave,
    Custom { name: String, props: Option<String> },
}

#[derive(Clone)]
pub struct Analytics {
    pool: SqlitePool,
    tx: mpsc::Sender<Hit>,
    inner: Arc<Inner>,
}

struct Inner {
    geo: RwLock<Option<Arc<Geo>>>,
    geo_dir: PathBuf,
    salt: Mutex<Option<(i64, [u8; 32])>>,
}

/// The country database in use.
struct Geo {
    reader: maxminddb::Reader<Vec<u8>>,
    file: String,
}

/// The file the Host switch downloads. Other `.mmdb` files in the folder are
/// used when it is absent.
pub const GEOIP_FILE: &str = "dbip-country-lite.mmdb";
const GEOIP_URL: &str = "https://download.db-ip.com/free/dbip-country-lite";
const GEOIP_MAX_BYTES: usize = 128 << 20;
/// Refresh the downloaded file once it is this old (DB-IP publishes monthly).
const GEOIP_REFRESH_SECS: u64 = 32 * 86_400;

/// What the Host page shows about country lookup.
#[derive(Serialize, Debug, PartialEq)]
pub struct GeoStatus {
    /// The downloaded DB-IP file is installed.
    pub enabled: bool,
    /// File in use, if any (it may be one the operator placed by hand).
    pub file: Option<String>,
    pub database: Option<String>,
    /// When the database was built, in seconds since 1970.
    pub built: Option<u64>,
}

impl Analytics {
    /// Open (or create) `{data_dir}/analytics.db` and start the writer.
    pub async fn open(data_dir: &Path) -> anyhow::Result<Self> {
        std::fs::create_dir_all(data_dir)?;
        let opts = SqliteConnectOptions::new()
            .filename(data_dir.join("analytics.db"))
            .create_if_missing(true)
            .journal_mode(SqliteJournalMode::Wal)
            .busy_timeout(std::time::Duration::from_secs(5));
        let pool = SqlitePoolOptions::new()
            .max_connections(4)
            .connect_with(opts)
            .await?;
        sqlx::raw_sql(SCHEMA).execute(&pool).await?;
        // Columns added after the first release.
        for col in ["browser_version", "os_version"] {
            let (n,): (i64,) = sqlx::query_as(
                "SELECT COUNT(*) FROM pragma_table_info('sessions') WHERE name = ?",
            )
            .bind(col)
            .fetch_one(&pool)
            .await?;
            if n == 0 {
                sqlx::raw_sql(&format!("ALTER TABLE sessions ADD COLUMN {col} TEXT"))
                    .execute(&pool)
                    .await?;
            }
        }
        let geo_dir = data_dir.join("geoip");
        let geo = find_geoip(&geo_dir);
        if geo.is_none() {
            tracing::info!(
                "analytics: no country database at {}/*.mmdb; countries are left out",
                geo_dir.display()
            );
        }
        let (tx, rx) = mpsc::channel(QUEUE);
        let this = Analytics {
            pool,
            tx,
            inner: Arc::new(Inner {
                geo: RwLock::new(geo.map(Arc::new)),
                geo_dir,
                salt: Mutex::new(None),
            }),
        };
        tokio::spawn(this.clone().writer(rx));
        tokio::spawn(this.clone().refresh_geoip());
        Ok(this)
    }

    pub fn has_countries(&self) -> bool {
        self.geo().is_some()
    }

    fn geo(&self) -> Option<Arc<Geo>> {
        self.inner.geo.read().unwrap().clone()
    }

    pub fn geoip_status(&self) -> GeoStatus {
        let geo = self.geo();
        GeoStatus {
            enabled: self.inner.geo_dir.join(GEOIP_FILE).is_file(),
            file: geo.as_ref().map(|g| g.file.clone()),
            database: geo.as_ref().map(|g| g.reader.metadata.database_type.clone()),
            built: geo.as_ref().map(|g| g.reader.metadata.build_epoch),
        }
    }

    /// Download DB-IP's free country database (CC BY 4.0) and use it.
    /// Tries this month's edition, then last month's.
    pub async fn geoip_download(&self) -> anyhow::Result<GeoStatus> {
        let client = reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs(120))
            .build()?;
        let now = chrono::Utc::now().date_naive();
        let last = now - chrono::Months::new(1);
        let mut errors = Vec::new();
        for month in [now.format("%Y-%m").to_string(), last.format("%Y-%m").to_string()] {
            let url = format!("{GEOIP_URL}-{month}.mmdb.gz");
            match fetch(&client, &url).await {
                Ok(gz) => {
                    self.geoip_install(&gz)?;
                    tracing::info!("analytics: country database {month} from DB-IP installed");
                    return Ok(self.geoip_status());
                }
                Err(e) => errors.push(format!("{url}: {e}")),
            }
        }
        anyhow::bail!("could not download the country database: {}", errors.join("; "))
    }

    /// Check and install a gzipped country database as [`GEOIP_FILE`].
    pub fn geoip_install(&self, gz: &[u8]) -> anyhow::Result<()> {
        use std::io::Read;
        let mut bytes = Vec::new();
        flate2::read::GzDecoder::new(gz)
            .take(GEOIP_MAX_BYTES as u64 + 1)
            .read_to_end(&mut bytes)
            .map_err(|e| anyhow::anyhow!("not a gzip file: {e}"))?;
        anyhow::ensure!(bytes.len() <= GEOIP_MAX_BYTES, "country database is too large");
        let reader = maxminddb::Reader::from_source(bytes.clone())
            .map_err(|e| anyhow::anyhow!("not a country database: {e}"))?;
        let kind = &reader.metadata.database_type;
        anyhow::ensure!(
            kind.to_ascii_lowercase().contains("country"),
            "expected a country database, got {kind}"
        );
        std::fs::create_dir_all(&self.inner.geo_dir)?;
        let tmp = self.inner.geo_dir.join(format!("{GEOIP_FILE}.tmp"));
        std::fs::write(&tmp, &bytes)?;
        std::fs::rename(&tmp, self.inner.geo_dir.join(GEOIP_FILE))?;
        *self.inner.geo.write().unwrap() = Some(Arc::new(Geo {
            reader,
            file: GEOIP_FILE.to_string(),
        }));
        Ok(())
    }

    /// Delete the downloaded database. A file placed by hand still applies.
    pub fn geoip_remove(&self) -> anyhow::Result<GeoStatus> {
        match std::fs::remove_file(self.inner.geo_dir.join(GEOIP_FILE)) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
        *self.inner.geo.write().unwrap() = find_geoip(&self.inner.geo_dir).map(Arc::new);
        Ok(self.geoip_status())
    }

    /// Once a day: while the downloaded database is installed and a month
    /// old, fetch the new edition.
    async fn refresh_geoip(self) {
        loop {
            tokio::time::sleep(std::time::Duration::from_secs(3600)).await;
            let path = self.inner.geo_dir.join(GEOIP_FILE);
            let age = std::fs::metadata(&path)
                .and_then(|m| m.modified())
                .ok()
                .and_then(|t| t.elapsed().ok());
            if age.is_some_and(|a| a.as_secs() >= GEOIP_REFRESH_SECS) {
                if let Err(e) = self.geoip_download().await {
                    tracing::warn!("analytics: {e}");
                }
            }
            tokio::time::sleep(std::time::Duration::from_secs(23 * 3600)).await;
        }
    }

    /// Queue one hit. Drops it when the queue is full; analytics never slows
    /// a page down.
    pub fn record(&self, hit: Hit) {
        let _ = self.tx.try_send(hit);
    }

    /// Drop every event and visit of an app (when the app is deleted).
    pub async fn forget_app(&self, app_id: &str) -> anyhow::Result<()> {
        sqlx::query("DELETE FROM events WHERE app_id = ?")
            .bind(app_id)
            .execute(&self.pool)
            .await?;
        sqlx::query("DELETE FROM sessions WHERE app_id = ?")
            .bind(app_id)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    async fn writer(self, mut rx: mpsc::Receiver<Hit>) {
        let mut open: HashMap<(String, i64), (i64, i64)> = HashMap::new();
        let mut batch = Vec::new();
        loop {
            let Some(first) = rx.recv().await else { return };
            batch.push(first);
            while batch.len() < 500 {
                match rx.try_recv() {
                    Ok(h) => batch.push(h),
                    Err(_) => break,
                }
            }
            let mut events = Vec::with_capacity(batch.len());
            for hit in batch.drain(..) {
                match self.parse(&hit).await {
                    Ok(Some(e)) => events.push(e),
                    Ok(None) => {}
                    Err(e) => tracing::debug!("analytics: salt: {e}"),
                }
            }
            if let Err(e) = self.write(&mut open, events).await {
                tracing::warn!("analytics: write failed: {e}");
            }
            if open.len() > 50_000 {
                let now = chrono::Utc::now().timestamp();
                open.retain(|_, (_, last)| now - *last < SESSION_IDLE_SECS);
            }
        }
    }

    async fn parse(&self, hit: &Hit) -> anyhow::Result<Option<Event>> {
        if is_bot(&hit.user_agent) {
            return Ok(None);
        }
        let Ok(body) = serde_json::from_slice::<Value>(&hit.body) else {
            return Ok(None);
        };
        let Some(raw) = parse_body(&body, &hit.host) else {
            return Ok(None);
        };
        let salt = self.salt(hit.ts).await?;
        let ip = hit.ip.map(|i| i.to_string()).unwrap_or_default();
        let visitor = visitor_id(&salt, &hit.app_id, &ip, &hit.user_agent);
        let agent = user_agent(&hit.user_agent, raw.platform_version.as_deref());
        let country = hit.ip.and_then(|ip| self.country(ip));
        Ok(Some(Event {
            app_id: hit.app_id.clone(),
            ts: hit.ts,
            visitor,
            kind: raw.kind,
            path: raw.path,
            source: raw.source,
            referrer: raw.referrer,
            utm_medium: raw.utm_medium,
            utm_campaign: raw.utm_campaign,
            country,
            device: raw.width.map(|w| device(w).to_string()),
            browser: agent.browser,
            os: agent.os,
            browser_version: agent.browser_version,
            os_version: agent.os_version,
        }))
    }

    fn country(&self, ip: IpAddr) -> Option<String> {
        let geo = self.geo()?;
        let found = geo.reader.lookup(ip).ok()?;
        let c: maxminddb::geoip2::Country = found.decode().ok()??;
        c.country.iso_code.map(str::to_string)
    }

    /// Today's salt; made and stored on first use, older ones deleted.
    async fn salt(&self, ts: i64) -> anyhow::Result<[u8; 32]> {
        let day = ts.div_euclid(86_400);
        if let Some((d, s)) = *self.inner.salt.lock().unwrap() {
            if d == day {
                return Ok(s);
            }
        }
        let stored: Option<(Vec<u8>,)> = sqlx::query_as("SELECT salt FROM salts WHERE day = ?")
            .bind(day)
            .fetch_optional(&self.pool)
            .await?;
        let salt = match stored {
            Some((b,)) if b.len() == 32 => {
                let mut s = [0u8; 32];
                s.copy_from_slice(&b);
                s
            }
            _ => {
                let mut s = [0u8; 32];
                rand::thread_rng().fill_bytes(&mut s);
                sqlx::query("INSERT OR REPLACE INTO salts (day, salt) VALUES (?, ?)")
                    .bind(day)
                    .bind(s.to_vec())
                    .execute(&self.pool)
                    .await?;
                s
            }
        };
        sqlx::query("DELETE FROM salts WHERE day < ?")
            .bind(day)
            .execute(&self.pool)
            .await?;
        *self.inner.salt.lock().unwrap() = Some((day, salt));
        Ok(salt)
    }

    async fn write(
        &self,
        open: &mut HashMap<(String, i64), (i64, i64)>,
        events: Vec<Event>,
    ) -> anyhow::Result<()> {
        if events.is_empty() {
            return Ok(());
        }
        let mut tx = self.pool.begin().await?;
        for e in events {
            let key = (e.app_id.clone(), e.visitor);
            let mut session = open
                .get(&key)
                .copied()
                .filter(|(_, last)| e.ts - *last < SESSION_IDLE_SECS)
                .map(|(id, _)| id);
            if session.is_none() {
                let row: Option<(i64,)> = sqlx::query_as(
                    "SELECT id FROM sessions WHERE app_id = ? AND visitor = ? AND end_ts > ? \
                     ORDER BY end_ts DESC LIMIT 1",
                )
                .bind(&e.app_id)
                .bind(e.visitor)
                .bind(e.ts - SESSION_IDLE_SECS)
                .fetch_optional(&mut *tx)
                .await?;
                session = row.map(|r| r.0);
            }
            // The visit may be gone (the app's data was deleted): then start a new one.
            let mut extended = None;
            if let Some(id) = session {
                let done = match &e.kind {
                    Kind::Pageview => sqlx::query(
                        "UPDATE sessions SET end_ts = MAX(end_ts, ?), pageviews = pageviews + 1, \
                         exit_path = ? WHERE id = ?",
                    )
                    .bind(e.ts)
                    .bind(&e.path)
                    .bind(id),
                    Kind::Leave => sqlx::query("UPDATE sessions SET end_ts = MAX(end_ts, ?) WHERE id = ?")
                        .bind(e.ts)
                        .bind(id),
                    Kind::Custom { .. } => sqlx::query(
                        "UPDATE sessions SET end_ts = MAX(end_ts, ?), events = events + 1 WHERE id = ?",
                    )
                    .bind(e.ts)
                    .bind(id),
                }
                .execute(&mut *tx)
                .await?;
                if done.rows_affected() > 0 {
                    extended = Some(id);
                }
            }
            let id = match extended {
                Some(id) => id,
                None => {
                    // A hidden tab with no visit to extend says nothing.
                    if e.kind == Kind::Leave {
                        continue;
                    }
                    let id = (rand::thread_rng().next_u64() >> 1) as i64;
                    let (pageviews, custom) = match e.kind {
                        Kind::Pageview => (1, 0),
                        _ => (0, 1),
                    };
                    sqlx::query(
                        "INSERT INTO sessions (id, app_id, visitor, start_ts, end_ts, pageviews, events, \
                         entry_path, exit_path, source, referrer, utm_medium, utm_campaign, country, device, browser, os, \
                         browser_version, os_version) \
                         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
                    )
                    .bind(id)
                    .bind(&e.app_id)
                    .bind(e.visitor)
                    .bind(e.ts)
                    .bind(e.ts)
                    .bind(pageviews)
                    .bind(custom)
                    .bind(&e.path)
                    .bind(&e.path)
                    .bind(&e.source)
                    .bind(&e.referrer)
                    .bind(&e.utm_medium)
                    .bind(&e.utm_campaign)
                    .bind(&e.country)
                    .bind(&e.device)
                    .bind(&e.browser)
                    .bind(&e.os)
                    .bind(&e.browser_version)
                    .bind(&e.os_version)
                    .execute(&mut *tx)
                    .await?;
                    id
                }
            };
            open.insert(key, (id, e.ts));
            let (name, props) = match &e.kind {
                Kind::Pageview => ("pageview".to_string(), None),
                Kind::Leave => continue,
                Kind::Custom { name, props } => (name.clone(), props.clone()),
            };
            sqlx::query(
                "INSERT INTO events (app_id, ts, session_id, visitor, name, path, props) \
                 VALUES (?, ?, ?, ?, ?, ?, ?)",
            )
            .bind(&e.app_id)
            .bind(e.ts)
            .bind(id)
            .bind(e.visitor)
            .bind(name)
            .bind(&e.path)
            .bind(props)
            .execute(&mut *tx)
            .await?;
        }
        tx.commit().await?;
        Ok(())
    }

    /// Wait until everything queued so far is written. Tests only.
    pub async fn flush(&self) {
        for _ in 0..200 {
            if self.tx.capacity() == self.tx.max_capacity() {
                // The writer may still hold the last batch.
                tokio::time::sleep(std::time::Duration::from_millis(30)).await;
                if self.tx.capacity() == self.tx.max_capacity() {
                    return;
                }
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    }
}

async fn fetch(client: &reqwest::Client, url: &str) -> anyhow::Result<Vec<u8>> {
    let res = client.get(url).send().await?.error_for_status()?;
    anyhow::ensure!(
        res.content_length().unwrap_or(0) <= GEOIP_MAX_BYTES as u64,
        "file is too large"
    );
    Ok(res.bytes().await?.to_vec())
}

/// The downloaded file first, then any other `.mmdb` in name order.
fn find_geoip(dir: &Path) -> Option<Geo> {
    let mut paths: Vec<_> = std::fs::read_dir(dir)
        .ok()?
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.extension().is_some_and(|x| x == "mmdb"))
        .collect();
    paths.sort_by_key(|p| (p.file_name() != Some(GEOIP_FILE.as_ref()), p.clone()));
    for p in paths {
        match maxminddb::Reader::open_readfile(&p) {
            Ok(reader) => {
                tracing::info!("analytics: countries from {}", p.display());
                let file = p.file_name().unwrap_or_default().to_string_lossy().into_owned();
                return Some(Geo { reader, file });
            }
            Err(e) => tracing::warn!("analytics: cannot read {}: {e}", p.display()),
        }
    }
    None
}

// ----------------------------------------------------------------------
// Parsing
// ----------------------------------------------------------------------

#[derive(Debug, PartialEq)]
struct Raw {
    kind: Kind,
    path: String,
    source: Option<String>,
    referrer: Option<String>,
    utm_medium: Option<String>,
    utm_campaign: Option<String>,
    width: Option<u32>,
    /// `navigator.userAgentData` platformVersion, where the browser has it.
    platform_version: Option<String>,
}

/// `{"n": "pageview" | "leave" | <name>, "u": href, "r": referrer, "w": width,
/// "p": props, "pv": platform version}`
fn parse_body(body: &Value, host: &str) -> Option<Raw> {
    let name = body.get("n")?.as_str()?.trim();
    let url = body.get("u")?.as_str()?;
    let (path, query) = split_url(url);
    let kind = match name {
        "" => return None,
        "pageview" => Kind::Pageview,
        "leave" => Kind::Leave,
        other => Kind::Custom {
            name: truncate(other, MAX_NAME),
            props: body
                .get("p")
                .filter(|p| p.is_object())
                .map(|p| p.to_string())
                .filter(|p| p.len() <= MAX_PROPS),
        },
    };
    let param = |k: &str| {
        query
            .split('&')
            .filter_map(|kv| kv.split_once('='))
            .find(|(key, _)| *key == k)
            .map(|(_, v)| decode(v))
            .filter(|v| !v.is_empty())
            .map(|v| truncate(&v, 120))
    };
    let referrer = body
        .get("r")
        .and_then(Value::as_str)
        .and_then(referrer_host)
        .filter(|r| !same_site(r, host));
    let source = param("utm_source")
        .or_else(|| param("ref"))
        .or_else(|| referrer.as_deref().map(source_name));
    Some(Raw {
        kind,
        path,
        source,
        referrer,
        utm_medium: param("utm_medium"),
        utm_campaign: param("utm_campaign"),
        width: body
            .get("w")
            .and_then(Value::as_u64)
            .map(|w| w.min(100_000) as u32),
        platform_version: body
            .get("pv")
            .and_then(Value::as_str)
            .filter(|v| !v.is_empty() && v.len() <= 20 && v.bytes().all(|b| b.is_ascii_digit() || b == b'.'))
            .map(str::to_string),
    })
}

/// Path (no query, no fragment) and the query of a full or relative URL.
fn split_url(url: &str) -> (String, String) {
    let rest = match url.find("://") {
        Some(i) => {
            let after = &url[i + 3..];
            match after.find('/') {
                Some(j) => &after[j..],
                None => "/",
            }
        }
        None => url,
    };
    let rest = rest.split('#').next().unwrap_or("");
    let (path, query) = rest.split_once('?').unwrap_or((rest, ""));
    let mut path = decode(path);
    if !path.starts_with('/') {
        path.insert(0, '/');
    }
    if path.len() > 1 {
        path = path.trim_end_matches('/').to_string();
        if path.is_empty() {
            path = "/".into();
        }
    }
    (truncate(&path, MAX_PATH), query.to_string())
}

fn referrer_host(r: &str) -> Option<String> {
    let after = r.split_once("://")?.1;
    let host = after.split(['/', '?', '#']).next()?;
    let host = host.rsplit_once('@').map(|(_, h)| h).unwrap_or(host);
    let host = host.split(':').next()?.to_ascii_lowercase();
    let host = host.strip_prefix("www.").unwrap_or(&host).to_string();
    (!host.is_empty() && host.contains('.')).then_some(host)
}

fn same_site(referrer: &str, host: &str) -> bool {
    let host = host.strip_prefix("www.").unwrap_or(host);
    referrer == host
}

/// Friendly names for the referrers people see most.
fn source_name(host: &str) -> String {
    let h = host;
    let named = [
        ("google.", "Google"),
        ("bing.com", "Bing"),
        ("duckduckgo.com", "DuckDuckGo"),
        ("search.yahoo.", "Yahoo"),
        ("yandex.", "Yandex"),
        ("baidu.com", "Baidu"),
        ("ecosia.org", "Ecosia"),
        ("search.brave.com", "Brave"),
        ("kagi.com", "Kagi"),
        ("chatgpt.com", "ChatGPT"),
        ("perplexity.ai", "Perplexity"),
        ("claude.ai", "Claude"),
        ("t.co", "X"),
        ("x.com", "X"),
        ("twitter.com", "X"),
        ("facebook.com", "Facebook"),
        ("l.facebook.com", "Facebook"),
        ("m.facebook.com", "Facebook"),
        ("instagram.com", "Instagram"),
        ("linkedin.com", "LinkedIn"),
        ("lnkd.in", "LinkedIn"),
        ("reddit.com", "Reddit"),
        ("old.reddit.com", "Reddit"),
        ("news.ycombinator.com", "Hacker News"),
        ("github.com", "GitHub"),
        ("youtube.com", "YouTube"),
        ("m.youtube.com", "YouTube"),
        ("producthunt.com", "Product Hunt"),
        ("bsky.app", "Bluesky"),
        ("threads.net", "Threads"),
        ("mastodon.social", "Mastodon"),
    ];
    for (pat, name) in named {
        let hit = if pat.ends_with('.') {
            h.starts_with(pat) || h.contains(&format!(".{pat}"))
        } else {
            h == pat || h.ends_with(&format!(".{pat}"))
        };
        if hit {
            return name.to_string();
        }
    }
    host.to_string()
}

fn decode(s: &str) -> String {
    let hex = |b: u8| (b as char).to_digit(16).map(|d| d as u8);
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if b == b'+' {
            out.push(b' ');
        } else if b == b'%' && i + 2 < bytes.len() {
            if let (Some(h), Some(l)) = (hex(bytes[i + 1]), hex(bytes[i + 2])) {
                out.push(h * 16 + l);
                i += 3;
                continue;
            }
            out.push(b);
        } else {
            out.push(b);
        }
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn truncate(s: &str, max: usize) -> String {
    if s.len() <= max {
        return s.to_string();
    }
    let mut end = max;
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    s[..end].to_string()
}

fn visitor_id(salt: &[u8; 32], app: &str, ip: &str, ua: &str) -> i64 {
    let mut h = Sha256::new();
    h.update(salt);
    for part in [app, ip, ua] {
        h.update((part.len() as u32).to_le_bytes());
        h.update(part.as_bytes());
    }
    let d = h.finalize();
    (u64::from_le_bytes(d[..8].try_into().unwrap()) >> 1) as i64
}

/// Plausible's screen-size buckets.
fn device(width: u32) -> &'static str {
    match width {
        0..=575 => "Mobile",
        576..=991 => "Tablet",
        992..=1439 => "Laptop",
        _ => "Desktop",
    }
}

fn is_bot(ua: &str) -> bool {
    if ua.trim().is_empty() {
        return true;
    }
    let ua = ua.to_ascii_lowercase();
    [
        "bot", "crawl", "spider", "slurp", "headless", "lighthouse", "pagespeed", "preview",
        "curl/", "wget/", "python-", "go-http", "httpclient", "okhttp", "java/", "monitor",
        "uptime", "pingdom", "phantomjs", "puppeteer", "playwright", "selenium", "facebookexternalhit",
    ]
    .iter()
    .any(|p| ua.contains(p))
}

/// Browser and operating system names, from the user agent.
fn user_agent(ua: &str, platform_version: Option<&str>) -> Agent {
    let has = |p: &str| ua.contains(p);
    let browser = if has("Edg/") || has("EdgA/") || has("EdgiOS/") {
        "Edge"
    } else if has("OPR/") || has("Opera") {
        "Opera"
    } else if has("SamsungBrowser/") {
        "Samsung Internet"
    } else if has("YaBrowser/") {
        "Yandex Browser"
    } else if has("Vivaldi/") {
        "Vivaldi"
    } else if has("DuckDuckGo/") {
        "DuckDuckGo"
    } else if has("Firefox/") || has("FxiOS/") {
        "Firefox"
    } else if has("CriOS/") || has("Chrome/") || has("Chromium/") {
        "Chrome"
    } else if has("Safari/") || has("AppleWebKit/") {
        "Safari"
    } else {
        ""
    };
    let os = if has("Windows") {
        "Windows"
    } else if has("iPhone") || has("iPad") || has("iPod") {
        "iOS"
    } else if has("Android") {
        "Android"
    } else if has("CrOS") {
        "ChromeOS"
    } else if has("Mac OS X") || has("Macintosh") {
        "macOS"
    } else if has("Linux") {
        "Linux"
    } else {
        ""
    };
    let some = |s: &str| (!s.is_empty()).then(|| s.to_string());
    let browser_version = browser_version(ua, browser).map(|v| format!("{browser} {v}"));
    let os_version = os_version(ua, os, browser, platform_version).map(|v| format!("{os} {v}"));
    Agent {
        browser: some(browser),
        os: some(os),
        browser_version,
        os_version,
    }
}

#[derive(Debug, PartialEq)]
struct Agent {
    browser: Option<String>,
    os: Option<String>,
    /// "Chrome 143", "Safari 26.1".
    browser_version: Option<String>,
    /// "iOS 26", "Android 16". Only where the number is real: desktop
    /// browsers freeze it (every Mac says 10.15.7).
    os_version: Option<String>,
}

/// The digits and dots right after `marker`.
fn version_after<'a>(ua: &'a str, marker: &str) -> Option<&'a str> {
    let rest = &ua[ua.find(marker)? + marker.len()..];
    let end = rest
        .find(|c: char| !(c.is_ascii_digit() || c == '.' || c == '_'))
        .unwrap_or(rest.len());
    Some(&rest[..end]).filter(|v| v.starts_with(|c: char| c.is_ascii_digit()))
}

/// `n` leading parts of a version: "143.0.7499.40" -> "143".
fn version_parts(v: &str, n: usize) -> String {
    v.split(['.', '_']).take(n).collect::<Vec<_>>().join(".")
}

fn browser_version(ua: &str, browser: &str) -> Option<String> {
    let markers: &[&str] = match browser {
        "Edge" => &["Edg/", "EdgA/", "EdgiOS/"],
        "Opera" => &["OPR/"],
        "Samsung Internet" => &["SamsungBrowser/"],
        "Yandex Browser" => &["YaBrowser/"],
        "Vivaldi" => &["Vivaldi/"],
        "DuckDuckGo" => &["DuckDuckGo/"],
        "Firefox" => &["Firefox/", "FxiOS/"],
        "Chrome" => &["CriOS/", "Chrome/", "Chromium/"],
        // Safari's own version; features follow it, minor releases too.
        "Safari" => return version_after(ua, "Version/").map(|v| version_parts(v, 2)),
        _ => return None,
    };
    markers
        .iter()
        .find_map(|m| version_after(ua, m))
        .map(|v| version_parts(v, 1))
}

fn os_version(ua: &str, os: &str, browser: &str, platform_version: Option<&str>) -> Option<String> {
    let major = |v: &str| Some(version_parts(v, 1)).filter(|m| m != "0" && !m.is_empty());
    match os {
        // Since iOS 26 the user agent says "OS 18_6" whatever the version;
        // Safari's version matches iOS, so trust that.
        "iOS" if browser == "Safari" => version_after(ua, "Version/").and_then(major),
        "iOS" => {
            let v = version_after(ua, " OS ")?;
            (version_parts(v, 2) != "18.6").then(|| major(v)).flatten()
        }
        // Chrome's user agent always says "Android 10; K"; its client hint
        // has the real version. Other browsers still send it.
        "Android" => match platform_version {
            Some(pv) => major(pv),
            None if ua.contains("Android 10; K)") => None,
            None => version_after(ua, "Android ").and_then(major),
        },
        _ => None,
    }
}

/// Put the tracker tag into an HTML page: before `</head>`, else before
/// `<body`, else at the end. `None` when the page already has it.
pub fn inject(html: &[u8]) -> Option<Vec<u8>> {
    if find(html, b"/_lacho/a.js").is_some() {
        return None;
    }
    let at = find_ci(html, b"</head>")
        .or_else(|| find_ci(html, b"<body"))
        .unwrap_or(html.len());
    let mut out = Vec::with_capacity(html.len() + TAG.len());
    out.extend_from_slice(&html[..at]);
    out.extend_from_slice(TAG.as_bytes());
    out.extend_from_slice(&html[at..]);
    Some(out)
}

fn find(hay: &[u8], needle: &[u8]) -> Option<usize> {
    hay.windows(needle.len()).position(|w| w == needle)
}

fn find_ci(hay: &[u8], needle: &[u8]) -> Option<usize> {
    hay.windows(needle.len())
        .position(|w| w.eq_ignore_ascii_case(needle))
}

// ----------------------------------------------------------------------
// Queries
// ----------------------------------------------------------------------

/// Dimensions a report can be filtered and broken down by.
pub const DIMENSIONS: &[&str] = &[
    "page", "entry", "exit", "source", "referrer", "utm_medium", "utm_campaign", "country",
    "device", "browser", "browser_version", "os", "os_version", "event",
];

#[derive(Clone, Debug, Default)]
pub struct Query {
    pub app_id: String,
    pub from: i64,
    pub to: i64,
    /// Minutes east of UTC, for hour and day buckets.
    pub tz_offset_min: i64,
    /// `(dimension, value)`. An empty value means "none" (for example Direct).
    pub filters: Vec<(String, String)>,
    pub limit: i64,
}

#[derive(Clone, Debug)]
enum Bind {
    I(i64),
    S(String),
}

fn session_column(dim: &str) -> Option<&'static str> {
    Some(match dim {
        "entry" => "s.entry_path",
        "exit" => "s.exit_path",
        "source" => "s.source",
        "referrer" => "s.referrer",
        "utm_medium" => "s.utm_medium",
        "utm_campaign" => "s.utm_campaign",
        "country" => "s.country",
        "device" => "s.device",
        "browser" => "s.browser",
        "os" => "s.os",
        "browser_version" => "s.browser_version",
        "os_version" => "s.os_version",
        _ => return None,
    })
}

impl Query {
    /// Filters on the visit itself, plus "visited page" and "did event".
    fn session_where(&self, from: i64, to: i64, binds: &mut Vec<Bind>) -> String {
        let mut sql = String::from("s.app_id = ? AND s.start_ts >= ? AND s.start_ts < ?");
        binds.push(Bind::S(self.app_id.clone()));
        binds.push(Bind::I(from));
        binds.push(Bind::I(to));
        for (dim, value) in &self.filters {
            if let Some(col) = session_column(dim) {
                if value.is_empty() {
                    sql.push_str(&format!(" AND {col} IS NULL"));
                } else {
                    sql.push_str(&format!(" AND {col} = ?"));
                    binds.push(Bind::S(value.clone()));
                }
            } else if dim == "page" {
                sql.push_str(
                    " AND EXISTS (SELECT 1 FROM events f WHERE f.session_id = s.id AND f.name = 'pageview' AND f.path = ?)",
                );
                binds.push(Bind::S(value.clone()));
            } else if dim == "event" {
                sql.push_str(" AND EXISTS (SELECT 1 FROM events f WHERE f.session_id = s.id AND f.name = ?)");
                binds.push(Bind::S(value.clone()));
            }
        }
        sql
    }

    /// Events of visits that match, limited to the page filter when there is one.
    fn event_where(&self, from: i64, to: i64, binds: &mut Vec<Bind>) -> String {
        let mut sql = String::from("e.app_id = ? AND e.ts >= ? AND e.ts < ?");
        binds.push(Bind::S(self.app_id.clone()));
        binds.push(Bind::I(from));
        binds.push(Bind::I(to));
        for (dim, value) in &self.filters {
            if let Some(col) = session_column(dim) {
                if value.is_empty() {
                    sql.push_str(&format!(" AND {col} IS NULL"));
                } else {
                    sql.push_str(&format!(" AND {col} = ?"));
                    binds.push(Bind::S(value.clone()));
                }
            } else if dim == "page" {
                sql.push_str(" AND e.path = ?");
                binds.push(Bind::S(value.clone()));
            } else if dim == "event" {
                sql.push_str(" AND EXISTS (SELECT 1 FROM events f WHERE f.session_id = s.id AND f.name = ?)");
                binds.push(Bind::S(value.clone()));
            }
        }
        sql
    }
}

#[derive(Clone, Debug, Default, Serialize, PartialEq)]
pub struct Totals {
    pub visitors: i64,
    pub visits: i64,
    pub pageviews: i64,
    pub views_per_visit: f64,
    /// Percent of visits with one page view and nothing else.
    pub bounce_rate: f64,
    /// Average seconds.
    pub visit_duration: f64,
    /// Custom events (not page views).
    pub events: i64,
}

#[derive(Clone, Debug, Serialize, PartialEq)]
pub struct Row {
    /// `null` is "none": Direct for sources, unknown for the rest.
    pub value: Option<String>,
    pub visitors: i64,
    /// Visits for visit dimensions, times done for pages and events.
    pub count: i64,
}

#[derive(Clone, Debug, Serialize, PartialEq)]
pub struct Point {
    pub ts: i64,
    pub visitors: i64,
    pub pageviews: i64,
    /// Visits that started in this bucket, and their bounce rate, average
    /// duration and page views per visit.
    pub visits: i64,
    pub bounce_rate: f64,
    pub visit_duration: f64,
    pub views_per_visit: f64,
}

#[derive(sqlx::FromRow, Serialize)]
struct SessionRow {
    id: i64,
    #[serde(skip)]
    visitor: i64,
    start_ts: i64,
    end_ts: i64,
    pageviews: i64,
    events: i64,
    entry_path: Option<String>,
    exit_path: Option<String>,
    source: Option<String>,
    referrer: Option<String>,
    utm_medium: Option<String>,
    utm_campaign: Option<String>,
    country: Option<String>,
    device: Option<String>,
    browser: Option<String>,
    browser_version: Option<String>,
    os: Option<String>,
    os_version: Option<String>,
}

/// Which visits a sessions list shows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SessionKind {
    All,
    /// One page view and nothing else.
    Bounced,
    /// More than one page view, or an event.
    Engaged,
    /// At least one custom event.
    WithEvents,
}

impl SessionKind {
    pub fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "all" => Self::All,
            "bounced" => Self::Bounced,
            "engaged" => Self::Engaged,
            "events" => Self::WithEvents,
            _ => return None,
        })
    }

    fn sql(self) -> &'static str {
        match self {
            Self::All => "",
            Self::Bounced => " AND s.pageviews <= 1 AND s.events = 0",
            Self::Engaged => " AND (s.pageviews > 1 OR s.events > 0)",
            Self::WithEvents => " AND s.events > 0",
        }
    }
}

const BOUNCE: &str = "CASE WHEN s.pageviews <= 1 AND s.events = 0 THEN 1 ELSE 0 END";

fn round(x: f64, places: f64) -> f64 {
    (x * places).round() / places
}

fn per(a: f64, b: i64) -> f64 {
    if b > 0 { a / b as f64 } else { 0.0 }
}

fn bind_all<'q, O>(
    mut q: sqlx::query::QueryAs<'q, sqlx::Sqlite, O, sqlx::sqlite::SqliteArguments<'q>>,
    binds: &'q [Bind],
) -> sqlx::query::QueryAs<'q, sqlx::Sqlite, O, sqlx::sqlite::SqliteArguments<'q>> {
    for b in binds {
        q = match b {
            Bind::I(i) => q.bind(*i),
            Bind::S(s) => q.bind(s.as_str()),
        };
    }
    q
}

impl Analytics {
    pub async fn totals(&self, q: &Query, from: i64, to: i64) -> anyhow::Result<Totals> {
        let mut binds = Vec::new();
        let w = q.session_where(from, to, &mut binds);
        let sql = format!(
            "SELECT COUNT(DISTINCT s.visitor), COUNT(*), COALESCE(SUM({BOUNCE}), 0), \
             COALESCE(SUM(s.end_ts - s.start_ts), 0) \
             FROM sessions s WHERE {w}"
        );
        let (visitors, visits, bounces, duration): (i64, i64, i64, i64) =
            bind_all(sqlx::query_as(&sql), &binds)
                .fetch_one(&self.pool)
                .await?;
        let mut binds = Vec::new();
        let w = q.event_where(from, to, &mut binds);
        let sql = format!(
            "SELECT COALESCE(SUM(CASE WHEN e.name = 'pageview' THEN 1 ELSE 0 END), 0), \
             COALESCE(SUM(CASE WHEN e.name <> 'pageview' THEN 1 ELSE 0 END), 0) \
             FROM events e JOIN sessions s ON s.id = e.session_id WHERE {w}"
        );
        let (pageviews, events): (i64, i64) = bind_all(sqlx::query_as(&sql), &binds)
            .fetch_one(&self.pool)
            .await?;
        Ok(Totals {
            visitors,
            visits,
            pageviews,
            views_per_visit: round(per(pageviews as f64, visits), 100.0),
            bounce_rate: round(per(bounces as f64 * 100.0, visits), 1.0),
            visit_duration: round(per(duration as f64, visits), 1.0),
            events,
        })
    }

    /// Hours for ranges up to 2 days, else days; buckets follow `q`'s span
    /// so a shifted range (the period before) lines up with it.
    fn interval(q: &Query) -> (&'static str, i64) {
        if q.to - q.from <= 2 * 86_400 { ("hour", 3_600) } else { ("day", 86_400) }
    }

    /// Visitors, page views and visit numbers per bucket of `[from, to)`.
    pub async fn timeseries(&self, q: &Query, from: i64, to: i64) -> anyhow::Result<(String, Vec<Point>)> {
        let (interval, step) = Self::interval(q);
        let off = q.tz_offset_min * 60;
        let bucket = |col: &str| format!("((({col} + {off}) / {step}) * {step} - {off})");
        let mut binds = Vec::new();
        let w = q.event_where(from, to, &mut binds);
        let sql = format!(
            "SELECT {b} AS t, COUNT(DISTINCT e.visitor), SUM(CASE WHEN e.name = 'pageview' THEN 1 ELSE 0 END) \
             FROM events e JOIN sessions s ON s.id = e.session_id WHERE {w} GROUP BY t",
            b = bucket("e.ts")
        );
        let rows: Vec<(i64, i64, i64)> = bind_all(sqlx::query_as(&sql), &binds)
            .fetch_all(&self.pool)
            .await?;
        let seen: HashMap<i64, (i64, i64)> = rows.into_iter().map(|(t, v, p)| (t, (v, p))).collect();
        let mut binds = Vec::new();
        let w = q.session_where(from, to, &mut binds);
        let sql = format!(
            "SELECT {b} AS t, COUNT(*), COALESCE(SUM({BOUNCE}), 0), COALESCE(SUM(s.end_ts - s.start_ts), 0), \
             COALESCE(SUM(s.pageviews), 0) FROM sessions s WHERE {w} GROUP BY t",
            b = bucket("s.start_ts")
        );
        let rows: Vec<(i64, i64, i64, i64, i64)> = bind_all(sqlx::query_as(&sql), &binds)
            .fetch_all(&self.pool)
            .await?;
        let visits: HashMap<i64, (i64, i64, i64, i64)> =
            rows.into_iter().map(|(t, n, b, d, p)| (t, (n, b, d, p))).collect();
        let start = (from + off).div_euclid(step) * step - off;
        let mut points = Vec::new();
        let mut t = start;
        while t < to && points.len() < 2_000 {
            let (visitors, pageviews) = seen.get(&t).copied().unwrap_or((0, 0));
            let (n, bounces, duration, views) = visits.get(&t).copied().unwrap_or((0, 0, 0, 0));
            points.push(Point {
                ts: t,
                visitors,
                pageviews,
                visits: n,
                bounce_rate: round(per(bounces as f64 * 100.0, n), 1.0),
                visit_duration: round(per(duration as f64, n), 1.0),
                views_per_visit: round(per(views as f64, n), 100.0),
            });
            t += step;
        }
        Ok((interval.to_string(), points))
    }

    /// Top values of one dimension.
    pub async fn breakdown(&self, q: &Query, dim: &str) -> anyhow::Result<Vec<Row>> {
        let limit = q.limit.clamp(1, 1_000);
        let mut binds = Vec::new();
        let sql = match dim {
            "page" => {
                let w = q.event_where(q.from, q.to, &mut binds);
                format!(
                    "SELECT e.path, COUNT(DISTINCT e.visitor) AS v, COUNT(*) AS c \
                     FROM events e JOIN sessions s ON s.id = e.session_id \
                     WHERE {w} AND e.name = 'pageview' GROUP BY e.path ORDER BY v DESC, c DESC, e.path LIMIT {limit}"
                )
            }
            "event" => {
                let w = q.event_where(q.from, q.to, &mut binds);
                format!(
                    "SELECT e.name, COUNT(DISTINCT e.visitor) AS v, COUNT(*) AS c \
                     FROM events e JOIN sessions s ON s.id = e.session_id \
                     WHERE {w} AND e.name <> 'pageview' GROUP BY e.name ORDER BY v DESC, c DESC, e.name LIMIT {limit}"
                )
            }
            other => {
                let col = session_column(other)
                    .ok_or_else(|| anyhow::anyhow!("unknown dimension `{other}`"))?;
                let w = q.session_where(q.from, q.to, &mut binds);
                format!(
                    "SELECT {col}, COUNT(DISTINCT s.visitor) AS v, COUNT(*) AS c \
                     FROM sessions s WHERE {w} GROUP BY {col} ORDER BY v DESC, c DESC, {col} LIMIT {limit}"
                )
            }
        };
        let rows: Vec<(Option<String>, i64, i64)> = bind_all(sqlx::query_as(&sql), &binds)
            .fetch_all(&self.pool)
            .await?;
        Ok(rows
            .into_iter()
            .map(|(value, visitors, count)| Row {
                value,
                visitors,
                count,
            })
            .collect())
    }

    /// Visitors seen in the last five minutes.
    pub async fn realtime(&self, app_id: &str, now: i64) -> anyhow::Result<i64> {
        let (n,): (i64,) = sqlx::query_as(
            "SELECT COUNT(DISTINCT s.visitor) FROM sessions s WHERE s.app_id = ? AND s.end_ts >= ?",
        )
        .bind(app_id)
        .bind(now - 300)
        .fetch_one(&self.pool)
        .await?;
        Ok(n)
    }

    /// Visitors in the last 30 minutes, and per minute (oldest first).
    pub async fn live(&self, app_id: &str, now: i64) -> anyhow::Result<Value> {
        let since = now - 30 * 60;
        let (visitors,): (i64,) = sqlx::query_as(
            "SELECT COUNT(DISTINCT visitor) FROM events WHERE app_id = ? AND ts >= ?",
        )
        .bind(app_id)
        .bind(since)
        .fetch_one(&self.pool)
        .await?;
        let rows: Vec<(i64, i64)> = sqlx::query_as(
            "SELECT (ts - ?) / 60 AS m, COUNT(DISTINCT visitor) FROM events \
             WHERE app_id = ? AND ts >= ? GROUP BY m",
        )
        .bind(since)
        .bind(app_id)
        .bind(since)
        .fetch_all(&self.pool)
        .await?;
        let mut minutes = [0i64; 30];
        for (m, n) in rows {
            if let Some(slot) = usize::try_from(m).ok().and_then(|m| minutes.get_mut(m)) {
                *slot = n;
            }
        }
        Ok(json!({ "visitors": visitors, "minutes": minutes }))
    }

    /// Visits newest first, each with the pages and events in it. `before` is
    /// the `cursor` of the previous page.
    pub async fn sessions(
        &self,
        q: &Query,
        kind: SessionKind,
        before: Option<(i64, i64)>,
        limit: i64,
    ) -> anyhow::Result<Value> {
        let limit = limit.clamp(1, 200);
        let mut binds = Vec::new();
        let w = q.session_where(q.from, q.to, &mut binds);
        let sql = format!(
            "SELECT COUNT(*), COALESCE(SUM({BOUNCE}), 0), \
             COALESCE(SUM(CASE WHEN s.pageviews > 1 OR s.events > 0 THEN 1 ELSE 0 END), 0), \
             COALESCE(SUM(CASE WHEN s.events > 0 THEN 1 ELSE 0 END), 0) FROM sessions s WHERE {w}"
        );
        let (all, bounced, engaged, with_events): (i64, i64, i64, i64) =
            bind_all(sqlx::query_as(&sql), &binds).fetch_one(&self.pool).await?;
        let mut w = format!("{w}{}", kind.sql());
        if let Some((ts, id)) = before {
            w.push_str(" AND (s.start_ts < ? OR (s.start_ts = ? AND s.id < ?))");
            binds.extend([Bind::I(ts), Bind::I(ts), Bind::I(id)]);
        }
        let sql = format!(
            "SELECT s.id, s.visitor, s.start_ts, s.end_ts, s.pageviews, s.events, \
             s.entry_path, s.exit_path, s.source, s.referrer, s.utm_medium, s.utm_campaign, \
             s.country, s.device, s.browser, s.browser_version, s.os, s.os_version \
             FROM sessions s WHERE {w} ORDER BY s.start_ts DESC, s.id DESC LIMIT {}",
            limit + 1
        );
        let mut rows: Vec<SessionRow> = bind_all(sqlx::query_as(&sql), &binds)
            .fetch_all(&self.pool)
            .await?;
        let more = rows.len() as i64 > limit;
        rows.truncate(limit as usize);
        // The pages and events of these visits, in order; at most 100 each.
        let mut steps: HashMap<i64, Vec<Value>> = HashMap::new();
        if !rows.is_empty() {
            let ids = rows.iter().map(|r| r.id.to_string()).collect::<Vec<_>>().join(",");
            let found: Vec<(i64, i64, String, String, Option<String>)> = sqlx::query_as(&format!(
                "SELECT session_id, ts, name, path, props FROM events \
                 WHERE session_id IN ({ids}) ORDER BY session_id, ts, rowid"
            ))
            .fetch_all(&self.pool)
            .await?;
            for (sid, ts, name, path, props) in found {
                let list = steps.entry(sid).or_default();
                if list.len() < 100 {
                    let props = props.and_then(|p| serde_json::from_str::<Value>(&p).ok());
                    list.push(json!({ "ts": ts, "name": name, "path": path, "props": props }));
                }
            }
        }
        let cursor = more.then(|| rows.last().map(|r| format!("{}:{}", r.start_ts, r.id))).flatten();
        let items: Vec<Value> = rows
            .into_iter()
            .map(|r| {
                let mut v = json!(r);
                v["start"] = json!(r.start_ts);
                v["end"] = json!(r.end_ts);
                v["entry"] = json!(r.entry_path);
                v["exit"] = json!(r.exit_path);
                // A string: the hash does not fit a JavaScript number.
                v["visitor"] = json!(r.visitor.to_string());
                v["steps"] = json!(steps.remove(&r.id).unwrap_or_default());
                for k in ["start_ts", "end_ts", "entry_path", "exit_path"] {
                    v.as_object_mut().unwrap().remove(k);
                }
                v
            })
            .collect();
        Ok(json!({
            "counts": { "all": all, "bounced": bounced, "engaged": engaged, "events": with_events },
            "items": items,
            "cursor": cursor,
        }))
    }

    /// Custom events newest first, with the visit they belong to.
    pub async fn recent_events(&self, q: &Query, limit: i64) -> anyhow::Result<Vec<Value>> {
        let limit = limit.clamp(1, 200);
        let mut binds = Vec::new();
        let w = q.event_where(q.from, q.to, &mut binds);
        let sql = format!(
            "SELECT e.ts, e.name, e.path, e.props, s.id, s.visitor, s.country, s.device, s.browser, s.os \
             FROM events e JOIN sessions s ON s.id = e.session_id \
             WHERE {w} AND e.name <> 'pageview' ORDER BY e.ts DESC, e.rowid DESC LIMIT {limit}"
        );
        type EventRow = (
            i64, String, String, Option<String>, i64, i64,
            Option<String>, Option<String>, Option<String>, Option<String>,
        );
        let rows: Vec<EventRow> = bind_all(sqlx::query_as(&sql), &binds).fetch_all(&self.pool).await?;
        Ok(rows
            .into_iter()
            .map(|r| {
                json!({
                    "ts": r.0,
                    "name": r.1,
                    "path": r.2,
                    "props": r.3.and_then(|p| serde_json::from_str::<Value>(&p).ok()),
                    "session": r.4,
                    "visitor": r.5.to_string(),
                    "country": r.6,
                    "device": r.7,
                    "browser": r.8,
                    "os": r.9,
                })
            })
            .collect())
    }

    /// Everything the dashboard shows, in one answer. `dims` limits the
    /// breakdowns (all of them when `None`).
    pub async fn report(&self, q: &Query, now: i64, dims: Option<&[String]>) -> anyhow::Result<Value> {
        let span = q.to - q.from;
        let current = self.totals(q, q.from, q.to).await?;
        let previous = self.totals(q, q.from - span, q.from).await?;
        let (interval, points) = self.timeseries(q, q.from, q.to).await?;
        let (_, before) = self.timeseries(q, q.from - span, q.from).await?;
        let mut breakdowns = serde_json::Map::new();
        for dim in DIMENSIONS {
            if dims.is_some_and(|d| !d.iter().any(|x| x == dim)) {
                continue;
            }
            breakdowns.insert(dim.to_string(), json!(self.breakdown(q, dim).await?));
        }
        Ok(json!({
            "from": q.from,
            "to": q.to,
            "realtime": self.realtime(&q.app_id, now).await?,
            "totals": current,
            "previous": previous,
            "interval": interval,
            "timeseries": points,
            "previous_timeseries": before,
            "live": self.live(&q.app_id, now).await?,
            "breakdowns": breakdowns,
            "countries": self.has_countries(),
            "country_database": self.geo().map(|g| g.reader.metadata.database_type.clone()),
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn urls() {
        assert_eq!(
            split_url("https://a.com/docs/?utm_source=x#top"),
            ("/docs".into(), "utm_source=x".into())
        );
        assert_eq!(split_url("https://a.com"), ("/".into(), "".into()));
        assert_eq!(split_url("https://a.com/"), ("/".into(), "".into()));
        assert_eq!(split_url("/caf%C3%A9"), ("/café".into(), "".into()));
        assert_eq!(referrer_host("https://www.Google.com/search?q=1"), Some("google.com".into()));
        assert_eq!(referrer_host("android-app://x"), None);
        assert_eq!(referrer_host(""), None);
        assert_eq!(source_name("google.com"), "Google");
        assert_eq!(source_name("google.co.uk"), "Google");
        assert_eq!(source_name("t.co"), "X");
        assert_eq!(source_name("news.ycombinator.com"), "Hacker News");
        assert_eq!(source_name("example.org"), "example.org");
        assert_eq!(decode("a%2"), "a%2");
        assert_eq!(decode("a+b%20c"), "a b c");
    }

    #[test]
    fn body() {
        let b = json!({"n":"pageview","u":"https://site.com/a?utm_source=news&utm_medium=email","r":"https://www.site.com/x","w":400});
        let raw = parse_body(&b, "site.com").unwrap();
        assert_eq!(raw.kind, Kind::Pageview);
        assert_eq!(raw.path, "/a");
        assert_eq!(raw.source.as_deref(), Some("news"));
        assert_eq!(raw.utm_medium.as_deref(), Some("email"));
        assert_eq!(raw.referrer, None, "own site is not a referrer");
        assert_eq!(raw.width, Some(400));
        let b = json!({"n":"signup","u":"https://site.com/","r":"https://t.co/abc","p":{"plan":"pro"}});
        let raw = parse_body(&b, "site.com").unwrap();
        assert_eq!(raw.source.as_deref(), Some("X"));
        assert_eq!(raw.referrer.as_deref(), Some("t.co"));
        assert!(matches!(raw.kind, Kind::Custom { ref name, ref props } if name == "signup" && props.as_deref() == Some("{\"plan\":\"pro\"}")));
        let pv = |v: Value| parse_body(&json!({"n":"pageview","u":"/","pv":v}), "a").unwrap().platform_version;
        assert_eq!(pv(json!("16.0.0")).as_deref(), Some("16.0.0"));
        assert_eq!(pv(json!("16; drop")), None);
        assert_eq!(pv(json!(16)), None);
        assert!(parse_body(&json!({"n":"pageview"}), "a").is_none());
        assert!(parse_body(&json!({"n":"","u":"/"}), "a").is_none());
    }

    #[test]
    fn agents_and_devices() {
        let mac_safari = "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/17.1 Safari/605.1.15";
        let win_edge = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/120.0.0.0 Safari/537.36 Edg/120.0.0.0";
        let android = "Mozilla/5.0 (Linux; Android 14; Pixel 8) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/120.0.0.0 Mobile Safari/537.36";
        let iphone_chrome = "Mozilla/5.0 (iPhone; CPU iPhone OS 17_1 like Mac OS X) AppleWebKit/605.1.15 (KHTML, like Gecko) CriOS/120.0 Mobile/15E148 Safari/604.1";
        let agent = |ua, pv| {
            let a = user_agent(ua, pv);
            (a.browser, a.browser_version, a.os, a.os_version)
        };
        let s = |v: &str| Some(v.to_string());
        assert_eq!(agent(mac_safari, None), (s("Safari"), s("Safari 17.1"), s("macOS"), None));
        assert_eq!(agent(win_edge, None), (s("Edge"), s("Edge 120"), s("Windows"), None));
        assert_eq!(agent(android, None), (s("Chrome"), s("Chrome 120"), s("Android"), s("Android 14")));
        assert_eq!(agent(iphone_chrome, None), (s("Chrome"), s("Chrome 120"), s("iOS"), s("iOS 17")));
        // Frozen versions: Chrome on Android says 10; K, iOS 26 says 18_6.
        let android_frozen = "Mozilla/5.0 (Linux; Android 10; K) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/143.0.0.0 Mobile Safari/537.36";
        assert_eq!(agent(android_frozen, None).3, None);
        assert_eq!(agent(android_frozen, Some("16.0.0")).3, s("Android 16"));
        let ios26_safari = "Mozilla/5.0 (iPhone; CPU iPhone OS 18_6 like Mac OS X) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/26.1 Mobile/15E148 Safari/604.1";
        assert_eq!(agent(ios26_safari, None), (s("Safari"), s("Safari 26.1"), s("iOS"), s("iOS 26")));
        let ios26_chrome = "Mozilla/5.0 (iPhone; CPU iPhone OS 18_6 like Mac OS X) AppleWebKit/605.1.15 (KHTML, like Gecko) CriOS/143.0.7499.92 Mobile/15E148 Safari/604.1";
        assert_eq!(agent(ios26_chrome, None), (s("Chrome"), s("Chrome 143"), s("iOS"), None));
        let firefox = "Mozilla/5.0 (Windows NT 10.0; Win64; x64; rv:146.0) Gecko/20100101 Firefox/146.0";
        assert_eq!(agent(firefox, None).1, s("Firefox 146"));
        assert!(is_bot("Googlebot/2.1"));
        assert!(is_bot("curl/8.4.0"));
        assert!(is_bot(""));
        assert!(!is_bot(mac_safari));
        assert_eq!(device(390), "Mobile");
        assert_eq!(device(800), "Tablet");
        assert_eq!(device(1280), "Laptop");
        assert_eq!(device(1920), "Desktop");
    }

    #[test]
    fn injection() {
        let out = inject(b"<html><HEAD><title>x</title></HEAD><body>hi</body></html>").unwrap();
        assert_eq!(
            String::from_utf8(out).unwrap(),
            format!("<html><HEAD><title>x</title>{TAG}</HEAD><body>hi</body></html>")
        );
        let out = inject(b"<body>x</body>").unwrap();
        assert!(String::from_utf8(out).unwrap().starts_with(TAG));
        assert_eq!(inject(format!("<head>{TAG}</head>").as_bytes()), None);
        let out = inject(b"plain").unwrap();
        assert_eq!(String::from_utf8(out).unwrap(), format!("plain{TAG}"));
    }

    #[test]
    fn visitors_differ_by_salt_and_app() {
        let a = visitor_id(&[1; 32], "app", "1.2.3.4", "ua");
        assert_eq!(a, visitor_id(&[1; 32], "app", "1.2.3.4", "ua"));
        assert_ne!(a, visitor_id(&[2; 32], "app", "1.2.3.4", "ua"));
        assert_ne!(a, visitor_id(&[1; 32], "other", "1.2.3.4", "ua"));
        assert!(a >= 0);
    }

    const UA: &str = "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/17.1 Safari/605.1.15";

    fn hit(ip: &str, ts: i64, body: Value) -> Hit {
        Hit {
            app_id: "site".into(),
            host: "site.com".into(),
            ip: Some(ip.parse().unwrap()),
            user_agent: UA.into(),
            body: body.to_string().into_bytes(),
            ts,
        }
    }

    fn gzip(bytes: &[u8]) -> Vec<u8> {
        use std::io::Write;
        let mut e = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        e.write_all(bytes).unwrap();
        e.finish().unwrap()
    }

    #[tokio::test]
    async fn old_databases_gain_version_columns() {
        let dir = tempfile::tempdir().unwrap();
        let opts = SqliteConnectOptions::new()
            .filename(dir.path().join("analytics.db"))
            .create_if_missing(true);
        let pool = SqlitePoolOptions::new().connect_with(opts).await.unwrap();
        let old = SCHEMA.replace("    os TEXT,\n    browser_version TEXT,\n    os_version TEXT\n", "    os TEXT\n");
        assert_ne!(old, SCHEMA);
        sqlx::raw_sql(&old).execute(&pool).await.unwrap();
        pool.close().await;
        let a = Analytics::open(dir.path()).await.unwrap();
        let cols: Vec<(String,)> = sqlx::query_as("SELECT name FROM pragma_table_info('sessions')")
            .fetch_all(&a.pool)
            .await
            .unwrap();
        let cols: Vec<_> = cols.into_iter().map(|c| c.0).collect();
        assert!(cols.contains(&"browser_version".to_string()), "{cols:?}");
        assert!(cols.contains(&"os_version".to_string()), "{cols:?}");
        drop(a);
        // Opening again is a no-op.
        Analytics::open(dir.path()).await.unwrap();
    }

    #[tokio::test]
    async fn geoip_rejects_bad_files() {
        let dir = tempfile::tempdir().unwrap();
        let a = Analytics::open(dir.path()).await.unwrap();
        let off = GeoStatus { enabled: false, file: None, database: None, built: None };
        assert_eq!(a.geoip_status(), off);
        let e = a.geoip_install(b"plain text").unwrap_err().to_string();
        assert!(e.contains("not a gzip file"), "{e}");
        let e = a.geoip_install(&gzip(b"not a database")).unwrap_err().to_string();
        assert!(e.contains("not a country database"), "{e}");
        assert!(!dir.path().join("geoip").join(GEOIP_FILE).exists());
        assert_eq!(a.geoip_remove().unwrap(), off);
        assert!(!a.has_countries());
    }

    /// Needs a real database: LACHO_TEST_GEOIP=path/to/dbip-country-lite.mmdb.gz
    #[tokio::test]
    #[ignore = "needs LACHO_TEST_GEOIP"]
    async fn geoip_installs_and_removes() {
        let gz = std::fs::read(std::env::var("LACHO_TEST_GEOIP").unwrap()).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let a = Analytics::open(dir.path()).await.unwrap();
        a.geoip_install(&gz).unwrap();
        let st = a.geoip_status();
        assert!(st.enabled);
        assert_eq!(st.file.as_deref(), Some(GEOIP_FILE));
        assert!(st.database.unwrap().starts_with("DBIP-Country"));
        assert_eq!(a.country("8.8.8.8".parse().unwrap()).as_deref(), Some("US"));
        // Survives a restart: the file is the setting.
        drop(a);
        let a = Analytics::open(dir.path()).await.unwrap();
        assert!(a.geoip_status().enabled);
        assert!(!a.geoip_remove().unwrap().enabled);
        assert!(!a.has_countries());
        assert!(!dir.path().join("geoip").join(GEOIP_FILE).exists());
    }

    #[tokio::test]
    async fn visits_pages_and_reports() {
        let dir = tempfile::tempdir().unwrap();
        let a = Analytics::open(dir.path()).await.unwrap();
        let t0 = 1_767_225_600; // 2026-01-01 00:00 UTC
        // Visitor 1: from Google, two pages, leaves 90 s after arriving.
        a.record(hit("1.1.1.1", t0, json!({"n":"pageview","u":"https://site.com/","r":"https://www.google.com/","w":1920})));
        a.record(hit("1.1.1.1", t0 + 30, json!({"n":"pageview","u":"https://site.com/pricing","r":"https://www.google.com/","w":1920})));
        a.record(hit("1.1.1.1", t0 + 90, json!({"n":"leave","u":"https://site.com/pricing","w":1920})));
        // Visitor 2: direct, one page, a signup: not a bounce.
        a.record(hit("2.2.2.2", t0 + 60, json!({"n":"pageview","u":"https://site.com/pricing","w":390})));
        a.record(hit("2.2.2.2", t0 + 70, json!({"n":"signup","u":"https://site.com/pricing","w":390})));
        // Visitor 3: direct, one page: a bounce.
        a.record(hit("3.3.3.3", t0 + 120, json!({"n":"pageview","u":"https://site.com/","w":390})));
        // Visitor 1 again after 31 idle minutes: a second visit.
        a.record(hit("1.1.1.1", t0 + 90 + 31 * 60, json!({"n":"pageview","u":"https://site.com/blog","w":1920})));
        // A bot: ignored.
        let mut bot = hit("4.4.4.4", t0, json!({"n":"pageview","u":"https://site.com/","w":1}));
        bot.user_agent = "Googlebot/2.1".into();
        a.record(bot);
        a.flush().await;

        let q = Query {
            app_id: "site".into(),
            from: t0,
            to: t0 + 86_400,
            limit: 10,
            ..Default::default()
        };
        let t = a.totals(&q, q.from, q.to).await.unwrap();
        assert_eq!(t.visitors, 3);
        assert_eq!(t.visits, 4);
        assert_eq!(t.pageviews, 5);
        assert_eq!(t.bounce_rate, 50.0, "visitor 3 and visitor 1's second visit bounced");
        assert_eq!(t.visit_duration, 25.0, "(90 + 10 + 0 + 0) / 4");
        assert_eq!(t.events, 1, "the signup");

        let pages = a.breakdown(&q, "page").await.unwrap();
        assert_eq!(
            pages,
            vec![
                Row { value: Some("/".into()), visitors: 2, count: 2 },
                Row { value: Some("/pricing".into()), visitors: 2, count: 2 },
                Row { value: Some("/blog".into()), visitors: 1, count: 1 },
            ]
        );
        let sources = a.breakdown(&q, "source").await.unwrap();
        assert!(sources.contains(&Row { value: None, visitors: 3, count: 3 }));
        assert!(sources.contains(&Row { value: Some("Google".into()), visitors: 1, count: 1 }));
        let devices = a.breakdown(&q, "device").await.unwrap();
        assert!(devices.contains(&Row { value: Some("Mobile".into()), visitors: 2, count: 2 }));
        let events = a.breakdown(&q, "event").await.unwrap();
        assert_eq!(events, vec![Row { value: Some("signup".into()), visitors: 1, count: 1 }]);
        let entries = a.breakdown(&q, "entry").await.unwrap();
        assert!(entries.contains(&Row { value: Some("/".into()), visitors: 2, count: 2 }));

        // Filter: visits from Google.
        let mut g = q.clone();
        g.filters = vec![("source".into(), "Google".into())];
        let t = a.totals(&g, g.from, g.to).await.unwrap();
        assert_eq!((t.visitors, t.visits, t.pageviews), (1, 1, 2));
        // Filter: visits that saw /pricing; page views counted are /pricing only.
        let mut p = q.clone();
        p.filters = vec![("page".into(), "/pricing".into())];
        let t = a.totals(&p, p.from, p.to).await.unwrap();
        assert_eq!((t.visitors, t.visits, t.pageviews), (2, 2, 2));
        // Filter: direct visits.
        let mut d = q.clone();
        d.filters = vec![("source".into(), "".into())];
        assert_eq!(a.totals(&d, d.from, d.to).await.unwrap().visits, 3);

        let (interval, points) = a.timeseries(&q, q.from, q.to).await.unwrap();
        assert_eq!(interval, "hour");
        assert_eq!(points.len(), 24);
        assert_eq!(points[0].pageviews, 5, "the return visit at minute 32 is in the first hour");
        assert_eq!(points[0].visitors, 3);
        assert_eq!(points[0].ts, t0);
        assert_eq!(points[0].visits, 4);
        assert_eq!(points[0].bounce_rate, 50.0);
        assert_eq!(points[0].visit_duration, 25.0);
        assert_eq!(points[0].views_per_visit, 1.25);
        assert_eq!(points[1].visits, 0);

        let report = a.report(&q, t0 + 120, None).await.unwrap();
        assert_eq!(report["realtime"], 3);
        assert_eq!(report["totals"]["visitors"], 3);
        assert_eq!(report["previous"]["visitors"], 0);
        let before = report["previous_timeseries"].as_array().unwrap();
        assert_eq!(before.len(), 24);
        assert_eq!(before[0]["ts"], t0 - 86_400);
        assert!(before.iter().all(|p| p["visitors"] == 0));
        // Live at t0 + 120: the window starts 28 minutes before t0.
        assert_eq!(report["live"]["visitors"], 3);
        let minutes = report["live"]["minutes"].as_array().unwrap();
        assert_eq!(minutes.len(), 30);
        assert_eq!((minutes[27].clone(), minutes[28].clone(), minutes[29].clone()), (json!(0), json!(1), json!(1)));
        let only = a.report(&q, t0, Some(&["page".to_string()])).await.unwrap();
        assert_eq!(only["breakdowns"].as_object().unwrap().len(), 1);

        // Sessions, newest first, with their steps in order.
        let list = a.sessions(&q, SessionKind::All, None, 50).await.unwrap();
        assert_eq!(list["counts"], json!({"all": 4, "bounced": 2, "engaged": 2, "events": 1}));
        let items = list["items"].as_array().unwrap();
        let starts: Vec<_> = items.iter().map(|i| i["start"].as_i64().unwrap() - t0).collect();
        assert_eq!(starts, vec![90 + 31 * 60, 120, 60, 0]);
        let first = &items[3];
        assert_eq!(first["source"], "Google");
        assert_eq!(first["end"].as_i64().unwrap() - t0, 90);
        assert_eq!(first["entry"], "/");
        assert_eq!(first["exit"], "/pricing");
        assert!(first["visitor"].is_string());
        let paths: Vec<_> = first["steps"].as_array().unwrap().iter().map(|s| s["path"].clone()).collect();
        assert_eq!(paths, vec![json!("/"), json!("/pricing")]);
        let names: Vec<_> = items[2]["steps"].as_array().unwrap().iter().map(|s| s["name"].clone()).collect();
        assert_eq!(names, vec![json!("pageview"), json!("signup")]);
        assert!(list["cursor"].is_null());
        // Two pages of two.
        let one = a.sessions(&q, SessionKind::All, None, 2).await.unwrap();
        let cursor = one["cursor"].as_str().unwrap().to_string();
        let (ts, id) = cursor.split_once(':').unwrap();
        let two = a.sessions(&q, SessionKind::All, Some((ts.parse().unwrap(), id.parse().unwrap())), 2).await.unwrap();
        let ids = |v: &Value| v["items"].as_array().unwrap().iter().map(|i| i["id"].as_i64().unwrap()).collect::<Vec<_>>();
        let all_ids: Vec<_> = ids(&one).into_iter().chain(ids(&two)).collect();
        assert_eq!(all_ids, ids(&list));
        assert!(two["cursor"].is_null());
        let bounced = a.sessions(&q, SessionKind::Bounced, None, 50).await.unwrap();
        assert_eq!(bounced["items"].as_array().unwrap().len(), 2);
        let with = a.sessions(&q, SessionKind::WithEvents, None, 50).await.unwrap();
        assert_eq!(with["items"].as_array().unwrap().len(), 1);
        let google = a.sessions(&g, SessionKind::All, None, 50).await.unwrap();
        assert_eq!(google["items"].as_array().unwrap().len(), 1);
        assert_eq!(google["counts"]["all"], 1);

        let recent = a.recent_events(&q, 50).await.unwrap();
        assert_eq!(recent.len(), 1);
        assert_eq!((recent[0]["name"].clone(), recent[0]["path"].clone()), (json!("signup"), json!("/pricing")));

        a.forget_app("site").await.unwrap();
        assert_eq!(a.totals(&q, q.from, q.to).await.unwrap().visits, 0);

        // The same visitor right after the delete starts a new visit; the
        // writer must not attach it to the deleted one it still remembers.
        a.record(hit("1.1.1.1", t0 + 3000, json!({"n":"pageview","u":"https://site.com/again","w":1920})));
        a.flush().await;
        let t = a.totals(&q, q.from, q.to).await.unwrap();
        assert_eq!((t.visitors, t.visits, t.pageviews), (1, 1, 1));
    }
}
