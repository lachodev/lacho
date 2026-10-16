//! `tokio::net` for this target. Bind records the address the program asked
//! for and does not open a port. Accept yields the request the host already
//! has. Connect ignores the address and lets the written bytes pick Postgres,
//! Valkey, or HTTP.

use std::future::Future;
use std::io::{self, ErrorKind};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, SocketAddrV4, SocketAddrV6};
use std::pin::Pin;
use std::task::{Context, Poll};

use tokio_real::io::{AsyncRead, AsyncWrite, ReadBuf};

use crate::classify::{classify, Class};
use crate::host;
use crate::park;

const CLASS_POSTGRES: i32 = 1;
const CLASS_VALKEY: i32 = 2;
const CLASS_HTTP: i32 = 3;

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
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        let mut id = 0i32;
        let mut n = 0i32;
        let rc =
            unsafe { host::lacho_try_accept(buf.as_mut_ptr(), buf.len() as i32, &mut id, &mut n) };
        if rc == 0 {
            return Poll::Pending;
        }
        if rc == -2 {
            let need = n.max(0) as usize;
            if need <= buf.len() || need > 16 * 1024 * 1024 {
                return Poll::Ready(Err(io::Error::new(
                    ErrorKind::InvalidData,
                    "request too large",
                )));
            }
            buf.resize(need, 0);
            continue;
        }
        if rc < 0 {
            return Poll::Ready(Err(io::Error::new(
                ErrorKind::ConnectionAborted,
                "listener closed",
            )));
        }
        let n = rc as usize;
        buf.truncate(n.min(buf.len()));
        return Poll::Ready(Ok(TcpStream::accepted(id as u32, buf)));
    }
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
        outgoing: Vec<u8>,
        incoming: Vec<u8>,
        read_at: usize,
        started: bool,
    },
}

#[derive(Debug)]
pub struct TcpStream {
    local: SocketAddr,
    peer: SocketAddr,
    mode: Mode,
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
            mode: Mode::Accepted {
                id,
                incoming,
                read_at: 0,
                outgoing: Vec::new(),
                sent: false,
            },
        }
    }

    pub async fn connect<A: ToSocketAddrs>(addr: A) -> io::Result<TcpStream> {
        let peer = addr.to_socket_addr()?;
        let id = unsafe { host::lacho_dial() };
        if id < 0 {
            return Err(io::Error::other("connect failed"));
        }
        Ok(TcpStream {
            local: SocketAddr::from(([127, 0, 0, 1], 0)),
            peer,
            mode: Mode::Dial {
                id: id as u32,
                outgoing: Vec::new(),
                incoming: Vec::new(),
                read_at: 0,
                started: false,
            },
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

    fn finish(&mut self) {
        let Mode::Accepted {
            id, outgoing, sent, ..
        } = &mut self.mode
        else {
            return;
        };
        if *sent || !http_message_complete(outgoing) {
            return;
        }
        *sent = true;
        unsafe { host::lacho_respond(*id as i32, outgoing.as_ptr(), outgoing.len() as i32) };
    }
}

impl Drop for TcpStream {
    fn drop(&mut self) {
        self.finish();
    }
}

impl AsyncRead for TcpStream {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let dial = match &self.mode {
            Mode::Dial {
                started, outgoing, ..
            } => Some((*started, outbound_ready(outgoing))),
            Mode::Accepted { .. } => None,
        };
        if let Some((started, ready)) = dial {
            if !started && !ready {
                park::register(cx.waker());
                return Poll::Pending;
            }
            if !started && ready {
                if let Err(e) = self.exchange() {
                    return Poll::Ready(Err(e));
                }
            }
        }
        let waiting_for_response = matches!(self.mode, Mode::Accepted { sent: false, .. });
        let (incoming, read_at) = match &self.mode {
            Mode::Accepted {
                incoming, read_at, ..
            }
            | Mode::Dial {
                incoming, read_at, ..
            } => (incoming, *read_at),
        };
        if read_at >= incoming.len() {
            // The request is delivered and the peer is still waiting for the
            // response. EOF here is a half-close, and hyper then drops the
            // connection before writing. Wait until the response has been sent.
            if waiting_for_response {
                park::register(cx.waker());
                return Poll::Pending;
            }
            return Poll::Ready(Ok(()));
        }
        let n = (incoming.len() - read_at).min(buf.remaining());
        if n == 0 {
            park::register(cx.waker());
            return Poll::Pending;
        }
        let start = read_at;
        match &mut self.mode {
            Mode::Accepted {
                incoming, read_at, ..
            }
            | Mode::Dial {
                incoming, read_at, ..
            } => {
                buf.put_slice(&incoming[start..start + n]);
                *read_at = start + n;
            }
        }
        Poll::Ready(Ok(()))
    }
}

impl AsyncWrite for TcpStream {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        match &mut self.mode {
            Mode::Accepted { outgoing, .. } | Mode::Dial { outgoing, .. } => {
                outgoing.extend_from_slice(buf);
            }
        }
        if matches!(&self.mode, Mode::Dial { .. }) {
            park::register(cx.waker());
            let _ = cx.waker().wake_by_ref();
        }
        Poll::Ready(Ok(buf.len()))
    }

    fn poll_flush(mut self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        if matches!(&self.mode, Mode::Dial { .. }) {
            if let Err(e) = self.exchange() {
                return Poll::Ready(Err(e));
            }
        }
        self.finish();
        Poll::Ready(Ok(()))
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        if matches!(&self.mode, Mode::Dial { .. }) {
            if let Err(e) = self.exchange() {
                return Poll::Ready(Err(e));
            }
        }
        self.finish();
        let _ = cx;
        Poll::Ready(Ok(()))
    }
}

impl TcpStream {
    fn exchange(&mut self) -> io::Result<()> {
        let Mode::Dial {
            id,
            outgoing,
            incoming,
            started,
            read_at,
        } = &mut self.mode
        else {
            return Ok(());
        };
        if *started || outgoing.is_empty() || !outbound_ready(outgoing) {
            return Ok(());
        }
        let class = match classify(outgoing) {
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
        let mut buf = vec![0u8; 64 * 1024];
        loop {
            let mut n = 0i32;
            let rc = unsafe {
                host::lacho_exchange(
                    *id as i32,
                    class,
                    outgoing.as_ptr(),
                    outgoing.len() as i32,
                    buf.as_mut_ptr(),
                    buf.len() as i32,
                    &mut n,
                )
            };
            if rc == 2 {
                let need = n.max(0) as usize;
                if need <= buf.len() || need > 16 * 1024 * 1024 {
                    return Err(io::Error::other("response too large"));
                }
                buf.resize(need, 0);
                continue;
            }
            if rc != 0 {
                return Err(io::Error::other("connection failed"));
            }
            buf.truncate(n.max(0) as usize);
            *incoming = buf;
            *read_at = 0;
            *started = true;
            return Ok(());
        }
    }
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
