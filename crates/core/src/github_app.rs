//! GitHub App: JWT + installation access tokens + installation repo list.

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct GithubAppConfig {
    /// GitHub App client ID, used as the JWT `iss` claim.
    pub client_id: String,
    /// Path to the App private key PEM (PKCS#1 or PKCS#8).
    pub private_key_path: String,
    pub webhook_secret: String,
    /// App slug for install URLs (`https://github.com/apps/<slug>/…`).
    pub slug: String,
}

impl GithubAppConfig {
    pub fn is_configured(&self) -> bool {
        !self.client_id.trim().is_empty()
            && !self.private_key_path.trim().is_empty()
            && !self.webhook_secret.trim().is_empty()
    }

    pub fn install_url(&self, state: Option<&str>) -> Option<String> {
        let slug = self.slug.trim();
        if slug.is_empty() {
            return None;
        }
        let mut url = format!("https://github.com/apps/{slug}/installations/new");
        if let Some(s) = state.map(str::trim).filter(|s| !s.is_empty()) {
            url.push_str(&format!("?state={}", urlencoding_loose(s)));
        }
        Some(url)
    }
}

fn urlencoding_loose(s: &str) -> String {
    // org ids are uuid-like; keep encoding minimal
    s.chars()
        .map(|c| match c {
            'A'..='Z' | 'a'..='z' | '0'..='9' | '-' | '_' | '.' => c.to_string(),
            _ => format!("%{:02X}", c as u8),
        })
        .collect()
}

#[derive(Debug, Serialize)]
struct AppJwtClaims {
    iat: i64,
    exp: i64,
    iss: String,
}

pub fn create_app_jwt(cfg: &GithubAppConfig) -> Result<String> {
    if !cfg.is_configured() && (cfg.client_id.is_empty() || cfg.private_key_path.is_empty()) {
        bail!("GitHub App is not configured ([github_app].client_id / private_key_path)");
    }
    let now = chrono::Utc::now().timestamp();
    let claims = AppJwtClaims {
        // GitHub allows slight clock skew; issue slightly in the past.
        iat: now - 60,
        exp: now + 9 * 60,
        iss: cfg.client_id.trim().to_string(),
    };
    let path = cfg.private_key_path.trim();
    let pem = std::fs::read_to_string(path)
        .with_context(|| format!("read [github_app].private_key_path {path}"))?;
    let key = jsonwebtoken::EncodingKey::from_rsa_pem(pem.trim().as_bytes())
        .context("parse GitHub App private key PEM")?;
    let mut header = jsonwebtoken::Header::new(jsonwebtoken::Algorithm::RS256);
    header.typ = Some("JWT".into());
    jsonwebtoken::encode(&header, &claims, &key).context("sign GitHub App JWT")
}

#[derive(Debug, Deserialize)]
struct InstallationTokenResponse {
    token: String,
}

pub async fn installation_access_token(
    cfg: &GithubAppConfig,
    installation_id: i64,
) -> Result<String> {
    let jwt = create_app_jwt(cfg)?;
    let url = format!("https://api.github.com/app/installations/{installation_id}/access_tokens");
    let client = reqwest::Client::new();
    let res = client
        .post(&url)
        .header("Authorization", format!("Bearer {jwt}"))
        .header("Accept", "application/vnd.github+json")
        .header("X-GitHub-Api-Version", "2022-11-28")
        .header("User-Agent", "lacho-control")
        .send()
        .await
        .context("request installation token")?;
    let status = res.status();
    let body = res.text().await.unwrap_or_default();
    if !status.is_success() {
        bail!(
            "GitHub installation token HTTP {status}: {}",
            body_preview(&body)
        );
    }
    let parsed: InstallationTokenResponse =
        serde_json::from_str(&body).context("parse installation token response")?;
    if parsed.token.is_empty() {
        bail!("GitHub returned empty installation token");
    }
    Ok(parsed.token)
}

#[derive(Debug, Deserialize, Serialize, Clone)]
pub struct InstallationRepo {
    pub id: u64,
    pub full_name: String,
    pub name: String,
    pub private: bool,
    pub default_branch: String,
    pub html_url: String,
}

#[derive(Debug, Deserialize)]
struct ReposPage {
    repositories: Vec<InstallationRepoRaw>,
}

#[derive(Debug, Deserialize)]
struct InstallationRepoRaw {
    id: u64,
    full_name: String,
    name: String,
    private: bool,
    default_branch: Option<String>,
    html_url: String,
}

pub async fn list_installation_repos(
    cfg: &GithubAppConfig,
    installation_id: i64,
) -> Result<Vec<InstallationRepo>> {
    let token = installation_access_token(cfg, installation_id).await?;
    let client = reqwest::Client::new();
    let mut out = Vec::new();
    let mut page = 1u32;
    loop {
        let url =
            format!("https://api.github.com/installation/repositories?per_page=100&page={page}");
        let res = client
            .get(&url)
            .header("Authorization", format!("Bearer {token}"))
            .header("Accept", "application/vnd.github+json")
            .header("X-GitHub-Api-Version", "2022-11-28")
            .header("User-Agent", "lacho-control")
            .send()
            .await
            .context("list installation repositories")?;
        let status = res.status();
        let body = res.text().await.unwrap_or_default();
        if !status.is_success() {
            bail!(
                "GitHub list installation repos HTTP {status}: {}",
                body_preview(&body)
            );
        }
        let parsed: ReposPage =
            serde_json::from_str(&body).context("parse installation repositories")?;
        let n = parsed.repositories.len();
        for r in parsed.repositories {
            out.push(InstallationRepo {
                id: r.id,
                full_name: r.full_name,
                name: r.name,
                private: r.private,
                default_branch: r.default_branch.unwrap_or_else(|| "main".into()),
                html_url: r.html_url,
            });
        }
        if n < 100 {
            break;
        }
        page += 1;
        if page > 50 {
            break;
        }
    }
    Ok(out)
}

pub async fn list_repo_branches(
    cfg: &GithubAppConfig,
    installation_id: i64,
    owner: &str,
    repo: &str,
) -> Result<Vec<String>> {
    let token = installation_access_token(cfg, installation_id).await?;
    let client = reqwest::Client::new();
    let mut out = Vec::new();
    let mut page = 1u32;
    loop {
        let url = format!(
            "https://api.github.com/repos/{owner}/{repo}/branches?per_page=100&page={page}"
        );
        let res = client
            .get(&url)
            .header("Authorization", format!("Bearer {token}"))
            .header("Accept", "application/vnd.github+json")
            .header("X-GitHub-Api-Version", "2022-11-28")
            .header("User-Agent", "lacho-control")
            .send()
            .await
            .context("list branches")?;
        let status = res.status();
        let body = res.text().await.unwrap_or_default();
        if !status.is_success() {
            bail!(
                "GitHub list branches HTTP {status}: {}",
                body_preview(&body)
            );
        }
        let parsed: Vec<serde_json::Value> =
            serde_json::from_str(&body).context("parse branches")?;
        let n = parsed.len();
        for b in parsed {
            if let Some(name) = b.get("name").and_then(|v| v.as_str()) {
                out.push(name.to_string());
            }
        }
        if n < 100 {
            break;
        }
        page += 1;
        if page > 20 {
            break;
        }
    }
    Ok(out)
}

fn body_preview(body: &str) -> String {
    body.chars().take(240).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn install_url_encodes_state() {
        let cfg = GithubAppConfig {
            slug: "lacho".into(),
            ..Default::default()
        };
        assert_eq!(
            cfg.install_url(Some("org-1")).as_deref(),
            Some("https://github.com/apps/lacho/installations/new?state=org-1")
        );
    }

    #[test]
    fn config_accepts_client_id_and_rejects_app_id() {
        let cfg: GithubAppConfig = serde_json::from_value(serde_json::json!({
            "client_id": "Iv23example",
            "private_key_path": "/tmp/github-app.pem",
            "webhook_secret": "secret",
            "slug": "lacho",
        }))
        .unwrap();
        assert_eq!(cfg.client_id, "Iv23example");

        let error = serde_json::from_value::<GithubAppConfig>(serde_json::json!({
            "app_id": "123456",
            "private_key_path": "/tmp/github-app.pem",
            "webhook_secret": "secret",
            "slug": "lacho",
        }))
        .unwrap_err();
        assert!(error.to_string().contains("unknown field `app_id`"));
    }
}
