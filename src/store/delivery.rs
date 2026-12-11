//! Adapter-side protocol: claim, release, begin dispatch and the report of delivery and
//! execution evidence. An attempt is identified by an opaque id plus a secret verifier
//! (only its hash is stored) and belongs to one session generation. Each transition is a
//! conditional UPDATE on previous state and attempt; repeating an applied one returns the
//! same result.

use super::messages::MessageView;
use super::messages::{self, require};
use super::rules::{self, StepDecision};
use super::{Caller, Ctx, Store, hash_token, ms, new_token};
use crate::domain::{
    Activity, Capability, DeliveryState, Error, ErrorCode, ExecutionState, Kind, MessageId, Result,
    TurnKind,
};
use rusqlite::{OptionalExtension, params};

/// Params: generation, lease expiry, session, now, activity, attempt id, verifier hash.
/// The outer scan is forced onto `pending_by_destination` (ordered by `seq`, pending rows only);
/// the planner otherwise walks every row of the session through `messages_by_destination`.
/// The inner `NOT EXISTS` must keep the `IN ('claimed', 'dispatching')` text of the
/// `busy_by_destination` partial index, which is forced because the planner otherwise
/// prefers the larger `messages_by_destination`. Nothing is eligible unless the session is
/// `idle` (queue mode) or `idle`/`busy` (steer mode).
pub(crate) const SQL_CLAIM_NEXT: &str = "UPDATE messages SET delivery_state = 'claimed', attempt = attempt + 1,
            attempt_generation = ?1, claim_expires_at = ?2, attempt_id = ?6, verifier_hash = ?7
     WHERE id = (
        SELECT m.id FROM messages m INDEXED BY pending_by_destination
        WHERE m.to_session = ?3 AND m.delivery_state = 'pending' AND m.expires_at > ?4
          AND ((m.mode = 'steer' AND ?5 IN ('idle', 'busy'))
               OR (?5 = 'idle' AND NOT EXISTS (
                SELECT 1 FROM messages o INDEXED BY busy_by_destination WHERE o.to_session = m.to_session
                  AND o.delivery_state IN ('claimed', 'dispatching'))))
        ORDER BY m.seq LIMIT 1)
     RETURNING id";

/// What the bridge must present for every attempt call: both parts, or `stale_claim`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Attempt {
    pub id: String,
    pub verifier: String,
    /// When the claim lapses unless a heartbeat renews it (informational on later calls).
    pub expires_at: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Claim {
    pub message: MessageView,
    pub attempt: Attempt,
}

/// Result of a transition; `repeated` is true when it had already been applied.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Transition {
    pub state: DeliveryState,
    pub repeated: bool,
    /// Set by `begin_dispatch`: when `dispatching` without a report becomes `unknown`.
    pub dispatch_deadline: Option<i64>,
}

/// One piece of evidence from the bridge (docs/api.md section 7.8).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReportKind {
    Delivered { turn: TurnKind },
    Rejected { transient: bool, reason: String },
    Unknown,
    Execution { state: ExecutionState },
    Captured { text: String, state: ExecutionState },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Report {
    pub delivery: DeliveryState,
    /// `None` for replies.
    pub execution: Option<ExecutionState>,
    pub repeated: bool,
    /// Set by `Captured`.
    pub reply_id: Option<MessageId>,
}

fn stale(msg: &str) -> Error {
    Error::new(ErrorCode::StaleClaim, msg)
}

/// The message an attempt belongs to, after proving the caller owns that attempt.
struct Found {
    id: MessageId,
    kind: Kind,
    state: DeliveryState,
    execution: ExecutionState,
    turn: Option<TurnKind>,
    expires_at: i64,
    transient: i64,
}

/// Look the attempt up by id and require the verifier, the recipient session and the
/// token's generation to match. Every mismatch is the same `stale_claim`.
fn find(ctx: &Ctx<'_>, caller: &Caller, a: &Attempt) -> Result<Found> {
    let f = ctx
        .tx
        .query_row(
            "SELECT id, kind, delivery_state, execution_state, turn, expires_at, transient_rejections
             FROM messages WHERE attempt_id = ?1 AND to_session = ?2 AND attempt_generation = ?3
             AND verifier_hash = ?4",
            params![a.id, caller.session.id, caller.token_generation, hash_token(&a.verifier)],
            |r| {
                Ok(Found {
                    id: r.get(0)?,
                    kind: r.get(1)?,
                    state: r.get(2)?,
                    execution: r.get(3)?,
                    turn: r.get(4)?,
                    expires_at: r.get(5)?,
                    transient: r.get(6)?,
                })
            },
        )
        .optional()?;
    f.ok_or_else(|| stale("attempt is not the current one"))
}

struct Step<'a> {
    from: &'a [DeliveryState],
    to: DeliveryState,
    op: &'a str,
    lease: Option<i64>,
    reason: Option<&'a str>,
    clear_body: bool,
}

/// Apply `s` conditionally on the previous state and the attempt.
fn step(
    ctx: &mut Ctx<'_>,
    caller: &Caller,
    f: &Found,
    a: &Attempt,
    s: &Step<'_>,
) -> Result<Transition> {
    let done = |state, repeated| Transition {
        state,
        repeated,
        dispatch_deadline: None,
    };
    match rules::decide_step(f.state, s.from, s.to, ctx.now, f.expires_at) {
        StepDecision::Stale => return Err(stale("attempt was released")),
        StepDecision::Repeat => return Ok(done(f.state, true)),
        StepDecision::Expired => return Err(Error::new(ErrorCode::Expired, "message expired")),
        StepDecision::Invalid => {
            return Err(Error::new(
                ErrorCode::InvalidState,
                format!("cannot go from {} to {}", f.state, s.to),
            ));
        }
        StepDecision::Apply => {}
    }
    let allowed = s
        .from
        .iter()
        .map(|x| format!("'{x}'"))
        .collect::<Vec<_>>()
        .join(",");
    let n = ctx.tx.execute(
        &format!(
            "UPDATE messages SET delivery_state = ?1, claim_expires_at = ?2, reason = COALESCE(?3, reason),
                    body = CASE WHEN ?4 THEN NULL ELSE body END,
                    body_deleted_at = CASE WHEN ?4 THEN COALESCE(body_deleted_at, ?5) ELSE body_deleted_at END,
                    body_deleted_reason = CASE WHEN ?4 THEN COALESCE(body_deleted_reason, 'picked_up') ELSE body_deleted_reason END,
                    settled_at = CASE WHEN ?8 THEN COALESCE(settled_at, ?5) ELSE settled_at END
             WHERE id = ?6 AND attempt_id = ?7 AND delivery_state IN ({allowed})"
        ),
        params![s.to, s.lease, s.reason, s.clear_body, ctx.now, f.id, a.id, s.to.is_terminal()],
    )?;
    if n != 1 {
        return Err(stale("transition lost a race"));
    }
    // Replies end at pickup; a rejected message will never run. A task's files stay until
    // its execution ends (or 7 days).
    if (s.clear_body && f.kind == Kind::Reply) || s.to == DeliveryState::Rejected {
        ctx.drop_content(&f.id)?;
    }
    ctx.audit(
        s.op,
        Some(&caller.session.id),
        Some(&f.id),
        None,
        s.to.as_str(),
    )?;
    Ok(done(s.to, false))
}

fn encode(r: &Report) -> String {
    format!(
        "{}|{}|{}",
        r.delivery,
        r.execution.map_or("", ExecutionState::as_str),
        r.reply_id.as_ref().map_or("", MessageId::as_str)
    )
}

fn decode(s: &str) -> Option<Report> {
    let mut p = s.split('|');
    let delivery = DeliveryState::parse(p.next()?)?;
    let execution = ExecutionState::parse(p.next()?);
    let reply_id = p.next().filter(|r| !r.is_empty()).map(MessageId::from);
    Some(Report {
        delivery,
        execution,
        repeated: true,
        reply_id,
    })
}

fn label(what: &str, v: &str, max: usize) -> Result<()> {
    if v.is_empty() || v.chars().count() > max {
        return Err(Error::new(
            ErrorCode::InvalidRequest,
            format!("{what} must have 1 to {max} characters"),
        ));
    }
    Ok(())
}

impl Store {
    /// Atomically claim the first eligible message (task or reply) of the calling session
    /// by sequence. `activity`, when given, updates the session like a heartbeat. A `queue`
    /// message waits while another is claimed or dispatching and while the session is not
    /// idle; a `steer` task also goes while it is busy. Nothing goes while it waits for
    /// approval, is paused or unknown. Returns the verifier once, only here.
    pub fn claim_next(&self, token: &str, activity: Option<Activity>) -> Result<Option<Claim>> {
        self.write_for(token, |ctx| {
            let c = ctx.authenticate_live(token)?;
            let s = c.session;
            if s.activation() == crate::domain::Activation::Manual {
                return Err(Error::new(
                    ErrorCode::UnsupportedCapability,
                    "manual mailboxes are not claimed",
                ));
            }
            let activity = activity.unwrap_or(s.activity);
            ctx.tx.execute(
                "UPDATE sessions SET activity = ?, last_seen_at = ? WHERE id = ?",
                params![activity, ctx.now, s.id],
            )?;
            let lease = rules::deadline(ctx.now, ms(ctx.cfg.lease));
            let attempt = Attempt {
                id: uuid::Uuid::now_v7().to_string(),
                verifier: new_token("flv_")?,
                expires_at: lease,
            };
            let id: Option<MessageId> = ctx
                .tx
                .query_row(
                    SQL_CLAIM_NEXT,
                    params![
                        s.generation,
                        lease,
                        s.id,
                        ctx.now,
                        activity,
                        attempt.id,
                        hash_token(&attempt.verifier)
                    ],
                    |r| r.get(0),
                )
                .optional()?;
            let Some(id) = id else { return Ok(None) };
            let message = require(ctx, &id)?;
            ctx.audit("claim", Some(&s.id), Some(&id), None, "claimed")?;
            Ok(Some(Claim { message, attempt }))
        })
    }

    /// `claimed -> pending`: the adapter cannot take the work now.
    pub fn release_claim(&self, token: &str, a: &Attempt, reason: &str) -> Result<Transition> {
        label("reason", reason, 64)?;
        self.write_for(token, |ctx| {
            let c = ctx.authenticate_live(token)?;
            let f = find(ctx, &c, a)?;
            step(
                ctx,
                &c,
                &f,
                a,
                &Step {
                    from: &[DeliveryState::Claimed],
                    to: DeliveryState::Pending,
                    op: "release",
                    lease: None,
                    reason: Some(reason),
                    clear_body: false,
                },
            )
        })
    }

    /// `claimed -> dispatching`. The adapter may invoke the harness only after this
    /// returns, and only if `repeated` is false (a repeat must not re-invoke it).
    pub fn begin_dispatch(&self, token: &str, a: &Attempt) -> Result<Transition> {
        self.write_for(token, |ctx| {
            let c = ctx.authenticate_live(token)?;
            let f = find(ctx, &c, a)?;
            let lease = rules::deadline(ctx.now, ms(ctx.cfg.dispatch_timeout));
            let mut t = step(
                ctx,
                &c,
                &f,
                a,
                &Step {
                    from: &[DeliveryState::Claimed],
                    to: DeliveryState::Dispatching,
                    op: "begin_dispatch",
                    lease: Some(lease),
                    reason: None,
                    clear_body: false,
                },
            )?;
            t.dispatch_deadline = ctx.tx.query_row(
                "SELECT claim_expires_at FROM messages WHERE id = ?",
                [&f.id],
                |r| r.get(0),
            )?;
            Ok(t)
        })
    }

    /// Record one piece of evidence for an attempt. The session token may be of an older
    /// generation than the session's (late evidence of the same attempt); the attempt id
    /// and verifier must still be the message's current ones. `(attempt, event_id)` is
    /// applied once: a repeat returns the original answer with `repeated: true`.
    pub fn report(
        &self,
        token: &str,
        a: &Attempt,
        event_id: &str,
        kind: ReportKind,
    ) -> Result<Report> {
        label("event_id", event_id, 128)?;
        if let ReportKind::Rejected { reason, .. } = &kind {
            label("reason", reason, 64)?;
        }
        self.write_for(token, |ctx| {
            let c = ctx.authenticate(token, true)?;
            let f = find(ctx, &c, a)?;
            let seen: Option<String> = ctx
                .tx
                .query_row(
                    "SELECT response FROM attempt_events WHERE attempt_id = ? AND event_id = ?",
                    params![a.id, event_id],
                    |r| r.get(0),
                )
                .optional()?;
            if let Some(r) = seen.as_deref().and_then(decode) {
                return Ok(r);
            }
            let report = apply(ctx, &c, &f, a, kind)?;
            ctx.tx.execute(
                "INSERT INTO attempt_events (attempt_id, event_id, message_id, response) VALUES (?, ?, ?, ?)",
                params![a.id, event_id, f.id, encode(&report)],
            )?;
            Ok(report)
        })
    }
}

fn apply(
    ctx: &mut Ctx<'_>,
    c: &Caller,
    f: &Found,
    a: &Attempt,
    kind: ReportKind,
) -> Result<Report> {
    let mut reply_id = None;
    let mut repeated = false;
    if f.state == DeliveryState::Pending {
        return Err(stale("attempt was released"));
    }
    match kind {
        ReportKind::Delivered { turn } => {
            repeated = step(
                ctx,
                c,
                f,
                a,
                &Step {
                    from: &[DeliveryState::Dispatching, DeliveryState::Unknown],
                    to: DeliveryState::Delivered,
                    op: "report_delivered",
                    lease: None,
                    reason: None,
                    clear_body: true,
                },
            )?
            .repeated;
            ctx.tx.execute(
                "UPDATE messages SET turn = COALESCE(turn, ?) WHERE id = ?",
                params![turn, f.id],
            )?;
        }
        ReportKind::Rejected { transient, reason } => {
            let exhausted =
                transient && f.transient + 1 >= i64::from(ctx.cfg.max_transient_rejections);
            let (to, why) = match (transient, exhausted) {
                (true, false) => (DeliveryState::Pending, reason.as_str()),
                (true, true) => (DeliveryState::Rejected, "too_many_attempts"),
                (false, _) => (DeliveryState::Rejected, reason.as_str()),
            };
            repeated = step(
                ctx,
                c,
                f,
                a,
                &Step {
                    from: &[DeliveryState::Dispatching],
                    to,
                    op: "report_rejected",
                    lease: None,
                    reason: Some(why),
                    clear_body: false,
                },
            )?
            .repeated;
            if transient && !repeated {
                ctx.tx.execute("UPDATE messages SET transient_rejections = transient_rejections + 1 WHERE id = ?", [&f.id])?;
            }
        }
        ReportKind::Unknown => {
            repeated = step(
                ctx,
                c,
                f,
                a,
                &Step {
                    from: &[DeliveryState::Dispatching],
                    to: DeliveryState::Unknown,
                    op: "report_unknown",
                    lease: None,
                    reason: None,
                    clear_body: false,
                },
            )?
            .repeated;
        }
        ReportKind::Execution { state } => {
            if f.kind != Kind::Task {
                return Err(Error::new(
                    ErrorCode::InvalidState,
                    "replies have no execution",
                ));
            }
            if state == ExecutionState::Unobserved {
                return Err(Error::new(
                    ErrorCode::InvalidRequest,
                    "execution cannot go back to unobserved",
                ));
            }
            if !matches!(
                f.state,
                DeliveryState::Dispatching | DeliveryState::Unknown | DeliveryState::Delivered
            ) {
                return Err(Error::new(
                    ErrorCode::InvalidState,
                    format!("message is {}", f.state),
                ));
            }
            set_execution(ctx, f, state)?;
            repeated = f.execution == state && f.state == DeliveryState::Delivered;
            // Evidence of execution is evidence of admission.
            if matches!(f.state, DeliveryState::Dispatching | DeliveryState::Unknown) {
                step(
                    ctx,
                    c,
                    f,
                    a,
                    &Step {
                        from: &[DeliveryState::Dispatching, DeliveryState::Unknown],
                        to: DeliveryState::Delivered,
                        op: "report_execution",
                        lease: None,
                        reason: None,
                        clear_body: true,
                    },
                )?;
            }
            ctx.audit(
                "report_execution",
                Some(&c.session.id),
                Some(&f.id),
                None,
                state.as_str(),
            )?;
            if state.is_terminal() {
                ctx.drop_content(&f.id)?;
            }
        }
        ReportKind::Captured { text, state } => {
            if f.kind != Kind::Task {
                return Err(Error::new(
                    ErrorCode::InvalidState,
                    "only tasks have a captured reply",
                ));
            }
            if !matches!(state, ExecutionState::Succeeded | ExecutionState::Failed) {
                return Err(Error::new(
                    ErrorCode::InvalidRequest,
                    "captured state must be succeeded or failed",
                ));
            }
            if text.len() as u64 > ctx.cfg.max_body_bytes {
                return Err(Error::new(
                    ErrorCode::PayloadTooLarge,
                    format!("text exceeds {} bytes", ctx.cfg.max_body_bytes),
                ));
            }
            if f.state != DeliveryState::Delivered || f.turn != Some(TurnKind::Exclusive) {
                return Err(Error::new(
                    ErrorCode::InvalidState,
                    "only a delivered message of an exclusive turn can be captured",
                ));
            }
            if !c.session.can(Capability::ReplyByTurn) {
                return Err(Error::new(
                    ErrorCode::UnsupportedCapability,
                    "session did not declare reply_by_turn",
                ));
            }
            reply_id = Some(messages::insert_captured_reply(
                ctx,
                &f.id,
                &c.session.id,
                &text,
                &a.id,
            )?);
            set_execution(ctx, f, state)?;
            ctx.audit(
                "report_captured",
                Some(&c.session.id),
                Some(&f.id),
                None,
                state.as_str(),
            )?;
            ctx.drop_content(&f.id)?;
        }
    }
    let (delivery, execution): (DeliveryState, ExecutionState) = ctx.tx.query_row(
        "SELECT delivery_state, execution_state FROM messages WHERE id = ?",
        [&f.id],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    Ok(Report {
        delivery,
        execution: (f.kind == Kind::Task).then_some(execution),
        repeated,
        reply_id,
    })
}

/// Move execution to `to`; terminal states stick and nothing returns to `unobserved`.
fn set_execution(ctx: &Ctx<'_>, f: &Found, to: ExecutionState) -> Result<()> {
    // Open work past the message deadline can never be reported again: record `unknown`
    // right away, so the answer matches what the next sweep would store.
    let late = !to.is_terminal() && ctx.now >= f.expires_at;
    let to = if late { ExecutionState::Unknown } else { to };
    if f.execution == to {
        return Ok(());
    }
    if !f.execution.can_become(to) {
        return Err(Error::new(
            ErrorCode::InvalidState,
            format!("execution cannot go from {} to {to}", f.execution),
        ));
    }
    let n = ctx.tx.execute(
        "UPDATE messages SET execution_state = ?1,
            settled_at = CASE WHEN ?2 THEN ?3 ELSE settled_at END
         WHERE id = ?4 AND execution_state = ?5",
        params![to, to.is_terminal() || late, ctx.now, f.id, f.execution],
    )?;
    if n != 1 {
        return Err(stale("execution report lost a race"));
    }
    Ok(())
}
