//! Deploy and run jobs. Each runs on its own task; a panic still marks the row failed.

use std::collections::HashMap;
use std::path::PathBuf;

use anyhow::Context;

use crate::builder::BuildRequest;
use crate::db;
use crate::events::JobKind;
use crate::source::CheckoutRequest;
use crate::Core;

/// Run commands get this long before the guest is interrupted.
pub const RUN_TIMEOUT_MS: u64 = 10 * 60 * 1000;

#[derive(Clone, Debug, Default)]
pub struct SourceSpec {
    /// Source id from `[sources]`; empty = default.
    pub source: Option<String>,
    /// Filesystem path (filesystem source).
    pub path: Option<String>,
    pub repo: Option<String>,
    pub git_ref: Option<String>,
    pub root: Option<String>,
    pub token: Option<String>,
}

impl SourceSpec {
    pub fn label(&self) -> String {
        match (&self.path, &self.repo) {
            (Some(path), _) => format!("filesystem:{path}"),
            (_, Some(repo)) => {
                let r = self.git_ref.as_deref().unwrap_or("main");
                match self.root.as_deref().filter(|r| !r.is_empty()) {
                    Some(root) => format!("github:{repo}@{r}:{root}"),
                    None => format!("github:{repo}@{r}"),
                }
            }
            _ => "unknown".into(),
        }
    }
}

pub struct DeployJob {
    pub deploy_id: String,
    pub org_id: String,
    pub app_id: String,
    pub source: SourceSpec,
    /// Project already on disk (an uploaded archive). Skips checkout; removed after
    /// unless [`DeployJob::keep_prepared`] is set.
    pub prepared: Option<PathBuf>,
    /// Operator-owned source (a system app). Do not delete `prepared`.
    pub keep_prepared: bool,
    pub env: Option<HashMap<String, String>>,
    pub server: Option<String>,
    pub ui: Option<String>,
}

pub struct RunJob {
    pub run_id: String,
    pub app_id: String,
    /// Arguments passed to the guest command entrypoint.
    pub args: Vec<String>,
}

pub fn spawn_deploy(core: Core, job: DeployJob) {
    tokio::spawn(async move {
        let deploy_id = job.deploy_id.clone();
        let app_id = job.app_id.clone();
        let db = core.db.clone();
        let events = core.events.clone();
        let live_logs = core.live_logs.clone();
        let prepared = job.prepared.clone();
        let keep_prepared = job.keep_prepared;
        let joined = tokio::spawn(async move {
            let _guard = core.build_lock.clone().lock_owned().await;
            tracing::info!(app_id = %job.app_id, deploy_id = %job.deploy_id, "deploy starting");
            db::mark_deploy_building(&core.db, &job.deploy_id).await?;
            core.events
                .status(JobKind::Deploy, &job.deploy_id, &job.app_id, "building");
            run_deploy(&core, &job).await
        })
        .await;
        if let Some(dir) = prepared {
            if !keep_prepared {
                let _ = tokio::fs::remove_dir_all(dir).await;
            }
        }
        let err = match joined {
            Ok(Ok(())) => None,
            Ok(Err(e)) => Some(format!("{e:#}")),
            Err(join_err) => Some(format!("deploy task crashed: {join_err}")),
        };
        if let Some(msg) = err {
            tracing::warn!(app_id = %app_id, deploy_id = %deploy_id, "deploy failed: {msg}");
            let stored = crate::deploy_error::format_for_storage(&msg);
            if let Err(e) = db::mark_deploy_failed(&db, &deploy_id, &stored).await {
                tracing::error!("mark deploy {deploy_id} failed: {e:#}");
            }
            events.log(JobKind::Deploy, &deploy_id, &app_id, &msg);
            events.status(JobKind::Deploy, &deploy_id, &app_id, "failed");
        }
        live_logs.clear(&deploy_id);
    });
}

async fn run_deploy(core: &Core, job: &DeployJob) -> anyhow::Result<()> {
    if let Some(env) = &job.env {
        core.set_env(&job.app_id, env.clone()).await?;
    }
    let work = core.work_dir(&job.org_id, &job.app_id);
    let stage = work.join(format!("stage-{}", job.deploy_id));
    let result = async {
        if let Some(root) = &job.prepared {
            if !job.keep_prepared {
                return deploy_project(core, job, root, &stage).await;
            }
            // An operator's source (the dashboard in /opt/lacho) belongs to
            // root, and a build writes beside its files (node_modules,
            // target): it is built from a copy in the app's work folder.
            let copy = work.join("source");
            let _ = tokio::fs::remove_dir_all(&copy).await;
            copy_source(root, &copy)
                .await
                .with_context(|| format!("copy {}", root.display()))?;
            let built = deploy_project(core, job, &copy, &stage).await;
            return built;
        }
        let checkout_dest = work.join("checkout");
        let checkout = core
            .config
            .sources
            .checkout(CheckoutRequest {
                source_id: job.source.source.as_deref().unwrap_or(""),
                path: job.source.path.as_deref(),
                repo: job.source.repo.as_deref(),
                git_ref: job.source.git_ref.as_deref(),
                root: job.source.root.as_deref(),
                token: job.source.token.as_deref(),
                dest: Some(checkout_dest.as_path()),
            })
            .await
            .context("checkout")?;
        deploy_project(core, job, &checkout.project_root, &stage).await
    }
    .await;
    let _ = tokio::fs::remove_dir_all(&stage).await;
    result
}

/// `src` into `dst`, without its installed packages and git history (a
/// build installs its own). `dist`, `target` and the like stay: an upload
/// may bring its app already built there.
async fn copy_source(src: &std::path::Path, dst: &std::path::Path) -> anyhow::Result<()> {
    fn copy(src: &std::path::Path, dst: &std::path::Path) -> anyhow::Result<()> {
        std::fs::create_dir_all(dst).with_context(|| format!("create {}", dst.display()))?;
        for entry in std::fs::read_dir(src).with_context(|| format!("read {}", src.display()))? {
            let entry = entry?;
            let name = entry.file_name();
            if matches!(name.to_str(), Some("node_modules" | ".git")) {
                continue;
            }
            let ty = entry.file_type()?;
            let to = dst.join(&name);
            if ty.is_dir() {
                copy(&entry.path(), &to)?;
            } else if ty.is_file() {
                std::fs::copy(entry.path(), &to).with_context(|| format!("copy {}", entry.path().display()))?;
            }
        }
        Ok(())
    }
    let (src, dst) = (src.to_path_buf(), dst.to_path_buf());
    tokio::task::spawn_blocking(move || copy(&src, &dst)).await.context("copy task panicked")?
}

/// Build `project_root` into a stage and make it the live release.
pub async fn deploy_project(
    core: &Core,
    job: &DeployJob,
    project_root: &std::path::Path,
    stage: &PathBuf,
) -> anyhow::Result<()> {
    let _ = tokio::fs::remove_dir_all(stage).await;
    tokio::fs::create_dir_all(stage)
        .await
        .with_context(|| format!("create {}", stage.display()))?;
    let env = core.env_values(&job.app_id).await?;
    let started = std::time::Instant::now();
    let logs = core.live_logs.clone();
    let events = core.events.clone();
    let deploy_id = job.deploy_id.clone();
    let app_for_log = job.app_id.clone();
    let on_log = move |line: &str| {
        logs.append(&deploy_id, line);
        events.log(
            crate::events::JobKind::Deploy,
            &deploy_id,
            &app_for_log,
            line,
        );
    };
    on_log("build started");
    let built = core
        .builder
        .build(BuildRequest {
            org_id: &job.org_id,
            app_id: &job.app_id,
            deploy_id: &job.deploy_id,
            project_root,
            stage,
            env: &env,
            server: job.server.as_deref(),
            ui: job.ui.as_deref(),
            on_log: Some(&on_log),
        })
        .await;
    let app_id = job.app_id.clone();
    let build_ms = started.elapsed().as_millis() as u64;
    let _ = core
        .rt(move |rt| {
            rt.record_build(&app_id, build_ms);
            Ok(())
        })
        .await;
    let built = built?;
    let static_dir = stage.join("static");
    let static_routes = if static_dir.is_dir() {
        let routes = crate::assets::discover_static_routes(&static_dir).await?;
        if let (Some(cdn), true) = (&core.config.cdn, built.cdn) {
            publish_cdn(core, job, cdn, &static_dir, &routes).await;
        }
        crate::assets::precompress_assets(&static_dir).await?;
        routes
    } else {
        Vec::new()
    };
    let (app, deploy_id, stage_dir, opts) = (
        job.app_id.clone(),
        job.deploy_id.clone(),
        stage.clone(),
        built.options,
    );
    let manifest = core
        .rt(move |rt| rt.deploy(&app, &deploy_id, &stage_dir, &opts))
        .await?;
    let release = core
        .runtime
        .current_release(&job.app_id)
        .map(|p| p.display().to_string())
        .unwrap_or_default();
    db::mark_deploy_live(
        &core.db,
        &job.deploy_id,
        &job.app_id,
        &release,
        Some(&static_routes),
    )
    .await?;
    for line in built.log.lines() {
        core.runtime.log(&job.app_id, "info", "build", line);
        core.events
            .log(JobKind::Deploy, &job.deploy_id, &job.app_id, line);
    }
    core.reconcile_routes().await?;
    core.events
        .status(JobKind::Deploy, &job.deploy_id, &job.app_id, "live");
    tracing::info!(
        app_id = %job.app_id,
        deploy_id = %job.deploy_id,
        guest = manifest.guest.is_some(),
        static_files = static_routes.len(),
        ms = started.elapsed().as_millis() as u64,
        "deploy live"
    );
    Ok(())
}

/// A failed upload leaves pages pointing at the origin, which serves every file.
async fn publish_cdn(
    core: &Core,
    job: &DeployJob,
    cdn: &crate::cdn::CdnConfig,
    static_dir: &std::path::Path,
    routes: &[String],
) {
    let line = match cdn
        .publish(&reqwest::Client::new(), &job.app_id, static_dir, routes)
        .await
    {
        Ok(p) => format!(
            "cdn: {} uploaded, {} already there, {} pages rewritten",
            p.uploaded, p.skipped, p.rewritten_pages
        ),
        Err(e) => format!("cdn: upload failed, serving assets from origin: {e:#}"),
    };
    core.runtime.log(&job.app_id, "info", "build", &line);
    core.events
        .log(JobKind::Deploy, &job.deploy_id, &job.app_id, &line);
}

pub fn spawn_run(core: Core, job: RunJob) {
    tokio::spawn(async move {
        let run_id = job.run_id.clone();
        let app_id = job.app_id.clone();
        let db = core.db.clone();
        let events = core.events.clone();
        let joined = tokio::spawn(async move {
            db::mark_run_running(&core.db, &job.run_id).await?;
            core.events
                .status(JobKind::Run, &job.run_id, &job.app_id, "running");
            let input = serde_json::to_vec(&job.args)?;
            let app = job.app_id.clone();
            let out = core
                .rt(move |rt| {
                    rt.run_command(&app, &input, RUN_TIMEOUT_MS)
                        .map_err(|e| anyhow::anyhow!("{e}"))
                })
                .await?;
            Ok::<_, anyhow::Error>(decode_command_output(&out))
        })
        .await;
        let (status, finished) = match joined {
            Ok(Ok((code, log))) => {
                let status = if code == 0 { "succeeded" } else { "failed" };
                let err = (code != 0).then(|| format!("command exited with status {code}"));
                for line in log.lines() {
                    events.log(JobKind::Run, &run_id, &app_id, line);
                }
                (
                    status,
                    db::mark_run_finished(&db, &run_id, status, Some(code), &log, err.as_deref())
                        .await,
                )
            }
            Ok(Err(e)) => {
                let msg = format!("{e:#}");
                let stored = crate::deploy_error::format_for_storage(&msg);
                events.log(JobKind::Run, &run_id, &app_id, &msg);
                (
                    "failed",
                    db::mark_run_finished(&db, &run_id, "failed", None, &stored, Some(&msg)).await,
                )
            }
            Err(join_err) => {
                let msg = format!("run task crashed: {join_err}");
                (
                    "failed",
                    db::mark_run_finished(&db, &run_id, "failed", None, &msg, Some(&msg)).await,
                )
            }
        };
        if let Err(e) = finished {
            tracing::error!("mark run {run_id} finished: {e:#}");
        }
        events.status(JobKind::Run, &run_id, &app_id, status);
    });
}

/// The command entrypoint answers with a guest-io response: 200 = exit 0.
fn decode_command_output(out: &[u8]) -> (i32, String) {
    match lacho_guest_io::parse_response(out) {
        Ok((status, _, body, _)) => {
            let code = if status == 200 { 0 } else { 1 };
            (code, String::from_utf8_lossy(&body).into_owned())
        }
        Err(e) => (1, format!("invalid command output: {e}")),
    }
}

/// Split a command line into arguments, honouring single and double quotes.
pub fn split_command(line: &str) -> anyhow::Result<Vec<String>> {
    let mut args = Vec::new();
    let mut cur = String::new();
    let mut quote: Option<char> = None;
    let mut in_arg = false;
    let mut chars = line.chars();
    while let Some(c) = chars.next() {
        match (quote, c) {
            (Some(q), c) if c == q => quote = None,
            (Some('"'), '\\') => {
                if let Some(n) = chars.next() {
                    cur.push(n);
                }
            }
            (Some(_), c) => cur.push(c),
            (None, '\'' | '"') => {
                quote = Some(c);
                in_arg = true;
            }
            (None, '\\') => {
                if let Some(n) = chars.next() {
                    cur.push(n);
                    in_arg = true;
                }
            }
            (None, c) if c.is_whitespace() => {
                if in_arg {
                    args.push(std::mem::take(&mut cur));
                    in_arg = false;
                }
            }
            (None, c) => {
                cur.push(c);
                in_arg = true;
            }
        }
    }
    if quote.is_some() {
        anyhow::bail!("unterminated quote in command");
    }
    if in_arg {
        args.push(cur);
    }
    Ok(args)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splits_quoted_args() {
        assert_eq!(
            split_command(r#"migrate --name "add users" 'x y' a\ b"#).unwrap(),
            ["migrate", "--name", "add users", "x y", "a b"]
        );
        assert_eq!(split_command(r#"seed """#).unwrap(), ["seed", ""]);
        assert!(split_command("a 'b").is_err());
        assert!(split_command("   ").unwrap().is_empty());
    }

    #[test]
    fn labels_sources() {
        let s = SourceSpec {
            repo: Some("acme/web".into()),
            git_ref: Some("main".into()),
            root: Some("apps/site".into()),
            ..Default::default()
        };
        assert_eq!(s.label(), "github:acme/web@main:apps/site");
        let p = SourceSpec {
            path: Some("/srv/app".into()),
            ..Default::default()
        };
        assert_eq!(p.label(), "filesystem:/srv/app");
    }
}
