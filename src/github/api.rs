use anyhow::{bail, Context, Result};
use serde::de::DeserializeOwned;
use serde::Serialize;
use ureq::http::{Response, StatusCode};
use ureq::{Agent, Body, RequestBuilder};

const API_ROOT: &str = "https://api.github.com";

pub struct Api {
    agent: Agent,
}

impl Api {
    pub fn new() -> Self {
        let agent = Agent::config_builder()
            .http_status_as_error(false)
            .build()
            .into();
        Self { agent }
    }

    pub fn get<T: DeserializeOwned>(&self, path: &str, bearer: &str) -> Result<T> {
        let response = with_headers(self.agent.get(url(path)), bearer)
            .call()
            .with_context(|| format!("GET {path}"))?;
        parse(response, "GET", path)
    }

    pub fn post<T: DeserializeOwned>(
        &self,
        path: &str,
        bearer: &str,
        body: &impl Serialize,
    ) -> Result<T> {
        let response = with_headers(self.agent.post(url(path)), bearer)
            .send_json(body)
            .with_context(|| format!("POST {path}"))?;
        parse(response, "POST", path)
    }

    pub fn delete(&self, path: &str, bearer: &str) -> Result<StatusCode> {
        let response = with_headers(self.agent.delete(url(path)), bearer)
            .call()
            .with_context(|| format!("DELETE {path}"))?;
        Ok(response.status())
    }
}

fn url(path: &str) -> String {
    format!("{API_ROOT}{path}")
}

fn with_headers<B>(request: RequestBuilder<B>, bearer: &str) -> RequestBuilder<B> {
    request
        .header("Authorization", format!("Bearer {bearer}"))
        .header("Accept", "application/vnd.github+json")
        .header("X-GitHub-Api-Version", "2022-11-28")
        .header("User-Agent", "agent-loop")
}

fn parse<T: DeserializeOwned>(mut response: Response<Body>, method: &str, path: &str) -> Result<T> {
    let status = response.status();
    if !status.is_success() {
        let body = response.body_mut().read_to_string().unwrap_or_default();
        bail!("{method} {path} returned {status}: {body}");
    }
    response
        .body_mut()
        .read_json()
        .with_context(|| format!("parsing response of {method} {path}"))
}
