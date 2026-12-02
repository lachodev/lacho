//! An app's TLS connection, passed through to the server it names.
//!
//! The app's own TLS library (rustls) encrypts; the host reads only the
//! server name from the ClientHello, connects there once egress admits it,
//! and moves bytes both ways. Two host threads per connection: one writes
//! what the app sends, one reads what the server sends and wakes the app.

use std::io::{Read, Write};
use std::net::{Shutdown, TcpStream};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use crate::egress::{FetchCallContext, StreamTarget};

/// The largest read handed to the app in one call.
const READ_CHUNK: usize = 64 * 1024;

/// The server name (SNI) of a TLS ClientHello record, when `bytes` start
/// with a whole one.
pub(crate) fn server_name(bytes: &[u8]) -> Option<String> {
    // Record: type 22 (handshake), version, length.
    if bytes.len() < 5 || bytes[0] != 0x16 {
        return None;
    }
    let record_len = u16::from_be_bytes([bytes[3], bytes[4]]) as usize;
    let record = bytes.get(5..5 + record_len)?;
    // Handshake: type 1 (ClientHello), 3-byte length.
    if record.len() < 4 || record[0] != 0x01 {
        return None;
    }
    let mut r = Cursor(&record[4..]);
    r.skip(2 + 32)?; // client version, random
    let session = r.u8()? as usize;
    r.skip(session)?;
    let suites = r.u16()? as usize;
    r.skip(suites)?;
    let compression = r.u8()? as usize;
    r.skip(compression)?;
    let ext_len = r.u16()? as usize;
    let mut exts = Cursor(r.take(ext_len)?);
    while !exts.0.is_empty() {
        let kind = exts.u16()?;
        let len = exts.u16()? as usize;
        let body = exts.take(len)?;
        if kind != 0 {
            continue;
        }
        // server_name: list length, then (type 0 = host_name, length, name).
        let mut list = Cursor(body);
        let list_len = list.u16()? as usize;
        let mut names = Cursor(list.take(list_len)?);
        while !names.0.is_empty() {
            let name_type = names.u8()?;
            let name_len = names.u16()? as usize;
            let name = names.take(name_len)?;
            if name_type == 0 {
                let name = std::str::from_utf8(name).ok()?;
                if !name.is_empty() && name.bytes().all(|b| b.is_ascii_graphic()) {
                    return Some(name.to_ascii_lowercase());
                }
            }
        }
        return None;
    }
    None
}

struct Cursor<'a>(&'a [u8]);

impl<'a> Cursor<'a> {
    fn take(&mut self, n: usize) -> Option<&'a [u8]> {
        if self.0.len() < n {
            return None;
        }
        let (head, rest) = self.0.split_at(n);
        self.0 = rest;
        Some(head)
    }

    fn skip(&mut self, n: usize) -> Option<()> {
        self.take(n).map(|_| ())
    }

    fn u8(&mut self) -> Option<u8> {
        self.take(1).map(|b| b[0])
    }

    fn u16(&mut self) -> Option<u16> {
        self.take(2).map(|b| u16::from_be_bytes([b[0], b[1]]))
    }
}

/// What the server sent that the app has not read yet.
#[derive(Default)]
struct Inbound {
    bytes: Vec<u8>,
    /// The server closed its side.
    eof: bool,
    /// The connection failed (connect refused, reset).
    failed: Option<String>,
}

pub(crate) enum StreamRead {
    Data(Vec<u8>),
    Eof,
    Pending,
    Failed,
}

pub(crate) struct Relay {
    inbound: Mutex<Inbound>,
    out: Mutex<Option<Sender<Vec<u8>>>>,
    socket: Mutex<Option<TcpStream>>,
}

impl Relay {
    /// Connect to `target` on a host thread and start passing bytes. `wake`
    /// runs whenever the app has something new to read.
    pub(crate) fn open(
        target: StreamTarget,
        ctx: FetchCallContext,
        server: String,
        wake: Arc<dyn Fn() + Send + Sync>,
    ) -> Arc<Relay> {
        let (tx, rx) = mpsc::channel();
        let relay = Arc::new(Relay {
            inbound: Mutex::new(Inbound::default()),
            out: Mutex::new(Some(tx)),
            socket: Mutex::new(None),
        });
        let this = Arc::clone(&relay);
        let timeout = Duration::from_millis(ctx.limits.egress_timeout_ms.max(1));
        let spawned = std::thread::Builder::new()
            .name("lacho-tls".into())
            .spawn(move || this.run(target, ctx, server, rx, timeout, wake));
        if let Err(e) = spawned {
            relay.fail(format!("start the connection thread: {e}"));
        }
        relay
    }

    fn run(
        self: Arc<Self>,
        target: StreamTarget,
        ctx: FetchCallContext,
        server: String,
        rx: Receiver<Vec<u8>>,
        timeout: Duration,
        wake: Arc<dyn Fn() + Send + Sync>,
    ) {
        let stream = match target.connect(timeout) {
            Ok(stream) => stream,
            Err(e) => {
                let line = format!("{} TLS connection to {server} failed: {e:#}", ctx.app_id);
                log(&ctx, &line);
                self.fail(line);
                wake();
                return;
            }
        };
        let (Ok(reader), Ok(writer)) = (stream.try_clone(), stream.try_clone()) else {
            self.fail("clone the connection".into());
            wake();
            return;
        };
        *self.socket.lock().expect("relay poisoned") = Some(stream);
        // The app may already have hung up while this connected.
        if self.out.lock().expect("relay poisoned").is_none() {
            self.close();
            return;
        }
        let write_side = Arc::clone(&self);
        let spawned = std::thread::Builder::new()
            .name("lacho-tls-write".into())
            .spawn(move || write_side.write_loop(writer, rx));
        if spawned.is_err() {
            self.fail("start the write thread".into());
            wake();
            return;
        }
        self.read_loop(reader, &ctx, &wake);
    }

    fn write_loop(&self, mut socket: TcpStream, rx: Receiver<Vec<u8>>) {
        for chunk in rx {
            if socket.write_all(&chunk).is_err() {
                return;
            }
        }
        // The app is done sending.
        let _ = socket.shutdown(Shutdown::Write);
    }

    fn read_loop(&self, mut socket: TcpStream, ctx: &FetchCallContext, wake: &Arc<dyn Fn() + Send + Sync>) {
        let mut buf = vec![0u8; READ_CHUNK];
        loop {
            match socket.read(&mut buf) {
                Ok(0) => {
                    self.inbound.lock().expect("relay poisoned").eof = true;
                    wake();
                    return;
                }
                Ok(n) => {
                    if let Some(orgs) = &ctx.orgs {
                        orgs.record_egress(&ctx.app_id, n as u64);
                    }
                    self.inbound
                        .lock()
                        .expect("relay poisoned")
                        .bytes
                        .extend_from_slice(&buf[..n]);
                    wake();
                }
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                Err(e) => {
                    let closed = self.out.lock().expect("relay poisoned").is_none();
                    if !closed {
                        self.fail(format!("connection lost: {e}"));
                    }
                    wake();
                    return;
                }
            }
        }
    }

    fn fail(&self, why: String) {
        let mut inbound = self.inbound.lock().expect("relay poisoned");
        if inbound.failed.is_none() {
            inbound.failed = Some(why);
        }
    }

    /// Queue bytes for the server. `false` when the connection failed.
    pub(crate) fn send(&self, bytes: &[u8]) -> bool {
        if self.inbound.lock().expect("relay poisoned").failed.is_some() {
            return false;
        }
        match &*self.out.lock().expect("relay poisoned") {
            Some(tx) => tx.send(bytes.to_vec()).is_ok(),
            None => false,
        }
    }

    /// Up to `cap` bytes the server sent, or why there are none.
    pub(crate) fn read(&self, cap: usize) -> StreamRead {
        let mut inbound = self.inbound.lock().expect("relay poisoned");
        if !inbound.bytes.is_empty() {
            let n = inbound.bytes.len().min(cap.max(1));
            let rest = inbound.bytes.split_off(n);
            let head = std::mem::replace(&mut inbound.bytes, rest);
            return StreamRead::Data(head);
        }
        if inbound.failed.is_some() {
            return StreamRead::Failed;
        }
        if inbound.eof {
            return StreamRead::Eof;
        }
        StreamRead::Pending
    }

    /// The app hung up, or stopped: both threads end.
    pub(crate) fn close(&self) {
        self.out.lock().expect("relay poisoned").take();
        if let Some(socket) = self.socket.lock().expect("relay poisoned").take() {
            let _ = socket.shutdown(Shutdown::Both);
        }
    }
}

impl Drop for Relay {
    fn drop(&mut self) {
        self.close();
    }
}

fn log(ctx: &FetchCallContext, line: &str) {
    tracing::info!("{line}");
    if !ctx.durable_dir.as_os_str().is_empty() {
        let _ = crate::app_logs::append(&ctx.durable_dir, "error", "host", line);
    }
}

#[cfg(test)]
mod tests {
    use super::server_name;

    /// A ClientHello as rustls 0.23 writes it, for `api.example.com`.
    fn hello(name: &str) -> Vec<u8> {
        let mut sni = Vec::new();
        sni.extend_from_slice(&((name.len() + 3) as u16).to_be_bytes());
        sni.push(0);
        sni.extend_from_slice(&(name.len() as u16).to_be_bytes());
        sni.extend_from_slice(name.as_bytes());
        let mut exts = Vec::new();
        // An extension before SNI (supported_versions), then SNI.
        exts.extend_from_slice(&[0x00, 0x2b, 0x00, 0x03, 0x02, 0x03, 0x04]);
        exts.extend_from_slice(&0u16.to_be_bytes());
        exts.extend_from_slice(&(sni.len() as u16).to_be_bytes());
        exts.extend_from_slice(&sni);
        let mut body = vec![0x03, 0x03];
        body.extend_from_slice(&[7u8; 32]);
        body.push(32);
        body.extend_from_slice(&[9u8; 32]);
        body.extend_from_slice(&[0x00, 0x02, 0x13, 0x01]);
        body.extend_from_slice(&[0x01, 0x00]);
        body.extend_from_slice(&(exts.len() as u16).to_be_bytes());
        body.extend_from_slice(&exts);
        let mut hs = vec![0x01];
        hs.extend_from_slice(&(body.len() as u32).to_be_bytes()[1..]);
        hs.extend_from_slice(&body);
        let mut rec = vec![0x16, 0x03, 0x01];
        rec.extend_from_slice(&(hs.len() as u16).to_be_bytes());
        rec.extend_from_slice(&hs);
        rec
    }

    #[test]
    fn reads_the_server_name_of_a_client_hello() {
        assert_eq!(server_name(&hello("API.Example.com")).as_deref(), Some("api.example.com"));
    }

    #[test]
    fn a_partial_or_other_record_has_no_name() {
        let whole = hello("api.example.com");
        assert_eq!(server_name(&whole[..whole.len() - 1]), None);
        assert_eq!(server_name(b"GET / HTTP/1.1\r\n\r\n"), None);
        let mut alert = whole.clone();
        alert[0] = 0x15;
        assert_eq!(server_name(&alert), None);
    }
}
