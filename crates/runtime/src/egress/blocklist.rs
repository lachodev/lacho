//! Merged egress domain blocklists (hosts/adblock/plain domain feeds).

use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use anyhow::{Context, Result};
use reqwest::blocking::Client;

use super::ssrf::is_blocked_ip_literal;

#[derive(Clone, Default)]
pub struct BlocklistConfig {
    pub config_base: PathBuf,
    pub static_hosts: Vec<String>,
    pub files: Vec<PathBuf>,
    pub urls: Vec<String>,
    pub refresh_ms: u64,
}

pub struct BlocklistSet {
    static_suffix: Vec<String>,
    feed_domains: HashSet<String>,
}

impl BlocklistSet {
    pub fn is_blocked(&self, host: &str) -> bool {
        if is_blocked_ip_literal(host) {
            return true;
        }
        let host = host.to_ascii_lowercase();
        if host.is_empty() {
            return true;
        }
        if self.static_suffix.iter().any(|b| suffix_match(&host, b)) {
            return true;
        }
        domain_set_matches(&host, &self.feed_domains)
    }

    pub fn domain_count(&self) -> usize {
        self.feed_domains.len()
    }
}

pub struct SharedBlocklist {
    inner: Arc<Mutex<BlocklistSet>>,
}

impl SharedBlocklist {
    pub fn new(config: &BlocklistConfig, client: &Client) -> Result<Arc<Self>> {
        let mut feed_domains = HashSet::new();
        for file in &config.files {
            let path = resolve_path(&config.config_base, file);
            let text = fs::read_to_string(&path)
                .with_context(|| format!("read blocklist file: {}", path.display()))?;
            feed_domains.extend(parse_blocklist_content(&text));
        }

        let shared = Arc::new(Self {
            inner: Arc::new(Mutex::new(BlocklistSet {
                static_suffix: normalize_static_hosts(&config.static_hosts),
                feed_domains,
            })),
        });

        if !config.urls.is_empty() {
            let cfg = config.clone();
            let client = client.clone();
            let bg = Arc::clone(&shared);
            thread::spawn(move || bg.reload_feeds(&cfg, &client));
        }

        tracing::info!("egress blocklist ready: {} local feed domains, {} static host rules (remote feeds loading in background)",
            shared
                .inner
                .lock()
                .map(|s| s.domain_count())
                .unwrap_or(0),
            config.static_hosts.len()
        );

        Ok(shared)
    }

    pub fn is_blocked(&self, host: &str) -> bool {
        self.inner
            .lock()
            .map(|set| set.is_blocked(host))
            .unwrap_or(true)
    }

    fn reload_feeds(&self, config: &BlocklistConfig, client: &Client) {
        let mut feed_domains = HashSet::new();
        for file in &config.files {
            let path = resolve_path(&config.config_base, file);
            match fs::read_to_string(&path) {
                Ok(text) => feed_domains.extend(parse_blocklist_content(&text)),
                Err(e) => tracing::warn!(
                    "egress blocklist file read failed ({}): {e:#}",
                    path.display()
                ),
            }
        }
        for url in &config.urls {
            match fetch_blocklist(client, url) {
                Ok(domains) => {
                    tracing::info!(
                        "egress blocklist loaded {} domains from {url}",
                        domains.len()
                    );
                    feed_domains.extend(domains);
                }
                Err(e) => {
                    tracing::warn!("egress blocklist fetch failed ({url}): {e:#}");
                }
            }
        }
        if let Ok(mut guard) = self.inner.lock() {
            guard.feed_domains = feed_domains;
            tracing::info!(
                "egress blocklist feeds merged: {} total feed domains",
                guard.domain_count()
            );
        }
    }

    pub fn spawn_refresh(self: &Arc<Self>, config: BlocklistConfig, client: Client) {
        if config.refresh_ms == 0 || (config.urls.is_empty() && config.files.is_empty()) {
            return;
        }
        let shared = Arc::clone(self);
        thread::spawn(move || loop {
            thread::sleep(Duration::from_millis(config.refresh_ms));
            shared.reload_feeds(&config, &client);
        });
    }
}

fn resolve_path(base: &Path, path: &Path) -> PathBuf {
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        base.join(path)
    }
}

fn normalize_static_hosts(hosts: &[String]) -> Vec<String> {
    hosts
        .iter()
        .map(|h| h.trim().to_ascii_lowercase())
        .filter(|h| !h.is_empty())
        .collect()
}

fn suffix_match(host: &str, blocked: &str) -> bool {
    host == blocked || host.ends_with(&format!(".{blocked}"))
}

fn domain_set_matches(host: &str, set: &HashSet<String>) -> bool {
    if set.contains(host) {
        return true;
    }
    for (i, ch) in host.char_indices() {
        if ch == '.' {
            let suffix = &host[i + 1..];
            if set.contains(suffix) {
                return true;
            }
        }
    }
    false
}

fn fetch_blocklist(client: &Client, url: &str) -> Result<HashSet<String>> {
    let resp = client
        .get(url)
        .timeout(Duration::from_secs(120))
        .send()
        .with_context(|| format!("GET {url}"))?;
    let text = resp
        .text()
        .with_context(|| format!("read blocklist body from {url}"))?;
    Ok(parse_blocklist_content(&text))
}

/// Parse Pi-hole hosts, Adblock (`||domain^`), or plain domain lists.
pub fn parse_blocklist_content(text: &str) -> HashSet<String> {
    let mut out = HashSet::new();
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') || line.starts_with('!') {
            continue;
        }
        if let Some(domain) = parse_line(line) {
            out.insert(domain);
        }
    }
    out
}

fn parse_line(line: &str) -> Option<String> {
    if line.starts_with("||") {
        let rest = line.trim_start_matches('|');
        let domain = rest.split('^').next().unwrap_or(rest).trim();
        return normalize_domain(domain);
    }
    if line.starts_with("0.0.0.0 ") || line.starts_with("127.0.0.1 ") {
        let domain = line.split_whitespace().nth(1)?;
        return normalize_domain(domain);
    }
    if line.contains(' ') {
        return None;
    }
    normalize_domain(line)
}

fn normalize_domain(raw: &str) -> Option<String> {
    let mut domain = raw.trim().trim_end_matches('.').to_ascii_lowercase();
    if domain.starts_with("*.") {
        domain = domain.trim_start_matches("*.").to_string();
    }
    if domain.is_empty() || domain.contains('/') || domain.contains(':') {
        return None;
    }
    if domain.parse::<std::net::IpAddr>().is_ok() {
        return None;
    }
    Some(domain)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_hosts_and_adblock_lines() {
        let text = r#"
# comment
0.0.0.0 evil.example
127.0.0.1 ads.tracker.net
||pool.supportxmr.com^
||sub.bad.co.uk^
plain.domain.org
! Title: ignored
"#;
        let set = parse_blocklist_content(text);
        assert!(set.contains("evil.example"));
        assert!(set.contains("ads.tracker.net"));
        assert!(set.contains("pool.supportxmr.com"));
        assert!(set.contains("sub.bad.co.uk"));
        assert!(set.contains("plain.domain.org"));
    }

    #[test]
    fn suffix_match_on_feed_domains() {
        let mut feed_domains = HashSet::new();
        feed_domains.insert("tracker.net".to_string());
        let set = BlocklistSet {
            static_suffix: vec!["localhost".into()],
            feed_domains,
        };
        assert!(set.is_blocked("localhost"));
        assert!(set.is_blocked("ads.tracker.net"));
        assert!(set.is_blocked("x.ads.tracker.net"));
        assert!(!set.is_blocked("example.com"));
    }
}
