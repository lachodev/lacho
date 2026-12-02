//! SSRF guards for egress: private/link-local IPs and cloud metadata targets.

use std::net::IpAddr;

use anyhow::{bail, Result};
use reqwest::Url;

/// Returns true when `host` is a blocked IP literal (RFC1918, link-local, loopback, …).
pub fn is_blocked_ip_literal(host: &str) -> bool {
    let Ok(ip) = host.parse::<IpAddr>() else {
        return false;
    };
    is_blocked_ip(ip)
}

/// Private, loopback, link-local and CGNAT addresses: the host's own network.
pub fn is_blocked_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            let o = v4.octets();
            o[0] == 0
                || o[0] == 127
                || o[0] == 10
                || (o[0] == 100 && o[1] >= 64 && o[1] <= 127) // CGNAT 100.64.0.0/10
                || (o[0] == 169 && o[1] == 254) // link-local / AWS IMDS
                || (o[0] == 172 && o[1] >= 16 && o[1] <= 31)
                || (o[0] == 192 && o[1] == 168)
        }
        IpAddr::V6(v6) => {
            v6.is_unspecified()
                || v6.is_loopback()
                || v6.is_unique_local()
                || (v6.segments()[0] & 0xffc0) == 0xfe80 // link-local fe80::/10
        }
    }
}

pub fn validate_egress_url(url: &Url) -> Result<()> {
    match url.scheme() {
        "http" | "https" => {}
        other => bail!("egress scheme not allowed: {other}"),
    }
    let host = url
        .host_str()
        .ok_or_else(|| anyhow::anyhow!("url missing host"))?;
    if host.is_empty() {
        bail!("url host is empty");
    }
    if is_blocked_ip_literal(host) {
        bail!("egress IP blocked (SSRF): {host}");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blocks_metadata_and_private_ips() {
        assert!(is_blocked_ip_literal("169.254.169.254"));
        assert!(is_blocked_ip_literal("127.0.0.1"));
        assert!(is_blocked_ip_literal("10.0.0.1"));
        assert!(is_blocked_ip_literal("192.168.1.1"));
        assert!(is_blocked_ip_literal("100.64.0.1"));
        assert!(!is_blocked_ip_literal("8.8.8.8"));
    }

    #[test]
    fn validate_rejects_private_url() {
        let url = Url::parse("http://127.0.0.1/").unwrap();
        assert!(validate_egress_url(&url).is_err());
    }
}
