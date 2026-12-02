use axum::routing::get;
use axum::Router;

#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

#[tokio::main]
async fn main() {
    let app = Router::new().route(
        "/sha",
        get(|| async {
            let digest = ring::digest::digest(&ring::digest::SHA256, b"abc");
            digest.as_ref().iter().map(|b| format!("{b:02x}")).collect::<String>()
        }),
    );
    let listener = tokio::net::TcpListener::bind("0.0.0.0:3000").await.unwrap();
    axum::serve(listener, app).await.unwrap();
}
