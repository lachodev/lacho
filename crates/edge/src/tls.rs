//! SNI certificate selection from the core's edge state, parsed once per PEM.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use lacho_core::edge_state::CertPair;
use lacho_core::EdgeState;
use pingora::listeners::TlsAccept;
use pingora::protocols::tls::TlsRef;
use pingora::tls::ext;
use pingora::tls::pkey::{PKey, Private};
use pingora::tls::ssl::NameType;
use pingora::tls::x509::X509;

pub struct Parsed {
    cert: X509,
    /// Intermediates after the leaf. Clients that do not fetch AIA need them.
    chain: Vec<X509>,
    key: PKey<Private>,
}

fn parse(pair: &CertPair) -> anyhow::Result<Parsed> {
    let mut certs = X509::stack_from_pem(pair.cert_pem.as_bytes())?;
    if certs.is_empty() {
        anyhow::bail!("PEM has no certificates");
    }
    let cert = certs.remove(0);
    let key = PKey::private_key_from_pem(pair.key_pem.as_bytes())?;
    Ok(Parsed {
        cert,
        chain: certs,
        key,
    })
}

pub struct SniCerts {
    state: EdgeState,
    /// Keyed by the `CertPair` allocation; the entry keeps it alive so the
    /// address cannot be reused while cached.
    cache: Mutex<HashMap<usize, (Arc<CertPair>, Arc<Parsed>)>>,
}

impl SniCerts {
    pub fn new(state: EdgeState) -> Self {
        Self {
            state,
            cache: Mutex::new(HashMap::new()),
        }
    }

    pub fn resolve(&self, sni: Option<&str>) -> Option<Arc<Parsed>> {
        let pair = self
            .state
            .cert_for(sni.unwrap_or(lacho_core::edge_state::DEFAULT_CERT))?;
        let id = Arc::as_ptr(&pair) as usize;
        let mut cache = self.cache.lock().expect("cert cache poisoned");
        if let Some((_, parsed)) = cache.get(&id) {
            return Some(parsed.clone());
        }
        let parsed = match parse(&pair) {
            Ok(p) => Arc::new(p),
            Err(e) => {
                tracing::warn!("unreadable certificate for {:?}: {e:#}", sni);
                return None;
            }
        };
        cache.retain(|_, (held, _)| Arc::strong_count(held) > 1);
        cache.insert(id, (pair, parsed.clone()));
        Some(parsed)
    }
}

#[async_trait]
impl TlsAccept for SniCerts {
    async fn certificate_callback(&self, ssl: &mut TlsRef) {
        let sni = ssl.servername(NameType::HOST_NAME).map(str::to_string);
        let Some(parsed) = self.resolve(sni.as_deref()) else {
            return;
        };
        let _ = ext::ssl_use_certificate(ssl, &parsed.cert);
        for intermediate in &parsed.chain {
            let _ = ext::ssl_add_chain_cert(ssl, intermediate);
        }
        let _ = ext::ssl_use_private_key(ssl, &parsed.key);
    }
}
