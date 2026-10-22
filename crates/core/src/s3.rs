//! S3-compatible backup destination. Signing matches the CDN uploader.

use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{anyhow, bail, Context, Result};
use serde::Deserialize;
use sha2::{Digest, Sha256};

use crate::cdn::{encode_key, sign_v4};

#[derive(Clone, Debug)]
pub enum BackupStore {
    Dir(PathBuf),
    S3(BackupS3),
}

impl BackupStore {
    pub fn location(&self) -> String {
        match self {
            BackupStore::Dir(path) => path.display().to_string(),
            BackupStore::S3(s3) => s3.location(),
        }
    }
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BackupS3 {
    /// S3 API endpoint, such as `https://s3.eu-central-1.amazonaws.com` or a MinIO/R2 URL.
    pub endpoint: String,
    pub bucket: String,
    #[serde(default = "default_region")]
    pub region: String,
    pub access_key: String,
    pub secret_key: String,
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

impl BackupS3 {
    pub fn check(&self) -> Result<()> {
        let endpoint = self.endpoint.trim();
        if !(endpoint.starts_with("https://") || endpoint.starts_with("http://")) {
            bail!("[backup.s3].endpoint needs an http or https URL");
        }
        if self.bucket.trim().is_empty() || self.bucket.contains('/') {
            bail!("[backup.s3].bucket must be a bucket name");
        }
        if self.region.trim().is_empty() {
            bail!("[backup.s3].region is empty");
        }
        if self.access_key.trim().is_empty() || self.secret_key.trim().is_empty() {
            bail!("[backup.s3] needs access_key and secret_key");
        }
        Ok(())
    }

    pub fn key(&self, rel: &str) -> String {
        let prefix = self.prefix.trim().trim_matches('/');
        let rel = rel.trim().trim_matches('/');
        match (prefix.is_empty(), rel.is_empty()) {
            (true, true) => String::new(),
            (true, false) => rel.to_string(),
            (false, true) => prefix.to_string(),
            (false, false) => format!("{prefix}/{rel}"),
        }
    }

    pub fn location(&self) -> String {
        match self.key("") {
            ref key if key.is_empty() => format!("s3://{}", self.bucket.trim()),
            key => format!("s3://{}/{}", self.bucket.trim(), key),
        }
    }

    pub fn http() -> reqwest::Client {
        reqwest::Client::builder()
            .timeout(Duration::from_secs(600))
            .build()
            .unwrap_or_else(|_| reqwest::Client::new())
    }

    pub async fn put_dir(&self, http: &reqwest::Client, rel: &str, dir: &Path) -> Result<()> {
        let mut files = Vec::new();
        walk(dir, "", &mut files)?;
        let base = self.key(rel);
        let mut uploaded = false;
        for (path, name) in files {
            let key = if base.is_empty() {
                name
            } else {
                format!("{base}/{name}")
            };
            let body = fs::read(&path).with_context(|| format!("read {}", path.display()))?;
            if let Err(e) = self.put_bytes(http, &key, body).await {
                if uploaded {
                    let _ = self.delete_prefix(http, rel).await;
                }
                return Err(e);
            }
            uploaded = true;
        }
        Ok(())
    }

    pub async fn get_dir(&self, http: &reqwest::Client, rel: &str, dir: &Path) -> Result<()> {
        let keys = self.list_keys(http, rel).await?;
        if keys.is_empty() {
            bail!("backup not found");
        }
        let base = self.key(rel);
        let base = if base.is_empty() {
            String::new()
        } else {
            format!("{base}/")
        };
        fs::create_dir_all(dir)?;
        for key in keys {
            let Some(name) = key.strip_prefix(&base) else {
                continue;
            };
            if name.is_empty()
                || name
                    .split('/')
                    .any(|part| part.is_empty() || part == "." || part == "..")
            {
                bail!("backup object {key} is not a file path");
            }
            let path = name
                .split('/')
                .fold(dir.to_path_buf(), |acc, part| acc.join(part));
            if let Some(parent) = path.parent() {
                fs::create_dir_all(parent)?;
            }
            let bytes = self
                .get_bytes(http, &key)
                .await?
                .context("missing backup object")?;
            fs::write(&path, bytes).with_context(|| format!("write {}", path.display()))?;
        }
        Ok(())
    }

    pub async fn delete_prefix(&self, http: &reqwest::Client, rel: &str) -> Result<()> {
        let keys = self.list_keys(http, rel).await?;
        for key in keys {
            self.delete_key(http, &key).await?;
        }
        Ok(())
    }

    pub async fn list_keys(&self, http: &reqwest::Client, rel: &str) -> Result<Vec<String>> {
        let prefix = self.key(rel);
        let prefix = if prefix.is_empty() {
            String::new()
        } else {
            format!("{prefix}/")
        };
        let mut token = None;
        let mut all = Vec::new();
        for _ in 0..1000 {
            let page = self.list_page(http, &prefix, token.as_deref()).await?;
            all.extend(page.keys);
            if !page.truncated {
                return Ok(all);
            }
            token = page.token;
            if token.is_none() {
                break;
            }
        }
        bail!("s3 listing did not finish")
    }

    pub async fn put_bytes(&self, http: &reqwest::Client, key: &str, body: Vec<u8>) -> Result<()> {
        let url = self.object_url(key)?;
        let resp = self
            .send(
                http,
                reqwest::Method::PUT,
                &url,
                body,
                Some("application/octet-stream"),
            )
            .await?;
        if resp.status().is_success() {
            return Ok(());
        }
        Err(error_status(key, resp).await)
    }

    pub async fn get_bytes(&self, http: &reqwest::Client, key: &str) -> Result<Option<Vec<u8>>> {
        let url = self.object_url(key)?;
        let resp = self
            .send(http, reqwest::Method::GET, &url, Vec::new(), None)
            .await?;
        if resp.status() == reqwest::StatusCode::NOT_FOUND {
            return Ok(None);
        }
        if !resp.status().is_success() {
            return Err(error_status(key, resp).await);
        }
        resp.bytes()
            .await
            .map(|b| Some(b.to_vec()))
            .context("read s3 object")
    }

    pub async fn delete_key(&self, http: &reqwest::Client, key: &str) -> Result<()> {
        let url = self.object_url(key)?;
        let resp = self
            .send(http, reqwest::Method::DELETE, &url, Vec::new(), None)
            .await?;
        if resp.status().is_success() || resp.status() == reqwest::StatusCode::NOT_FOUND {
            return Ok(());
        }
        Err(error_status(key, resp).await)
    }

    async fn list_page(
        &self,
        http: &reqwest::Client,
        prefix: &str,
        token: Option<&str>,
    ) -> Result<ListPage> {
        let url = self.list_url(prefix, token)?;
        let resp = self
            .send(http, reqwest::Method::GET, &url, Vec::new(), None)
            .await?;
        if !resp.status().is_success() {
            return Err(error_status(prefix, resp).await);
        }
        let text = resp.text().await.context("read s3 listing")?;
        Ok(parse_list(&text))
    }

    fn object_url(&self, key: &str) -> Result<reqwest::Url> {
        let endpoint = self.endpoint.trim().trim_end_matches('/');
        let key = encode_key(key);
        let bucket = self.bucket.trim();
        let raw = if self.path_style {
            format!("{endpoint}/{bucket}/{key}")
        } else {
            let (scheme, host) = endpoint
                .split_once("://")
                .context("[backup.s3].endpoint needs a scheme")?;
            format!("{scheme}://{bucket}.{host}/{key}")
        };
        reqwest::Url::parse(&raw).context("s3 object url")
    }

    fn list_url(&self, prefix: &str, token: Option<&str>) -> Result<reqwest::Url> {
        let endpoint = self.endpoint.trim().trim_end_matches('/');
        let bucket = self.bucket.trim();
        let root = if self.path_style {
            format!("{endpoint}/{bucket}")
        } else {
            let (scheme, host) = endpoint
                .split_once("://")
                .context("[backup.s3].endpoint needs a scheme")?;
            format!("{scheme}://{bucket}.{host}/")
        };
        let mut url = reqwest::Url::parse(&root).context("s3 url")?;
        {
            let mut query = url.query_pairs_mut();
            query.append_pair("list-type", "2");
            query.append_pair("max-keys", "1000");
            query.append_pair("prefix", prefix);
            if let Some(token) = token {
                query.append_pair("continuation-token", token);
            }
        }
        Ok(url)
    }

    async fn send(
        &self,
        http: &reqwest::Client,
        method: reqwest::Method,
        url: &reqwest::Url,
        body: Vec<u8>,
        content_type: Option<&str>,
    ) -> Result<reqwest::Response> {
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
        }
        let auth = sign_v4(
            method.as_str(),
            url,
            &mut headers,
            &payload_hash,
            self.region.trim(),
            "s3",
            self.access_key.trim(),
            self.secret_key.trim(),
        );
        let mut req = http
            .request(method, url.clone())
            .header("authorization", auth);
        for (k, v) in &headers {
            if k != "host" {
                req = req.header(k, v);
            }
        }
        req.body(body).send().await.context("s3 request")
    }
}

struct ListPage {
    keys: Vec<String>,
    truncated: bool,
    token: Option<String>,
}

fn parse_list(xml: &str) -> ListPage {
    ListPage {
        keys: xml_all(xml, "Key"),
        truncated: xml_one(xml, "IsTruncated").is_some_and(|v| v == "true"),
        token: xml_one(xml, "NextContinuationToken"),
    }
}

fn xml_one(xml: &str, tag: &str) -> Option<String> {
    xml_all(xml, tag).into_iter().next()
}

fn xml_all(xml: &str, tag: &str) -> Vec<String> {
    let open = format!("<{tag}>");
    let close = format!("</{tag}>");
    let mut out = Vec::new();
    let mut rest = xml;
    while let Some(start) = rest.find(&open) {
        rest = &rest[start + open.len()..];
        let Some(end) = rest.find(&close) else {
            break;
        };
        out.push(xml_unescape(rest[..end].trim()));
        rest = &rest[end + close.len()..];
    }
    out
}

fn xml_unescape(s: &str) -> String {
    s.replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&apos;", "'")
}

fn host_header(url: &reqwest::Url) -> String {
    match (url.host_str(), url.port()) {
        (Some(host), Some(port)) => format!("{host}:{port}"),
        (Some(host), None) => host.to_string(),
        _ => String::new(),
    }
}

fn walk(dir: &Path, rel: &str, out: &mut Vec<(PathBuf, String)>) -> Result<()> {
    for entry in fs::read_dir(dir).with_context(|| format!("read {}", dir.display()))? {
        let entry = entry?;
        let name = entry.file_name();
        let name = name.to_string_lossy();
        let next = if rel.is_empty() {
            name.to_string()
        } else {
            format!("{rel}/{name}")
        };
        let path = entry.path();
        if path.is_dir() {
            walk(&path, &next, out)?;
        } else if path.is_file() {
            out.push((path, next));
        }
    }
    Ok(())
}

async fn error_status(key: &str, resp: reqwest::Response) -> anyhow::Error {
    let status = resp.status();
    let body = resp.text().await.unwrap_or_default();
    let body: String = body.chars().take(200).collect();
    anyhow!("{key}: HTTP {status} {body}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    #[test]
    fn list_xml_reads_keys_and_the_next_token() {
        let xml = r#"<?xml version="1.0"?>
            <ListBucketResult>
              <IsTruncated>true</IsTruncated>
              <Contents><Key>a/b&amp;c</Key></Contents>
              <Contents><Key>a/d</Key></Contents>
              <NextContinuationToken>tok&amp;1</NextContinuationToken>
            </ListBucketResult>"#;
        let page = parse_list(xml);
        assert_eq!(page.keys, vec!["a/b&c".to_string(), "a/d".to_string()]);
        assert!(page.truncated);
        assert_eq!(page.token.as_deref(), Some("tok&1"));
    }

    #[test]
    fn location_hides_the_keys() {
        let cfg = sample("http://127.0.0.1:9");
        assert_eq!(cfg.location(), "s3://backups/lacho");
        assert_eq!(cfg.key("apps/todo"), "lacho/apps/todo");
    }

    fn sample(endpoint: &str) -> BackupS3 {
        BackupS3 {
            endpoint: endpoint.into(),
            bucket: "backups".into(),
            region: "us-east-1".into(),
            access_key: "key".into(),
            secret_key: "secret".into(),
            prefix: "lacho".into(),
            path_style: true,
        }
    }

    #[tokio::test]
    async fn round_trip_uploads_lists_and_deletes() {
        let objects: Arc<Mutex<Vec<(String, Vec<u8>)>>> = Arc::default();
        let stored = objects.clone();
        let app = axum::Router::new().fallback(move |req: axum::extract::Request| {
            let stored = stored.clone();
            async move {
                let signed = req
                    .headers()
                    .get("authorization")
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or("")
                    .starts_with("AWS4-HMAC-SHA256 Credential=key/");
                if !signed {
                    return (axum::http::StatusCode::FORBIDDEN, String::new());
                }
                let method = req.method().clone();
                let path = req.uri().path().trim_start_matches("/backups/").to_string();
                let query = req.uri().query().unwrap_or("").to_string();
                if query.contains("list-type=2") {
                    let prefix = query
                        .split('&')
                        .find_map(|part| part.strip_prefix("prefix="))
                        .unwrap_or("")
                        .replace("%2F", "/")
                        .replace("%2f", "/");
                    let keys: Vec<String> = stored
                        .lock()
                        .unwrap()
                        .iter()
                        .filter(|(key, _)| key.starts_with(&prefix))
                        .map(|(key, _)| xml_escape(key))
                        .collect();
                    let body = format!(
                        "<ListBucketResult><IsTruncated>false</IsTruncated>{}</ListBucketResult>",
                        keys.into_iter()
                            .map(|key| format!("<Contents><Key>{key}</Key></Contents>"))
                            .collect::<String>()
                    );
                    return (axum::http::StatusCode::OK, body);
                }
                match method {
                    reqwest::Method::PUT => {
                        let bytes = axum::body::to_bytes(req.into_body(), 8 << 20)
                            .await
                            .unwrap();
                        let mut guard = stored.lock().unwrap();
                        if let Some(slot) = guard.iter_mut().find(|(key, _)| key == &path) {
                            slot.1 = bytes.to_vec();
                        } else {
                            guard.push((path, bytes.to_vec()));
                        }
                        (axum::http::StatusCode::OK, String::new())
                    }
                    reqwest::Method::GET => {
                        let hit = stored
                            .lock()
                            .unwrap()
                            .iter()
                            .find(|(key, _)| key == &path)
                            .map(|(_, body)| body.clone());
                        match hit {
                            Some(body) => (
                                axum::http::StatusCode::OK,
                                String::from_utf8_lossy(&body).into_owned(),
                            ),
                            None => (axum::http::StatusCode::NOT_FOUND, String::new()),
                        }
                    }
                    reqwest::Method::DELETE => {
                        stored.lock().unwrap().retain(|(key, _)| key != &path);
                        (axum::http::StatusCode::NO_CONTENT, String::new())
                    }
                    _ => (axum::http::StatusCode::METHOD_NOT_ALLOWED, String::new()),
                }
            }
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let cfg = sample(&format!("http://{addr}"));
        let http = BackupS3::http();
        let dir = std::env::temp_dir().join(format!("lacho-s3-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(dir.join("sqlite")).unwrap();
        fs::write(dir.join("manifest.json"), b"{\"addons\":[\"sqlite\"]}").unwrap();
        fs::write(dir.join("sqlite/db"), b"rows").unwrap();
        cfg.put_dir(&http, "apps/todo/20261020T120000Z", &dir)
            .await
            .unwrap();
        let keys = cfg
            .list_keys(&http, "apps/todo/20261020T120000Z")
            .await
            .unwrap();
        assert!(keys.iter().any(|key| key.ends_with("sqlite/db")));
        let fetched = std::env::temp_dir().join(format!("lacho-s3-out-{}", uuid::Uuid::new_v4()));
        cfg.get_dir(&http, "apps/todo/20261020T120000Z", &fetched)
            .await
            .unwrap();
        assert_eq!(fs::read(fetched.join("sqlite/db")).unwrap(), b"rows");
        cfg.delete_prefix(&http, "apps/todo/20261020T120000Z")
            .await
            .unwrap();
        assert!(cfg
            .list_keys(&http, "apps/todo/20261020T120000Z")
            .await
            .unwrap()
            .is_empty());
        let _ = fs::remove_dir_all(dir);
        let _ = fs::remove_dir_all(fetched);
    }

    fn xml_escape(s: &str) -> String {
        s.replace('&', "&amp;").replace('<', "&lt;")
    }
}
