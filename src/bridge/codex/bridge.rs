//! The Codex bridge: `fleetly bridge codex`.
//!
//! Evidence (Codex 0.173, verified by this bridge's checks):
//! the shared app-server daemon spawns one private stdio MCP process per thread (its parent
//! is the daemon, not the TUI), with no thread id in argv or env. Every `tools/call` carries
//! `_meta.threadId`, so a bridge process serves exactly one thread. It finds that thread by
//! asking the daemon to call this bridge's own `fleetly_bind` tool on each loaded thread with a
//! private nonce: only the process of the right thread receives the call. Any later tool call
//! from another thread is refused, so calls are never mixed between threads.

use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{Value, json};
use tokio::sync::{Mutex as AsyncMutex, watch};
use tokio::time::sleep;

use super::{
    Activity as CodexActivity, AliasTracker, CodexClient, CodexError, DeliveryMode,
    DeliveryOutcome, ThreadInfo, TurnStatus, default_codex_home,
};
use crate::bridge::client::{
    Activity, Attempt, Claim, Client, ExecState, GatewayError, ReportKind, Session, Turn,
    attachment_roots, vet_attachments,
};
use crate::bridge::outbox::{self, Entry, Outbox};

const MIN_VERSION: (u64, u64, u64) = (0, 173, 0);
const CAPABILITIES: &[&str] = &["wake_idle", "steer_active", "reply_by_turn"];
/// Longest a task's turn is watched before its outcome is reported as unknown.
const TURN_LIMIT: Duration = Duration::from_secs(6 * 3600);
/// Text limit of docs/api.md section 5 (a captured reply is truncated to it).
const TEXT_LIMIT: usize = 256 * 1024;
/// Message body lifetime on the gateway; an outbox entry is dropped as expired after it.
const OUTBOX_TTL_MS: u64 = 7 * 24 * 3600 * 1000;

pub struct Settings {
    pub url: String,
    pub token: String,
    pub codex_home: PathBuf,
    pub codex_bin: String,
    /// Name of this bridge's `[mcp_servers.<name>]` entry (used to call `fleetly_bind`).
    pub mcp_name: String,
    pub machine: String,
    pub claim_wait: Duration,
    /// Fleetly state directory: the durable outbox lives under it.
    pub state: PathBuf,
    pub attachments: PathBuf,
    /// Extra folders (besides the thread's cwd) the model may attach from.
    pub attachment_dirs: Vec<PathBuf>,
    pub outbox_base: Duration,
    /// PEM with an extra CA for the gateway (`bridge.ca_file`).
    pub ca_file: Option<PathBuf>,
    /// Time limit of one `codex --version` run in the self-check (a loaded machine is slow).
    pub check_timeout: Duration,
    /// First wait between self-check retries; doubles up to a minute.
    pub recheck_base: Duration,
}

impl Settings {
    pub fn from_env(url: String, token: String) -> Self {
        let env_ms = |k: &str, d: u64| {
            Duration::from_millis(
                std::env::var(k)
                    .ok()
                    .and_then(|v| v.parse().ok())
                    .unwrap_or(d),
            )
        };
        let dir = crate::config::config_dir();
        Self {
            url,
            token,
            codex_home: default_codex_home(),
            codex_bin: std::env::var("FLEETLY_CODEX_BIN").unwrap_or_else(|_| "codex".into()),
            mcp_name: std::env::var("FLEETLY_CODEX_MCP_NAME").unwrap_or_else(|_| "fleetly".into()),
            machine: gethostname::gethostname().to_string_lossy().into_owned(),
            claim_wait: env_ms("FLEETLY_CLAIM_WAIT_MS", 20_000),
            state: crate::bridge::outbox::state_dir(),
            attachments: dir.join("codex-attachments"),
            attachment_dirs: Vec::new(),
            outbox_base: env_ms("FLEETLY_OUTBOX_BASE_MS", 1_000),
            ca_file: None,
            check_timeout: env_ms("FLEETLY_CODEX_CHECK_TIMEOUT_MS", 20_000),
            recheck_base: env_ms("FLEETLY_CODEX_RECHECK_MS", 2_000),
        }
    }
}

struct Open {
    message_id: String,
}

pub struct Bridge {
    pub(super) client: Client,
    cfg: Settings,
    /// `Err(reason)`: the compatibility self-check failed; the session is a manual mailbox.
    compat: Mutex<Result<(), String>>,
    nonce: String,
    thread: watch::Sender<Option<String>>,
    codex: AsyncMutex<Option<CodexClient>>,
    reg: AsyncMutex<Option<Session>>,
    alias: Mutex<AliasTracker>,
    /// The user stopped a fleetly turn: deliver nothing until they act again.
    paused: AtomicBool,
    /// Fleetly messages whose turn is still open (the last one is the parent of a send).
    open: Mutex<Vec<Open>>,
    replied: Mutex<HashSet<String>>,
    outbox: Outbox,
}

fn parse_version(out: &str) -> Option<(u64, u64, u64)> {
    let v = out
        .split_whitespace()
        .find(|w| w.starts_with(|c: char| c.is_ascii_digit()))?;
    let mut p = v.split(['.', '-']).map(|n| n.parse::<u64>().ok());
    Some((p.next()??, p.next()??, p.next()??))
}

/// Compatibility self-check without model calls: Codex version and a socket handshake.
async fn self_check(cfg: &Settings) -> (Result<(), String>, Option<CodexClient>) {
    let out = tokio::time::timeout(
        cfg.check_timeout,
        tokio::process::Command::new(&cfg.codex_bin)
            .arg("--version")
            .output(),
    )
    .await;
    let out = match out {
        Ok(Ok(o)) if o.status.success() => String::from_utf8_lossy(&o.stdout).into_owned(),
        _ => return (Err("cannot run `codex --version`".into()), None),
    };
    match parse_version(&out) {
        Some(v) if v >= MIN_VERSION => {}
        Some((a, b, c)) => {
            return (
                Err(format!("codex {a}.{b}.{c} is older than 0.173.0")),
                None,
            );
        }
        None => {
            return (
                Err(format!("unrecognised codex version {:?}", out.trim())),
                None,
            );
        }
    }
    match CodexClient::connect(&cfg.codex_home).await {
        Ok(c) => (Ok(()), Some(c)),
        Err(e @ CodexError::SocketPathTooLong { .. }) => (Err(e.to_string()), None),
        Err(e) => (
            Err(format!(
                "no handshake with the app-server control socket ({e}); start codex without --no-daemon"
            )),
            None,
        ),
    }
}

fn truncate(s: &str, max: usize) -> &str {
    if s.len() <= max {
        return s;
    }
    let mut n = max;
    while !s.is_char_boundary(n) {
        n -= 1;
    }
    &s[..n]
}

async fn backoff(fails: &mut u32) {
    *fails = (*fails + 1).min(6);
    sleep(Duration::from_millis((250u64 << *fails).min(10_000))).await;
}

impl Bridge {
    pub async fn new(cfg: Settings) -> Result<Arc<Self>, GatewayError> {
        let client = Client::with_ca_file(&cfg.url, &cfg.token, cfg.ca_file.as_deref())?;
        let (compat, codex) = self_check(&cfg).await;
        if let Err(reason) = &compat {
            eprintln!("fleetly codex bridge: manual mailbox, no activation: {reason}");
        }
        let outbox = Outbox::new(&cfg.state, cfg.outbox_base.as_millis() as u64);
        outbox.purge_old(OUTBOX_TTL_MS + 24 * 3600 * 1000);
        Ok(Arc::new(Self {
            client,
            cfg,
            compat: Mutex::new(compat),
            nonce: uuid::Uuid::now_v7().to_string(),
            thread: watch::channel(None).0,
            codex: AsyncMutex::new(codex),
            reg: AsyncMutex::new(None),
            alias: Mutex::new(AliasTracker::default()),
            paused: AtomicBool::new(false),
            open: Mutex::new(vec![]),
            replied: Mutex::new(HashSet::new()),
            outbox,
        }))
    }

    /// `Err(reason)` while the session is a manual mailbox.
    pub(super) fn compat(&self) -> Result<(), String> {
        self.compat.lock().expect("compat lock").clone()
    }

    /// A transient slowness at start must not disable activation for good: retry the self-check
    /// with backoff and, once it passes, register again as an automatic session.
    async fn recheck_loop(self: Arc<Self>) {
        let mut wait = self.cfg.recheck_base;
        while self.compat().is_err() {
            sleep(wait).await;
            wait = (wait * 2).min(Duration::from_secs(60));
            let (res, codex) = self_check(&self.cfg).await;
            if res.is_ok() {
                *self.codex.lock().await = codex;
                *self.compat.lock().expect("compat lock") = Ok(());
                // The gateway refuses a second registration while the lease is live: close first.
                let old = self.reg.lock().await.take();
                if let Some(old) = old {
                    let _ = self.client.close(&old).await;
                }
                // Unbound yet: the heartbeat loop registers with the full capabilities.
                let _ = self.ensure(None).await;
                eprintln!("fleetly codex bridge: self-check passed, activation enabled");
            }
        }
    }

    pub fn thread_id(&self) -> Option<String> {
        self.thread.borrow().clone()
    }

    /// Bind to a thread once; a different thread afterwards is refused.
    pub fn bind(&self, thread: &str) -> Result<(), String> {
        let mut err = None;
        self.thread.send_if_modified(|cur| match cur {
            None => {
                *cur = Some(thread.to_owned());
                true
            }
            Some(c) if c == thread => false,
            Some(_) => {
                err = Some("this bridge serves another Codex thread".to_owned());
                false
            }
        });
        err.map_or(Ok(()), Err)
    }

    /// A call must come from the thread this bridge is bound to.
    pub fn check(&self, thread: &str) -> Result<(), String> {
        match self.thread_id() {
            Some(t) if t == thread => Ok(()),
            Some(_) => Err("this bridge serves another Codex thread".to_owned()),
            // the self-check reason says why binding cannot happen (for example a socket path too long)
            None => {
                let sock = super::control_socket(&self.cfg.codex_home);
                let sock = sock.display();
                Err(match self.compat() {
                    Err(why) => format!(
                        "this bridge is not bound to a Codex thread yet: {why} (socket tried: {sock}; set CODEX_HOME in the fleetly MCP server env if Codex uses another home)"
                    ),
                    Ok(()) => format!(
                        "this bridge is not bound to a Codex thread yet (socket tried: {sock}; set CODEX_HOME in the fleetly MCP server env if Codex uses another home)"
                    ),
                })
            }
        }
    }

    pub fn nonce_matches(&self, nonce: &str) -> bool {
        nonce == self.nonce
    }

    /// A connected app-server client (reconnects after a drop).
    async fn codex(&self) -> Result<CodexClient, CodexError> {
        let mut g = self.codex.lock().await;
        if let Some(c) = g.as_ref() {
            return Ok(c.clone());
        }
        let c = CodexClient::connect(&self.cfg.codex_home).await?;
        *g = Some(c.clone());
        Ok(c)
    }

    async fn drop_codex(&self) {
        *self.codex.lock().await = None;
    }

    async fn info(&self) -> Option<ThreadInfo> {
        let thread = self.thread_id()?;
        match self.codex().await {
            Ok(c) => match c.session(&thread).info().await {
                Ok(i) => Some(i),
                Err(CodexError::Rpc { .. }) => None,
                Err(_) => {
                    self.drop_codex().await;
                    None
                }
            },
            Err(_) => None,
        }
    }

    fn activity(&self, info: Option<&ThreadInfo>) -> Activity {
        if self.compat().is_err() {
            return Activity::Unknown;
        }
        if self.paused.load(Ordering::Relaxed) {
            return Activity::Paused;
        }
        match info.map(|i| i.activity) {
            Some(CodexActivity::Idle) => Activity::Idle,
            Some(CodexActivity::Busy) => Activity::Busy,
            Some(CodexActivity::WaitingOnUser) => Activity::AwaitingApproval,
            _ => Activity::Unknown,
        }
    }

    /// Where the alias of a thread is kept, so a resume or a bridge restart does not mistake the
    /// automatic title for a name the user chose.
    fn alias_file(&self, thread: &str) -> std::path::PathBuf {
        let safe: String = thread
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || c == '-' {
                    c
                } else {
                    '_'
                }
            })
            .collect();
        self.cfg.state.join("codex-alias").join(safe)
    }

    fn alias(&self, thread: &str, info: Option<&ThreadInfo>) -> String {
        let mut t = self.alias.lock().unwrap_or_else(|e| e.into_inner());
        let file = self.alias_file(thread);
        if t.current().is_none()
            && let Ok(saved) = std::fs::read_to_string(&file)
            && !saved.trim().is_empty()
        {
            t.restore(saved.trim().to_owned());
        }
        let before = t.current();
        let now = match info {
            Some(i) => t.resolve(i.name.as_deref(), i.started, || {
                i.fallback_alias(&self.cfg.machine)
            }),
            // No thread info (read failed): never pin the placeholder as the alias.
            None => t.current().unwrap_or_else(|| {
                format!(
                    "{}/codex/{}",
                    self.cfg.machine,
                    &thread[..thread.len().min(8)]
                )
            }),
        };
        if info.is_some() && before.as_deref() != Some(now.as_str()) {
            let _ = std::fs::create_dir_all(file.parent().unwrap_or(&self.cfg.state))
                .and_then(|()| std::fs::write(&file, &now));
        }
        now
    }

    /// The registered session, registering first. `stale` forces it after `stale_generation`.
    pub(super) async fn ensure(&self, stale: Option<&Session>) -> Result<Session, GatewayError> {
        let mut reg = self.reg.lock().await;
        if let Some(s) = reg.as_ref()
            && stale.is_none_or(|st| st.generation != s.generation)
        {
            return Ok(s.clone());
        }
        let thread = self.thread_id().ok_or_else(|| GatewayError {
            code: "unbound".into(),
            status: 0,
            retryable: true,
            retry_after_ms: None,
            message: "the Codex thread of this bridge is not known yet".into(),
        })?;
        let info = self.info().await;
        let caps: &[&str] = if self.compat().is_ok() {
            CAPABILITIES
        } else {
            &[]
        };
        let r = self
            .client
            .register(
                "codex",
                &self.cfg.machine,
                &self.alias(&thread, info.as_ref()),
                &thread,
                caps,
            )
            .await?;
        let s = r.session();
        *reg = Some(s.clone());
        Ok(s)
    }

    async fn heartbeat_loop(self: Arc<Self>) {
        let mut rx = self.thread.subscribe();
        let _ = rx.wait_for(Option::is_some).await;
        let (mut fails, mut every) = (0u32, Duration::from_secs(10));
        loop {
            match self.ensure(None).await {
                Err(e) => {
                    if let Some(ms) = e.retry_after_ms {
                        sleep(Duration::from_millis(ms.min(30_000))).await;
                    } else {
                        backoff(&mut fails).await;
                    }
                }
                Ok(s) => {
                    fails = 0;
                    let thread = self.thread_id().unwrap_or_default();
                    // Read the pause before the thread: a Busy read from before Esc must not lift it.
                    let was_paused = self.paused.load(Ordering::Relaxed);
                    let info = self.info().await;
                    if was_paused
                        && info
                            .as_ref()
                            .is_some_and(|i| i.activity == CodexActivity::Busy)
                    {
                        self.paused.store(false, Ordering::Relaxed);
                    }
                    match self
                        .client
                        .heartbeat(
                            &s,
                            &self.alias(&thread, info.as_ref()),
                            self.activity(info.as_ref()),
                        )
                        .await
                    {
                        Ok(h) => every = Duration::from_millis(h.heartbeat_ms.max(1_000)),
                        Err(e) if e.needs_register() => {
                            let _ = self.ensure(Some(&s)).await;
                        }
                        Err(_) => {}
                    }
                    self.flush_outbox().await;
                    sleep(every).await;
                }
            }
        }
    }

    /// Finds this process's own thread: ask the daemon to call our `fleetly_bind` tool on every
    /// loaded thread; only the bridge of the right thread receives it (`_meta.threadId`).
    async fn bind_loop(self: Arc<Self>) {
        let mut fails = 0u32;
        while self.thread_id().is_none() {
            if let Ok(c) = self.codex().await {
                match c.threads().await {
                    Ok(threads) => {
                        for t in threads {
                            let _ = c
                                .rpc()
                                .request(
                                    "mcpServer/tool/call",
                                    json!({"threadId": t.id, "server": self.cfg.mcp_name,
                                           "tool": "fleetly_bind", "arguments": {"nonce": self.nonce}}),
                                )
                                .await;
                            if self.thread_id().is_some() {
                                return;
                            }
                        }
                    }
                    Err(_) => self.drop_codex().await,
                }
            }
            backoff(&mut fails).await;
        }
    }

    async fn claim_loop(self: Arc<Self>) {
        let mut rx = self.thread.subscribe();
        let _ = rx.wait_for(Option::is_some).await;
        let mut fails = 0u32;
        loop {
            // Without the app-server nothing can claim: a manual mailbox only registers and heartbeats.
            if self.compat().is_err() {
                sleep(Duration::from_millis(500)).await;
                continue;
            }
            let Ok(s) = self.ensure(None).await else {
                backoff(&mut fails).await;
                continue;
            };
            let info = self.info().await;
            if self.paused.load(Ordering::Relaxed) {
                sleep(Duration::from_millis(500)).await;
                continue;
            }
            match self
                .client
                .claim(&s, self.cfg.claim_wait, self.activity(info.as_ref()))
                .await
            {
                Ok(Some(claim)) => {
                    fails = 0;
                    self.dispatch(&s, claim).await;
                }
                Ok(None) => fails = 0,
                Err(e) => {
                    if e.needs_register() {
                        let _ = self.ensure(Some(&s)).await;
                    }
                    backoff(&mut fails).await;
                }
            }
        }
    }

    /// Report with the same event id until it lands (idempotent on the gateway).
    async fn report(&self, s: &Session, a: &Attempt, event: &str, kind: ReportKind) -> bool {
        let id = format!("{event}-{}", a.attempt_id);
        let mut fails = 0;
        for _ in 0..8 {
            let s = self.reg.lock().await.clone().unwrap_or_else(|| s.clone());
            match self.client.report(&s, a, &id, &kind).await {
                Ok(_) => return true,
                Err(e) if e.retryable => backoff(&mut fails).await,
                Err(_) => return false,
            }
        }
        false
    }

    fn header(m: &crate::bridge::client::ClaimedMessage, files: &[PathBuf]) -> String {
        let mut t = if m.kind == "reply" {
            let note = match m.declined() {
                Some(r) => format!("; declined: {r}"),
                None if m.captured => {
                    "; captured from the final text of its turn, not a deliberate answer".into()
                }
                None => String::new(),
            };
            format!(
                "[fleetly] Reply from {} to task {} (id {}){note}.\n\n{}",
                m.from_alias,
                m.in_reply_to.as_deref().unwrap_or("?"),
                m.id,
                m.text
            )
        } else {
            format!(
                "[fleetly] Task from {} (id {}). Reply with fleetly_reply.\n\n{}",
                m.from_alias, m.id, m.text
            )
        };
        if !files.is_empty() {
            t.push_str("\n\nAttachments (local files):");
            for f in files {
                t.push_str(&format!("\n- {}", f.display()));
            }
        }
        t
    }

    async fn dispatch(self: &Arc<Self>, s: &Session, claim: Claim) {
        let a = claim.attempt();
        let m = &claim.message;
        let release = async |reason: &str| {
            let _ = self.client.release(s, &a, reason).await;
        };
        let Some(thread) = self.thread_id() else {
            return release("unbound").await;
        };
        let mode = if m.mode == "steer" {
            DeliveryMode::Steer
        } else {
            DeliveryMode::Queue
        };
        // Nothing is invoked unless the thread can take it now.
        let Some(info) = self.info().await else {
            return release("app_server_unavailable").await;
        };
        match (info.activity, mode) {
            (CodexActivity::Idle, _) | (CodexActivity::Busy, DeliveryMode::Steer) => {}
            (CodexActivity::NotLoaded | CodexActivity::Error, _) => {
                return release("thread_not_loaded").await;
            }
            _ => return release("busy").await,
        }
        // Idle while a fleetly turn is still watched: its end (maybe Esc) is not processed yet.
        if info.activity == CodexActivity::Idle && !self.open.lock().expect("open lock").is_empty()
        {
            return release("busy").await;
        }
        // Checked after `open` (watch_turn pauses before leaving it): a claim long-poll opened
        // before Esc was seen can return after it, and is never started while paused.
        if self.paused.load(Ordering::Relaxed) {
            return release("paused").await;
        }
        let mut files = vec![];
        for att in &m.attachments {
            match self
                .client
                .download(s, att, &self.cfg.attachments.join(&m.id))
                .await
            {
                Ok(p) => files.push(p),
                Err(_) => return release("attachment_download_failed").await,
            }
        }
        let text = Self::header(m, &files);
        // The gateway must record `dispatching` before the harness is invoked, exactly once.
        match self.client.begin_dispatch(s, &a).await {
            Ok(t) if !t.repeated => {}
            Ok(_) => {
                self.report(s, &a, "unknown", ReportKind::Unknown).await;
                return;
            }
            Err(_) => return,
        }
        let Ok(codex) = self.codex().await else {
            self.report(s, &a, "unknown", ReportKind::Unknown).await;
            return;
        };
        let is_task = m.kind != "reply";
        let sent = codex.session(&thread).deliver(&text, mode, &m.id).await;
        let (turn_kind, turn_id) = match sent {
            Ok(ev) => match ev.outcome {
                DeliveryOutcome::Started => (Turn::Exclusive, ev.turn_id),
                // Already in the history: the kind of its turn is unknown, so never capture it.
                DeliveryOutcome::Steered | DeliveryOutcome::AlreadyDelivered => {
                    (Turn::Shared, ev.turn_id)
                }
                other => {
                    let reason = format!("{other:?}").to_lowercase();
                    let kind = ReportKind::Rejected {
                        transient: true,
                        reason,
                    };
                    self.report(s, &a, "rejected", kind).await;
                    return;
                }
            },
            // An unambiguous refusal is a rejection; a lost answer may still have run.
            Err(CodexError::Rpc { .. }) => {
                let kind = ReportKind::Rejected {
                    transient: true,
                    reason: "app_server_refused".into(),
                };
                self.report(s, &a, "rejected", kind).await;
                return;
            }
            Err(_) => {
                self.drop_codex().await;
                self.report(s, &a, "unknown", ReportKind::Unknown).await;
                return;
            }
        };
        self.report(
            s,
            &a,
            "delivered",
            ReportKind::Delivered { turn: turn_kind },
        )
        .await;
        let Some(turn_id) = turn_id else { return };
        self.open.lock().expect("open lock").push(Open {
            message_id: m.id.clone(),
        });
        let me = self.clone();
        let (s, id) = (s.clone(), m.id.clone());
        tokio::spawn(async move {
            me.watch_turn(s, a, id, thread, turn_id, turn_kind, is_task)
                .await
        });
    }

    #[allow(clippy::too_many_arguments)]
    async fn watch_turn(
        self: Arc<Self>,
        s: Session,
        a: Attempt,
        message_id: String,
        thread: String,
        turn_id: String,
        turn: Turn,
        is_task: bool,
    ) {
        let exec = async |state: ExecState| {
            if is_task {
                self.report(
                    &s,
                    &a,
                    &format!("execution-{state:?}"),
                    ReportKind::Execution { state },
                )
                .await;
            }
        };
        exec(ExecState::Running).await;
        let ended = match self.codex().await {
            Ok(c) => c.session(&thread).wait_turn_end(&turn_id, TURN_LIMIT).await,
            Err(e) => Err(e),
        };
        // Pause before the turn leaves `open`, so dispatch always sees one of the two guards.
        if ended
            .as_ref()
            .is_ok_and(|o| o.status == TurnStatus::Interrupted)
        {
            self.paused.store(true, Ordering::Relaxed);
        }
        self.open
            .lock()
            .expect("open lock")
            .retain(|o| o.message_id != message_id);
        let _ = std::fs::remove_dir_all(self.cfg.attachments.join(&message_id));
        let Ok(out) = ended else {
            return exec(ExecState::Unknown).await;
        };
        let replied = self
            .replied
            .lock()
            .expect("replied lock")
            .contains(&message_id);
        match out.status {
            TurnStatus::Completed => match out.final_message {
                // Captured only for a turn started for this message alone and never after a reply.
                Some(text) if is_task && turn == Turn::Exclusive && !replied => {
                    let kind = ReportKind::Captured {
                        text: truncate(&text, TEXT_LIMIT).to_owned(),
                        state: ExecState::Succeeded,
                    };
                    if !self.report(&s, &a, "captured", kind).await {
                        exec(ExecState::Succeeded).await;
                    }
                }
                _ => exec(ExecState::Succeeded).await,
            },
            // Esc / Ctrl-C: cancelled, never relaunched, nothing more is delivered until the user acts.
            TurnStatus::Interrupted => exec(ExecState::Cancelled).await,
            TurnStatus::Failed => exec(ExecState::Failed).await,
            TurnStatus::InProgress => exec(ExecState::Unknown).await,
        }
    }

    /// The registered session for a tool call.
    async fn session(&self) -> Result<Session, String> {
        self.ensure(None).await.map_err(|e| e.to_string())
    }

    /// Forward a tool; one re-registration when the generation went stale. A manual-mailbox
    /// bridge says why on every answer.
    pub(super) async fn forward(&self, name: &str, args: &Value) -> Result<Value, GatewayError> {
        let mut s = self.ensure(None).await?;
        let mut res = self.client.tool(name, &s, args).await;
        if let Err(e) = &res
            && e.needs_register()
        {
            s = self.ensure(Some(&s)).await?;
            res = self.client.tool(name, &s, args).await;
        }
        let mut v = res?;
        if let (Err(reason), Some(o)) = (self.compat(), v.as_object_mut()) {
            o.insert(
                "fleetly_bridge_note".into(),
                json!(format!("manual mailbox, no activation: {reason}")),
            );
        }
        Ok(v)
    }

    pub async fn tool(&self, name: &str, args: Value) -> Result<String, String> {
        self.session().await?;
        self.forward(name, &args)
            .await
            .map(|v| v.to_string())
            .map_err(|e| e.to_string())
    }

    pub async fn reply(
        &self,
        in_reply_to: &str,
        text: Option<String>,
        status: Option<String>,
        reason: Option<String>,
    ) -> Result<String, String> {
        // One reply per task, so the task id is a stable idempotency key.
        let args = json!({"in_reply_to": in_reply_to, "text": text, "status": status,
                          "reason": reason, "idempotency_key": format!("reply-{in_reply_to}")});
        let out = self.tool("reply_message", args).await?;
        self.replied
            .lock()
            .expect("replied lock")
            .insert(in_reply_to.to_owned());
        Ok(out)
    }

    /// Folders the model may attach from: the thread's working directory, the configured extra
    /// ones and the files this bridge downloaded.
    async fn attach_roots(&self) -> Vec<PathBuf> {
        let cwd = self
            .info()
            .await
            .map(|i| PathBuf::from(i.cwd))
            .filter(|p| !p.as_os_str().is_empty())
            // No thread folder known: relative paths must fail, never use this process' cwd.
            .unwrap_or_default();
        let mut extra = self.cfg.attachment_dirs.clone();
        extra.push(self.cfg.attachments.clone());
        attachment_roots(&cwd, &extra)
    }

    /// One `send_message` to the gateway; local files are vetted and uploaded first.
    async fn deliver(&self, args: &Value, attachments: &[String]) -> Result<Value, GatewayError> {
        let mut args = args.clone();
        if !attachments.is_empty() {
            let roots = self.attach_roots().await;
            vet_attachments(attachments, &roots)?;
            let s = self.ensure(None).await?;
            let mut ids = vec![];
            for p in attachments {
                let up = self
                    .client
                    .upload_file(&s, std::path::Path::new(p), &roots)
                    .await?;
                ids.push(up.attachment_id);
            }
            args["attachment_ids"] = json!(ids);
        }
        self.forward("send_message", &args).await
    }

    pub async fn send(&self, mut args: Value, attachments: Vec<String>) -> Result<String, String> {
        self.session().await?;
        if args["idempotency_key"].is_null() {
            args["idempotency_key"] = json!(uuid::Uuid::now_v7().to_string());
        }
        // The parent is set by the bridge, never by the model.
        args["parent_id"] = json!(
            self.open
                .lock()
                .expect("open lock")
                .last()
                .map(|o| o.message_id.clone())
        );
        match self.deliver(&args, &attachments).await {
            Ok(v) => Ok(v.to_string()),
            // The gateway cannot take it now (down, or quota with retry_after): keep it durably
            // and resend with the same key until accepted, refused for good or expired.
            Err(e) if e.retryable => {
                let now = outbox::now_ms();
                let key = args["idempotency_key"]
                    .as_str()
                    .unwrap_or_default()
                    .to_owned();
                let entry = Entry {
                    idempotency_key: key.clone(),
                    to_session_id: args["to_session_id"]
                        .as_str()
                        .unwrap_or_default()
                        .to_owned(),
                    text: args["text"].as_str().unwrap_or_default().to_owned(),
                    mode: args["mode"].as_str().unwrap_or("queue").to_owned(),
                    parent_id: args["parent_id"].as_str().map(str::to_owned),
                    attachments,
                    created_ms: now,
                    expires_ms: now + OUTBOX_TTL_MS,
                    attempts: 1,
                    next_at_ms: now
                        + outbox::backoff_ms(self.outbox.base_ms(), 1, e.retry_after_ms),
                    state: outbox::State::Queued,
                    message_id: None,
                    error: Some(e.code.clone()),
                    finished_ms: None,
                    payload: None,
                };
                // flush_outbox drains only a bound thread's key: unbound, the send would sit forever.
                let Some(id) = self.thread_id() else {
                    return Err(format!(
                        "{e}; not saved for retry: this Codex thread is not bound to fleetly yet, send it again later"
                    ));
                };
                self.outbox
                    .add(&id, entry)
                    .await
                    .map_err(|_| format!("{e}; and the local outbox is not writable"))?;
                Ok(json!({"queued": true, "idempotency_key": key,
                          "note": format!("the gateway could not take it now ({}); it is saved and will be retried until accepted, refused or expired", e.code)})
                .to_string())
            }
            Err(e) => Err(e.to_string()),
        }
    }

    /// Resend this thread's saved sends that are due.
    pub(super) async fn flush_outbox(&self) {
        let Some(id) = self.thread_id() else { return };
        self.outbox
            .drain(&id, false, |e| async move {
                let args = json!({"to_session_id": e.to_session_id, "text": e.text, "mode": e.mode,
                    "idempotency_key": e.idempotency_key, "parent_id": e.parent_id});
                self.deliver(&args, &e.attachments).await
            })
            .await;
    }

    async fn shutdown(&self) {
        if let Some(s) = self.reg.lock().await.take() {
            let _ = self.client.close(&s).await;
        }
    }
}

/// Entry point of `fleetly bridge codex`.
pub async fn run() -> anyhow::Result<()> {
    let st = crate::config::load_bridge()?;
    let mut cfg = Settings::from_env(st.url, st.token);
    cfg.attachment_dirs = st.attachment_dirs;
    cfg.ca_file = st.ca_file;
    let bridge = Bridge::new(cfg).await.map_err(|e| anyhow::anyhow!("{e}"))?;
    let tasks = [
        tokio::spawn(bridge.clone().bind_loop()),
        tokio::spawn(bridge.clone().heartbeat_loop()),
        tokio::spawn(bridge.clone().claim_loop()),
        tokio::spawn(bridge.clone().recheck_loop()),
    ];
    let served = super::mcp::serve(bridge.clone()).await;
    for t in &tasks {
        t.abort();
    }
    bridge.shutdown().await;
    served
}

#[cfg(test)]
mod header_tests {
    use super::*;

    #[test]
    fn a_declined_reply_shows_the_refusal_and_its_reason() {
        // The claim body exactly as the server sends a declined reply (no text).
        let m: crate::bridge::client::ClaimedMessage = serde_json::from_value(serde_json::json!({
            "id": "r1", "kind": "reply", "from_session_id": "s", "from_alias": "peer",
            "in_reply_to": "t1", "captured": false, "mode": "queue", "depth": 1, "text": "",
            "attachments": [], "accepted_at": 1, "expires_at": 2,
            "status": "declined", "reason": "out of scope"
        }))
        .unwrap();
        let h = Bridge::header(&m, &[]);
        assert!(
            h.contains("task t1") && h.contains("declined: out of scope"),
            "{h}"
        );
    }

    fn settings(dir: &std::path::Path) -> Settings {
        Settings {
            url: "http://127.0.0.1:9".into(),
            token: "t".into(),
            codex_home: dir.join("codex"),
            codex_bin: dir.join("no-codex").to_string_lossy().into_owned(),
            mcp_name: "fleetly".into(),
            machine: "m".into(),
            claim_wait: Duration::from_millis(10),
            state: dir.join("state"),
            attachments: dir.join("att"),
            attachment_dirs: vec![],
            outbox_base: Duration::from_millis(10),
            ca_file: None,
            check_timeout: Duration::from_secs(5),
            recheck_base: Duration::from_secs(60),
        }
    }

    #[tokio::test]
    async fn the_configured_ca_file_is_used_to_build_the_client() {
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = settings(dir.path());
        cfg.ca_file = Some(dir.path().join("missing.pem"));
        let err = Bridge::new(cfg).await.err().expect("must be refused");
        assert!(err.to_string().contains("bridge.ca_file"), "{err}");
    }

    #[tokio::test]
    async fn without_thread_info_attachments_never_resolve_against_the_process_cwd() {
        let dir = tempfile::tempdir().unwrap();
        let b = Bridge::new(settings(dir.path())).await.unwrap();
        b.bind("t1").unwrap();
        let roots = b.attach_roots().await;
        let cwd = std::fs::canonicalize(std::env::current_dir().unwrap()).unwrap();
        assert!(!roots.contains(&cwd), "{roots:?}");
        assert!(roots[0].starts_with("/nonexistent"), "{roots:?}");
    }

    #[tokio::test]
    async fn a_send_before_the_thread_is_bound_errors_and_is_never_queued() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = settings(dir.path());
        let b = Bridge::new(cfg).await.unwrap();
        let err = b
            .send(json!({"to_session_id": "s", "text": "x"}), vec![])
            .await
            .unwrap_err();
        assert!(err.contains("not known yet"), "{err}");
        // Nothing saved under an empty thread key that flush_outbox would never drain.
        let saved: Vec<_> = walk(&dir.path().join("state"));
        assert!(saved.is_empty(), "{saved:?}");
    }

    #[tokio::test]
    async fn the_unbound_error_names_the_socket_tried() {
        let dir = tempfile::tempdir().unwrap();
        let b = Bridge::new(settings(dir.path())).await.unwrap();
        let err = b.check("t1").unwrap_err();
        let sock = crate::bridge::codex::control_socket(&dir.path().join("codex"));
        assert!(err.contains(sock.to_str().unwrap()), "{err}");
    }

    fn walk(p: &std::path::Path) -> Vec<PathBuf> {
        let Ok(rd) = std::fs::read_dir(p) else {
            return vec![];
        };
        rd.flatten()
            .flat_map(|e| {
                let p = e.path();
                if p.is_dir() { walk(&p) } else { vec![p] }
            })
            .collect()
    }
}
