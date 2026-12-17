use std::path::Path;
use std::process::Command;

use anyhow::{bail, Context, Result};
use base64::Engine;

use crate::github::InstallationToken;

pub fn run(dir: &Path, args: &[&str]) -> Result<String> {
    git(dir, args, None)
}

pub fn clone(url: &str, destination: &Path, token: &InstallationToken) -> Result<()> {
    let destination = destination.to_str().context("clone path is not UTF-8")?;
    git(
        Path::new("."),
        &["clone", "--quiet", url, destination],
        Some(token),
    )
    .map(drop)
}

pub fn push(dir: &Path, local: &str, remote: &str, token: &InstallationToken) -> Result<()> {
    git(
        dir,
        &[
            "push",
            "--quiet",
            "origin",
            &format!("{local}:refs/heads/{remote}"),
        ],
        Some(token),
    )
    .map(drop)
}

pub fn current_branch(dir: &Path) -> Result<String> {
    run(dir, &["rev-parse", "--abbrev-ref", "HEAD"])
}

pub fn file_at(dir: &Path, rev: &str, path: &str) -> Result<Option<String>> {
    let object = format!("{rev}:{path}");
    if run(dir, &["cat-file", "-e", &object]).is_err() {
        return Ok(None);
    }
    run(dir, &["show", &object]).map(Some)
}

pub fn is_clean(dir: &Path) -> Result<bool> {
    Ok(run(dir, &["status", "--porcelain", "--untracked-files=all"])?.is_empty())
}

fn git(dir: &Path, args: &[&str], token: Option<&InstallationToken>) -> Result<String> {
    let mut command = Command::new("git");
    command
        .current_dir(dir)
        .args(args)
        .env("GIT_TERMINAL_PROMPT", "0");
    if let Some(token) = token {
        command
            .env("GIT_CONFIG_COUNT", "1")
            .env("GIT_CONFIG_KEY_0", "http.https://github.com/.extraheader")
            .env("GIT_CONFIG_VALUE_0", basic_auth_header(token));
    }

    let output = command.output().context("running git")?;
    if !output.status.success() {
        bail!(
            "git {} failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    Ok(String::from_utf8_lossy(&output.stdout)
        .trim_end()
        .to_owned())
}

fn basic_auth_header(token: &InstallationToken) -> String {
    let credentials = format!("x-access-token:{}", token.secret());
    format!(
        "AUTHORIZATION: basic {}",
        base64::engine::general_purpose::STANDARD.encode(credentials)
    )
}
