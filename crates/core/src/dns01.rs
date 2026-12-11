//! ACME DNS-01 publishing and dashboard DNS instructions.
//!
//! HTTP-01 cannot issue wildcards. Platform `*.{public_base}` and customer
//! `*.pattern` use DNS-01.
//!
//! Control answers TXT on `acme.{public_base}`. Operator NS-delegates that
//! zone to this box (one-time, at whoever hosts `{public_base}`). Customers
//! CNAME `_acme-challenge.{pattern}` to `{label}.acme.{public_base}`.

use anyhow::Context;
use async_trait::async_trait;
use serde::Serialize;
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::sync::Arc;
use tokio::sync::Mutex;

#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
pub struct DnsRecordHint {
    pub purpose: String,
    pub record_type: String,
    /// Full record name, e.g. `www.example.com`.
    pub name: String,
    /// The same name as registrars ask for it: `@` for the apex, `www` for
    /// `www.example.com`. Relative to `zone`.
    pub host: String,
    /// The domain the record lives in (the last two labels).
    pub zone: String,
    pub value: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DnsHints {
    pub kind: String,
    pub records: Vec<DnsRecordHint>,
}

#[async_trait]
pub trait Dns01Publisher: Send + Sync {
    async fn put(&self, fqdn: &str, txt_value: &str) -> anyhow::Result<()>;
    async fn clear(&self, fqdn: &str) -> anyhow::Result<()>;
}

pub fn hostname_kind(hostname: &str) -> &'static str {
    if hostname.starts_with("*.") {
        "wildcard"
    } else if hostname.split('.').filter(|l| !l.is_empty()).count() == 2 {
        "apex"
    } else {
        "hostname"
    }
}

/// Zone of a name (its last two labels) and the name relative to it, as
/// registrars' "Host" fields want it: `@` for the zone itself.
pub fn registrar_host(name: &str) -> (String, String) {
    let labels: Vec<&str> = name
        .trim_end_matches('.')
        .split('.')
        .filter(|l| !l.is_empty())
        .collect();
    if labels.len() <= 2 {
        return (labels.join("."), "@".into());
    }
    let cut = labels.len() - 2;
    (labels[cut..].join("."), labels[..cut].join("."))
}

fn record(purpose: &str, record_type: &str, name: String, value: String) -> DnsRecordHint {
    let (zone, host) = registrar_host(&name);
    DnsRecordHint {
        purpose: purpose.into(),
        record_type: record_type.into(),
        name,
        host,
        zone,
        value,
    }
}

pub fn dns_hints(hostname: &str, cname_target: &str, public_base: &str) -> DnsHints {
    let kind = hostname_kind(hostname).to_string();
    let traffic_type = if kind == "apex" { "ALIAS" } else { "CNAME" };
    let mut records = vec![record(
        "traffic",
        traffic_type,
        hostname.to_string(),
        cname_target.to_string(),
    )];
    if kind == "wildcard" {
        records.push(record(
            "acme",
            "CNAME",
            dns01_challenge_name(hostname),
            dns01_delegation_target(hostname, public_base),
        ));
    }
    DnsHints { kind, records }
}

/// `_acme-challenge.{pattern}` for `*.pattern` or an exact name.
pub fn dns01_challenge_name(hostname: &str) -> String {
    let base = hostname.strip_prefix("*.").unwrap_or(hostname);
    format!("_acme-challenge.{base}")
}

pub fn dns01_delegation_target(hostname: &str, public_base: &str) -> String {
    let base = public_base
        .trim()
        .trim_end_matches('.')
        .to_ascii_lowercase();
    format!("{}.acme.{base}", delegation_label(hostname))
}

/// FQDN where we publish the ACME DNS-01 TXT (wildcards only).
/// Always under `acme.{public_base}`; the zone is NS-delegated to this box.
pub fn dns01_publish_name(ident: &str, public_base: &str) -> String {
    let ident = ident.trim().trim_end_matches('.').to_ascii_lowercase();
    dns01_delegation_target(&ident, public_base)
}

fn delegation_label(hostname: &str) -> String {
    let rest = hostname.strip_prefix("*.").unwrap_or(hostname);
    let mut slug: String = rest
        .chars()
        .map(|c| if c == '.' || c == '*' { '-' } else { c })
        .collect();
    if slug.len() > 40 {
        let hash = hex::encode(&Sha256::digest(hostname.as_bytes())[..8]);
        slug = format!("{}-{}", &slug[..32], hash);
    }
    slug
}

#[derive(Default)]
pub struct MemoryDns01Publisher {
    inner: Mutex<HashMap<String, Vec<String>>>,
}

impl MemoryDns01Publisher {
    pub fn new() -> Self {
        Self::default()
    }

    pub async fn txt_values(&self, fqdn: &str) -> Vec<String> {
        self.inner
            .lock()
            .await
            .get(&normalize_fqdn(fqdn))
            .cloned()
            .unwrap_or_default()
    }
}

#[async_trait]
impl Dns01Publisher for MemoryDns01Publisher {
    async fn put(&self, fqdn: &str, txt_value: &str) -> anyhow::Result<()> {
        let mut map = self.inner.lock().await;
        let entry = map.entry(normalize_fqdn(fqdn)).or_default();
        if !entry.iter().any(|v| v == txt_value) {
            entry.push(txt_value.to_string());
        }
        Ok(())
    }

    async fn clear(&self, fqdn: &str) -> anyhow::Result<()> {
        self.inner.lock().await.remove(&normalize_fqdn(fqdn));
        Ok(())
    }
}

fn normalize_fqdn(fqdn: &str) -> String {
    fqdn.trim().trim_end_matches('.').to_ascii_lowercase()
}

pub fn spawn_acme_dns(
    store: Arc<MemoryDns01Publisher>,
    listen: std::net::SocketAddr,
    public_base: &str,
) {
    let base = public_base
        .trim()
        .trim_end_matches('.')
        .to_ascii_lowercase();
    let zone = format!("acme.{base}");
    let ns = format!("ns.{base}");
    tokio::spawn(async move {
        if let Err(e) = run_acme_dns(store, listen, zone, ns).await {
            tracing::error!("ACME DNS-01 listener {listen}: {e:#}");
        }
    });
}

async fn run_acme_dns(
    store: Arc<MemoryDns01Publisher>,
    listen: std::net::SocketAddr,
    zone: String,
    ns: String,
) -> anyhow::Result<()> {
    let sock = tokio::net::UdpSocket::bind(listen)
        .await
        .with_context(|| format!("bind ACME DNS-01 UDP {listen}"))?;
    tracing::info!("ACME DNS-01 TXT listener on {listen} zone={zone}");
    let mut buf = vec![0u8; 4096];
    loop {
        let (n, src) = sock.recv_from(&mut buf).await?;
        if let Some(reply) = answer_dns(&store, &buf[..n], &zone, &ns, src).await {
            let _ = sock.send_to(&reply, src).await;
        }
    }
}

const TYPE_NS: u16 = 2;
const TYPE_TXT: u16 = 16;
const TYPE_ANY: u16 = 255;
const CLASS_IN: u16 = 1;

async fn answer_dns(
    store: &MemoryDns01Publisher,
    query: &[u8],
    zone: &str,
    ns: &str,
    src: std::net::SocketAddr,
) -> Option<Vec<u8>> {
    if query.len() < 12 {
        return None;
    }
    let id = &query[0..2];
    let qdcount = u16::from_be_bytes([query[4], query[5]]);
    if qdcount != 1 {
        return None;
    }
    let (qname, qend) = parse_qname(query, 12)?;
    if qend + 4 > query.len() {
        return None;
    }
    let qtype = u16::from_be_bytes([query[qend], query[qend + 1]]);
    let qclass = u16::from_be_bytes([query[qend + 2], query[qend + 3]]);
    if qclass != CLASS_IN {
        return None;
    }
    let values = store.txt_values(&qname).await;
    let want_txt = qtype == TYPE_TXT || qtype == TYPE_ANY;
    let want_ns = (qtype == TYPE_NS || qtype == TYPE_ANY) && qname == zone;
    if want_txt || want_ns || qtype == TYPE_ANY {
        tracing::info!(%src, %qname, qtype, txt = values.len(), "ACME DNS query");
    }

    let rd = query[2] & 0x01;
    let mut out = Vec::with_capacity(512);
    out.extend_from_slice(id);
    // QR + AA, copy RD. Never NXDOMAIN: missing TXT is NODATA so Unbound
    // does not treat the whole acme.{base} zone as non-existent.
    out.extend_from_slice(&[0x84 | rd, 0]);
    out.extend_from_slice(&1u16.to_be_bytes());
    let mut answers: Vec<u8> = Vec::new();
    if want_txt {
        for txt in &values {
            answers.extend_from_slice(&[0xC0, 0x0C]);
            answers.extend_from_slice(&TYPE_TXT.to_be_bytes());
            answers.extend_from_slice(&CLASS_IN.to_be_bytes());
            answers.extend_from_slice(&60u32.to_be_bytes());
            let txt_bytes = txt.as_bytes();
            let rdlen = (1 + txt_bytes.len()) as u16;
            answers.extend_from_slice(&rdlen.to_be_bytes());
            answers.push(txt_bytes.len() as u8);
            answers.extend_from_slice(txt_bytes);
        }
    }
    if want_ns {
        let ns_wire = encode_qname(ns);
        answers.extend_from_slice(&[0xC0, 0x0C]);
        answers.extend_from_slice(&TYPE_NS.to_be_bytes());
        answers.extend_from_slice(&CLASS_IN.to_be_bytes());
        answers.extend_from_slice(&60u32.to_be_bytes());
        answers.extend_from_slice(&(ns_wire.len() as u16).to_be_bytes());
        answers.extend_from_slice(&ns_wire);
    }
    let ancount = if want_txt { values.len() as u16 } else { 0 } + if want_ns { 1 } else { 0 };
    out.extend_from_slice(&ancount.to_be_bytes());
    out.extend_from_slice(&0u16.to_be_bytes());
    out.extend_from_slice(&0u16.to_be_bytes());
    out.extend_from_slice(&query[12..qend + 4]);
    out.extend_from_slice(&answers);
    Some(out)
}

fn parse_qname(buf: &[u8], start: usize) -> Option<(String, usize)> {
    let mut labels = Vec::new();
    let mut i = start;
    loop {
        if i >= buf.len() {
            return None;
        }
        let len = buf[i] as usize;
        if len == 0 {
            return Some((labels.join("."), i + 1));
        }
        if len & 0xC0 != 0 {
            return None;
        }
        i += 1;
        if i + len > buf.len() {
            return None;
        }
        labels.push(String::from_utf8_lossy(&buf[i..i + len]).to_ascii_lowercase());
        i += len;
    }
}

fn encode_qname(name: &str) -> Vec<u8> {
    let mut out = Vec::new();
    for label in name.split('.') {
        if label.is_empty() {
            continue;
        }
        out.push(label.len() as u8);
        out.extend_from_slice(label.as_bytes());
    }
    out.push(0);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kinds() {
        assert_eq!(hostname_kind("www.example.com"), "hostname");
        assert_eq!(hostname_kind("example.com"), "apex");
        assert_eq!(hostname_kind("*.shop.example.com"), "wildcard");
    }

    #[test]
    fn registrar_hosts() {
        let host = |n: &str| registrar_host(n).1;
        assert_eq!(host("getjacket.app"), "@");
        assert_eq!(host("www.getjacket.app"), "www");
        assert_eq!(host("*.shop.example.com"), "*.shop");
        assert_eq!(host("_acme-challenge.shop.example.com"), "_acme-challenge.shop");
        assert_eq!(registrar_host("www.getjacket.app").0, "getjacket.app");
        let apex = dns_hints("getjacket.app", "app.lacho.dev", "lacho.dev");
        assert_eq!(apex.records[0].host, "@");
        assert_eq!(apex.records[0].zone, "getjacket.app");
        let wild = dns_hints("*.shop.example.com", "app.lacho.dev", "lacho.dev");
        assert_eq!(wild.records[1].host, "_acme-challenge.shop");
    }

    #[test]
    fn wildcard_hints_include_acme_cname() {
        let hints = dns_hints("*.shop.example.com", "app.lacho.dev", "lacho.dev");
        assert_eq!(hints.kind, "wildcard");
        assert_eq!(hints.records[0].record_type, "CNAME");
        assert_eq!(hints.records[0].purpose, "traffic");
        assert_eq!(hints.records[1].purpose, "acme");
        assert_eq!(hints.records[1].name, "_acme-challenge.shop.example.com");
        assert_eq!(hints.records[1].value, "shop-example-com.acme.lacho.dev");
    }

    #[test]
    fn apex_hint_is_alias() {
        let hints = dns_hints("example.com", "app.lacho.dev", "lacho.dev");
        assert_eq!(hints.kind, "apex");
        assert_eq!(hints.records[0].record_type, "ALIAS");
        assert_eq!(hints.records.len(), 1);
    }

    #[test]
    fn wildcard_publish_names_live_under_acme_zone() {
        assert_eq!(
            dns01_publish_name("lacho.dev", "lacho.dev"),
            "lacho-dev.acme.lacho.dev"
        );
        assert_eq!(
            dns01_publish_name("shop.example.com", "lacho.dev"),
            "shop-example-com.acme.lacho.dev"
        );
    }

    #[test]
    fn exact_names_have_no_acme_cname() {
        let hints = dns_hints("www.example.com", "app.lacho.dev", "lacho.dev");
        assert_eq!(hints.kind, "hostname");
        assert_eq!(hints.records.len(), 1);
        assert_eq!(hints.records[0].purpose, "traffic");
    }

    #[tokio::test]
    async fn memory_put_clear() {
        let p = MemoryDns01Publisher::new();
        p.put("x.acme.lacho.dev", "abc").await.unwrap();
        assert_eq!(p.txt_values("x.acme.lacho.dev").await, ["abc"]);
        p.clear("x.acme.lacho.dev").await.unwrap();
        assert!(p.txt_values("x.acme.lacho.dev").await.is_empty());
    }

    #[tokio::test]
    async fn dns_txt_response_includes_published_value() {
        let p = MemoryDns01Publisher::new();
        p.put("shop-example-com.acme.lacho.dev", "txt-token")
            .await
            .unwrap();
        let mut q = vec![0x12, 0x34, 0x01, 0x00, 0x00, 0x01, 0, 0, 0, 0, 0, 0];
        q.extend(encode_qname("shop-example-com.acme.lacho.dev"));
        q.extend(TYPE_TXT.to_be_bytes());
        q.extend(CLASS_IN.to_be_bytes());
        let src = "127.0.0.1:1".parse().unwrap();
        let reply = answer_dns(&p, &q, "acme.lacho.dev", "ns.lacho.dev", src)
            .await
            .unwrap();
        assert_eq!(&reply[0..2], &[0x12, 0x34]);
        assert_eq!(u16::from_be_bytes([reply[6], reply[7]]), 1);
        assert_eq!(reply[3], 0, "NODATA/NOERROR not NXDOMAIN");
        let body = String::from_utf8_lossy(&reply);
        assert!(body.contains("txt-token"));
    }

    #[tokio::test]
    async fn missing_txt_is_nodata_not_nxdomain() {
        let p = MemoryDns01Publisher::new();
        let mut q = vec![0x12, 0x34, 0x01, 0x00, 0x00, 0x01, 0, 0, 0, 0, 0, 0];
        q.extend(encode_qname("missing.acme.lacho.dev"));
        q.extend(TYPE_TXT.to_be_bytes());
        q.extend(CLASS_IN.to_be_bytes());
        let src = "127.0.0.1:1".parse().unwrap();
        let reply = answer_dns(&p, &q, "acme.lacho.dev", "ns.lacho.dev", src)
            .await
            .unwrap();
        assert_eq!(reply[3] & 0x0f, 0);
        assert_eq!(u16::from_be_bytes([reply[6], reply[7]]), 0);
    }
}
