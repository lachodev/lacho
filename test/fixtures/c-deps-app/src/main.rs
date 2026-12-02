use std::sync::Arc;

use axum::routing::get;
use axum::Router;
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, ServerName};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

#[tokio::main]
async fn main() {
    let app = Router::new()
        .route(
            "/sha",
            get(|| async {
                let digest = ring::digest::digest(&ring::digest::SHA256, b"abc");
                digest.as_ref().iter().map(|b| format!("{b:02x}")).collect::<String>()
            }),
        )
        .route("/https", get(|| async { https("tls.test").await.unwrap_or_else(|e| format!("error: {e}")) }))
        .route("/blocked", get(|| async { https("blocked.test").await.unwrap_or_else(|e| format!("error: {e}")) }));
    let listener = tokio::net::TcpListener::bind("0.0.0.0:3000").await.unwrap();
    axum::serve(listener, app).await.unwrap();
}

/// GET /hello from `server` over the app's own TLS, trusting the test CA only.
async fn https(server: &'static str) -> std::io::Result<String> {
    let mut roots = rustls::RootCertStore::empty();
    for cert in CertificateDer::pem_slice_iter(include_bytes!("../tls/ca.pem")) {
        roots.add(cert.unwrap()).unwrap();
    }
    let config = rustls::ClientConfig::builder_with_provider(Arc::new(
        rustls::crypto::ring::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .unwrap()
    .with_root_certificates(roots)
    .with_no_client_auth();
    let connector = tokio_rustls::TlsConnector::from(Arc::new(config));
    let tcp = tokio::net::TcpStream::connect(format!("{server}:8443")).await?;
    let mut tls = connector
        .connect(ServerName::try_from(server).unwrap(), tcp)
        .await?;
    let request = format!("GET /hello HTTP/1.1\r\nhost: {server}\r\nconnection: close\r\n\r\n");
    tls.write_all(request.as_bytes()).await?;
    let mut reply = Vec::new();
    tls.read_to_end(&mut reply).await?;
    Ok(String::from_utf8_lossy(&reply).into_owned())
}
