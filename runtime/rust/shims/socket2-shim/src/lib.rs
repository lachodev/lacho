//! `socket2` for this target. There is no OS socket. `connect`, `send`, and
//! `recv` are a buffer in this process: the bytes choose Postgres, Valkey, or
//! fetch, and the host answers.

use std::collections::HashMap;
use std::io::{self, ErrorKind};
use std::mem::MaybeUninit;
use std::net::{SocketAddr, SocketAddrV4, SocketAddrV6};
use std::sync::Mutex;
use std::time::Duration;

#[path = "classify.rs"]
mod classify;

use classify::{classify, Class};

const CLASS_POSTGRES: i32 = 1;
const CLASS_VALKEY: i32 = 2;
const CLASS_HTTP: i32 = 3;
/// Kept out of the WASI fd table. `std::net::TcpStream` only carries this number
/// across `socket.into()` into `TcpSocket::from_std_stream`.
const FD_TAG: i32 = 1 << 30;

#[allow(non_camel_case_types)]
pub type c_int = i32;
#[allow(non_camel_case_types)]
pub type sa_family_t = u16;
#[allow(non_camel_case_types)]
pub type socklen_t = u32;

#[derive(Copy, Clone, Eq, PartialEq, Debug)]
pub struct Domain(c_int);

impl Domain {
    pub const IPV4: Domain = Domain(2);
    pub const IPV6: Domain = Domain(10);

    pub const fn for_address(address: SocketAddr) -> Domain {
        match address {
            SocketAddr::V4(_) => Domain::IPV4,
            SocketAddr::V6(_) => Domain::IPV6,
        }
    }
}

impl From<c_int> for Domain {
    fn from(value: c_int) -> Domain {
        Domain(value)
    }
}

impl From<Domain> for c_int {
    fn from(value: Domain) -> c_int {
        value.0
    }
}

#[derive(Copy, Clone, Eq, PartialEq, Debug)]
pub struct Type(c_int);

impl Type {
    pub const STREAM: Type = Type(1);
    pub const DGRAM: Type = Type(2);
}

impl From<c_int> for Type {
    fn from(value: c_int) -> Type {
        Type(value)
    }
}

impl From<Type> for c_int {
    fn from(value: Type) -> c_int {
        value.0
    }
}

#[derive(Copy, Clone, Eq, PartialEq, Debug)]
pub struct Protocol(c_int);

impl Protocol {
    pub const TCP: Protocol = Protocol(6);
    pub const UDP: Protocol = Protocol(17);
}

impl From<c_int> for Protocol {
    fn from(value: c_int) -> Protocol {
        Protocol(value)
    }
}

impl From<Protocol> for c_int {
    fn from(value: Protocol) -> c_int {
        value.0
    }
}

#[derive(Clone, Debug)]
#[allow(dead_code)]
pub struct TcpKeepalive {
    time: Option<Duration>,
}

impl TcpKeepalive {
    pub const fn new() -> TcpKeepalive {
        TcpKeepalive { time: None }
    }

    pub const fn with_time(self, time: Duration) -> Self {
        Self { time: Some(time) }
    }

    /// Nothing is probed here: there is no network between the program and
    /// what answers it.
    pub const fn with_interval(self, _interval: Duration) -> Self {
        self
    }

    pub const fn with_retries(self, _retries: u32) -> Self {
        self
    }
}

#[derive(Clone, Debug)]
pub struct SockAddr {
    addr: SocketAddr,
}

impl SockAddr {
    pub fn as_socket(&self) -> Option<SocketAddr> {
        Some(self.addr)
    }
}

impl From<SocketAddr> for SockAddr {
    fn from(addr: SocketAddr) -> SockAddr {
        SockAddr { addr }
    }
}

impl From<SocketAddrV4> for SockAddr {
    fn from(addr: SocketAddrV4) -> SockAddr {
        SockAddr {
            addr: SocketAddr::V4(addr),
        }
    }
}

impl From<SocketAddrV6> for SockAddr {
    fn from(addr: SocketAddrV6) -> SockAddr {
        SockAddr {
            addr: SocketAddr::V6(addr),
        }
    }
}

#[derive(Clone, Debug)]
#[allow(dead_code)]
pub struct SockAddrStorage {
    addr: SockAddr,
}

#[derive(Debug)]
#[allow(dead_code)]
pub struct MaybeUninitSlice<'a>(&'a mut [MaybeUninit<u8>]);

impl<'a> MaybeUninitSlice<'a> {
    pub fn new(buf: &'a mut [MaybeUninit<u8>]) -> Self {
        MaybeUninitSlice(buf)
    }
}

/// Borrowed view of a [`Socket`]. On this target it owns the same id.
pub struct SockRef<'s> {
    socket: Socket,
    _lifetime: std::marker::PhantomData<&'s Socket>,
}

impl SockRef<'_> {
    pub fn from_socket(socket: &Socket) -> SockRef<'_> {
        SockRef {
            socket: socket.try_clone().expect("clone socket"),
            _lifetime: std::marker::PhantomData,
        }
    }
}

/// A view of anything that carries a connection's number as its fd: a
/// [`Socket`], or Tokio's `TcpStream` (a client sets its keepalive this way).
impl<'s, S: std::os::fd::AsFd> From<&'s S> for SockRef<'s> {
    fn from(socket: &'s S) -> SockRef<'s> {
        let fd = std::os::fd::AsRawFd::as_raw_fd(&socket.as_fd());
        SockRef {
            socket: Socket::from_raw_fd(fd),
            _lifetime: std::marker::PhantomData,
        }
    }
}

impl std::os::fd::AsRawFd for Socket {
    fn as_raw_fd(&self) -> std::os::fd::RawFd {
        self.raw_fd()
    }
}

impl std::os::fd::AsFd for Socket {
    fn as_fd(&self) -> std::os::fd::BorrowedFd<'_> {
        // SAFETY: nothing is opened or closed through this number; it only
        // names the connection.
        unsafe { std::os::fd::BorrowedFd::borrow_raw(self.raw_fd()) }
    }
}

impl std::ops::Deref for SockRef<'_> {
    type Target = Socket;
    fn deref(&self) -> &Socket {
        &self.socket
    }
}

struct State {
    outgoing: Vec<u8>,
    incoming: Vec<u8>,
    read_at: usize,
    /// Bytes of `outgoing` already handed to the host.
    sent: usize,
    /// Length of the message currently in flight. Zero when idle.
    round: usize,
    listening: bool,
    nonblocking: bool,
    local: SocketAddr,
    peer: SocketAddr,
    /// `Socket` values on this id. The last one dropped closes it.
    handles: usize,
    /// Dialed out by the guest: the host is told when it closes, so a
    /// database ends the session this connection had.
    dialed: bool,
}

fn socket_map() -> &'static Mutex<HashMap<u32, State>> {
    static MAP: std::sync::LazyLock<Mutex<HashMap<u32, State>>> =
        std::sync::LazyLock::new(|| Mutex::new(HashMap::new()));
    &MAP
}

#[derive(Debug)]
pub struct Socket {
    id: u32,
}

impl Socket {
    pub fn new(_domain: Domain, _ty: Type, _protocol: Option<Protocol>) -> io::Result<Socket> {
        let id = lacho_platform_host::dial();
        if id < 0 {
            return Err(io::Error::other("socket"));
        }
        let id = id as u32;
        socket_map().lock().unwrap_or_else(|e| e.into_inner()).insert(
            id,
            State {
                outgoing: Vec::new(),
                incoming: Vec::new(),
                read_at: 0,
                sent: 0,
                round: 0,
                listening: false,
                nonblocking: false,
                local: SocketAddr::from(([0, 0, 0, 0], 0)),
                peer: SocketAddr::from(([0, 0, 0, 0], 0)),
                handles: 1,
                dialed: true,
            },
        );
        Ok(Socket { id })
    }

    pub fn bind(&self, address: &SockAddr) -> io::Result<()> {
        let mut map = socket_map().lock().unwrap_or_else(|e| e.into_inner());
        let state = map.get_mut(&self.id).ok_or_else(missing)?;
        state.local = address.addr;
        Ok(())
    }

    pub fn connect(&self, address: &SockAddr) -> io::Result<()> {
        let mut map = socket_map().lock().unwrap_or_else(|e| e.into_inner());
        let state = map.get_mut(&self.id).ok_or_else(missing)?;
        state.peer = address.addr;
        Ok(())
    }

    pub fn listen(&self, _backlog: c_int) -> io::Result<()> {
        let mut map = socket_map().lock().unwrap_or_else(|e| e.into_inner());
        let state = map.get_mut(&self.id).ok_or_else(missing)?;
        state.listening = true;
        Ok(())
    }

    pub fn accept(&self) -> io::Result<(Socket, SockAddr)> {
        let accepted = lacho_platform_host::try_accept();
        if accepted.rc == 0 {
            return Err(io::Error::new(ErrorKind::WouldBlock, "accept"));
        }
        if accepted.rc < 0 {
            return Err(io::Error::new(ErrorKind::ConnectionAborted, "listener closed"));
        }
        let id = accepted.id as u32;
        socket_map().lock().unwrap_or_else(|e| e.into_inner()).insert(
            id,
            State {
                outgoing: Vec::new(),
                incoming: accepted.bytes,
                read_at: 0,
                sent: 0,
                round: 0,
                listening: false,
                nonblocking: true,
                local: SocketAddr::from(([0, 0, 0, 0], 0)),
                peer: SocketAddr::from(([127, 0, 0, 1], 1)),
                handles: 1,
                dialed: false,
            },
        );
        let addr = SockAddr::from(SocketAddr::from(([127, 0, 0, 1], 1)));
        Ok((Socket { id }, addr))
    }

    pub fn local_addr(&self) -> io::Result<SockAddr> {
        let map = socket_map().lock().unwrap_or_else(|e| e.into_inner());
        let state = map.get(&self.id).ok_or_else(missing)?;
        Ok(SockAddr::from(state.local))
    }

    pub fn peer_addr(&self) -> io::Result<SockAddr> {
        let map = socket_map().lock().unwrap_or_else(|e| e.into_inner());
        let state = map.get(&self.id).ok_or_else(missing)?;
        Ok(SockAddr::from(state.peer))
    }

    pub fn try_clone(&self) -> io::Result<Socket> {
        Ok(another_handle(self.id))
    }

    pub fn set_nonblocking(&self, nonblocking: bool) -> io::Result<()> {
        let mut map = socket_map().lock().unwrap_or_else(|e| e.into_inner());
        let state = map.get_mut(&self.id).ok_or_else(missing)?;
        state.nonblocking = nonblocking;
        Ok(())
    }

    pub fn set_tcp_keepalive(&self, _params: &TcpKeepalive) -> io::Result<()> {
        Ok(())
    }

    pub fn set_tcp_nodelay(&self, _nodelay: bool) -> io::Result<()> {
        Ok(())
    }

    pub fn set_keepalive(&self, _keepalive: bool) -> io::Result<()> {
        Ok(())
    }

    pub fn set_reuse_address(&self, _reuse: bool) -> io::Result<()> {
        Ok(())
    }

    pub fn set_send_buffer_size(&self, _size: usize) -> io::Result<()> {
        Ok(())
    }

    pub fn set_recv_buffer_size(&self, _size: usize) -> io::Result<()> {
        Ok(())
    }

    pub fn send_buffer_size(&self) -> io::Result<usize> {
        Ok(64 * 1024)
    }

    pub fn recv_buffer_size(&self) -> io::Result<usize> {
        Ok(64 * 1024)
    }

    pub fn take_error(&self) -> io::Result<Option<io::Error>> {
        Ok(None)
    }

    pub fn send(&self, buf: &[u8]) -> io::Result<usize> {
        self.write_out(buf, None)
    }

    pub fn send_to(&self, buf: &[u8], addr: &SockAddr) -> io::Result<usize> {
        self.write_out(buf, Some(addr.addr))
    }

    pub fn recv(&self, buf: &mut [MaybeUninit<u8>]) -> io::Result<usize> {
        self.read_in(buf).map(|(n, _)| n)
    }

    pub fn recv_from(&self, buf: &mut [MaybeUninit<u8>]) -> io::Result<(usize, SockAddr)> {
        self.read_in(buf)
    }

    /// The fd passed through `std::net::TcpStream` so Tokio can take it back.
    pub fn raw_fd(&self) -> i32 {
        (self.id as i32) | FD_TAG
    }

    pub fn from_raw_fd(fd: i32) -> Socket {
        another_handle((fd & !FD_TAG) as u32)
    }
}

/// One more `Socket` on `id`.
fn another_handle(id: u32) -> Socket {
    if let Some(state) = socket_map().lock().unwrap_or_else(|e| e.into_inner()).get_mut(&id) {
        state.handles += 1;
    }
    Socket { id }
}

/// The last `Socket` on a connection the guest dialed closes it: the host
/// ends what the connection had there (a Postgres session and its backend).
/// A socket handed on as a `std::net::TcpStream` is not dropped here; Tokio's
/// stream closes that one.
impl Drop for Socket {
    fn drop(&mut self) {
        let closed = {
            let mut map = socket_map().lock().unwrap_or_else(|e| e.into_inner());
            let Some(state) = map.get_mut(&self.id) else { return };
            state.handles = state.handles.saturating_sub(1);
            if state.handles > 0 {
                return;
            }
            map.remove(&self.id).is_some_and(|state| state.dialed)
        };
        if closed {
            lacho_platform_host::hangup(self.id as i32);
        }
    }
}

impl From<Socket> for std::net::TcpStream {
    fn from(socket: Socket) -> std::net::TcpStream {
        let fd = socket.raw_fd();
        std::mem::forget(socket);
        unsafe { std::os::fd::FromRawFd::from_raw_fd(fd) }
    }
}

impl Socket {
    fn write_out(&self, buf: &[u8], peer: Option<SocketAddr>) -> io::Result<usize> {
        let mut map = socket_map().lock().unwrap_or_else(|e| e.into_inner());
        let state = map.get_mut(&self.id).ok_or_else(missing)?;
        if let Some(peer) = peer {
            state.peer = peer;
        }
        state.outgoing.extend_from_slice(buf);
        let pending = state.round > 0
            || (state.outgoing.len() > state.sent
                && outbound_ready(&state.outgoing[state.sent..]));
        drop(map);
        if pending {
            exchange(self.id)?;
        }
        Ok(buf.len())
    }

    fn read_in(&self, buf: &mut [MaybeUninit<u8>]) -> io::Result<(usize, SockAddr)> {
        let pending = {
            let map = socket_map().lock().unwrap_or_else(|e| e.into_inner());
            let state = map.get(&self.id).ok_or_else(missing)?;
            state.round > 0
                || (state.outgoing.len() > state.sent && outbound_ready(&state.outgoing[state.sent..]))
        };
        if pending {
            exchange(self.id)?;
        }
        let mut map = socket_map().lock().unwrap_or_else(|e| e.into_inner());
        let state = map.get_mut(&self.id).ok_or_else(missing)?;
        if state.read_at >= state.incoming.len() {
            if state.nonblocking {
                return Err(io::Error::new(ErrorKind::WouldBlock, "recv"));
            }
            return Ok((0, SockAddr::from(state.peer)));
        }
        let n = (state.incoming.len() - state.read_at).min(buf.len());
        for (slot, byte) in buf.iter_mut().zip(state.incoming[state.read_at..].iter()).take(n) {
            slot.write(*byte);
        }
        state.read_at += n;
        Ok((n, SockAddr::from(state.peer)))
    }
}

unsafe extern "C" {
    /// The tokio shim: wait for the host's reply on connection `id` while the
    /// program's other tasks run. Not 0: the program is stopping.
    fn lacho_wait_reply(id: i32) -> i32;
}

/// Send what is ready of `id`'s outgoing bytes and wait for the reply. The
/// socket table is not held while waiting, and the wait does not hold the
/// program: its other tasks run meanwhile (a request behind a slow query is
/// answered).
fn exchange(id: u32) -> io::Result<()> {
    let (payload, class) = {
        let mut map = socket_map().lock().unwrap_or_else(|e| e.into_inner());
        let state = map.get_mut(&id).ok_or_else(missing)?;
        if state.round == 0 {
            if state.outgoing.len() <= state.sent || !outbound_ready(&state.outgoing[state.sent..]) {
                return Ok(());
            }
            state.round = state.outgoing.len() - state.sent;
        }
        let payload = state.outgoing[state.sent..state.sent + state.round].to_vec();
        let class = match classify(&payload) {
            Class::Postgres => CLASS_POSTGRES,
            Class::Valkey => CLASS_VALKEY,
            Class::Http => CLASS_HTTP,
            Class::More => return Ok(()),
            Class::Unknown => {
                return Err(io::Error::new(ErrorKind::InvalidData, "unrecognized connection"));
            }
        };
        (payload, class)
    };
    loop {
        match lacho_platform_host::exchange(id as i32, class, &payload)
            .map_err(|_| io::Error::other("connection failed"))?
        {
            lacho_platform_host::Exchange::Pending => {
                // SAFETY: a plain function of the tokio shim.
                if unsafe { lacho_wait_reply(id as i32) } != 0 {
                    return Err(io::Error::other("connection failed"));
                }
            }
            lacho_platform_host::Exchange::Ready(bytes) => {
                let mut map = socket_map().lock().unwrap_or_else(|e| e.into_inner());
                let state = map.get_mut(&id).ok_or_else(missing)?;
                if state.read_at >= state.incoming.len() {
                    state.incoming = bytes;
                    state.read_at = 0;
                } else {
                    state.incoming.extend_from_slice(&bytes);
                }
                state.sent += state.round;
                state.round = 0;
                return Ok(());
            }
        }
    }
}

fn outbound_ready(bytes: &[u8]) -> bool {
    match classify(bytes) {
        Class::More => false,
        Class::Http => {
            let Some(end) = bytes.windows(4).position(|w| w == b"\r\n\r\n") else {
                return false;
            };
            let head = &bytes[..end];
            let body = &bytes[end + 4..];
            let head = String::from_utf8_lossy(head);
            for line in head.split("\r\n").skip(1) {
                let Some((name, value)) = line.split_once(':') else {
                    continue;
                };
                if name.eq_ignore_ascii_case("content-length") {
                    let len: usize = value.trim().parse().unwrap_or(0);
                    return body.len() >= len;
                }
            }
            true
        }
        Class::Postgres | Class::Valkey | Class::Unknown => true,
    }
}

fn missing() -> io::Error {
    io::Error::new(ErrorKind::NotConnected, "socket")
}
