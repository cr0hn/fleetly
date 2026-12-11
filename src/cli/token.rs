//! `fleetly token create|list|revoke`: installation tokens, managed on the server host.
//! While `fleetly serve` runs they go through its admin socket (so a revoke takes effect
//! at once); when it does not run they open the data directory directly.

use std::path::Path;
use std::sync::Arc;

use anyhow::{Context, bail};
use clap::Subcommand;
use serde::de::DeserializeOwned;

use crate::domain::SystemClock;
use crate::server::{CreateToken, CreatedToken, admin_socket_path, verify_admin_socket};
use crate::store::{InstallationInfo, Store};

#[derive(Subcommand)]
pub enum TokenCommand {
    /// Create an installation token and print it once.
    Create { name: String },
    /// List installation tokens (names and state, never the secrets).
    List,
    /// Revoke an installation token and close its sessions.
    Revoke { name: String },
}

fn when(ms: i64) -> String {
    time::OffsetDateTime::from_unix_timestamp_nanos(i128::from(ms) * 1_000_000)
        .ok()
        .and_then(|t| {
            t.format(&time::format_description::well_known::Rfc3339)
                .ok()
        })
        .unwrap_or_else(|| ms.to_string())
}

/// One call to the running server's admin socket. `Ok(None)` means nobody is serving (no
/// socket, or a stale one nobody listens on): the caller falls back to the data directory.
pub(crate) async fn admin_call<T: DeserializeOwned>(
    data_dir: &Path,
    method: reqwest::Method,
    segments: &[&str],
    body: Option<serde_json::Value>,
) -> anyhow::Result<Option<T>> {
    let sock = admin_socket_path(data_dir);
    if !sock.exists() {
        return Ok(None);
    }
    // Errors loudly if the socket's directory or its peer is not ours: never fall back.
    if !verify_admin_socket(&sock).await? {
        return Ok(None);
    }
    let client = reqwest::Client::builder()
        .unix_socket(sock)
        .timeout(std::time::Duration::from_secs(30))
        .build()?;
    let mut url = reqwest::Url::parse("http://fleetly/")?;
    if let Ok(mut p) = url.path_segments_mut() {
        p.pop_if_empty().extend(segments);
    }
    let mut req = client.request(method, url);
    if let Some(b) = body {
        req = req.json(&b);
    }
    let res = match req.send().await {
        Ok(r) => r,
        Err(e) if e.is_connect() => return Ok(None),
        Err(e) => return Err(e).context("the fleetly server did not answer"),
    };
    let ok = res.status().is_success();
    let text = res.text().await?;
    if !ok {
        let msg = serde_json::from_str::<serde_json::Value>(&text)
            .ok()
            .and_then(|v| v["error"]["message"].as_str().map(str::to_owned))
            .unwrap_or(text);
        bail!("{msg}");
    }
    let text = if text.is_empty() { "null" } else { &text };
    Ok(Some(serde_json::from_str(text)?))
}

/// Opens the data directory for a command that found no server. The store holds an
/// exclusive lock there, so this also fails clearly if a server starts in between.
pub(crate) fn open_direct(cfg: crate::store::Config) -> anyhow::Result<Store> {
    let dir = cfg.data_dir.clone();
    Store::open(cfg, Arc::new(SystemClock)).with_context(|| {
        format!(
            "cannot open the data directory {} (is another fleetly process using it?)",
            dir.display()
        )
    })
}

pub async fn run(cmd: TokenCommand) -> anyhow::Result<()> {
    use reqwest::Method;
    let cfg = crate::config::load_server()?.store_config();
    let dir = cfg.data_dir.clone();
    match cmd {
        TokenCommand::Create { name } => {
            let body = serde_json::to_value(CreateToken { name: name.clone() })?;
            let token =
                match admin_call::<CreatedToken>(&dir, Method::POST, &["tokens"], Some(body))
                    .await?
                {
                    Some(t) => t.token,
                    None => open_direct(cfg)?.create_installation(&name)?,
                };
            println!("{token}");
            eprintln!("Token for {name:?} printed once; it cannot be shown again.");
        }
        TokenCommand::List => {
            let list =
                match admin_call::<Vec<InstallationInfo>>(&dir, Method::GET, &["tokens"], None)
                    .await?
                {
                    Some(l) => l,
                    None => open_direct(cfg)?.list_installations()?,
                };
            for i in list {
                let state = i
                    .revoked_at
                    .map_or_else(|| "active".to_owned(), |t| format!("revoked {}", when(t)));
                println!("{}\tcreated {}\t{state}", i.name, when(i.created_at));
            }
        }
        TokenCommand::Revoke { name } => {
            if admin_call::<()>(&dir, Method::DELETE, &["tokens", &name], None)
                .await?
                .is_none()
            {
                open_direct(cfg)?.revoke_installation(&name)?;
            }
            println!("Revoked {name:?}; its sessions are closed.");
        }
    }
    Ok(())
}
