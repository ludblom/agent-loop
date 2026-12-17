use std::fmt;
use std::fs;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use jsonwebtoken::{Algorithm, EncodingKey, Header};
use serde::{Deserialize, Serialize};

use super::api::Api;
use super::RepoName;

const CLOCK_SKEW_SECS: u64 = 60;
const JWT_LIFETIME_SECS: u64 = 540;

pub struct AppCredentials {
    app_id: u64,
    key: EncodingKey,
}

pub struct InstallationToken(String);

impl InstallationToken {
    pub fn secret(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for InstallationToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("InstallationToken(***)")
    }
}

#[derive(Serialize)]
struct Claims {
    iat: u64,
    exp: u64,
    iss: String,
}

#[derive(Deserialize)]
struct Installation {
    id: u64,
}

#[derive(Deserialize)]
struct App {
    slug: String,
}

#[derive(Deserialize)]
struct AccessToken {
    token: String,
}

impl AppCredentials {
    pub fn load(app_id: u64, private_key: &Path) -> Result<Self> {
        let pem = fs::read(private_key)
            .with_context(|| format!("reading GitHub App key {}", private_key.display()))?;
        let key = EncodingKey::from_rsa_pem(&pem).context("parsing GitHub App key")?;
        Ok(Self { app_id, key })
    }

    pub fn installation_token(&self, api: &Api, repo: &RepoName) -> Result<InstallationToken> {
        let jwt = self.jwt()?;
        let installation: Installation = api
            .get(&format!("/repos/{repo}/installation"), &jwt)
            .with_context(|| format!("finding the App installation on {repo}"))?;
        let access: AccessToken = api.post(
            &format!("/app/installations/{}/access_tokens", installation.id),
            &jwt,
            &serde_json::json!({ "repositories": [repo.name] }),
        )?;
        Ok(InstallationToken(access.token))
    }

    pub fn bot_login(&self, api: &Api) -> Result<String> {
        let app: App = api.get("/app", &self.jwt()?)?;
        Ok(format!("{}[bot]", app.slug))
    }

    fn jwt(&self) -> Result<String> {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .context("system clock is before 1970")?
            .as_secs();
        let claims = Claims {
            iat: now - CLOCK_SKEW_SECS,
            exp: now + JWT_LIFETIME_SECS,
            iss: self.app_id.to_string(),
        };
        jsonwebtoken::encode(&Header::new(Algorithm::RS256), &claims, &self.key)
            .context("signing GitHub App JWT")
    }
}
