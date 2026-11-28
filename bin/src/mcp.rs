//! `lacho mcp`: MCP over stdio. Each message goes to the server's `/v1/mcp`;
//! `deploy_folder` stays here, because the folder is on this machine.

use anyhow::Result;
use reqwest::{Method, StatusCode};
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

use crate::client::Client;
use crate::settings::Settings;

impl Client {
    /// MCP over stdio: one JSON-RPC message per line, forwarded to `/v1/mcp`.
    pub async fn mcp_stdio(&self, settings: Option<Settings>) -> Result<()> {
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
            // A folder lives on this machine: the server cannot read it, so
            // its deploy is a tool of this process.
            if msg["method"] == "tools/call" && msg["params"]["name"] == DEPLOY_FOLDER {
                let reply = self.deploy_folder_tool(&msg["params"]["arguments"], settings.as_ref()).await;
                write_line(&mut out, &json!({ "jsonrpc": "2.0", "id": id, "result": reply })).await?;
                continue;
            }
            let lists_tools = msg["method"] == "tools/list";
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
            if let Some(mut reply) = reply.filter(|r| !r.is_null()) {
                if lists_tools {
                    if let Some(tools) = reply["result"]["tools"].as_array_mut() {
                        tools.push(deploy_folder_def());
                    }
                }
                write_line(&mut out, &reply).await?;
            }
        }
        Ok(())
    }

    async fn deploy_folder_tool(&self, args: &Value, settings: Option<&Settings>) -> Value {
        let text = |t: String, error: bool| json!({ "content": [{ "type": "text", "text": t }], "isError": error });
        let (Some(app), Some(dir)) = (args["app"].as_str(), args["dir"].as_str()) else {
            return text("deploy_folder needs app and dir".into(), true);
        };
        let build_here = args["build_here"].as_bool().unwrap_or(true);
        let dir = std::path::PathBuf::from(dir);
        let mut lines = Vec::new();
        let done = if build_here {
            crate::build::deploy_here(self, app, &dir, true, settings, Some(&mut lines)).await
        } else {
            self.deploy_into(app, &dir, true, Some(&mut lines)).await
        };
        match done {
            Ok(ok) => text(lines.join("\n"), !ok),
            Err(e) => {
                lines.push(format!("{e:#}"));
                text(lines.join("\n"), true)
            }
        }
    }
}

/// The tool `lacho mcp` adds to the server's: deploy a folder of this machine.
const DEPLOY_FOLDER: &str = "deploy_folder";

fn deploy_folder_def() -> Value {
    json!({
        "name": DEPLOY_FOLDER,
        "description": "Deploy a project folder on this machine to an app and wait until it is live. \
With build_here (the default) the app is built on this machine for the server's CPU and the app's \
addons, and the server only installs it: nothing is compiled there. Set build_here false to have \
the server build the source.",
        "inputSchema": {
            "type": "object",
            "properties": {
                "app": { "type": "string", "description": "The app id." },
                "dir": { "type": "string", "description": "Path of the project folder on this machine." },
                "build_here": { "type": "boolean", "description": "Build on this machine (default true)." }
            },
            "required": ["app", "dir"]
        }
    })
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

