//! Operator configuration shared by the server, the bridges and the CLI.
//!
//! Precedence, lowest to highest: built-in defaults, `config.toml`, `FLEETLY_*`
//! environment variables. The token never lives in `config.toml`: it is read from
//! `FLEETLY_TOKEN` or from a separate file that must not be readable by others.
//!
//! Bridges and the server call [`load_bridge`] / [`load_server`] (or [`Config::load`]).
//!
//! File location: `$FLEETLY_CONFIG`, else `$XDG_CONFIG_HOME/fleetly/config.toml`,
//! else `~/.config/fleetly/config.toml` (also on macOS).
//!
//! Environment names are `FLEETLY_<SECTION>_<KEY>`, for example `FLEETLY_SERVER_BIND`,
//! `FLEETLY_SERVER_DATA_DIR`, `FLEETLY_BRIDGE_URL`, `FLEETLY_BRIDGE_TOKEN_FILE`,
//! `FLEETLY_BRIDGE_ALLOW_INSECURE_HTTP`, `FLEETLY_BRIDGE_CA_FILE`; plus `FLEETLY_TOKEN` for the token itself.

use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, bail};
use serde::{Deserialize, Serialize};

const DAY: u64 = 24 * 3600;

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    pub server: ServerConfig,
    pub bridge: BridgeConfig,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ServerConfig {
    /// Listen address; loopback by default.
    pub bind: SocketAddr,
    pub data_dir: PathBuf,
    pub max_body_bytes: u64,
    pub max_attachment_bytes: u64,
    pub max_attachments: usize,
    pub max_total_attachment_bytes: u64,
    pub quota_pair_per_hour: u32,
    pub quota_session_per_hour: u32,
    /// Days a message body is kept when nobody collects it.
    pub message_ttl_days: u64,
    /// Days task state, closed sessions and audit events are kept after they close.
    pub metadata_retention_days: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct BridgeConfig {
    /// Gateway base URL; `https://` unless loopback or `allow_insecure_http`.
    pub url: Option<String>,
    pub token_file: PathBuf,
    pub allow_insecure_http: bool,
    /// Extra folders (besides the session's working directory) whose files the model may attach.
    pub attachment_dirs: Vec<PathBuf>,
    /// PEM file with an extra CA (a private CA or a self-signed certificate of the gateway), in
    /// addition to the operating system trust store.
    pub ca_file: Option<PathBuf>,
}

/// What a bridge needs to talk to the gateway, already validated.
#[derive(Clone, PartialEq, Eq)]
pub struct BridgeSettings {
    pub url: String,
    pub token: String,
    pub attachment_dirs: Vec<PathBuf>,
    pub ca_file: Option<PathBuf>,
}

impl std::fmt::Debug for BridgeSettings {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BridgeSettings")
            .field("url", &self.url)
            .field("token", &"<redacted>")
            .finish()
    }
}

impl Default for ServerConfig {
    fn default() -> Self {
        Self {
            bind: SocketAddr::from(([127, 0, 0, 1], 7878)),
            data_dir: data_home().join("fleetly"),
            max_body_bytes: 256 * 1024,
            max_attachment_bytes: 25 * 1024 * 1024,
            max_attachments: 10,
            max_total_attachment_bytes: 100 * 1024 * 1024,
            quota_pair_per_hour: 20,
            quota_session_per_hour: 100,
            message_ttl_days: 7,
            metadata_retention_days: 30,
        }
    }
}

impl Default for BridgeConfig {
    fn default() -> Self {
        Self {
            url: None,
            token_file: config_dir().join("token"),
            allow_insecure_http: false,
            attachment_dirs: Vec::new(),
            ca_file: None,
        }
    }
}

impl ServerConfig {
    /// The store configuration for these settings; everything not exposed here keeps the store default.
    pub fn store_config(&self) -> crate::store::Config {
        let mut c = crate::store::Config::new(&self.data_dir);
        c.max_body_bytes = self.max_body_bytes;
        c.max_attachment_bytes = self.max_attachment_bytes;
        c.max_attachments = self.max_attachments;
        c.max_total_attachment_bytes = self.max_total_attachment_bytes;
        c.quota_pair_per_hour = self.quota_pair_per_hour;
        c.quota_session_per_hour = self.quota_session_per_hour;
        c.ttl = Duration::from_secs(self.message_ttl_days * DAY);
        c.metadata_retention = Duration::from_secs(self.metadata_retention_days * DAY);
        c
    }
}

fn home() -> PathBuf {
    std::env::home_dir().unwrap_or_else(|| PathBuf::from("."))
}

fn absolute_env(name: &str) -> Option<PathBuf> {
    // The XDG spec says relative values must be ignored.
    std::env::var_os(name)
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
}

/// `$XDG_CONFIG_HOME/fleetly`, else `~/.config/fleetly`.
pub fn config_dir() -> PathBuf {
    absolute_env("XDG_CONFIG_HOME")
        .unwrap_or_else(|| home().join(".config"))
        .join("fleetly")
}

fn data_home() -> PathBuf {
    absolute_env("XDG_DATA_HOME").unwrap_or_else(|| home().join(".local/share"))
}

/// `$FLEETLY_CONFIG`, else `<config_dir>/config.toml`.
pub fn config_path() -> PathBuf {
    std::env::var_os("FLEETLY_CONFIG")
        .map(PathBuf::from)
        .unwrap_or_else(|| config_dir().join("config.toml"))
}

/// 127.0.0.0/8 and ::1 (and `localhost`): traffic that never leaves the machine.
pub fn is_loopback_host(host: &str) -> bool {
    let h = host.trim_start_matches('[').trim_end_matches(']');
    h.eq_ignore_ascii_case("localhost")
        || h.parse::<std::net::IpAddr>()
            .is_ok_and(|ip| ip.is_loopback())
}

/// `https` always; `http` only for loopback or when `allow_insecure_http` is set.
pub fn check_url(url: &str, allow_insecure_http: bool) -> anyhow::Result<()> {
    let u = reqwest::Url::parse(url).with_context(|| format!("invalid gateway url {url:?}"))?;
    match u.scheme() {
        "https" => Ok(()),
        "http" if allow_insecure_http || u.host_str().is_some_and(is_loopback_host) => Ok(()),
        "http" => bail!(
            "refusing to send the bearer token over plain http to {}: use https, or set \
             bridge.allow_insecure_http = true (FLEETLY_BRIDGE_ALLOW_INSECURE_HTTP=true) if the \
             network is private, for example Tailscale",
            u.host_str().unwrap_or("?")
        ),
        s => bail!("unsupported url scheme {s:?} in {url:?}: use https"),
    }
}

/// Reads a token file, refusing one that group or others can read.
pub fn read_token_file(path: &Path) -> anyhow::Result<String> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(path)
            .with_context(|| format!("cannot read token file {}", path.display()))?
            .permissions()
            .mode()
            & 0o777;
        if mode & 0o077 != 0 {
            bail!(
                "token file {} is readable by other users (mode {:o}): run `chmod 600 {}`",
                path.display(),
                mode,
                path.display()
            );
        }
    }
    let raw = std::fs::read_to_string(path)
        .with_context(|| format!("cannot read token file {}", path.display()))?;
    let token = raw.trim();
    if token.is_empty() {
        bail!("token file {} is empty", path.display());
    }
    Ok(token.to_owned())
}

impl Config {
    /// Defaults, then the file at [`config_path`] (absent is fine), then the real environment.
    pub fn load() -> anyhow::Result<Self> {
        Self::load_from(&config_path(), &|k| std::env::var(k).ok())
    }

    /// Same as [`Config::load`] with an explicit file and environment lookup.
    pub fn load_from(path: &Path, env: &dyn Fn(&str) -> Option<String>) -> anyhow::Result<Self> {
        let mut cfg = match std::fs::read_to_string(path) {
            Ok(raw) => toml::from_str(&raw)
                .with_context(|| format!("invalid config {}", path.display()))?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Self::default(),
            Err(e) => {
                return Err(e).with_context(|| format!("cannot read config {}", path.display()));
            }
        };
        cfg.apply_env(env)?;
        Ok(cfg)
    }

    fn apply_env(&mut self, env: &dyn Fn(&str) -> Option<String>) -> anyhow::Result<()> {
        fn set<T: std::str::FromStr>(
            env: &dyn Fn(&str) -> Option<String>,
            name: &str,
            slot: &mut T,
        ) -> anyhow::Result<()>
        where
            T::Err: std::error::Error + Send + Sync + 'static,
        {
            if let Some(v) = env(name) {
                *slot = v
                    .parse()
                    .with_context(|| format!("invalid value for {name}"))?;
            }
            Ok(())
        }
        let s = &mut self.server;
        set(env, "FLEETLY_SERVER_BIND", &mut s.bind)?;
        set(env, "FLEETLY_SERVER_DATA_DIR", &mut s.data_dir)?;
        set(env, "FLEETLY_SERVER_MAX_BODY_BYTES", &mut s.max_body_bytes)?;
        set(
            env,
            "FLEETLY_SERVER_MAX_ATTACHMENT_BYTES",
            &mut s.max_attachment_bytes,
        )?;
        set(
            env,
            "FLEETLY_SERVER_MAX_ATTACHMENTS",
            &mut s.max_attachments,
        )?;
        set(
            env,
            "FLEETLY_SERVER_MAX_TOTAL_ATTACHMENT_BYTES",
            &mut s.max_total_attachment_bytes,
        )?;
        set(
            env,
            "FLEETLY_SERVER_QUOTA_PAIR_PER_HOUR",
            &mut s.quota_pair_per_hour,
        )?;
        set(
            env,
            "FLEETLY_SERVER_QUOTA_SESSION_PER_HOUR",
            &mut s.quota_session_per_hour,
        )?;
        set(
            env,
            "FLEETLY_SERVER_MESSAGE_TTL_DAYS",
            &mut s.message_ttl_days,
        )?;
        set(
            env,
            "FLEETLY_SERVER_METADATA_RETENTION_DAYS",
            &mut s.metadata_retention_days,
        )?;
        let b = &mut self.bridge;
        if let Some(u) = env("FLEETLY_BRIDGE_URL") {
            b.url = Some(u);
        }
        set(env, "FLEETLY_BRIDGE_TOKEN_FILE", &mut b.token_file)?;
        set(
            env,
            "FLEETLY_BRIDGE_ALLOW_INSECURE_HTTP",
            &mut b.allow_insecure_http,
        )?;
        if let Some(v) = env("FLEETLY_BRIDGE_ATTACHMENT_DIRS") {
            b.attachment_dirs = std::env::split_paths(&v).collect(); // `:`-separated
        }
        if let Some(v) = env("FLEETLY_BRIDGE_CA_FILE").filter(|v| !v.is_empty()) {
            b.ca_file = Some(PathBuf::from(v));
        }
        Ok(())
    }

    /// Validated URL plus token (`FLEETLY_TOKEN`, else the 0600 token file).
    pub fn bridge_settings(
        &self,
        env: &dyn Fn(&str) -> Option<String>,
    ) -> anyhow::Result<BridgeSettings> {
        let url = self.bridge.url.clone().context(
            "no gateway url: set bridge.url in config.toml or FLEETLY_BRIDGE_URL (or run `fleetly setup`)",
        )?;
        check_url(&url, self.bridge.allow_insecure_http)?;
        let token = match env("FLEETLY_TOKEN").filter(|t| !t.trim().is_empty()) {
            Some(t) => t.trim().to_owned(),
            None => read_token_file(&self.bridge.token_file)?,
        };
        Ok(BridgeSettings {
            url,
            token,
            attachment_dirs: self.bridge.attachment_dirs.clone(),
            ca_file: self.bridge.ca_file.clone(),
        })
    }
}

/// For bridges: load the configuration and return the validated gateway URL and token.
pub fn load_bridge() -> anyhow::Result<BridgeSettings> {
    let env = |k: &str| std::env::var(k).ok();
    Config::load()?.bridge_settings(&env)
}

/// For the server: load the configuration and return its server section.
pub fn load_server() -> anyhow::Result<ServerConfig> {
    Ok(Config::load()?.server)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn env(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
        let m: HashMap<String, String> = pairs
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect();
        move |k| m.get(k).cloned()
    }

    fn write(dir: &Path, name: &str, body: &str, mode: u32) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let p = dir.join(name);
        std::fs::write(&p, body).unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(mode)).unwrap();
        p
    }

    #[test]
    fn defaults_without_file() {
        let d = tempfile::tempdir().unwrap();
        let c = Config::load_from(&d.path().join("none.toml"), &env(&[])).unwrap();
        assert_eq!(c.server.bind, SocketAddr::from(([127, 0, 0, 1], 7878)));
        assert_eq!(c.server.message_ttl_days, 7);
        assert!(c.bridge.url.is_none());
    }

    #[test]
    fn env_overrides_file_which_overrides_defaults() {
        let d = tempfile::tempdir().unwrap();
        let f = write(
            d.path(),
            "c.toml",
            "[server]\nmax_attachments = 3\nmessage_ttl_days = 2\n[bridge]\nurl = \"https://a.example\"\n",
            0o644,
        );
        let c = Config::load_from(
            &f,
            &env(&[
                ("FLEETLY_SERVER_MAX_ATTACHMENTS", "4"),
                ("FLEETLY_BRIDGE_URL", "https://b.example"),
            ]),
        )
        .unwrap();
        assert_eq!(c.server.max_attachments, 4, "env beats file");
        assert_eq!(c.server.message_ttl_days, 2, "file beats default");
        assert_eq!(c.server.quota_pair_per_hour, 20, "default kept");
        assert_eq!(c.bridge.url.as_deref(), Some("https://b.example"));
        let sc = c.server.store_config();
        assert_eq!(sc.max_attachments, 4);
        assert_eq!(sc.ttl, Duration::from_secs(2 * DAY));
    }

    #[test]
    fn bad_env_and_unknown_keys_are_errors() {
        let d = tempfile::tempdir().unwrap();
        let none = d.path().join("none.toml");
        let e = Config::load_from(&none, &env(&[("FLEETLY_SERVER_BIND", "nope")])).unwrap_err();
        assert!(format!("{e:#}").contains("FLEETLY_SERVER_BIND"));
        let f = write(d.path(), "c.toml", "[server]\nbogus = 1\n", 0o600);
        assert!(Config::load_from(&f, &env(&[])).is_err());
    }

    #[test]
    fn token_file_readable_by_others_is_refused() {
        let d = tempfile::tempdir().unwrap();
        for mode in [0o644, 0o640, 0o604] {
            let t = write(d.path(), "t", "flt_secret\n", mode);
            let e = read_token_file(&t).unwrap_err().to_string();
            assert!(
                e.contains("readable by other users") && e.contains("chmod 600"),
                "{e}"
            );
            assert!(!e.contains("flt_secret"));
        }
        let t = write(d.path(), "t", " flt_secret \n", 0o600);
        assert_eq!(read_token_file(&t).unwrap(), "flt_secret");
        let t = write(d.path(), "empty", "\n", 0o600);
        assert!(read_token_file(&t).is_err());
    }

    #[test]
    fn attachment_dirs_from_file_and_env() {
        let d = tempfile::tempdir().unwrap();
        let f = write(
            d.path(),
            "c.toml",
            "[bridge]\nattachment_dirs = [\"/a\", \"/b\"]\n",
            0o600,
        );
        let c = Config::load_from(&f, &env(&[])).unwrap();
        assert_eq!(c.bridge.attachment_dirs, [PathBuf::from("/a"), "/b".into()]);
        let c =
            Config::load_from(&f, &env(&[("FLEETLY_BRIDGE_ATTACHMENT_DIRS", "/x:/y")])).unwrap();
        assert_eq!(c.bridge.attachment_dirs, [PathBuf::from("/x"), "/y".into()]);
        assert!(Config::default().bridge.attachment_dirs.is_empty());
    }

    #[test]
    fn ca_file_from_file_and_env() {
        let d = tempfile::tempdir().unwrap();
        let f = write(
            d.path(),
            "c.toml",
            "[bridge]\nca_file = \"/ca.pem\"\n",
            0o600,
        );
        let c = Config::load_from(&f, &env(&[])).unwrap();
        assert_eq!(c.bridge.ca_file, Some(PathBuf::from("/ca.pem")));
        let c = Config::load_from(&f, &env(&[("FLEETLY_BRIDGE_CA_FILE", "/other.pem")])).unwrap();
        assert_eq!(c.bridge.ca_file, Some(PathBuf::from("/other.pem")));
        assert_eq!(Config::default().bridge.ca_file, None);
    }

    #[test]
    fn https_rule() {
        assert!(check_url("https://gw.example.com", false).is_ok());
        assert!(check_url("http://127.0.0.1:7878", false).is_ok());
        assert!(check_url("http://[::1]:7878", false).is_ok());
        assert!(check_url("http://localhost:7878", false).is_ok());
        assert!(check_url("http://mac.tail1234.ts.net", false).is_err());
        assert!(check_url("http://mac.tail1234.ts.net", true).is_ok());
        assert!(check_url("http://127.0.0.1.evil.com", false).is_err());
        assert!(check_url("ftp://x", true).is_err());
        assert!(check_url("not a url", true).is_err());
    }

    #[test]
    fn bridge_settings_token_precedence_and_url_rule() {
        let d = tempfile::tempdir().unwrap();
        let tf = write(d.path(), "token", "flt_file\n", 0o600);
        let mut c = Config::default();
        c.bridge.token_file = tf;
        assert!(c.bridge_settings(&env(&[])).is_err(), "no url");
        c.bridge.url = Some("http://10.0.0.5:7878".into());
        assert!(
            c.bridge_settings(&env(&[])).is_err(),
            "plain http to a non-loopback host"
        );
        c.bridge.allow_insecure_http = true;
        assert_eq!(c.bridge_settings(&env(&[])).unwrap().token, "flt_file");
        let s = c
            .bridge_settings(&env(&[("FLEETLY_TOKEN", "flt_env")]))
            .unwrap();
        assert_eq!(s.token, "flt_env", "env beats the token file");
        assert!(!format!("{s:?}").contains("flt_env"));
    }
}
