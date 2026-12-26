//! Routing table, TLS material and ACME HTTP-01 tokens shared with the edge.
//!
//! Core writes; the edge reads on every request and TLS handshake.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::{Arc, RwLock};

use async_trait::async_trait;

use crate::certs::{Http01Publisher, IssuedCert};

/// Hostname of the platform leaf (`{base}` + `*.{base}`).
pub const DEFAULT_CERT: &str = "_default";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Route {
    pub app_id: String,
    pub site: Arc<Site>,
}

/// How the live release answers: which files are static, and what misses do.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Site {
    /// `{release}/static`, when the release has one.
    pub static_dir: Option<PathBuf>,
    /// Files under `static_dir`, as request paths (`/assets/app.js`).
    pub files: HashSet<String>,
    pub guest: bool,
    /// Unknown page paths serve `/index.html`.
    pub spa: bool,
    /// Prefixes always answered from `static_dir`, never the guest.
    pub static_prefixes: Vec<String>,
    /// With `spa`, these prefixes are the backend. Other page navigations serve `index.html`.
    pub guest_prefixes: Vec<String>,
    /// File under `static_dir` served with 404 for misses.
    pub not_found: Option<String>,
    /// Built-in analytics: the edge adds the tracker to HTML and takes `/_lacho/e`.
    pub analytics: bool,
}

#[derive(Clone, Debug)]
pub struct CertPair {
    pub cert_pem: String,
    pub key_pem: String,
}

#[derive(Default)]
struct Inner {
    routes: RwLock<HashMap<String, Route>>,
    certs: RwLock<HashMap<String, Arc<CertPair>>>,
    http01: RwLock<HashMap<String, String>>,
}

#[derive(Clone, Default)]
pub struct EdgeState {
    inner: Arc<Inner>,
}

impl EdgeState {
    pub fn new() -> Self {
        Self::default()
    }

    /// Exact host first, then `*.parent` wildcard domains.
    pub fn route(&self, host: &str) -> Option<Route> {
        let host = normalize_host(host);
        let routes = self.inner.routes.read().expect("routes poisoned");
        if let Some(r) = routes.get(&host) {
            return Some(r.clone());
        }
        let (_, parent) = host.split_once('.')?;
        routes.get(&format!("*.{parent}")).cloned()
    }

    pub fn upsert_route(&self, host: &str, route: Route) {
        self.inner
            .routes
            .write()
            .expect("routes poisoned")
            .insert(normalize_host(host), route);
    }

    pub fn delete_route(&self, host: &str) {
        self.inner
            .routes
            .write()
            .expect("routes poisoned")
            .remove(&normalize_host(host));
    }

    /// Replace the whole table (startup and after deploys and domain changes).
    pub fn reconcile(&self, routes: Vec<(String, Route)>) {
        let map = routes
            .into_iter()
            .map(|(host, r)| (normalize_host(&host), r))
            .collect();
        *self.inner.routes.write().expect("routes poisoned") = map;
    }

    pub fn route_count(&self) -> usize {
        self.inner.routes.read().expect("routes poisoned").len()
    }

    /// Exact host, then `*.parent`, then the platform leaf.
    pub fn cert_for(&self, sni: &str) -> Option<Arc<CertPair>> {
        let sni = normalize_host(sni);
        let certs = self.inner.certs.read().expect("certs poisoned");
        if let Some(c) = certs.get(&sni) {
            return Some(c.clone());
        }
        if let Some((_, parent)) = sni.split_once('.') {
            if let Some(c) = certs.get(&format!("*.{parent}")) {
                return Some(c.clone());
            }
        }
        certs.get(DEFAULT_CERT).cloned()
    }

    pub fn upsert_cert(&self, hostname: &str, issued: &IssuedCert) {
        self.inner.certs.write().expect("certs poisoned").insert(
            normalize_host(hostname),
            Arc::new(CertPair {
                cert_pem: issued.cert_pem.clone(),
                key_pem: issued.key_pem.clone(),
            }),
        );
    }

    pub fn delete_cert(&self, hostname: &str) {
        if hostname == DEFAULT_CERT {
            return;
        }
        self.inner
            .certs
            .write()
            .expect("certs poisoned")
            .remove(&normalize_host(hostname));
    }

    pub fn acme_http01(&self, token: &str) -> Option<String> {
        self.inner
            .http01
            .read()
            .expect("http01 poisoned")
            .get(token)
            .cloned()
    }
}

#[async_trait]
impl Http01Publisher for EdgeState {
    async fn put(&self, token: &str, key_authorization: &str) -> anyhow::Result<()> {
        self.inner
            .http01
            .write()
            .expect("http01 poisoned")
            .insert(token.to_string(), key_authorization.to_string());
        Ok(())
    }

    async fn clear(&self, token: &str) -> anyhow::Result<()> {
        self.inner
            .http01
            .write()
            .expect("http01 poisoned")
            .remove(token);
        Ok(())
    }
}

fn normalize_host(host: &str) -> String {
    let host = host.trim().trim_end_matches('.');
    let host = match host.rsplit_once(':') {
        Some((h, port)) if port.chars().all(|c| c.is_ascii_digit()) && !h.contains(':') => h,
        _ => host,
    };
    host.to_ascii_lowercase()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn route(app: &str) -> Route {
        Route {
            app_id: app.into(),
            site: Arc::default(),
        }
    }

    #[test]
    fn exact_host_beats_wildcard() {
        let edge = EdgeState::new();
        edge.upsert_route("*.shop.example.com", route("wild"));
        edge.upsert_route("a.shop.example.com", route("exact"));
        assert_eq!(
            edge.route("A.Shop.Example.com:443").unwrap().app_id,
            "exact"
        );
        assert_eq!(edge.route("b.shop.example.com").unwrap().app_id, "wild");
        assert!(edge.route("x.b.shop.example.com").is_none());
        assert!(edge.route("shop.example.com").is_none());
    }

    #[test]
    fn reconcile_replaces_table() {
        let edge = EdgeState::new();
        edge.upsert_route("old.example.com", route("old"));
        edge.reconcile(vec![("New.Example.com".into(), route("new"))]);
        assert!(edge.route("old.example.com").is_none());
        assert_eq!(edge.route("new.example.com").unwrap().app_id, "new");
    }

    #[test]
    fn cert_falls_back_to_wildcard_then_platform_leaf() {
        let edge = EdgeState::new();
        let cert = |s: &str| IssuedCert {
            cert_pem: s.into(),
            key_pem: "k".into(),
            not_before: String::new(),
            not_after: String::new(),
            issuer: "self_signed".into(),
        };
        edge.upsert_cert(DEFAULT_CERT, &cert("platform"));
        edge.upsert_cert("*.shop.example.com", &cert("wild"));
        edge.upsert_cert("www.foo.com", &cert("foo"));
        assert_eq!(edge.cert_for("www.foo.com").unwrap().cert_pem, "foo");
        assert_eq!(
            edge.cert_for("a.shop.example.com").unwrap().cert_pem,
            "wild"
        );
        assert_eq!(
            edge.cert_for("todo.lacho.dev").unwrap().cert_pem,
            "platform"
        );
        edge.delete_cert(DEFAULT_CERT);
        assert!(edge.cert_for("todo.lacho.dev").is_some());
    }

    #[tokio::test]
    async fn http01_put_and_clear() {
        let edge = EdgeState::new();
        edge.put("tok", "tok.key").await.unwrap();
        assert_eq!(edge.acme_http01("tok").as_deref(), Some("tok.key"));
        edge.clear("tok").await.unwrap();
        assert!(edge.acme_http01("tok").is_none());
    }
}
