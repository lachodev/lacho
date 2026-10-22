//! Full S3 API on `127.0.0.1`, used by the CDN and backup tests.
//! `s3s` checks Signature Version 4 with its own code.

use std::path::PathBuf;

use hyper_util::rt::{TokioExecutor, TokioIo};
use hyper_util::server::conn::auto::Builder as ConnBuilder;
use s3s::access::{S3Access, S3AccessContext};
use s3s::auth::SimpleAuth;
use s3s::service::S3ServiceBuilder;
use s3s::S3Result;

pub const BUCKET: &str = "lacho";
pub const ACCESS_KEY: &str = "lacho-test-key";
pub const SECRET_KEY: &str = "lacho-test-secret";
pub const REGION: &str = "us-east-1";

struct PublicRead;

#[async_trait::async_trait]
impl S3Access for PublicRead {
    async fn check(&self, cx: &mut S3AccessContext<'_>) -> S3Result<()> {
        if cx.credentials().is_some() {
            return Ok(());
        }
        match cx.s3_op().name() {
            "GetObject" | "HeadObject" => Ok(()),
            _ => Err(s3s::s3_error!(AccessDenied, "signature required")),
        }
    }
}

pub struct Server {
    pub endpoint: String,
    root: PathBuf,
    stop: tokio::sync::watch::Sender<bool>,
}

impl Server {
    pub fn public_url(&self) -> String {
        format!("{}/{BUCKET}", self.endpoint)
    }

    pub async fn start() -> Self {
        let root = std::env::temp_dir().join(format!("lacho-s3-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(root.join(BUCKET)).expect("s3 bucket dir");
        let fs = s3s_fs::FileSystem::new(&root).expect("s3 filesystem");
        let mut builder = S3ServiceBuilder::new(fs);
        builder.set_auth(SimpleAuth::from_single(ACCESS_KEY, SECRET_KEY));
        builder.set_access(PublicRead);
        let service = builder.build();

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind s3");
        let addr = listener.local_addr().expect("s3 addr");
        let (stop, mut rx) = tokio::sync::watch::channel(false);
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = rx.changed() => break,
                    accepted = listener.accept() => {
                        let Ok((stream, _)) = accepted else { break };
                        let io = TokioIo::new(stream);
                        let service = service.clone();
                        tokio::spawn(async move {
                            let _ = ConnBuilder::new(TokioExecutor::new())
                                .serve_connection(io, service)
                                .await;
                        });
                    }
                }
            }
        });
        Server {
            endpoint: format!("http://{addr}"),
            root,
            stop,
        }
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.stop.send(true);
        let _ = std::fs::remove_dir_all(&self.root);
    }
}
