//! Addon backups. The destination is a folder or an S3-compatible bucket.
//!
//! A backup copies one app's addon directories after the live addon has
//! flushed them. Restore replaces those directories and drops memory images
//! so the next wake reads the restored files.

use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};
use chrono::{DateTime, SecondsFormat, Utc};
use serde_json::{json, Value};

use crate::s3::{BackupS3, BackupStore};
use crate::Core;

const KINDS: &[&str] = &["sqlite", "postgres", "valkey"];
/// Off, hour, 6 hours, day, week.
pub const INTERVALS: &[u64] = &[0, 3600, 21600, 86400, 604800];
/// `0` keeps every backup. Any other value is how many of the newest to keep.
pub const MAX_KEEP: u64 = 100;

#[derive(Clone, Debug)]
pub struct BackupRecord {
    pub id: String,
    pub addons: Vec<String>,
}

impl Core {
    pub async fn backup_app(&self, app_id: &str, addon: Option<&str>) -> Result<BackupRecord> {
        self.require_backup()?;
        let kinds = resolve_kinds(addon)?;
        let app = app_id.to_string();
        let id = stamp();
        let stage = self.stage(&format!("apps/{app}/{id}"))?;
        let dest = stage.path.clone();
        let copied = self
            .rt({
                let kinds = kinds.clone();
                let dest = dest.clone();
                let app = app.clone();
                move |rt| rt.exclusive(&app, false, |dir| copy_kinds(dir, &dest, &kinds))
            })
            .await?;
        if copied.is_empty() {
            let _ = fs::remove_dir_all(&dest);
            bail!("no addon data to back up");
        }
        write_manifest(&dest, &app, &id, &copied)?;
        self.publish_stage(&stage).await?;
        for kind in &copied {
            self.prune_target(&app_target(&app, kind)?).await?;
        }
        Ok(BackupRecord { id, addons: copied })
    }

    pub async fn list_backups(&self, app_id: &str) -> Result<Vec<BackupRecord>> {
        if let Some(s3) = self.s3() {
            return remote_records(s3, &format!("apps/{app_id}")).await;
        }
        self.list_dir(&self.backup_root()?.join("apps").join(app_id))
            .await
    }

    async fn list_dir(&self, dir: &Path) -> Result<Vec<BackupRecord>> {
        Ok(backup_records(dir))
    }

    pub async fn restore_app(
        &self,
        app_id: &str,
        id: &str,
        addon: Option<&str>,
    ) -> Result<BackupRecord> {
        if !valid_id(id) {
            bail!("unknown backup");
        }
        self.require_backup()?;
        let stage = self.open_stamp(&format!("apps/{app_id}/{id}")).await?;
        let src = stage.path.clone();
        let text = fs::read_to_string(src.join("manifest.json"))
            .with_context(|| format!("backup {id} not found"))?;
        let meta: Value = serde_json::from_str(&text).context("backup manifest")?;
        let saved = meta["addons"]
            .as_array()
            .map(|items| {
                items
                    .iter()
                    .filter_map(|v| v.as_str().map(str::to_string))
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        let kinds = match addon {
            Some(kind) => {
                let one = resolve_kinds(Some(kind))?;
                if !saved.iter().any(|k| k == &one[0]) {
                    bail!("backup {id} has no {kind} data");
                }
                one
            }
            None => saved.clone(),
        };
        let app = app_id.to_string();
        let id = id.to_string();
        self.rt({
            let kinds = kinds.clone();
            move |rt| {
                rt.exclusive(&app, true, |dir| {
                    restore_kinds(&src, dir, &kinds)?;
                    for kind in &kinds {
                        let _ = fs::remove_file(dir.join("image").join(format!("{kind}.snap")));
                    }
                    let _ = fs::remove_file(dir.join("image").join("guest.snap"));
                    Ok(())
                })
            }
        })
        .await?;
        Ok(BackupRecord { id, addons: kinds })
    }

    /// Consistent copy of the platform database, TLS material, and platform key.
    pub async fn backup_platform(&self) -> Result<String> {
        self.require_backup()?;
        let id = stamp();
        let stage = self.stage(&format!("platform/{id}"))?;
        let dest = stage.path.clone();
        fs::create_dir_all(&dest)?;
        let db_path = dest.join("lacho.db");
        let quoted = db_path.to_string_lossy().replace('\'', "''");
        sqlx::query(&format!("VACUUM INTO '{quoted}'"))
            .execute(&self.db)
            .await
            .context("backup platform database")?;
        if self.config.tls_dir().is_dir() {
            copy_dir(&self.config.tls_dir(), &dest.join("tls"))?;
        }
        let key = self.config.data_dir.join("platform.key");
        if key.is_file() {
            fs::copy(&key, dest.join("platform.key")).context("copy platform key")?;
        }
        write_manifest(&dest, "platform", &id, &["platform".into()])?;
        self.publish_stage(&stage).await?;
        self.prune_target("platform").await?;
        Ok(id)
    }

    pub async fn list_platform_backups(&self) -> Result<Vec<BackupRecord>> {
        if let Some(s3) = self.s3() {
            return remote_records(s3, "platform").await;
        }
        self.list_dir(&self.backup_root()?.join("platform")).await
    }

    /// Load a platform backup into this process. A later start does not load it again.
    pub async fn restore_platform(&self, id: &str) -> Result<()> {
        if !valid_id(id) {
            bail!("unknown backup");
        }
        self.require_backup()?;
        let stage = self.open_stamp(&format!("platform/{id}")).await?;
        let src = stage.path.clone();
        let db = src.join("lacho.db");
        if !db.is_file() {
            bail!("backup {id} not found");
        }
        copy_sqlite_into(&self.db, &db).await?;
        sqlx::query("PRAGMA wal_checkpoint(TRUNCATE)")
            .execute(&self.db)
            .await
            .context("checkpoint restored database")?;
        crate::db::migrate_db(&self.config.database_url()).await?;
        let tls = src.join("tls");
        if tls.is_dir() {
            let dest = self.config.tls_dir();
            let _ = fs::remove_dir_all(&dest);
            copy_dir(&tls, &dest)?;
        }
        let key = src.join("platform.key");
        if key.is_file() {
            let text = fs::read_to_string(&key)
                .context("read backup platform key")?
                .trim()
                .to_string();
            let dest = self.config.data_dir.join("platform.key");
            fs::copy(&key, &dest).context("restore platform key")?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                fs::set_permissions(&dest, fs::Permissions::from_mode(0o600)).ok();
            }
            self.set_platform_key(text);
        }
        crate::tls::load_stored_certs(self).await?;
        self.runtime.evict_all();
        self.reconcile_runtime().await?;
        self.reconcile_routes().await?;
        tracing::info!("restored platform backup {id}");
        Ok(())
    }

    pub async fn schedule(&self, target: &str) -> Result<(u64, Option<String>, u64)> {
        let row: Option<(i64, Option<String>, i64)> = sqlx::query_as(
            "SELECT every_secs, last_run, keep FROM backup_schedules WHERE target = ?",
        )
        .bind(target)
        .fetch_optional(&self.db)
        .await
        .context("read backup schedule")?;
        Ok(match row {
            Some((every, last, keep)) => (every.max(0) as u64, last, keep.max(0) as u64),
            None => (0, None, 0),
        })
    }

    pub async fn set_schedule(&self, target: &str, every_secs: u64, keep: u64) -> Result<()> {
        if !INTERVALS.contains(&every_secs) {
            bail!("schedule must be off, 1 hour, 6 hours, 1 day, or 7 days");
        }
        if keep > MAX_KEEP {
            bail!("keep must be 0 through {MAX_KEEP}");
        }
        if every_secs == 0 && keep == 0 {
            sqlx::query("DELETE FROM backup_schedules WHERE target = ?")
                .bind(target)
                .execute(&self.db)
                .await
                .context("clear backup schedule")?;
            return Ok(());
        }
        sqlx::query(
            "INSERT INTO backup_schedules (target, every_secs, last_run, keep) VALUES (?, ?, NULL, ?)
             ON CONFLICT(target) DO UPDATE SET every_secs = excluded.every_secs, keep = excluded.keep",
        )
        .bind(target)
        .bind(every_secs as i64)
        .bind(keep as i64)
        .execute(&self.db)
        .await
        .context("save backup schedule")?;
        self.prune_target(target).await?;
        Ok(())
    }

    pub async fn delete_app_backup(
        &self,
        app_id: &str,
        id: &str,
        addon: Option<&str>,
    ) -> Result<()> {
        if !valid_id(id) {
            bail!("unknown backup");
        }
        let kind = match addon {
            Some(kind) => Some(resolve_kinds(Some(kind))?.remove(0)),
            None => None,
        };
        if let Some(s3) = self.s3() {
            return remote_delete(s3, &format!("apps/{app_id}/{id}"), kind.as_deref()).await;
        }
        let dir = self.backup_root()?.join("apps").join(app_id).join(id);
        delete_stamp(&dir, kind.as_deref())
    }

    pub async fn delete_platform_backup(&self, id: &str) -> Result<()> {
        if !valid_id(id) {
            bail!("unknown backup");
        }
        if let Some(s3) = self.s3() {
            return remote_delete(s3, &format!("platform/{id}"), None).await;
        }
        let dir = self.backup_root()?.join("platform").join(id);
        delete_stamp(&dir, None)
    }

    async fn prune_target(&self, target: &str) -> Result<()> {
        if self.config.backup.is_none() {
            return Ok(());
        }
        let (_, _, keep) = self.schedule(target).await?;
        if let Some(s3) = self.s3() {
            return prune_remote(s3, target, keep).await;
        }
        let root = self.backup_root()?;
        if target == "platform" {
            return prune_tree(&root.join("platform"), None, keep);
        }
        if let Some((app, kind)) = target
            .strip_prefix("app/")
            .and_then(|rest| rest.split_once('/'))
        {
            if resolve_kinds(Some(kind)).is_ok() {
                prune_tree(&root.join("apps").join(app), Some(kind), keep)?;
            }
        }
        Ok(())
    }

    /// Run schedules that are due. Called from the process timer.
    pub async fn run_due_backups(&self) -> Result<()> {
        if self.config.backup.is_none() {
            return Ok(());
        }
        let rows: Vec<(String, i64, Option<String>)> = sqlx::query_as(
            "SELECT target, every_secs, last_run FROM backup_schedules WHERE every_secs > 0",
        )
        .fetch_all(&self.db)
        .await
        .context("list backup schedules")?;
        let now = Utc::now();
        for (target, every, last) in rows {
            if !due(every, last.as_deref(), now) {
                continue;
            }
            let result = if target == "platform" {
                self.backup_platform().await.map(|_| ())
            } else if let Some((app, kind)) = target
                .strip_prefix("app/")
                .and_then(|rest| rest.split_once('/'))
            {
                self.backup_app(app, Some(kind)).await.map(|_| ())
            } else {
                tracing::warn!("backup schedule ignored: {target}");
                continue;
            };
            match result {
                Ok(()) => {
                    sqlx::query("UPDATE backup_schedules SET last_run = ? WHERE target = ?")
                        .bind(now.to_rfc3339_opts(SecondsFormat::Secs, true))
                        .bind(&target)
                        .execute(&self.db)
                        .await
                        .context("record backup schedule")?;
                    tracing::info!("scheduled backup {target}");
                }
                Err(e) => tracing::warn!("scheduled backup {target}: {e:#}"),
            }
        }
        Ok(())
    }

    fn backup_root(&self) -> Result<PathBuf> {
        self.config
            .backup_dir()
            .map(|path| path.to_path_buf())
            .context("[backup].dir is not set")
    }

    fn require_backup(&self) -> Result<()> {
        if self.config.backup.is_none() {
            bail!("[backup] is not set");
        }
        Ok(())
    }

    fn s3(&self) -> Option<&BackupS3> {
        match &self.config.backup {
            Some(BackupStore::S3(s3)) => Some(s3),
            _ => None,
        }
    }

    /// Final folder, or a scratch directory that is uploaded and removed.
    fn stage(&self, rel: &str) -> Result<Stage> {
        if self.s3().is_some() {
            let root = self.scratch_dir()?;
            let id = rel.rsplit('/').next().unwrap_or("backup");
            return Ok(Stage {
                path: root.join(id),
                remote: Some(rel.to_string()),
                cleanup: Some(root),
            });
        }
        Ok(Stage {
            path: self.backup_root()?.join(rel_path(rel)),
            remote: None,
            cleanup: None,
        })
    }

    async fn open_stamp(&self, rel: &str) -> Result<Stage> {
        let stage = self.stage(rel)?;
        if let Some(s3) = self.s3() {
            s3.get_dir(&BackupS3::http(), rel, &stage.path).await?;
        }
        Ok(stage)
    }

    async fn publish_stage(&self, stage: &Stage) -> Result<()> {
        let Some(rel) = &stage.remote else {
            return Ok(());
        };
        let Some(s3) = self.s3() else {
            return Ok(());
        };
        let http = BackupS3::http();
        if let Err(e) = s3.put_dir(&http, rel, &stage.path).await {
            let _ = s3.delete_prefix(&http, rel).await;
            return Err(e);
        }
        Ok(())
    }

    fn scratch_dir(&self) -> Result<PathBuf> {
        let dir = self
            .config
            .data_dir
            .join("backup-work")
            .join(uuid::Uuid::new_v4().to_string());
        fs::create_dir_all(&dir)?;
        Ok(dir)
    }
}

struct Stage {
    path: PathBuf,
    remote: Option<String>,
    cleanup: Option<PathBuf>,
}

impl Drop for Stage {
    fn drop(&mut self) {
        if let Some(dir) = self.cleanup.take() {
            let _ = fs::remove_dir_all(dir);
        }
    }
}

fn rel_path(rel: &str) -> PathBuf {
    rel.split('/').filter(|part| !part.is_empty()).collect()
}

async fn remote_records(s3: &BackupS3, rel: &str) -> Result<Vec<BackupRecord>> {
    let http = BackupS3::http();
    let prefix = s3.key(rel);
    let keys = s3.list_keys(&http, rel).await?;
    let base = if prefix.is_empty() {
        String::new()
    } else {
        format!("{prefix}/")
    };
    let mut ids = Vec::new();
    for key in &keys {
        let Some(rest) = key.strip_prefix(&base) else {
            continue;
        };
        let mut parts = rest.split('/');
        let id = parts.next().unwrap_or("");
        if parts.next() == Some("manifest.json") && parts.next().is_none() && valid_id(id) {
            ids.push(id.to_string());
        }
    }
    ids.sort();
    ids.dedup();
    let mut out = Vec::new();
    for id in ids {
        let Some(bytes) = s3
            .get_bytes(&http, &format!("{base}{id}/manifest.json"))
            .await?
        else {
            continue;
        };
        let Ok(meta) = serde_json::from_slice::<Value>(&bytes) else {
            continue;
        };
        let addons = meta["addons"]
            .as_array()
            .map(|items| {
                items
                    .iter()
                    .filter_map(|v| v.as_str().map(str::to_string))
                    .collect()
            })
            .unwrap_or_default();
        out.push(BackupRecord { id, addons });
    }
    out.sort_by(|a, b| b.id.cmp(&a.id));
    Ok(out)
}

async fn remote_delete(s3: &BackupS3, rel: &str, kind: Option<&str>) -> Result<()> {
    let http = BackupS3::http();
    let prefix = s3.key(rel);
    let keys = s3.list_keys(&http, rel).await?;
    if keys.is_empty() {
        bail!("backup not found");
    }
    let base = if prefix.is_empty() {
        String::new()
    } else {
        format!("{prefix}/")
    };
    let rel_keys: Vec<String> = keys
        .iter()
        .filter_map(|key| key.strip_prefix(&base).map(str::to_string))
        .collect();
    let Some(kind) = kind else {
        s3.delete_prefix(&http, rel).await?;
        return Ok(());
    };
    resolve_kinds(Some(kind))?;
    let owned: Vec<&String> = rel_keys
        .iter()
        .filter(|key| key.starts_with(&format!("{kind}/")))
        .collect();
    if owned.is_empty() {
        bail!("backup has no {kind} data");
    }
    for name in &owned {
        s3.delete_key(&http, &format!("{base}{name}")).await?;
    }
    let text = s3
        .get_bytes(&http, &format!("{base}manifest.json"))
        .await?
        .unwrap_or_else(|| b"{}".to_vec());
    let mut meta: Value = serde_json::from_slice(&text).unwrap_or(json!({}));
    let addons: Vec<Value> = meta["addons"]
        .as_array()
        .cloned()
        .unwrap_or_default()
        .into_iter()
        .filter(|value| value.as_str() != Some(kind))
        .collect();
    let leftover = rel_keys.iter().any(|key| {
        key != "manifest.json" && !key.starts_with(&format!("{kind}/")) && key.contains('/')
    });
    if addons.is_empty() || !leftover {
        s3.delete_prefix(&http, rel).await?;
        return Ok(());
    }
    meta["addons"] = json!(addons);
    s3.put_bytes(
        &http,
        &format!("{base}manifest.json"),
        serde_json::to_vec_pretty(&meta)?,
    )
    .await?;
    Ok(())
}

async fn prune_remote(s3: &BackupS3, target: &str, keep: u64) -> Result<()> {
    if keep == 0 {
        return Ok(());
    }
    let (rel, kind) = if target == "platform" {
        ("platform".to_string(), None)
    } else if let Some((app, kind)) = target
        .strip_prefix("app/")
        .and_then(|rest| rest.split_once('/'))
    {
        if resolve_kinds(Some(kind)).is_err() {
            return Ok(());
        }
        (format!("apps/{app}"), Some(kind.to_string()))
    } else {
        return Ok(());
    };
    let mut items = remote_records(s3, &rel).await?;
    if let Some(kind) = &kind {
        items.retain(|item| item.addons.iter().any(|name| name == kind));
    }
    for item in items.into_iter().skip(keep as usize) {
        remote_delete(s3, &format!("{rel}/{}", item.id), kind.as_deref()).await?;
    }
    Ok(())
}

/// Drop a restore left by an older build. Starting the process does not load a backup.
pub fn clear_staged_platform_restore(data_dir: &Path) {
    let marker = data_dir.join("platform-restore");
    if marker.is_file() {
        let _ = fs::remove_file(&marker);
        tracing::info!("dropped a staged platform restore");
    }
}

/// Copy `src` over the open database. The pool then reads the restored pages.
async fn copy_sqlite_into(pool: &sqlx::SqlitePool, src: &Path) -> Result<()> {
    use std::ffi::CString;
    use std::ptr;

    use libsqlite3_sys::{
        sqlite3, sqlite3_backup_finish, sqlite3_backup_init, sqlite3_backup_step, sqlite3_close,
        sqlite3_open_v2, SQLITE_BUSY, SQLITE_DONE, SQLITE_LOCKED, SQLITE_OK, SQLITE_OPEN_READONLY,
    };

    let mut conn = pool.acquire().await.context("lock database")?;
    let mut handle = conn.lock_handle().await.context("lock database handle")?;
    // Open the source only after the last await. A sqlite handle is not Send.
    let path = CString::new(src.to_string_lossy().as_ref()).context("backup path")?;
    let mut raw: *mut sqlite3 = ptr::null_mut();
    let rc = unsafe { sqlite3_open_v2(path.as_ptr(), &mut raw, SQLITE_OPEN_READONLY, ptr::null()) };
    if rc != SQLITE_OK {
        let detail = sqlite_err(raw);
        if !raw.is_null() {
            unsafe { sqlite3_close(raw) };
        }
        bail!("open backup database: {detail}");
    }
    struct Source(*mut sqlite3);
    impl Drop for Source {
        fn drop(&mut self) {
            if !self.0.is_null() {
                unsafe { sqlite3_close(self.0) };
            }
        }
    }
    let source = Source(raw);
    let main = CString::new("main").unwrap();
    let backup = unsafe {
        sqlite3_backup_init(
            handle.as_raw_handle().as_ptr(),
            main.as_ptr(),
            source.0,
            main.as_ptr(),
        )
    };
    if backup.is_null() {
        bail!(
            "start database restore: {}",
            sqlite_err(handle.as_raw_handle().as_ptr())
        );
    }
    let mut waits = 0u32;
    let step = loop {
        let rc = unsafe { sqlite3_backup_step(backup, -1) };
        if rc == SQLITE_DONE {
            break rc;
        }
        if rc == SQLITE_OK || rc == SQLITE_BUSY || rc == SQLITE_LOCKED {
            waits += 1;
            if waits > 100 {
                unsafe { sqlite3_backup_finish(backup) };
                bail!("restore database stayed busy");
            }
            // Stay on this thread. The handle guard is not safe to hold across an await.
            unsafe { libsqlite3_sys::sqlite3_sleep(20) };
            continue;
        }
        let detail = sqlite_err(handle.as_raw_handle().as_ptr());
        unsafe { sqlite3_backup_finish(backup) };
        bail!("restore database: {detail}");
    };
    let finished = unsafe { sqlite3_backup_finish(backup) };
    if step != SQLITE_DONE || (finished != SQLITE_OK && finished != SQLITE_DONE) {
        bail!("restore database did not finish");
    }
    Ok(())
}

fn sqlite_err(db: *mut libsqlite3_sys::sqlite3) -> String {
    if db.is_null() {
        return "sqlite failed".into();
    }
    unsafe { std::ffi::CStr::from_ptr(libsqlite3_sys::sqlite3_errmsg(db)) }
        .to_string_lossy()
        .into_owned()
}

pub fn spawn_scheduler(core: crate::Core) {
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(std::time::Duration::from_secs(60));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tick.tick().await;
            if let Err(e) = core.run_due_backups().await {
                tracing::warn!("backup schedule: {e:#}");
            }
        }
    });
}

fn due(every_secs: i64, last: Option<&str>, now: DateTime<Utc>) -> bool {
    if every_secs <= 0 {
        return false;
    }
    let Some(last) = last else {
        return true;
    };
    let Ok(then) = DateTime::parse_from_rfc3339(last) else {
        return true;
    };
    now.signed_duration_since(then.with_timezone(&Utc))
        .num_seconds()
        >= every_secs
}

fn backup_records(dir: &Path) -> Vec<BackupRecord> {
    let Ok(entries) = fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        let Some(id) = path
            .file_name()
            .and_then(|n| n.to_str())
            .map(str::to_string)
        else {
            continue;
        };
        if !valid_id(&id) {
            continue;
        }
        let Ok(text) = fs::read_to_string(path.join("manifest.json")) else {
            continue;
        };
        let Ok(meta) = serde_json::from_str::<Value>(&text) else {
            continue;
        };
        let addons = meta["addons"]
            .as_array()
            .map(|items| {
                items
                    .iter()
                    .filter_map(|v| v.as_str().map(str::to_string))
                    .collect()
            })
            .unwrap_or_default();
        out.push(BackupRecord { id, addons });
    }
    out.sort_by(|a, b| b.id.cmp(&a.id));
    out
}

/// Remove a backup directory, or one addon inside it. An empty stamp is removed.
fn delete_stamp(dir: &Path, kind: Option<&str>) -> Result<()> {
    if !dir.is_dir() {
        bail!("backup not found");
    }
    let Some(kind) = kind else {
        fs::remove_dir_all(dir).context("delete backup")?;
        return Ok(());
    };
    resolve_kinds(Some(kind))?;
    let part = dir.join(kind);
    if !part.is_dir() {
        bail!("backup has no {kind} data");
    }
    fs::remove_dir_all(&part).with_context(|| format!("delete {kind} backup"))?;
    let path = dir.join("manifest.json");
    let text = fs::read_to_string(&path).unwrap_or_else(|_| "{}".into());
    let mut meta: Value = serde_json::from_str(&text).unwrap_or(json!({}));
    let addons: Vec<Value> = meta["addons"]
        .as_array()
        .cloned()
        .unwrap_or_default()
        .into_iter()
        .filter(|v| v.as_str() != Some(kind))
        .collect();
    let leftover = fs::read_dir(dir)?.any(|entry| {
        entry
            .ok()
            .map(|entry| entry.path().is_dir())
            .unwrap_or(false)
    });
    if addons.is_empty() || !leftover {
        fs::remove_dir_all(dir).context("delete backup")?;
        return Ok(());
    }
    meta["addons"] = json!(addons);
    fs::write(&path, serde_json::to_vec_pretty(&meta)?).context("write backup manifest")?;
    Ok(())
}

/// Keep the newest `keep` backups. `0` keeps all. `kind` removes only that addon.
fn prune_tree(dir: &Path, kind: Option<&str>, keep: u64) -> Result<()> {
    if keep == 0 {
        return Ok(());
    }
    let mut items = backup_records(dir);
    if let Some(kind) = kind {
        items.retain(|item| item.addons.iter().any(|name| name == kind));
    }
    for item in items.into_iter().skip(keep as usize) {
        delete_stamp(&dir.join(item.id), kind)?;
    }
    Ok(())
}

fn stamp() -> String {
    Utc::now().format("%Y%m%dT%H%M%SZ").to_string()
}

fn valid_id(id: &str) -> bool {
    id.len() == 16
        && id.as_bytes().get(8) == Some(&b'T')
        && id.ends_with('Z')
        && id.bytes().filter(|b| b.is_ascii_digit()).count() == 14
}

pub fn app_target(app: &str, kind: &str) -> Result<String> {
    resolve_kinds(Some(kind))?;
    Ok(format!("app/{app}/{kind}"))
}

fn resolve_kinds(addon: Option<&str>) -> Result<Vec<String>> {
    match addon.map(str::trim).filter(|s| !s.is_empty()) {
        None => Ok(KINDS.iter().map(|k| (*k).to_string()).collect()),
        Some(kind) if KINDS.contains(&kind) => Ok(vec![kind.to_string()]),
        Some(kind) => bail!("unknown addon `{kind}`"),
    }
}

fn copy_kinds(src: &Path, dest: &Path, kinds: &[String]) -> Result<Vec<String>> {
    let partial = dest.with_file_name(format!(
        ".{}.partial",
        dest.file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("backup")
    ));
    let _ = fs::remove_dir_all(&partial);
    fs::create_dir_all(&partial)?;
    let mut copied = Vec::new();
    for kind in kinds {
        let from = src.join(kind);
        if !from.is_dir() {
            continue;
        }
        copy_dir(&from, &partial.join(kind))?;
        copied.push(kind.clone());
    }
    if copied.is_empty() {
        let _ = fs::remove_dir_all(&partial);
        return Ok(copied);
    }
    if let Some(parent) = dest.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::rename(&partial, dest).context("publish backup")?;
    Ok(copied)
}

fn restore_kinds(src: &Path, dest: &Path, kinds: &[String]) -> Result<()> {
    for kind in kinds {
        let from = src.join(kind);
        if !from.is_dir() {
            bail!("backup is missing {kind}");
        }
        let live = dest.join(kind);
        let tmp = dest.join(format!(".{kind}.restore"));
        let old = dest.join(format!(".{kind}.old"));
        let _ = fs::remove_dir_all(&tmp);
        copy_dir(&from, &tmp)?;
        if live.exists() {
            let _ = fs::remove_dir_all(&old);
            fs::rename(&live, &old).with_context(|| format!("move {kind} aside"))?;
        }
        if let Err(e) = fs::rename(&tmp, &live) {
            if old.exists() && !live.exists() {
                let _ = fs::rename(&old, &live);
            }
            return Err(e).context(format!("restore {kind}"));
        }
        let _ = fs::remove_dir_all(&old);
    }
    Ok(())
}

fn write_manifest(dir: &Path, app: &str, id: &str, addons: &[String]) -> Result<()> {
    let body = json!({
        "app": app,
        "id": id,
        "created": Utc::now().to_rfc3339_opts(SecondsFormat::Secs, true),
        "addons": addons,
    });
    fs::write(dir.join("manifest.json"), serde_json::to_vec_pretty(&body)?)
        .context("write backup manifest")
}

fn copy_dir(src: &Path, dest: &Path) -> Result<()> {
    fs::create_dir_all(dest)?;
    for entry in fs::read_dir(src).with_context(|| format!("read {}", src.display()))? {
        let entry = entry?;
        let from = entry.path();
        let name = entry.file_name();
        let to = dest.join(&name);
        if from.is_dir() {
            copy_dir(&from, &to)?;
        } else if from.is_file() {
            fs::copy(&from, &to).with_context(|| format!("copy {}", from.display()))?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn copy_and_restore_one_addon() {
        let root = std::env::temp_dir().join(format!("lacho-backup-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let app = root.join("app");
        fs::create_dir_all(app.join("sqlite")).unwrap();
        fs::write(app.join("sqlite/db.sqlite"), b"rows").unwrap();
        fs::create_dir_all(app.join("image")).unwrap();
        fs::write(app.join("image/sqlite.snap"), b"heap").unwrap();
        fs::write(app.join("image/guest.snap"), b"guest").unwrap();

        let dest = root.join("backups/apps/todo/20261020T120000Z");
        let copied = copy_kinds(&app, &dest, &["sqlite".into(), "valkey".into()]).unwrap();
        assert_eq!(copied, vec!["sqlite".to_string()]);
        write_manifest(&dest, "todo", "20261020T120000Z", &copied).unwrap();

        fs::write(app.join("sqlite/db.sqlite"), b"changed").unwrap();
        restore_kinds(&dest, &app, &copied).unwrap();
        let _ = fs::remove_file(app.join("image/sqlite.snap"));
        let _ = fs::remove_file(app.join("image/guest.snap"));
        assert_eq!(fs::read(app.join("sqlite/db.sqlite")).unwrap(), b"rows");
        assert!(!app.join("image/sqlite.snap").exists());
        assert!(valid_id("20261020T120000Z"));
        assert!(!valid_id("../etc"));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn schedule_is_due_after_the_interval() {
        let now = DateTime::parse_from_rfc3339("2026-10-20T12:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        assert!(due(3600, None, now));
        assert!(!due(3600, Some("2026-10-20T11:30:00Z"), now));
        assert!(due(3600, Some("2026-10-20T10:00:00Z"), now));
        assert!(!due(0, None, now));
    }

    #[test]
    fn startup_ignores_a_staged_restore() {
        let root = std::env::temp_dir().join(format!("lacho-restore-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let data = root.join("data");
        fs::create_dir_all(&data).unwrap();
        fs::write(data.join("lacho.db"), b"live").unwrap();
        fs::write(data.join("platform-restore"), b"20261020T120000Z").unwrap();
        clear_staged_platform_restore(&data);
        assert_eq!(fs::read(data.join("lacho.db")).unwrap(), b"live");
        assert!(!data.join("platform-restore").exists());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn restore_copies_into_the_open_database() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            let root =
                std::env::temp_dir().join(format!("lacho-restore-db-{}", std::process::id()));
            let _ = fs::remove_dir_all(&root);
            fs::create_dir_all(&root).unwrap();
            let live = root.join("live.db");
            let saved = root.join("saved.db");
            let pool = sqlx::SqlitePool::connect(&format!("sqlite://{}?mode=rwc", live.display()))
                .await
                .unwrap();
            sqlx::query("CREATE TABLE item (v TEXT)")
                .execute(&pool)
                .await
                .unwrap();
            sqlx::query("INSERT INTO item (v) VALUES ('saved')")
                .execute(&pool)
                .await
                .unwrap();
            let quoted = saved.to_string_lossy().replace('\'', "''");
            sqlx::query(&format!("VACUUM INTO '{quoted}'"))
                .execute(&pool)
                .await
                .unwrap();
            sqlx::query("UPDATE item SET v = 'changed'")
                .execute(&pool)
                .await
                .unwrap();
            copy_sqlite_into(&pool, &saved).await.unwrap();
            let row: (String,) = sqlx::query_as("SELECT v FROM item")
                .fetch_one(&pool)
                .await
                .unwrap();
            assert_eq!(row.0, "saved");
            pool.close().await;
            let _ = fs::remove_dir_all(&root);
        });
    }

    fn stamp_with(dir: &Path, id: &str, kinds: &[&str]) {
        fs::create_dir_all(dir.join(id)).unwrap();
        for kind in kinds {
            fs::create_dir_all(dir.join(id).join(kind)).unwrap();
            fs::write(dir.join(id).join(kind).join("db"), b"x").unwrap();
        }
        write_manifest(
            &dir.join(id),
            "app",
            id,
            &kinds.iter().map(|k| (*k).to_string()).collect::<Vec<_>>(),
        )
        .unwrap();
    }

    #[test]
    fn delete_removes_one_addon_and_leaves_the_other() {
        let root = std::env::temp_dir().join(format!("lacho-backup-del-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let id = "20261020T120000Z";
        stamp_with(&root, id, &["sqlite", "valkey"]);
        delete_stamp(&root.join(id), Some("sqlite")).unwrap();
        assert!(!root.join(id).join("sqlite").exists());
        assert!(root.join(id).join("valkey").is_dir());
        let text = fs::read_to_string(root.join(id).join("manifest.json")).unwrap();
        assert!(!text.contains("sqlite"));
        assert!(text.contains("valkey"));
        delete_stamp(&root.join(id), Some("valkey")).unwrap();
        assert!(!root.join(id).exists());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn sliding_window_drops_older_backups() {
        let root = std::env::temp_dir().join(format!("lacho-backup-keep-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        stamp_with(&root, "20261020T120001Z", &["sqlite", "valkey"]);
        stamp_with(&root, "20261020T120002Z", &["sqlite"]);
        stamp_with(&root, "20261020T120003Z", &["sqlite"]);
        prune_tree(&root, Some("sqlite"), 2).unwrap();
        assert!(root.join("20261020T120003Z/sqlite").is_dir());
        assert!(root.join("20261020T120002Z/sqlite").is_dir());
        assert!(!root.join("20261020T120001Z/sqlite").exists());
        assert!(root.join("20261020T120001Z/valkey").is_dir());
        prune_tree(&root, None, 0).unwrap();
        assert!(root.join("20261020T120001Z").is_dir());
        prune_tree(&root, None, 1).unwrap();
        assert!(root.join("20261020T120003Z").is_dir());
        assert!(!root.join("20261020T120002Z").exists());
        assert!(!root.join("20261020T120001Z").exists());
        let _ = fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn s3_delete_removes_one_addon_and_keeps_the_other() {
        use std::sync::{Arc, Mutex};
        let objects: Arc<Mutex<Vec<(String, Vec<u8>)>>> = Arc::default();
        let stored = objects.clone();
        let app = axum::Router::new().fallback(move |req: axum::extract::Request| {
            let stored = stored.clone();
            async move {
                let method = req.method().clone();
                let path = req.uri().path().trim_start_matches("/b/").to_string();
                let query = req.uri().query().unwrap_or("").to_string();
                if query.contains("list-type=2") {
                    let prefix = query
                        .split('&')
                        .find_map(|part| part.strip_prefix("prefix="))
                        .unwrap_or("")
                        .replace("%2F", "/")
                        .replace("%2f", "/");
                    let body = stored
                        .lock()
                        .unwrap()
                        .iter()
                        .filter(|(key, _)| key.starts_with(&prefix))
                        .map(|(key, _)| format!("<Contents><Key>{key}</Key></Contents>"))
                        .collect::<String>();
                    return (
                        axum::http::StatusCode::OK,
                        format!("<ListBucketResult><IsTruncated>false</IsTruncated>{body}</ListBucketResult>"),
                    );
                }
                match method {
                    reqwest::Method::PUT => {
                        let bytes = axum::body::to_bytes(req.into_body(), 8 << 20).await.unwrap();
                        let mut guard = stored.lock().unwrap();
                        if let Some(slot) = guard.iter_mut().find(|(key, _)| key == &path) {
                            slot.1 = bytes.to_vec();
                        } else {
                            guard.push((path, bytes.to_vec()));
                        }
                        (axum::http::StatusCode::OK, String::new())
                    }
                    reqwest::Method::GET => {
                        let hit = stored
                            .lock()
                            .unwrap()
                            .iter()
                            .find(|(key, _)| key == &path)
                            .map(|(_, body)| body.clone());
                        match hit {
                            Some(body) => (
                                axum::http::StatusCode::OK,
                                String::from_utf8_lossy(&body).into_owned(),
                            ),
                            None => (axum::http::StatusCode::NOT_FOUND, String::new()),
                        }
                    }
                    reqwest::Method::DELETE => {
                        stored.lock().unwrap().retain(|(key, _)| key != &path);
                        (axum::http::StatusCode::NO_CONTENT, String::new())
                    }
                    _ => (axum::http::StatusCode::METHOD_NOT_ALLOWED, String::new()),
                }
            }
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let s3 = BackupS3 {
            endpoint: format!("http://{addr}"),
            bucket: "b".into(),
            region: "us-east-1".into(),
            access_key: "key".into(),
            secret_key: "secret".into(),
            prefix: String::new(),
            path_style: true,
        };
        let http = BackupS3::http();
        let id = "20261020T120000Z";
        let dir = std::env::temp_dir().join(format!("lacho-s3-del-{}", uuid::Uuid::new_v4()));
        stamp_with(&dir, id, &["sqlite", "valkey"]);
        s3.put_dir(&http, &format!("apps/todo/{id}"), &dir.join(id))
            .await
            .unwrap();
        remote_delete(&s3, &format!("apps/todo/{id}"), Some("sqlite"))
            .await
            .unwrap();
        let left = remote_records(&s3, "apps/todo").await.unwrap();
        assert_eq!(left.len(), 1);
        assert_eq!(left[0].addons, vec!["valkey".to_string()]);
        let keys = s3
            .list_keys(&http, &format!("apps/todo/{id}"))
            .await
            .unwrap();
        assert!(keys.iter().all(|key| !key.contains("/sqlite/")));
        assert!(keys.iter().any(|key| key.contains("/valkey/")));
        remote_delete(&s3, &format!("apps/todo/{id}"), Some("valkey"))
            .await
            .unwrap();
        assert!(remote_records(&s3, "apps/todo").await.unwrap().is_empty());
        let _ = fs::remove_dir_all(dir);
    }
}
