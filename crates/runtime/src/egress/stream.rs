//! An app's own TLS connection out (`https://` from its HTTP client, S3, a
//! mail API). The app speaks TLS itself; the host connects to the server the
//! ClientHello names and passes the bytes through, under the rules a fetch to
//! `https://host:port/` has.

use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr, TcpStream, ToSocketAddrs};
use std::sync::Mutex;
use std::time::Duration;

use anyhow::{anyhow, bail, Context, Result};
use reqwest::Url;

use super::{allowed, validate_egress_url, EgressGate, FetchCallContext};

/// Where an admitted connection goes.
pub(crate) enum StreamTarget {
    /// A server the operator named for this host (`register_stream_origin`).
    Registered(SocketAddr),
    /// The host's name in public DNS. `private_ok` when the allow list names
    /// this origin: it may resolve to the operator's own network.
    Public {
        host: String,
        port: u16,
        private_ok: bool,
    },
}

/// Hosts whose TLS connections go to a fixed address.
#[derive(Default)]
pub(crate) struct StreamOrigins(Mutex<HashMap<String, SocketAddr>>);

impl StreamOrigins {
    pub(crate) fn insert(&self, host: &str, addr: SocketAddr) {
        let host = host.trim().trim_end_matches('.').to_ascii_lowercase();
        if !host.is_empty() {
            self.0.lock().expect("stream origins poisoned").insert(host, addr);
        }
    }

    fn get(&self, host: &str) -> Option<SocketAddr> {
        self.0.lock().ok()?.get(host).copied()
    }
}

impl EgressGate {
    /// Send TLS connections for these hostnames to `addr` instead of DNS.
    pub fn register_stream_origin(
        &self,
        hosts: impl IntoIterator<Item = impl Into<String>>,
        addr: SocketAddr,
    ) {
        for host in hosts {
            self.streams.insert(&host.into(), addr);
        }
    }

    /// Whether the app may open a TLS connection to `host:port`, as for a
    /// fetch of `https://host:port/`: egress on, its rate, the org's budget,
    /// the app's blocked hosts, then the allow list or the SSRF checks and
    /// the blocklist.
    pub(crate) fn admit_stream(
        &self,
        ctx: &FetchCallContext,
        host: &str,
        port: u16,
    ) -> Result<StreamTarget> {
        let host = host.trim_end_matches('.').to_ascii_lowercase();
        if let Some(addr) = self.streams.get(&host) {
            return Ok(StreamTarget::Registered(addr));
        }
        if !ctx.limits.egress_enabled {
            bail!("egress disabled for this app");
        }
        self.check_rate(&ctx.app_id, ctx.limits.egress_requests_per_minute)?;
        if let Some(orgs) = &ctx.orgs {
            orgs.admit_egress(&ctx.app_id).map_err(|d| anyhow!("{d}"))?;
        }
        if self.app_blocked(&host, &ctx.limits) {
            bail!("egress host blocked: {host}");
        }
        let url = Url::parse(&format!("https://{host}:{port}/"))
            .with_context(|| format!("invalid server name: {host}"))?;
        let private_ok = allowed(&self.allow, &url);
        if !private_ok {
            validate_egress_url(&url)?;
            if self.blocklist.is_blocked(&host) {
                bail!("egress host blocked: {host}");
            }
        }
        Ok(StreamTarget::Public {
            host,
            port,
            private_ok,
        })
    }
}

impl StreamTarget {
    /// Resolve and connect within `timeout`. A public name that resolves
    /// only to private addresses is refused, so DNS cannot point the app at
    /// the host's own network.
    pub(crate) fn connect(&self, timeout: Duration) -> Result<TcpStream> {
        let addrs: Vec<SocketAddr> = match self {
            StreamTarget::Registered(addr) => vec![*addr],
            StreamTarget::Public {
                host,
                port,
                private_ok,
            } => {
                let mut addrs: Vec<SocketAddr> = (host.as_str(), *port)
                    .to_socket_addrs()
                    .with_context(|| format!("resolve {host}"))?
                    .filter(|a| *private_ok || !super::ssrf::is_blocked_ip(a.ip()))
                    .collect();
                if addrs.is_empty() {
                    bail!("egress IP blocked (SSRF): {host} has no public address");
                }
                // IPv4 first, as the fetch client binds it: a blackholed v6
                // path would spend the whole timeout.
                addrs.sort_by_key(|a| !matches!(a.ip(), IpAddr::V4(_)));
                addrs
            }
        };
        let mut last = None;
        for addr in addrs {
            match TcpStream::connect_timeout(&addr, timeout) {
                Ok(stream) => {
                    let _ = stream.set_nodelay(true);
                    return Ok(stream);
                }
                Err(e) => last = Some(e),
            }
        }
        Err(last.map_or_else(|| anyhow!("no address to connect to"), |e| anyhow!(e)))
            .context("connect")
    }
}
