//! Acceptance, replies, mailbox reads and pickup acknowledgements. The sender of every
//! message is the session behind the token; no operation takes a caller-chosen `from`.

use super::attachments::{self, AttachmentRef};
use super::rules::{self, HOUR_MS};
use super::{Ctx, Session, Store, ms};
use crate::domain::{
    Activation, Activity, AttachmentId, Capability, DeliveryMode, DeliveryState, Error, ErrorCode,
    ExecutionState, Kind, MessageId, Presence, ReplyStatus, Result, SessionId, SessionMode,
    WaitReason,
};
use hmac::{Hmac, KeyInit, Mac};
use rusqlite::{OptionalExtension, Row, params};
use sha2::Sha256;

#[derive(Debug, Clone)]
pub struct SendRequest {
    pub to: SessionId,
    pub body: String,
    /// Staged uploads of the sending session, in order.
    pub attachments: Vec<AttachmentId>,
    pub idempotency_key: String,
    /// Behaviour when the target is busy; `Queue` by default.
    pub mode: DeliveryMode,
    /// Message (task or reply) addressed to the sender that this one follows; set by the
    /// bridge, never by the model. Drives the delegation depth.
    pub parent: Option<MessageId>,
}

impl SendRequest {
    pub fn new(to: &SessionId, body: &str, key: &str) -> Self {
        Self {
            to: to.clone(),
            body: body.to_owned(),
            attachments: Vec::new(),
            idempotency_key: key.to_owned(),
            mode: DeliveryMode::default(),
            parent: None,
        }
    }
}

#[derive(Debug, Clone)]
pub struct ReplyRequest {
    pub in_reply_to: MessageId,
    pub body: String,
    pub attachments: Vec<AttachmentId>,
    pub idempotency_key: String,
    pub status: ReplyStatus,
    /// Required (and only allowed) when `status` is `Declined`.
    pub reason: Option<String>,
}

impl ReplyRequest {
    pub fn answer(in_reply_to: &MessageId, body: &str, key: &str) -> Self {
        Self {
            in_reply_to: in_reply_to.clone(),
            body: body.to_owned(),
            attachments: Vec::new(),
            idempotency_key: key.to_owned(),
            status: ReplyStatus::Answered,
            reason: None,
        }
    }

    pub fn decline(in_reply_to: &MessageId, reason: &str, key: &str) -> Self {
        Self {
            status: ReplyStatus::Declined,
            reason: Some(reason.to_owned()),
            body: String::new(),
            ..Self::answer(in_reply_to, "", key)
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Accepted {
    pub message_id: MessageId,
    pub accepted_at: i64,
    pub expires_at: i64,
    /// True when an earlier identical request already created this message.
    pub duplicate: bool,
    /// `Manual` means the target has no automatic activation: shown to the sender as such.
    pub activation: Activation,
    pub depth: i64,
    pub wait_reason: Option<WaitReason>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MessageView {
    pub id: MessageId,
    pub kind: Kind,
    pub from: SessionId,
    pub from_alias: String,
    pub to: SessionId,
    pub in_reply_to: Option<MessageId>,
    pub captured: bool,
    /// Replies only.
    pub reply_status: Option<ReplyStatus>,
    pub depth: i64,
    pub mode: DeliveryMode,
    pub delivery: DeliveryState,
    pub execution: ExecutionState,
    pub attempt: i64,
    pub accepted_at: i64,
    pub expires_at: i64,
    /// `None` once picked up or expired.
    pub body: Option<String>,
    /// Last machine reason; for a declined reply, the reason given.
    pub reason: Option<String>,
    pub attachments: Vec<AttachmentRef>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Status {
    /// Without its text: status never shows the task body.
    pub message: MessageView,
    /// The single final reply, if any, shown separately from execution state. Its text is
    /// present only for the task's sender and only until pickup.
    pub reply: Option<MessageView>,
    pub reply_picked_up: bool,
    pub activation: Activation,
    pub wait_reason: Option<WaitReason>,
}

const COLS: &str = "id, kind, from_session, to_session, in_reply_to, depth, mode, delivery_state, \
                    execution_state, attempt, accepted_at, expires_at, body, \
                    CASE WHEN kind = 'reply' THEN decline_reason ELSE reason END, captured, reply_status, \
                    (SELECT alias FROM sessions WHERE id = from_session)";

fn map_view(r: &Row<'_>) -> rusqlite::Result<MessageView> {
    Ok(MessageView {
        id: r.get(0)?,
        kind: r.get(1)?,
        from: r.get(2)?,
        to: r.get(3)?,
        in_reply_to: r.get(4)?,
        depth: r.get(5)?,
        mode: r.get(6)?,
        delivery: r.get(7)?,
        execution: r.get(8)?,
        attempt: r.get(9)?,
        accepted_at: r.get(10)?,
        expires_at: r.get(11)?,
        body: r.get(12)?,
        reason: r.get(13)?,
        captured: r.get(14)?,
        reply_status: r.get(15)?,
        from_alias: r.get::<_, Option<String>>(16)?.unwrap_or_default(),
        attachments: Vec::new(),
    })
}

pub(crate) fn load(ctx: &Ctx<'_>, id: &MessageId) -> Result<Option<MessageView>> {
    let v = ctx
        .tx
        .query_row(
            &format!("SELECT {COLS} FROM messages WHERE id = ?"),
            [id],
            map_view,
        )
        .optional()?;
    match v {
        Some(mut v) => {
            v.attachments = attachments::of_message(ctx.tx, &v.id)?;
            Ok(Some(v))
        }
        None => Ok(None),
    }
}

pub(crate) fn require(ctx: &Ctx<'_>, id: &MessageId) -> Result<MessageView> {
    load(ctx, id)?
        .ok_or_else(|| Error::new(ErrorCode::UnavailableOrForbidden, "message not available"))
}

fn field(h: &mut Hmac<Sha256>, s: &[u8]) {
    h.update(&(s.len() as u64).to_le_bytes());
    h.update(s);
}

/// Keyed fingerprint of the normalized request (HMAC-SHA256 under the server secret), so
/// a stored hash cannot be used to confirm guesses of a short body. Compared on replays.
pub(super) fn fingerprint(secret: &[u8], parts: &[&str]) -> String {
    let mut h = Hmac::<Sha256>::new_from_slice(secret).expect("HMAC accepts any key length");
    for p in parts {
        field(&mut h, p.as_bytes());
    }
    attachments::hex(&h.finalize().into_bytes())
}

/// Why a pending message is not being worked on yet (`None` when nothing holds it back).
fn wait_reason(target: &Session, mode: DeliveryMode, now: i64) -> Option<WaitReason> {
    if target.activation() == Activation::Manual {
        Some(WaitReason::ManualPickup)
    } else if target.presence(now) != Presence::Online {
        Some(WaitReason::TargetOffline)
    } else if mode == DeliveryMode::Queue && target.activity != Activity::Idle {
        Some(WaitReason::TargetBusy)
    } else {
        None
    }
}

struct New<'a> {
    kind: Kind,
    from: &'a SessionId,
    in_reply_to: Option<&'a MessageId>,
    parent: Option<&'a MessageId>,
    mode: DeliveryMode,
    key: &'a str,
    hash: String,
    body: &'a str,
    attachments: &'a [AttachmentId],
    reply_status: Option<ReplyStatus>,
    reason: Option<&'a str>,
    captured: bool,
}

/// Where a validated message goes and how deep its chain is.
struct Plan {
    to: SessionId,
    depth: i64,
}

/// Insert the message, bind its staged attachments and audit it.
fn insert(ctx: &mut Ctx<'_>, n: &New<'_>, plan: &Plan) -> Result<(MessageId, i64)> {
    let id = MessageId::generate();
    let expires_at = rules::deadline(ctx.now, ms(ctx.cfg.ttl));
    ctx.tx.execute(
        "INSERT INTO messages (id, kind, from_session, to_session, in_reply_to, parent_id, depth, mode, idempotency_key,
                               request_hash, delivery_state, accepted_at, expires_at, body, captured, reply_status, decline_reason)
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, 'pending', ?, ?, ?, ?, ?, ?)",
        params![id, n.kind, n.from, plan.to, n.in_reply_to, n.parent, plan.depth, n.mode, n.key, n.hash, ctx.now, expires_at, n.body, n.captured, n.reply_status, n.reason],
    )?;
    attachments::bind_staged(ctx, &id, n.from, n.attachments)?;
    ctx.audit(
        if n.kind == Kind::Task {
            "accept_task"
        } else {
            "accept_reply"
        },
        Some(n.from),
        Some(&id),
        Some(&plan.to),
        "pending",
    )?;
    Ok((id, expires_at))
}

/// Idempotency lookup, validation and insert, all in `ctx`'s transaction.
fn accept(
    ctx: &mut Ctx<'_>,
    n: &New<'_>,
    validate: impl FnOnce(&Ctx<'_>) -> Result<Plan>,
) -> Result<Accepted> {
    let existing: Option<(MessageId, String, i64, i64, SessionId, i64, DeliveryMode)> = ctx
        .tx
        .query_row(
            "SELECT id, request_hash, accepted_at, expires_at, to_session, depth, mode FROM messages
             WHERE from_session = ? AND kind = ? AND idempotency_key = ?",
            params![n.from, n.kind, n.key],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?)),
        )
        .optional()?;
    if let Some((id, hash, accepted_at, expires_at, to, depth, mode)) = existing {
        if hash != n.hash {
            return Err(Error::new(
                ErrorCode::IdempotencyConflict,
                "idempotency key reused with a different request",
            ));
        }
        let target = ctx.require_session(&to)?;
        return Ok(Accepted {
            message_id: id,
            accepted_at,
            expires_at,
            duplicate: true,
            activation: target.activation(),
            depth,
            wait_reason: wait_reason(&target, mode, ctx.now),
        });
    }
    let plan = validate(ctx)?;
    let target = ctx.require_session(&plan.to)?;
    let (id, expires_at) = insert(ctx, n, &plan)?;
    Ok(Accepted {
        message_id: id,
        accepted_at: ctx.now,
        expires_at,
        duplicate: false,
        activation: target.activation(),
        depth: plan.depth,
        wait_reason: wait_reason(&target, n.mode, ctx.now),
    })
}

/// Create the reply of a captured turn (kind `reply`, `captured`), from the task's
/// recipient to its sender. The key is derived from the attempt, so it never collides.
pub(crate) fn insert_captured_reply(
    ctx: &mut Ctx<'_>,
    task_id: &MessageId,
    from: &SessionId,
    text: &str,
    attempt_id: &str,
) -> Result<MessageId> {
    let task = require(ctx, task_id)?;
    if replied(ctx, task_id)? {
        return Err(Error::new(
            ErrorCode::AlreadyReplied,
            "task already has its final reply",
        ));
    }
    let key = format!("captured:{attempt_id}");
    let n = New {
        kind: Kind::Reply,
        from,
        in_reply_to: Some(task_id),
        parent: None,
        mode: DeliveryMode::Queue,
        key: &key,
        hash: "captured".into(),
        body: text,
        attachments: &[],
        reply_status: Some(ReplyStatus::Answered),
        reason: None,
        captured: true,
    };
    let plan = Plan {
        to: task.from,
        depth: task.depth,
    };
    Ok(insert(ctx, &n, &plan)?.0)
}

fn replied(ctx: &Ctx<'_>, task: &MessageId) -> Result<bool> {
    Ok(ctx
        .tx
        .query_row(
            "SELECT 1 FROM messages WHERE in_reply_to = ? AND kind = 'reply'",
            [task],
            |_| Ok(()),
        )
        .optional()?
        .is_some())
}

/// Sliding one-hour window over accepted tasks. At the limit the answer carries the time
/// until the limit-th most recent task leaves the window.
fn check_quota(ctx: &Ctx<'_>, from: &SessionId, to: &SessionId) -> Result<()> {
    let since = rules::window_start(ctx.now);
    let limits = [
        (
            ctx.cfg.quota_pair_per_hour,
            "SELECT accepted_at FROM messages WHERE from_session = ?1 AND to_session = ?2 AND kind = 'task'
             AND accepted_at > ?3 ORDER BY accepted_at DESC LIMIT 1 OFFSET ?4",
            "tasks per hour to this session",
        ),
        (
            ctx.cfg.quota_session_per_hour,
            "SELECT accepted_at FROM messages WHERE from_session = ?1 AND ?2 IS NOT NULL AND kind = 'task'
             AND accepted_at > ?3 ORDER BY accepted_at DESC LIMIT 1 OFFSET ?4",
            "tasks per hour from this session",
        ),
    ];
    for (limit, sql, what) in limits {
        let Some(offset) = limit.checked_sub(1) else {
            return Err(
                Error::new(ErrorCode::QuotaExceeded, format!("0 {what}")).retry_after(HOUR_MS)
            );
        };
        let edge: Option<i64> = ctx
            .tx
            .query_row(sql, params![from, to, since, offset], |r| r.get(0))
            .optional()?;
        if let Some(t) = edge {
            return Err(
                Error::new(ErrorCode::QuotaExceeded, format!("{limit} {what}"))
                    .retry_after(rules::quota_retry_after(t, ctx.now)),
            );
        }
    }
    Ok(())
}

/// A target is a session id, or the alias of an open session: whole, or its last `/` segment
/// (`codex-a` for `host/codex/codex-a`). An unknown name falls through to the usual
/// "not available"; several matches are an error that lists them.
fn resolve_target(ctx: &Ctx<'_>, name: &SessionId) -> Result<SessionId> {
    if ctx.session(name)?.is_some() {
        return Ok(name.clone());
    }
    let mut st = ctx
        .tx
        .prepare("SELECT id, alias FROM sessions WHERE closed_at IS NULL AND instr(alias, ?1) > 0 ORDER BY alias, id")?;
    let found: Vec<(SessionId, String)> = st
        .query_map([name.as_str()], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<std::result::Result<_, _>>()?;
    let mut hits = found
        .into_iter()
        .filter(|(_, a)| a == name.as_str() || a.rsplit('/').next() == Some(name.as_str()));
    match (hits.next(), hits.next()) {
        (Some((id, _)), None) => Ok(id),
        (Some(a), Some(b)) => {
            let list: Vec<String> = [a, b]
                .into_iter()
                .chain(hits)
                .map(|(id, alias)| format!("{alias} ({id})"))
                .collect();
            Err(Error::new(
                ErrorCode::InvalidRequest,
                format!(
                    "target {name:?} is ambiguous; use a session id. Candidates: {}",
                    list.join(", ")
                ),
            ))
        }
        _ => Ok(name.clone()),
    }
}

fn invalid(msg: &str) -> Error {
    Error::new(ErrorCode::InvalidRequest, msg)
}

/// Checks that need no database: text and attachment limits and the key.
fn check_payload(
    cfg: &super::Config,
    body: &str,
    attachments: &[AttachmentId],
    key: &str,
) -> Result<()> {
    if key.is_empty() || key.chars().count() > 128 {
        return Err(invalid("idempotency key must have 1 to 128 characters"));
    }
    if body.len() as u64 > cfg.max_body_bytes {
        return Err(Error::new(
            ErrorCode::PayloadTooLarge,
            format!("text exceeds {} bytes", cfg.max_body_bytes),
        ));
    }
    if attachments.len() > cfg.max_attachments {
        return Err(Error::new(
            ErrorCode::PayloadTooLarge,
            format!("more than {} attachments", cfg.max_attachments),
        ));
    }
    Ok(())
}

impl Store {
    /// Accept a task from the session behind `token` in one transaction. Same key and
    /// same request returns the original id.
    pub fn send_message(&self, token: &str, req: SendRequest) -> Result<Accepted> {
        if req.body.is_empty() {
            return Err(invalid("text must not be empty"));
        }
        check_payload(&self.cfg, &req.body, &req.attachments, &req.idempotency_key)?;
        let parent = req.parent.as_ref().map_or("", MessageId::as_str);
        let ids: Vec<&str> = req.attachments.iter().map(AttachmentId::as_str).collect();
        let mut parts = vec![
            "task",
            req.to.as_str(),
            req.mode.as_str(),
            parent,
            &req.body,
        ];
        parts.extend(ids);
        let hash = fingerprint(&self.secret, &parts);
        self.write_for(token, |ctx| {
            let from = ctx.authenticate(token, false)?.session.id;
            let n = New {
                kind: Kind::Task,
                from: &from,
                in_reply_to: None,
                parent: req.parent.as_ref(),
                mode: req.mode,
                key: &req.idempotency_key,
                hash,
                body: &req.body,
                attachments: &req.attachments,
                reply_status: None,
                reason: None,
                captured: false,
            };
            accept(ctx, &n, |ctx| {
                let to = resolve_target(ctx, &req.to)?;
                let target = ctx.require_session(&to)?;
                // A closed session may rebind and keeps its queue (section 4.2); a revoked
                // installation never comes back.
                let revoked: bool = ctx.tx.query_row(
                    "SELECT i.revoked_at IS NOT NULL FROM sessions s
                     JOIN installations i ON i.id = s.installation_id WHERE s.id = ?",
                    [&to],
                    |r| r.get(0),
                )?;
                if revoked {
                    return Err(Error::new(
                        ErrorCode::UnavailableOrForbidden,
                        "session not available",
                    ));
                }
                if target.mode == SessionMode::Closed {
                    return Err(Error::new(
                        ErrorCode::UnsupportedCapability,
                        "target does not accept tasks",
                    ));
                }
                if req.mode == DeliveryMode::Steer && !target.can(Capability::SteerActive) {
                    return Err(Error::new(
                        ErrorCode::UnsupportedCapability,
                        "target cannot steer a running turn",
                    ));
                }
                let parent_depth = match &req.parent {
                    None => None,
                    Some(pid) => {
                        let p = require(ctx, pid)?;
                        if p.to != from {
                            return Err(Error::new(
                                ErrorCode::UnavailableOrForbidden,
                                "parent message not available",
                            ));
                        }
                        // A reply keeps the depth of the task it answers, so it is no extra hop.
                        Some(p.depth)
                    }
                };
                let depth = rules::next_depth(parent_depth)?;
                check_quota(ctx, &from, &to)?;
                Ok(Plan { to, depth })
            })
        })
    }

    /// Store the single final reply to a task; only the task's recipient may reply, and a
    /// reply to a `dispatching` or `unknown` task also moves it to `delivered`.
    pub fn reply_message(&self, token: &str, req: ReplyRequest) -> Result<Accepted> {
        match (req.status, &req.reason) {
            (ReplyStatus::Answered, None) if !req.body.is_empty() => {}
            (ReplyStatus::Declined, Some(r)) if !r.is_empty() && r.chars().count() <= 256 => {}
            _ => {
                return Err(invalid(
                    "an answer needs text and no reason; a decline needs a reason",
                ));
            }
        }
        check_payload(&self.cfg, &req.body, &req.attachments, &req.idempotency_key)?;
        let ids: Vec<&str> = req.attachments.iter().map(AttachmentId::as_str).collect();
        let reason = req.reason.as_deref().unwrap_or("");
        let mut parts = vec![
            "reply",
            req.in_reply_to.as_str(),
            req.status.as_str(),
            reason,
            &req.body,
        ];
        parts.extend(ids);
        let hash = fingerprint(&self.secret, &parts);
        self.write_for(token, |ctx| {
            let from = ctx.authenticate(token, false)?.session.id;
            let n = New {
                kind: Kind::Reply,
                from: &from,
                in_reply_to: Some(&req.in_reply_to),
                parent: None,
                mode: DeliveryMode::Queue,
                key: &req.idempotency_key,
                hash,
                body: &req.body,
                attachments: &req.attachments,
                reply_status: Some(req.status),
                reason: req.reason.as_deref(),
                captured: false,
            };
            accept(ctx, &n, |ctx| {
                let task = require(ctx, &req.in_reply_to)?;
                if task.kind != Kind::Task || task.to != from {
                    return Err(Error::new(ErrorCode::UnavailableOrForbidden, "task not available"));
                }
                match task.delivery {
                    DeliveryState::Dispatching | DeliveryState::Unknown | DeliveryState::Delivered => {}
                    DeliveryState::Expired => {
                        return Err(Error::new(ErrorCode::Expired, "task expired before delivery"));
                    }
                    s => return Err(Error::new(ErrorCode::InvalidState, format!("task is {s}"))),
                }
                if replied(ctx, &req.in_reply_to)? {
                    return Err(Error::new(ErrorCode::AlreadyReplied, "task already has its final reply"));
                }
                // A reply is evidence that the harness admitted the task. Rolled back with
                // the rest if the reply is refused later in this transaction.
                ctx.tx.execute(
                    "UPDATE messages SET delivery_state = 'delivered', claim_expires_at = NULL, body = NULL,
                            body_deleted_at = COALESCE(body_deleted_at, ?1),
                            body_deleted_reason = COALESCE(body_deleted_reason, 'picked_up'),
                            settled_at = COALESCE(settled_at, ?1)
                     WHERE id = ?2 AND delivery_state IN ('dispatching', 'unknown')",
                    params![ctx.now, req.in_reply_to],
                )?;
                Ok(Plan { to: task.from, depth: task.depth })
            })
        })
    }

    /// Pending, unexpired messages for the caller: replies, plus tasks if it is a manual
    /// mailbox. Messages being claimed or dispatched by its bridge are not listed.
    pub fn receive_messages(&self, token: &str, limit: u32) -> Result<Vec<MessageView>> {
        if !(1..=50).contains(&limit) {
            return Err(invalid("limit must be between 1 and 50"));
        }
        self.write_for(token, |ctx| {
            let s = ctx.authenticate(token, false)?.session;
            let manual = s.activation() == Activation::Manual;
            let mut st = ctx.tx.prepare(&format!(
                "SELECT {COLS} FROM messages WHERE to_session = ? AND delivery_state = 'pending'
                 AND expires_at > ? AND (kind = 'reply' OR ?) ORDER BY seq LIMIT ?"
            ))?;
            let mut out = st
                .query_map(params![s.id, ctx.now, manual, limit], map_view)?
                .collect::<std::result::Result<Vec<_>, _>>()?;
            for v in &mut out {
                v.attachments = attachments::of_message(ctx.tx, &v.id)?;
            }
            Ok(out)
        })
    }

    /// Pickup acknowledgement by the recipient (manual-mailbox tasks and replies):
    /// `pending -> delivered`, body and attachments deleted, state kept. Repeats are no-ops.
    pub fn ack_message(&self, token: &str, id: &MessageId) -> Result<DeliveryState> {
        self.write_for(token, |ctx| {
            let s = ctx.authenticate(token, false)?.session;
            let m = require(ctx, id)?;
            if m.to != s.id || (m.kind == Kind::Task && s.activation() == Activation::Automatic) {
                return Err(Error::new(ErrorCode::UnavailableOrForbidden, "message not available"));
            }
            match m.delivery {
                DeliveryState::Delivered => return Ok(DeliveryState::Delivered),
                DeliveryState::Expired => return Err(Error::new(ErrorCode::Expired, "message expired")),
                DeliveryState::Pending => {}
                st => return Err(Error::new(ErrorCode::InvalidState, format!("message is {st}"))),
            }
            let n = ctx.tx.execute(
                "UPDATE messages SET delivery_state = 'delivered', body = NULL, body_deleted_at = ?1,
                        body_deleted_reason = 'picked_up', settled_at = COALESCE(settled_at, ?1)
                 WHERE id = ?2 AND delivery_state = 'pending'",
                params![ctx.now, id],
            )?;
            if n != 1 {
                return Err(Error::new(ErrorCode::InvalidState, "message changed concurrently"));
            }
            ctx.drop_content(id)?;
            ctx.audit("ack_message", Some(&s.id), Some(id), None, "delivered")?;
            Ok(DeliveryState::Delivered)
        })
    }

    /// Status of a message and its reply, visible to the sender and the recipient only.
    pub fn message_status(&self, token: &str, id: &MessageId) -> Result<Status> {
        self.write_for(token, |ctx| {
            let me = ctx.authenticate(token, false)?.session.id;
            let mut m = require(ctx, id)?;
            if m.from != me && m.to != me {
                return Err(Error::new(
                    ErrorCode::UnavailableOrForbidden,
                    "message not available",
                ));
            }
            let reply_id: Option<MessageId> = ctx
                .tx
                .query_row(
                    "SELECT id FROM messages WHERE in_reply_to = ? AND kind = 'reply'",
                    [id],
                    |r| r.get(0),
                )
                .optional()?;
            let mut reply = reply_id.map(|r| require(ctx, &r)).transpose()?;
            let target = ctx.require_session(&m.to)?;
            let wait = (m.delivery == DeliveryState::Pending)
                .then(|| wait_reason(&target, m.mode, ctx.now))
                .flatten();
            // The text of a reply belongs to the sender of the task; of a task, to nobody here.
            m.body = None;
            if let Some(r) = reply.as_mut().filter(|r| r.to != me) {
                r.body = None;
            }
            Ok(Status {
                reply_picked_up: reply
                    .as_ref()
                    .is_some_and(|r| r.delivery == DeliveryState::Delivered),
                reply,
                message: m,
                activation: target.activation(),
                wait_reason: wait,
            })
        })
    }
}
