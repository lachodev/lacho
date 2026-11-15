//! The request path: admit → checkout → task → operations → result.
//!
//! A request is one task in the app's guest. The guest submits host
//! operations (fetch, addon calls, files, timers); workers run them and wake
//! the guest with each result. Other requests run in the same instance while
//! one waits, and the caller blocks only on its own task.

use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, Weak};
use std::time::{Duration, Instant};

use lacho_addon_protocol::{decode_reply, encode_call, Call, Reply as AddonReply, Value};
use lacho_guest_io::{abi, encode_request, parse_response, REQUEST_ID_HEADER};
use serde_json::json;

use crate::guest::{GuestFailure, Turn};
use crate::ops::{self, OpEnv};
use crate::orgs::{Denied, LimitHit};
use crate::pool::{Lease, Slot, WakeMode};
use crate::{addons, sqlite_job, Inner, OnLimit, Runtime};

#[derive(Clone, Debug, Default)]
pub struct Request {
    pub method: String,
    pub path: String,
    pub query: String,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

enum QueuedReq {
    Done(Result<Reply, ServeError>),
    Socket(SocketWait),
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
            ServeError::Guest(
                GuestFailure::Memory | GuestFailure::Busy | GuestFailure::Stopped,
            ) => 503,
            ServeError::Guest(_) | ServeError::Internal(_) => 500,
        }
    }

    pub fn retry_after_secs(&self) -> Option<u64> {
        match self {
            ServeError::Limit(d) => Some(d.retry_after_secs),
            ServeError::MemoryFull | ServeError::Guest(GuestFailure::Busy) => Some(5),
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

    /// Run `_start` (or the SDK boot), take one request, then write guest and
    /// addon snapshots. The next HTTP restores. Call after a new deploy so
    /// the user does not wait out `main` on the first click.
    pub(crate) fn prepare_boot(&self, app_id: &str) -> Result<(), ServeError> {
        // A socket guest boots into its accept loop and the image is taken at
        // its first idle `wait`. No request reaches the app's handlers: a
        // fake `GET /` would run its side effects (and they would live on in
        // the image).
        let lease = self.checkout(app_id, WakeMode::Full)?;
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
        drop(lease);
        let req = Request {
            method: "GET".into(),
            path: "/".into(),
            query: String::new(),
            headers: vec![("host".into(), format!("{app_id}.lacho"))],
            body: Vec::new(),
        };
        self.serve_inner(app_id, req, true)?;
        self.persist_boot(app_id);
        Ok(())
    }

    /// Serve one HTTP request in the app's guest.
    pub fn serve(&self, app_id: &str, req: Request) -> Result<Reply, ServeError> {
        self.serve_inner(app_id, req, false)
    }

    /// Queue the request off the server runtime, then await the guest.
    /// Checkout stays off this task: addon wasm is synchronous and panics if
    /// it nests `block_on` on the server's runtime. The waiting guest is a
    /// future, so this task does not hold a thread after the request is queued.
    pub async fn serve_async(&self, app_id: &str, req: Request) -> Result<Reply, ServeError> {
        let rt = self.clone();
        let app_id = app_id.to_string();
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.inner.workers.spawn(Box::new(move || {
            let _ = tx.send(rt.queue_for_async(&app_id, req));
        }));
        let queued = rx
            .await
            .map_err(|_| ServeError::Guest(GuestFailure::Stopped))??;
        match queued {
            QueuedReq::Done(reply) => reply,
            QueuedReq::Socket(p) => {
                let raw = self.raw_reply(
                    &p.app_id,
                    p.timeout,
                    crate::sock::SockHub::recv_async(p.rx, p.timeout).await,
                )?;
                self.finish_socket(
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
        }
    }

    fn queue_for_async(&self, app_id: &str, req: Request) -> Result<QueuedReq, ServeError> {
        let started = Instant::now();
        self.admit(app_id)?;
        let mut retried = false;
        loop {
            let lease = self.checkout(app_id, WakeMode::Full)?;
            if !lease.slot.has_guest {
                return Err(ServeError::NotDeployed);
            }
            let hub = {
                let warm = lease.slot.warm.lock().expect("warm slot poisoned");
                warm.socket_hub()
            };
            if let Some(hub) = hub {
                return self.queue_socket(app_id, started, lease, hub, req);
            }
            let headers: Vec<(String, String)> = req
                .headers
                .iter()
                .filter(|(k, _)| !k.eq_ignore_ascii_case(REQUEST_ID_HEADER))
                .cloned()
                .collect();
            let input = encode_request(&req.method, &req.path, &req.query, &headers, &req.body);
            let timeout = lease.slot.limits.request_timeout_ms;
            match self.run_task(app_id, &lease.slot, abi::TASK_REQUEST, &input, timeout) {
                Err(GuestFailure::Stopped) if !retried => {
                    retried = true;
                    self.forget_slot(app_id, &lease.slot);
                }
                Err(f) => return Err(ServeError::Guest(f)),
                Ok(bytes) => {
                    self.inner.orgs.record_request(app_id, 0);
                    let (status, headers, body, _) = parse_response(&bytes).map_err(|e| {
                        ServeError::Guest(GuestFailure::BadReply(
                            e.context("invalid guest-io response"),
                        ))
                    })?;
                    return Ok(QueuedReq::Done(Ok(Reply {
                        status,
                        headers,
                        body,
                        meta: self.meta(started, lease.cold, &lease.slot),
                    })));
                }
            }
        }
    }

    fn queue_socket(
        &self,
        app_id: &str,
        started: Instant,
        lease: Lease,
        hub: Arc<crate::sock::SockHub>,
        req: Request,
    ) -> Result<QueuedReq, ServeError> {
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
        Ok(QueuedReq::Socket(SocketWait {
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
        }))
    }

    fn serve_inner(&self, app_id: &str, req: Request, boot: bool) -> Result<Reply, ServeError> {
        let started = Instant::now();
        self.admit(app_id)?;
        let mut retried = false;
        loop {
            let lease = self.checkout(app_id, WakeMode::Full)?;
            if !lease.slot.has_guest {
                return Err(ServeError::NotDeployed);
            }
            let hub = {
                let warm = lease.slot.warm.lock().expect("warm slot poisoned");
                warm.socket_hub()
            };
            if let Some(hub) = hub {
                return self.serve_socket(app_id, started, &lease, hub, &req, boot);
            }
            let headers: Vec<(String, String)> = req
                .headers
                .iter()
                .filter(|(k, _)| !k.eq_ignore_ascii_case(REQUEST_ID_HEADER))
                .cloned()
                .collect();
            let input = encode_request(&req.method, &req.path, &req.query, &headers, &req.body);
            let timeout = if boot {
                lease
                    .slot
                    .limits
                    .boot_timeout_ms
                    .max(lease.slot.limits.request_timeout_ms)
            } else {
                lease.slot.limits.request_timeout_ms
            };
            match self.run_task(app_id, &lease.slot, abi::TASK_REQUEST, &input, timeout) {
                Err(GuestFailure::Stopped) if !retried => {
                    retried = true;
                    self.forget_slot(app_id, &lease.slot);
                }
                Err(f) => return Err(ServeError::Guest(f)),
                Ok(bytes) => {
                    self.inner.orgs.record_request(app_id, 0);
                    let (status, headers, body, _) = parse_response(&bytes).map_err(|e| {
                        ServeError::Guest(GuestFailure::BadReply(
                            e.context("invalid guest-io response"),
                        ))
                    })?;
                    return Ok(Reply {
                        status,
                        headers,
                        body,
                        meta: self.meta(started, lease.cold, &lease.slot),
                    });
                }
            }
        }
    }

    fn serve_socket(
        &self,
        app_id: &str,
        started: Instant,
        lease: &crate::pool::Lease,
        hub: Arc<crate::sock::SockHub>,
        req: &Request,
        boot: bool,
    ) -> Result<Reply, ServeError> {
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
        let ms = if boot {
            lease
                .slot
                .limits
                .boot_timeout_ms
                .max(lease.slot.limits.request_timeout_ms)
        } else {
            lease.slot.limits.request_timeout_ms
        };
        let timeout = Duration::from_millis(ms);
        let (files0, sql0, exch0) = hub.op_counts();
        let rx = hub.push(bytes).map_err(|e| ServeError::Internal(e))?;
        let raw = self.raw_reply(app_id, timeout, crate::sock::SockHub::recv(rx, timeout))?;
        self.finish_socket(app_id, started, lease, &hub, req, files0, sql0, exch0, raw)
    }

    fn raw_reply(
        &self,
        app_id: &str,
        timeout: Duration,
        raw: Result<Vec<u8>, RecvTimeoutError>,
    ) -> Result<Vec<u8>, ServeError> {
        match raw {
            Ok(bytes) => Ok(bytes),
            Err(RecvTimeoutError::Timeout) => {
                self.log(
                    app_id,
                    "error",
                    "host",
                    &format!("request timed out after {}ms", timeout.as_millis()),
                );
                Err(ServeError::Guest(GuestFailure::Timeout))
            }
            Err(RecvTimeoutError::Disconnected) => Err(ServeError::Guest(GuestFailure::Stopped)),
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

    /// Run the app's command handler with `input` (a one-off run).
    pub fn run_command(
        &self,
        app_id: &str,
        input: &[u8],
        timeout_ms: u64,
    ) -> Result<Vec<u8>, ServeError> {
        self.admit(app_id)?;
        let (bytes, _, _) = self.run(app_id, abi::TASK_COMMAND, input, Some(timeout_ms))?;
        self.inner.orgs.record_request(app_id, 0);
        Ok(bytes)
    }

    /// Lease a warm guest and run one task on it. A slot that stopped
    /// between checkout and start is replaced once.
    fn run(
        &self,
        app_id: &str,
        kind: i32,
        input: &[u8],
        timeout_ms: Option<u64>,
    ) -> Result<(Vec<u8>, bool, Slot), ServeError> {
        let mut retried = false;
        loop {
            let lease = self.checkout(app_id, WakeMode::Full)?;
            if !lease.slot.has_guest {
                return Err(ServeError::NotDeployed);
            }
            let timeout = timeout_ms.unwrap_or(lease.slot.limits.request_timeout_ms);
            match self.run_task(app_id, &lease.slot, kind, input, timeout) {
                Err(GuestFailure::Stopped) if !retried => {
                    retried = true;
                    self.forget_slot(app_id, &lease.slot);
                }
                Err(f) => return Err(ServeError::Guest(f)),
                Ok(bytes) => {
                    let slot = lease.slot.clone();
                    return Ok((bytes, lease.cold, slot));
                }
            }
        }
    }

    fn run_task(
        &self,
        app_id: &str,
        slot: &Slot,
        kind: i32,
        input: &[u8],
        timeout_ms: u64,
    ) -> Result<Vec<u8>, GuestFailure> {
        let (done, result) = mpsc::sync_channel(1);
        let started = {
            let mut w = slot.warm.lock().expect("warm slot poisoned");
            w.start(kind, input, done)
                .map(|(task, turn)| (task, turn, w.op_env()))
        };
        let task = match started {
            Ok((task, turn, env)) => {
                self.after_turn(app_id, slot, &env, turn);
                task
            }
            Err(f) => {
                if f.poisons_instance() {
                    self.fail_slot(app_id, slot, &f);
                }
                return Err(f);
            }
        };
        match result.recv_timeout(Duration::from_millis(timeout_ms)) {
            Ok(r) => r,
            Err(RecvTimeoutError::Disconnected) => Err(GuestFailure::Stopped),
            Err(RecvTimeoutError::Timeout) => {
                let cancelled = {
                    let mut w = slot.warm.lock().expect("warm slot poisoned");
                    if let Ok(r) = result.try_recv() {
                        return r;
                    }
                    w.cancel(task).map(|turn| (turn, w.op_env()))
                };
                match cancelled {
                    Ok((turn, env)) => self.after_turn(app_id, slot, &env, turn),
                    Err(f) => self.fail_slot(app_id, slot, &f),
                }
                self.log(
                    app_id,
                    "error",
                    "host",
                    &format!("request timed out after {timeout_ms}ms"),
                );
                Err(GuestFailure::Timeout)
            }
        }
    }

    /// Meter a turn and hand its operations to workers.
    fn after_turn(&self, app_id: &str, slot: &Slot, env: &Arc<OpEnv>, turn: Turn) {
        self.inner.orgs.add_cpu(app_id, turn.fuel_used);
        for s in turn.submitted {
            let weak = Arc::downgrade(&self.inner);
            let app = app_id.to_string();
            let slot = slot.clone();
            match ops::sleep_for(s.kind, &s.payload) {
                Some(delay) => self.inner.workers.after(
                    delay,
                    Box::new(move || deliver(weak, &app, &slot, s.op, abi::STATUS_OK, Vec::new())),
                ),
                None => {
                    let env = Arc::clone(env);
                    self.inner.workers.spawn(Box::new(move || {
                        let (status, payload) = ops::run(&env, s.kind, &s.payload);
                        deliver(weak, &app, &slot, s.op, status, payload);
                    }));
                }
            }
        }
    }

    /// Fail every task on the slot and take it out of service.
    fn fail_slot(&self, app_id: &str, slot: &Slot, failure: &GuestFailure) {
        tracing::warn!("{app_id}: {failure}");
        slot.warm
            .lock()
            .expect("warm slot poisoned")
            .close(Some(failure));
        // The next wake must not restore the state that failed.
        self.restart_slot(app_id, slot);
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
        if let Some(reply) = self.merged_engine_call(app_id, kind, packet)? {
            return reply;
        }
        let (lease, addon) = self.addon_lease(app_id, kind)?;
        let (result, used) = addon
            .lock()
            .expect("addon poisoned")
            .call_packet(packet, u64::MAX / 4);
        self.inner.orgs.add_cpu(app_id, used);
        drop(lease);
        result.map_err(ServeError::Internal)
    }

    /// The deployed guest has `kind` linked in (one wasm).
    fn has_merged(&self, app_id: &str, kind: &str) -> bool {
        let Ok(dir) = self.app_dir(app_id) else {
            return false;
        };
        matches!(self.load_guest(app_id, &dir), Ok(Some(g)) if g.merged_kinds().contains(&kind))
    }

    /// Engine linked into the deployed guest: run the packet inside that
    /// guest (full wake). `None` when the deploy has no such merged engine, so
    /// the sibling addon serves it (e.g. before the first deploy).
    fn merged_engine_call(
        &self,
        app_id: &str,
        kind: &str,
        packet: &[u8],
    ) -> Result<Option<Result<Vec<u8>, ServeError>>, ServeError> {
        if !self.has_merged(app_id, kind) {
            return Ok(None);
        }
        let lease = self.checkout(app_id, WakeMode::Full)?;
        let hub = lease.slot.warm.lock().expect("warm slot poisoned").socket_hub();
        let result = match hub {
            Some(hub) => hub
                .engine_call(kind, packet.to_vec(), std::time::Duration::from_secs(120))
                .map_err(|e| ServeError::Internal(anyhow::anyhow!("merged {kind}: {e}"))),
            None => Err(ServeError::Internal(anyhow::anyhow!(
                "merged {kind} needs a socket guest"
            ))),
        };
        drop(lease);
        Ok(Some(result))
    }

    /// libSQL HTTP pipeline (`/v2/pipeline` body) against the app's SQLite.
    pub fn sqlite_execute(&self, app_id: &str, body: &[u8]) -> Result<Vec<u8>, ServeError> {
        self.admit(app_id)?;
        let out = if self.has_merged(app_id, "sqlite") {
            let lease = self.checkout(app_id, WakeMode::Full)?;
            let hub = lease.slot.warm.lock().expect("warm slot poisoned").socket_hub();
            let out = match hub {
                Some(hub) => sqlite_job::handle_libsql_with(
                    &mut |req: &[u8]| {
                        hub.engine_call("sqlite", req.to_vec(), std::time::Duration::from_secs(120))
                            .map_err(|e| anyhow::anyhow!("merged sqlite: {e}"))
                    },
                    body,
                ),
                None => Err(anyhow::anyhow!("merged sqlite needs a socket guest")),
            };
            drop(lease);
            out
        } else {
            let (lease, addon) = self.addon_lease(app_id, "sqlite")?;
            let out = {
                let mut a = addon.lock().expect("addon poisoned");
                sqlite_job::handle_libsql(&mut a, body)
            };
            drop(lease);
            out
        };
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

fn deliver(rt: Weak<Inner>, app_id: &str, slot: &Slot, op: u32, status: i32, payload: Vec<u8>) {
    let Some(inner) = rt.upgrade() else {
        return;
    };
    let rt = Runtime { inner };
    let woke = {
        let mut w = slot.warm.lock().expect("warm slot poisoned");
        w.deliver(op, status, &payload)
            .map(|turn| (turn, w.op_env()))
    };
    match woke {
        Ok((turn, env)) => rt.after_turn(app_id, slot, &env, turn),
        Err(f) => rt.fail_slot(app_id, slot, &f),
    }
}
