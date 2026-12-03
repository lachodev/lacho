//! The request path: admit → checkout → the app's program → reply.
//!
//! An app is a normal program serving HTTP. A request goes into its socket
//! hub as HTTP/1.1 bytes; the program accepts it, answers, and serves other
//! requests while one waits on the host. A program that stopped (a crash,
//! the watchdog) is replaced on the next request.

use std::sync::Arc;
use std::time::{Duration, Instant};

use lacho_addon_protocol::{decode_reply, encode_call, Call, Reply as AddonReply, Value};
use lacho_guest_io::REQUEST_ID_HEADER;
use serde_json::json;

use crate::guest::GuestFailure;
use crate::orgs::{Denied, LimitHit};
use crate::pool::{Lease, Slot, WakeMode};
use crate::sock::{SockHub, Waited};
use crate::{addons, sqlite_job, OnLimit, Runtime};

#[derive(Clone, Debug, Default)]
pub struct Request {
    pub method: String,
    pub path: String,
    pub query: String,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

/// Why a request did not get a reply from this instance.
enum Attempt {
    /// The program stopped before it took the request: the next instance
    /// may serve it (once).
    Retry,
    Failed(ServeError),
}

impl From<ServeError> for Attempt {
    fn from(e: ServeError) -> Self {
        Attempt::Failed(e)
    }
}

struct SocketWait {
    app_id: String,
    started: Instant,
    lease: Lease,
    hub: Arc<crate::sock::SockHub>,
    req: Request,
    timeout: Duration,
    files0: u64,
    sql0: u64,
    exch0: u64,
    rx: tokio::sync::oneshot::Receiver<Result<Vec<u8>, String>>,
}

#[derive(Clone, Debug, Default)]
pub struct ServeMeta {
    pub wake_micros: u64,
    pub cold: bool,
    pub warm_count: usize,
    pub memory_bytes: u64,
}

#[derive(Clone, Debug)]
pub struct Reply {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
    pub meta: ServeMeta,
}

#[derive(Debug)]
pub enum ServeError {
    /// No live release with a guest.
    NotDeployed,
    /// A usage limit refused the request.
    Limit(Denied),
    /// The org or host memory pool has no room for this app.
    MemoryFull,
    Guest(GuestFailure),
    Internal(anyhow::Error),
}

impl std::fmt::Display for ServeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ServeError::NotDeployed => f.write_str("app is not deployed"),
            ServeError::Limit(d) => write!(f, "{d}"),
            ServeError::MemoryFull => f.write_str("memory pool full"),
            ServeError::Guest(g) => write!(f, "{g}"),
            ServeError::Internal(e) => write!(f, "{e:#}"),
        }
    }
}

impl std::error::Error for ServeError {}

impl ServeError {
    /// HTTP status for this failure.
    pub fn status(&self) -> u16 {
        match self {
            ServeError::NotDeployed => 404,
            ServeError::Limit(d) if d.hit == LimitHit::Rate => 429,
            ServeError::Limit(d) if d.on_limit == OnLimit::Pause => 503,
            ServeError::Limit(_) => 429,
            ServeError::MemoryFull => 503,
            ServeError::Guest(GuestFailure::Timeout) => 504,
            ServeError::Guest(GuestFailure::Memory | GuestFailure::Stopped) => 503,
            ServeError::Guest(_) | ServeError::Internal(_) => 500,
        }
    }

    pub fn retry_after_secs(&self) -> Option<u64> {
        match self {
            ServeError::Limit(d) => Some(d.retry_after_secs),
            ServeError::MemoryFull => Some(5),
            _ => None,
        }
    }
}

impl Runtime {
    fn admit(&self, app_id: &str) -> Result<(), ServeError> {
        match self.inner.orgs.admit_request(app_id) {
            Ok(()) => Ok(()),
            Err(denied) => {
                self.log(app_id, "warn", "host", &denied.to_string());
                if denied.on_limit == OnLimit::Pause && denied.hit != LimitHit::Rate {
                    self.sleep(app_id);
                }
                Err(ServeError::Limit(denied))
            }
        }
    }

    /// Holds background sqlite and file work for this long before it runs.
    /// Production stays at zero. Tests use it to prove a slow call does not
    /// block the next request.
    pub fn set_background_io_delay(&self, app_id: &str, delay: Duration) {
        let map = self.inner.warm.lock().expect("warm poisoned");
        let Some(slot) = map.get(app_id) else {
            return;
        };
        let warm = slot.warm.lock().expect("warm slot poisoned");
        if let Some(hub) = warm.socket_hub() {
            hub.set_delay(delay);
        }
    }

    /// Run `_start`, then write guest and addon snapshots.
    /// The next HTTP restores. Call after a new deploy so the user does not
    /// wait out `main` on the first click.
    pub(crate) fn prepare_boot(&self, app_id: &str) -> Result<(), ServeError> {
        // A socket guest boots into its accept loop and the image is taken at
        // its first idle `wait`. No request reaches the app's handlers: a
        // fake `GET /` would run its side effects (and they would live on in
        // the image).
        let lease = self.checkout(app_id, WakeMode::Full)?;
        if lease.cold {
            // The deploy's own boot is not a request waking the app.
            self.inner.metrics.cold_wakes.fetch_sub(1, std::sync::atomic::Ordering::Relaxed);
        }
        if !lease.slot.has_guest {
            return Err(ServeError::NotDeployed);
        }
        let hub = lease.slot.warm.lock().expect("warm slot poisoned").socket_hub();
        if let Some(hub) = hub {
            let boot = Duration::from_millis(
                lease
                    .slot
                    .limits
                    .boot_timeout_ms
                    .max(lease.slot.limits.request_timeout_ms),
            );
            if !hub.wait_until_listening(boot) {
                if hub.closed() {
                    return Err(ServeError::Guest(GuestFailure::Stopped));
                }
                return Err(ServeError::Guest(GuestFailure::Timeout));
            }
            drop(lease);
            if !self.persist_boot(app_id) && hub.closed() {
                return Err(ServeError::Guest(GuestFailure::Stopped));
            }
            return Ok(());
        }
        Err(ServeError::Internal(anyhow::anyhow!("the app has no program")))
    }

    /// Serve one HTTP request in the app's guest.
    pub fn serve(&self, app_id: &str, req: Request) -> Result<Reply, ServeError> {
        self.serve_inner(app_id, req)
    }

    /// Queue the request off the server runtime, then await the guest.
    /// Checkout stays off this task: addon wasm is synchronous and panics if
    /// it nests `block_on` on the server's runtime. The waiting guest is a
    /// future, so this task does not hold a thread after the request is queued.
    pub async fn serve_async(&self, app_id: &str, req: Request) -> Result<Reply, ServeError> {
        let started = Instant::now();
        let mut req = req;
        let mut retried = false;
        loop {
            let rt = self.clone();
            let app = app_id.to_string();
            let admit = !retried;
            let (tx, rx) = tokio::sync::oneshot::channel();
            self.inner.workers.spawn(Box::new(move || {
                let _ = tx.send(rt.queue_for_async(&app, started, req, admit));
            }));
            let p = rx
                .await
                .map_err(|_| ServeError::Guest(GuestFailure::Stopped))??;
            let waited = SockHub::recv_async(p.rx, p.timeout).await;
            match self.raw_reply(&p.app_id, p.timeout, &p.hub, &p.lease.slot, waited) {
                Ok(raw) => {
                    return self.finish_socket(
                        &p.app_id,
                        p.started,
                        &p.lease,
                        &p.hub,
                        &p.req,
                        p.files0,
                        p.sql0,
                        p.exch0,
                        raw,
                    )
                }
                Err(Attempt::Retry) if !retried => {
                    retried = true;
                    req = p.req;
                }
                Err(Attempt::Retry) => return Err(ServeError::Guest(GuestFailure::Stopped)),
                Err(Attempt::Failed(e)) => return Err(e),
            }
        }
    }

    fn queue_for_async(
        &self,
        app_id: &str,
        started: Instant,
        req: Request,
        admit: bool,
    ) -> Result<SocketWait, ServeError> {
        if admit {
            self.admit(app_id)?;
        }
        let (lease, hub) = self.live_program(app_id)?;
        self.queue_socket(app_id, started, lease, hub, req)
    }

    /// The app's running program. One that stopped since its last request
    /// is replaced first; after a failure (a crash, the watchdog) its idle
    /// image is discarded too, so the next start does not bring back the
    /// state that failed.
    fn live_program(&self, app_id: &str) -> Result<(Lease, Arc<SockHub>), ServeError> {
        let mut replaced = false;
        loop {
            let lease = self.checkout(app_id, WakeMode::Full)?;
            if !lease.slot.has_guest {
                return Err(ServeError::NotDeployed);
            }
            let hub = lease
                .slot
                .warm
                .lock()
                .expect("warm slot poisoned")
                .socket_hub()
                .ok_or_else(|| ServeError::Internal(anyhow::anyhow!("the app has no program")))?;
            if hub.closed() && !replaced {
                replaced = true;
                self.replace_stopped(app_id, &lease.slot, &hub);
                continue;
            }
            return Ok((lease, hub));
        }
    }

    /// Take a stopped program's slot out of service.
    fn replace_stopped(&self, app_id: &str, slot: &Slot, hub: &SockHub) {
        match hub.failure() {
            Some(failure) => {
                tracing::warn!("{app_id}: {failure}");
                self.restart_slot(app_id, slot);
            }
            None => self.forget_slot(app_id, slot),
        }
    }

    fn queue_socket(
        &self,
        app_id: &str,
        started: Instant,
        lease: Lease,
        hub: Arc<SockHub>,
        req: Request,
    ) -> Result<SocketWait, ServeError> {
        let headers: Vec<(String, String)> = req
            .headers
            .iter()
            .filter(|(k, _)| !k.eq_ignore_ascii_case(REQUEST_ID_HEADER))
            .cloned()
            .collect();
        let bytes = crate::sock::encode_http_request(
            &req.method,
            &req.path,
            &req.query,
            &headers,
            &req.body,
        );
        let timeout = Duration::from_millis(lease.slot.limits.request_timeout_ms);
        let (files0, sql0, exch0) = hub.op_counts();
        let rx = hub.push(bytes).map_err(ServeError::Internal)?;
        Ok(SocketWait {
            app_id: app_id.to_string(),
            started,
            lease,
            hub,
            req,
            timeout,
            files0,
            sql0,
            exch0,
            rx,
        })
    }

    fn serve_inner(&self, app_id: &str, req: Request) -> Result<Reply, ServeError> {
        let started = Instant::now();
        self.admit(app_id)?;
        let mut retried = false;
        loop {
            let (lease, hub) = self.live_program(app_id)?;
            match self.serve_socket(app_id, started, &lease, hub, &req) {
                Ok(reply) => return Ok(reply),
                Err(Attempt::Retry) if !retried => retried = true,
                Err(Attempt::Retry) => return Err(ServeError::Guest(GuestFailure::Stopped)),
                Err(Attempt::Failed(e)) => return Err(e),
            }
        }
    }

    fn serve_socket(
        &self,
        app_id: &str,
        started: Instant,
        lease: &crate::pool::Lease,
        hub: Arc<SockHub>,
        req: &Request,
    ) -> Result<Reply, Attempt> {
        let headers: Vec<(String, String)> = req
            .headers
            .iter()
            .filter(|(k, _)| !k.eq_ignore_ascii_case(REQUEST_ID_HEADER))
            .cloned()
            .collect();
        let bytes = crate::sock::encode_http_request(
            &req.method,
            &req.path,
            &req.query,
            &headers,
            &req.body,
        );
        let timeout = Duration::from_millis(lease.slot.limits.request_timeout_ms);
        let (files0, sql0, exch0) = hub.op_counts();
        let rx = hub.push(bytes).map_err(ServeError::Internal)?;
        let raw = self.raw_reply(app_id, timeout, &hub, &lease.slot, SockHub::recv(rx, timeout))?;
        Ok(self.finish_socket(app_id, started, lease, &hub, req, files0, sql0, exch0, raw)?)
    }

    fn raw_reply(
        &self,
        app_id: &str,
        timeout: Duration,
        hub: &SockHub,
        slot: &Slot,
        raw: Result<Vec<u8>, Waited>,
    ) -> Result<Vec<u8>, Attempt> {
        match raw {
            Ok(bytes) => Ok(bytes),
            Err(Waited::Timeout) => {
                self.log(
                    app_id,
                    "error",
                    "host",
                    &format!("request timed out after {}ms", timeout.as_millis()),
                );
                Err(ServeError::Guest(GuestFailure::Timeout).into())
            }
            Err(Waited::NotStarted) => {
                self.replace_stopped(app_id, slot, hub);
                Err(Attempt::Retry)
            }
            Err(Waited::Stopped) => match hub.failure() {
                // The program failed while it handled this request.
                Some(failure) => {
                    self.replace_stopped(app_id, slot, hub);
                    Err(ServeError::Guest(failure).into())
                }
                None => Err(ServeError::Guest(GuestFailure::Stopped).into()),
            },
        }
    }

    fn finish_socket(
        &self,
        app_id: &str,
        started: Instant,
        lease: &crate::pool::Lease,
        hub: &crate::sock::SockHub,
        req: &Request,
        files0: u64,
        sql0: u64,
        exch0: u64,
        raw: Vec<u8>,
    ) -> Result<Reply, ServeError> {
        let max = lease.slot.limits.http_response.max(16 * 1024 * 1024) as usize;
        if raw.len() > max {
            return Err(ServeError::Guest(GuestFailure::BadReply(anyhow::anyhow!(
                "response too large: {} bytes (max {max})",
                raw.len()
            ))));
        }
        let (status, headers, body) = crate::sock::parse_http_response(&raw).map_err(|e| {
            ServeError::Guest(GuestFailure::BadReply(e.context("invalid http response")))
        })?;
        let (files1, sql1, exch1) = hub.op_counts();
        let (wait_ms, handler_ms) = hub.spans_ms();
        tracing::info!(
            "{app_id}: {} {} {}ms wait={}ms handler={}ms files={} sql={} exch={}",
            req.method,
            req.path,
            started.elapsed().as_millis(),
            wait_ms,
            handler_ms,
            files1.saturating_sub(files0),
            sql1.saturating_sub(sql0),
            exch1.saturating_sub(exch0),
        );
        self.inner.orgs.record_request(app_id, 0);
        Ok(Reply {
            status,
            headers,
            body,
            meta: self.meta(started, lease.cold, &lease.slot),
        })
    }

    fn meta(&self, started: Instant, cold: bool, slot: &crate::pool::Slot) -> ServeMeta {
        ServeMeta {
            wake_micros: started.elapsed().as_micros() as u64,
            cold,
            warm_count: self.inner.warm.lock().expect("warm poisoned").len(),
            memory_bytes: slot.memory_bytes(),
        }
    }

    /// A one-off run of the app's program with `args` (a command such as a
    /// migration). Returns the exit code and the output.
    pub fn run_args(
        &self,
        app_id: &str,
        args: &[String],
        timeout_ms: u64,
    ) -> Result<(i32, String), ServeError> {
        let dir = self.app_dir(app_id).map_err(ServeError::Internal)?;
        self.load_guest(app_id, &dir)?.ok_or(ServeError::NotDeployed)?;
        self.admit(app_id)?;
        let out = self.run_program(app_id, args, Duration::from_millis(timeout_ms));
        self.inner.orgs.record_request(app_id, 0);
        out
    }

    fn addon_lease(
        &self,
        app_id: &str,
        kind: &str,
    ) -> Result<(Lease, addons::SharedAddon), ServeError> {
        let lease = self.checkout(app_id, WakeMode::AddonsOnly)?;
        let addon = lease
            .slot
            .warm
            .lock()
            .expect("warm slot poisoned")
            .addons()
            .get(kind)
            .ok_or_else(|| ServeError::Internal(anyhow::anyhow!("no {kind} addon on this app")))?;
        Ok((lease, addon))
    }

    /// Send one raw addon-protocol packet to an app's addon (database console, gateway).
    pub fn addon_call(
        &self,
        app_id: &str,
        kind: &str,
        packet: &[u8],
    ) -> Result<Vec<u8>, ServeError> {
        self.admit(app_id)?;
        let (lease, addon) = self.addon_lease(app_id, kind)?;
        let (result, used) = addon
            .lock()
            .expect("addon poisoned")
            .call_packet(packet);
        self.inner.orgs.add_cpu(app_id, used);
        drop(lease);
        result.map_err(ServeError::Internal)
    }

    /// libSQL HTTP pipeline (`/v2/pipeline` body) against the app's SQLite.
    pub fn sqlite_execute(&self, app_id: &str, body: &[u8]) -> Result<Vec<u8>, ServeError> {
        self.admit(app_id)?;
        let (lease, addon) = self.addon_lease(app_id, "sqlite")?;
        let out = {
            let mut a = addon.lock().expect("addon poisoned");
            sqlite_job::handle_libsql(&mut a, body)
        };
        drop(lease);
        Ok(out.unwrap_or_else(|e| {
            json!({
                "baton": null,
                "base_url": null,
                "results": [{ "type": "error", "error": { "message": format!("{e:#}") } }]
            })
            .to_string()
            .into_bytes()
        }))
    }

    /// `sql` (text → JSON rows) or `wire` (frontend bytes → backend bytes) on the app's Postgres.
    pub fn postgres_execute(
        &self,
        app_id: &str,
        method: &str,
        body: &[u8],
    ) -> Result<(u16, Vec<u8>), ServeError> {
        let method = method.trim().to_ascii_lowercase();
        if method != "sql" && method != "wire" {
            return Ok((
                400,
                br#"{"ok":false,"error":"method must be sql or wire"}"#.to_vec(),
            ));
        }
        let request = match encode_postgres_call(&method, body) {
            Ok(r) => r,
            Err(msg) => {
                return Ok((
                    400,
                    json!({ "ok": false, "error": msg })
                        .to_string()
                        .into_bytes(),
                ))
            }
        };
        let reply = self.addon_call(app_id, "postgres", &request)?;
        Ok(decode_postgres_reply(&method, &reply))
    }
}

fn encode_postgres_call(method: &str, body: &[u8]) -> Result<Vec<u8>, String> {
    let args = if method == "sql" {
        let text = std::str::from_utf8(body).map_err(|_| "sql body must be UTF-8".to_string())?;
        let text = text.trim();
        let sql = match serde_json::from_str::<serde_json::Value>(text) {
            Ok(v) => v
                .get("sql")
                .and_then(|s| s.as_str())
                .unwrap_or(text)
                .to_string(),
            Err(_) => text.to_string(),
        };
        if sql.is_empty() {
            return Err("sql required".into());
        }
        Value::Map(vec![("sql".into(), Value::Text(sql.into_bytes()))])
    } else {
        Value::Map(vec![("bytes".into(), Value::Bytes(body.to_vec()))])
    };
    encode_call(&Call {
        method: method.to_string(),
        args,
    })
    .map_err(|e| e.to_string())
}

fn decode_postgres_reply(method: &str, reply: &[u8]) -> (u16, Vec<u8>) {
    match decode_reply(reply) {
        Ok(AddonReply::Ok(Value::Bytes(bytes))) if method == "sql" => {
            match addons::decode_postgres_simple(&bytes) {
                Ok(v) => {
                    let status = if v.get("ok").and_then(|x| x.as_bool()) == Some(false) {
                        400
                    } else {
                        200
                    };
                    (status, v.to_string().into_bytes())
                }
                Err(e) => (
                    502,
                    json!({ "ok": false, "error": e }).to_string().into_bytes(),
                ),
            }
        }
        Ok(AddonReply::Ok(Value::Bytes(bytes))) => (200, bytes),
        Ok(AddonReply::Ok(other)) => (
            200,
            json!({ "ok": true, "value": format!("{other:?}") })
                .to_string()
                .into_bytes(),
        ),
        Ok(AddonReply::Err(e)) => (
            400,
            json!({ "ok": false, "error": e }).to_string().into_bytes(),
        ),
        Err(e) => (
            502,
            json!({ "ok": false, "error": e.to_string() })
                .to_string()
                .into_bytes(),
        ),
    }
}
