//! TLS certificate issuance for app hostnames.
//!
//! - `self_signed` — local / tests
//! - `acme` — Let’s Encrypt (or Pebble / staging): HTTP-01 for exact names,
//!   DNS-01 only for wildcards (`*.pattern` and platform `*.{public_base}`)
//!
//! Core owns issue/renew; the edge serves HTTP-01 tokens and TLS material.

use crate::dns01::{dns01_publish_name, Dns01Publisher};
use anyhow::{bail, Context};
use async_trait::async_trait;
use chrono::{Duration, Utc};
use instant_acme::{
    Account, AuthorizationStatus, ChallengeType, Identifier, LetsEncrypt, NewAccount, NewOrder,
    OrderStatus, RetryPolicy,
};
use rcgen::{CertificateParams, DistinguishedName, DnType, KeyPair, SanType};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio::sync::Mutex;

/// Reissue when `not_after` is within this many days. Startup and the renew
/// loop share this cutoff so a restart does not hit the CA.
pub const RENEW_WITHIN_DAYS: i64 = 30;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct IssuedCert {
    pub cert_pem: String,
    pub key_pem: String,
    pub not_before: String,
    pub not_after: String,
    pub issuer: String,
}

impl IssuedCert {
    pub fn is_fresh(&self) -> bool {
        cert_not_after_is_fresh(&self.not_after)
    }
}

pub fn cert_not_after_is_fresh(not_after: &str) -> bool {
    chrono::DateTime::parse_from_rfc3339(not_after)
        .map(|t| t > Utc::now() + Duration::days(RENEW_WITHIN_DAYS))
        .unwrap_or(false)
}

fn names_match(have: &[String], want: &[String]) -> bool {
    let mut a = have.to_vec();
    let mut b = want.to_vec();
    a.sort();
    b.sort();
    a == b
}

/// Reuse a stored leaf when SANs still match and it is outside the renew window.
pub fn reuse_leaf<'a>(
    existing: Option<&'a IssuedCert>,
    existing_names: Option<&[String]>,
    want_names: &[String],
) -> Option<&'a IssuedCert> {
    let cert = existing?;
    if let Some(have) = existing_names {
        if !names_match(have, want_names) {
            return None;
        }
    }
    cert.is_fresh().then_some(cert)
}

/// Issue only when `reuse_leaf` says the stored cert is unusable.
pub async fn resolve_leaf(
    issuer: &dyn CertIssuer,
    names: &[String],
    existing: Option<&IssuedCert>,
    existing_names: Option<&[String]>,
) -> anyhow::Result<(IssuedCert, bool)> {
    if let Some(cert) = reuse_leaf(existing, existing_names, names) {
        return Ok((cert.clone(), false));
    }
    Ok((issuer.issue_many(names).await?, true))
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct StoredPlatformLeaf {
    pub names: Vec<String>,
    pub cert_pem: String,
    pub key_pem: String,
    pub not_before: String,
    pub not_after: String,
    pub issuer: String,
}

impl StoredPlatformLeaf {
    pub fn from_issued(names: &[String], issued: &IssuedCert) -> Self {
        Self {
            names: names.to_vec(),
            cert_pem: issued.cert_pem.clone(),
            key_pem: issued.key_pem.clone(),
            not_before: issued.not_before.clone(),
            not_after: issued.not_after.clone(),
            issuer: issued.issuer.clone(),
        }
    }

    pub fn issued(&self) -> IssuedCert {
        IssuedCert {
            cert_pem: self.cert_pem.clone(),
            key_pem: self.key_pem.clone(),
            not_before: self.not_before.clone(),
            not_after: self.not_after.clone(),
            issuer: self.issuer.clone(),
        }
    }
}

/// One issuance at a time in this process. Two passes at once (startup and
/// the renew loop, or a custom domain's verify) would open the same ACME
/// order and finalize it twice, and the CA fails both.
pub static ISSUE_LOCK: Mutex<()> = Mutex::const_new(());

/// The platform leaf stored at `path`, issued (and saved) first when missing
/// or stale. `true` when it was issued now.
pub async fn ensure_platform_leaf_file(
    issuer: &dyn CertIssuer,
    names: &[String],
    path: &Path,
) -> anyhow::Result<(IssuedCert, bool)> {
    let _one = ISSUE_LOCK.lock().await;
    // Read under the lock: a pass that waited sees the leaf the other saved.
    let stored = load_platform_leaf(path).await?;
    let existing = stored.as_ref().map(|s| s.issued());
    let existing_names = stored.as_ref().map(|s| s.names.as_slice());
    let (issued, issued_new) =
        resolve_leaf(issuer, names, existing.as_ref(), existing_names).await?;
    if issued_new {
        save_platform_leaf(path, &StoredPlatformLeaf::from_issued(names, &issued)).await?;
    }
    Ok((issued, issued_new))
}

/// Beside the ACME account when ACME is on, else in `tls_dir`.
pub fn platform_leaf_path(acme: Option<&AcmeConfig>, tls_dir: &Path) -> PathBuf {
    match acme {
        Some(cfg) => cfg
            .account_credentials_path
            .with_file_name("platform-leaf.json"),
        None => tls_dir.join("platform-leaf.json"),
    }
}

pub async fn load_platform_leaf(path: &Path) -> anyhow::Result<Option<StoredPlatformLeaf>> {
    if !path.is_file() {
        return Ok(None);
    }
    let raw = tokio::fs::read_to_string(path)
        .await
        .with_context(|| format!("read platform leaf {}", path.display()))?;
    let stored: StoredPlatformLeaf =
        serde_json::from_str(&raw).context("parse platform-leaf.json")?;
    Ok(Some(stored))
}

pub async fn save_platform_leaf(path: &Path, stored: &StoredPlatformLeaf) -> anyhow::Result<()> {
    if let Some(parent) = path.parent() {
        tokio::fs::create_dir_all(parent).await.ok();
    }
    let json = serde_json::to_string_pretty(stored).context("serialize platform-leaf.json")?;
    tokio::fs::write(path, json)
        .await
        .with_context(|| format!("write platform leaf {}", path.display()))?;
    Ok(())
}

#[async_trait]
pub trait CertIssuer: Send + Sync {
    /// Issue for a single hostname (self-signed tests / single-host ACME).
    async fn issue(&self, hostname: &str) -> anyhow::Result<IssuedCert> {
        self.issue_many(&[hostname.to_string()]).await
    }

    /// Issue one cert covering `hostnames`. Custom domains pass a single name
    /// (or apex+www). Platform leaf passes apex, www, and `*.public_base`.
    async fn issue_many(&self, hostnames: &[String]) -> anyhow::Result<IssuedCert>;
}

fn acme_retries() -> RetryPolicy {
    // DNS-01 + Let’s Encrypt multi-perspective checks exceed the crate default (30s).
    RetryPolicy::new().timeout(std::time::Duration::from_secs(180))
}

/// SANs for the platform edge leaf. `*.{base}` covers `www` and `{app}.{base}`;
/// it does not cover the zone apex, which must be listed separately.
/// Do not also list `www.{base}` on an ACME order — Let’s Encrypt treats it as
/// redundant with the wildcard.
pub fn platform_sans(public_base: &str) -> Vec<String> {
    let base = public_base
        .trim()
        .trim_end_matches('.')
        .to_ascii_lowercase();
    if base.is_empty() {
        return Vec::new();
    }
    vec![base.clone(), format!("*.{base}")]
}

/// Publishes HTTP-01 challenge bodies for Let’s Encrypt to fetch.
#[async_trait]
pub trait Http01Publisher: Send + Sync {
    async fn put(&self, token: &str, key_authorization: &str) -> anyhow::Result<()>;
    async fn clear(&self, token: &str) -> anyhow::Result<()>;
}

pub struct SelfSignedIssuer;

#[async_trait]
impl CertIssuer for SelfSignedIssuer {
    async fn issue_many(&self, hostnames: &[String]) -> anyhow::Result<IssuedCert> {
        if hostnames.is_empty() {
            bail!("no hostnames for certificate");
        }
        issue_self_signed_many(hostnames)
    }
}

#[derive(Clone)]
pub struct AcmeConfig {
    pub directory_url: String,
    pub email: String,
    pub account_credentials_path: PathBuf,
    /// Accept Let’s Encrypt ToS (must be true for new accounts).
    pub agree_tos: bool,
    pub public_base: String,
    pub dns_propagation_wait: std::time::Duration,
}

pub struct AcmeIssuer {
    cfg: AcmeConfig,
    http01: Arc<dyn Http01Publisher>,
    dns01: Option<Arc<dyn Dns01Publisher>>,
    /// Serialize ACME account create/load.
    account: Mutex<Option<Account>>,
}

impl AcmeIssuer {
    pub fn new(
        cfg: AcmeConfig,
        http01: Arc<dyn Http01Publisher>,
        dns01: Option<Arc<dyn Dns01Publisher>>,
    ) -> Self {
        Self {
            cfg,
            http01,
            dns01,
            account: Mutex::new(None),
        }
    }

    async fn account(&self) -> anyhow::Result<Account> {
        let mut guard = self.account.lock().await;
        if let Some(acc) = guard.as_ref() {
            return Ok(acc.clone());
        }
        let acc = load_or_create_account(&self.cfg).await?;
        *guard = Some(acc.clone());
        Ok(acc)
    }
}

#[async_trait]
impl CertIssuer for AcmeIssuer {
    async fn issue_many(&self, hostnames: &[String]) -> anyhow::Result<IssuedCert> {
        if hostnames.is_empty() {
            bail!("no hostnames for ACME order");
        }
        let needs_dns01 = hostnames.iter().any(|h| h.starts_with("*."));
        if needs_dns01 && self.dns01.is_none() {
            bail!(
                "wildcard hostnames require DNS-01 (set [tls.acme.dns].listen): {}",
                hostnames.join(", ")
            );
        }
        let account = self.account().await?;
        let identifiers: Vec<Identifier> = hostnames
            .iter()
            .map(|h| Identifier::Dns(h.to_string()))
            .collect();
        let mut order = account
            .new_order(&NewOrder::new(&identifiers))
            .await
            .context("ACME new_order")?;

        let mut authorizations = order.authorizations();
        let mut tokens_to_clear = Vec::new();
        let mut dns_to_clear = Vec::new();
        while let Some(result) = authorizations.next().await {
            let mut authz = result.context("authorization")?;
            match authz.status {
                AuthorizationStatus::Pending => {}
                AuthorizationStatus::Valid => continue,
                other => bail!("unexpected authorization status: {other:?}"),
            }

            let (dns_ident, wildcard) = {
                let ident = authz.identifier();
                match ident.identifier {
                    Identifier::Dns(name) => (name.clone(), ident.wildcard),
                    other => bail!("unsupported ACME identifier {other:?}"),
                }
            };
            if wildcard {
                let dns01 = self
                    .dns01
                    .as_ref()
                    .ok_or_else(|| anyhow::anyhow!("DNS-01 required for wildcard *.{dns_ident}"))?;
                let mut challenge = authz
                    .challenge(ChallengeType::Dns01)
                    .ok_or_else(|| anyhow::anyhow!("no DNS-01 challenge for *.{dns_ident}"))?;
                let txt = challenge.key_authorization().dns_value();
                let fqdn = dns01_publish_name(&dns_ident, &self.cfg.public_base);
                dns01
                    .put(&fqdn, &txt)
                    .await
                    .with_context(|| format!("publish DNS-01 TXT at {fqdn}"))?;
                tracing::info!("published DNS-01 TXT at {fqdn}");
                dns_to_clear.push(fqdn);
                if !self.cfg.dns_propagation_wait.is_zero() {
                    tokio::time::sleep(self.cfg.dns_propagation_wait).await;
                }
                challenge
                    .set_ready()
                    .await
                    .context("ACME set_challenge_ready")?;
            } else {
                let mut challenge = authz
                    .challenge(ChallengeType::Http01)
                    .ok_or_else(|| anyhow::anyhow!("no HTTP-01 challenge"))?;

                let key_auth = challenge.key_authorization().as_str().to_string();
                let token = challenge.token.clone();

                self.http01
                    .put(&token, &key_auth)
                    .await
                    .context("publish HTTP-01 challenge to edge")?;
                tokens_to_clear.push(token);

                challenge
                    .set_ready()
                    .await
                    .context("ACME set_challenge_ready")?;
            }
        }

        let status = order
            .poll_ready(&acme_retries())
            .await
            .context("ACME poll_ready")?;
        if status != OrderStatus::Ready {
            for t in &tokens_to_clear {
                let _ = self.http01.clear(t).await;
            }
            if let Some(dns01) = &self.dns01 {
                for n in &dns_to_clear {
                    let _ = dns01.clear(n).await;
                }
            }
            let detail = order
                .state()
                .error
                .as_ref()
                .map(|e| e.to_string())
                .unwrap_or_default();
            bail!("ACME order not ready: {status:?} {detail}");
        }

        let key_pem = order.finalize().await.context("ACME finalize")?;
        let cert_pem = order
            .poll_certificate(&acme_retries())
            .await
            .context("ACME certificate")?;

        for t in &tokens_to_clear {
            let _ = self.http01.clear(t).await;
        }
        if let Some(dns01) = &self.dns01 {
            for n in &dns_to_clear {
                let _ = dns01.clear(n).await;
            }
        }

        let now = Utc::now();
        // LE certs are typically 90 days.
        let not_after = now + Duration::days(90);

        Ok(IssuedCert {
            cert_pem,
            key_pem,
            not_before: now.to_rfc3339(),
            not_after: not_after.to_rfc3339(),
            issuer: "acme".into(),
        })
    }
}

/// Choose ring as the process's TLS backend. Lacho links both ring and
/// aws-lc-rs (through different crates), and a client built from rustls'
/// defaults, as the ACME one is, panics when both are present and none was
/// chosen. Safe to call more than once.
pub fn install_crypto_provider() {
    let _ = rustls::crypto::ring::default_provider().install_default();
}

async fn load_or_create_account(cfg: &AcmeConfig) -> anyhow::Result<Account> {
    install_crypto_provider();
    if cfg.account_credentials_path.is_file() {
        let raw = tokio::fs::read_to_string(&cfg.account_credentials_path)
            .await
            .with_context(|| {
                format!(
                    "read ACME credentials {}",
                    cfg.account_credentials_path.display()
                )
            })?;
        let credentials: instant_acme::AccountCredentials =
            serde_json::from_str(&raw).context("parse ACME credentials")?;
        let account = Account::builder()?
            .from_credentials(credentials)
            .await
            .context("restore ACME account")?;
        tracing::info!(
            "ACME account restored from {}",
            cfg.account_credentials_path.display()
        );
        return Ok(account);
    }

    if !cfg.agree_tos {
        bail!("tls.acme.agree_tos must be true to create a Let’s Encrypt account");
    }
    if cfg.email.trim().is_empty() {
        bail!("tls.acme.email is required for ACME account creation");
    }

    let contact = format!("mailto:{}", cfg.email.trim());
    let (account, credentials) = Account::builder()?
        .create(
            &NewAccount {
                contact: &[contact.as_str()],
                terms_of_service_agreed: true,
                only_return_existing: false,
            },
            cfg.directory_url.clone(),
            None,
        )
        .await
        .context("create ACME account")?;

    if let Some(parent) = cfg.account_credentials_path.parent() {
        tokio::fs::create_dir_all(parent).await.ok();
    }
    let json = serde_json::to_string_pretty(&credentials).context("serialize ACME credentials")?;
    tokio::fs::write(&cfg.account_credentials_path, json)
        .await
        .with_context(|| {
            format!(
                "write ACME credentials {}",
                cfg.account_credentials_path.display()
            )
        })?;
    tracing::info!(
        "ACME account created and saved to {}",
        cfg.account_credentials_path.display()
    );
    Ok(account)
}

/// Resolve directory URL shortcuts: `letsencrypt`, `letsencrypt-staging`, or full URL.
pub fn resolve_acme_directory(raw: &str) -> String {
    match raw.trim() {
        "" | "letsencrypt-staging" | "staging" => LetsEncrypt::Staging.url().to_string(),
        "letsencrypt" | "production" | "prod" => LetsEncrypt::Production.url().to_string(),
        other => other.to_string(),
    }
}

pub fn build_cert_issuer(
    mode: &str,
    acme: Option<AcmeConfig>,
    http01: Arc<dyn Http01Publisher>,
    dns01: Option<Arc<dyn Dns01Publisher>>,
) -> anyhow::Result<Arc<dyn CertIssuer>> {
    match mode {
        "self_signed" | "self-signed" | "" => Ok(Arc::new(SelfSignedIssuer)),
        "acme" => {
            let cfg = acme.ok_or_else(|| anyhow::anyhow!("tls.mode=acme requires [tls.acme]"))?;
            Ok(Arc::new(AcmeIssuer::new(cfg, http01, dns01)))
        }
        other => {
            tracing::warn!("unknown tls.mode={other:?}, falling back to self_signed");
            Ok(Arc::new(SelfSignedIssuer))
        }
    }
}

fn issue_self_signed_many(hostnames: &[String]) -> anyhow::Result<IssuedCert> {
    let mut params = CertificateParams::new(hostnames.to_vec()).context("certificate params")?;
    params.distinguished_name = DistinguishedName::new();
    params.distinguished_name.push(
        DnType::CommonName,
        hostnames.first().map(|s| s.as_str()).unwrap_or("localhost"),
    );
    params.subject_alt_names = hostnames
        .iter()
        .map(|h| {
            h.as_str()
                .try_into()
                .map(SanType::DnsName)
                .map_err(|e| anyhow::anyhow!("invalid DNS name {h}: {e}"))
        })
        .collect::<anyhow::Result<Vec<_>>>()?;

    let key_pair = KeyPair::generate().context("generate key")?;
    let cert = params
        .self_signed(&key_pair)
        .context("self-sign certificate")?;

    let now = Utc::now();
    let not_after = now + Duration::days(90);

    Ok(IssuedCert {
        cert_pem: cert.pem(),
        key_pem: key_pair.serialize_pem(),
        not_before: now.to_rfc3339(),
        not_after: not_after.to_rfc3339(),
        issuer: "self_signed".into(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The ACME client builds its HTTPS client from rustls' defaults; with
    /// two backends linked that panicked on the server's first start.
    #[test]
    fn the_acme_client_builds_with_both_tls_backends_linked() {
        install_crypto_provider();
        assert!(Account::builder().is_ok());
    }

    #[test]
    fn self_signed_wildcard_san() {
        let issued = issue_self_signed_many(&["*.shop.example.com".into()]).unwrap();
        assert!(issued.cert_pem.contains("BEGIN CERTIFICATE"));
    }

    #[test]
    fn self_signed_pem_roundtrip() {
        let issued = issue_self_signed_many(&["www.example.com".into()]).unwrap();
        assert!(issued.cert_pem.contains("BEGIN CERTIFICATE"));
        assert!(
            issued.key_pem.contains("BEGIN PRIVATE KEY")
                || issued.key_pem.contains("BEGIN EC PRIVATE KEY")
                || issued.key_pem.contains("BEGIN RSA PRIVATE KEY")
        );
        assert_eq!(issued.issuer, "self_signed");
    }

    #[test]
    fn platform_sans_covers_apex_and_wildcard() {
        assert_eq!(platform_sans("lacho.dev"), ["lacho.dev", "*.lacho.dev"]);
    }

    fn dummy_cert(not_after: String) -> IssuedCert {
        IssuedCert {
            cert_pem: "CERT".into(),
            key_pem: "KEY".into(),
            not_before: Utc::now().to_rfc3339(),
            not_after,
            issuer: "acme".into(),
        }
    }

    struct CountingIssuer {
        n: std::sync::atomic::AtomicUsize,
    }

    impl CountingIssuer {
        fn new() -> Self {
            Self {
                n: std::sync::atomic::AtomicUsize::new(0),
            }
        }
        fn calls(&self) -> usize {
            self.n.load(std::sync::atomic::Ordering::SeqCst)
        }
    }

    #[async_trait]
    impl CertIssuer for CountingIssuer {
        async fn issue_many(&self, hostnames: &[String]) -> anyhow::Result<IssuedCert> {
            self.n.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(IssuedCert {
                cert_pem: format!("NEW:{}", hostnames.join(",")),
                key_pem: "NEWKEY".into(),
                not_before: Utc::now().to_rfc3339(),
                not_after: (Utc::now() + Duration::days(90)).to_rfc3339(),
                issuer: "acme".into(),
            })
        }
    }

    /// An issuer that takes a while, as a real ACME order does.
    struct SlowIssuer(CountingIssuer);

    #[async_trait]
    impl CertIssuer for SlowIssuer {
        async fn issue_many(&self, hostnames: &[String]) -> anyhow::Result<IssuedCert> {
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            self.0.issue_many(hostnames).await
        }
    }

    #[tokio::test]
    async fn two_passes_at_once_issue_the_platform_leaf_once() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("platform-leaf.json");
        let issuer = SlowIssuer(CountingIssuer::new());
        let names = platform_sans("lacho.dev");
        let (a, b) = tokio::join!(
            ensure_platform_leaf_file(&issuer, &names, &path),
            ensure_platform_leaf_file(&issuer, &names, &path),
        );
        let (a, b) = (a.unwrap(), b.unwrap());
        assert_eq!(issuer.0.calls(), 1);
        assert!(a.1 != b.1, "one pass issues, the other reuses");
        assert_eq!(a.0.cert_pem, b.0.cert_pem);
    }

    #[test]
    fn reuse_leaf_when_fresh_and_sans_match() {
        let names = platform_sans("lacho.dev");
        let cert = dummy_cert((Utc::now() + Duration::days(60)).to_rfc3339());
        assert!(reuse_leaf(Some(&cert), Some(&names), &names).is_some());
    }

    #[test]
    fn reuse_leaf_sans_order_does_not_matter() {
        let have = vec!["*.lacho.dev".into(), "lacho.dev".into()];
        let want = vec!["lacho.dev".into(), "*.lacho.dev".into()];
        let cert = dummy_cert((Utc::now() + Duration::days(60)).to_rfc3339());
        assert!(reuse_leaf(Some(&cert), Some(&have), &want).is_some());
    }

    #[test]
    fn no_reuse_without_stored_cert() {
        let names = platform_sans("lacho.dev");
        assert!(reuse_leaf(None, None, &names).is_none());
    }

    #[test]
    fn no_reuse_within_renew_window() {
        let names = platform_sans("lacho.dev");
        let cert = dummy_cert((Utc::now() + Duration::days(10)).to_rfc3339());
        assert!(reuse_leaf(Some(&cert), Some(&names), &names).is_none());
    }

    #[test]
    fn no_reuse_at_exactly_renew_cutoff() {
        let names = platform_sans("lacho.dev");
        let cert = dummy_cert((Utc::now() + Duration::days(RENEW_WITHIN_DAYS)).to_rfc3339());
        assert!(
            reuse_leaf(Some(&cert), Some(&names), &names).is_none(),
            "exactly {RENEW_WITHIN_DAYS} days left must reissue"
        );
    }

    #[test]
    fn no_reuse_when_already_expired() {
        let names = platform_sans("lacho.dev");
        let cert = dummy_cert((Utc::now() - Duration::days(1)).to_rfc3339());
        assert!(reuse_leaf(Some(&cert), Some(&names), &names).is_none());
    }

    #[test]
    fn garbage_not_after_is_not_fresh() {
        assert!(!cert_not_after_is_fresh("not-a-date"));
        assert!(!dummy_cert("yesterday".into()).is_fresh());
    }

    #[test]
    fn no_reuse_when_sans_change() {
        let have = platform_sans("lacho.dev");
        let want = platform_sans("example.com");
        let cert = dummy_cert((Utc::now() + Duration::days(60)).to_rfc3339());
        assert!(reuse_leaf(Some(&cert), Some(&have), &want).is_none());
    }

    #[tokio::test]
    async fn resolve_leaf_does_not_hit_ca_when_fresh() {
        let issuer = CountingIssuer::new();
        let names = platform_sans("lacho.dev");
        let stored = dummy_cert((Utc::now() + Duration::days(60)).to_rfc3339());
        let (got, issued_new) = resolve_leaf(&issuer, &names, Some(&stored), Some(&names))
            .await
            .unwrap();
        assert!(!issued_new);
        assert_eq!(issuer.calls(), 0);
        assert_eq!(got.cert_pem, "CERT");
    }

    #[tokio::test]
    async fn resolve_leaf_issues_when_missing() {
        let issuer = CountingIssuer::new();
        let names = platform_sans("lacho.dev");
        let (got, issued_new) = resolve_leaf(&issuer, &names, None, None).await.unwrap();
        assert!(issued_new);
        assert_eq!(issuer.calls(), 1);
        assert!(got.cert_pem.contains("lacho.dev"));
    }

    #[tokio::test]
    async fn resolve_leaf_issues_when_stale() {
        let issuer = CountingIssuer::new();
        let names = platform_sans("lacho.dev");
        let stored = dummy_cert((Utc::now() + Duration::days(5)).to_rfc3339());
        let (_, issued_new) = resolve_leaf(&issuer, &names, Some(&stored), Some(&names))
            .await
            .unwrap();
        assert!(issued_new);
        assert_eq!(issuer.calls(), 1);
    }

    #[tokio::test]
    async fn resolve_leaf_issues_when_public_base_changes() {
        let issuer = CountingIssuer::new();
        let have = platform_sans("lacho.dev");
        let want = platform_sans("example.com");
        let stored = dummy_cert((Utc::now() + Duration::days(60)).to_rfc3339());
        let (got, issued_new) = resolve_leaf(&issuer, &want, Some(&stored), Some(&have))
            .await
            .unwrap();
        assert!(issued_new);
        assert_eq!(issuer.calls(), 1);
        assert!(got.cert_pem.contains("example.com"));
        assert!(!got.cert_pem.contains("lacho.dev"));
    }

    #[tokio::test]
    async fn restart_reuses_platform_leaf_file_without_second_issue() {
        let dir = std::env::temp_dir().join(format!(
            "lacho-platform-leaf-{}-{}",
            std::process::id(),
            Utc::now().timestamp_nanos_opt().unwrap_or(0)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("platform-leaf.json");
        let issuer = CountingIssuer::new();
        let names = platform_sans("lacho.dev");

        let (first, issued_new) = resolve_leaf(&issuer, &names, None, None).await.unwrap();
        assert!(issued_new);
        assert_eq!(issuer.calls(), 1);
        save_platform_leaf(&path, &StoredPlatformLeaf::from_issued(&names, &first))
            .await
            .unwrap();

        let stored = load_platform_leaf(&path)
            .await
            .unwrap()
            .expect("saved leaf");
        let existing = stored.issued();
        let (second, issued_new) = resolve_leaf(
            &issuer,
            &names,
            Some(&existing),
            Some(stored.names.as_slice()),
        )
        .await
        .unwrap();
        assert!(!issued_new, "restart must not hit the CA");
        assert_eq!(issuer.calls(), 1);
        assert_eq!(first.cert_pem, second.cert_pem);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn load_platform_leaf_missing_file_is_none() {
        let path = std::env::temp_dir().join("lacho-platform-leaf-does-not-exist.json");
        assert!(load_platform_leaf(&path).await.unwrap().is_none());
    }

    #[test]
    fn platform_leaf_path_sits_beside_acme_account() {
        let cfg = AcmeConfig {
            directory_url: "https://example.invalid/dir".into(),
            email: "ops@example.com".into(),
            account_credentials_path: PathBuf::from("/opt/lacho/control/acme-account.json"),
            agree_tos: true,
            public_base: "lacho.dev".into(),
            dns_propagation_wait: std::time::Duration::from_secs(0),
        };
        assert_eq!(
            platform_leaf_path(Some(&cfg), Path::new("/var/lib/lacho/tls")),
            PathBuf::from("/opt/lacho/control/platform-leaf.json")
        );
    }

    #[test]
    fn one_hostname_cert_is_distinct_from_another() {
        let a = issue_self_signed_many(&["www.foo.com".into()]).unwrap();
        let b = issue_self_signed_many(&["www.bar.com".into()]).unwrap();
        assert_ne!(a.cert_pem, b.cert_pem);
        assert_ne!(a.key_pem, b.key_pem);
    }

    #[test]
    fn resolve_directory_shortcuts() {
        assert!(resolve_acme_directory("staging").contains("staging"));
        assert!(resolve_acme_directory("letsencrypt").contains("acme-v02"));
        assert_eq!(
            resolve_acme_directory("https://pebble:14000/dir"),
            "https://pebble:14000/dir"
        );
    }

    struct NoopHttp01;

    #[async_trait]
    impl Http01Publisher for NoopHttp01 {
        async fn put(&self, _token: &str, _key_authorization: &str) -> anyhow::Result<()> {
            Ok(())
        }
        async fn clear(&self, _token: &str) -> anyhow::Result<()> {
            Ok(())
        }
    }

    #[tokio::test]
    async fn acme_wildcard_without_dns01_fails_fast() {
        let issuer = AcmeIssuer::new(
            AcmeConfig {
                directory_url: "https://example.invalid/dir".into(),
                email: "ops@example.com".into(),
                account_credentials_path: PathBuf::from("/tmp/unused-acme.json"),
                agree_tos: true,
                public_base: "lacho.dev".into(),
                dns_propagation_wait: std::time::Duration::from_secs(0),
            },
            Arc::new(NoopHttp01),
            None,
        );
        let err = issuer
            .issue_many(&["*.shop.example.com".into()])
            .await
            .unwrap_err();
        assert!(
            err.to_string().contains("DNS-01"),
            "unexpected error: {err:#}"
        );
    }
}
