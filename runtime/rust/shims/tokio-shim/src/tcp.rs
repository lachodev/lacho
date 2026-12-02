//! `tokio::net` for this target. Bind records the address the program asked
//! for and does not open a port. Accept yields the request the host already
//! has. Connect ignores the address and lets the written bytes pick Postgres,
//! Valkey, or HTTP.

use std::future::Future;
use std::io::{self, ErrorKind};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, SocketAddrV4, SocketAddrV6};
use std::pin::Pin;
use std::sync::{Mutex, MutexGuard};
use std::task::{Context, Poll, Waker};

use tokio_real::io::{AsyncRead, AsyncWrite, ReadBuf};

use crate::classify::{classify, Class};
use crate::host;
use crate::park;

const CLASS_POSTGRES: i32 = 1;
const CLASS_VALKEY: i32 = 2;
const CLASS_HTTP: i32 = 3;
/// The app's own TLS: a stream through the host to the server it names.
const CLASS_TLS: i32 = 4;

pub trait ToSocketAddrs {
    fn to_socket_addr(&self) -> io::Result<SocketAddr>;
}

impl ToSocketAddrs for SocketAddr {
    fn to_socket_addr(&self) -> io::Result<SocketAddr> {
        Ok(*self)
    }
}

impl ToSocketAddrs for SocketAddrV4 {
    fn to_socket_addr(&self) -> io::Result<SocketAddr> {
        Ok(SocketAddr::V4(*self))
    }
}

impl ToSocketAddrs for SocketAddrV6 {
    fn to_socket_addr(&self) -> io::Result<SocketAddr> {
        Ok(SocketAddr::V6(*self))
    }
}

impl ToSocketAddrs for str {
    fn to_socket_addr(&self) -> io::Result<SocketAddr> {
        if let Ok(addr) = self.parse::<SocketAddr>() {
            return Ok(addr);
        }
        let (host, port) = self
            .rsplit_once(':')
            .ok_or_else(|| io::Error::new(ErrorKind::InvalidInput, "address has no port"))?;
        let port: u16 = port
            .parse()
            .map_err(|_| io::Error::new(ErrorKind::InvalidInput, "address has no port"))?;
        let ip = if host == "localhost" || host.is_empty() {
            IpAddr::V4(Ipv4Addr::LOCALHOST)
        } else if let Ok(ip) = host.parse::<IpAddr>() {
            ip
        } else {
            IpAddr::V4(Ipv4Addr::UNSPECIFIED)
        };
        Ok(SocketAddr::new(ip, port))
    }
}

impl ToSocketAddrs for String {
    fn to_socket_addr(&self) -> io::Result<SocketAddr> {
        self.as_str().to_socket_addr()
    }
}

impl<T: ToSocketAddrs + ?Sized> ToSocketAddrs for &T {
    fn to_socket_addr(&self) -> io::Result<SocketAddr> {
        (**self).to_socket_addr()
    }
}

impl ToSocketAddrs for (Ipv4Addr, u16) {
    fn to_socket_addr(&self) -> io::Result<SocketAddr> {
        Ok(SocketAddr::from(*self))
    }
}

impl ToSocketAddrs for (Ipv6Addr, u16) {
    fn to_socket_addr(&self) -> io::Result<SocketAddr> {
        Ok(SocketAddr::from(*self))
    }
}

impl ToSocketAddrs for (IpAddr, u16) {
    fn to_socket_addr(&self) -> io::Result<SocketAddr> {
        Ok(SocketAddr::new(self.0, self.1))
    }
}

impl ToSocketAddrs for (&str, u16) {
    fn to_socket_addr(&self) -> io::Result<SocketAddr> {
        format!("{}:{}", self.0, self.1).to_socket_addr()
    }
}

/// The addresses of `host`. There is no name service here and none is
/// needed: a connection's address is not used, its bytes say where it goes.
/// A name gets one address, so a client that tries each address tries once.
pub async fn lookup_host<T: ToSocketAddrs>(host: T) -> io::Result<impl Iterator<Item = SocketAddr>> {
    Ok(std::iter::once(host.to_socket_addr()?))
}

/// The socket Hyper builds before `connect`: a `socket2` fd handed through
/// `std::net::TcpStream`. The number is the host dial id, not an OS socket.
#[derive(Debug)]
pub struct TcpSocket {
    id: u32,
}

impl TcpSocket {
    pub fn from_std_stream(stream: std::net::TcpStream) -> TcpSocket {
        let fd = std::os::fd::AsRawFd::as_raw_fd(&stream);
        std::mem::forget(stream);
        TcpSocket {
            id: (fd & !(1 << 30)) as u32,
        }
    }

    pub fn set_reuseaddr(&self, _reuseaddr: bool) -> io::Result<()> {
        Ok(())
    }

    pub fn set_send_buffer_size(&self, _size: u32) -> io::Result<()> {
        Ok(())
    }

    pub fn set_recv_buffer_size(&self, _size: u32) -> io::Result<()> {
        Ok(())
    }

    pub async fn connect(self, addr: SocketAddr) -> io::Result<TcpStream> {
        Ok(TcpStream {
            local: SocketAddr::from(([127, 0, 0, 1], 0)),
            peer: addr,
            mode: Mutex::new(Mode::dial(self.id, addr.port())),
        })
    }
}

#[derive(Debug)]
pub struct TcpListener {
    local: SocketAddr,
}

impl TcpListener {
    pub async fn bind<A: ToSocketAddrs>(addr: A) -> io::Result<TcpListener> {
        Ok(TcpListener {
            local: addr.to_socket_addr()?,
        })
    }

    pub fn local_addr(&self) -> io::Result<SocketAddr> {
        Ok(self.local)
    }

    pub fn accept(&self) -> impl Future<Output = io::Result<(TcpStream, SocketAddr)>> + '_ {
        std::future::poll_fn(|cx| self.poll_accept(cx))
    }

    fn poll_accept(&self, cx: &mut Context<'_>) -> Poll<io::Result<(TcpStream, SocketAddr)>> {
        let peer = SocketAddr::from(([127, 0, 0, 1], 1));
        match take_request() {
            Poll::Ready(stream) => Poll::Ready(stream.map(|stream| (stream, peer))),
            Poll::Pending => {
                park::register(cx.waker());
                match take_request() {
                    Poll::Ready(stream) => Poll::Ready(stream.map(|stream| (stream, peer))),
                    Poll::Pending => Poll::Pending,
                }
            }
        }
    }
}

fn take_request() -> Poll<io::Result<TcpStream>> {
    let accepted = host::lacho_try_accept();
    if accepted.rc == 0 {
        return Poll::Pending;
    }
    if accepted.rc < 0 {
        return Poll::Ready(Err(io::Error::new(
            ErrorKind::ConnectionAborted,
            "listener closed",
        )));
    }
    Poll::Ready(Ok(TcpStream::accepted(accepted.id as u32, accepted.bytes)))
}

enum Mode {
    Accepted {
        id: u32,
        incoming: Vec<u8>,
        read_at: usize,
        outgoing: Vec<u8>,
        sent: bool,
    },
    Dial {
        id: u32,
        /// The port the program connected to (0 when it is not known).
        port: u16,
        outgoing: Vec<u8>,
        incoming: Vec<u8>,
        read_at: usize,
        /// Bytes of `outgoing` already handed to the host.
        sent: usize,
        /// Length of the message currently in flight. Zero when idle.
        round: usize,
        /// What the connection turned out to be (`CLASS_*`); 0 before its
        /// first message.
        class: i32,
        /// The other side ended it: a Postgres session after its goodbye or
        /// a fatal error.
        closed: bool,
        /// The task waiting to read: woken when a reply is in, and when
        /// there is something new to send (reading is what sends it).
        reader: Option<Waker>,
    },
}

impl Mode {
    fn dial(id: u32, port: u16) -> Mode {
        Mode::Dial {
            id,
            port,
            outgoing: Vec::new(),
            incoming: Vec::new(),
            read_at: 0,
            sent: 0,
            round: 0,
            class: 0,
            closed: false,
            reader: None,
        }
    }
}

/// What a read finds.
enum Avail {
    Data,
    Eof,
}

#[derive(Debug)]
pub struct TcpStream {
    local: SocketAddr,
    peer: SocketAddr,
    mode: Mutex<Mode>,
}

impl std::fmt::Debug for Mode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Mode::Accepted { id, .. } => write!(f, "accepted {id}"),
            Mode::Dial { id, .. } => write!(f, "dial {id}"),
        }
    }
}

impl TcpStream {
    fn accepted(id: u32, incoming: Vec<u8>) -> Self {
        Self {
            local: SocketAddr::from(([0, 0, 0, 0], 0)),
            peer: SocketAddr::from(([127, 0, 0, 1], 1)),
            mode: Mutex::new(Mode::Accepted {
                id,
                incoming,
                read_at: 0,
                outgoing: Vec::new(),
                sent: false,
            }),
        }
    }

    fn mode(&self) -> MutexGuard<'_, Mode> {
        self.mode.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub async fn connect<A: ToSocketAddrs>(addr: A) -> io::Result<TcpStream> {
        let peer = addr.to_socket_addr()?;
        let id = host::lacho_dial();
        if id < 0 {
            return Err(io::Error::other("connect failed"));
        }
        Ok(TcpStream {
            local: SocketAddr::from(([127, 0, 0, 1], 0)),
            peer,
            mode: Mutex::new(Mode::dial(id as u32, peer.port())),
        })
    }

    /// A dialed connection as a `std::net::TcpStream`, so a client can set
    /// socket options on it through `socket2` and hand it back (`redis`
    /// does). It carries the dial id as `TcpSocket` takes it. Only before
    /// anything was written: the bytes written so far live in this stream.
    pub fn into_std(self) -> io::Result<std::net::TcpStream> {
        let fd = match &*self.mode() {
            Mode::Dial { id, outgoing, sent: 0, class: 0, .. } if outgoing.is_empty() => {
                (*id as i32) | (1 << 30)
            }
            _ => {
                return Err(io::Error::new(
                    io::ErrorKind::Unsupported,
                    "into_std on a connection already in use",
                ))
            }
        };
        let mut this = std::mem::ManuallyDrop::new(self);
        // SAFETY: `this` is never used again; its drop (which hangs the
        // connection up) is skipped, and its mutex is dropped once here.
        unsafe { std::ptr::drop_in_place(&mut this.mode) };
        // SAFETY: the number names the host connection, as `as_raw_fd` gives it.
        Ok(unsafe { std::os::fd::FromRawFd::from_raw_fd(fd) })
    }

    /// The connection a `std::net::TcpStream` from `into_std` names.
    pub fn from_std(stream: std::net::TcpStream) -> io::Result<TcpStream> {
        let id = TcpSocket::from_std_stream(stream).id;
        Ok(TcpStream {
            local: SocketAddr::from(([127, 0, 0, 1], 0)),
            peer: SocketAddr::from(([127, 0, 0, 1], 0)),
            // The port did not come along; TLS's own is assumed.
            mode: Mutex::new(Mode::dial(id, 0)),
        })
    }

    pub fn local_addr(&self) -> io::Result<SocketAddr> {
        Ok(self.local)
    }

    pub fn peer_addr(&self) -> io::Result<SocketAddr> {
        Ok(self.peer)
    }

    pub fn set_nodelay(&self, _nodelay: bool) -> io::Result<()> {
        Ok(())
    }

    /// Read what has arrived, without waiting. `WouldBlock` when nothing
    /// has: `readable` or `poll_read_ready` then says when to try again.
    pub fn try_read(&self, buf: &mut [u8]) -> io::Result<usize> {
        let mut mode = self.mode();
        match mode.poll_avail(None) {
            Poll::Pending => Err(io::Error::new(ErrorKind::WouldBlock, "no data")),
            Poll::Ready(Err(e)) => Err(e),
            Poll::Ready(Ok(Avail::Eof)) => Ok(0),
            Poll::Ready(Ok(Avail::Data)) => Ok(mode.take(buf.len(), |bytes| {
                buf[..bytes.len()].copy_from_slice(bytes)
            })),
        }
    }

    pub fn try_read_buf<B: bytes::BufMut>(&self, buf: &mut B) -> io::Result<usize> {
        let mut mode = self.mode();
        match mode.poll_avail(None) {
            Poll::Pending => Err(io::Error::new(ErrorKind::WouldBlock, "no data")),
            Poll::Ready(Err(e)) => Err(e),
            Poll::Ready(Ok(Avail::Eof)) => Ok(0),
            Poll::Ready(Ok(Avail::Data)) => {
                Ok(mode.take(buf.remaining_mut(), |bytes| buf.put_slice(bytes)))
            }
        }
    }

    /// Queue bytes to send. They go out with the read that waits for their
    /// answer (or a flush), as one message to the host.
    pub fn try_write(&self, buf: &[u8]) -> io::Result<usize> {
        let mut mode = self.mode();
        mode.push(buf);
        mode.finish();
        Ok(buf.len())
    }

    pub fn poll_read_ready(&self, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        self.mode().poll_avail(Some(cx.waker())).map(|r| r.map(|_| ()))
    }

    pub fn poll_write_ready(&self, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }

    pub async fn readable(&self) -> io::Result<()> {
        std::future::poll_fn(|cx| self.poll_read_ready(cx)).await
    }

    pub async fn writable(&self) -> io::Result<()> {
        Ok(())
    }
}

impl Mode {
    /// The id the host knows this connection by.
    fn id(&self) -> u32 {
        match self {
            Mode::Accepted { id, .. } | Mode::Dial { id, .. } => *id,
        }
    }

    /// Queue `buf` to send, and wake the reader: its read sends it.
    fn push(&mut self, buf: &[u8]) {
        match self {
            Mode::Accepted { outgoing, .. } => outgoing.extend_from_slice(buf),
            Mode::Dial { outgoing, reader, .. } => {
                outgoing.extend_from_slice(buf);
                if let Some(reader) = reader.take() {
                    reader.wake();
                }
            }
        }
    }

    /// Hand up to `max` arrived bytes to `put`; how many.
    fn take(&mut self, max: usize, put: impl FnOnce(&[u8])) -> usize {
        match self {
            Mode::Accepted { incoming, read_at, .. } | Mode::Dial { incoming, read_at, .. } => {
                let n = (incoming.len() - *read_at).min(max);
                put(&incoming[*read_at..*read_at + n]);
                *read_at += n;
                n
            }
        }
    }

    /// Whether a read has bytes, has reached the end, or must wait. A dialed
    /// connection sends what is written here and takes the reply. `waker`
    /// is woken when it is worth asking again.
    fn poll_avail(&mut self, waker: Option<&Waker>) -> Poll<io::Result<Avail>> {
        let arrived = |mode: &Mode| match mode {
            Mode::Accepted { incoming, read_at, .. } | Mode::Dial { incoming, read_at, .. } => {
                *read_at < incoming.len()
            }
        };
        if arrived(self) {
            return Poll::Ready(Ok(Avail::Data));
        }
        let wait = |mode: &mut Mode| {
            if let Some(waker) = waker {
                park::register(waker);
                if let Mode::Dial { reader, .. } = mode {
                    *reader = Some(waker.clone());
                }
            }
            Poll::Pending
        };
        match self {
            // The request is delivered and the peer is still waiting for the
            // response. EOF here is a half-close, and hyper then drops the
            // connection before writing. Wait until the response has been sent.
            Mode::Accepted { sent: false, .. } => wait(self),
            Mode::Accepted { .. } => Poll::Ready(Ok(Avail::Eof)),
            Mode::Dial { .. } if self.is_stream() => {
                match self.exchange().and_then(|()| self.stream_recv()) {
                    Err(e) if e.kind() == ErrorKind::WouldBlock => return wait(self),
                    Err(e) => return Poll::Ready(Err(e)),
                    Ok(()) => {}
                }
                if arrived(self) {
                    return Poll::Ready(Ok(Avail::Data));
                }
                Poll::Ready(Ok(Avail::Eof))
            }
            Mode::Dial { .. } => {
                match self.exchange() {
                    Err(e) if e.kind() == ErrorKind::WouldBlock => return wait(self),
                    Err(e) => return Poll::Ready(Err(e)),
                    Ok(()) => {}
                }
                if arrived(self) {
                    return Poll::Ready(Ok(Avail::Data));
                }
                let Mode::Dial { class, closed, .. } = self else { unreachable!() };
                // A database connection stays open between its messages: the
                // next reply is what a reader waits for. It ends when the
                // database ended it. A fetch's reply is whole, then it ends.
                if matches!(*class, CLASS_POSTGRES | CLASS_VALKEY) && !*closed {
                    wait(self)
                } else {
                    Poll::Ready(Ok(Avail::Eof))
                }
            }
        }
    }

    fn finish(&mut self) {
        let Mode::Accepted {
            id, outgoing, sent, ..
        } = self
        else {
            return;
        };
        if *sent || !http_message_complete(outgoing) {
            return;
        }
        *sent = true;
        host::lacho_respond(*id as i32, outgoing);
    }
}

/// The dial id, tagged as `socket2` tags it so it is never taken for a WASI
/// fd. `socket2::SockRef::from(&stream)` reads it to set socket options.
impl std::os::fd::AsRawFd for TcpStream {
    fn as_raw_fd(&self) -> std::os::fd::RawFd {
        (self.mode().id() as i32) | (1 << 30)
    }
}

impl std::os::fd::AsFd for TcpStream {
    fn as_fd(&self) -> std::os::fd::BorrowedFd<'_> {
        // SAFETY: nothing is opened or closed through this number; it only
        // names the connection.
        unsafe { std::os::fd::BorrowedFd::borrow_raw(std::os::fd::AsRawFd::as_raw_fd(self)) }
    }
}

impl Drop for TcpStream {
    fn drop(&mut self) {
        let mut mode = self.mode();
        mode.finish();
        if let Mode::Dial { id, .. } = &*mode {
            host::lacho_hangup(*id as i32);
        }
    }
}

impl AsyncRead for TcpStream {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        if buf.remaining() == 0 {
            return Poll::Ready(Ok(()));
        }
        let mut mode = self.mode();
        match mode.poll_avail(Some(cx.waker())) {
            Poll::Pending => Poll::Pending,
            Poll::Ready(Err(e)) => Poll::Ready(Err(e)),
            Poll::Ready(Ok(Avail::Eof)) => Poll::Ready(Ok(())),
            Poll::Ready(Ok(Avail::Data)) => {
                mode.take(buf.remaining(), |bytes| buf.put_slice(bytes));
                Poll::Ready(Ok(()))
            }
        }
    }
}

impl AsyncWrite for TcpStream {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        let mut mode = self.mode();
        mode.push(buf);
        if matches!(&*mode, Mode::Dial { .. }) {
            park::register(cx.waker());
            let _ = cx.waker().wake_by_ref();
        }
        Poll::Ready(Ok(buf.len()))
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let mut mode = self.mode();
        if let Err(e) = mode.exchange() {
            if e.kind() == ErrorKind::WouldBlock {
                park::register(cx.waker());
                return Poll::Pending;
            }
            return Poll::Ready(Err(e));
        }
        mode.finish();
        Poll::Ready(Ok(()))
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        self.poll_flush(cx)
    }
}

impl Mode {
    /// Send what is written on a dialed connection, once it is a whole
    /// message, and take the reply. `WouldBlock` while the host works on it.
    fn exchange(&mut self) -> io::Result<()> {
        if self.is_stream() {
            return self.stream_send();
        }
        let Mode::Dial {
            id,
            outgoing,
            incoming,
            read_at,
            sent,
            round,
            class,
            closed,
            reader,
            ..
        } = self
        else {
            return Ok(());
        };
        if *round == 0 {
            if outgoing.len() <= *sent || !outbound_ready(&outgoing[*sent..]) {
                return Ok(());
            }
            *round = outgoing.len() - *sent;
        }
        let payload = &outgoing[*sent..*sent + *round];
        let now = match classify(payload) {
            Class::Postgres => CLASS_POSTGRES,
            Class::Valkey => CLASS_VALKEY,
            Class::Http => CLASS_HTTP,
            Class::More => return Ok(()),
            Class::Unknown => {
                return Err(io::Error::new(
                    ErrorKind::InvalidData,
                    "unrecognized connection",
                ));
            }
        };
        match host::lacho_exchange(*id as i32, now, payload)
            .map_err(|_| io::Error::other("connection failed"))?
        {
            lacho_platform_host::Exchange::Pending => {
                return Err(io::Error::new(ErrorKind::WouldBlock, "pending"));
            }
            lacho_platform_host::Exchange::Ready(bytes) => {
                *class = now;
                if now == CLASS_POSTGRES && (postgres_goodbye(payload) || postgres_fatal(&bytes)) {
                    *closed = true;
                }
                if *read_at >= incoming.len() {
                    *incoming = bytes;
                    *read_at = 0;
                } else {
                    incoming.extend_from_slice(&bytes);
                }
                // Everything sent is answered: the buffer starts over.
                *sent += *round;
                *round = 0;
                if *sent == outgoing.len() {
                    outgoing.clear();
                    *sent = 0;
                }
                if let Some(reader) = reader.take() {
                    reader.wake();
                }
            }
        }
        Ok(())
    }
}

impl Mode {
    /// A TLS connection: it began with a ClientHello (a handshake record).
    /// Its bytes go through the host as a stream, not as exchanges.
    fn is_stream(&self) -> bool {
        match self {
            Mode::Dial { class, .. } if *class == CLASS_TLS => true,
            Mode::Dial {
                class: 0,
                sent: 0,
                round: 0,
                outgoing,
                ..
            } => outgoing.first() == Some(&0x16),
            _ => false,
        }
    }

    /// Hand what the program wrote to the host. The ClientHello goes once it
    /// is whole: the host reads the server's name from it.
    fn stream_send(&mut self) -> io::Result<()> {
        let Mode::Dial {
            id,
            port,
            outgoing,
            class,
            ..
        } = self
        else {
            return Ok(());
        };
        if *class == 0 {
            if !tls_record_complete(outgoing) {
                return Ok(());
            }
            *class = CLASS_TLS;
        }
        if outgoing.is_empty() {
            return Ok(());
        }
        lacho_platform_host::stream_write(*id as i32, *port, outgoing).map_err(|()| {
            io::Error::new(
                ErrorKind::ConnectionRefused,
                "the host refused or lost this TLS connection; the app's logs say why",
            )
        })?;
        outgoing.clear();
        Ok(())
    }

    /// Take what the server sent. `WouldBlock` while nothing has arrived.
    fn stream_recv(&mut self) -> io::Result<()> {
        let Mode::Dial {
            id,
            incoming,
            read_at,
            class,
            closed,
            ..
        } = self
        else {
            return Ok(());
        };
        if *read_at < incoming.len() || *closed {
            return Ok(());
        }
        if *class != CLASS_TLS {
            // The ClientHello is not whole yet: the next write wakes the reader.
            return Err(io::Error::new(ErrorKind::WouldBlock, "pending"));
        }
        let mut buf = vec![0u8; 64 * 1024];
        match lacho_platform_host::stream_read(*id as i32, &mut buf) {
            lacho_platform_host::StreamRead::Data(n) => {
                incoming.clear();
                incoming.extend_from_slice(&buf[..n]);
                *read_at = 0;
                Ok(())
            }
            lacho_platform_host::StreamRead::Eof => {
                *closed = true;
                Ok(())
            }
            lacho_platform_host::StreamRead::Pending => {
                Err(io::Error::new(ErrorKind::WouldBlock, "pending"))
            }
            lacho_platform_host::StreamRead::Failed => Err(io::Error::new(
                ErrorKind::ConnectionReset,
                "the TLS connection failed; the app's logs say why",
            )),
        }
    }
}

/// A whole TLS record is at the start of `bytes`.
fn tls_record_complete(bytes: &[u8]) -> bool {
    bytes.len() >= 5 && bytes.len() >= 5 + u16::from_be_bytes([bytes[3], bytes[4]]) as usize
}

/// The messages of a Postgres stream after startup: (type, body).
fn postgres_messages(mut bytes: &[u8]) -> impl Iterator<Item = (u8, &[u8])> {
    std::iter::from_fn(move || {
        if bytes.len() < 5 {
            return None;
        }
        let len = u32::from_be_bytes(bytes[1..5].try_into().expect("4 bytes")) as usize;
        if len < 4 || bytes.len() < 1 + len {
            return None;
        }
        let message = (bytes[0], &bytes[5..1 + len]);
        bytes = &bytes[1 + len..];
        Some(message)
    })
}

/// The client's last message is Terminate: the session is over.
fn postgres_goodbye(sent: &[u8]) -> bool {
    // A startup packet has no type byte; it is never a goodbye.
    sent.first() != Some(&0) && postgres_messages(sent).last().is_some_and(|(kind, _)| kind == b'X')
}

/// The reply carries an error that ends the session (FATAL or PANIC): the
/// server closes the connection after it.
fn postgres_fatal(reply: &[u8]) -> bool {
    postgres_messages(reply).any(|(kind, body)| {
        kind == b'E'
            && body
                .split(|b| *b == 0)
                .any(|field| matches!(field, b"SFATAL" | b"VFATAL" | b"SPANIC" | b"VPANIC"))
    })
}

fn outbound_ready(bytes: &[u8]) -> bool {
    match classify(bytes) {
        Class::More => false,
        Class::Http => http_request_complete(bytes),
        Class::Postgres | Class::Valkey | Class::Unknown => true,
    }
}

fn http_request_complete(bytes: &[u8]) -> bool {
    http_message_complete(bytes)
}

/// Headers are complete, and a content-length or chunked body is finished.
fn http_message_complete(bytes: &[u8]) -> bool {
    let Some(end) = bytes.windows(4).position(|w| w == b"\r\n\r\n") else {
        return false;
    };
    let head = &bytes[..end];
    let body = &bytes[end + 4..];
    let mut len = None;
    let mut chunked = false;
    for line in head.split(|b| *b == b'\n') {
        let line = line.strip_suffix(&[b'\r']).unwrap_or(line);
        let lower: Vec<u8> = line.iter().map(u8::to_ascii_lowercase).collect();
        if let Some(rest) = lower.strip_prefix(b"content-length:") {
            len = std::str::from_utf8(rest)
                .ok()
                .and_then(|s| s.trim().parse().ok());
        } else if let Some(rest) = lower.strip_prefix(b"transfer-encoding:") {
            chunked = rest.windows(7).any(|w| w.eq_ignore_ascii_case(b"chunked"));
        }
    }
    if chunked {
        return body.windows(5).any(|w| w == b"0\r\n\r\n");
    }
    match len {
        Some(n) => body.len() >= n,
        None => true,
    }
}
