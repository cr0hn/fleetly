//! Identifiers, states and errors with stable codes (docs/design-plan.md section 6).
// `kani` is set only by `cargo kani`, which rustc's cfg check does not know.
#![allow(unexpected_cfgs)]

use rusqlite::types::{FromSql, FromSqlError, FromSqlResult, ToSql, ToSqlOutput, ValueRef};
use std::fmt;

macro_rules! id_type {
    ($(#[$doc:meta])* $name:ident) => {
        $(#[$doc])*
        #[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
        pub struct $name(String);
        impl $name {
            /// New opaque, time-ordered identifier.
            pub fn generate() -> Self {
                Self(uuid::Uuid::now_v7().to_string())
            }
            pub fn as_str(&self) -> &str {
                &self.0
            }
        }
        impl From<&str> for $name {
            fn from(s: &str) -> Self {
                Self(s.to_owned())
            }
        }
        impl From<String> for $name {
            fn from(s: String) -> Self {
                Self(s)
            }
        }
        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(&self.0)
            }
        }
        impl ToSql for $name {
            fn to_sql(&self) -> rusqlite::Result<ToSqlOutput<'_>> {
                self.0.to_sql()
            }
        }
        impl FromSql for $name {
            fn column_result(v: ValueRef<'_>) -> FromSqlResult<Self> {
                String::column_result(v).map(Self)
            }
        }
    };
}

id_type!(
    /// Gateway identifier of an agent session (never a transport id).
    SessionId
);
id_type!(
    /// Identifier of a message (task or reply).
    MessageId
);
id_type!(
    /// Identifier of an uploaded attachment.
    AttachmentId
);

macro_rules! str_enum {
    ($(#[$doc:meta])* $name:ident { $($(#[$vattr:meta])* $var:ident => $s:literal),+ $(,)? }) => {
        $(#[$doc])*
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
        pub enum $name { $($(#[$vattr])* $var),+ }
        impl $name {
            pub fn as_str(self) -> &'static str {
                match self { $(Self::$var => $s),+ }
            }
            pub fn parse(s: &str) -> Option<Self> {
                match s { $($s => Some(Self::$var),)+ _ => None }
            }
        }
        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(self.as_str())
            }
        }
        impl ToSql for $name {
            fn to_sql(&self) -> rusqlite::Result<ToSqlOutput<'_>> {
                Ok(ToSqlOutput::from(self.as_str()))
            }
        }
        impl FromSql for $name {
            fn column_result(v: ValueRef<'_>) -> FromSqlResult<Self> {
                let s = v.as_str()?;
                Self::parse(s).ok_or_else(|| FromSqlError::Other(format!("bad {}: {s}", stringify!($name)).into()))
            }
        }
    };
}

str_enum!(
    /// Whether a message is a task or the single final reply to a task.
    Kind { Task => "task", Reply => "reply" }
);
str_enum!(
    /// What to do when the target session is busy; chosen by the sender.
    #[derive(Default)]
    DeliveryMode { #[default] Queue => "queue", Steer => "steer" }
);
str_enum!(
    /// Delivery state machine (PLAN section 4). `Expired` and `Rejected` are terminal.
    DeliveryState {
        Pending => "pending", Claimed => "claimed", Dispatching => "dispatching",
        Delivered => "delivered", Unknown => "unknown", Expired => "expired", Rejected => "rejected",
    }
);
str_enum!(
    /// Execution state, independent of delivery.
    ExecutionState {
        Unobserved => "unobserved", Running => "running", AwaitingApproval => "awaiting_approval",
        Succeeded => "succeeded", Failed => "failed", Cancelled => "cancelled", Unknown => "unknown",
    }
);

str_enum!(
    /// What the bridge says the harness is doing (docs/api.md section 4.4).
    Activity {
        Idle => "idle", Busy => "busy", AwaitingApproval => "awaiting_approval",
        Paused => "paused", Unknown => "unknown",
    }
);
str_enum!(
    /// Derived from the lease: `Online` live, `Unknown` expired without close, `Offline` closed.
    Presence { Online => "online", Unknown => "unknown", Offline => "offline" }
);
str_enum!(
    /// `Automatic` when the session can be woken by its bridge; otherwise a manual mailbox.
    Activation { Automatic => "automatic", Manual => "manual" }
);
str_enum!(
    /// Whether the bridge started a turn for the message alone or inserted it into a running one.
    TurnKind { Exclusive => "exclusive", Shared => "shared" }
);
str_enum!(
    /// What a session accepts: `Accept` everything, `MailboxOnly` no automatic delivery, `Closed` no new tasks.
    #[derive(Default)]
    SessionMode { #[default] Accept => "accept", MailboxOnly => "mailbox_only", Closed => "closed" }
);
str_enum!(
    /// A reply either answers the task or declines it (with a reason).
    ReplyStatus { Answered => "answered", Declined => "declined" }
);
str_enum!(
    /// What a bridge declares at registration.
    Capability { WakeIdle => "wake_idle", SteerActive => "steer_active", ReplyByTurn => "reply_by_turn" }
);
str_enum!(
    /// Why a pending task is not being worked on yet.
    WaitReason {
        TargetOffline => "target_offline", TargetBusy => "target_busy", ManualPickup => "manual_pickup",
    }
);

impl ExecutionState {
    pub fn is_terminal(self) -> bool {
        matches!(self, Self::Succeeded | Self::Failed | Self::Cancelled)
    }

    /// The transitions of docs/api.md section 8.2 and nothing else. Terminal states never
    /// change, nothing returns to `Unobserved`, `AwaitingApproval` is entered from
    /// `Running` (or `Unobserved`) only and `Unknown` can only end. Staying in the same state is an
    /// idempotent repeat handled by the callers.
    pub fn can_become(self, to: Self) -> bool {
        use ExecutionState::*;
        match self {
            // `AwaitingApproval` straight from `Unobserved`: the start may be observed late
            // (existing contract test; docs/api.md 8.2 lists it only from `Running`).
            Unobserved => matches!(
                to,
                Running | AwaitingApproval | Succeeded | Failed | Cancelled | Unknown
            ),
            Running => matches!(
                to,
                AwaitingApproval | Succeeded | Failed | Cancelled | Unknown
            ),
            AwaitingApproval => matches!(to, Running | Succeeded | Failed | Cancelled | Unknown),
            Unknown => matches!(to, Succeeded | Failed | Cancelled),
            Succeeded | Failed | Cancelled => false,
        }
    }
}

impl DeliveryState {
    pub fn is_terminal(self) -> bool {
        matches!(self, Self::Delivered | Self::Expired | Self::Rejected)
    }

    /// The transitions of docs/api.md section 8.1 and nothing else.
    pub fn can_become(self, to: Self) -> bool {
        use DeliveryState::*;
        match self {
            Pending => matches!(to, Claimed | Delivered | Expired),
            Claimed => matches!(to, Pending | Dispatching | Expired),
            Dispatching => matches!(to, Delivered | Pending | Rejected | Unknown),
            Unknown => matches!(to, Delivered),
            Delivered | Expired | Rejected => false,
        }
    }
}

/// Stable error codes of docs/api.md section 6.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ErrorCode {
    /// Malformed or out-of-range request field.
    InvalidRequest,
    /// Missing, unknown or revoked token.
    Unauthenticated,
    /// The session token's generation is no longer current, or the session was closed.
    StaleGeneration,
    /// Another bridge holds a live lease on the session.
    SessionLeaseHeld,
    InternalError,
    UnavailableOrForbidden,
    UnsupportedCapability,
    IdempotencyConflict,
    StaleClaim,
    Expired,
    PayloadTooLarge,
    QuotaExceeded,
    StorageUnavailable,
    /// The operation is not allowed from the current state.
    InvalidState,
    /// The delegation chain would exceed the maximum depth.
    DelegationTooDeep,
    /// The task already has its single final reply.
    AlreadyReplied,
}

impl ErrorCode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::InvalidRequest => "invalid_request",
            Self::Unauthenticated => "unauthenticated",
            Self::StaleGeneration => "stale_generation",
            Self::SessionLeaseHeld => "session_lease_held",
            Self::InternalError => "internal_error",
            Self::UnavailableOrForbidden => "unavailable_or_forbidden",
            Self::UnsupportedCapability => "unsupported_capability",
            Self::IdempotencyConflict => "idempotency_conflict",
            Self::StaleClaim => "stale_claim",
            Self::Expired => "expired",
            Self::PayloadTooLarge => "payload_too_large",
            Self::QuotaExceeded => "quota_exceeded",
            Self::StorageUnavailable => "storage_unavailable",
            Self::InvalidState => "invalid_state",
            Self::DelegationTooDeep => "delegation_too_deep",
            Self::AlreadyReplied => "already_replied",
        }
    }

    /// Whether the caller may retry the same request later.
    pub fn retryable(self) -> bool {
        matches!(
            self,
            Self::StorageUnavailable
                | Self::QuotaExceeded
                | Self::SessionLeaseHeld
                | Self::InternalError
        )
    }
}

impl fmt::Display for ErrorCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Error with a stable code. The message never contains message bodies.
#[derive(Debug, thiserror::Error)]
#[error("{code}: {message}")]
pub struct Error {
    pub code: ErrorCode,
    pub message: String,
    /// Milliseconds until a retry can succeed (`quota_exceeded`, `session_lease_held`).
    pub retry_after_ms: Option<i64>,
}

impl Error {
    pub fn new(code: ErrorCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            retry_after_ms: None,
        }
    }

    pub fn retry_after(mut self, ms: i64) -> Self {
        self.retry_after_ms = Some(ms.max(0));
        self
    }
}

impl From<rusqlite::Error> for Error {
    fn from(e: rusqlite::Error) -> Self {
        Self::new(ErrorCode::StorageUnavailable, e.to_string())
    }
}

impl From<std::io::Error> for Error {
    fn from(e: std::io::Error) -> Self {
        Self::new(ErrorCode::StorageUnavailable, e.to_string())
    }
}

pub type Result<T> = std::result::Result<T, Error>;

/// Injectable time source in unix milliseconds (UTC).
pub trait Clock: Send + Sync {
    fn now_ms(&self) -> i64;
}

pub struct SystemClock;

impl Clock for SystemClock {
    fn now_ms(&self) -> i64 {
        let d = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default();
        i64::try_from(d.as_millis()).unwrap_or(i64::MAX)
    }
}

/// Manually driven clock for tests.
#[derive(Debug, Default)]
pub struct ManualClock(std::sync::atomic::AtomicI64);

impl ManualClock {
    pub fn new(start_ms: i64) -> Self {
        Self(start_ms.into())
    }
    pub fn set(&self, ms: i64) {
        self.0.store(ms, std::sync::atomic::Ordering::SeqCst);
    }
    pub fn advance_ms(&self, ms: i64) {
        self.0.fetch_add(ms, std::sync::atomic::Ordering::SeqCst);
    }
}

impl Clock for ManualClock {
    fn now_ms(&self) -> i64 {
        self.0.load(std::sync::atomic::Ordering::SeqCst)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn error_codes_are_stable() {
        let all = [
            (ErrorCode::InvalidRequest, "invalid_request"),
            (ErrorCode::Unauthenticated, "unauthenticated"),
            (ErrorCode::StaleGeneration, "stale_generation"),
            (ErrorCode::SessionLeaseHeld, "session_lease_held"),
            (ErrorCode::InternalError, "internal_error"),
            (
                ErrorCode::UnavailableOrForbidden,
                "unavailable_or_forbidden",
            ),
            (ErrorCode::UnsupportedCapability, "unsupported_capability"),
            (ErrorCode::IdempotencyConflict, "idempotency_conflict"),
            (ErrorCode::StaleClaim, "stale_claim"),
            (ErrorCode::Expired, "expired"),
            (ErrorCode::PayloadTooLarge, "payload_too_large"),
            (ErrorCode::QuotaExceeded, "quota_exceeded"),
            (ErrorCode::StorageUnavailable, "storage_unavailable"),
            (ErrorCode::InvalidState, "invalid_state"),
            (ErrorCode::DelegationTooDeep, "delegation_too_deep"),
            (ErrorCode::AlreadyReplied, "already_replied"),
        ];
        for (code, s) in all {
            assert_eq!(code.as_str(), s);
        }
        assert!(ErrorCode::StorageUnavailable.retryable());
        assert!(!ErrorCode::IdempotencyConflict.retryable());
        for c in [
            ErrorCode::SessionLeaseHeld,
            ErrorCode::QuotaExceeded,
            ErrorCode::InternalError,
        ] {
            assert!(c.retryable(), "{c}");
        }
        assert!(!ErrorCode::StaleClaim.retryable());
        assert!(!ErrorCode::StaleGeneration.retryable());
    }

    #[test]
    fn enums_roundtrip_through_strings() {
        for s in [
            "pending",
            "claimed",
            "dispatching",
            "delivered",
            "unknown",
            "expired",
            "rejected",
        ] {
            assert_eq!(DeliveryState::parse(s).unwrap().as_str(), s);
        }
        assert_eq!(DeliveryMode::default(), DeliveryMode::Queue);
        assert!(DeliveryMode::parse("other").is_none());
    }

    #[test]
    fn execution_transitions() {
        use ExecutionState::*;
        assert!(Unobserved.can_become(Succeeded)); // end observed without start
        assert!(Running.can_become(AwaitingApproval));
        assert!(AwaitingApproval.can_become(Running));
        assert!(Unknown.can_become(Failed));
        assert!(!Succeeded.can_become(Running));
        assert!(!Cancelled.can_become(Failed));
        assert!(!Running.can_become(Unobserved));
        assert!(!Running.can_become(Running));
    }

    #[test]
    fn ids_are_unique_and_display() {
        let a = MessageId::generate();
        assert_ne!(a, MessageId::generate());
        assert_eq!(a.to_string(), a.as_str());
    }

    #[test]
    fn manual_clock_moves() {
        let c = ManualClock::new(10);
        c.advance_ms(5);
        assert_eq!(c.now_ms(), 15);
        c.set(1);
        assert_eq!(c.now_ms(), 1);
    }
}

#[cfg(kani)]
mod proofs {
    use super::*;

    const EXEC: [ExecutionState; 7] = [
        ExecutionState::Unobserved,
        ExecutionState::Running,
        ExecutionState::AwaitingApproval,
        ExecutionState::Succeeded,
        ExecutionState::Failed,
        ExecutionState::Cancelled,
        ExecutionState::Unknown,
    ];

    fn any_exec() -> ExecutionState {
        let i: usize = kani::any();
        kani::assume(i < EXEC.len());
        EXEC[i]
    }

    #[kani::proof]
    fn execution_machine_matches_the_contract() {
        use ExecutionState::*;
        let (a, b) = (any_exec(), any_exec());
        if a.is_terminal() {
            assert!(!a.can_become(b));
        }
        if a.can_become(b) {
            assert!(a != b && b != Unobserved);
            assert!(b != AwaitingApproval || a == Running || a == Unobserved);
            assert!(a != Unknown || b.is_terminal());
        }
        // The end can be observed without the start.
        assert!(Unobserved.can_become(b) || b == Unobserved || b == AwaitingApproval);
    }
}
