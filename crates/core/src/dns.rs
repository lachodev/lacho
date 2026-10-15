//! CNAME ownership checks for custom domains.

use anyhow::Context;
use async_trait::async_trait;
use hickory_resolver::config::{NameServerConfig, Protocol, ResolverConfig, ResolverOpts};
use hickory_resolver::proto::rr::RecordType;
use hickory_resolver::TokioAsyncResolver;
use std::collections::HashMap;
use std::net::SocketAddr;
use std::time::Duration;

/// Whole Check DNS must finish well under the edge request timeout (~15s).
const OWNERSHIP_LOOKUP_BUDGET: Duration = Duration::from_secs(8);

fn lookup_opts() -> ResolverOpts {
    let mut opts = ResolverOpts::default();
    // Default is 5s × 2 attempts; CNAME-on-apex often burns the full wait.
    opts.timeout = Duration::from_secs(2);
    opts.attempts = 1;
    opts
}

/// Two labels (`lacho.dev`, `example.com`) cannot be a CNAME. Skip that query.
fn is_zone_apex(hostname: &str) -> bool {
    normalize_dns_name(hostname)
        .split('.')
        .filter(|s| !s.is_empty())
        .count()
        == 2
}

fn normalize_dns_name(name: &str) -> String {
    name.trim().trim_end_matches('.').to_ascii_lowercase()
}

#[async_trait]
pub trait DnsChecker: Send + Sync {
    /// True if `hostname` is a CNAME (possibly chained) to `expected_target`.
    async fn cname_points_to(&self, hostname: &str, expected_target: &str) -> anyhow::Result<bool>;

    /// Ownership check: CNAME chain **or** ALIAS/flattening (A/AAAA sets match).
    /// Never requires the customer to pin our server IP in product docs — they
    /// CNAME/ALIAS to `{app_id}.{public_base}`; we compare resolution to that name.
    async fn points_to_app_host(
        &self,
        hostname: &str,
        expected_target: &str,
    ) -> anyhow::Result<bool> {
        match self.cname_points_to(hostname, expected_target).await {
            Ok(true) => return Ok(true),
            Ok(false) => {}
            Err(e) => {
                tracing::debug!("CNAME check for {hostname}: {e:#}");
            }
        }
        self.alias_points_to(hostname, expected_target).await
    }

    async fn alias_points_to(&self, hostname: &str, expected_target: &str) -> anyhow::Result<bool>;
}

/// CNAME lookups via hickory-resolver.
pub struct HickoryDnsChecker {
    resolver_config: ResolverConfig,
}

impl HickoryDnsChecker {
    pub fn new(nameservers: &[SocketAddr]) -> Self {
        let resolver_config = if nameservers.is_empty() {
            ResolverConfig::default()
        } else {
            let mut config = ResolverConfig::new();
            for addr in nameservers {
                config.add_name_server(NameServerConfig::new(*addr, Protocol::Udp));
            }
            config
        };
        Self { resolver_config }
    }
}

#[async_trait]
impl DnsChecker for HickoryDnsChecker {
    async fn cname_points_to(&self, hostname: &str, expected_target: &str) -> anyhow::Result<bool> {
        cname_points_to_hickory(&self.resolver_config, hostname, expected_target).await
    }

    async fn alias_points_to(&self, hostname: &str, expected_target: &str) -> anyhow::Result<bool> {
        alias_points_to_hickory(&self.resolver_config, hostname, expected_target).await
    }

    async fn points_to_app_host(
        &self,
        hostname: &str,
        expected_target: &str,
    ) -> anyhow::Result<bool> {
        let check = async {
            if !is_zone_apex(hostname) {
                match self.cname_points_to(hostname, expected_target).await {
                    Ok(true) => return Ok(true),
                    Ok(false) => {}
                    Err(e) => {
                        tracing::debug!("CNAME check for {hostname}: {e:#}");
                    }
                }
            }
            self.alias_points_to(hostname, expected_target).await
        };
        match tokio::time::timeout(OWNERSHIP_LOOKUP_BUDGET, check).await {
            Ok(r) => r,
            Err(_) => anyhow::bail!("DNS lookup timed out"),
        }
    }
}

/// Test stub: hostname → CNAME target and/or A records (ALIAS flattening).
pub struct MapDnsChecker {
    /// Map of hostname → CNAME target (both normalized on insert).
    map: HashMap<String, String>,
    a: HashMap<String, Vec<String>>,
}

impl MapDnsChecker {
    pub fn new(entries: impl IntoIterator<Item = (impl AsRef<str>, impl AsRef<str>)>) -> Self {
        let mut map = HashMap::new();
        for (h, t) in entries {
            map.insert(
                normalize_dns_name(h.as_ref()),
                normalize_dns_name(t.as_ref()),
            );
        }
        Self {
            map,
            a: HashMap::new(),
        }
    }

    pub fn with_a(
        mut self,
        hostname: impl AsRef<str>,
        ips: impl IntoIterator<Item = impl AsRef<str>>,
    ) -> Self {
        self.a.insert(
            normalize_dns_name(hostname.as_ref()),
            ips.into_iter().map(|s| s.as_ref().to_string()).collect(),
        );
        self
    }
}

#[async_trait]
impl DnsChecker for MapDnsChecker {
    async fn cname_points_to(&self, hostname: &str, expected_target: &str) -> anyhow::Result<bool> {
        let expected = normalize_dns_name(expected_target);
        let mut current = normalize_dns_name(hostname);
        for _ in 0..8 {
            if current == expected {
                return Ok(true);
            }
            match self.map.get(&current) {
                Some(next) if next != &current => {
                    if next == &expected {
                        return Ok(true);
                    }
                    current = next.clone();
                }
                _ => return Ok(false),
            }
        }
        Ok(false)
    }

    async fn alias_points_to(&self, hostname: &str, expected_target: &str) -> anyhow::Result<bool> {
        let host = normalize_dns_name(hostname);
        let target = normalize_dns_name(expected_target);
        match (self.a.get(&host), self.a.get(&target)) {
            (Some(a), Some(b)) if !a.is_empty() && a == b => Ok(true),
            _ => Ok(false),
        }
    }
}

/// Returns true if `hostname` has a CNAME chain that ends at (or equals) `expected_target`.
async fn cname_points_to_hickory(
    resolver_config: &ResolverConfig,
    hostname: &str,
    expected_target: &str,
) -> anyhow::Result<bool> {
    let expected = normalize_dns_name(expected_target);
    let host = normalize_dns_name(hostname);
    if host.is_empty() || expected.is_empty() {
        anyhow::bail!("hostname and target required");
    }

    let resolver = TokioAsyncResolver::tokio(resolver_config.clone(), lookup_opts());

    let mut current = host;
    for _ in 0..8 {
        if current == expected {
            return Ok(true);
        }
        let lookup = match resolver.lookup(current.as_str(), RecordType::CNAME).await {
            Ok(l) => l,
            Err(e) => {
                let msg = e.to_string().to_ascii_lowercase();
                if msg.contains("no records")
                    || msg.contains("nxdomain")
                    || msg.contains("no data")
                    || msg.contains("not found")
                    || msg.contains("no record")
                    || msg.contains("servfail")
                    || msg.contains("name error")
                {
                    break;
                }
                // Apex ALIAS names often have no CNAME; try A/AAAA next.
                tracing::debug!("CNAME lookup for {current}: {e:#}");
                break;
            }
        };
        let next = lookup
            .iter()
            .find_map(|rdata| rdata.as_cname().map(|c| normalize_dns_name(&c.to_string())));
        match next {
            Some(n) if n != current => {
                if n == expected {
                    return Ok(true);
                }
                current = n;
            }
            _ => break,
        }
    }

    Ok(false)
}

async fn lookup_ipv4_set(resolver: &TokioAsyncResolver, name: &str) -> anyhow::Result<Vec<String>> {
    match resolver.ipv4_lookup(name).await {
        Ok(lookup) => {
            let mut ips: Vec<String> = lookup.iter().map(|a| a.to_string()).collect();
            ips.sort();
            ips.dedup();
            Ok(ips)
        }
        Err(e) => {
            let msg = e.to_string().to_ascii_lowercase();
            if msg.contains("no records")
                || msg.contains("nxdomain")
                || msg.contains("no data")
                || msg.contains("not found")
            {
                Ok(Vec::new())
            } else {
                Err(e).with_context(|| format!("A lookup for {name}"))
            }
        }
    }
}

async fn lookup_ipv6_set(resolver: &TokioAsyncResolver, name: &str) -> anyhow::Result<Vec<String>> {
    match resolver.ipv6_lookup(name).await {
        Ok(lookup) => {
            let mut ips: Vec<String> = lookup.iter().map(|a| a.to_string()).collect();
            ips.sort();
            ips.dedup();
            Ok(ips)
        }
        Err(e) => {
            let msg = e.to_string().to_ascii_lowercase();
            if msg.contains("no records")
                || msg.contains("nxdomain")
                || msg.contains("no data")
                || msg.contains("not found")
            {
                Ok(Vec::new())
            } else {
                Err(e).with_context(|| format!("AAAA lookup for {name}"))
            }
        }
    }
}

/// ALIAS / CNAME flattening: apex (or any name) resolves to the same A/AAAA as the app host.
async fn alias_points_to_hickory(
    resolver_config: &ResolverConfig,
    hostname: &str,
    expected_target: &str,
) -> anyhow::Result<bool> {
    let host = normalize_dns_name(hostname);
    let target = normalize_dns_name(expected_target);
    if host.is_empty() || target.is_empty() || host == target {
        return Ok(host == target && !host.is_empty());
    }
    let resolver = TokioAsyncResolver::tokio(resolver_config.clone(), lookup_opts());
    let (host_v4, target_v4) = tokio::join!(
        lookup_ipv4_set(&resolver, &host),
        lookup_ipv4_set(&resolver, &target),
    );
    let host_v4 = host_v4?;
    let target_v4 = target_v4?;
    if !host_v4.is_empty() && host_v4 == target_v4 {
        return Ok(true);
    }
    let (host_v6, target_v6) = tokio::join!(
        lookup_ipv6_set(&resolver, &host),
        lookup_ipv6_set(&resolver, &target),
    );
    let host_v6 = host_v6?;
    let target_v6 = target_v6?;
    if !host_v6.is_empty() && host_v6 == target_v6 {
        return Ok(true);
    }
    Ok(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalize_strips_dot() {
        assert_eq!(normalize_dns_name("Foo.Example.COM."), "foo.example.com");
    }

    #[test]
    fn apex_has_two_labels() {
        assert!(is_zone_apex("lacho.dev"));
        assert!(is_zone_apex("example.com."));
        assert!(!is_zone_apex("www.lacho.dev"));
        assert!(!is_zone_apex("lacho.lacho.dev"));
    }

    #[tokio::test]
    async fn map_checker_follows_cname() {
        let dns = MapDnsChecker::new([
            ("www.example.com", "cname.example.com"),
            ("cname.example.com", "todo.localhost"),
        ]);
        assert!(dns
            .cname_points_to("www.example.com", "todo.localhost")
            .await
            .unwrap());
        assert!(!dns
            .cname_points_to("www.example.com", "other.localhost")
            .await
            .unwrap());
        assert!(!dns
            .cname_points_to("missing.example.com", "todo.localhost")
            .await
            .unwrap());
    }

    #[tokio::test]
    async fn alias_matches_equal_a_records() {
        let dns = MapDnsChecker::new(Vec::<(&str, &str)>::new())
            .with_a("example.com", ["127.0.0.1"])
            .with_a("todo.localhost", ["127.0.0.1"]);
        assert!(dns
            .points_to_app_host("example.com", "todo.localhost")
            .await
            .unwrap());
        let mismatch = MapDnsChecker::new(Vec::<(&str, &str)>::new())
            .with_a("example.com", ["10.0.0.1"])
            .with_a("todo.localhost", ["127.0.0.1"]);
        assert!(!mismatch
            .points_to_app_host("example.com", "todo.localhost")
            .await
            .unwrap());
    }
}
