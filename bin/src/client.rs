//! CLI and MCP stdio: thin clients of the `/v1` API.

use std::path::Path;

use anyhow::{bail, Context, Result};
use futures_util::StreamExt;
use reqwest::{Method, StatusCode};
use serde_json::{json, Map, Value};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

pub struct Client {
    http: reqwest::Client,
    base: String,
    token: Option<String>,
}

impl Client {
    pub fn new(url: &str, token: Option<String>) -> Result<Self> {
        let http = reqwest::Client::builder()
            .user_agent(concat!("lacho-cli/", env!("CARGO_PKG_VERSION")))
            .build()?;
        Ok(Self {
            http,
            base: url.trim_end_matches('/').to_string(),
            token,
        })
    }

    fn request(&self, method: Method, path: &str) -> reqwest::RequestBuilder {
        let req = self.http.request(method, format!("{}{path}", self.base));
        match &self.token {
            Some(t) => req.bearer_auth(t),
            None => req,
        }
    }

    async fn send(&self, req: reqwest::RequestBuilder) -> Result<(StatusCode, Value)> {
        let resp = req
            .send()
            .await
            .with_context(|| format!("reach {}", self.base))?;
        let status = resp.status();
        let bytes = resp.bytes().await?;
        let body = if bytes.is_empty() {
            Value::Null
        } else {
            serde_json::from_slice(&bytes)
                .unwrap_or_else(|_| Value::String(String::from_utf8_lossy(&bytes).into()))
        };
        Ok((status, body))
    }

    async fn expect(&self, req: reqwest::RequestBuilder) -> Result<Value> {
        let (status, body) = self.send(req).await?;
        if !status.is_success() {
            let msg = body["error"]["message"]
                .as_str()
                .map(str::to_string)
                .unwrap_or_else(|| body.to_string());
            bail!("{status}: {msg}");
        }
        Ok(body)
    }

    pub async fn ops(&self) -> Result<Vec<Value>> {
        let body = self.expect(self.request(Method::GET, "/v1/ops")).await?;
        Ok(body["items"].as_array().cloned().unwrap_or_default())
    }

    /// Call an operation by name. `args` fill path params first; the rest go
    /// in the query (GET/DELETE) or the JSON body.
    pub async fn call(&self, name: &str, mut args: Map<String, Value>) -> Result<Value> {
        let ops = self.ops().await?;
        let Some(op) = ops
            .iter()
            .find(|o| o["name"] == name && o["http_only"] != true)
        else {
            bail!("unknown operation {name:?} (see `lacho ops`)");
        };
        let method: Method = op["method"].as_str().unwrap_or("GET").parse()?;
        let mut path = op["path"].as_str().unwrap_or_default().to_string();
        while let Some(start) = path.find('{') {
            let end = path[start..]
                .find('}')
                .map(|e| start + e)
                .context("bad path template")?;
            let key = path[start + 1..end].to_string();
            let value = args
                .remove(&key)
                .with_context(|| format!("{name} needs {key}=…"))?;
            let value = match value {
                Value::String(s) => s,
                other => other.to_string(),
            };
            path.replace_range(start..=end, &encode(&value));
        }
        let mut req = self.request(method.clone(), &path);
        if matches!(method, Method::GET | Method::DELETE) {
            let query: Vec<(String, String)> = args
                .into_iter()
                .map(|(k, v)| {
                    (
                        k,
                        match v {
                            Value::String(s) => s,
                            other => other.to_string(),
                        },
                    )
                })
                .collect();
            req = req.query(&query);
        } else {
            req = req.json(&Value::Object(args));
        }
        self.expect(req).await
    }

    /// Upload `dir` as a .tar.gz deploy and follow it to the end.
    pub async fn deploy(&self, app: &str, dir: &Path, follow: bool) -> Result<bool> {
        let archive = tokio::task::spawn_blocking({
            let dir = dir.to_path_buf();
            move || pack(&dir)
        })
        .await??;
        eprintln!("uploading {} ({} KiB)", dir.display(), archive.len() / 1024);
        let req = self
            .request(
                Method::POST,
                &format!("/v1/apps/{}/deploys/upload", encode(app)),
            )
            .header("content-type", "application/gzip")
            .body(archive);
        let started = self.expect(req).await?;
        let job = started["job"]["id"]
            .as_str()
            .or(started["id"].as_str())
            .context("no job id in reply")?
            .to_string();
        if !follow {
            println!("{}", serde_json::to_string_pretty(&started)?);
            return Ok(true);
        }
        let last = self.follow_job(&job).await?;
        let status = last["deploy"]["status"].as_str().unwrap_or("unknown");
        match status {
            "live" => eprintln!("live"),
            _ => eprintln!(
                "{status}: {}",
                last["deploy"]["error_message"].as_str().unwrap_or("")
            ),
        }
        Ok(last["ok"] == true)
    }

    /// Print job log lines as they arrive; return the final snapshot.
    pub async fn follow_job(&self, job: &str) -> Result<Value> {
        let mut last = Value::Null;
        self.sse(&format!("/v1/jobs/{}/events", encode(job)), |name, data| {
            match name {
                "log" => {
                    if let Some(line) = data["line"].as_str() {
                        println!("{line}");
                    }
                }
                "status" => {
                    if let Some(s) = data["status"].as_str() {
                        eprintln!("[{s}]");
                    }
                }
                "job" => {
                    let done = data["done"] == true;
                    last = data;
                    return !done;
                }
                _ => {}
            }
            true
        })
        .await?;
        if last.is_null() {
            last = self
                .expect(self.request(Method::GET, &format!("/v1/jobs/{}", encode(job))))
                .await?;
        }
        Ok(last)
    }

    pub async fn logs(&self, app: &str, limit: u32, follow: bool) -> Result<()> {
        let print = |line: &Value| {
            let ts = chrono::DateTime::from_timestamp(line["ts"].as_i64().unwrap_or(0), 0)
                .map(|t| {
                    t.with_timezone(&chrono::Local)
                        .format("%Y-%m-%d %H:%M:%S")
                        .to_string()
                })
                .unwrap_or_default();
            println!(
                "{ts} {:5} {}",
                line["level"].as_str().unwrap_or(""),
                line["msg"].as_str().unwrap_or("")
            );
        };
        if follow {
            return self
                .sse(
                    &format!("/v1/apps/{}/logs/stream", encode(app)),
                    |_, data| {
                        print(&data);
                        true
                    },
                )
                .await;
        }
        let body = self
            .expect(
                self.request(Method::GET, &format!("/v1/apps/{}/logs", encode(app)))
                    .query(&[("limit", limit)]),
            )
            .await?;
        for line in body["items"].as_array().into_iter().flatten() {
            print(line);
        }
        Ok(())
    }

    /// Read server-sent events until `on` returns false or the stream ends.
    async fn sse(&self, path: &str, mut on: impl FnMut(&str, Value) -> bool) -> Result<()> {
        let resp = self
            .request(Method::GET, path)
            .header("accept", "text/event-stream")
            .send()
            .await?;
        if !resp.status().is_success() {
            let status = resp.status();
            let body: Value = resp.json().await.unwrap_or_default();
            bail!(
                "{status}: {}",
                body["error"]["message"].as_str().unwrap_or("")
            );
        }
        let mut stream = resp.bytes_stream();
        let mut buf = String::new();
        let (mut name, mut data) = (String::new(), String::new());
        while let Some(chunk) = stream.next().await {
            buf.push_str(&String::from_utf8_lossy(&chunk?));
            while let Some(nl) = buf.find('\n') {
                let line = buf[..nl].trim_end_matches('\r').to_string();
                buf.drain(..=nl);
                if line.is_empty() {
                    if !data.is_empty() {
                        let value =
                            serde_json::from_str(&data).unwrap_or(Value::String(data.clone()));
                        let event = if name.is_empty() {
                            "message"
                        } else {
                            name.as_str()
                        };
                        if !on(event, value) {
                            return Ok(());
                        }
                    }
                    name.clear();
                    data.clear();
                } else if let Some(v) = line.strip_prefix("event:") {
                    name = v.trim().to_string();
                } else if let Some(v) = line.strip_prefix("data:") {
                    if !data.is_empty() {
                        data.push('\n');
                    }
                    data.push_str(v.strip_prefix(' ').unwrap_or(v));
                }
            }
        }
        Ok(())
    }

    /// MCP over stdio: one JSON-RPC message per line, forwarded to `/v1/mcp`.
    pub async fn mcp_stdio(&self) -> Result<()> {
        let mut lines = BufReader::new(tokio::io::stdin()).lines();
        let mut out = tokio::io::stdout();
        while let Some(line) = lines.next_line().await? {
            if line.trim().is_empty() {
                continue;
            }
            let msg: Value = match serde_json::from_str(&line) {
                Ok(v) => v,
                Err(e) => {
                    write_line(
                        &mut out,
                        &rpc_error(Value::Null, -32700, &format!("parse error: {e}")),
                    )
                    .await?;
                    continue;
                }
            };
            let id = msg.get("id").cloned();
            let reply = match self
                .send(self.request(Method::POST, "/v1/mcp").json(&msg))
                .await
            {
                Ok((StatusCode::ACCEPTED, _)) => None,
                Ok((status, body)) if status.is_success() => Some(body),
                Ok((status, body)) => id.map(|id| {
                    let msg = body["error"]["message"]
                        .as_str()
                        .map(str::to_string)
                        .unwrap_or_else(|| status.to_string());
                    rpc_error(id, -32000, &msg)
                }),
                Err(e) => id.map(|id| rpc_error(id, -32000, &format!("{e:#}"))),
            };
            if let Some(reply) = reply.filter(|r| !r.is_null()) {
                write_line(&mut out, &reply).await?;
            }
        }
        Ok(())
    }
}

async fn write_line(out: &mut tokio::io::Stdout, v: &Value) -> Result<()> {
    let mut s = serde_json::to_string(v)?;
    s.push('\n');
    out.write_all(s.as_bytes()).await?;
    out.flush().await?;
    Ok(())
}

fn rpc_error(id: Value, code: i64, message: &str) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "error": { "code": code, "message": message } })
}

fn encode(s: &str) -> String {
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

/// Parse `key=value` (string) and `key:=json` (raw JSON) arguments.
pub fn parse_args(pairs: &[String], data: Option<&str>) -> Result<Map<String, Value>> {
    let mut args = match data {
        Some(raw) => match serde_json::from_str(raw).context("--data is not JSON")? {
            Value::Object(m) => m,
            _ => bail!("--data must be a JSON object"),
        },
        None => Map::new(),
    };
    for pair in pairs {
        if let Some((k, v)) = pair.split_once(":=") {
            args.insert(
                k.to_string(),
                serde_json::from_str(v).with_context(|| format!("{k}: not JSON"))?,
            );
        } else if let Some((k, v)) = pair.split_once('=') {
            args.insert(k.to_string(), Value::String(v.to_string()));
        } else {
            bail!("expected key=value or key:=json, got {pair:?}");
        }
    }
    Ok(args)
}

const SKIP_DIRS: &[&str] = &[".git", "node_modules", "target", ".lacho"];

/// Gzip tarball of `dir`, without VCS and dependency directories.
pub fn pack(dir: &Path) -> Result<Vec<u8>> {
    if !dir.is_dir() {
        bail!("{} is not a directory", dir.display());
    }
    let gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
    let mut tar = tar::Builder::new(gz);
    tar.follow_symlinks(false);
    add_dir(&mut tar, dir, Path::new(""))?;
    let gz = tar.into_inner()?;
    Ok(gz.finish()?)
}

fn add_dir<W: std::io::Write>(tar: &mut tar::Builder<W>, root: &Path, rel: &Path) -> Result<()> {
    let mut entries: Vec<_> = std::fs::read_dir(root.join(rel))?.collect::<std::io::Result<_>>()?;
    entries.sort_by_key(|e| e.file_name());
    for entry in entries {
        let name = entry.file_name();
        let child = rel.join(&name);
        let ty = entry.file_type()?;
        if ty.is_dir() {
            if SKIP_DIRS.iter().any(|s| name == *s) {
                continue;
            }
            tar.append_dir(&child, entry.path())?;
            add_dir(tar, root, &child)?;
        } else if ty.is_file() {
            tar.append_path_with_name(entry.path(), &child)?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn args_are_strings_or_json() {
        let args = parse_args(
            &[
                "name=Web".into(),
                "policy:={\"http\":{}}".into(),
                "n:=3".into(),
            ],
            Some("{\"a\":1}"),
        )
        .unwrap();
        assert_eq!(
            Value::Object(args),
            json!({ "a": 1, "name": "Web", "policy": { "http": {} }, "n": 3 })
        );
        assert!(parse_args(&["oops".into()], None).is_err());
    }

    #[test]
    fn pack_skips_vcs_and_dependencies() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("dist")).unwrap();
        std::fs::create_dir_all(dir.path().join(".git")).unwrap();
        std::fs::create_dir_all(dir.path().join("node_modules/x")).unwrap();
        std::fs::write(dir.path().join("dist/index.html"), "hi").unwrap();
        std::fs::write(dir.path().join(".git/HEAD"), "ref").unwrap();
        std::fs::write(dir.path().join("node_modules/x/i.js"), "x").unwrap();
        let bytes = pack(dir.path()).unwrap();
        let mut names = Vec::new();
        let mut ar = tar::Archive::new(flate2::read::GzDecoder::new(&bytes[..]));
        for e in ar.entries().unwrap() {
            names.push(e.unwrap().path().unwrap().display().to_string());
        }
        assert_eq!(names, vec!["dist", "dist/index.html"]);
    }
}
