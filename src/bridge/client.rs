//! HTTP client for the gateway adapter API (`docs/api.md`, path prefix `/v1`).
//!
//! Shared by every bridge (Claude, Codex). This is the stable surface bridges build on:
//!
//! 1. `Client::new(url, installation_token)`; the installation token is used by
//!    [`Client::register`] only.
//! 2. `register` returns a [`Registration`]; `Registration::session()` gives the [`Session`],
//!    which carries the session token (bound to session id and generation). Every other
//!    call takes `&Session`. The session token lives in memory only; `Debug` redacts it.
//! 3. `heartbeat` keeps the session lease and the lease of its claimed attempts alive (there
//!    is no `renew`). `claim` long-polls and returns a [`Claim`]; `Claim::attempt()` is the
//!    [`Attempt`] (id plus secret verifier) every attempt call needs.
//! 4. `begin_dispatch` must return `repeated: false` before the harness is invoked, exactly
//!    once per attempt. `report` takes a stable `event_id` so a lost answer is retried safely.
//! 5. Errors are [`GatewayError`]: branch on `code`; follow `retryable` and `retry_after_ms`.
//!    `needs_register()` is true for `stale_generation` (register again).
//! 6. Every response is checked against the `Fleetly-Api-Version` header: a different major
//!    version fails with code `incompatible_api_version` (not retryable).
//!
//! Message text only travels in request bodies: it is never logged and never put in argv or
//! in an error string. Redirects are never followed (they would forward the bearer token).

use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::io::AsyncWriteExt;

/// Major version of the contract this client speaks (`Fleetly-Api-Version` is `<major>.<...>`).
pub const API_MAJOR: &str = "1";

#[derive(Debug, Clone, thiserror::Error)]
#[error("gateway error {code} (HTTP {status}): {message}")]
pub struct GatewayError {
    /// Stable code of docs/api.md section 6, or a client-side one: `unavailable` (network or
    /// timeout, status 0, retryable), `tls_error` (certificate or handshake failure, status 0), `bad_response`, `incompatible_api_version`, `io`.
    pub code: String,
    /// 0 when the request never got an HTTP answer.
    pub status: u16,
    pub retryable: bool,
    pub retry_after_ms: Option<u64>,
    /// Human text from the server; never contains message text or tokens.
    pub message: String,
}

impl GatewayError {
    pub fn local(code: &str, retryable: bool, message: &str) -> Self {
        Self {
            code: code.into(),
            status: 0,
            retryable,
            retry_after_ms: None,
            message: message.into(),
        }
    }

    /// The session's generation is gone (or it was closed): register again.
    pub fn needs_register(&self) -> bool {
        self.code == "stale_generation"
    }

    /// The attempt is no longer the current one: drop it, never invoke the harness for it.
    pub fn is_stale_claim(&self) -> bool {
        self.code == "stale_claim"
    }
}

/// Answer of `register`. `session_token` is a secret.
#[derive(Clone, Deserialize)]
pub struct Registration {
    pub session_id: String,
    pub generation: u64,
    pub session_token: String,
    /// `automatic` or `manual`, derived by the server from the declared capabilities.
    #[serde(default)]
    pub activation: String,
    #[serde(default)]
    pub lease_expires_at: u64,
    #[serde(default)]
    pub lease_ms: u64,
    #[serde(default)]
    pub heartbeat_ms: u64,
}

impl std::fmt::Debug for Registration {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Registration")
            .field("session_id", &self.session_id)
            .field("generation", &self.generation)
            .field("activation", &self.activation)
            .field("heartbeat_ms", &self.heartbeat_ms)
            .finish_non_exhaustive()
    }
}

impl Registration {
    pub fn session(&self) -> Session {
        Session {
            session_id: self.session_id.clone(),
            generation: self.generation,
            token: self.session_token.clone(),
        }
    }
}

/// A registered session and its credential. Never serialised, never logged.
#[derive(Clone)]
pub struct Session {
    pub session_id: String,
    pub generation: u64,
    token: String,
}

impl std::fmt::Debug for Session {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Session")
            .field("session_id", &self.session_id)
            .field("generation", &self.generation)
            .finish_non_exhaustive()
    }
}

/// One claim of one message: opaque id plus the secret verifier.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Attempt {
    pub attempt_id: String,
    pub verifier: String,
}

impl std::fmt::Debug for Attempt {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Attempt")
            .field("attempt_id", &self.attempt_id)
            .finish_non_exhaustive()
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct AttachmentRef {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub media_type: String,
    pub size: u64,
    pub sha256: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct ClaimedMessage {
    pub id: String,
    /// `task` or `reply`.
    pub kind: String,
    pub from_session_id: String,
    pub from_alias: String,
    #[serde(default)]
    pub in_reply_to: Option<String>,
    /// A reply that is the captured final text of a turn, not a deliberate answer.
    #[serde(default)]
    pub captured: bool,
    /// `queue` or `steer`.
    #[serde(default)]
    pub mode: String,
    #[serde(default)]
    pub depth: u32,
    pub text: String,
    /// A reply's `answered` or `declined`; `reason` comes with `declined`.
    #[serde(default)]
    pub status: Option<String>,
    #[serde(default)]
    pub reason: Option<String>,
    #[serde(default)]
    pub attachments: Vec<AttachmentRef>,
    #[serde(default)]
    pub accepted_at: u64,
    #[serde(default)]
    pub expires_at: u64,
}

#[derive(Clone, Deserialize)]
pub struct ClaimedAttempt {
    pub id: String,
    pub verifier: String,
    #[serde(default)]
    pub expires_at: u64,
}

impl std::fmt::Debug for ClaimedAttempt {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ClaimedAttempt")
            .field("id", &self.id)
            .finish_non_exhaustive()
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct Claim {
    pub message: ClaimedMessage,
    pub attempt: ClaimedAttempt,
}

impl ClaimedMessage {
    /// The refusal reason of a declined reply.
    pub fn declined(&self) -> Option<&str> {
        (self.status.as_deref() == Some("declined"))
            .then(|| self.reason.as_deref().unwrap_or("no reason given"))
    }
}

impl Claim {
    pub fn attempt(&self) -> Attempt {
        Attempt {
            attempt_id: self.attempt.id.clone(),
            verifier: self.attempt.verifier.clone(),
        }
    }
}

#[derive(Debug, Clone, Copy, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Activity {
    Idle,
    Busy,
    AwaitingApproval,
    Paused,
    Unknown,
}

/// `exclusive`: the bridge started a turn for this message alone. `shared`: it was inserted
/// into a running turn (never captured).
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Turn {
    Exclusive,
    Shared,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ExecState {
    Running,
    AwaitingApproval,
    Succeeded,
    Failed,
    Cancelled,
    Unknown,
}

/// The evidence of a `report` (docs/api.md section 7.8).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ReportKind {
    Delivered {
        turn: Turn,
    },
    Rejected {
        transient: bool,
        reason: String,
    },
    Unknown,
    Execution {
        state: ExecState,
    },
    /// Final text of an exclusive turn; `state` is `Succeeded` or `Failed`.
    Captured {
        text: String,
        state: ExecState,
    },
}

impl ReportKind {
    /// Stable label, handy to build deterministic event ids (`<label>-<attempt_id>`).
    pub fn label(&self) -> &'static str {
        match self {
            Self::Delivered { .. } => "delivered",
            Self::Rejected { .. } => "rejected",
            Self::Unknown => "unknown",
            Self::Execution { .. } => "execution",
            Self::Captured { .. } => "captured",
        }
    }

    fn fill(&self, body: &mut Value) {
        body["kind"] = json!(self.label());
        match self {
            Self::Delivered { turn } => body["turn"] = json!(turn),
            Self::Rejected { transient, reason } => {
                body["transient"] = json!(transient);
                body["reason"] = json!(reason);
            }
            Self::Unknown => {}
            Self::Execution { state } => body["state"] = json!(state),
            Self::Captured { text, state } => {
                body["text"] = json!(text);
                body["state"] = json!(state);
            }
        }
    }
}

/// Answer of `report`.
#[derive(Debug, Clone, Deserialize)]
pub struct ReportOutcome {
    pub delivery: String,
    #[serde(default)]
    pub execution: Option<String>,
    #[serde(default)]
    pub repeated: bool,
    /// Present for `captured`.
    #[serde(default)]
    pub reply_id: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct HeartbeatOutcome {
    pub lease_expires_at: u64,
    pub heartbeat_ms: u64,
}

/// Answer of `release` and `begin_dispatch`. After `begin_dispatch`, `repeated: true` means
/// the harness must NOT be invoked again.
#[derive(Debug, Clone, Deserialize)]
pub struct Transition {
    pub delivery: String,
    #[serde(default)]
    pub repeated: bool,
    #[serde(default)]
    pub dispatch_deadline: Option<u64>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Uploaded {
    pub attachment_id: String,
    pub name: String,
    #[serde(default)]
    pub media_type: String,
    pub size: u64,
    pub sha256: String,
    pub expires_at: u64,
}

#[derive(Debug, Clone)]
pub struct Client {
    http: reqwest::Client,
    url: String,
    /// Installation token: used by `register` only.
    token: String,
}

/// What went wrong before any HTTP answer, in words the agent and the logs can act on. The
/// error chain never contains the request (token or body), only the transport failure.
fn transport_error(e: &reqwest::Error) -> GatewayError {
    let mut chain = String::new();
    let mut src: Option<&dyn std::error::Error> = std::error::Error::source(e);
    while let Some(s) = src {
        if !chain.is_empty() {
            chain.push_str(": ");
        }
        chain.push_str(&s.to_string());
        src = s.source();
    }
    let lower = chain.to_lowercase();
    let (code, msg) = if e.is_timeout() {
        ("unavailable", "gateway request timed out".to_owned())
    } else if [
        "certificate",
        "tls",
        "handshake",
        "unknownissuer",
        "notvalidforname",
    ]
    .iter()
    .any(|k| lower.contains(k))
    {
        (
            "tls_error",
            format!(
                "TLS error talking to the gateway ({chain}); trust its certificate in the system store or set bridge.ca_file"
            ),
        )
    } else if e.is_connect() {
        (
            "unavailable",
            format!("cannot connect to the gateway ({chain})"),
        )
    } else {
        ("unavailable", format!("gateway unreachable ({chain})"))
    };
    tracing::warn!(code, "{msg}");
    GatewayError::local(code, true, &msg)
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// A file name that is safe to create inside a directory we choose.
fn safe_name(name: &str) -> String {
    let base = name.rsplit(['/', '\\']).next().unwrap_or("");
    let clean: String = base
        .chars()
        .map(|c| if c.is_control() { '_' } else { c })
        .collect();
    match clean.trim_matches('.') {
        "" => "attachment".into(),
        c => c.chars().take(200).collect(),
    }
}

impl Client {
    /// `url` and `token` come from `config::load_bridge` (already validated: https, or
    /// loopback / explicitly allowed http; token file mode checked).
    pub fn new(url: &str, installation_token: &str) -> Self {
        Self::with_ca_file(url, installation_token, None).unwrap_or_else(|_| Self {
            http: reqwest::Client::new(),
            url: url.trim_end_matches('/').to_owned(),
            token: installation_token.to_owned(),
        })
    }

    /// [`Client::new`] that also trusts the CA certificates (PEM) of `ca_file`
    /// (`bridge.ca_file`), in addition to the operating system trust store (reqwest's `rustls`
    /// feature verifies with `rustls-platform-verifier`: macOS keychain, Linux system store).
    pub fn with_ca_file(
        url: &str,
        installation_token: &str,
        ca_file: Option<&Path>,
    ) -> Result<Self, GatewayError> {
        let bad = |what: &str| {
            GatewayError::local("invalid_config", false, &format!("bridge.ca_file: {what}"))
        };
        let mut b = reqwest::Client::builder().redirect(reqwest::redirect::Policy::none());
        if let Some(p) = ca_file {
            let pem = std::fs::read(p).map_err(|e| bad(&format!("cannot read it ({e})")))?;
            let certs = reqwest::Certificate::from_pem_bundle(&pem)
                .map_err(|_| bad("not a PEM certificate file"))?;
            if certs.is_empty() {
                return Err(bad("no certificate in the file"));
            }
            for c in certs {
                b = b.add_root_certificate(c);
            }
        }
        Ok(Self {
            http: b.build().map_err(|_| bad("cannot build the TLS client"))?,
            url: url.trim_end_matches('/').to_owned(),
            token: installation_token.to_owned(),
        })
    }

    fn check_version(res: &reqwest::Response) -> Result<(), GatewayError> {
        let Some(v) = res
            .headers()
            .get("fleetly-api-version")
            .and_then(|v| v.to_str().ok())
        else {
            return Ok(());
        };
        if v.split('.').next() == Some(API_MAJOR) {
            Ok(())
        } else {
            Err(GatewayError::local(
                "incompatible_api_version",
                false,
                &format!("server speaks API {v}, this bridge speaks {API_MAJOR}.x"),
            ))
        }
    }

    async fn error_of(res: reqwest::Response) -> GatewayError {
        let status = res.status();
        let data: Value = res.json().await.unwrap_or(Value::Null);
        let err = &data["error"];
        GatewayError {
            code: err["code"].as_str().unwrap_or("unknown").to_owned(),
            status: status.as_u16(),
            retryable: err["retryable"]
                .as_bool()
                .unwrap_or(status.is_server_error()),
            retry_after_ms: err["retry_after_ms"].as_u64(),
            message: err["message"].as_str().unwrap_or("").to_owned(),
        }
    }

    async fn send(
        &self,
        req: reqwest::RequestBuilder,
        timeout: Duration,
    ) -> Result<reqwest::Response, GatewayError> {
        let res = req
            .timeout(timeout)
            .send()
            .await
            .map_err(|e| transport_error(&e))?;
        Self::check_version(&res)?;
        if res.status().is_success() {
            Ok(res)
        } else {
            Err(Self::error_of(res).await)
        }
    }

    /// POST `/v1/<path>` with `bearer`; `None` for an empty (204) answer.
    async fn post(
        &self,
        path: &str,
        bearer: &str,
        body: &impl Serialize,
        timeout: Duration,
    ) -> Result<Option<Value>, GatewayError> {
        let req = self
            .http
            .post(format!("{}/v1/{path}", self.url))
            .bearer_auth(bearer)
            .json(body);
        let res = self.send(req, timeout).await?;
        if res.status().as_u16() == 204 {
            return Ok(None);
        }
        res.json()
            .await
            .map(Some)
            .map_err(|_| GatewayError::local("bad_response", false, "answer is not JSON"))
    }

    async fn typed<T: for<'de> Deserialize<'de>>(
        &self,
        path: &str,
        bearer: &str,
        body: &impl Serialize,
    ) -> Result<T, GatewayError> {
        let v = self
            .post(path, bearer, body, Duration::from_secs(15))
            .await?;
        serde_json::from_value(v.unwrap_or(Value::Null))
            .map_err(|_| GatewayError::local("bad_response", false, "unexpected answer shape"))
    }

    /// Register (or rebind, docs/api.md section 4.2) a session with the installation token.
    /// `session_lease_held` is retryable after `retry_after_ms`.
    pub async fn register(
        &self,
        harness: &str,
        machine: &str,
        alias: &str,
        external_id: &str,
        capabilities: &[&str],
    ) -> Result<Registration, GatewayError> {
        self.typed(
            "register",
            &self.token,
            &json!({"harness": harness, "machine": machine, "alias": alias,
                    "external_id": external_id, "capabilities": capabilities}),
        )
        .await
    }

    /// Keep-alive every `heartbeat_ms`; also renews the claim lease and updates alias and activity.
    pub async fn heartbeat(
        &self,
        s: &Session,
        alias: &str,
        activity: Activity,
    ) -> Result<HeartbeatOutcome, GatewayError> {
        self.typed(
            "heartbeat",
            &s.token,
            &json!({"alias": alias, "activity": activity}),
        )
        .await
    }

    /// End the session. A repeated close fails with `stale_generation`, which callers ignore.
    pub async fn close(&self, s: &Session) -> Result<(), GatewayError> {
        self.post("close", &s.token, &json!({}), Duration::from_secs(5))
            .await?;
        Ok(())
    }

    /// Long poll (`wait` up to 30 s): `None` when it expires without work. `activity`
    /// updates the session like a heartbeat.
    pub async fn claim(
        &self,
        s: &Session,
        wait: Duration,
        activity: Activity,
    ) -> Result<Option<Claim>, GatewayError> {
        let body = json!({"wait_ms": wait.as_millis() as u64, "activity": activity});
        self.post("claim", &s.token, &body, wait + Duration::from_secs(10))
            .await?
            .map(|v| {
                serde_json::from_value(v).map_err(|_| {
                    GatewayError::local("bad_response", false, "unexpected claim shape")
                })
            })
            .transpose()
    }

    fn attempt_body(a: &Attempt) -> Value {
        json!({"attempt_id": a.attempt_id, "verifier": a.verifier})
    }

    /// `claimed -> pending` with a short machine label (max 64 chars).
    pub async fn release(
        &self,
        s: &Session,
        a: &Attempt,
        reason: &str,
    ) -> Result<Transition, GatewayError> {
        let mut body = Self::attempt_body(a);
        body["reason"] = json!(reason);
        self.typed("release", &s.token, &body).await
    }

    /// `claimed -> dispatching`. Invoke the harness only if `repeated` is false.
    pub async fn begin_dispatch(
        &self,
        s: &Session,
        a: &Attempt,
    ) -> Result<Transition, GatewayError> {
        self.typed("begin_dispatch", &s.token, &Self::attempt_body(a))
            .await
    }

    /// Record evidence. `event_id` (1 to 128 chars) is unique per attempt and event: repeat the
    /// same id after a lost answer. Accepted from a superseded generation of the same attempt.
    pub async fn report(
        &self,
        s: &Session,
        a: &Attempt,
        event_id: &str,
        kind: &ReportKind,
    ) -> Result<ReportOutcome, GatewayError> {
        let mut body = Self::attempt_body(a);
        body["event_id"] = json!(event_id);
        kind.fill(&mut body);
        self.typed("report", &s.token, &body).await
    }

    /// Forward an agent tool (`send_message`, `reply_message`, `list_sessions`,
    /// `message_status`, `receive_messages`, `ack_message`) to `POST /v1/tools/<name>`.
    /// `args` is the JSON object of docs/api.md section 12 plus the hidden fields the bridge
    /// owns (`parent_id`, `attachment_ids`, `idempotency_key`). The server derives the sender
    /// from the session token.
    pub async fn tool(&self, name: &str, s: &Session, args: &Value) -> Result<Value, GatewayError> {
        Ok(self
            .post(
                &format!("tools/{name}"),
                &s.token,
                args,
                Duration::from_secs(30),
            )
            .await?
            .unwrap_or(Value::Null))
    }

    /// Upload bytes as a staged attachment of this session (docs/api.md section 10.1).
    pub async fn upload(
        &self,
        s: &Session,
        name: &str,
        media_type: &str,
        data: Vec<u8>,
    ) -> Result<Uploaded, GatewayError> {
        let mut url = reqwest::Url::parse(&format!("{}/v1/attachments", self.url))
            .map_err(|_| GatewayError::local("invalid_request", false, "bad gateway url"))?;
        url.query_pairs_mut().append_pair("name", name);
        let req = self
            .http
            .post(url)
            .bearer_auth(&s.token)
            .header("content-type", media_type)
            .body(data);
        let res = self.send(req, Duration::from_secs(300)).await?;
        res.json()
            .await
            .map_err(|_| GatewayError::local("bad_response", false, "unexpected upload answer"))
    }

    /// Read a local file and upload it (the file name is the attachment name). The file must be
    /// allowed by [`vet_attachment`]; it is checked again on the open handle, so a swap after
    /// the check is refused and a growing file cannot exceed the limit.
    pub async fn upload_file(
        &self,
        s: &Session,
        path: &Path,
        roots: &[PathBuf],
    ) -> Result<Uploaded, GatewayError> {
        use tokio::io::AsyncReadExt;
        let io = |_| GatewayError::local("io", false, "cannot read the attachment file");
        let (real, _, id) = vet_attachment(path, roots)?;
        let file = open_vetted(&real, id).await?;
        let mut data = Vec::new();
        file.take(MAX_ATTACHMENT_BYTES + 1)
            .read_to_end(&mut data)
            .await
            .map_err(io)?;
        if data.len() as u64 > MAX_ATTACHMENT_BYTES {
            return Err(refuse("the attachment is larger than 25 MB"));
        }
        let name = real
            .file_name()
            .map_or_else(|| "attachment".into(), |n| n.to_string_lossy().into_owned());
        self.upload(s, &name, "application/octet-stream", data)
            .await
    }

    /// Download an attachment of a claimed message into `<dir>/<attachment id>/<name>` (0600
    /// file, 0700 directory), checking the size and `sha256` of the claim. On any mismatch the
    /// partial file is removed. Returns the local path.
    pub async fn download(
        &self,
        s: &Session,
        a: &AttachmentRef,
        dir: &Path,
    ) -> Result<PathBuf, GatewayError> {
        let io = |_| GatewayError::local("io", false, "cannot write the attachment file");
        let sub = dir.join(safe_name(&a.id));
        make_private_dir(&sub).map_err(io)?;
        let path = sub.join(safe_name(&a.name));
        let req = self
            .http
            .get(format!("{}/v1/attachments/{}", self.url, a.id))
            .bearer_auth(&s.token);
        let mut res = self.send(req, Duration::from_secs(300)).await?;
        let mut file = open_private(&path).await.map_err(io)?;
        let (mut hasher, mut size) = (Sha256::new(), 0u64);
        let outcome = loop {
            match res.chunk().await {
                Ok(Some(chunk)) => {
                    size += chunk.len() as u64;
                    if size > a.size {
                        break Err("attachment is larger than announced");
                    }
                    hasher.update(&chunk);
                    if file.write_all(&chunk).await.is_err() {
                        break Err("cannot write the attachment file");
                    }
                }
                Ok(None) => break Ok(()),
                Err(_) => break Err("download interrupted"),
            }
        };
        let verdict = outcome.and_then(|()| {
            if size != a.size || !hex(&hasher.finalize()).eq_ignore_ascii_case(&a.sha256) {
                Err("attachment does not match its size and sha256")
            } else {
                Ok(())
            }
        });
        let _ = file.flush().await;
        drop(file);
        match verdict {
            Ok(()) => Ok(path),
            Err(m) => {
                let _ = tokio::fs::remove_file(&path).await;
                Err(GatewayError::local("bad_response", false, m))
            }
        }
    }
}

/// Per-file and per-message limits of docs/api.md (the server enforces them too).
pub const MAX_ATTACHMENT_BYTES: u64 = 25 * 1024 * 1024;
pub const MAX_ATTACHMENTS_TOTAL_BYTES: u64 = 100 * 1024 * 1024;

fn refuse(why: &str) -> GatewayError {
    GatewayError::local(
        "attachment_not_allowed",
        false,
        &format!(
            "{why}; only regular files under the session's working directory or bridge.attachment_dirs can be attached"
        ),
    )
}

/// Open a vetted file without ever blocking (a FIFO swapped in after the check would block a
/// plain open forever) and check the inode type, identity and size on the open handle.
async fn open_vetted(real: &Path, id: (u64, u64)) -> Result<tokio::fs::File, GatewayError> {
    use std::os::unix::fs::MetadataExt;
    let io = |_| GatewayError::local("io", false, "cannot read the attachment file");
    let file = tokio::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW)
        .open(real)
        .await
        .map_err(io)?;
    let m = file.metadata().await.map_err(io)?;
    if (m.dev(), m.ino()) != id || !m.is_file() {
        return Err(refuse("the attachment changed while it was being read"));
    }
    if m.len() > MAX_ATTACHMENT_BYTES {
        return Err(refuse("the attachment is larger than 25 MB"));
    }
    Ok(file)
}

/// The folders a model may attach from: the session's working directory (always first: relative
/// paths resolve against it, never against this process' cwd) plus the configured extra ones,
/// symlinks resolved. A folder that cannot be resolved, or that is `$HOME`, `/` or any other
/// ancestor of `$HOME` (it would contain `~/.ssh`), is not a root. If the session's own
/// directory is not usable, a placeholder that exists nowhere takes its place at index 0, so
/// relative paths fail instead of resolving against another folder.
pub fn attachment_roots(cwd: &Path, extra: &[PathBuf]) -> Vec<PathBuf> {
    let home = std::env::home_dir().and_then(|h| std::fs::canonicalize(h).ok());
    attachment_roots_for(cwd, extra, home.as_deref())
}

fn attachment_roots_for(cwd: &Path, extra: &[PathBuf], home: Option<&Path>) -> Vec<PathBuf> {
    let usable = |p: &Path| {
        std::fs::canonicalize(p)
            .ok()
            .filter(|r| home.is_none_or(|h| !h.starts_with(r)))
    };
    let first = usable(cwd).unwrap_or_else(|| PathBuf::from("/nonexistent/fleetly-no-session-cwd"));
    std::iter::once(first)
        .chain(extra.iter().filter_map(|p| usable(p)))
        .collect()
}

/// Resolve symlinks and require the final path inside a root, a regular file (no device, fifo or
/// socket) and a size within the limit, from metadata and before reading anything.
/// Returns the real path, its size and its (device, inode).
pub fn vet_attachment(
    path: &Path,
    roots: &[PathBuf],
) -> Result<(PathBuf, u64, (u64, u64)), GatewayError> {
    use std::os::unix::fs::MetadataExt;
    let full = match (path.is_relative(), roots.first()) {
        (true, Some(cwd)) => cwd.join(path),
        (true, None) => return Err(refuse("there is no allowed folder")),
        (false, _) => path.to_owned(),
    };
    let real = std::fs::canonicalize(full).map_err(|_| refuse("the attachment does not exist"))?;
    if !roots.iter().any(|r| real.starts_with(r)) {
        return Err(refuse("the attachment is outside the allowed folders"));
    }
    let m = std::fs::metadata(&real).map_err(|_| refuse("the attachment is not readable"))?;
    if !m.is_file() {
        return Err(refuse("the attachment is not a regular file"));
    }
    if m.len() > MAX_ATTACHMENT_BYTES {
        return Err(refuse("the attachment is larger than 25 MB"));
    }
    Ok((real, m.len(), (m.dev(), m.ino())))
}

/// Vet every path of one message and its total size (100 MB).
pub fn vet_attachments(paths: &[String], roots: &[PathBuf]) -> Result<(), GatewayError> {
    let mut total = 0u64;
    for p in paths {
        total += vet_attachment(Path::new(p), roots)?.1;
    }
    if total > MAX_ATTACHMENTS_TOTAL_BYTES {
        return Err(refuse("the attachments add up to more than 100 MB"));
    }
    Ok(())
}

fn make_private_dir(p: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::DirBuilderExt;
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(p)
}

async fn open_private(p: &Path) -> std::io::Result<tokio::fs::File> {
    tokio::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(p)
        .await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn attachments_are_confined_to_the_allowed_folders() {
        use std::os::unix::fs::symlink;
        let d = tempfile::tempdir().unwrap();
        let (work, extra, secret) = (
            d.path().join("work"),
            d.path().join("extra"),
            d.path().join("ssh"),
        );
        for p in [&work, &extra, &secret] {
            std::fs::create_dir(p).unwrap();
        }
        std::fs::write(work.join("ok.txt"), "hi").unwrap();
        std::fs::write(extra.join("e.txt"), "hi").unwrap();
        std::fs::write(secret.join("id_rsa"), "KEY").unwrap();
        symlink(secret.join("id_rsa"), work.join("link")).unwrap();
        symlink(&secret, work.join("dirlink")).unwrap();
        let roots = attachment_roots(&work, std::slice::from_ref(&extra));
        let ok = |p: PathBuf| vet_attachment(&p, &roots);
        assert!(ok(work.join("ok.txt")).is_ok());
        assert!(ok(extra.join("e.txt")).is_ok(), "configured extra folder");
        assert!(
            ok(work.join("../work/ok.txt")).is_ok(),
            "dots resolve inside"
        );
        for bad in [
            secret.join("id_rsa"),
            work.join("link"),
            work.join("dirlink/id_rsa"),
            work.join("../ssh/id_rsa"),
            "/dev/zero".into(),
            work.join("missing"),
        ] {
            let e = ok(bad.clone()).unwrap_err();
            assert_eq!(e.code, "attachment_not_allowed", "{bad:?}");
            assert!(!e.retryable);
        }
    }

    #[test]
    fn relative_paths_resolve_against_the_session_cwd_and_home_is_never_a_root() {
        let d = tempfile::tempdir().unwrap();
        let home = std::fs::canonicalize(d.path()).unwrap().join("home");
        let proj = home.join("proj");
        std::fs::create_dir_all(home.join(".ssh")).unwrap();
        std::fs::create_dir_all(&proj).unwrap();
        std::fs::write(proj.join("a.txt"), "x").unwrap();
        std::fs::write(home.join(".ssh/id"), "KEY").unwrap();
        let roots = attachment_roots_for(&proj, &[], Some(&home));
        // The bridge process cwd (the crate dir) is not the base: `Cargo.toml` is not in `proj`.
        assert!(vet_attachment(Path::new("a.txt"), &roots).is_ok());
        assert!(vet_attachment(Path::new("Cargo.toml"), &roots).is_err());
        assert!(vet_attachment(Path::new("../.ssh/id"), &roots).is_err());
        // $HOME, an ancestor of it and `/` are refused, as the session cwd and as an extra.
        for bad in [home.clone(), home.parent().unwrap().to_owned(), "/".into()] {
            let r = attachment_roots_for(&bad, &[], Some(&home));
            assert!(
                vet_attachment(&home.join(".ssh/id"), &r).is_err(),
                "{bad:?}"
            );
            assert!(vet_attachment(Path::new("a.txt"), &r).is_err(), "{bad:?}");
            assert_eq!(
                attachment_roots_for(&proj, std::slice::from_ref(&bad), Some(&home)),
                std::slice::from_ref(&proj),
                "{bad:?}"
            );
        }
        assert!(vet_attachment(Path::new("a.txt"), &[]).is_err());
    }

    #[tokio::test]
    async fn a_fifo_swapped_in_after_the_check_does_not_block() {
        use std::os::unix::fs::MetadataExt;
        let d = tempfile::tempdir().unwrap();
        let fifo = d.path().join("fifo");
        assert!(
            std::process::Command::new("mkfifo")
                .arg(&fifo)
                .status()
                .unwrap()
                .success()
        );
        let m = std::fs::metadata(&fifo).unwrap();
        let r = tokio::time::timeout(
            Duration::from_secs(5),
            open_vetted(&fifo, (m.dev(), m.ino())),
        )
        .await
        .expect("the open must not block on a FIFO");
        assert!(r.is_err());
    }

    #[test]
    fn special_files_and_oversize_are_refused_before_reading() {
        let d = tempfile::tempdir().unwrap();
        let roots = attachment_roots(d.path(), &[]);
        let fifo = d.path().join("fifo");
        assert!(
            std::process::Command::new("mkfifo")
                .arg(&fifo)
                .status()
                .unwrap()
                .success()
        );
        let e = vet_attachment(&fifo, &roots).unwrap_err();
        assert!(e.message.contains("regular file"), "{e}");
        // A device inside an allowed root is refused too (`/dev` itself as the root).
        let dev_roots = attachment_roots(Path::new("/dev"), &[]);
        let e = vet_attachment(Path::new("/dev/zero"), &dev_roots).unwrap_err();
        assert!(e.message.contains("regular file"), "{e}");
        let big = d.path().join("big");
        std::fs::File::create(&big)
            .unwrap()
            .set_len(MAX_ATTACHMENT_BYTES + 1)
            .unwrap();
        let e = vet_attachment(&big, &roots).unwrap_err();
        assert!(e.message.contains("25 MB"), "{e}");
        // Four 25 MB files are fine one by one and too much together.
        let mut paths = vec![];
        for i in 0..5 {
            let p = d.path().join(format!("f{i}"));
            std::fs::File::create(&p)
                .unwrap()
                .set_len(MAX_ATTACHMENT_BYTES)
                .unwrap();
            paths.push(p.to_string_lossy().into_owned());
        }
        assert!(vet_attachments(&paths[..4], &roots).is_ok());
        let e = vet_attachments(&paths, &roots).unwrap_err();
        assert!(e.message.contains("100 MB"), "{e}");
    }

    #[test]
    fn safe_name_cannot_escape_the_directory() {
        assert_eq!(safe_name("../../etc/passwd"), "passwd");
        assert_eq!(safe_name(".."), "attachment");
        assert_eq!(safe_name(""), "attachment");
        assert_eq!(safe_name("a\\b\\c.txt"), "c.txt");
        assert_eq!(safe_name("ok.patch"), "ok.patch");
    }

    #[test]
    fn report_bodies_carry_exactly_their_fields() {
        let mut b = json!({});
        ReportKind::Delivered {
            turn: Turn::Exclusive,
        }
        .fill(&mut b);
        assert_eq!(b, json!({"kind": "delivered", "turn": "exclusive"}));
        let mut b = json!({});
        ReportKind::Execution {
            state: ExecState::AwaitingApproval,
        }
        .fill(&mut b);
        assert_eq!(
            b,
            json!({"kind": "execution", "state": "awaiting_approval"})
        );
        let mut b = json!({});
        ReportKind::Unknown.fill(&mut b);
        assert_eq!(b, json!({"kind": "unknown"}));
    }

    #[test]
    fn secrets_are_redacted_in_debug() {
        let s = Session {
            session_id: "s".into(),
            generation: 1,
            token: "fls_secret".into(),
        };
        let a = Attempt {
            attempt_id: "a".into(),
            verifier: "flv_secret".into(),
        };
        let t = format!("{s:?} {a:?}");
        assert!(!t.contains("secret"), "{t}");
    }
}
