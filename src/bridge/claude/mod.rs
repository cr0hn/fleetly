//! Claude Code bridge: `fleetly bridge claude`.
//!
//! Runs as an MCP stdio server that Claude spawns once per session (user-scope
//! `claude mcp add`), so its parent pid is the Claude process. It registers that session with
//! the gateway (external id = the Claude session id, so a resumed session keeps its identity),
//! claims tasks, writes them to the session's inbox socket and reports evidence back. Each task
//! is written at most once: the bridge never relaunches anything, so Esc stops a task for good.
//!
//! Delivery evidence (docs/api.md section 7.9): before writing, `sessions/<pid>.json` must still
//! hold the registered session id (PID reuse guard); after writing, the session leaving `idle`
//! is the evidence, otherwise the task is reported `unknown` and never resent.
//!
//! At start a compatibility self-check (no model call) validates the session file and the
//! socket. If it fails the session registers as a manual mailbox with the reason and the bridge
//! never writes to the socket.

pub mod inbox;
mod mcp;

use std::path::PathBuf;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use anyhow::Context;
use serde_json::{Value, json};
use tokio::time::sleep;

use super::client::{
    Activity, Attempt, Claim, Client, ExecState, GatewayError, ReportKind, Session, Turn,
    attachment_roots, vet_attachments,
};
use super::outbox;
use crate::config::BridgeSettings;
use inbox::SessionInfo;

const POLL: Duration = Duration::from_millis(50);
/// Message body lifetime on the gateway; an outbox entry is dropped as expired after it.
const OUTBOX_TTL_MS: u64 = 7 * 24 * 3600 * 1000;

fn env_ms(name: &str, default: u64) -> Duration {
    Duration::from_millis(
        std::env::var(name)
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(default),
    )
}

struct Registered {
    session: Session,
    external_id: String,
}

/// The fleetly message whose turn is open in this session (task or reply).
struct Open {
    message_id: String,
    attempt: Attempt,
    session: Session,
    replied: bool,
}

/// The compatibility self-check failed: the session is a manual mailbox for this reason.
struct Manual {
    reason: String,
    external_id: String,
    alias: String,
}

/// One `send_message` call as the model made it.
pub struct SendReq {
    pub to_session_id: String,
    pub text: String,
    pub mode: Option<String>,
    pub idempotency_key: Option<String>,
    pub attachments: Vec<String>,
}

/// One `fleetly_reply` call as the model made it.
pub struct ReplyReq {
    pub task_id: String,
    pub text: Option<String>,
    pub status: Option<String>,
    pub reason: Option<String>,
    pub attachments: Vec<String>,
}

pub struct Bridge {
    client: Client,
    machine: String,
    dir: PathBuf,
    pid: u32,
    heartbeat: Duration,
    claim_wait: Duration,
    evidence_wait: Duration,
    manual: Option<Manual>,
    reg: tokio::sync::Mutex<Option<Registered>>,
    /// Why the last registration failed (TLS, connection, token...), shown instead of a vague
    /// "not registered".
    register_error: Mutex<Option<GatewayError>>,
    open: Mutex<Option<Open>>,
    /// Set when a task was stopped by the user; cleared when the user starts a turn.
    paused: AtomicBool,
    outbox: outbox::Outbox,
    /// Delivery reports that the gateway could not take yet (same store as the outbox).
    reports: outbox::Outbox,
    /// Every session id this process has had: `/clear` changes it, and sends queued under an
    /// older one must still be retried.
    known: Mutex<Vec<String>>,
    attach_dir: PathBuf,
    extra_dirs: Vec<PathBuf>,
}

impl Bridge {
    fn new(cfg: &BridgeSettings, dir: PathBuf, pid: u32, state: PathBuf) -> Self {
        let machine = gethostname::gethostname().to_string_lossy().into_owned();
        // Compatibility self-check: a few seconds for Claude to write its session file.
        let wait = env_ms("FLEETLY_COMPAT_WAIT_MS", 3_000);
        let started = Instant::now();
        let check = loop {
            match inbox::self_check(&dir, pid) {
                Ok(i) => break Ok(i),
                Err(e) if started.elapsed() >= wait => break Err(e),
                Err(_) => std::thread::sleep(Duration::from_millis(100)),
            }
        };
        let manual = check.err().map(|reason| {
            eprintln!("fleetly: manual mailbox, no automatic delivery: {reason}");
            let info = inbox::read_session(&dir, pid);
            let cwd = std::env::current_dir()
                .map(|p| p.to_string_lossy().into_owned())
                .unwrap_or_default();
            let fallback = SessionInfo {
                session_id: String::new(),
                cwd,
                name: None,
                status: None,
                socket: None,
            };
            Manual {
                reason,
                external_id: info
                    .as_ref()
                    .map_or_else(|| format!("claude-pid-{pid}"), |i| i.session_id.clone()),
                alias: info.as_ref().unwrap_or(&fallback).alias(&machine),
            }
        });
        let base = env_ms("FLEETLY_OUTBOX_BASE_MS", 1_000).as_millis() as u64;
        let outbox = outbox::Outbox::new(&state, base);
        let reports = outbox::Outbox::named(&state, "reports", base);
        for o in [&outbox, &reports] {
            o.purge_old(OUTBOX_TTL_MS + 24 * 3600 * 1000);
        }
        let attach_dir = state.join("attachments").join(pid.to_string());
        let _ = std::fs::remove_dir_all(&attach_dir); // leftovers of a dead process with this pid
        Self {
            client: Client::with_ca_file(&cfg.url, &cfg.token, cfg.ca_file.as_deref())
                .unwrap_or_else(|e| {
                    eprintln!("fleetly: {e}");
                    Client::new(&cfg.url, &cfg.token)
                }),
            machine,
            dir,
            pid,
            heartbeat: env_ms("FLEETLY_HEARTBEAT_MS", 10_000),
            claim_wait: env_ms("FLEETLY_CLAIM_WAIT_MS", 20_000),
            evidence_wait: env_ms("FLEETLY_EVIDENCE_WAIT_MS", 10_000),
            manual,
            reg: tokio::sync::Mutex::new(None),
            register_error: Mutex::new(None),
            open: Mutex::new(None),
            paused: AtomicBool::new(false),
            outbox,
            reports,
            known: Mutex::new(Vec::new()),
            attach_dir,
            extra_dirs: cfg.attachment_dirs.clone(),
        }
    }

    fn info(&self) -> Option<SessionInfo> {
        inbox::read_session(&self.dir, self.pid)
    }

    /// External id and alias of this session: live from Claude's file (it changes with `/clear`
    /// and `/rename`), fixed for a manual mailbox.
    fn identity(&self) -> Option<(String, String)> {
        if let Some(m) = &self.manual {
            return Some((m.external_id.clone(), m.alias.clone()));
        }
        self.info()
            .map(|i| (i.session_id.clone(), i.alias(&self.machine)))
    }

    fn activity(&self) -> Activity {
        if self.paused.load(Ordering::Relaxed) {
            Activity::Paused
        } else {
            match self.info() {
                Some(i) if i.is_idle() => Activity::Idle,
                Some(_) => Activity::Busy,
                None => Activity::Unknown,
            }
        }
    }

    /// The registered session, registering (or re-validating identity) first. A changed Claude
    /// session id (`/clear`, resume) closes the old session and registers the new one; `stale`
    /// forces it when the gateway rejected that generation.
    async fn ensure(&self, stale: Option<&Session>) -> Option<Session> {
        let (external_id, alias) = self.identity()?;
        let mut reg = self.reg.lock().await;
        if let Some(r) = reg.as_ref() {
            let same = r.external_id == external_id;
            let rejected = stale.is_some_and(|s| s.generation == r.session.generation);
            if same && !rejected {
                return Some(r.session.clone());
            }
            if !same {
                let _ = self.client.close(&r.session).await;
            }
            *reg = None;
        }
        let caps: &[&str] = if self.manual.is_some() {
            &[]
        } else {
            &["wake_idle"]
        };
        let res = match self
            .client
            .register("claude", &self.machine, &alias, &external_id, caps)
            .await
        {
            Ok(r) => r,
            Err(e) => {
                let mut last = self.register_error.lock().expect("register_error lock");
                if last
                    .as_ref()
                    .is_none_or(|p| p.message != e.message || p.code != e.code)
                {
                    eprintln!("fleetly: cannot register with the gateway: {e}");
                }
                *last = Some(e);
                return None;
            }
        };
        *self.register_error.lock().expect("register_error lock") = None;
        let session = res.session();
        *reg = Some(Registered {
            session: session.clone(),
            external_id,
        });
        Some(session)
    }

    async fn heartbeat_loop(&self) {
        loop {
            if let Some((_, alias)) = self.identity()
                && let Some(s) = self.ensure(None).await
                && let Err(e) = self.client.heartbeat(&s, &alias, self.activity()).await
                && e.needs_register()
            {
                self.ensure(Some(&s)).await;
            }
            sleep(self.heartbeat).await;
        }
    }

    async fn claim_loop(&self) {
        let mut fails = 0u32;
        loop {
            let Some(info) = self.info() else {
                sleep(Duration::from_secs(1)).await;
                continue;
            };
            if self.paused.load(Ordering::Relaxed) {
                if !info.is_idle() {
                    self.paused.store(false, Ordering::Relaxed);
                }
                sleep(POLL).await;
                continue;
            }
            let Some(s) = self.ensure(None).await else {
                backoff(&mut fails).await;
                continue;
            };
            match self
                .client
                .claim(&s, self.claim_wait, self.activity())
                .await
            {
                Ok(Some(claim)) => {
                    fails = 0;
                    self.dispatch(&s, claim).await;
                }
                Ok(None) => fails = 0,
                Err(e) => {
                    if e.needs_register() {
                        self.ensure(Some(&s)).await;
                    }
                    backoff(&mut fails).await;
                }
            }
        }
    }

    /// Report with a stable event id (idempotent on the gateway). If the gateway cannot take it
    /// now it goes to the durable report queue and is retried with backoff until accepted,
    /// refused for good or expired, even across a bridge restart. Reports of one session go in
    /// order: nothing jumps ahead of an older queued one.
    async fn report(&self, s: &Session, a: &Attempt, kind: &ReportKind) {
        let event_id = match kind {
            ReportKind::Execution { state } => format!("execution-{state:?}-{}", a.attempt_id),
            k => format!("{}-{}", k.label(), a.attempt_id),
        };
        let backlog = self
            .reports
            .list(&s.session_id)
            .await
            .iter()
            .any(|e| e.state == outbox::State::Queued);
        let mut error = None;
        if !backlog {
            match self.client.report(s, a, &event_id, kind).await {
                Ok(_) => return,
                Err(e) if !e.retryable => return,
                Err(e) => error = Some(e),
            }
        }
        let now = outbox::now_ms();
        let retry_after = error.as_ref().and_then(|e| e.retry_after_ms);
        let entry = outbox::Entry {
            idempotency_key: event_id,
            to_session_id: s.session_id.clone(),
            text: String::new(),
            mode: String::new(),
            parent_id: None,
            attachments: vec![],
            created_ms: now,
            expires_ms: now + OUTBOX_TTL_MS,
            attempts: 1,
            next_at_ms: now + outbox::backoff_ms(self.reports.base_ms(), 1, retry_after),
            state: outbox::State::Queued,
            message_id: None,
            error: error.map(|e| e.code),
            finished_ms: None,
            payload: Some(json!({"attempt": a, "kind": kind})),
        };
        let _ = self.reports.add(&s.session_id, entry).await;
    }

    /// One queued report, with the session the gateway knows now.
    async fn send_report(&self, s: &Session, e: outbox::Entry) -> Result<Value, GatewayError> {
        let bad = |_| GatewayError::local("bad_entry", false, "unreadable queued report");
        let p = e.payload.unwrap_or_default();
        let a: Attempt = serde_json::from_value(p["attempt"].clone()).map_err(bad)?;
        let k: ReportKind = serde_json::from_value(p["kind"].clone()).map_err(bad)?;
        self.client
            .report(s, &a, &e.idempotency_key, &k)
            .await
            .map(|_| Value::Null)
    }

    fn clear_attachments(&self, message_id: &str) {
        let _ = std::fs::remove_dir_all(self.attach_dir.join(message_id));
    }

    /// Wait until the turn ends (idle again) or the session is gone. `true` when it ended.
    async fn wait_turn_end(&self, external_id: &str) -> bool {
        loop {
            match self.info() {
                Some(i) if i.session_id == external_id => {
                    if i.is_idle() {
                        return true;
                    }
                }
                _ => return false,
            }
            sleep(POLL).await;
        }
    }

    async fn dispatch(&self, s: &Session, claim: Claim) {
        let attempt = claim.attempt();
        let msg = claim.message;
        let is_task = msg.kind == "task";
        let Some(external_id) = self
            .reg
            .lock()
            .await
            .as_ref()
            .map(|r| r.external_id.clone())
        else {
            return;
        };

        // Wait for an idle prompt; the heartbeat loop keeps the claim alive. Give up if the session changed.
        let info = loop {
            match self.info() {
                Some(i) if i.session_id == external_id => {
                    if i.is_idle() {
                        break i;
                    }
                }
                _ => {
                    let _ = self.client.release(s, &attempt, "session_changed").await;
                    return;
                }
            }
            sleep(POLL).await;
        };
        let Some(socket) = info.socket else {
            let _ = self.client.release(s, &attempt, "no_inbox_socket").await;
            return;
        };

        // Attachments are fetched before the dispatch starts and handed over as local paths.
        let mut paths = Vec::new();
        let mut failed = None;
        for a in &msg.attachments {
            match self
                .client
                .download(s, a, &self.attach_dir.join(&msg.id))
                .await
            {
                Ok(p) => paths.push(p),
                Err(e) => {
                    failed = Some(e);
                    break;
                }
            }
        }

        // The gateway must record `dispatching` before the harness is invoked, exactly once.
        match self.client.begin_dispatch(s, &attempt).await {
            Ok(t) if !t.repeated => {}
            Ok(_) => {
                self.report(s, &attempt, &ReportKind::Unknown).await;
                self.clear_attachments(&msg.id);
                return;
            }
            Err(_) => {
                self.clear_attachments(&msg.id);
                return;
            }
        }
        if let Some(e) = failed {
            let k = ReportKind::Rejected {
                transient: e.retryable,
                reason: format!("attachment_{}", e.code),
            };
            self.report(s, &attempt, &k).await;
            self.clear_attachments(&msg.id);
            return;
        }

        // PID reuse guard: the file of this pid must still hold the registered session id, and
        // the session must still be idle. Nothing was written: an unambiguous, transient refusal.
        let still = self.info().filter(|i| i.registered_idle(&external_id));
        let Some(still) = still else {
            let k = ReportKind::Rejected {
                transient: true,
                reason: "session_changed".into(),
            };
            self.report(s, &attempt, &k).await;
            self.clear_attachments(&msg.id);
            return;
        };
        let socket = still.socket.unwrap_or(socket);

        let mut body = if is_task {
            inbox::framed(&msg.from_alias, &msg.id, &msg.text)
        } else {
            inbox::framed_reply(
                &msg.from_alias,
                &msg.id,
                msg.in_reply_to.as_deref().unwrap_or("?"),
                msg.captured,
                msg.declined(),
                &msg.text,
            )
        };
        if !paths.is_empty() {
            body.push_str("\n\nAttached files (local paths):");
            for p in &paths {
                body.push_str(&format!("\n- {}", p.display()));
            }
        }
        let offset = inbox::transcript_len(&self.dir, &external_id);
        *self.open.lock().expect("open lock") = Some(Open {
            message_id: msg.id.clone(),
            attempt: attempt.clone(),
            session: s.clone(),
            replied: false,
        });
        if inbox::send(&socket, &body).await.is_err() {
            // Never retried: the write may have been partly admitted.
            self.report(s, &attempt, &ReportKind::Unknown).await;
            self.open.lock().expect("open lock").take();
            self.clear_attachments(&msg.id);
            return;
        }

        // Evidence of admission: the session leaves idle AND the transcript shows the header of
        // this message (a turn the user typed is no evidence). None in time -> unknown, never resent.
        let deadline = Instant::now() + self.evidence_wait;
        let started = loop {
            if self
                .info()
                .is_some_and(|i| i.session_id == external_id && !i.is_idle())
                && inbox::delivered_since(&self.dir, &external_id, offset, &msg.id)
            {
                break true;
            }
            if Instant::now() >= deadline {
                break false;
            }
            sleep(POLL).await;
        };
        if !started {
            self.report(s, &attempt, &ReportKind::Unknown).await;
            self.open.lock().expect("open lock").take();
            self.clear_attachments(&msg.id);
            return;
        }
        let delivered = ReportKind::Delivered {
            turn: Turn::Exclusive,
        };
        self.report(s, &attempt, &delivered).await;
        if !is_task {
            // Replies have no execution: the body is gone, the turn only sets the parent of sends.
            self.wait_turn_end(&external_id).await;
            self.open.lock().expect("open lock").take();
            self.clear_attachments(&msg.id);
            return;
        }
        let running = ReportKind::Execution {
            state: ExecState::Running,
        };
        self.report(s, &attempt, &running).await;

        // Turn end: idle again (or the session is gone).
        let ended = self.wait_turn_end(&external_id).await;
        let replied = self
            .open
            .lock()
            .expect("open lock")
            .take()
            .is_some_and(|o| o.replied);
        let (state, pause) = if replied {
            (ExecState::Succeeded, false)
        } else if !ended {
            (ExecState::Unknown, false)
        } else {
            self.outcome_without_reply(&external_id, offset).await
        };
        self.report(s, &attempt, &ReportKind::Execution { state })
            .await;
        if pause {
            // Stopped by the user: hold back until the user acts again.
            self.paused.store(true, Ordering::Relaxed);
        }
        self.clear_attachments(&msg.id);
    }

    /// A turn ended without `fleetly_reply`: cancelled only if an interruption was observed in the
    /// transcript, succeeded if it was readable and shows none, unknown if it cannot be read.
    /// The bool says whether to pause delivery until the user acts.
    async fn outcome_without_reply(&self, external_id: &str, offset: u64) -> (ExecState, bool) {
        let mut seen = None;
        // The marker can land a moment after the session goes idle.
        for _ in 0..6 {
            seen = inbox::interrupted_since(&self.dir, external_id, offset);
            if seen == Some(true) {
                break;
            }
            sleep(Duration::from_millis(250)).await;
        }
        match seen {
            Some(true) => (ExecState::Cancelled, true),
            Some(false) => (ExecState::Succeeded, false),
            None => (ExecState::Unknown, true),
        }
    }

    async fn session(&self) -> Result<Session, GatewayError> {
        self.ensure(None).await.ok_or_else(|| {
            if let Some(e) = self
                .register_error
                .lock()
                .expect("register_error lock")
                .clone()
            {
                return e;
            }
            GatewayError::local(
                "unavailable",
                true,
                "session is not registered with the gateway yet",
            )
        })
    }

    /// A tool call with the session token; registers again once on `stale_generation`.
    async fn call_tool(&self, name: &str, args: &Value) -> Result<Value, GatewayError> {
        let mut s = self.session().await?;
        for _ in 0..2 {
            match self.client.tool(name, &s, args).await {
                Err(e) if e.needs_register() => match self.ensure(Some(&s)).await {
                    Some(n) => s = n,
                    None => return Err(e),
                },
                r => return r,
            }
        }
        self.client.tool(name, &s, args).await
    }

    /// Folders the model may attach from: the session's working directory, the configured extra
    /// ones and the files this bridge downloaded.
    fn attach_roots(&self) -> Vec<PathBuf> {
        let cwd = self
            .info()
            .map(|i| PathBuf::from(i.cwd))
            .filter(|p| !p.as_os_str().is_empty())
            .or_else(|| std::env::current_dir().ok())
            .unwrap_or_default();
        let mut extra = self.extra_dirs.clone();
        extra.push(self.attach_dir.clone());
        attachment_roots(&cwd, &extra)
    }

    /// Upload local files and return their attachment ids.
    async fn upload_all(
        &self,
        paths: &[String],
        as_session: Option<&Session>,
    ) -> Result<Vec<String>, GatewayError> {
        let roots = self.attach_roots();
        vet_attachments(paths, &roots)?;
        let mut ids = Vec::new();
        for p in paths {
            let s = match as_session {
                Some(s) => s.clone(),
                None => self.session().await?,
            };
            let up = self
                .client
                .upload_file(&s, std::path::Path::new(p), &roots)
                .await?;
            ids.push(up.attachment_id);
        }
        Ok(ids)
    }

    fn parent_id(&self) -> Option<String> {
        self.open
            .lock()
            .expect("open lock")
            .as_ref()
            .map(|o| o.message_id.clone())
    }

    /// Deliver as the current session, or as `older` (the session an entry was saved under).
    /// Idempotency is per (sender session, key): a send must keep its own sender.
    async fn deliver(
        &self,
        e: &outbox::Entry,
        older: Option<&Session>,
    ) -> Result<Value, GatewayError> {
        let ids = self.upload_all(&e.attachments, older).await?;
        let args = json!({"to_session_id": e.to_session_id, "text": e.text, "mode": e.mode,
                    "idempotency_key": e.idempotency_key, "parent_id": e.parent_id,
                    "attachment_ids": ids});
        match older {
            Some(s) => self.client.tool("send_message", s, &args).await,
            None => self.call_tool("send_message", &args).await,
        }
    }

    /// Drain the entries saved under an older Claude session id (`/clear`, restart) as that
    /// session: `register` is idempotent by external id and reopens it. If it cannot be
    /// reopened the entries fail visibly (or wait, if the error is transient); they are never
    /// re-sent as another session.
    async fn drain_older(&self, id: &str) {
        if self.outbox.due(id, outbox::now_ms()).await.is_empty() {
            return;
        }
        let alias = self.identity().map(|(_, a)| a).unwrap_or_default();
        let reopened = self
            .client
            .register("claude", &self.machine, &alias, id, &[])
            .await
            .map(|r| r.session());
        let reopened = &reopened;
        self.outbox
            .drain(id, false, |e| async move {
                match reopened {
                    Ok(s) => self.deliver(&e, Some(s)).await,
                    Err(g) => Err(g.clone()),
                }
            })
            .await;
        if let Ok(s) = reopened {
            let _ = self.client.close(s).await;
        }
    }

    /// `send_message`. The parent is the open fleetly task of this session, never the model's
    /// choice. If the gateway cannot take it now (retryable error), it goes to the durable outbox.
    pub async fn send(&self, r: SendReq) -> Result<Value, String> {
        let now = outbox::now_ms();
        let entry = outbox::Entry {
            idempotency_key: r
                .idempotency_key
                .unwrap_or_else(|| uuid::Uuid::now_v7().to_string()),
            to_session_id: r.to_session_id,
            text: r.text,
            mode: r.mode.unwrap_or_else(|| "queue".into()),
            parent_id: self.parent_id(),
            attachments: r.attachments,
            created_ms: now,
            expires_ms: now + OUTBOX_TTL_MS,
            attempts: 0,
            next_at_ms: now,
            state: outbox::State::Queued,
            message_id: None,
            error: None,
            finished_ms: None,
            payload: None,
        };
        match self.deliver(&entry, None).await {
            Ok(v) => Ok(v),
            Err(e) if e.retryable => {
                let (external_id, _) = self
                    .identity()
                    .ok_or_else(|| "the Claude session is not readable".to_owned())?;
                self.remember(&external_id);
                let mut q = entry;
                q.attempts = 1;
                q.error = Some(e.code.clone());
                q.next_at_ms = now + outbox::backoff_ms(self.outbox.base_ms(), 1, e.retry_after_ms);
                let key = q.idempotency_key.clone();
                self.outbox
                    .add(&external_id, q)
                    .await
                    .map_err(|_| format!("{e}; and the local outbox is not writable"))?;
                Ok(json!({"queued": true, "idempotency_key": key,
                    "note": format!("the gateway could not take it now ({}); it is saved locally and will be retried until accepted, refused or expired; see outbox_status", e.code)}))
            }
            Err(e) => Err(e.to_string()),
        }
    }

    fn remember(&self, external_id: &str) {
        let mut k = self.known.lock().expect("known lock");
        if !k.iter().any(|x| x == external_id) {
            k.push(external_id.to_owned());
        }
    }

    async fn outbox_loop(&self) {
        let tick = env_ms("FLEETLY_OUTBOX_TICK_MS", 500);
        // Leftovers of an earlier process (restart without --resume): known, so they drain.
        for id in self.outbox.queued_ids().await {
            self.remember(&id);
        }
        loop {
            sleep(tick).await;
            if let Some((external_id, _)) = self.identity() {
                self.remember(&external_id);
            }
            // Every id of this process, not only the current one: `/clear` changes it.
            let ids = self.known.lock().expect("known lock").clone();
            let current = self.identity().map(|(c, _)| c);
            for id in ids {
                if current.as_deref() == Some(id.as_str()) {
                    self.outbox
                        .drain(&id, false, |e| async move { self.deliver(&e, None).await })
                        .await;
                } else {
                    self.drain_older(&id).await;
                }
            }
            let session = self.reg.lock().await.as_ref().map(|r| r.session.clone());
            if let Some(s) = session {
                self.reports
                    .drain(&s.session_id, true, |e| self.send_report(&s, e))
                    .await;
            }
        }
    }

    /// State of the sends that went through the outbox (no content).
    pub async fn outbox_status(&self) -> Value {
        if let Some((external_id, _)) = self.identity() {
            self.remember(&external_id);
        }
        let ids = self.known.lock().expect("known lock").clone();
        let mut all = Vec::new();
        for id in ids {
            all.extend(self.outbox.list(&id).await);
        }
        let sends: Vec<Value> = all
            .iter()
            .map(|e| {
                json!({"idempotency_key": e.idempotency_key, "to_session_id": e.to_session_id,
                       "state": e.state, "attempts": e.attempts, "error": e.error,
                       "message_id": e.message_id})
            })
            .collect();
        json!({"sends": sends})
    }

    /// `fleetly_reply`: answer (or decline) the task. Retried a few times on transport errors
    /// with the same idempotency key.
    pub async fn reply(&self, r: ReplyReq) -> Result<Value, String> {
        let ids = self
            .upload_all(&r.attachments, None)
            .await
            .map_err(|e| e.to_string())?;
        let mut body = json!({"in_reply_to": r.task_id, "text": r.text,
            "idempotency_key": uuid::Uuid::now_v7().to_string(), "attachment_ids": ids});
        if let Some(s) = r.status {
            body["status"] = json!(s);
        }
        if let Some(x) = r.reason {
            body["reason"] = json!(x);
        }
        let mut last = None;
        for i in 0..3u64 {
            match self.call_tool("reply_message", &body).await {
                Ok(v) => {
                    if let Some(o) = self.open.lock().expect("open lock").as_mut()
                        && o.message_id == r.task_id
                    {
                        o.replied = true;
                    }
                    return Ok(v);
                }
                Err(e) if e.retryable => {
                    last = Some(e);
                    sleep(Duration::from_millis(300 * (i + 1))).await;
                }
                Err(e) => return Err(e.to_string()),
            }
        }
        Err(last.expect("loop ran").to_string())
    }

    /// Plain forwarding of the tools that need no bridge logic.
    pub async fn forward(&self, name: &str, args: Value) -> Result<Value, String> {
        self.call_tool(name, &args).await.map_err(|e| e.to_string())
    }

    /// `receive_messages`, with attachments fetched to local paths.
    pub async fn receive(&self, args: Value) -> Result<Value, String> {
        let mut v = self.forward("receive_messages", args).await?;
        let s = self.session().await.map_err(|e| e.to_string())?;
        if let Some(msgs) = v["messages"].as_array_mut() {
            for m in msgs {
                let id = m["id"].as_str().unwrap_or_default().to_owned();
                let refs: Vec<super::client::AttachmentRef> =
                    serde_json::from_value(m["attachments"].clone()).unwrap_or_default();
                for (i, r) in refs.iter().enumerate() {
                    let p = self
                        .client
                        .download(&s, r, &self.attach_dir.join(&id))
                        .await
                        .map_err(|e| e.to_string())?;
                    m["attachments"][i]["path"] = json!(p.to_string_lossy());
                }
            }
        }
        Ok(v)
    }

    /// The compatibility verdict of the start-up self-check (visible to the user).
    pub fn compatibility(&self) -> Value {
        match &self.manual {
            None => json!({"compatibility": "ok"}),
            Some(m) => json!({"compatibility": "manual_mailbox", "reason": m.reason}),
        }
    }

    async fn shutdown(&self) {
        let open = self.open.lock().expect("open lock").take();
        if let Some(o) = open {
            // The turn is cut off with the process: the outcome is not known.
            let k = ReportKind::Execution {
                state: ExecState::Unknown,
            };
            self.report(&o.session, &o.attempt, &k).await;
        }
        if let Some(r) = self.reg.lock().await.take() {
            let _ = self.client.close(&r.session).await;
        }
        let _ = std::fs::remove_dir_all(&self.attach_dir);
    }
}

async fn backoff(fails: &mut u32) {
    *fails = (*fails + 1).min(6);
    let ms = outbox::backoff_ms(250, *fails, None).min(10_000);
    sleep(Duration::from_millis(ms)).await;
}

/// Entry point of `fleetly bridge claude`.
pub async fn run() -> anyhow::Result<()> {
    let cfg = crate::config::load_bridge().context(
        "the Claude bridge needs the gateway url and token: run `fleetly setup`, or set \
         bridge.url / FLEETLY_BRIDGE_URL and FLEETLY_TOKEN (see docs)",
    )?;
    let pid = std::os::unix::process::parent_id();
    let bridge = std::sync::Arc::new(Bridge::new(
        &cfg,
        inbox::config_dir(),
        pid,
        outbox::state_dir(),
    ));

    let mut tasks = Vec::new();
    let b = bridge.clone();
    tasks.push(tokio::spawn(async move { b.heartbeat_loop().await }));
    let b = bridge.clone();
    tasks.push(tokio::spawn(async move { b.outbox_loop().await }));
    if bridge.manual.is_none() {
        let b = bridge.clone();
        tasks.push(tokio::spawn(async move { b.claim_loop().await }));
    }
    // Register right away so the session is visible before the first heartbeat.
    bridge.ensure(None).await;

    let served = mcp::serve(bridge.clone()).await;
    for t in &tasks {
        t.abort();
    }
    bridge.shutdown().await;
    served
}
