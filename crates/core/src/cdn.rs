//! Optional CDN: hashed static assets go to an S3-compatible bucket at
//! deploy time and HTML references to them point at the bucket's public URL.
//! The origin keeps serving every file, so a failed upload changes nothing
//! for visitors.

use std::collections::HashSet;
use std::path::Path;

use anyhow::{bail, Context, Result};
use hmac::{Hmac, Mac};
use serde::Deserialize;
use sha2::{Digest, Sha256};

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CdnConfig {
    /// S3 API endpoint, e.g. `https://s3.eu-central-1.amazonaws.com` or an R2/MinIO URL.
    pub endpoint: String,
    pub bucket: String,
    #[serde(default = "default_region")]
    pub region: String,
    pub access_key: String,
    pub secret_key: String,
    /// Public base URL that serves the bucket, e.g. `https://cdn.example.com`.
    pub public_url: String,
    /// Key prefix inside the bucket.
    #[serde(default)]
    pub prefix: String,
    /// `https://endpoint/bucket/key` instead of `https://bucket.endpoint/key`.
    #[serde(default = "default_true")]
    pub path_style: bool,
}

fn default_region() -> String {
    "us-east-1".into()
}
fn default_true() -> bool {
    true
}

pub struct Published {
    pub uploaded: usize,
    pub skipped: usize,
    pub rewritten_pages: usize,
}

impl CdnConfig {
    fn key(&self, app_id: &str, route: &str) -> String {
        let prefix = self.prefix.trim_matches('/');
        let rel = route.trim_start_matches('/');
        if prefix.is_empty() {
            format!("{app_id}/{rel}")
        } else {
            format!("{prefix}/{app_id}/{rel}")
        }
    }

    fn object_url(&self, key: &str) -> Result<reqwest::Url> {
        let endpoint = self.endpoint.trim_end_matches('/');
        let raw = if self.path_style {
            format!("{endpoint}/{}/{}", self.bucket, encode_key(key))
        } else {
            let (scheme, host) = endpoint
                .split_once("://")
                .context("cdn endpoint needs a scheme")?;
            format!("{scheme}://{}.{host}/{}", self.bucket, encode_key(key))
        };
        reqwest::Url::parse(&raw).context("cdn object url")
    }

    fn public(&self, key: &str) -> String {
        format!(
            "{}/{}",
            self.public_url.trim_end_matches('/'),
            encode_key(key)
        )
    }

    /// Upload hashed files from `static_dir` and point HTML at them.
    pub async fn publish(
        &self,
        http: &reqwest::Client,
        app_id: &str,
        static_dir: &Path,
        routes: &[String],
    ) -> Result<Published> {
        let hashed: Vec<&String> = routes
            .iter()
            .filter(|r| crate::assets::is_hashed_name(r))
            .collect();
        let mut out = Published {
            uploaded: 0,
            skipped: 0,
            rewritten_pages: 0,
        };
        for route in &hashed {
            let key = self.key(app_id, route);
            let url = self.object_url(&key)?;
            if self
                .send(http, reqwest::Method::HEAD, &url, Vec::new(), None)
                .await?
                .is_success()
            {
                out.skipped += 1;
                continue;
            }
            let body = tokio::fs::read(static_dir.join(route.trim_start_matches('/')))
                .await
                .with_context(|| format!("read {route}"))?;
            let status = self
                .send(
                    http,
                    reqwest::Method::PUT,
                    &url,
                    body,
                    Some(content_type(route)),
                )
                .await?;
            if !status.is_success() {
                bail!("cdn upload {key}: HTTP {status}");
            }
            out.uploaded += 1;
        }
        if hashed.is_empty() {
            return Ok(out);
        }
        let targets: HashSet<&str> = hashed.iter().map(|r| r.as_str()).collect();
        for route in routes
            .iter()
            .filter(|r| r.ends_with(".html") || r.ends_with(".htm"))
        {
            let path = static_dir.join(route.trim_start_matches('/'));
            let html = tokio::fs::read_to_string(&path)
                .await
                .with_context(|| format!("read {route}"))?;
            if let Some(next) = rewrite_html(&html, &targets, |r| self.public(&self.key(app_id, r)))
            {
                tokio::fs::write(&path, next).await?;
                out.rewritten_pages += 1;
            }
        }
        Ok(out)
    }

    async fn send(
        &self,
        http: &reqwest::Client,
        method: reqwest::Method,
        url: &reqwest::Url,
        body: Vec<u8>,
        content_type: Option<&str>,
    ) -> Result<reqwest::StatusCode> {
        let now = chrono::Utc::now();
        let payload_hash = hex::encode(Sha256::digest(&body));
        let mut headers: Vec<(String, String)> = vec![
            ("host".into(), host_header(url)),
            ("x-amz-content-sha256".into(), payload_hash.clone()),
            (
                "x-amz-date".into(),
                now.format("%Y%m%dT%H%M%SZ").to_string(),
            ),
        ];
        if let Some(ct) = content_type {
            headers.push(("content-type".into(), ct.into()));
            headers.push((
                "cache-control".into(),
                "public, max-age=31536000, immutable".into(),
            ));
        }
        let auth = sign_v4(
            method.as_str(),
            url,
            &mut headers,
            &payload_hash,
            &self.region,
            "s3",
            &self.access_key,
            &self.secret_key,
        );
        let mut req = http
            .request(method, url.clone())
            .header("authorization", auth);
        for (k, v) in &headers {
            if k != "host" {
                req = req.header(k, v);
            }
        }
        let resp = req.body(body).send().await.context("cdn request")?;
        Ok(resp.status())
    }
}

fn host_header(url: &reqwest::Url) -> String {
    match (url.host_str(), url.port()) {
        (Some(h), Some(p)) => format!("{h}:{p}"),
        (Some(h), None) => h.to_string(),
        _ => String::new(),
    }
}

pub(crate) fn encode_key(key: &str) -> String {
    key.split('/').map(uri_encode).collect::<Vec<_>>().join("/")
}

pub(crate) fn uri_encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char)
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

/// AWS Signature Version 4. Sorts `headers` and returns the `Authorization` value.
#[allow(clippy::too_many_arguments)]
pub fn sign_v4(
    method: &str,
    url: &reqwest::Url,
    headers: &mut [(String, String)],
    payload_hash: &str,
    region: &str,
    service: &str,
    access_key: &str,
    secret_key: &str,
) -> String {
    headers.sort_by(|a, b| a.0.cmp(&b.0));
    let amz_date = headers
        .iter()
        .find(|(k, _)| k == "x-amz-date")
        .map(|(_, v)| v.clone())
        .unwrap_or_default();
    let date = &amz_date[..8.min(amz_date.len())];
    let mut query: Vec<(String, String)> = url
        .query_pairs()
        .map(|(k, v)| (uri_encode(&k), uri_encode(&v)))
        .collect();
    query.sort();
    let canonical_query = query
        .iter()
        .map(|(k, v)| format!("{k}={v}"))
        .collect::<Vec<_>>()
        .join("&");
    let canonical_headers: String = headers
        .iter()
        .map(|(k, v)| format!("{}:{}\n", k.to_ascii_lowercase(), v.trim()))
        .collect();
    let signed_headers = headers
        .iter()
        .map(|(k, _)| k.to_ascii_lowercase())
        .collect::<Vec<_>>()
        .join(";");
    let path = if url.path().is_empty() {
        "/"
    } else {
        url.path()
    };
    let canonical = format!("{method}\n{path}\n{canonical_query}\n{canonical_headers}\n{signed_headers}\n{payload_hash}");
    let scope = format!("{date}/{region}/{service}/aws4_request");
    let to_sign = format!(
        "AWS4-HMAC-SHA256\n{amz_date}\n{scope}\n{}",
        hex::encode(Sha256::digest(canonical.as_bytes()))
    );
    let k = hmac(format!("AWS4{secret_key}").as_bytes(), date.as_bytes());
    let k = hmac(&k, region.as_bytes());
    let k = hmac(&k, service.as_bytes());
    let k = hmac(&k, b"aws4_request");
    let signature = hex::encode(hmac(&k, to_sign.as_bytes()));
    format!("AWS4-HMAC-SHA256 Credential={access_key}/{scope}, SignedHeaders={signed_headers}, Signature={signature}")
}

fn hmac(key: &[u8], data: &[u8]) -> Vec<u8> {
    let mut mac = Hmac::<Sha256>::new_from_slice(key).expect("hmac accepts any key");
    mac.update(data);
    mac.finalize().into_bytes().to_vec()
}

/// Replace `src`/`href` values naming an uploaded file. `None` when nothing changed.
pub fn rewrite_html(
    html: &str,
    targets: &HashSet<&str>,
    url_for: impl Fn(&str) -> String,
) -> Option<String> {
    let mut out = String::with_capacity(html.len());
    let mut changed = false;
    let mut rest = html;
    while let Some(i) = find_attr(rest) {
        let (before, after) = rest.split_at(i.value_start);
        out.push_str(before);
        let value = &after[..i.value_len];
        if targets.contains(value) {
            out.push_str(&url_for(value));
            changed = true;
        } else {
            out.push_str(value);
        }
        rest = &after[i.value_len..];
    }
    out.push_str(rest);
    changed.then_some(out)
}

struct AttrHit {
    value_start: usize,
    value_len: usize,
}

/// Next `src="…"` / `href='…'` (case-insensitive name, either quote).
fn find_attr(s: &str) -> Option<AttrHit> {
    let lower = s.to_ascii_lowercase();
    let mut from = 0;
    loop {
        let hit = ["src=", "href="]
            .iter()
            .filter_map(|n| lower[from..].find(n).map(|i| (from + i, n.len())))
            .min_by_key(|(i, _)| *i)?;
        let (at, len) = hit;
        let boundary = at == 0
            || !lower.as_bytes()[at - 1].is_ascii_alphanumeric()
                && lower.as_bytes()[at - 1] != b'-';
        let q = at + len;
        if boundary && q < s.len() {
            let quote = s.as_bytes()[q];
            if quote == b'"' || quote == b'\'' {
                if let Some(end) = s[q + 1..].find(quote as char) {
                    return Some(AttrHit {
                        value_start: q + 1,
                        value_len: end,
                    });
                }
            }
        }
        from = q;
    }
}

fn content_type(route: &str) -> &'static str {
    match route
        .rsplit_once('.')
        .map(|(_, e)| e.to_ascii_lowercase())
        .as_deref()
    {
        Some("js" | "mjs") => "text/javascript; charset=utf-8",
        Some("css") => "text/css; charset=utf-8",
        Some("json" | "map") => "application/json",
        Some("svg") => "image/svg+xml",
        Some("png") => "image/png",
        Some("jpg" | "jpeg") => "image/jpeg",
        Some("webp") => "image/webp",
        Some("avif") => "image/avif",
        Some("gif") => "image/gif",
        Some("woff2") => "font/woff2",
        Some("woff") => "font/woff",
        Some("wasm") => "application/wasm",
        _ => "application/octet-stream",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// "Example: GET Object" from the AWS SigV4 documentation.
    #[test]
    fn sigv4_matches_the_aws_example() {
        let url = reqwest::Url::parse("https://examplebucket.s3.amazonaws.com/test.txt").unwrap();
        let empty = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";
        let mut headers = vec![
            (
                "host".to_string(),
                "examplebucket.s3.amazonaws.com".to_string(),
            ),
            ("range".into(), "bytes=0-9".into()),
            ("x-amz-content-sha256".into(), empty.into()),
            ("x-amz-date".into(), "20130524T000000Z".into()),
        ];
        let auth = sign_v4(
            "GET",
            &url,
            &mut headers,
            empty,
            "us-east-1",
            "s3",
            "AKIAIOSFODNN7EXAMPLE",
            "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY",
        );
        assert_eq!(
            auth,
            "AWS4-HMAC-SHA256 Credential=AKIAIOSFODNN7EXAMPLE/20130524/us-east-1/s3/aws4_request, \
SignedHeaders=host;range;x-amz-content-sha256;x-amz-date, \
Signature=f0e8bdb87c964420e857bd35b5d6ed310bd44f0170aba48dd91039c6036bdb41"
        );
    }

    #[test]
    fn html_rewrite_touches_only_uploaded_files() {
        let targets: HashSet<&str> = ["/assets/index-B3x9kQ2a.js", "/assets/app-Dk3k2LmQ.css"]
            .into_iter()
            .collect();
        let html = r#"<link rel="stylesheet" href="/assets/app-Dk3k2LmQ.css"><script type="module" SRC='/assets/index-B3x9kQ2a.js'></script><a href="/about">x</a><img data-src="/assets/index-B3x9kQ2a.js">"#;
        let out = rewrite_html(html, &targets, |r| format!("https://cdn.test/web{r}")).unwrap();
        assert_eq!(
            out,
            r#"<link rel="stylesheet" href="https://cdn.test/web/assets/app-Dk3k2LmQ.css"><script type="module" SRC='https://cdn.test/web/assets/index-B3x9kQ2a.js'></script><a href="/about">x</a><img data-src="/assets/index-B3x9kQ2a.js">"#
        );
        assert!(rewrite_html("<a href=\"/x\">", &targets, |r| r.into()).is_none());
    }

    #[tokio::test]
    async fn publish_uploads_hashed_assets_and_rewrites_pages() {
        use std::sync::{Arc, Mutex};
        let seen: Arc<Mutex<Vec<(String, String, bool, String)>>> = Arc::default();
        let log = seen.clone();
        let app = axum::Router::new().fallback(move |req: axum::extract::Request| {
            let log = log.clone();
            async move {
                let h = |n: &str| {
                    req.headers()
                        .get(n)
                        .and_then(|v| v.to_str().ok())
                        .unwrap_or("")
                        .to_string()
                };
                let signed = h("authorization").starts_with("AWS4-HMAC-SHA256 Credential=key/");
                let method = req.method().to_string();
                let path = req.uri().path().to_string();
                let cache = h("cache-control");
                let exists = path.ends_with("old-Ab12Cd34.js");
                log.lock()
                    .unwrap()
                    .push((method.clone(), path, signed, cache));
                match (method.as_str(), exists) {
                    ("HEAD", true) => axum::http::StatusCode::OK,
                    ("HEAD", false) => axum::http::StatusCode::NOT_FOUND,
                    _ => axum::http::StatusCode::OK,
                }
            }
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let dir = std::env::temp_dir().join(format!("lacho-cdn-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(dir.join("assets")).unwrap();
        std::fs::write(dir.join("index.html"), r#"<script src="/assets/index-B3x9kQ2a.js"></script><script src="/assets/old-Ab12Cd34.js"></script><img src="/logo.png">"#).unwrap();
        std::fs::write(dir.join("assets/index-B3x9kQ2a.js"), "1").unwrap();
        std::fs::write(dir.join("assets/old-Ab12Cd34.js"), "2").unwrap();
        std::fs::write(dir.join("logo.png"), "png").unwrap();
        let routes: Vec<String> = [
            "/index.html",
            "/assets/index-B3x9kQ2a.js",
            "/assets/old-Ab12Cd34.js",
            "/logo.png",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        let cfg = CdnConfig {
            endpoint: format!("http://{addr}"),
            bucket: "assets".into(),
            region: "auto".into(),
            access_key: "key".into(),
            secret_key: "secret".into(),
            public_url: "https://cdn.test".into(),
            prefix: String::new(),
            path_style: true,
        };
        let p = cfg
            .publish(&reqwest::Client::new(), "web", &dir, &routes)
            .await
            .unwrap();
        assert_eq!((p.uploaded, p.skipped, p.rewritten_pages), (1, 1, 1));
        let seen = seen.lock().unwrap().clone();
        assert!(seen.iter().all(|(_, _, signed, _)| *signed), "{seen:?}");
        let puts: Vec<_> = seen.iter().filter(|(m, ..)| m == "PUT").collect();
        assert_eq!(puts.len(), 1);
        assert_eq!(puts[0].1, "/assets/web/assets/index-B3x9kQ2a.js");
        assert_eq!(puts[0].3, "public, max-age=31536000, immutable");
        let html = std::fs::read_to_string(dir.join("index.html")).unwrap();
        assert_eq!(
            html,
            r#"<script src="https://cdn.test/web/assets/index-B3x9kQ2a.js"></script><script src="https://cdn.test/web/assets/old-Ab12Cd34.js"></script><img src="/logo.png">"#
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn keys_and_urls() {
        let cfg = CdnConfig {
            endpoint: "https://s3.example.com".into(),
            bucket: "b".into(),
            region: "auto".into(),
            access_key: "a".into(),
            secret_key: "s".into(),
            public_url: "https://cdn.example.com/".into(),
            prefix: "/sites/".into(),
            path_style: false,
        };
        let key = cfg.key("web", "/assets/a b.js");
        assert_eq!(key, "sites/web/assets/a b.js");
        assert_eq!(
            cfg.object_url(&key).unwrap().as_str(),
            "https://b.s3.example.com/sites/web/assets/a%20b.js"
        );
        assert_eq!(
            cfg.public(&key),
            "https://cdn.example.com/sites/web/assets/a%20b.js"
        );
    }
}
