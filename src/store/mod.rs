//! SQLite store: one writer connection, WAL, `synchronous=FULL`, domain SQL only.
//!
//! Every operation first runs a committed sweep (expiry, lease timeouts) and then
//! its own `BEGIN IMMEDIATE` transaction, so the 7-day expiry is enforced at
//! read, claim and dispatch time even if no periodic cleanup ran.

mod attachments;
mod delivery;
mod messages;
pub(crate) mod rules;
mod status;
#[cfg(test)]
mod tests;

use crate::domain::{
    Activation, Activity, Capability, Clock, Error, ErrorCode, MessageId, Presence, Result,
    SessionId, SessionMode,
};
use rusqlite::{Connection, OptionalExtension, Transaction, TransactionBehavior, params};
use rusqlite_migration::{M, Migrations};
use std::fs::File;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex, PoisonError};
use std::time::Duration;

pub use attachments::{AttachmentRef, Download, Staged};
pub use delivery::{Attempt, Claim, Report, ReportKind, Transition};
pub use messages::{Accepted, MessageView, ReplyRequest, SendRequest, Status};
pub use status::{SessionStatus, StatusReport};

/// Minimum SQLite version (user decision of 2026-12-10).
const MIN_SQLITE_VERSION: i32 = 3_054_000;
/// Delegation chains: a top-level task is hop 1, the sixth hop is rejected.
pub const MAX_DELEGATION_DEPTH: i64 = 5;

static MIGRATIONS: LazyLock<Migrations<'static>> = LazyLock::new(|| {
    Migrations::new(vec![
        M::up(include_str!("schema.sql")),
        M::up(include_str!("schema_2.sql")),
        M::up(include_str!("schema_3.sql")),
        M::up(include_str!("schema_4.sql")),
        M::up(include_str!("schema_5.sql")).foreign_key_check(),
    ])
});

#[derive(Debug, Clone)]
pub struct Config {
    pub data_dir: PathBuf,
    pub max_attachment_bytes: u64,
    /// Largest accepted message text (256 KiB).
    pub max_body_bytes: u64,
    /// Largest JSON request body, for the HTTP layer to enforce (1 MiB).
    pub max_request_bytes: u64,
    /// Most attachments on one message.
    pub max_attachments: usize,
    /// Sum of all attachment sizes of one message.
    pub max_total_attachment_bytes: u64,
    /// How long state rows, closed sessions and audit events outlive their terminal state.
    pub metadata_retention: Duration,
    /// Lifetime of a message body, counted from commit.
    pub ttl: Duration,
    /// How long an adapter keeps a claim or a session lease without renewing.
    pub lease: Duration,
    /// How long `dispatching` may stay silent before it becomes `unknown`.
    pub dispatch_timeout: Duration,
    /// Keep-alive interval the bridge is told to use.
    pub heartbeat: Duration,
    /// How long an upload may wait to be referenced by a message.
    pub staging_ttl: Duration,
    /// Tasks accepted per hour from one session to one other session.
    pub quota_pair_per_hour: u32,
    /// Tasks accepted per hour from one session.
    pub quota_session_per_hour: u32,
    /// Transient rejections of one message before it becomes `rejected`.
    pub max_transient_rejections: u32,
}

impl Config {
    pub fn new(data_dir: impl Into<PathBuf>) -> Self {
        Self {
            data_dir: data_dir.into(),
            max_attachment_bytes: 25 * 1024 * 1024,
            max_body_bytes: 256 * 1024,
            max_request_bytes: 1024 * 1024,
            max_attachments: 10,
            max_total_attachment_bytes: 100 * 1024 * 1024,
            metadata_retention: Duration::from_secs(30 * 24 * 3600),
            ttl: Duration::from_secs(7 * 24 * 3600),
            lease: Duration::from_secs(30),
            dispatch_timeout: Duration::from_secs(120),
            heartbeat: Duration::from_secs(10),
            staging_ttl: Duration::from_secs(3600),
            quota_pair_per_hour: 20,
            quota_session_per_hour: 100,
            max_transient_rejections: 5,
        }
    }
}

pub(crate) fn ms(d: Duration) -> i64 {
    i64::try_from(d.as_millis()).unwrap_or(i64::MAX)
}

/// Everything a bridge declares when it registers a session.
#[derive(Debug, Clone)]
pub struct RegisterRequest {
    pub harness: String,
    pub machine: String,
    pub alias: String,
    /// Harness-provided id (Claude `sessionId`, Codex thread id): a label, never proof of identity.
    pub external_id: String,
    /// Unknown capability labels are ignored.
    pub capabilities: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Session {
    pub id: SessionId,
    pub alias: String,
    pub harness: String,
    pub machine: String,
    pub generation: i64,
    pub lease_expires_at: i64,
    pub capabilities: Vec<Capability>,
    pub activity: Activity,
    pub mode: SessionMode,
    pub last_seen_at: Option<i64>,
    pub closed_at: Option<i64>,
}

impl Session {
    pub fn can(&self, c: Capability) -> bool {
        self.capabilities.contains(&c)
    }

    /// Automatic only when the bridge can wake the session and the mode accepts delivery.
    pub fn activation(&self) -> Activation {
        if self.can(Capability::WakeIdle) && self.mode == SessionMode::Accept {
            Activation::Automatic
        } else {
            Activation::Manual
        }
    }

    pub fn presence(&self, now: i64) -> Presence {
        if self.closed_at.is_some() {
            Presence::Offline
        } else if self.lease_expires_at > now {
            Presence::Online
        } else {
            Presence::Unknown
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Registration {
    pub session: Session,
    /// Shown once: only its SHA-256 is stored.
    pub token: String,
    pub activation: Activation,
    pub lease_ms: i64,
    pub heartbeat_ms: i64,
}

/// Filters of `list_sessions`; `None` means no filter.
#[derive(Debug, Clone)]
pub struct SessionFilter {
    pub machine: Option<String>,
    pub harness: Option<String>,
    /// Case-insensitive (ASCII) substring of the alias.
    pub alias: Option<String>,
    pub presence: Option<Presence>,
    pub capability: Option<Capability>,
    pub cursor: Option<String>,
    pub limit: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Heartbeat {
    pub lease_expires_at: i64,
    pub heartbeat_ms: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct InstallationInfo {
    pub name: String,
    pub created_at: i64,
    pub revoked_at: Option<i64>,
}

/// The authenticated session behind a token. Never built from caller-supplied ids.
pub(crate) struct Caller {
    pub session: Session,
    /// Generation the presented token was issued for (older than the session's after a rebind).
    pub token_generation: i64,
}

const SECRET_LEN: usize = 32;

pub struct Store {
    conn: Mutex<Connection>,
    /// Read-only connection (WAL readers never block the writer): cheap checks that must not
    /// queue behind the single writer, such as "is this token known at all".
    reader: Mutex<Connection>,
    pub(crate) cfg: Config,
    clock: Arc<dyn Clock>,
    /// Keys the request fingerprints; see `load_secret`.
    pub(crate) secret: [u8; SECRET_LEN],
    /// Exclusive lock on `<data_dir>/fleetly.lock`, held until the store is dropped.
    _lock: File,
}

/// Per-transaction context handed to operations.
pub(crate) struct Ctx<'a> {
    pub tx: &'a Transaction<'a>,
    pub now: i64,
    pub cfg: &'a Config,
    /// Attachment hashes to garbage-collect after the transaction ends.
    pub gc: Vec<String>,
}

impl Ctx<'_> {
    /// Audit event in the same transaction. Metadata only, never content.
    pub fn audit(
        &self,
        operation: &str,
        principal: Option<&SessionId>,
        message: Option<&MessageId>,
        target: Option<&SessionId>,
        result: &str,
    ) -> Result<()> {
        self.tx.execute(
            "INSERT INTO audit_events (at, operation, principal, message_id, target, result) VALUES (?, ?, ?, ?, ?, ?)",
            params![self.now, operation, principal, message, target, result],
        )?;
        Ok(())
    }

    pub fn session(&self, id: &SessionId) -> Result<Option<Session>> {
        Ok(self
            .tx
            .query_row(
                &format!("SELECT {SESSION_COLS} FROM sessions WHERE id = ?"),
                [id],
                map_session,
            )
            .optional()?)
    }

    pub fn require_session(&self, id: &SessionId) -> Result<Session> {
        self.session(id)?
            .ok_or_else(|| Error::new(ErrorCode::UnavailableOrForbidden, "session not available"))
    }

    /// Resolve a session token to its session. The current generation of an open session
    /// always works; a superseded or closed one only when `allow_superseded` (late reports).
    /// A revoked installation never works.
    pub fn authenticate(&self, token: &str, allow_superseded: bool) -> Result<Caller> {
        let row: Option<(SessionId, i64, Option<i64>)> = self
            .tx
            .query_row(
                "SELECT t.session_id, t.generation, i.revoked_at FROM session_tokens t
                 JOIN sessions s ON s.id = t.session_id
                 JOIN installations i ON i.id = s.installation_id WHERE t.token_hash = ?",
                [hash_token(token)],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()?;
        let Some((id, generation, revoked)) = row else {
            return Err(Error::new(ErrorCode::Unauthenticated, "unknown token"));
        };
        let session = self.require_session(&id)?;
        let current = generation == session.generation && session.closed_at.is_none();
        if revoked.is_some() || (!current && !allow_superseded) {
            return Err(Error::new(
                ErrorCode::StaleGeneration,
                "session token is no longer current",
            ));
        }
        Ok(Caller {
            session,
            token_generation: generation,
        })
    }

    /// Like `authenticate` for current tokens, plus a live session lease.
    pub fn authenticate_live(&self, token: &str) -> Result<Caller> {
        let c = self.authenticate(token, false)?;
        if c.session.lease_expires_at <= self.now {
            return Err(Error::new(
                ErrorCode::StaleGeneration,
                "session lease expired; register again",
            ));
        }
        Ok(c)
    }

    /// Mark attachment rows deleted; bytes are removed after commit.
    pub fn drop_content(&mut self, id: &MessageId) -> Result<()> {
        let mut st = self.tx.prepare(
            "UPDATE attachments SET deleted_at = ? WHERE message_id = ? AND deleted_at IS NULL RETURNING sha256",
        )?;
        let hashes: Vec<String> = st
            .query_map(params![self.now, id], |r| r.get(0))?
            .collect::<std::result::Result<_, _>>()?;
        self.gc.extend(hashes);
        Ok(())
    }
}

const SESSION_COLS: &str = "id, alias, harness, machine, generation, lease_expires_at, capabilities, activity, mode, last_seen_at, closed_at";

fn map_session(r: &rusqlite::Row<'_>) -> rusqlite::Result<Session> {
    let caps: String = r.get(6)?;
    Ok(Session {
        id: r.get(0)?,
        alias: r.get::<_, Option<String>>(1)?.unwrap_or_default(),
        harness: r.get(2)?,
        machine: r.get(3)?,
        generation: r.get(4)?,
        lease_expires_at: r.get(5)?,
        capabilities: caps.split(',').filter_map(Capability::parse).collect(),
        activity: r.get(7)?,
        mode: r.get(8)?,
        last_seen_at: r.get(9)?,
        closed_at: r.get(10)?,
    })
}

const B64: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";

/// Unpadded base64url; 32 bytes give the 43 characters of the contract's tokens.
fn base64url(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for c in bytes.chunks(3) {
        let n = c
            .iter()
            .enumerate()
            .fold(0u32, |a, (i, b)| a | u32::from(*b) << (16 - 8 * i));
        for i in 0..=c.len() {
            out.push(char::from(B64[(n >> (18 - 6 * i) & 63) as usize]));
        }
    }
    out
}

/// `prefix` plus 43 random base64url characters.
pub(crate) fn new_token(prefix: &str) -> Result<String> {
    let mut b = [0u8; 32];
    getrandom::fill(&mut b)
        .map_err(|e| Error::new(ErrorCode::InternalError, format!("no randomness: {e}")))?;
    Ok(format!("{prefix}{}", base64url(&b)))
}

/// Only this hash of a token, verifier or installation token is ever stored.
pub(crate) fn hash_token(token: &str) -> String {
    attachments::sha256_hex(token.as_bytes())
}

fn check_len(what: &str, v: &str, max: usize) -> Result<()> {
    if v.is_empty() || v.chars().count() > max {
        return Err(Error::new(
            ErrorCode::InvalidRequest,
            format!("{what} must have 1 to {max} characters"),
        ));
    }
    Ok(())
}

impl Store {
    /// Open (creating if needed) the database in `cfg.data_dir`, migrate it, verify
    /// integrity and mark any `dispatching` leftovers of a previous run as `unknown`.
    pub fn open(cfg: Config, clock: Arc<dyn Clock>) -> Result<Self> {
        let started = std::time::SystemTime::now();
        {
            use std::os::unix::fs::DirBuilderExt;
            std::fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(cfg.data_dir.join("attachments"))?;
        }
        // Before anything is written: an existing directory from an older run may be open.
        let mut loosened = secure_data_dir(&cfg.data_dir)?;
        let lock = lock_data_dir(&cfg.data_dir)?;
        attachments::remove_stale_temp_files(&cfg.data_dir, started)?;
        let secret = load_secret(&cfg.data_dir)?;
        // Created here with 0600 so SQLite (which gives -wal and -shm the same mode) never
        // makes it readable by others, whatever the umask.
        {
            use std::os::unix::fs::OpenOptionsExt;
            std::fs::OpenOptions::new()
                .create(true)
                .truncate(false)
                .write(true)
                .mode(0o600)
                .open(cfg.data_dir.join("fleetly.db"))?;
        }
        let mut conn = Connection::open(cfg.data_dir.join("fleetly.db"))?;
        if rusqlite::version_number() < MIN_SQLITE_VERSION {
            return Err(Error::new(
                ErrorCode::StorageUnavailable,
                format!(
                    "SQLite {} is older than the required 3.54",
                    rusqlite::version()
                ),
            ));
        }
        conn.busy_timeout(Duration::from_secs(10))?;
        let mode: String =
            conn.pragma_update_and_check(None, "journal_mode", "WAL", |r| r.get(0))?;
        if !mode.eq_ignore_ascii_case("wal") {
            return Err(Error::new(
                ErrorCode::StorageUnavailable,
                format!("journal_mode is {mode}, not wal"),
            ));
        }
        conn.pragma_update(None, "synchronous", "FULL")?;
        // Off while migrating (table rebuilds), on right after.
        conn.pragma_update(None, "foreign_keys", "OFF")?;
        // After a checkpoint the WAL file shrinks back to this size instead of keeping its peak.
        conn.pragma_update(None, "journal_size_limit", 1 << 20)?;
        // Overwrite deleted bodies with zeros so picked-up text does not linger in free pages.
        conn.pragma_update(None, "secure_delete", "ON")?;
        let check: String = conn.query_row("PRAGMA integrity_check", [], |r| r.get(0))?;
        if check != "ok" {
            return Err(Error::new(
                ErrorCode::StorageUnavailable,
                format!("integrity_check failed: {check}"),
            ));
        }
        MIGRATIONS
            .to_latest(&mut conn)
            .map_err(|e| Error::new(ErrorCode::StorageUnavailable, e.to_string()))?;
        conn.pragma_update(None, "foreign_keys", "ON")?;
        loosened += secure_data_dir(&cfg.data_dir)?;
        if loosened > 0 {
            tracing::warn!(
                paths = loosened,
                "data directory had loose permissions; tightened to owner-only"
            );
        }
        let reader = Connection::open_with_flags(
            cfg.data_dir.join("fleetly.db"),
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )?;
        reader.busy_timeout(Duration::from_secs(10))?;
        let store = Self {
            conn: Mutex::new(conn),
            reader: Mutex::new(reader),
            cfg,
            clock,
            secret,
            _lock: lock,
        };
        store.write(|ctx| {
            // A restart cannot prove what happened after the durable `dispatching` ack.
            let n = ctx.tx.execute(
                "UPDATE messages SET delivery_state = 'unknown', reason = 'server_restart' WHERE delivery_state = 'dispatching'",
                [],
            )?;
            if n > 0 {
                ctx.audit("recover_dispatching", None, None, None, "unknown")?;
            }
            Ok(())
        })?;
        Ok(store)
    }

    /// Whether the store ever issued `token` (session or installation), read-only.
    pub fn token_is_known(&self, token: &str) -> Result<bool> {
        let conn = self.reader.lock().unwrap_or_else(PoisonError::into_inner);
        Ok(conn.query_row(
            "SELECT EXISTS (SELECT 1 FROM session_tokens WHERE token_hash = ?1)
                 OR EXISTS (SELECT 1 FROM installations WHERE token_hash = ?1)",
            [hash_token(token)],
            |r| r.get::<_, bool>(0),
        )?)
    }

    /// Like `write` for an operation that starts by resolving `token`: a token the store has
    /// never issued is refused on the read-only connection, so a bogus one cannot occupy
    /// the single writer (nor trigger the sweep). Revocation and generation stay in `authenticate`.
    pub(crate) fn write_for<T>(
        &self,
        token: &str,
        f: impl FnOnce(&mut Ctx<'_>) -> Result<T>,
    ) -> Result<T> {
        let known = self.token_is_known(token)?;
        if !known {
            return Err(Error::new(ErrorCode::Unauthenticated, "unknown token"));
        }
        self.write(f)
    }

    /// Run `f` in an immediate transaction after a committed sweep.
    pub(crate) fn write<T>(&self, f: impl FnOnce(&mut Ctx<'_>) -> Result<T>) -> Result<T> {
        let mut conn = self.conn.lock().unwrap_or_else(PoisonError::into_inner);
        let now = self.clock.now_ms();
        let mut gc = Vec::new();
        run(&mut conn, now, &self.cfg, &mut gc, sweep)?;
        let res = run(&mut conn, now, &self.cfg, &mut gc, f);
        // The operation is already committed here; a failed cleanup is reported to the
        // caller, whose retry is safe because every operation is idempotent.
        let cleaned = attachments::collect_garbage(&conn, &self.cfg.data_dir, &gc);
        let out = res?;
        cleaned?;
        Ok(out)
    }

    /// The store's clock, so callers derive presence with the same time base.
    pub fn now_ms(&self) -> i64 {
        self.clock.now_ms()
    }

    /// The session behind `token` (current generation only).
    pub fn session(&self, token: &str) -> Result<Session> {
        self.write_for(token, |ctx| Ok(ctx.authenticate(token, false)?.session))
    }

    /// Create an installation and return its token, which is shown only now.
    pub fn create_installation(&self, name: &str) -> Result<String> {
        check_len("installation name", name, 64)?;
        let token = new_token("flt_")?;
        self.write(|ctx| {
            let n = ctx.tx.execute(
                "INSERT INTO installations (id, name, token_hash, created_at) VALUES (?, ?, ?, ?)
                 ON CONFLICT DO NOTHING",
                params![SessionId::generate(), name, hash_token(&token), ctx.now],
            )?;
            if n == 0 {
                return Err(Error::new(
                    ErrorCode::InvalidRequest,
                    "installation name already exists",
                ));
            }
            ctx.audit("create_installation", None, None, None, "ok")?;
            Ok(token.clone())
        })
    }

    pub fn list_installations(&self) -> Result<Vec<InstallationInfo>> {
        self.write(|ctx| {
            let mut st = ctx.tx.prepare(
                "SELECT name, created_at, revoked_at FROM installations ORDER BY created_at, name",
            )?;
            let rows = st.query_map([], |r| {
                Ok(InstallationInfo {
                    name: r.get(0)?,
                    created_at: r.get(1)?,
                    revoked_at: r.get(2)?,
                })
            })?;
            Ok(rows.collect::<std::result::Result<_, _>>()?)
        })
    }

    /// Revoke an installation: its token and every session token issued under it stop
    /// working at once, and its sessions close.
    pub fn revoke_installation(&self, name: &str) -> Result<()> {
        self.write(|ctx| {
            let id: Option<String> = ctx
                .tx
                .query_row(
                    "UPDATE installations SET revoked_at = ? WHERE name = ? AND revoked_at IS NULL RETURNING id",
                    params![ctx.now, name],
                    |r| r.get(0),
                )
                .optional()?;
            let Some(id) = id else {
                // Revoking twice stays a no-op; a name nobody ever had is an error.
                let known = ctx.tx.query_row(
                    "SELECT EXISTS (SELECT 1 FROM installations WHERE name = ?)",
                    [name],
                    |r| r.get::<_, bool>(0),
                )?;
                return if known {
                    Ok(())
                } else {
                    Err(Error::new(
                        ErrorCode::UnavailableOrForbidden,
                        format!("no installation named {name}"),
                    ))
                };
            };
            let sessions: Vec<SessionId> = {
                let mut st = ctx.tx.prepare(
                    "UPDATE sessions SET closed_at = ?1, lease_expires_at = ?1, activity = 'unknown'
                     WHERE installation_id = ?2 AND closed_at IS NULL RETURNING id",
                )?;
                st.query_map(params![ctx.now, id], |r| r.get(0))?
                    .collect::<std::result::Result<_, _>>()?
            };
            for s in &sessions {
                invalidate_attempts(ctx, s, "session_closed")?;
            }
            ctx.audit("revoke_installation", None, None, None, "ok")
        })
    }

    /// Register or rebind a session (docs/api.md section 4.2). The registration key is
    /// `(installation, harness, external_id)`; a live lease is never displaced.
    pub fn register(&self, installation_token: &str, req: RegisterRequest) -> Result<Registration> {
        check_len("harness", &req.harness, 32)?;
        if !req
            .harness
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' || c == '_')
        {
            return Err(Error::new(
                ErrorCode::InvalidRequest,
                "harness must be a lowercase label",
            ));
        }
        check_len("machine", &req.machine, 128)?;
        check_len("alias", &req.alias, 256)?;
        check_len("external_id", &req.external_id, 256)?;
        let mut caps: Vec<Capability> = req
            .capabilities
            .iter()
            .filter_map(|c| Capability::parse(c))
            .collect();
        caps.sort_by_key(|c| c.as_str());
        caps.dedup();
        let caps_text = caps
            .iter()
            .map(|c| c.as_str())
            .collect::<Vec<_>>()
            .join(",");
        let token = new_token("fls_")?;
        self.write_for(installation_token, |ctx| {
            let inst: Option<(String, Option<i64>)> = ctx
                .tx
                .query_row(
                    "SELECT id, revoked_at FROM installations WHERE token_hash = ?",
                    [hash_token(installation_token)],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional()?;
            let Some((installation, None)) = inst else {
                return Err(Error::new(ErrorCode::Unauthenticated, "unknown or revoked installation token"));
            };
            let existing: Option<(SessionId, i64, i64, Option<i64>)> = ctx
                .tx
                .query_row(
                    "SELECT id, generation, lease_expires_at, closed_at FROM sessions
                     WHERE installation_id = ? AND harness = ? AND external_id = ?",
                    params![installation, req.harness, req.external_id],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
                )
                .optional()?;
            let lease = rules::deadline(ctx.now, ms(ctx.cfg.lease));
            let id = match existing {
                None => {
                    let id = SessionId::generate();
                    ctx.tx.execute(
                        "INSERT INTO sessions (id, alias, harness, machine, generation, lease_expires_at, created_at,
                                               installation_id, external_id, capabilities, activity, last_seen_at)
                         VALUES (?, ?, ?, ?, 1, ?, ?, ?, ?, ?, 'unknown', ?)",
                        params![id, req.alias, req.harness, req.machine, lease, ctx.now, installation, req.external_id, caps_text, ctx.now],
                    )?;
                    id
                }
                Some((id, generation, lease_at, closed)) => {
                    if closed.is_none() && lease_at > ctx.now {
                        return Err(Error::new(ErrorCode::SessionLeaseHeld, "another bridge holds a live lease on this session")
                            .retry_after(lease_at - ctx.now));
                    }
                    ctx.tx.execute(
                        "UPDATE sessions SET generation = ?, alias = ?, machine = ?, capabilities = ?, activity = 'unknown',
                                lease_expires_at = ?, closed_at = NULL, last_seen_at = ? WHERE id = ?",
                        params![generation + 1, req.alias, req.machine, caps_text, lease, ctx.now, id],
                    )?;
                    invalidate_attempts(ctx, &id, "session_rebound")?;
                    id
                }
            };
            let session = ctx.require_session(&id)?;
            ctx.tx.execute(
                "INSERT INTO session_tokens (token_hash, session_id, generation) VALUES (?, ?, ?)",
                params![hash_token(&token), id, session.generation],
            )?;
            ctx.audit("register", Some(&id), None, None, &format!("generation={}", session.generation))?;
            Ok(Registration {
                activation: session.activation(),
                session,
                token: token.clone(),
                lease_ms: ms(ctx.cfg.lease),
                heartbeat_ms: ms(ctx.cfg.heartbeat),
            })
        })
    }

    /// Keep-alive: extends the session lease and the lease of every claimed attempt of the
    /// current generation, and stores alias and activity. Replaces any separate renew.
    pub fn heartbeat(&self, token: &str, alias: &str, activity: Activity) -> Result<Heartbeat> {
        check_len("alias", alias, 256)?;
        self.write_for(token, |ctx| {
            let c = ctx.authenticate(token, false)?;
            let lease = rules::deadline(ctx.now, ms(ctx.cfg.lease));
            ctx.tx.execute(
                "UPDATE sessions SET alias = ?, activity = ?, lease_expires_at = ?, last_seen_at = ? WHERE id = ?",
                params![alias, activity, lease, ctx.now, c.session.id],
            )?;
            ctx.tx.execute(
                "UPDATE messages SET claim_expires_at = ? WHERE to_session = ? AND delivery_state = 'claimed' AND attempt_generation = ?",
                params![lease, c.session.id, c.session.generation],
            )?;
            Ok(Heartbeat { lease_expires_at: lease, heartbeat_ms: ms(ctx.cfg.heartbeat) })
        })
    }

    /// Explicit close: the lease ends now and open attempts are invalidated.
    pub fn close_session(&self, token: &str) -> Result<()> {
        self.write_for(token, |ctx| {
            let c = ctx.authenticate(token, false)?;
            let id = c.session.id;
            ctx.tx.execute(
                "UPDATE sessions SET lease_expires_at = ?1, closed_at = ?1, activity = 'unknown' WHERE id = ?2",
                params![ctx.now, id],
            )?;
            invalidate_attempts(ctx, &id, "session_closed")?;
            ctx.audit("close_session", Some(&id), None, None, "ok")
        })
    }

    /// Discover sessions for any current session token (docs/api.md section 12.1). Closed
    /// sessions are listed only when `presence: offline` is asked for. Pages are ordered by
    /// id; the cursor is the last id of the previous page. Returns the caller's id too.
    pub fn list_sessions(
        &self,
        token: &str,
        filter: &SessionFilter,
    ) -> Result<(Vec<Session>, Option<String>, SessionId)> {
        if !(1..=200).contains(&filter.limit) {
            return Err(Error::new(
                ErrorCode::InvalidRequest,
                "limit must be between 1 and 200",
            ));
        }
        self.write_for(token, |ctx| {
            let me = ctx.authenticate(token, false)?.session.id;
            let mut st = ctx.tx.prepare(&format!(
                "SELECT {SESSION_COLS} FROM sessions
                 WHERE (?1 IS NULL OR machine = ?1) AND (?2 IS NULL OR harness = ?2)
                   AND (?3 IS NULL OR instr(lower(alias), lower(?3)) > 0)
                   AND (CASE ?4 WHEN 'online' THEN closed_at IS NULL AND lease_expires_at > ?6
                                WHEN 'unknown' THEN closed_at IS NULL AND lease_expires_at <= ?6
                                WHEN 'offline' THEN closed_at IS NOT NULL
                                ELSE closed_at IS NULL END)
                   AND (?5 IS NULL OR instr(',' || capabilities || ',', ',' || ?5 || ',') > 0)
                   AND (?7 IS NULL OR id > ?7)
                 ORDER BY id LIMIT ?8"
            ))?;
            let mut rows = st
                .query_map(
                    params![
                        filter.machine,
                        filter.harness,
                        filter.alias,
                        filter.presence.map(Presence::as_str),
                        filter.capability.map(Capability::as_str),
                        ctx.now,
                        filter.cursor,
                        filter.limit + 1
                    ],
                    map_session,
                )?
                .collect::<std::result::Result<Vec<_>, _>>()?;
            let next = if rows.len() > filter.limit as usize {
                rows.truncate(filter.limit as usize);
                rows.last().map(|s| s.id.as_str().to_owned())
            } else {
                None
            };
            Ok((rows, next, me))
        })
    }

    /// Change what the calling session accepts (`accept`, `mailbox_only`, `closed`).
    pub fn set_mode(&self, token: &str, mode: SessionMode) -> Result<()> {
        self.write_for(token, |ctx| {
            let c = ctx.authenticate(token, false)?;
            ctx.tx.execute(
                "UPDATE sessions SET mode = ? WHERE id = ?",
                params![mode, c.session.id],
            )?;
            ctx.audit("set_mode", Some(&c.session.id), None, None, mode.as_str())
        })
    }

    /// Run the expiry and lease sweep now (every other operation also does).
    pub fn purge_expired(&self) -> Result<()> {
        self.write(|_| Ok(()))
    }

    /// Periodic maintenance: fold the WAL back and truncate it.
    pub fn checkpoint(&self) -> Result<()> {
        let conn = self.conn.lock().unwrap_or_else(PoisonError::into_inner);
        let (busy, log, done): (i64, i64, i64) =
            conn.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?))
            })?;
        if busy != 0 {
            // A reader held the WAL open past the busy timeout; the next period retries.
            tracing::debug!(log, done, "wal checkpoint was busy; WAL not truncated");
        }
        Ok(())
    }

    /// `(journal_mode, synchronous, foreign_keys)` of the writer connection, for health checks.
    pub fn sqlite_settings(&self) -> Result<(String, i64, i64)> {
        let conn = self.conn.lock().unwrap_or_else(PoisonError::into_inner);
        Ok((
            conn.query_row("PRAGMA journal_mode", [], |r| r.get(0))?,
            conn.query_row("PRAGMA synchronous", [], |r| r.get(0))?,
            conn.query_row("PRAGMA foreign_keys", [], |r| r.get(0))?,
        ))
    }

    pub fn attachment_path(&self, sha256: &str) -> PathBuf {
        self.cfg.data_dir.join("attachments").join(sha256)
    }
}

fn run<T>(
    conn: &mut Connection,
    now: i64,
    cfg: &Config,
    gc: &mut Vec<String>,
    f: impl FnOnce(&mut Ctx<'_>) -> Result<T>,
) -> Result<T> {
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let mut ctx = Ctx {
        tx: &tx,
        now,
        cfg,
        gc: Vec::new(),
    };
    let res = f(&mut ctx);
    gc.append(&mut ctx.gc);
    let out = res?;
    tx.commit()?;
    Ok(out)
}

/// Claimed attempts go back to the queue; dispatching ones become uncertain.
fn invalidate_attempts(ctx: &Ctx<'_>, session: &SessionId, reason: &str) -> Result<()> {
    ctx.tx
        .execute(SQL_INVALIDATE_ATTEMPTS, params![session, reason])?;
    Ok(())
}

pub(crate) const SQL_INVALIDATE_ATTEMPTS: &str =
    "UPDATE messages SET claim_expires_at = NULL, reason = ?2,
        delivery_state = CASE delivery_state WHEN 'claimed' THEN 'pending' ELSE 'unknown' END
     WHERE to_session = ?1 AND delivery_state IN ('claimed', 'dispatching')";
pub(crate) const SQL_EXPIRE_BODIES: &str = "UPDATE messages SET
        delivery_state = CASE WHEN delivery_state IN ('pending', 'claimed') THEN 'expired' ELSE delivery_state END,
        claim_expires_at = CASE WHEN delivery_state IN ('pending', 'claimed') THEN NULL ELSE claim_expires_at END,
        body = NULL,
        body_deleted_at = COALESCE(body_deleted_at, ?1),
        body_deleted_reason = COALESCE(body_deleted_reason, 'expired'),
        settled_at = COALESCE(settled_at, ?1)
     WHERE expires_at <= ?1 AND (body IS NOT NULL OR delivery_state IN ('pending', 'claimed'))
     RETURNING id, to_session";
pub(crate) const SQL_EXPIRE_STUCK_EXECUTIONS: &str =
    "UPDATE messages SET execution_state = 'unknown', settled_at = ?1
     WHERE expires_at <= ?1 AND execution_state IN ('running', 'awaiting_approval')";
pub(crate) const SQL_RELEASE_CLAIMS: &str =
    "UPDATE messages SET delivery_state = 'pending', claim_expires_at = NULL, reason = 'claim_expired'
     WHERE delivery_state = 'claimed' AND claim_expires_at <= ?";
pub(crate) const SQL_TIMEOUT_DISPATCHES: &str =
    "UPDATE messages SET delivery_state = 'unknown', claim_expires_at = NULL, reason = 'dispatch_timeout'
     WHERE delivery_state = 'dispatching' AND claim_expires_at <= ?";
pub(crate) const SQL_EXPIRE_ATTACHMENTS: &str = "UPDATE attachments SET deleted_at = ?1
     WHERE deleted_at IS NULL AND message_id IS NOT NULL
       AND EXISTS (SELECT 1 FROM messages m WHERE m.id = attachments.message_id AND m.expires_at <= ?1)
     RETURNING sha256";
pub(crate) const SQL_EXPIRE_STAGED: &str = "UPDATE attachments SET deleted_at = ?1
     WHERE message_id IS NULL AND deleted_at IS NULL AND staged_expires_at <= ?1 RETURNING sha256";
pub(crate) const SQL_CLOSE_IDLE_SESSIONS: &str = "UPDATE sessions SET closed_at = lease_expires_at
     WHERE closed_at IS NULL AND lease_expires_at <= ?
       AND NOT EXISTS (SELECT 1 FROM messages m WHERE m.to_session = sessions.id
                       AND m.delivery_state IN ('pending', 'claimed', 'dispatching'))";

/// Expire bodies (`now >= expires_at`) and time out claims and dispatches.
fn sweep(ctx: &mut Ctx<'_>) -> Result<()> {
    let expired: Vec<(MessageId, SessionId)> = {
        let mut st = ctx.tx.prepare(SQL_EXPIRE_BODIES)?;
        st.query_map([ctx.now], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<std::result::Result<_, _>>()?
    };
    for (id, to) in &expired {
        ctx.drop_content(id)?;
        ctx.audit("expire", None, Some(id), Some(to), "expired")?;
    }
    // Attachments outlive the body (until execution ends), but never the 7 days.
    for sql in [SQL_EXPIRE_ATTACHMENTS, SQL_EXPIRE_STAGED] {
        let hashes: Vec<String> = ctx
            .tx
            .prepare(sql)?
            .query_map([ctx.now], |r| r.get(0))?
            .collect::<std::result::Result<_, _>>()?;
        ctx.gc.extend(hashes);
    }
    // Work still open when its message expires will never be reported: the sender sees
    // `unknown`, and retention counts from now (not from the earlier delivery).
    expire_stuck_executions(ctx)?;
    let released = ctx.tx.execute(SQL_RELEASE_CLAIMS, [ctx.now])?;
    let uncertain = ctx.tx.execute(SQL_TIMEOUT_DISPATCHES, [ctx.now])?;
    if released + uncertain > 0 {
        ctx.audit(
            "lease_timeout",
            None,
            None,
            None,
            &format!("released={released} unknown={uncertain}"),
        )?;
    }
    purge_metadata(ctx)
}

fn expire_stuck_executions(ctx: &Ctx<'_>) -> Result<()> {
    let stuck = ctx.tx.execute(SQL_EXPIRE_STUCK_EXECUTIONS, [ctx.now])?;
    if stuck > 0 {
        ctx.audit(
            "expire",
            None,
            None,
            None,
            &format!("stuck_executions={stuck}"),
        )?;
    }
    Ok(())
}

/// Rows deleted per sweep, so a long backlog never stalls one operation.
const PURGE_BATCH: i64 = 500;

pub(crate) const SQL_PURGE_MESSAGES: &str = "DELETE FROM messages WHERE id IN (
        SELECT m.id FROM messages m
        WHERE m.settled_at IS NOT NULL AND m.settled_at <= ?1
          AND m.expires_at <= ?2
          AND m.delivery_state IN ('delivered', 'expired', 'rejected', 'unknown')
          AND m.execution_state NOT IN ('running', 'awaiting_approval')
          AND NOT EXISTS (SELECT 1 FROM messages r WHERE r.kind = 'reply' AND r.in_reply_to = m.id)
        LIMIT ?3)";
pub(crate) const SQL_PURGE_SESSIONS: &str = "DELETE FROM sessions WHERE id IN (
        SELECT s.id FROM sessions s
        WHERE s.closed_at IS NOT NULL AND s.closed_at <= ?1
          AND NOT EXISTS (SELECT 1 FROM messages WHERE from_session = s.id)
          AND NOT EXISTS (SELECT 1 FROM messages WHERE to_session = s.id)
        LIMIT ?2)";
pub(crate) const SQL_PURGE_AUDIT: &str =
    "DELETE FROM audit_events WHERE id IN (SELECT id FROM audit_events WHERE at <= ?1 LIMIT ?2)";

/// Drop metadata `metadata_retention` after it settled. A message is kept while its
/// idempotency window is open (`expires_at` in the future: a replay of its key must still
/// find it), while work on it is open (`running`, `awaiting_approval`) and while its reply
/// row exists. Replies go first, so a task follows its reply in a later sweep. `unknown`
/// counts as settled once its body expired. Purging is not audited: it would never end.
fn purge_metadata(ctx: &Ctx<'_>) -> Result<()> {
    let cutoff = ctx.now.saturating_sub(ms(ctx.cfg.metadata_retention));
    ctx.tx
        .execute(SQL_PURGE_MESSAGES, params![cutoff, ctx.now, PURGE_BATCH])?;
    // A session idle for the whole retention period closes, then follows the usual purge.
    ctx.tx.execute(SQL_CLOSE_IDLE_SESSIONS, [cutoff])?;
    ctx.tx
        .execute(SQL_PURGE_SESSIONS, params![cutoff, PURGE_BATCH])?;
    ctx.tx.execute(
        "DELETE FROM attachments WHERE id IN (
            SELECT id FROM attachments WHERE message_id IS NULL AND deleted_at IS NOT NULL AND deleted_at <= ?1 LIMIT ?2)",
        params![cutoff, PURGE_BATCH],
    )?;
    ctx.tx
        .execute(SQL_PURGE_AUDIT, params![cutoff, PURGE_BATCH])?;
    Ok(())
}

/// Exclusive, non-blocking lock so two processes never write the same data directory.
fn lock_data_dir(dir: &Path) -> Result<File> {
    use std::os::unix::fs::OpenOptionsExt;
    let file = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .mode(0o600)
        .open(dir.join("fleetly.lock"))?;
    match file.try_lock() {
        Ok(()) => Ok(file),
        Err(std::fs::TryLockError::WouldBlock) => Err(Error::new(
            ErrorCode::StorageUnavailable,
            "data directory is in use by another fleetly process",
        )),
        Err(std::fs::TryLockError::Error(e)) => Err(e.into()),
    }
}

/// Server secret for request fingerprints (HMAC key), generated on first open and kept
/// in `<data_dir>/fleetly.key` with mode 0600. Losing it only makes replays of keys
/// created before the loss fail closed (`idempotency_conflict`) until those keys age out.
///
/// Migration of rows written before this key existed: their `request_hash` is a bare
/// SHA-256 and can never equal an HMAC, so replaying such a key conflicts instead of
/// returning the original message. Nothing was deployed before this change, so rows are
/// not rewritten; revisit if a release ever ships with the old fingerprint.
fn load_secret(dir: &Path) -> Result<[u8; SECRET_LEN]> {
    use std::io::{Read, Write};
    use std::os::unix::fs::OpenOptionsExt;
    let path = dir.join("fleetly.key");
    let mut bytes = Vec::new();
    match File::open(&path) {
        Ok(mut f) => {
            f.read_to_end(&mut bytes)?;
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e.into()),
    }
    // An empty key is what an older version left when it crashed between create and write.
    // Regenerating is safe: the key only fingerprints idempotency keys (see above), and the
    // data directory lock is held, so nobody else is reading it.
    if !bytes.is_empty() {
        return bytes.try_into().map_err(|_| {
            Error::new(
                ErrorCode::StorageUnavailable,
                format!(
                    "{} is corrupt (not {SECRET_LEN} bytes); stop fleetly and delete it, a new one is generated at the next start",
                    path.display()
                ),
            )
        });
    }
    let mut secret = [0u8; SECRET_LEN];
    getrandom::fill(&mut secret)
        .map_err(|e| Error::new(ErrorCode::StorageUnavailable, format!("no randomness: {e}")))?;
    // Temp file + fsync + rename: the key never exists half written.
    let tmp = dir.join("fleetly.key.tmp");
    let mut f = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(&tmp)?;
    f.write_all(&secret)?;
    f.sync_all()?;
    std::fs::rename(&tmp, &path)?;
    File::open(dir)?.sync_all()?;
    Ok(secret)
}

/// Owner-only modes, set explicitly because the process umask only ever removes bits from
/// the mode a file is created with and an older run may have left looser ones. Returns how
/// many paths had to be tightened. Missing optional files (`-wal`, `-shm`) are skipped.
fn secure_data_dir(dir: &Path) -> Result<usize> {
    use std::os::unix::fs::PermissionsExt;
    let mut changed = 0;
    let mut fix = |path: &Path, mode: u32| -> Result<()> {
        match std::fs::metadata(path) {
            Ok(m) if m.permissions().mode() & 0o777 != mode => {
                std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))?;
                changed += 1;
                Ok(())
            }
            Ok(_) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(e.into()),
        }
    };
    fix(dir, 0o700)?;
    for f in [
        "fleetly.db",
        "fleetly.db-wal",
        "fleetly.db-shm",
        "fleetly.lock",
        "fleetly.key",
    ] {
        fix(&dir.join(f), 0o600)?;
    }
    let att = dir.join("attachments");
    fix(&att, 0o700)?;
    for e in std::fs::read_dir(&att)? {
        fix(&e?.path(), 0o600)?;
    }
    Ok(changed)
}
