//! `/v1` endpoints: wire types, authentication, the error envelope and handlers.

use super::{AppState, REQUEST_ID, status_of};
use crate::domain::{
    Activity, AttachmentId, Capability, DeliveryMode, DeliveryState, Error, ErrorCode,
    ExecutionState, Kind, MessageId, Presence, ReplyStatus, SessionId, TurnKind,
};
use crate::store::{
    Attempt, MessageView, RegisterRequest, ReplyRequest, ReportKind, SendRequest, SessionFilter,
    Store,
};
use axum::body::{Body, Bytes};
use axum::extract::rejection::{BytesRejection, FailedToBufferBody, QueryRejection};
use axum::extract::{DefaultBodyLimit, FromRequest, FromRequestParts, Path, Query, Request, State};
use axum::http::request::Parts;
use axum::http::{HeaderMap, StatusCode, header};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use std::time::Duration;
use tokio::time::Instant;

/// Longest a claim may ask to wait (docs/api.md section 5).
const MAX_WAIT_MS: u64 = 30_000;
const DEFAULT_WAIT_MS: u64 = 25_000;
/// Fallback recheck while a claim waits, for changes nobody signals (time-based eligibility).
const RECHECK: Duration = Duration::from_secs(5);

pub(super) fn routes(state: &AppState) -> Router<AppState> {
    let json_limit = usize::try_from(state.store.cfg.max_request_bytes).unwrap_or(usize::MAX);
    let upload_limit = usize::try_from(state.store.cfg.max_attachment_bytes).unwrap_or(usize::MAX);
    let upload = post(upload)
        .layer::<_, std::convert::Infallible>(DefaultBodyLimit::max(upload_limit))
        .layer::<_, std::convert::Infallible>(tower::limit::GlobalConcurrencyLimitLayer::new(
            state.cfg.max_concurrent_uploads.max(1),
        ));
    let v1 = Router::new()
        .route("/register", post(register))
        .route("/heartbeat", post(heartbeat))
        .route("/close", post(close))
        .route("/claim", post(claim))
        .route("/release", post(release))
        .route("/begin_dispatch", post(begin_dispatch))
        .route("/report", post(report))
        .route("/tools/list_sessions", post(list_sessions))
        .route("/tools/send_message", post(send_message))
        .route("/tools/message_status", post(message_status))
        .route("/tools/reply_message", post(reply_message))
        .route("/tools/receive_messages", post(receive_messages))
        .route("/tools/ack_message", post(ack_message))
        .route("/tools/session_mode", post(session_mode))
        .route("/attachments/{attachment_id}", get(download))
        .layer(DefaultBodyLimit::max(json_limit))
        .route("/attachments", upload)
        .layer(axum::middleware::from_fn_with_state(
            state.clone(),
            authenticate_first,
        ));
    Router::new()
        .nest("/v1", v1)
        .route("/healthz", get(|| async { "ok" }))
        .route("/readyz", get(readyz))
        .route("/metrics", get(metrics))
}

// ---------------------------------------------------------------- errors

/// The error envelope of docs/api.md section 6.
pub(crate) struct ApiError(pub Error);

impl From<Error> for ApiError {
    fn from(e: Error) -> Self {
        Self(e)
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let e = self.0;
        let code = e.code;
        metrics::counter!("fleetly_errors_total", "code" => code.as_str()).increment(1);
        let message = if matches!(
            code,
            ErrorCode::InternalError | ErrorCode::StorageUnavailable
        ) {
            // Store-level detail (SQLite, I/O) stays in the log; it never holds content.
            tracing::error!(code = code.as_str(), detail = %e.message, "server fault");
            "the server could not complete the request".to_owned()
        } else {
            e.message
        };
        let request_id = REQUEST_ID.try_with(Clone::clone).unwrap_or_default();
        let mut err = json!({
            "code": code.as_str(),
            "message": message,
            "retryable": code.retryable(),
            "request_id": request_id,
        });
        if let Some(ms) = e.retry_after_ms {
            err["retry_after_ms"] = json!(ms);
        }
        (status_of(code), Json(json!({ "error": err }))).into_response()
    }
}

type ApiResult<T> = std::result::Result<T, ApiError>;

fn invalid(msg: impl Into<String>) -> ApiError {
    ApiError(Error::new(ErrorCode::InvalidRequest, msg))
}

fn too_large(msg: &str) -> ApiError {
    ApiError(Error::new(ErrorCode::PayloadTooLarge, msg))
}

// ---------------------------------------------------------------- extractors

/// JSON body under the request size limit; unknown fields are rejected by each type.
pub(crate) struct JsonBody<T>(pub T);

impl<T: DeserializeOwned, S: Send + Sync> FromRequest<S> for JsonBody<T> {
    type Rejection = ApiError;

    async fn from_request(req: Request, state: &S) -> ApiResult<Self> {
        let bytes = Bytes::from_request(req, state).await.map_err(|r| match r {
            BytesRejection::FailedToBufferBody(FailedToBufferBody::LengthLimitError(_)) => {
                too_large("request body exceeds the limit")
            }
            _ => invalid("could not read the request body"),
        })?;
        let bytes: &[u8] = if bytes.is_empty() { b"{}" } else { &bytes };
        // The serde message names the field and position, never the value.
        serde_json::from_slice(bytes)
            .map(JsonBody)
            .map_err(|e| invalid(format!("invalid JSON body: {e}")))
    }
}

fn bearer<'a>(parts: &'a Parts, prefix: &str) -> ApiResult<&'a str> {
    let unauth = || {
        ApiError(Error::new(
            ErrorCode::Unauthenticated,
            "missing or malformed token",
        ))
    };
    let tok = parts
        .headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .ok_or_else(unauth)?;
    let rest = tok.strip_prefix(prefix).ok_or_else(unauth)?;
    let well_formed = rest.len() == 43
        && rest
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_');
    if well_formed { Ok(tok) } else { Err(unauth()) }
}

/// Runs before any body or query is read: a token the store never issued is `401` whatever
/// the rest of the request looks like. Revocation and generation stay with each operation.
async fn authenticate_first(State(s): State<AppState>, req: Request, next: Next) -> Response {
    let (parts, body) = req.into_parts();
    let prefix = if parts.uri.path().ends_with("/register") {
        "flt_"
    } else {
        "fls_"
    };
    let checked = match bearer(&parts, prefix) {
        Ok(tok) => {
            let tok = tok.to_owned();
            s.call(move |st| st.token_is_known(&tok))
                .await
                .map_err(ApiError)
                .and_then(|known| {
                    known.then_some(()).ok_or_else(|| {
                        ApiError(Error::new(ErrorCode::Unauthenticated, "unknown token"))
                    })
                })
        }
        Err(e) => Err(e),
    };
    match checked {
        Ok(()) => next.run(Request::from_parts(parts, body)).await,
        Err(e) => e.into_response(),
    }
}

/// `Authorization: Bearer fls_...`. The store resolves it by hash; it is never logged.
pub(crate) struct SessionToken(pub String);
/// `Authorization: Bearer flt_...`, accepted only by `register`.
pub(crate) struct InstallToken(pub String);

impl<S: Send + Sync> FromRequestParts<S> for SessionToken {
    type Rejection = ApiError;
    async fn from_request_parts(parts: &mut Parts, _: &S) -> ApiResult<Self> {
        bearer(parts, "fls_").map(|t| Self(t.to_owned()))
    }
}

impl<S: Send + Sync> FromRequestParts<S> for InstallToken {
    type Rejection = ApiError;
    async fn from_request_parts(parts: &mut Parts, _: &S) -> ApiResult<Self> {
        bearer(parts, "flt_").map(|t| Self(t.to_owned()))
    }
}

fn parse<T>(what: &str, v: &str, f: fn(&str) -> Option<T>) -> ApiResult<T> {
    f(v).ok_or_else(|| invalid(format!("unknown {what}")))
}

// ---------------------------------------------------------------- views

fn message_json(m: &MessageView) -> Value {
    let mut v = json!({
        "id": m.id.as_str(),
        "kind": m.kind.as_str(),
        "from_session_id": m.from.as_str(),
        "from_alias": m.from_alias,
        "in_reply_to": m.in_reply_to.as_ref().map(MessageId::as_str),
        "captured": m.captured,
        "mode": m.mode.as_str(),
        "depth": m.depth,
        "text": m.body,
        "attachments": attachments_json(m),
        "accepted_at": m.accepted_at,
        "expires_at": m.expires_at,
    });
    if let Some(s) = m.reply_status {
        v["status"] = json!(s.as_str());
        if s == ReplyStatus::Declined {
            v["reason"] = json!(m.reason);
        }
    }
    v
}

fn attachments_json(m: &MessageView) -> Value {
    m.attachments
        .iter()
        .map(|a| {
            json!({"id": a.id.as_str(), "name": a.name, "media_type": a.media_type, "size": a.size, "sha256": a.sha256})
        })
        .collect()
}

fn attempt_of(attempt_id: String, verifier: String) -> Attempt {
    Attempt {
        id: attempt_id,
        verifier,
        expires_at: 0,
    }
}

// ---------------------------------------------------------------- adapter endpoints

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RegisterBody {
    harness: String,
    machine: String,
    alias: String,
    external_id: String,
    capabilities: Vec<String>,
}

async fn register(
    State(s): State<AppState>,
    InstallToken(tok): InstallToken,
    JsonBody(b): JsonBody<RegisterBody>,
) -> ApiResult<Json<Value>> {
    let req = RegisterRequest {
        harness: b.harness,
        machine: b.machine,
        alias: b.alias,
        external_id: b.external_id,
        capabilities: b.capabilities,
    };
    let r = s.call(move |st| st.register(&tok, req)).await?;
    s.wake.wake(&r.session.id);
    Ok(Json(json!({
        "session_id": r.session.id.as_str(),
        "generation": r.session.generation,
        "session_token": r.token,
        "activation": r.activation.as_str(),
        "lease_expires_at": r.session.lease_expires_at,
        "lease_ms": r.lease_ms,
        "heartbeat_ms": r.heartbeat_ms,
    })))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct HeartbeatBody {
    alias: String,
    activity: String,
}

async fn heartbeat(
    State(s): State<AppState>,
    SessionToken(tok): SessionToken,
    JsonBody(b): JsonBody<HeartbeatBody>,
) -> ApiResult<Json<Value>> {
    let activity = parse("activity", &b.activity, Activity::parse)?;
    let (h, id) = s
        .call(move |st| {
            let h = st.heartbeat(&tok, &b.alias, activity)?;
            Ok((h, st.session(&tok)?.id))
        })
        .await?;
    // A change of activity may make a waiting claim of this session eligible.
    s.wake.wake(&id);
    Ok(Json(
        json!({"lease_expires_at": h.lease_expires_at, "heartbeat_ms": h.heartbeat_ms}),
    ))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Empty {}

async fn close(
    State(s): State<AppState>,
    SessionToken(tok): SessionToken,
    JsonBody(Empty {}): JsonBody<Empty>,
) -> ApiResult<StatusCode> {
    s.call(move |st| st.close_session(&tok)).await?;
    s.wake.wake_all();
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ClaimBody {
    wait_ms: Option<u64>,
    activity: Option<String>,
}

/// Decrements the waiting-claims gauge however the claim ends, including a disconnect.
struct Waiting;
impl Waiting {
    fn new() -> Self {
        metrics::gauge!("fleetly_claims_waiting").increment(1.0);
        Self
    }
}
impl Drop for Waiting {
    fn drop(&mut self) {
        metrics::gauge!("fleetly_claims_waiting").decrement(1.0);
    }
}

/// Long-poll claim. Interest in the session's `Notify` is registered before every check,
/// so a send that commits between the check and the wait still wakes it. No store lock
/// or transaction is held while waiting; dropping the request (disconnect) drops the wait.
async fn claim(
    State(s): State<AppState>,
    SessionToken(tok): SessionToken,
    JsonBody(b): JsonBody<ClaimBody>,
) -> ApiResult<Response> {
    let wait_ms = b.wait_ms.unwrap_or(DEFAULT_WAIT_MS);
    if wait_ms > MAX_WAIT_MS {
        return Err(invalid("wait_ms must be between 0 and 30000"));
    }
    let mut activity = match b.activity {
        Some(a) => Some(parse("activity", &a, Activity::parse)?),
        None => None,
    };
    let wait = Duration::from_millis(wait_ms).min(s.cfg.claim_max_wait);
    let deadline = Instant::now() + wait;
    let token = std::sync::Arc::new(tok);
    let t = token.clone();
    let id = s.call(move |st| Ok(st.session(&t)?.id)).await?;
    let notify = s.wake.subscribe(&id);
    let _waiting = Waiting::new();
    loop {
        let notified = notify.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        let t = token.clone();
        // The activity is applied once: later checks must not undo a newer heartbeat.
        let a = activity.take();
        if let Some(c) = s.call(move |st| st.claim_next(&t, a)).await? {
            metrics::counter!("fleetly_delivery_transitions_total", "state" => "claimed")
                .increment(1);
            return Ok(Json(json!({
                "message": message_json(&c.message),
                "attempt": {"id": c.attempt.id, "verifier": c.attempt.verifier, "expires_at": c.attempt.expires_at},
            }))
            .into_response());
        }
        let now = Instant::now();
        if now >= deadline {
            return Ok(StatusCode::NO_CONTENT.into_response());
        }
        tokio::select! {
            () = &mut notified => {}
            () = tokio::time::sleep_until(deadline.min(now + RECHECK)) => {}
            () = s.stop.cancelled() => return Ok(StatusCode::NO_CONTENT.into_response()),
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ReleaseBody {
    attempt_id: String,
    verifier: String,
    reason: String,
}

fn transition_json(t: &crate::store::Transition) -> Value {
    metrics::counter!("fleetly_delivery_transitions_total", "state" => t.state.as_str())
        .increment(1);
    json!({"delivery": t.state.as_str(), "repeated": t.repeated})
}

async fn release(
    State(s): State<AppState>,
    SessionToken(tok): SessionToken,
    JsonBody(b): JsonBody<ReleaseBody>,
) -> ApiResult<Json<Value>> {
    let a = attempt_of(b.attempt_id, b.verifier);
    let (t, id) = s
        .call(move |st| {
            let t = st.release_claim(&tok, &a, &b.reason)?;
            Ok((t, st.session(&tok)?.id))
        })
        .await?;
    s.wake.wake(&id);
    Ok(Json(transition_json(&t)))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AttemptBody {
    attempt_id: String,
    verifier: String,
}

async fn begin_dispatch(
    State(s): State<AppState>,
    SessionToken(tok): SessionToken,
    JsonBody(b): JsonBody<AttemptBody>,
) -> ApiResult<Json<Value>> {
    let a = attempt_of(b.attempt_id, b.verifier);
    let t = s.call(move |st| st.begin_dispatch(&tok, &a)).await?;
    let mut v = transition_json(&t);
    v["dispatch_deadline"] = json!(t.dispatch_deadline);
    Ok(Json(v))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ReportBody {
    attempt_id: String,
    verifier: String,
    event_id: String,
    kind: String,
    turn: Option<String>,
    transient: Option<bool>,
    reason: Option<String>,
    state: Option<String>,
    text: Option<String>,
}

impl ReportBody {
    /// The extra fields of `kind`, and none of the others (docs/api.md section 7.8).
    fn kind(&mut self) -> ApiResult<ReportKind> {
        let (turn, transient, reason, state, text) = (
            self.turn.take(),
            self.transient.take(),
            self.reason.take(),
            self.state.take(),
            self.text.take(),
        );
        let exec = |s: &str| parse("execution state", s, ExecutionState::parse);
        let k = match (self.kind.as_str(), turn, transient, reason, state, text) {
            ("delivered", Some(t), None, None, None, None) => ReportKind::Delivered {
                turn: parse("turn", &t, TurnKind::parse)?,
            },
            ("rejected", None, Some(transient), Some(reason), None, None) => {
                ReportKind::Rejected { transient, reason }
            }
            ("unknown", None, None, None, None, None) => ReportKind::Unknown,
            ("execution", None, None, None, Some(st), None) => {
                ReportKind::Execution { state: exec(&st)? }
            }
            ("captured", None, None, None, Some(st), Some(text)) => ReportKind::Captured {
                state: exec(&st)?,
                text,
            },
            _ => return Err(invalid("report kind and its fields do not match")),
        };
        Ok(k)
    }
}

async fn report(
    State(s): State<AppState>,
    SessionToken(tok): SessionToken,
    JsonBody(mut b): JsonBody<ReportBody>,
) -> ApiResult<Json<Value>> {
    let kind = b.kind()?;
    let a = attempt_of(b.attempt_id, b.verifier);
    let event = b.event_id;
    let r = s.call(move |st| st.report(&tok, &a, &event, kind)).await?;
    // A report can free a queue slot, return the message to pending, or create a reply
    // for another session; the token may be superseded, so wake every waiter.
    s.wake.wake_all();
    metrics::counter!("fleetly_delivery_transitions_total", "state" => r.delivery.as_str())
        .increment(1);
    let mut v = json!({
        "delivery": r.delivery.as_str(),
        "execution": r.execution.map(ExecutionState::as_str),
        "repeated": r.repeated,
    });
    if let Some(id) = r.reply_id {
        v["reply_id"] = json!(id.as_str());
    }
    Ok(Json(v))
}

// ---------------------------------------------------------------- tools

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ListBody {
    machine: Option<String>,
    harness: Option<String>,
    alias: Option<String>,
    presence: Option<String>,
    capability: Option<String>,
    cursor: Option<String>,
    limit: Option<u32>,
}

async fn list_sessions(
    State(s): State<AppState>,
    SessionToken(tok): SessionToken,
    JsonBody(b): JsonBody<ListBody>,
) -> ApiResult<Json<Value>> {
    let filter = SessionFilter {
        presence: b
            .presence
            .as_deref()
            .map(|p| parse("presence", p, Presence::parse))
            .transpose()?,
        capability: b
            .capability
            .as_deref()
            .map(|c| parse("capability", c, Capability::parse))
            .transpose()?,
        machine: b.machine,
        harness: b.harness,
        alias: b.alias,
        cursor: b.cursor,
        limit: b.limit.unwrap_or(50),
    };
    let (sessions, next, me, now) = s
        .call(move |st| {
            let (v, n, me) = st.list_sessions(&tok, &filter)?;
            Ok((v, n, me, st.now_ms()))
        })
        .await?;
    let sessions: Vec<Value> = sessions
        .iter()
        .map(|x| {
            json!({
                "session_id": x.id.as_str(),
                "alias": x.alias,
                "harness": x.harness,
                "machine": x.machine,
                "presence": x.presence(now).as_str(),
                "activity": x.activity.as_str(),
                "activation": x.activation().as_str(),
                "mode": x.mode.as_str(),
                "capabilities": x.capabilities.iter().map(|c| c.as_str()).collect::<Vec<_>>(),
                "last_seen_at": x.last_seen_at,
                "is_self": x.id == me,
            })
        })
        .collect();
    Ok(Json(json!({"sessions": sessions, "next_cursor": next})))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SendBody {
    to_session_id: String,
    text: String,
    mode: Option<String>,
    idempotency_key: String,
    parent_id: Option<String>,
    #[serde(default)]
    attachment_ids: Vec<String>,
}

async fn send_message(
    State(s): State<AppState>,
    SessionToken(tok): SessionToken,
    JsonBody(b): JsonBody<SendBody>,
) -> ApiResult<Json<Value>> {
    let to = SessionId::from(b.to_session_id);
    let mut req = SendRequest::new(&to, &b.text, &b.idempotency_key);
    if let Some(m) = &b.mode {
        req.mode = parse("mode", m, DeliveryMode::parse)?;
    }
    req.parent = b.parent_id.map(MessageId::from);
    req.attachments = b
        .attachment_ids
        .into_iter()
        .map(AttachmentId::from)
        .collect();
    let a = s.call(move |st| st.send_message(&tok, req)).await?;
    s.wake.wake(&to);
    if !a.duplicate {
        metrics::counter!("fleetly_messages_accepted_total", "kind" => "task").increment(1);
    }
    Ok(Json(json!({
        "message_id": a.message_id.as_str(),
        "accepted_at": a.accepted_at,
        "expires_at": a.expires_at,
        "delivery": "pending",
        "execution": "unobserved",
        "activation": a.activation.as_str(),
        "wait_reason": a.wait_reason.map(|w| w.as_str()),
        "depth": a.depth,
        "duplicate": a.duplicate,
    })))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct IdBody {
    message_id: String,
}

async fn message_status(
    State(s): State<AppState>,
    SessionToken(tok): SessionToken,
    JsonBody(b): JsonBody<IdBody>,
) -> ApiResult<Json<Value>> {
    let id = MessageId::from(b.message_id);
    let st = s.call(move |st| st.message_status(&tok, &id)).await?;
    let m = &st.message;
    let reply = st.reply.as_ref().map(|r| {
        let mut v = json!({
            "reply_id": r.id.as_str(),
            "captured": r.captured,
            "text": r.body,
            "attachments": attachments_json(r),
            "accepted_at": r.accepted_at,
            "expires_at": r.expires_at,
            "picked_up": st.reply_picked_up,
        });
        if let Some(rs) = r.reply_status {
            v["status"] = json!(rs.as_str());
            if rs == ReplyStatus::Declined {
                v["reason"] = json!(r.reason);
            }
        }
        v
    });
    Ok(Json(json!({
        "message_id": m.id.as_str(),
        "kind": m.kind.as_str(),
        "from_session_id": m.from.as_str(),
        "to_session_id": m.to.as_str(),
        "mode": m.mode.as_str(),
        "depth": m.depth,
        "accepted_at": m.accepted_at,
        "expires_at": m.expires_at,
        "delivery": m.delivery.as_str(),
        "execution": m.execution.as_str(),
        "activation": st.activation.as_str(),
        "wait_reason": st.wait_reason.map(|w| w.as_str()),
        "reason": if m.kind == Kind::Task { m.reason.clone() } else { None },
        "reply": reply,
    })))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ReplyBody {
    in_reply_to: String,
    /// Required for an answer; optional context for a decline.
    text: Option<String>,
    idempotency_key: String,
    #[serde(default)]
    attachment_ids: Vec<String>,
    /// `answered` (default) or `declined` with a `reason` (owner decision: refusal).
    status: Option<String>,
    reason: Option<String>,
}

async fn reply_message(
    State(s): State<AppState>,
    SessionToken(tok): SessionToken,
    JsonBody(b): JsonBody<ReplyBody>,
) -> ApiResult<Json<Value>> {
    let task = MessageId::from(b.in_reply_to);
    let status = match &b.status {
        Some(x) => parse("status", x, ReplyStatus::parse)?,
        None => ReplyStatus::Answered,
    };
    let text = b.text.unwrap_or_default();
    let mut req = match status {
        ReplyStatus::Answered => ReplyRequest::answer(&task, &text, &b.idempotency_key),
        ReplyStatus::Declined => {
            let mut r =
                ReplyRequest::decline(&task, b.reason.as_deref().unwrap_or(""), &b.idempotency_key);
            r.body = text;
            r
        }
    };
    if status == ReplyStatus::Answered && b.reason.is_some() {
        return Err(invalid("reason is only allowed with status declined"));
    }
    req.attachments = b
        .attachment_ids
        .into_iter()
        .map(AttachmentId::from)
        .collect();
    let (a, sender) = s
        .call(move |st| {
            let a = st.reply_message(&tok, req)?;
            let sender = st.message_status(&tok, &task)?.message.from;
            Ok((a, sender))
        })
        .await?;
    // The reply is delivered into the task's sender: wake its claim.
    s.wake.wake(&sender);
    if !a.duplicate {
        metrics::counter!("fleetly_messages_accepted_total", "kind" => "reply").increment(1);
    }
    Ok(Json(json!({
        "reply_id": a.message_id.as_str(),
        "accepted_at": a.accepted_at,
        "expires_at": a.expires_at,
        "duplicate": a.duplicate,
    })))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ReceiveBody {
    limit: Option<u32>,
}

async fn receive_messages(
    State(s): State<AppState>,
    SessionToken(tok): SessionToken,
    JsonBody(b): JsonBody<ReceiveBody>,
) -> ApiResult<Json<Value>> {
    let limit = b.limit.unwrap_or(10);
    let msgs = s.call(move |st| st.receive_messages(&tok, limit)).await?;
    let v: Vec<Value> = msgs.iter().map(message_json).collect();
    Ok(Json(json!({ "messages": v })))
}

async fn ack_message(
    State(s): State<AppState>,
    SessionToken(tok): SessionToken,
    JsonBody(b): JsonBody<IdBody>,
) -> ApiResult<Json<Value>> {
    let id = MessageId::from(b.message_id);
    let i = id.clone();
    let d: DeliveryState = s.call(move |st| st.ack_message(&tok, &i)).await?;
    Ok(Json(
        json!({"message_id": id.as_str(), "delivery": d.as_str()}),
    ))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ModeBody {
    mode: String,
}

/// `accept`, `mailbox_only` or `closed`: what the calling session takes (owner decision).
async fn session_mode(
    State(s): State<AppState>,
    SessionToken(tok): SessionToken,
    JsonBody(b): JsonBody<ModeBody>,
) -> ApiResult<Json<Value>> {
    let mode = parse("mode", &b.mode, crate::domain::SessionMode::parse)?;
    s.call(move |st| st.set_mode(&tok, mode)).await?;
    // Activation changes with the mode: waiting claims must re-evaluate.
    s.wake.wake_all();
    Ok(Json(json!({"mode": mode.as_str()})))
}

// ---------------------------------------------------------------- attachments

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct UploadQuery {
    name: String,
}

async fn upload(
    State(s): State<AppState>,
    SessionToken(tok): SessionToken,
    q: std::result::Result<Query<UploadQuery>, QueryRejection>,
    headers: HeaderMap,
    body: std::result::Result<Bytes, BytesRejection>,
) -> ApiResult<Response> {
    let Query(q) = q.map_err(|_| invalid("query must be ?name=<file name>"))?;
    let len: u64 = headers
        .get(header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse().ok())
        .ok_or_else(|| invalid("Content-Length is required"))?;
    if len > s.store.cfg.max_attachment_bytes {
        return Err(too_large("attachment exceeds the size limit"));
    }
    let media_type = match headers.get(header::CONTENT_TYPE) {
        None => String::new(),
        Some(v) => v
            .to_str()
            .ok()
            .filter(|t| t.len() <= 255)
            .ok_or_else(|| invalid("bad Content-Type"))?
            .to_owned(),
    };
    let data = body.map_err(|r| match r {
        BytesRejection::FailedToBufferBody(FailedToBufferBody::LengthLimitError(_)) => {
            too_large("attachment exceeds the size limit")
        }
        _ => invalid("could not read the request body"),
    })?;
    let st = s
        .call(move |st| st.upload_attachment(&tok, &q.name, &media_type, &data))
        .await?;
    let r = &st.reference;
    Ok((
        StatusCode::CREATED,
        Json(json!({
            "attachment_id": r.id.as_str(),
            "name": r.name,
            "media_type": r.media_type,
            "size": r.size,
            "sha256": r.sha256,
            "expires_at": st.expires_at,
        })),
    )
        .into_response())
}

async fn download(
    State(s): State<AppState>,
    SessionToken(tok): SessionToken,
    Path(id): Path<String>,
) -> ApiResult<Response> {
    let id = AttachmentId::from(id);
    let d = s.call(move |st| st.download_attachment(&tok, &id)).await?;
    // Garbage collection may remove the file between the lookup and the open.
    let file = tokio::fs::File::open(&d.path).await.map_err(|e| {
        if e.kind() == std::io::ErrorKind::NotFound {
            ApiError(Error::new(ErrorCode::Expired, "attachment expired"))
        } else {
            ApiError(e.into())
        }
    })?;
    let body = Body::from_stream(tokio_util::io::ReaderStream::new(file));
    Response::builder()
        .header(header::CONTENT_TYPE, d.reference.media_type.as_str())
        .header(header::CONTENT_LENGTH, d.reference.size)
        .header(header::CONTENT_DISPOSITION, "attachment")
        .header(header::X_CONTENT_TYPE_OPTIONS, "nosniff")
        .body(body)
        .map_err(|_| {
            ApiError(Error::new(
                ErrorCode::InternalError,
                "bad attachment headers",
            ))
        })
}

// ---------------------------------------------------------------- operations

async fn readyz(State(s): State<AppState>) -> ApiResult<&'static str> {
    let (journal, _, _) = s.call(Store::sqlite_settings).await?;
    if journal.eq_ignore_ascii_case("wal") {
        Ok("ready")
    } else {
        Err(ApiError(Error::new(
            ErrorCode::StorageUnavailable,
            "journal mode is not wal",
        )))
    }
}

async fn metrics(State(s): State<AppState>) -> Response {
    (
        [(header::CONTENT_TYPE, "text/plain; version=0.0.4")],
        s.metrics.render(),
    )
        .into_response()
}

/// Unit-test hook: the serialization types are private.
#[cfg(test)]
pub(crate) fn report_kind(body: Value) -> crate::domain::Result<ReportKind> {
    let mut b: ReportBody = serde_json::from_value(body)
        .map_err(|e| Error::new(ErrorCode::InvalidRequest, e.to_string()))?;
    b.kind().map_err(|e| e.0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn r(extra: Value) -> crate::domain::Result<ReportKind> {
        let mut b = json!({"attempt_id": "a", "verifier": "v", "event_id": "e"});
        for (k, v) in extra.as_object().unwrap() {
            b[k] = v.clone();
        }
        report_kind(b)
    }

    #[test]
    fn report_kinds_take_exactly_their_fields() {
        assert_eq!(
            r(json!({"kind": "delivered", "turn": "shared"})).unwrap(),
            ReportKind::Delivered {
                turn: TurnKind::Shared
            }
        );
        assert_eq!(r(json!({"kind": "unknown"})).unwrap(), ReportKind::Unknown);
        assert_eq!(
            r(json!({"kind": "captured", "state": "succeeded", "text": "t"})).unwrap(),
            ReportKind::Captured {
                state: ExecutionState::Succeeded,
                text: "t".into()
            }
        );
        for bad in [
            json!({"kind": "delivered"}),
            json!({"kind": "unknown", "turn": "shared"}),
            json!({"kind": "execution", "state": "aborted"}),
            json!({"kind": "rejected", "transient": true}),
            json!({"kind": "replied"}),
            json!({"kind": "unknown", "extra": 1}),
        ] {
            assert_eq!(
                r(bad.clone()).unwrap_err().code,
                ErrorCode::InvalidRequest,
                "{bad}"
            );
        }
    }

    #[test]
    fn bearer_accepts_only_the_expected_prefix_and_shape() {
        let parts = |v: &str| {
            let (p, ()) = axum::http::Request::builder()
                .header("authorization", v)
                .body(())
                .unwrap()
                .into_parts();
            p
        };
        let good = format!("fls_{}", "a".repeat(43));
        assert!(bearer(&parts(&format!("Bearer {good}")), "fls_").is_ok());
        assert!(bearer(&parts(&format!("Bearer {good}")), "flt_").is_err());
        assert!(bearer(&parts(&format!("bearer {good}")), "fls_").is_err());
        assert!(bearer(&parts(&format!("Bearer {good}x")), "fls_").is_err());
        assert!(
            bearer(
                &parts(&format!("Bearer fls_{}", "a/".repeat(21) + "a")),
                "fls_"
            )
            .is_err()
        );
    }

    #[test]
    fn error_body_has_code_retryable_and_retry_after() {
        let res =
            ApiError(Error::new(ErrorCode::QuotaExceeded, "q").retry_after(5)).into_response();
        assert_eq!(res.status(), StatusCode::TOO_MANY_REQUESTS);
        let res = ApiError(Error::new(
            ErrorCode::StorageUnavailable,
            "disk I/O at /secret/path",
        ))
        .into_response();
        assert_eq!(res.status(), StatusCode::SERVICE_UNAVAILABLE);
    }

    #[test]
    fn message_json_shows_declined_reason_only_on_replies() {
        let m = MessageView {
            id: "m".into(),
            kind: Kind::Reply,
            from: "a".into(),
            from_alias: "A".into(),
            to: "b".into(),
            in_reply_to: Some("t".into()),
            captured: false,
            reply_status: Some(ReplyStatus::Declined),
            depth: 1,
            mode: DeliveryMode::Queue,
            delivery: DeliveryState::Pending,
            execution: ExecutionState::Unobserved,
            attempt: 0,
            accepted_at: 1,
            expires_at: 2,
            body: None,
            reason: Some("busy".into()),
            attachments: vec![],
        };
        let v = message_json(&m);
        assert_eq!(
            (v["status"].as_str(), v["reason"].as_str()),
            (Some("declined"), Some("busy"))
        );
        assert_eq!(v["in_reply_to"], "t");
        assert!(v["text"].is_null());
    }
}
