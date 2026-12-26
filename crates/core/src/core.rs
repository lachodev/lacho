use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, RwLock};

use anyhow::Context;
use lacho_runtime::{AppLimits, Runtime, UsageLimits};
use serde_json::Value;
use sqlx::SqlitePool;
use tokio::sync::Mutex;

use crate::builder::{Builder, PrebuiltBuilder};
use crate::certs::{build_cert_issuer, CertIssuer};
use crate::config::Config;
use crate::db::{self, AppKind};
use crate::dns::{DnsChecker, HickoryDnsChecker};
use crate::dns01::{spawn_acme_dns, Dns01Publisher, MemoryDns01Publisher};
use crate::edge_state::{EdgeState, Route, Site};
use crate::events::{Events, LiveLogs};
use crate::extensions::Extensions;
use crate::limits::{self, Scope};
use crate::plugins::{HookMap, Surface};

/// Org that owns the apps declared in `lacho.toml`.
pub const SYSTEM_ORG_ID: &str = "system";

/// Everything the control plane owns. Cheap to clone.
#[derive(Clone)]
pub struct Core {
    pub db: SqlitePool,
    pub config: Arc<Config>,
    /// Operator Bearer. Updated when a platform backup is restored.
    platform_key: Arc<RwLock<String>>,
    pub runtime: Runtime,
    pub edge: EdgeState,
    /// Built-in web analytics (`{data_dir}/analytics.db`).
    pub analytics: crate::analytics::Analytics,
    pub dns: Arc<dyn DnsChecker>,
    pub certs: Arc<dyn CertIssuer>,
    pub builder: Arc<dyn Builder>,
    pub events: Events,
    pub live_logs: LiveLogs,
    pub extensions: Extensions,
    /// Filled when the API router collects plugin registrations.
    pub surface: Arc<Surface>,
    /// Operations and HTTP-only entries the plugins registered.
    pub api_ops: Arc<Vec<crate::api::op::Op>>,
    pub http_ops: Arc<Vec<Value>>,
    /// In-process interceptors, keyed by the event name the plugin chose.
    pub native_hooks: Arc<HookMap>,
    /// Listen addresses and builder switches. Empty until the binary sets them.
    pub host: HostInfo,
    /// One build at a time; one open deploy per app is enforced by the schema.
    pub(crate) build_lock: Arc<Mutex<()>>,
}

/// Host settings safe to show. No keys, tokens, or secret paths.
#[derive(Clone, Debug, Default)]
pub struct HostInfo {
    pub listen_api: Option<String>,
    pub listen_http: Option<String>,
    pub listen_https: Option<String>,
    pub redirect_https: bool,
    pub rust: bool,
    pub go: bool,
}

impl Core {
    /// Open the state DB (it must be migrated), wire TLS issuance to the edge
    /// state, and bring the runtime in line with the DB.
    pub async fn open(config: Config, runtime: Runtime) -> anyhow::Result<Self> {
        let db = db::connect_db(&config.database_url()).await?;
        let edge = EdgeState::new();
        let dns01: Option<Arc<dyn Dns01Publisher>> = match config.acme_dns_listen {
            Some(addr) => {
                let store = Arc::new(MemoryDns01Publisher::new());
                spawn_acme_dns(store.clone(), addr, &config.public_base);
                Some(store)
            }
            None => None,
        };
        let certs = build_cert_issuer(
            &config.tls_mode,
            config.acme.clone(),
            Arc::new(edge.clone()),
            dns01,
        )?;
        let platform_key = Arc::new(RwLock::new(config.platform_key.clone()));
        let analytics = crate::analytics::Analytics::open(&config.data_dir).await?;
        let core = Core {
            analytics,
            dns: Arc::new(HickoryDnsChecker::new(&config.dns_nameservers)),
            db,
            config: Arc::new(config),
            platform_key,
            runtime,
            edge,
            certs,
            builder: Arc::new(PrebuiltBuilder),
            events: Events::new(),
            live_logs: LiveLogs::default(),
            extensions: Extensions::new(),
            surface: Arc::new(Surface::default()),
            api_ops: Arc::new(Vec::new()),
            http_ops: Arc::new(Vec::new()),
            native_hooks: Arc::new(HookMap::new()),
            host: HostInfo::default(),
            build_lock: Arc::new(Mutex::new(())),
        };
        let n = db::fail_interrupted_deploys(&core.db).await?;
        if n > 0 {
            tracing::info!("marked {n} interrupted deploy(s) as failed");
        }
        let n = db::fail_interrupted_runs(&core.db).await?;
        if n > 0 {
            tracing::info!("marked {n} interrupted run(s) as failed");
        }
        core.ensure_system_apps().await?;
        core.reconcile_runtime().await?;
        core.reconcile_routes().await?;
        crate::tls::load_stored_certs(&core).await?;
        core.attach_api_origin();
        Ok(core)
    }

    pub fn with_builder(mut self, builder: Arc<dyn Builder>) -> Self {
        self.builder = builder;
        self.attach_api_origin();
        self
    }

    pub fn with_extensions(mut self, extensions: Extensions) -> Self {
        self.extensions = extensions;
        self
    }

    /// Run plugin interceptors for `event`. No listeners allows the call.
    pub fn intercept(&self, event: &str, left: &str, right: &str) -> Result<(), String> {
        if let Some(hooks) = self.native_hooks.get(event) {
            for hook in hooks {
                hook(left, right)?;
            }
        }
        self.extensions.call(event, left, right)
    }

    pub fn platform_key(&self) -> String {
        self.platform_key.read().expect("platform key").clone()
    }

    pub(crate) fn set_platform_key(&self, key: String) {
        *self.platform_key.write().expect("platform key") = key;
    }

    pub fn with_host(mut self, host: HostInfo) -> Self {
        self.host = host;
        // The dashboard reaches /v1 through the origin registered earlier.
        self.attach_api_origin();
        self
    }

    /// Start TLS issuance and renewal loops.
    pub fn spawn_background(&self) {
        crate::tls::spawn_loops(self.clone());
        crate::backup::spawn_scheduler(self.clone());
    }

    /// Run a blocking runtime call off the async workers.
    pub async fn rt<R, F>(&self, f: F) -> anyhow::Result<R>
    where
        F: FnOnce(&Runtime) -> anyhow::Result<R> + Send + 'static,
        R: Send + 'static,
    {
        let rt = self.runtime.clone();
        tokio::task::spawn_blocking(move || f(&rt))
            .await
            .context("runtime task panicked")?
    }

    pub fn work_dir(&self, org_id: &str, app_id: &str) -> PathBuf {
        self.config.data_dir.join("work").join(org_id).join(app_id)
    }

    /// The one stored folder upload for an app. A new upload replaces it.
    pub fn snapshot_dir(&self, org_id: &str, app_id: &str) -> PathBuf {
        self.work_dir(org_id, app_id).join("snapshot")
    }

    pub fn has_snapshot(&self, org_id: &str, app_id: &str) -> bool {
        self.snapshot_dir(org_id, app_id).is_dir()
    }

    /// Move `src` into the app's snapshot. Caller holds [`Core::build_lock`] so a
    /// build is not reading the previous tree.
    pub async fn install_snapshot(
        &self,
        org_id: &str,
        app_id: &str,
        src: &std::path::Path,
    ) -> anyhow::Result<PathBuf> {
        let dest = self.snapshot_dir(org_id, app_id);
        if dest.exists() {
            tokio::fs::remove_dir_all(&dest)
                .await
                .with_context(|| format!("replace snapshot {}", dest.display()))?;
        }
        if let Some(parent) = dest.parent() {
            tokio::fs::create_dir_all(parent).await?;
        }
        tokio::fs::rename(src, &dest)
            .await
            .with_context(|| format!("store snapshot {}", dest.display()))?;
        Ok(dest)
    }

    // ------------------------------------------------------------------
    // Startup reconciliation
    // ------------------------------------------------------------------

    async fn ensure_system_apps(&self) -> anyhow::Result<()> {
        if self.config.system_apps.is_empty() {
            return Ok(());
        }
        sqlx::query("INSERT INTO orgs (id, name) VALUES (?, 'Lacho') ON CONFLICT(id) DO NOTHING")
            .bind(SYSTEM_ORG_ID)
            .execute(&self.db)
            .await?;
        for app in &self.config.system_apps {
            if db::org_id_for_app(&self.db, &app.app_id).await?.is_some() {
                sqlx::query("UPDATE apps SET kind = 'system', name = ? WHERE app_id = ?")
                    .bind(&app.name)
                    .bind(&app.app_id)
                    .execute(&self.db)
                    .await?;
                continue;
            }
            let created = db::create_app(
                &self.db,
                SYSTEM_ORG_ID,
                &app.app_id,
                &app.name,
                &crate::state::merge_policy(None),
                &self.config.public_host_for_app(&app.app_id),
                &self.config.public_url_for_app(&app.app_id),
                AppKind::System,
            )
            .await?;
            tracing::info!(app_id = %created.app_id, "system app created");
        }
        Ok(())
    }

    /// Deploy each system app from its configured source when it has no
    /// release yet, or when its release cannot run on this runtime (built by
    /// an older Lacho in a format this one does not load).
    pub async fn deploy_system_apps(&self) -> anyhow::Result<()> {
        for app in &self.config.system_apps {
            let Some(source) = &app.source else {
                continue;
            };
            if !source.is_dir() {
                tracing::warn!(
                    app_id = %app.app_id,
                    path = %source.display(),
                    "system app source is missing; skip first deploy"
                );
                continue;
            }
            let stored = db::get_app(&self.db, SYSTEM_ORG_ID, &app.app_id, &self.config).await?;
            // A built package (the dashboard in the .deb) names the Lacho that
            // built it. The label carries that name, so an upgrade that ships
            // a new package deploys it; a source folder keeps its first deploy.
            let label = match crate::package::read(source) {
                Ok(Some(p)) => format!("filesystem:{}#{}", source.display(), p.lacho),
                _ => format!("filesystem:{}", source.display()),
            };
            let live_label = match &stored.current_deploy_id {
                Some(id) => db::get_deploy(&self.db, id).await.ok().map(|d| d.source),
                None => None,
            };
            if stored.current_deploy_id.is_some() && live_label.as_deref() == Some(label.as_str()) {
                let app_id = app.app_id.clone();
                match self.rt(move |rt| rt.current_release_loads(&app_id)).await {
                    Ok(()) => continue,
                    Err(e) => tracing::warn!(
                        app_id = %app.app_id,
                        "system app release does not load on this runtime ({e:#}); deploying it again from its source"
                    ),
                }
            }
            let deploy_id = uuid::Uuid::new_v4().to_string();
            let job = crate::jobs::DeployJob {
                deploy_id: deploy_id.clone(),
                org_id: stored.org_id.clone(),
                app_id: stored.app_id.clone(),
                source: crate::jobs::SourceSpec {
                    source: Some("filesystem".into()),
                    path: Some(source.display().to_string()),
                    ..Default::default()
                },
                prepared: Some(source.clone()),
                keep_prepared: true,
                env: None,
                server: None,
                ui: None,
            };
            match db::insert_deploy(&self.db, &deploy_id, &stored.app_id, &label).await? {
                db::InsertDeploy::AlreadyOpen(open) => {
                    tracing::info!(app_id = %stored.app_id, deploy_id = %open.id, "system app deploy already running");
                    self.system_app_went_live(&stored.app_id, &open.id).await;
                }
                db::InsertDeploy::Created => {
                    self.events.status(
                        crate::events::JobKind::Deploy,
                        &deploy_id,
                        &stored.app_id,
                        "queued",
                    );
                    tracing::info!(app_id = %stored.app_id, deploy_id = %deploy_id, path = %source.display(), "system app deploy");
                    crate::jobs::spawn_deploy(self.clone(), job);
                    self.system_app_went_live(&stored.app_id, &deploy_id).await;
                }
            }
        }
        Ok(())
    }

    /// Wait for a system app's deploy. One that fails is logged, and the
    /// server starts without the app: the API stays up, so the operator can
    /// deploy it (a server without Rust gets a built package).
    async fn system_app_went_live(&self, app_id: &str, deploy_id: &str) {
        if let Err(e) = self.wait_deploy(deploy_id).await {
            tracing::error!(
                app_id = %app_id,
                "system app is not deployed ({e:#}); the server runs without it until it is"
            );
        }
    }

    async fn wait_deploy(&self, deploy_id: &str) -> anyhow::Result<()> {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(600);
        loop {
            let d = db::get_deploy(&self.db, deploy_id).await?;
            if d.status == "live" {
                return Ok(());
            }
            if crate::events::is_terminal(&d.status) {
                anyhow::bail!(
                    "system app deploy {deploy_id} {}: {}",
                    d.status,
                    d.error_message.as_deref().unwrap_or("no error")
                );
            }
            if std::time::Instant::now() > deadline {
                anyhow::bail!("system app deploy {deploy_id} timed out");
            }
            tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        }
    }

    /// Bind every app to its org, install env keys, apply policies and limits.
    pub(crate) async fn reconcile_runtime(&self) -> anyhow::Result<()> {
        let rows: Vec<(String, String, Option<String>, Option<String>)> =
            sqlx::query_as("SELECT app_id, org_id, limits_json, env_key FROM apps")
                .fetch_all(&self.db)
                .await?;
        let org_limits = limits::list(&self.db, Scope::Org).await?;
        let app_limits = limits::list(&self.db, Scope::App).await?;
        self.rt(move |rt| {
            for (org_id, l) in org_limits {
                rt.set_org_limits(&org_id, l.limits)?;
            }
            for (app_id, org_id, policy, env_key) in rows {
                rt.bind_app(&app_id, &org_id)?;
                if let Some(key) = env_key.filter(|k| !k.is_empty()) {
                    rt.install_env_key(&app_id, &key)?;
                }
                let policy: Value = policy
                    .as_deref()
                    .map(serde_json::from_str)
                    .transpose()?
                    .unwrap_or(Value::Null);
                rt.set_policy(&app_id, &runtime_policy(&policy)?)?;
            }
            for (app_id, l) in app_limits {
                rt.set_app_limits(&app_id, l.limits)?;
            }
            Ok(())
        })
        .await
    }

    pub async fn reconcile_routes(&self) -> anyhow::Result<()> {
        let mut rows = db::list_routing_snapshot(&self.db).await?;
        for app in &self.config.system_apps {
            let static_routes = db::app_static_routes(&self.db, &app.app_id).await?;
            for host in &app.hosts {
                rows.push(db::RouteRow {
                    host: host.clone(),
                    app_id: app.app_id.clone(),
                    static_routes: static_routes.clone(),
                });
            }
        }
        let with_analytics = db::apps_with_analytics(&self.db).await?;
        let mut sites: HashMap<String, Arc<Site>> = HashMap::new();
        let mut routes = Vec::with_capacity(rows.len());
        for row in rows {
            let site = match sites.get(&row.app_id) {
                Some(s) => s.clone(),
                None => {
                    let mut site = self.site(&row.app_id, row.static_routes);
                    site.analytics = with_analytics.contains(&row.app_id);
                    let s = Arc::new(site);
                    sites.insert(row.app_id.clone(), s.clone());
                    s
                }
            };
            routes.push((
                row.host,
                Route {
                    app_id: row.app_id,
                    site,
                },
            ));
        }
        self.edge.reconcile(routes);
        Ok(())
    }

    fn site(&self, app_id: &str, files: Vec<String>) -> Site {
        let Some(manifest) = self.runtime.manifest(app_id).ok().flatten() else {
            return Site::default();
        };
        let guest = manifest.guest.is_some();
        let static_dir = self
            .runtime
            .current_release(app_id)
            .map(|r| r.join("static"))
            .filter(|_| manifest.static_dir);
        let files = match &static_dir {
            Some(dir) if guest => crate::assets::guest_static_files(dir, files),
            _ => files.into_iter().collect(),
        };
        Site {
            static_dir,
            files,
            guest,
            spa: manifest.spa,
            static_prefixes: manifest.static_prefixes,
            guest_prefixes: manifest.guest_prefixes,
            not_found: manifest
                .not_found
                .map(|p| format!("/{}", p.trim_start_matches('/'))),
            analytics: false,
        }
    }

    // ------------------------------------------------------------------
    // App lifecycle
    // ------------------------------------------------------------------

    /// Make a freshly created app runnable: org binding, env key, policy, route.
    pub async fn activate_app(
        &self,
        org_id: &str,
        app_id: &str,
        policy: &Value,
    ) -> anyhow::Result<()> {
        let env_key = db::app_env_key(&self.db, app_id).await?;
        let over = runtime_policy(policy)?;
        let (org, app) = (org_id.to_string(), app_id.to_string());
        self.rt(move |rt| {
            rt.bind_app(&app, &org)?;
            rt.install_env_key(&app, &env_key)?;
            rt.set_policy(&app, &over)
        })
        .await?;
        self.reconcile_routes().await
    }

    /// Validate and apply a stored policy blob. Addon changes restart the slot.
    pub async fn apply_policy(&self, app_id: &str, policy: &Value) -> anyhow::Result<()> {
        let over = runtime_policy(policy)?;
        let app = app_id.to_string();
        self.rt(move |rt| rt.set_policy(&app, &over)).await
    }

    pub async fn restart_app(&self, app_id: &str) -> anyhow::Result<()> {
        let app = app_id.to_string();
        self.rt(move |rt| {
            rt.reload(&app);
            Ok(())
        })
        .await
    }

    /// Remove addon data, runtime state, routes and certs. The DB row is the caller's.
    pub async fn remove_app_runtime(
        &self,
        app_id: &str,
        addon_kinds: Vec<String>,
    ) -> anyhow::Result<()> {
        let cert_hosts = db::list_app_cert_hostnames(&self.db, app_id).await?;
        let app = app_id.to_string();
        self.rt(move |rt| {
            for kind in &addon_kinds {
                rt.remove_addon_data(&app, kind)?;
            }
            rt.delete_app(&app)
        })
        .await?;
        for host in cert_hosts {
            self.edge.delete_cert(&host);
        }
        Ok(())
    }

    pub async fn remove_addon(&self, app_id: &str, kind: &str) -> anyhow::Result<()> {
        let (app, kind) = (app_id.to_string(), kind.to_string());
        self.rt(move |rt| rt.remove_addon_data(&app, &kind)).await
    }

    // ------------------------------------------------------------------
    // Env
    // ------------------------------------------------------------------

    pub async fn set_env(&self, app_id: &str, env: HashMap<String, String>) -> anyhow::Result<()> {
        let app = app_id.to_string();
        self.rt(move |rt| rt.set_env(&app, env).map(|_| ())).await
    }

    pub async fn delete_env(&self, app_id: &str, keys: Option<Vec<String>>) -> anyhow::Result<()> {
        let app = app_id.to_string();
        self.rt(move |rt| {
            let keys = match keys {
                Some(k) => k,
                None => rt.env_meta(&app)?.keys,
            };
            rt.delete_env(&app, &keys).map(|_| ())
        })
        .await
    }

    pub async fn env_meta(&self, app_id: &str) -> anyhow::Result<lacho_runtime::EnvMeta> {
        let app = app_id.to_string();
        self.rt(move |rt| rt.env_meta(&app)).await
    }

    pub async fn env_values(&self, app_id: &str) -> anyhow::Result<HashMap<String, String>> {
        let app = app_id.to_string();
        self.rt(move |rt| rt.env_values(&app)).await
    }

    // ------------------------------------------------------------------
    // Limits
    // ------------------------------------------------------------------

    pub async fn set_limits(
        &self,
        scope: Scope,
        id: &str,
        value: UsageLimits,
        locked: Option<bool>,
    ) -> anyhow::Result<limits::StoredLimits> {
        if scope == Scope::App {
            if let Some(org_id) = db::org_id_for_app(&self.db, id).await? {
                let org = limits::get(&self.db, Scope::Org, &org_id).await?;
                let over = value.exceeds(&org.limits);
                if !over.is_empty() {
                    anyhow::bail!("app limit exceeds org limit: {}", over.join(", "));
                }
            }
        }
        let stored = limits::put(&self.db, scope, id, &value, locked).await?;
        let id = id.to_string();
        let l = stored.limits.clone();
        self.rt(move |rt| match scope {
            Scope::Org => rt.set_org_limits(&id, l),
            Scope::App => rt.set_app_limits(&id, l),
        })
        .await?;
        Ok(stored)
    }
}

/// The stored policy blob is the runtime's `AppLimits` JSON.
pub fn runtime_policy(policy: &Value) -> anyhow::Result<AppLimits> {
    if policy.is_null() {
        return Ok(AppLimits::default());
    }
    let mut policy = policy.clone();
    if let Some(obj) = policy.as_object_mut() {
        obj.remove("state");
    }
    serde_json::from_value(policy).context("invalid limits")
}
