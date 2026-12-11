//! Unit tests: one per transition and error, on a real SQLite file in a temp dir.

use super::*;
use crate::domain::{
    Activity, AttachmentId, DeliveryMode, DeliveryState, ErrorCode, ExecutionState, ManualClock,
    ReplyStatus, TurnKind,
};
use std::sync::atomic::{AtomicU64, Ordering};
use tempfile::TempDir;

const T0: i64 = 1_000_000;
const DAY: i64 = 24 * 3600 * 1000;
const ALL: [&str; 3] = ["wake_idle", "steer_active", "reply_by_turn"];

/// A registered session and its token.
struct P {
    id: SessionId,
    tok: String,
}

struct Fx {
    _dir: TempDir,
    clock: Arc<ManualClock>,
    store: Store,
    inst: String,
    a: P,
    b: P,
    /// No `wake_idle`: a manual mailbox.
    manual: P,
}

fn reg(store: &Store, inst: &str, ext: &str, caps: &[&str]) -> Result<Registration> {
    store.register(
        inst,
        RegisterRequest {
            harness: "omp".into(),
            machine: "m1".into(),
            alias: format!("alias-{ext}"),
            external_id: ext.into(),
            capabilities: caps.iter().map(|c| (*c).into()).collect(),
        },
    )
}

fn peer(store: &Store, inst: &str, ext: &str, caps: &[&str]) -> P {
    let r = reg(store, inst, ext, caps).unwrap();
    P {
        id: r.session.id,
        tok: r.token,
    }
}

fn fx_with(f: impl FnOnce(&mut Config)) -> Fx {
    let dir = TempDir::new().unwrap();
    let clock = Arc::new(ManualClock::new(T0));
    let mut cfg = Config::new(dir.path());
    f(&mut cfg);
    let store = Store::open(cfg, clock.clone()).unwrap();
    let inst = store.create_installation("test").unwrap();
    let (a, b, manual) = (
        peer(&store, &inst, "a", &ALL),
        peer(&store, &inst, "b", &ALL),
        peer(&store, &inst, "manual", &[]),
    );
    Fx {
        _dir: dir,
        clock,
        store,
        inst,
        a,
        b,
        manual,
    }
}

fn fx() -> Fx {
    fx_with(|_| {})
}

fn code<T: std::fmt::Debug>(r: Result<T>) -> ErrorCode {
    r.unwrap_err().code
}

fn ev() -> String {
    static N: AtomicU64 = AtomicU64::new(0);
    format!("e{}", N.fetch_add(1, Ordering::SeqCst))
}

fn send(f: &Fx, key: &str, body: &str) -> Accepted {
    f.store
        .send_message(&f.a.tok, SendRequest::new(&f.b.id, body, key))
        .unwrap()
}

fn claim(f: &Fx) -> Claim {
    f.store
        .claim_next(&f.b.tok, Some(Activity::Idle))
        .unwrap()
        .unwrap()
}

fn status(f: &Fx, id: &MessageId) -> Status {
    f.store.message_status(&f.a.tok, id).unwrap()
}

fn rep(f: &Fx, a: &Attempt, kind: ReportKind) -> Result<Report> {
    f.store.report(&f.b.tok, a, &ev(), kind)
}

fn delivered(f: &Fx, a: &Attempt) -> Result<Report> {
    rep(
        f,
        a,
        ReportKind::Delivered {
            turn: TurnKind::Exclusive,
        },
    )
}

fn exec(f: &Fx, a: &Attempt, state: ExecutionState) -> Result<Report> {
    rep(f, a, ReportKind::Execution { state })
}

fn db(f: &Fx) -> Connection {
    Connection::open(f._dir.path().join("fleetly.db")).unwrap()
}

fn body_of(f: &Fx, id: &MessageId) -> Option<String> {
    db(f)
        .query_row("SELECT body FROM messages WHERE id = ?", [id], |r| r.get(0))
        .unwrap()
}

/// Send, claim and begin dispatch; returns the attempt.
fn dispatching(f: &Fx, key: &str) -> (MessageId, Attempt) {
    let id = send(f, key, "do it").message_id;
    let c = claim(f);
    f.store.begin_dispatch(&f.b.tok, &c.attempt).unwrap();
    (id, c.attempt)
}

fn upload(f: &Fx, who: &P, data: &[u8]) -> AttachmentId {
    f.store
        .upload_attachment(&who.tok, "f.txt", "text/plain", data)
        .unwrap()
        .reference
        .id
}

#[test]
fn opens_with_wal_full_and_foreign_keys() {
    let f = fx();
    let (journal, sync, fk) = f.store.sqlite_settings().unwrap();
    assert_eq!((journal.as_str(), sync, fk), ("wal", 2, 1));
    f.store.checkpoint().unwrap();
}

#[test]
fn accept_is_pending_with_seven_day_expiry() {
    let f = fx();
    let r = send(&f, "k1", "hello");
    assert_eq!(r.expires_at, T0 + 7 * DAY);
    assert!(!r.duplicate);
    assert_eq!(
        (r.depth, r.activation),
        (1, crate::domain::Activation::Automatic)
    );
    let s = status(&f, &r.message_id).message;
    assert_eq!(s.delivery, DeliveryState::Pending);
    assert_eq!(s.execution, ExecutionState::Unobserved);
    assert_eq!(s.mode, DeliveryMode::Queue);
    assert_eq!(s.body, None, "status never shows the task text");
    assert_eq!(body_of(&f, &r.message_id).as_deref(), Some("hello"));
    assert_eq!(claim(&f).message.body.as_deref(), Some("hello"));
}

#[test]
fn same_key_same_request_returns_same_id() {
    let f = fx();
    let first = send(&f, "k", "same");
    f.clock.advance_ms(5000);
    let again = send(&f, "k", "same");
    assert_eq!(first.message_id, again.message_id);
    assert!(again.duplicate);
    assert_eq!(again.accepted_at, first.accepted_at);
}

#[test]
fn same_key_different_body_mode_target_or_attachment_conflicts() {
    let f = fx();
    send(&f, "k", "one");
    let t = &f.a.tok;
    assert_eq!(
        code(
            f.store
                .send_message(t, SendRequest::new(&f.b.id, "two", "k"))
        ),
        ErrorCode::IdempotencyConflict
    );
    let mut steer = SendRequest::new(&f.b.id, "one", "k");
    steer.mode = DeliveryMode::Steer;
    assert_eq!(
        code(f.store.send_message(t, steer)),
        ErrorCode::IdempotencyConflict
    );
    assert_eq!(
        code(
            f.store
                .send_message(t, SendRequest::new(&f.manual.id, "one", "k"))
        ),
        ErrorCode::IdempotencyConflict
    );
    let mut att = SendRequest::new(&f.b.id, "one", "k");
    att.attachments = vec![upload(&f, &f.a, b"x")];
    assert_eq!(
        code(f.store.send_message(t, att)),
        ErrorCode::IdempotencyConflict
    );
}

#[test]
fn idempotency_keys_are_per_sender() {
    let f = fx();
    let x = send(&f, "k", "one");
    let y = f
        .store
        .send_message(&f.b.tok, SendRequest::new(&f.a.id, "one", "k"))
        .unwrap();
    assert_ne!(x.message_id, y.message_id);
}

#[test]
fn unknown_target_or_token_is_refused() {
    let f = fx();
    let ghost = SessionId::generate();
    assert_eq!(
        code(
            f.store
                .send_message(&f.a.tok, SendRequest::new(&ghost, "x", "k"))
        ),
        ErrorCode::UnavailableOrForbidden
    );
    assert_eq!(
        code(
            f.store
                .send_message("fls_nope", SendRequest::new(&f.b.id, "x", "k"))
        ),
        ErrorCode::Unauthenticated
    );
}

#[test]
fn status_is_hidden_from_third_parties() {
    let f = fx();
    let id = send(&f, "k", "x").message_id;
    assert_eq!(
        code(f.store.message_status(&f.manual.tok, &id)),
        ErrorCode::UnavailableOrForbidden
    );
    assert!(f.store.message_status(&f.b.tok, &id).is_ok());
}

#[test]
fn oversized_attachment_is_rejected_and_leaves_nothing() {
    let f = fx_with(|c| c.max_attachment_bytes = 4);
    assert_eq!(
        code(
            f.store
                .upload_attachment(&f.a.tok, "f", "text/plain", &[0; 5])
        ),
        ErrorCode::PayloadTooLarge
    );
    assert_eq!(attachment_files(&f), 0);
    assert!(
        f.store
            .claim_next(&f.b.tok, Some(Activity::Idle))
            .unwrap()
            .is_none()
    );
}

#[test]
fn task_attachments_live_until_execution_ends_not_until_delivered() {
    let f = fx();
    let up = f
        .store
        .upload_attachment(&f.a.tok, "p.txt", "text/plain", b"payload")
        .unwrap();
    let mut req = SendRequest::new(&f.b.id, "x", "k");
    req.attachments = vec![up.reference.id.clone()];
    f.store.send_message(&f.a.tok, req).unwrap();
    let c = claim(&f);
    let att = &c.message.attachments;
    assert_eq!(
        (att.len(), att[0].size, att[0].name.as_str()),
        (1, 7, "p.txt")
    );
    let path = f.store.attachment_path(&att[0].sha256);
    assert_eq!(std::fs::read(&path).unwrap(), b"payload");
    let d = f.store.download_attachment(&f.b.tok, &att[0].id).unwrap();
    assert_eq!(d.path, path);
    f.store.begin_dispatch(&f.b.tok, &c.attempt).unwrap();
    delivered(&f, &c.attempt).unwrap();
    assert!(path.exists(), "delivery alone does not delete the files");
    exec(&f, &c.attempt, ExecutionState::Running).unwrap();
    assert!(path.exists());
    exec(&f, &c.attempt, ExecutionState::Succeeded).unwrap();
    assert!(!path.exists());
    assert_eq!(
        code(f.store.download_attachment(&f.b.tok, &att[0].id)),
        ErrorCode::Expired
    );
}

#[test]
fn shared_attachment_file_survives_until_last_reference() {
    let f = fx();
    let (u1, u2) = (upload(&f, &f.a, b"same"), upload(&f, &f.a, b"same"));
    let mut r1 = SendRequest::new(&f.b.id, "1", "k1");
    r1.attachments = vec![u1];
    let mut r2 = SendRequest::new(&f.manual.id, "2", "k2");
    r2.attachments = vec![u2.clone()];
    f.store.send_message(&f.a.tok, r1).unwrap();
    let m2 = f.store.send_message(&f.a.tok, r2).unwrap().message_id;
    let path = f
        .store
        .download_attachment(&f.manual.tok, &u2)
        .unwrap()
        .path;
    f.store.ack_message(&f.manual.tok, &m2).unwrap();
    assert!(path.exists(), "still referenced by the first message");
    f.clock.advance_ms(7 * DAY);
    f.store.purge_expired().unwrap();
    assert!(!path.exists());
}

#[test]
fn claim_takes_first_by_sequence_and_blocks_queue_mode() {
    let f = fx();
    let m1 = send(&f, "k1", "first").message_id;
    let m2 = send(&f, "k2", "second").message_id;
    let c = claim(&f);
    assert_eq!(c.message.id, m1);
    assert_eq!(c.message.attempt, 1);
    assert_eq!(c.message.body.as_deref(), Some("first"));
    assert_eq!(c.message.from, f.a.id);
    assert!(c.attempt.verifier.starts_with("flv_") && c.attempt.verifier.len() == 47);
    assert!(
        f.store
            .claim_next(&f.b.tok, Some(Activity::Idle))
            .unwrap()
            .is_none(),
        "queue mode waits for the active task"
    );
    assert_eq!(status(&f, &m2).message.delivery, DeliveryState::Pending);
}

#[test]
fn claim_follows_the_activity_rules() {
    let f = fx();
    let q = send(&f, "q", "queue").message_id;
    for a in [
        Activity::Busy,
        Activity::AwaitingApproval,
        Activity::Paused,
        Activity::Unknown,
    ] {
        assert!(
            f.store.claim_next(&f.b.tok, Some(a)).unwrap().is_none(),
            "{a}"
        );
    }
    let mut s = SendRequest::new(&f.b.id, "steer", "s");
    s.mode = DeliveryMode::Steer;
    let sid = f.store.send_message(&f.a.tok, s).unwrap().message_id;
    for a in [
        Activity::AwaitingApproval,
        Activity::Paused,
        Activity::Unknown,
    ] {
        assert!(
            f.store.claim_next(&f.b.tok, Some(a)).unwrap().is_none(),
            "steer must wait while {a}"
        );
    }
    assert_eq!(
        f.store
            .claim_next(&f.b.tok, Some(Activity::Busy))
            .unwrap()
            .unwrap()
            .message
            .id,
        sid
    );
    assert_eq!(status(&f, &q).message.delivery, DeliveryState::Pending);
    assert_eq!(
        f.store.session(&f.b.tok).unwrap().activity,
        Activity::Busy,
        "claim updates the activity"
    );
}

#[test]
fn steer_needs_a_target_that_can_steer() {
    let f = fx();
    let mut s = SendRequest::new(&f.manual.id, "x", "k");
    s.mode = DeliveryMode::Steer;
    assert_eq!(
        code(f.store.send_message(&f.a.tok, s)),
        ErrorCode::UnsupportedCapability
    );
}

#[test]
fn claim_requires_current_generation_and_live_lease_and_automatic() {
    let f = fx();
    send(&f, "k", "x");
    assert_eq!(
        code(f.store.claim_next(&f.manual.tok, Some(Activity::Idle))),
        ErrorCode::UnsupportedCapability
    );
    f.clock.advance_ms(61_000);
    assert_eq!(
        code(f.store.claim_next(&f.b.tok, Some(Activity::Idle))),
        ErrorCode::StaleGeneration
    );
    f.store.heartbeat(&f.b.tok, "b", Activity::Idle).unwrap();
    assert!(f.store.claim_next(&f.b.tok, None).unwrap().is_some());
}

#[test]
fn release_returns_to_pending_and_old_attempt_is_stale() {
    let f = fx();
    let id = send(&f, "k", "x").message_id;
    let c1 = claim(&f).attempt;
    assert!(
        !f.store
            .release_claim(&f.b.tok, &c1, "busy")
            .unwrap()
            .repeated
    );
    assert!(
        f.store
            .release_claim(&f.b.tok, &c1, "busy")
            .unwrap()
            .repeated,
        "repeat returns the same result"
    );
    let c2 = claim(&f);
    assert_eq!(c2.message.attempt, 2);
    assert_eq!(
        code(f.store.release_claim(&f.b.tok, &c1, "x")),
        ErrorCode::StaleClaim
    );
    assert_eq!(
        code(f.store.begin_dispatch(&f.b.tok, &c1)),
        ErrorCode::StaleClaim
    );
    assert_eq!(
        status(&f, &id).message.delivery,
        DeliveryState::Claimed,
        "stale attempt did not touch the new one"
    );
}

#[test]
fn a_released_attempt_cannot_dispatch_or_report_before_it_is_reclaimed() {
    let f = fx();
    send(&f, "k", "x");
    let a = claim(&f).attempt;
    f.store.release_claim(&f.b.tok, &a, "busy").unwrap();
    assert_eq!(
        code(f.store.begin_dispatch(&f.b.tok, &a)),
        ErrorCode::StaleClaim
    );
    assert_eq!(code(delivered(&f, &a)), ErrorCode::StaleClaim);
    assert_eq!(
        code(exec(&f, &a, ExecutionState::Running)),
        ErrorCode::StaleClaim
    );
}

#[test]
fn begin_dispatch_is_idempotent_and_needs_claimed() {
    let f = fx();
    send(&f, "k", "x");
    let a = claim(&f).attempt;
    let t = f.store.begin_dispatch(&f.b.tok, &a).unwrap();
    assert!(!t.repeated);
    assert_eq!(t.dispatch_deadline, Some(T0 + 120_000));
    assert!(f.store.begin_dispatch(&f.b.tok, &a).unwrap().repeated);
    assert_eq!(
        code(f.store.release_claim(&f.b.tok, &a, "x")),
        ErrorCode::InvalidState
    );
}

#[test]
fn begin_dispatch_after_generation_change_is_stale() {
    let f = fx();
    send(&f, "k", "x");
    let a = claim(&f).attempt;
    f.clock.advance_ms(61_000);
    let r2 = reg(&f.store, &f.inst, "b", &ALL).unwrap();
    assert_eq!(
        code(f.store.begin_dispatch(&f.b.tok, &a)),
        ErrorCode::StaleGeneration
    );
    assert_eq!(
        code(f.store.begin_dispatch(&r2.token, &a)),
        ErrorCode::StaleClaim
    );
}

#[test]
fn delivered_deletes_body_keeps_state_and_repeat_is_same() {
    let f = fx();
    let (id, a) = dispatching(&f, "k");
    let e = ev();
    let r = f
        .store
        .report(
            &f.b.tok,
            &a,
            &e,
            ReportKind::Delivered {
                turn: TurnKind::Exclusive,
            },
        )
        .unwrap();
    assert_eq!(
        (r.delivery, r.execution, r.repeated),
        (
            DeliveryState::Delivered,
            Some(ExecutionState::Unobserved),
            false
        )
    );
    let again = f
        .store
        .report(
            &f.b.tok,
            &a,
            &e,
            ReportKind::Delivered {
                turn: TurnKind::Exclusive,
            },
        )
        .unwrap();
    assert!(again.repeated);
    assert!(
        delivered(&f, &a).unwrap().repeated,
        "another event on an applied transition is a no-op"
    );
    assert_eq!(status(&f, &id).message.delivery, DeliveryState::Delivered);
    assert_eq!(body_of(&f, &id), None);
}

#[test]
fn a_repeated_event_returns_the_original_answer_even_after_later_events() {
    let f = fx();
    let (_, a) = dispatching(&f, "k");
    let e = ev();
    let first = f
        .store
        .report(
            &f.b.tok,
            &a,
            &e,
            ReportKind::Execution {
                state: ExecutionState::Running,
            },
        )
        .unwrap();
    exec(&f, &a, ExecutionState::Succeeded).unwrap();
    let replay = f
        .store
        .report(
            &f.b.tok,
            &a,
            &e,
            ReportKind::Execution {
                state: ExecutionState::Running,
            },
        )
        .unwrap();
    assert_eq!(
        replay,
        Report {
            repeated: true,
            ..first
        }
    );
    assert_eq!(
        replay.execution,
        Some(ExecutionState::Running),
        "not the later Succeeded"
    );
}

#[test]
fn delivered_requires_dispatching() {
    let f = fx();
    send(&f, "k", "x");
    let a = claim(&f).attempt;
    assert_eq!(code(delivered(&f, &a)), ErrorCode::InvalidState);
}

#[test]
fn transient_rejection_requeues_and_permanent_is_terminal() {
    let f = fx();
    let (id, a) = dispatching(&f, "k1");
    rep(
        &f,
        &a,
        ReportKind::Rejected {
            transient: true,
            reason: "busy".into(),
        },
    )
    .unwrap();
    let m = status(&f, &id).message;
    assert_eq!(
        (m.delivery, m.reason.as_deref()),
        (DeliveryState::Pending, Some("busy"))
    );
    let b = claim(&f);
    assert_eq!(b.message.attempt, 2);
    f.store.begin_dispatch(&f.b.tok, &b.attempt).unwrap();
    rep(
        &f,
        &b.attempt,
        ReportKind::Rejected {
            transient: false,
            reason: "no such harness".into(),
        },
    )
    .unwrap();
    assert_eq!(status(&f, &id).message.delivery, DeliveryState::Rejected);
    assert!(
        f.store
            .claim_next(&f.b.tok, Some(Activity::Idle))
            .unwrap()
            .is_none()
    );
    assert_eq!(code(delivered(&f, &b.attempt)), ErrorCode::InvalidState);
}

#[test]
fn the_fifth_transient_rejection_rejects_the_message() {
    let f = fx();
    let id = send(&f, "k", "x").message_id;
    for round in 1..=5 {
        let c = claim(&f);
        f.store.begin_dispatch(&f.b.tok, &c.attempt).unwrap();
        let r = rep(
            &f,
            &c.attempt,
            ReportKind::Rejected {
                transient: true,
                reason: "busy".into(),
            },
        )
        .unwrap();
        let want = if round < 5 {
            DeliveryState::Pending
        } else {
            DeliveryState::Rejected
        };
        assert_eq!(r.delivery, want, "round {round}");
    }
    let m = status(&f, &id).message;
    assert_eq!(
        (m.delivery, m.reason.as_deref()),
        (DeliveryState::Rejected, Some("too_many_attempts"))
    );
}

#[test]
fn unknown_is_never_requeued_but_late_evidence_delivers() {
    let f = fx();
    let (id, a) = dispatching(&f, "k");
    rep(&f, &a, ReportKind::Unknown).unwrap();
    assert!(rep(&f, &a, ReportKind::Unknown).unwrap().repeated);
    f.clock.advance_ms(DAY);
    f.store.heartbeat(&f.b.tok, "b", Activity::Idle).unwrap();
    assert!(
        f.store
            .claim_next(&f.b.tok, Some(Activity::Idle))
            .unwrap()
            .is_none()
    );
    assert_eq!(status(&f, &id).message.delivery, DeliveryState::Unknown);
    delivered(&f, &a).unwrap();
    assert_eq!(status(&f, &id).message.delivery, DeliveryState::Delivered);
}

#[test]
fn claim_lease_timeout_requeues_and_dispatch_timeout_becomes_unknown() {
    let f = fx();
    let id = send(&f, "k", "x").message_id;
    let a = claim(&f).attempt;
    f.clock.advance_ms(60_000);
    let m = status(&f, &id).message;
    assert_eq!(
        (m.delivery, m.reason.as_deref()),
        (DeliveryState::Pending, Some("claim_expired"))
    );
    f.store.heartbeat(&f.b.tok, "b", Activity::Idle).unwrap();
    assert_eq!(
        code(f.store.begin_dispatch(&f.b.tok, &a)),
        ErrorCode::StaleClaim
    );
    let a2 = claim(&f).attempt;
    f.store.begin_dispatch(&f.b.tok, &a2).unwrap();
    f.clock.advance_ms(120_000);
    let m = status(&f, &id).message;
    assert_eq!(
        (m.delivery, m.reason.as_deref()),
        (DeliveryState::Unknown, Some("dispatch_timeout"))
    );
}

#[test]
fn heartbeat_renews_the_claim_lease() {
    let f = fx();
    let id = send(&f, "k", "x").message_id;
    claim(&f);
    for _ in 0..4 {
        f.clock.advance_ms(20_000);
        let h = f.store.heartbeat(&f.b.tok, "b", Activity::Busy).unwrap();
        assert_eq!(
            (h.lease_expires_at, h.heartbeat_ms),
            (f.clock.now_ms() + 30_000, 10_000)
        );
    }
    assert_eq!(
        status(&f, &id).message.delivery,
        DeliveryState::Claimed,
        "80 s later, still claimed"
    );
    f.clock.advance_ms(30_000);
    assert_eq!(status(&f, &id).message.delivery, DeliveryState::Pending);
}

#[test]
fn execution_is_separate_and_terminal_states_stick() {
    let f = fx();
    let (id, a) = dispatching(&f, "k");
    assert_eq!(
        status(&f, &id).message.execution,
        ExecutionState::Unobserved
    );
    let r = exec(&f, &a, ExecutionState::Running).unwrap();
    assert_eq!(
        r.delivery,
        DeliveryState::Delivered,
        "execution is evidence of admission"
    );
    exec(&f, &a, ExecutionState::AwaitingApproval).unwrap();
    exec(&f, &a, ExecutionState::Running).unwrap();
    exec(&f, &a, ExecutionState::Succeeded).unwrap();
    exec(&f, &a, ExecutionState::Succeeded).unwrap();
    assert_eq!(
        code(exec(&f, &a, ExecutionState::Failed)),
        ErrorCode::InvalidState
    );
    assert_eq!(
        code(exec(&f, &a, ExecutionState::Unobserved)),
        ErrorCode::InvalidRequest
    );
    let m = status(&f, &id).message;
    assert_eq!(
        (m.delivery, m.execution),
        (DeliveryState::Delivered, ExecutionState::Succeeded)
    );
}

#[test]
fn execution_needs_dispatch_and_the_current_attempt() {
    let f = fx();
    send(&f, "k", "x");
    let a = claim(&f).attempt;
    assert_eq!(
        code(exec(&f, &a, ExecutionState::Running)),
        ErrorCode::InvalidState
    );
    let forged_id = Attempt {
        id: "nope".into(),
        ..a.clone()
    };
    assert_eq!(
        code(exec(&f, &forged_id, ExecutionState::Running)),
        ErrorCode::StaleClaim
    );
    let forged_verifier = Attempt {
        verifier: "flv_wrong".into(),
        ..a.clone()
    };
    assert_eq!(
        code(exec(&f, &forged_verifier, ExecutionState::Running)),
        ErrorCode::StaleClaim
    );
}

fn reply(f: &Fx, to: &MessageId, key: &str, body: &str) -> Result<Accepted> {
    f.store
        .reply_message(&f.b.tok, ReplyRequest::answer(to, body, key))
}

#[test]
fn single_linked_reply_with_idempotent_replay() {
    let f = fx();
    let (id, _) = dispatching(&f, "k");
    let r = reply(&f, &id, "r1", "done").unwrap();
    assert_eq!(
        reply(&f, &id, "r1", "done").unwrap().message_id,
        r.message_id
    );
    assert_eq!(
        code(reply(&f, &id, "r1", "other")),
        ErrorCode::IdempotencyConflict
    );
    assert_eq!(
        code(reply(&f, &id, "r2", "second")),
        ErrorCode::AlreadyReplied
    );
    let st = status(&f, &id);
    assert_eq!(st.reply.as_ref().unwrap().id, r.message_id);
    let rv = st.reply.unwrap();
    assert_eq!(
        (rv.to, rv.body.as_deref(), rv.captured),
        (f.a.id.clone(), Some("done"), false)
    );
    assert_eq!(
        st.message.delivery,
        DeliveryState::Delivered,
        "a reply promotes the task to delivered"
    );
}

#[test]
fn reply_text_is_hidden_from_the_replier_and_from_third_parties() {
    let f = fx();
    let (id, _) = dispatching(&f, "k");
    reply(&f, &id, "r", "secret answer").unwrap();
    assert_eq!(
        f.store
            .message_status(&f.b.tok, &id)
            .unwrap()
            .reply
            .unwrap()
            .body,
        None
    );
    assert_eq!(
        code(f.store.message_status(&f.manual.tok, &id)),
        ErrorCode::UnavailableOrForbidden
    );
}

#[test]
fn reply_rules() {
    let f = fx();
    let id = send(&f, "k", "x").message_id;
    assert_eq!(
        code(reply(&f, &id, "r", "early")),
        ErrorCode::InvalidState,
        "not yet delivered"
    );
    let c = claim(&f).attempt;
    f.store.begin_dispatch(&f.b.tok, &c).unwrap();
    assert_eq!(
        code(
            f.store
                .reply_message(&f.a.tok, ReplyRequest::answer(&id, "x", "r"))
        ),
        ErrorCode::UnavailableOrForbidden
    );
    assert!(reply(&f, &id, "r", "ok").is_ok());
}

#[test]
fn a_declined_reply_carries_its_reason_and_needs_one() {
    let f = fx();
    let (id, _) = dispatching(&f, "k");
    assert_eq!(
        code(f.store.reply_message(
            &f.b.tok,
            ReplyRequest {
                reason: None,
                ..ReplyRequest::decline(&id, "x", "d")
            }
        )),
        ErrorCode::InvalidRequest
    );
    assert_eq!(
        code(
            f.store
                .reply_message(&f.b.tok, ReplyRequest::decline(&id, "", "d"))
        ),
        ErrorCode::InvalidRequest
    );
    let answer_with_reason = ReplyRequest {
        reason: Some("why".into()),
        ..ReplyRequest::answer(&id, "t", "d")
    };
    assert_eq!(
        code(f.store.reply_message(&f.b.tok, answer_with_reason)),
        ErrorCode::InvalidRequest
    );
    f.store
        .reply_message(&f.b.tok, ReplyRequest::decline(&id, "out of scope", "d"))
        .unwrap();
    let rv = status(&f, &id).reply.unwrap();
    assert_eq!(
        (rv.reply_status, rv.reason.as_deref()),
        (Some(ReplyStatus::Declined), Some("out of scope"))
    );
}

#[test]
fn releasing_the_claim_of_a_declined_reply_keeps_its_decline_reason() {
    let f = fx();
    let (id, _) = dispatching(&f, "k");
    f.store
        .reply_message(&f.b.tok, ReplyRequest::decline(&id, "NOT-MY-JOB", "d"))
        .unwrap();
    let c = f
        .store
        .claim_next(&f.a.tok, Some(Activity::Idle))
        .unwrap()
        .unwrap();
    f.store.release_claim(&f.a.tok, &c.attempt, "busy").unwrap();
    let rv = status(&f, &id).reply.unwrap();
    assert_eq!(
        (rv.reply_status, rv.reason.as_deref()),
        (Some(ReplyStatus::Declined), Some("NOT-MY-JOB"))
    );
}

#[test]
fn reply_has_its_own_expiry_and_ack_by_origin_deletes_body() {
    let f = fx();
    let (id, _) = dispatching(&f, "k");
    f.clock.advance_ms(6 * DAY);
    let r = reply(&f, &id, "r", "late").unwrap();
    assert_eq!(r.expires_at, T0 + 13 * DAY);
    let inbox = f.store.receive_messages(&f.a.tok, 10).unwrap();
    assert_eq!(inbox.len(), 1);
    assert_eq!(inbox[0].body.as_deref(), Some("late"));
    assert_eq!(
        f.store.ack_message(&f.a.tok, &r.message_id).unwrap(),
        DeliveryState::Delivered
    );
    assert_eq!(
        f.store.ack_message(&f.a.tok, &r.message_id).unwrap(),
        DeliveryState::Delivered
    );
    assert!(f.store.receive_messages(&f.a.tok, 10).unwrap().is_empty());
    let st = status(&f, &id);
    assert!(st.reply.unwrap().body.is_none() && st.reply_picked_up);
}

#[test]
fn reply_attachments_are_deleted_at_pickup() {
    let f = fx();
    let (id, _) = dispatching(&f, "k");
    let u = upload(&f, &f.b, b"result");
    let mut r = ReplyRequest::answer(&id, "see file", "r");
    r.attachments = vec![u.clone()];
    let acc = f.store.reply_message(&f.b.tok, r).unwrap();
    let path = f.store.download_attachment(&f.a.tok, &u).unwrap().path;
    assert!(path.exists());
    f.store.ack_message(&f.a.tok, &acc.message_id).unwrap();
    assert!(!path.exists());
    assert_eq!(
        code(f.store.download_attachment(&f.a.tok, &u)),
        ErrorCode::Expired
    );
}

#[test]
fn delegation_depth_is_capped_at_five() {
    let f = fx();
    let ids: Vec<P> = (0..6)
        .map(|i| peer(&f.store, &f.inst, &format!("chain{i}"), &[]))
        .collect();
    let mut parent: Option<MessageId> = None;
    for hop in 0..5 {
        let mut req = SendRequest::new(&ids[hop + 1].id, "go", "k");
        req.parent = parent.clone();
        let acc = f.store.send_message(&ids[hop].tok, req).unwrap();
        assert_eq!(acc.depth, hop as i64 + 1);
        f.store
            .ack_message(&ids[hop + 1].tok, &acc.message_id)
            .unwrap();
        parent = Some(acc.message_id);
    }
    let mut sixth = SendRequest::new(&ids[0].id, "go", "k");
    sixth.parent = parent.clone();
    assert_eq!(
        code(f.store.send_message(&ids[5].tok, sixth)),
        ErrorCode::DelegationTooDeep
    );
    let mut bad = SendRequest::new(&ids[1].id, "go", "kx");
    bad.parent = parent;
    assert_eq!(
        code(f.store.send_message(&ids[0].tok, bad)),
        ErrorCode::UnavailableOrForbidden,
        "sender is not the parent's recipient"
    );
}

#[test]
fn a_reply_is_not_a_hop() {
    let f = fx();
    let (t1, _) = dispatching(&f, "k");
    let r = reply(&f, &t1, "r", "done").unwrap();
    let mut next = SendRequest::new(&f.b.id, "again", "k2");
    next.parent = Some(r.message_id);
    assert_eq!(
        f.store.send_message(&f.a.tok, next).unwrap().depth,
        2,
        "task 1, reply (same depth), task 2"
    );
}

#[test]
fn manual_mailbox_receive_then_ack_deletes_body() {
    let f = fx();
    let r = f
        .store
        .send_message(&f.a.tok, SendRequest::new(&f.manual.id, "note", "k"))
        .unwrap();
    assert_eq!(
        (r.activation, r.wait_reason),
        (
            crate::domain::Activation::Manual,
            Some(crate::domain::WaitReason::ManualPickup)
        )
    );
    let inbox = f.store.receive_messages(&f.manual.tok, 10).unwrap();
    assert_eq!(inbox[0].body.as_deref(), Some("note"));
    assert_eq!(
        code(f.store.ack_message(&f.a.tok, &r.message_id)),
        ErrorCode::UnavailableOrForbidden
    );
    assert_eq!(
        f.store.ack_message(&f.manual.tok, &r.message_id).unwrap(),
        DeliveryState::Delivered
    );
    assert_eq!(body_of(&f, &r.message_id), None);
    assert_eq!(
        status(&f, &r.message_id).message.delivery,
        DeliveryState::Delivered
    );
}

#[test]
fn adapter_session_tasks_are_not_in_the_mailbox_or_ackable() {
    let f = fx();
    let id = send(&f, "k", "x").message_id;
    assert!(f.store.receive_messages(&f.b.tok, 10).unwrap().is_empty());
    assert_eq!(
        code(f.store.ack_message(&f.b.tok, &id)),
        ErrorCode::UnavailableOrForbidden
    );
    assert_eq!(
        code(f.store.receive_messages(&f.b.tok, 0)),
        ErrorCode::InvalidRequest
    );
    assert_eq!(
        code(f.store.receive_messages(&f.b.tok, 51)),
        ErrorCode::InvalidRequest
    );
}

#[test]
fn a_claimed_reply_cannot_be_acknowledged() {
    let f = fx();
    let (id, _) = dispatching(&f, "k");
    let r = reply(&f, &id, "r", "done").unwrap();
    f.store
        .claim_next(&f.a.tok, Some(Activity::Idle))
        .unwrap()
        .unwrap();
    assert_eq!(
        code(f.store.ack_message(&f.a.tok, &r.message_id)),
        ErrorCode::InvalidState
    );
    assert!(
        f.store.receive_messages(&f.a.tok, 10).unwrap().is_empty(),
        "claimed messages are not listed"
    );
}

#[test]
fn expiry_before_at_and_after_the_boundary() {
    let f = fx();
    let id = send(&f, "k", "x").message_id;
    f.clock.set(T0 + 7 * DAY - 1);
    assert_eq!(status(&f, &id).message.delivery, DeliveryState::Pending);
    f.clock.set(T0 + 7 * DAY);
    let m = status(&f, &id).message;
    assert_eq!(m.delivery, DeliveryState::Expired);
    assert_eq!(body_of(&f, &id), None);
    f.store.heartbeat(&f.b.tok, "b", Activity::Idle).unwrap();
    assert!(
        f.store
            .claim_next(&f.b.tok, Some(Activity::Idle))
            .unwrap()
            .is_none()
    );
    f.clock.set(T0 + 7 * DAY + 1);
    assert_eq!(status(&f, &id).message.delivery, DeliveryState::Expired);
}

#[test]
fn claim_at_the_boundary_does_not_get_the_message() {
    let f = fx();
    send(&f, "k", "x");
    f.clock.set(T0 + 7 * DAY - 1);
    f.store.heartbeat(&f.b.tok, "b", Activity::Idle).unwrap();
    f.clock.set(T0 + 7 * DAY);
    f.store.heartbeat(&f.b.tok, "b", Activity::Idle).unwrap();
    assert!(
        f.store
            .claim_next(&f.b.tok, Some(Activity::Idle))
            .unwrap()
            .is_none()
    );
}

#[test]
fn dispatch_after_expiry_is_refused_but_dispatched_state_survives_body_expiry() {
    let long = |c: &mut Config| {
        c.lease = Duration::from_secs(30 * 24 * 3600);
        c.dispatch_timeout = Duration::from_secs(30 * 24 * 3600);
    };
    let f = fx_with(long);
    let (id, a) = dispatching(&f, "k");
    f.clock.set(T0 + 7 * DAY);
    let m = status(&f, &id).message;
    assert_eq!(
        m.delivery,
        DeliveryState::Dispatching,
        "state kept, not requeued"
    );
    assert_eq!(body_of(&f, &id), None, "text removed");
    delivered(&f, &a).unwrap();

    let id2 = send(&f, "k2", "y").message_id;
    let a2 = claim(&f).attempt;
    f.clock.set(T0 + 14 * DAY + 1);
    assert_eq!(
        code(f.store.begin_dispatch(&f.b.tok, &a2)),
        ErrorCode::Expired
    );
    assert_eq!(status(&f, &id2).message.delivery, DeliveryState::Expired);
}

#[test]
fn attachments_of_a_delivered_task_still_go_at_seven_days() {
    let f = fx_with(|c| c.lease = Duration::from_secs(30 * 24 * 3600));
    let u = upload(&f, &f.a, b"keep");
    let mut req = SendRequest::new(&f.b.id, "x", "k");
    req.attachments = vec![u.clone()];
    f.store.send_message(&f.a.tok, req).unwrap();
    let c = claim(&f);
    f.store.begin_dispatch(&f.b.tok, &c.attempt).unwrap();
    delivered(&f, &c.attempt).unwrap();
    let path = f.store.download_attachment(&f.b.tok, &u).unwrap().path;
    f.clock.set(T0 + 7 * DAY - 1);
    f.store.purge_expired().unwrap();
    assert!(path.exists());
    f.clock.set(T0 + 7 * DAY);
    f.store.purge_expired().unwrap();
    assert!(!path.exists());
    assert_eq!(
        code(f.store.download_attachment(&f.b.tok, &u)),
        ErrorCode::Expired
    );
}

#[test]
fn register_never_displaces_a_live_lease_and_bumps_the_generation() {
    let f = fx();
    let e = reg(&f.store, &f.inst, "b", &ALL).unwrap_err();
    assert_eq!(
        (e.code, e.retry_after_ms),
        (ErrorCode::SessionLeaseHeld, Some(30_000))
    );
    f.clock.advance_ms(10_000);
    assert_eq!(
        reg(&f.store, &f.inst, "b", &ALL)
            .unwrap_err()
            .retry_after_ms,
        Some(20_000)
    );
    f.clock.advance_ms(50_000);
    let r = reg(&f.store, &f.inst, "b", &ALL).unwrap();
    assert_eq!(
        (r.session.id.clone(), r.session.generation),
        (f.b.id.clone(), 2)
    );
    assert_eq!(
        code(f.store.heartbeat(&f.b.tok, "b", Activity::Idle)),
        ErrorCode::StaleGeneration,
        "old owner is out"
    );
    assert_eq!(
        code(f.store.claim_next(&f.b.tok, Some(Activity::Idle))),
        ErrorCode::StaleGeneration
    );
    assert!(f.store.claim_next(&r.token, Some(Activity::Idle)).is_ok());
}

#[test]
fn rebind_marks_dispatching_unknown_and_keeps_pending_work() {
    let f = fx();
    let m1 = send(&f, "k1", "a").message_id;
    let a1 = claim(&f).attempt;
    f.store.begin_dispatch(&f.b.tok, &a1).unwrap();
    let m2 = send(&f, "k2", "b").message_id;
    f.clock.advance_ms(60_000);
    reg(&f.store, &f.inst, "b", &ALL).unwrap();
    let m = status(&f, &m1).message;
    assert_eq!(
        (m.delivery, m.reason.as_deref()),
        (DeliveryState::Unknown, Some("session_rebound"))
    );
    assert_eq!(
        status(&f, &m2).message.delivery,
        DeliveryState::Pending,
        "pending work stays with the session"
    );
}

#[test]
fn close_session_ends_lease_and_blocks_claims() {
    let f = fx();
    send(&f, "k", "x");
    f.store.close_session(&f.b.tok).unwrap();
    assert_eq!(
        code(f.store.claim_next(&f.b.tok, Some(Activity::Idle))),
        ErrorCode::StaleGeneration
    );
    assert_eq!(
        code(f.store.close_session(&f.b.tok)),
        ErrorCode::StaleGeneration
    );
    assert_eq!(
        reg(&f.store, &f.inst, "b", &ALL)
            .unwrap()
            .session
            .generation,
        2
    );
}

#[test]
fn audit_records_metadata_without_body() {
    let f = fx();
    let (id, a) = dispatching(&f, "k");
    delivered(&f, &a).unwrap();
    let n: i64 = db(&f)
        .query_row(
            "SELECT count(*) FROM audit_events WHERE message_id = ?",
            [&id],
            |r| r.get(0),
        )
        .unwrap();
    assert!(n >= 4, "accept, claim, begin_dispatch, report_delivered");
}

#[test]
fn failed_operation_writes_no_audit_event() {
    let f = fx();
    let conn = db(&f);
    let count = || -> i64 {
        conn.query_row("SELECT count(*) FROM audit_events", [], |r| r.get(0))
            .unwrap()
    };
    let before = count();
    let _ = f
        .store
        .send_message(&f.a.tok, SendRequest::new(&SessionId::generate(), "x", "k"));
    assert_eq!(count(), before);
}

/// Plan lines of `sql` (parameters left NULL): the hot statements must never scan `messages`.
fn plan(f: &Fx, sql: &str) -> Vec<String> {
    let conn = f.store.conn.lock().unwrap();
    let mut st = conn.prepare(&format!("EXPLAIN QUERY PLAN {sql}")).unwrap();
    let nulls = vec![rusqlite::types::Null; st.parameter_count()];
    st.query_map(rusqlite::params_from_iter(nulls), |r| r.get::<_, String>(3))
        .unwrap()
        .collect::<std::result::Result<_, _>>()
        .unwrap()
}

#[test]
fn hot_statements_use_indexes_instead_of_scanning_messages() {
    let f = fx();
    let statements = [
        ("expire", SQL_EXPIRE_BODIES),
        ("release claims", SQL_RELEASE_CLAIMS),
        ("time out dispatches", SQL_TIMEOUT_DISPATCHES),
        ("claim_next", delivery::SQL_CLAIM_NEXT),
        ("invalidate attempts", SQL_INVALIDATE_ATTEMPTS),
        ("purge messages", SQL_PURGE_MESSAGES),
        ("purge sessions", SQL_PURGE_SESSIONS),
        ("expire attachments", SQL_EXPIRE_ATTACHMENTS),
        ("expire staged", SQL_EXPIRE_STAGED),
        ("close idle sessions", SQL_CLOSE_IDLE_SESSIONS),
        ("expire stuck executions", SQL_EXPIRE_STUCK_EXECUTIONS),
    ];
    for (name, sql) in statements {
        let lines = plan(&f, sql);
        assert!(
            !lines.iter().any(|l| l.contains("SCAN messages")
                || l.contains("SCAN m ")
                || l.contains("SCAN o")),
            "{name} scans messages: {lines:#?}"
        );
    }
}

fn attachment_files(f: &Fx) -> usize {
    std::fs::read_dir(f._dir.path().join("attachments"))
        .unwrap()
        .count()
}

fn with_attachments(f: &Fx, key: &str, sizes: &[usize]) -> Result<Accepted> {
    let mut req = SendRequest::new(&f.b.id, "x", key);
    req.attachments = sizes
        .iter()
        .enumerate()
        .map(|(i, n)| upload(f, &f.a, &vec![i as u8; *n]))
        .collect();
    f.store.send_message(&f.a.tok, req)
}

fn messages_in_db(f: &Fx) -> i64 {
    db(f)
        .query_row("SELECT count(*) FROM messages", [], |r| r.get(0))
        .unwrap()
}

#[test]
fn body_attachment_count_and_total_limits_reject_without_creating_a_message() {
    let f = fx_with(|c| {
        c.max_body_bytes = 5;
        c.max_attachments = 2;
        c.max_total_attachment_bytes = 10;
    });
    let t = &f.a.tok;
    assert_eq!(
        code(
            f.store
                .send_message(t, SendRequest::new(&f.b.id, "123456", "k0"))
        ),
        ErrorCode::PayloadTooLarge
    );
    let mut three = SendRequest::new(&f.b.id, "x", "k1");
    three.attachments = vec![
        AttachmentId::generate(),
        AttachmentId::generate(),
        AttachmentId::generate(),
    ];
    assert_eq!(
        code(f.store.send_message(t, three)),
        ErrorCode::PayloadTooLarge
    );
    assert_eq!(
        code(with_attachments(&f, "k2", &[6, 6])),
        ErrorCode::PayloadTooLarge
    );
    assert_eq!(messages_in_db(&f), 0);
    // Exactly at every limit is accepted.
    with_attachments(&f, "ok", &[5, 5]).unwrap();
    f.store
        .send_message(t, SendRequest::new(&f.b.id, "12345", "k3"))
        .unwrap();
    // A reply obeys the text limit as well.
    let id = send(&f, "t", "hi").message_id;
    let c = claim(&f);
    f.store.begin_dispatch(&f.b.tok, &c.attempt).unwrap();
    assert_eq!(
        code(reply(&f, &id, "r", "123456")),
        ErrorCode::PayloadTooLarge
    );
}

#[test]
fn default_limits_match_the_decision() {
    let c = Config::new("x");
    assert_eq!(
        (
            c.max_body_bytes,
            c.max_attachments,
            c.max_total_attachment_bytes,
            c.max_attachment_bytes,
            c.max_request_bytes
        ),
        (256 << 10, 10, 100 << 20, 25 << 20, 1 << 20)
    );
    assert_eq!(
        (
            c.quota_pair_per_hour,
            c.quota_session_per_hour,
            c.max_transient_rejections
        ),
        (20, 100, 5)
    );
    assert_eq!(
        (
            c.lease.as_secs(),
            c.heartbeat.as_secs(),
            c.staging_ttl.as_secs()
        ),
        (30, 10, 3600)
    );
}

#[test]
fn garbage_collection_never_deletes_on_a_sqlite_error() {
    let dir = TempDir::new().unwrap();
    std::fs::create_dir(dir.path().join("attachments")).unwrap();
    let file = dir.path().join("attachments").join("abc");
    std::fs::write(&file, b"x").unwrap();
    // No `attachments` table: the lookup fails with an error, which is not "unreferenced".
    let broken = Connection::open_in_memory().unwrap();
    assert!(attachments::collect_garbage(&broken, dir.path(), &["abc".into()]).is_err());
    assert!(file.exists());
    // With the table and no live row, the file is unreferenced and goes.
    let ok = Connection::open_in_memory().unwrap();
    ok.execute_batch("CREATE TABLE attachments (sha256 TEXT, deleted_at INTEGER)")
        .unwrap();
    attachments::collect_garbage(&ok, dir.path(), &["abc".into()]).unwrap();
    assert!(!file.exists());
}

#[test]
fn leftover_temp_files_older_than_process_start_are_removed_on_open() {
    let dir = TempDir::new().unwrap();
    let att = dir.path().join("attachments");
    std::fs::create_dir(&att).unwrap();
    let past = std::time::SystemTime::now() - Duration::from_secs(3600);
    let future = std::time::SystemTime::now() + Duration::from_secs(3600);
    for (name, when) in [(".tmp-old", past), (".tmp-new", future), ("keep-me", past)] {
        let f = std::fs::File::create(att.join(name)).unwrap();
        f.set_modified(when).unwrap();
    }
    let _store = Store::open(Config::new(dir.path()), Arc::new(ManualClock::new(T0))).unwrap();
    assert!(!att.join(".tmp-old").exists());
    assert!(
        att.join(".tmp-new").exists(),
        "newer than the process start"
    );
    assert!(att.join("keep-me").exists(), "only .tmp-* is touched");
}

#[test]
fn request_hash_is_an_hmac_under_the_private_server_secret() {
    use sha2::{Digest, Sha256};
    use std::os::unix::fs::PermissionsExt;
    let f = fx();
    let key_path = f._dir.path().join("fleetly.key");
    assert_eq!(
        std::fs::metadata(&key_path).unwrap().permissions().mode() & 0o777,
        0o600
    );
    let secret = std::fs::read(&key_path).unwrap();
    assert_eq!(secret.len(), 32);
    assert_eq!(secret, f.store.secret, "the key on disk is the one in use");

    // What the store computes for a real request is what it saved.
    let id = send(&f, "k", "short body").message_id;
    let stored: String = f
        .store
        .conn
        .lock()
        .unwrap()
        .query_row(
            "SELECT request_hash FROM messages WHERE id = ?",
            [&id],
            |r| r.get(0),
        )
        .unwrap();
    let parts = ["task", f.b.id.as_str(), "queue", "", "short body"];
    assert_eq!(stored, messages::fingerprint(&secret, &parts));

    // A bare SHA-256 of the same fields (the old scheme) is not what is stored, and
    // another secret gives another hash, so a stored hash confirms nothing without the key.
    let mut bare = Sha256::new();
    for p in parts {
        bare.update((p.len() as u64).to_le_bytes());
        bare.update(p.as_bytes());
    }
    assert_ne!(stored, attachments::hex(&bare.finalize()));
    assert_ne!(stored, messages::fingerprint(&[7; 32], &parts));
}

#[test]
fn tokens_have_the_contract_shape_and_only_their_hash_is_stored() {
    let f = fx();
    let c = claim_after_send(&f);
    for (tok, prefix) in [
        (&f.inst, "flt_"),
        (&f.b.tok, "fls_"),
        (&c.attempt.verifier, "flv_"),
    ] {
        assert!(tok.starts_with(prefix) && tok.len() == 47, "{tok}");
        assert!(
            tok[4..]
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
        );
    }
    let dump: String = {
        let conn = db(&f);
        ["installations", "session_tokens", "messages"]
            .iter()
            .map(|t| {
                let mut st = conn.prepare(&format!("SELECT * FROM {t}")).unwrap();
                let n = st.column_count();
                st.query_map([], |r| {
                    (0..n)
                        .map(|i| {
                            Ok(match r.get_ref(i)? {
                                rusqlite::types::ValueRef::Text(t) => {
                                    String::from_utf8_lossy(t).into_owned()
                                }
                                other => format!("{other:?}"),
                            })
                        })
                        .collect::<rusqlite::Result<Vec<_>>>()
                })
                .unwrap()
                .map(|r| r.unwrap().join("|"))
                .collect::<Vec<_>>()
                .join("\n")
            })
            .collect()
    };
    for secret in [&f.inst, &f.a.tok, &f.b.tok, &c.attempt.verifier] {
        assert!(
            !dump.contains(secret.as_str()),
            "a secret is stored in clear"
        );
    }
    assert!(dump.contains(&hash_token(&f.b.tok)));
}

fn claim_after_send(f: &Fx) -> Claim {
    send(f, "k", "x");
    claim(f)
}

fn all_sessions() -> SessionFilter {
    SessionFilter {
        machine: None,
        harness: None,
        alias: None,
        presence: None,
        capability: None,
        cursor: None,
        limit: 50,
    }
}

#[test]
fn list_sessions_filters_pages_and_hides_closed() {
    let f = fx();
    let (all, next, me) = f.store.list_sessions(&f.a.tok, &all_sessions()).unwrap();
    assert_eq!((all.len(), next, me), (3, None, f.a.id.clone()));
    let only = |filter: SessionFilter| {
        let (s, _, _) = f.store.list_sessions(&f.a.tok, &filter).unwrap();
        s.into_iter().map(|s| s.id).collect::<Vec<_>>()
    };
    assert_eq!(
        only(SessionFilter {
            alias: Some("ALIAS-MAN".into()),
            ..all_sessions()
        }),
        vec![f.manual.id.clone()]
    );
    assert_eq!(
        only(SessionFilter {
            capability: Some(Capability::WakeIdle),
            ..all_sessions()
        })
        .len(),
        2
    );
    let (page, cursor, _) = f
        .store
        .list_sessions(
            &f.a.tok,
            &SessionFilter {
                limit: 2,
                ..all_sessions()
            },
        )
        .unwrap();
    assert_eq!(page.len(), 2);
    let rest = only(SessionFilter {
        cursor: cursor.clone(),
        ..all_sessions()
    });
    assert_eq!(rest.len(), 1);
    assert!(!page.iter().any(|s| s.id == rest[0]));
    f.store.close_session(&f.b.tok).unwrap();
    assert_eq!(only(all_sessions()).len(), 2);
    assert_eq!(
        only(SessionFilter {
            presence: Some(Presence::Offline),
            ..all_sessions()
        }),
        vec![f.b.id.clone()]
    );
    f.clock.advance_ms(31_000);
    assert_eq!(
        only(SessionFilter {
            presence: Some(Presence::Online),
            ..all_sessions()
        })
        .len(),
        0
    );
    assert_eq!(
        code(f.store.list_sessions(
            &f.a.tok,
            &SessionFilter {
                limit: 0,
                ..all_sessions()
            }
        )),
        ErrorCode::InvalidRequest
    );
    assert_eq!(
        code(f.store.list_sessions("fls_nope", &all_sessions())),
        ErrorCode::Unauthenticated
    );
}

#[test]
fn stuck_execution_sweep_uses_its_partial_index() {
    let f = fx();
    let lines = plan(&f, SQL_EXPIRE_STUCK_EXECUTIONS);
    assert!(
        lines.iter().any(|l| l.contains("stuck_by_expiry")),
        "{lines:#?}"
    );
}

fn stored(f: &Fx, id: &MessageId) -> (String, Option<i64>) {
    db(f)
        .query_row(
            "SELECT execution_state, settled_at FROM messages WHERE id = ?",
            [id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap()
}

#[test]
fn late_running_report_on_an_expired_message_answers_what_is_stored() {
    let f = fx();
    let (id, a) = dispatching(&f, "k");
    f.clock.set(T0 + 7 * DAY);
    let r = exec(&f, &a, ExecutionState::Running).unwrap();
    assert_eq!(r.execution, Some(ExecutionState::Unknown));
    let (state, settled) = stored(&f, &id);
    assert_eq!(state, "unknown");
    assert_eq!(settled, Some(T0 + 7 * DAY));
    // A retrying bridge must not push retention out.
    f.clock.set(T0 + 7 * DAY + 3_600_000);
    let r = exec(&f, &a, ExecutionState::Running).unwrap();
    assert_eq!(r.execution, Some(ExecutionState::Unknown));
    assert_eq!(stored(&f, &id), (state, settled));
}

#[test]
fn expired_tasks_are_not_in_flight_for_status() {
    let f = fx();
    let _ = dispatching(&f, "k");
    assert_eq!(f.store.status().unwrap().tasks.get("dispatching"), Some(&1));
    f.clock.set(T0 + 7 * DAY);
    assert!(f.store.status().unwrap().tasks.is_empty());
}

#[test]
fn a_revoked_installation_name_can_be_reused_and_the_old_token_stays_dead() {
    let f = fx();
    let old = f.store.create_installation("laptop").unwrap();
    assert_eq!(
        code(f.store.create_installation("laptop")),
        ErrorCode::InvalidRequest
    );
    f.store.revoke_installation("laptop").unwrap();
    f.store.revoke_installation("laptop").unwrap();
    let new = f.store.create_installation("laptop").unwrap();
    assert_eq!(
        code(reg(&f.store, &old, "x", &ALL)),
        ErrorCode::Unauthenticated
    );
    reg(&f.store, &new, "x", &ALL).unwrap();
    // The rotated name is active again, the old row stays listed as revoked.
    let list = f.store.list_installations().unwrap();
    let laptops: Vec<_> = list.iter().filter(|i| i.name == "laptop").collect();
    assert_eq!(laptops.len(), 2);
    assert_eq!(laptops.iter().filter(|i| i.revoked_at.is_none()).count(), 1);
    // Revoking by name hits the active one only.
    f.store.revoke_installation("laptop").unwrap();
    assert_eq!(
        code(reg(&f.store, &new, "y", &ALL)),
        ErrorCode::Unauthenticated
    );
}

#[test]
fn revoking_an_unknown_installation_names_it() {
    let f = fx();
    let e = f.store.revoke_installation("ghost").unwrap_err();
    assert!(e.message.contains("no installation named ghost"), "{e:?}");
}

#[test]
fn the_wal_is_bounded_and_truncates_while_readers_keep_reading() {
    let f = fx_with(|c| c.quota_pair_per_hour = 1000);
    // Larger than the 100/h session quota too.
    f.clock.set(T0);
    let limit: i64 = f
        .store
        .conn
        .lock()
        .unwrap()
        .query_row("PRAGMA journal_size_limit", [], |r| r.get(0))
        .unwrap();
    assert_eq!(limit, 1 << 20);
    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let readers: Vec<_> = (0..3)
        .map(|_| {
            let (c, stop) = (db(&f), stop.clone());
            std::thread::spawn(move || {
                while !stop.load(Ordering::Relaxed) {
                    c.query_row("SELECT count(*) FROM messages", [], |r| r.get::<_, i64>(0))
                        .unwrap();
                }
            })
        })
        .collect();
    for i in 0..60 {
        send(&f, &format!("w{i}"), &"x".repeat(60_000));
    }
    let wal = f._dir.path().join("fleetly.db-wal");
    let t = std::time::Instant::now();
    loop {
        f.store.checkpoint().unwrap();
        if std::fs::metadata(&wal).unwrap().len() == 0 {
            break;
        }
        assert!(t.elapsed() < Duration::from_secs(10), "WAL never truncated");
    }
    stop.store(true, Ordering::Relaxed);
    for r in readers {
        r.join().unwrap();
    }
}

#[test]
fn claim_walks_only_the_pending_rows_in_order() {
    let f = fx();
    let lines = plan(&f, delivery::SQL_CLAIM_NEXT);
    assert!(
        lines.iter().any(|l| l.contains("pending_by_destination")),
        "{lines:#?}"
    );
    assert!(
        !lines.iter().any(|l| l.contains("messages_by_destination")),
        "{lines:#?}"
    );
}

#[test]
fn send_resolves_a_bare_alias_and_lists_candidates_when_ambiguous() {
    let f = fx();
    let long = |ext: &str, alias: &str| {
        f.store
            .register(
                &f.inst,
                RegisterRequest {
                    harness: "omp".into(),
                    machine: "m1".into(),
                    alias: alias.into(),
                    external_id: ext.into(),
                    capabilities: ALL.iter().map(|c| (*c).into()).collect(),
                },
            )
            .unwrap()
            .session
            .id
    };
    let one = long("x1", "host/codex/codex-a");
    let _two = long("x2", "host/codex/codex-b");
    let _three = long("x3", "other/omp/codex-b");
    let go = |to: &str, key: &str| {
        f.store.send_message(
            &f.a.tok,
            SendRequest::new(&SessionId::from(to.to_owned()), "hi", key),
        )
    };
    go("codex-a", "k1").unwrap();
    go("host/codex/codex-a", "k1b").unwrap();
    let n: i64 = db(&f)
        .query_row(
            "SELECT count(*) FROM messages WHERE to_session = ?",
            [&one],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(n, 2);
    let e = go("codex-b", "k2").unwrap_err();
    assert_eq!(e.code, ErrorCode::InvalidRequest);
    assert!(
        e.message.contains("host/codex/codex-b") && e.message.contains("other/omp/codex-b"),
        "{e:?}"
    );
    assert_eq!(code(go("nobody", "k3")), ErrorCode::UnavailableOrForbidden);
}

#[test]
fn send_to_a_revoked_installations_session_is_refused() {
    let f = fx();
    let other = f.store.create_installation("other").unwrap();
    let d = peer(&f.store, &other, "d", &ALL);
    f.store.revoke_installation("other").unwrap();
    assert_eq!(
        code(
            f.store
                .send_message(&f.a.tok, SendRequest::new(&d.id, "x", "k"))
        ),
        ErrorCode::UnavailableOrForbidden
    );
}

#[test]
fn send_to_a_closed_session_waits_and_the_sender_sees_it_offline() {
    let f = fx();
    f.store.close_session(&f.b.tok).unwrap();
    let acc = send(&f, "k", "x");
    assert_eq!(
        acc.wait_reason,
        Some(crate::domain::WaitReason::TargetOffline)
    );
    let st = f.store.message_status(&f.a.tok, &acc.message_id).unwrap();
    assert_eq!(
        (st.message.delivery, st.wait_reason),
        (
            DeliveryState::Pending,
            Some(crate::domain::WaitReason::TargetOffline)
        )
    );
}

#[test]
fn leftover_empty_key_is_regenerated_and_a_truncated_one_is_a_clear_error() {
    let dir = TempDir::new().unwrap();
    let key = dir.path().join("fleetly.key");
    let open = || Store::open(Config::new(dir.path()), Arc::new(ManualClock::new(T0)));
    std::fs::write(&key, b"").unwrap();
    drop(open().unwrap());
    assert_eq!(std::fs::read(&key).unwrap().len(), 32);
    assert!(!dir.path().join("fleetly.key.tmp").exists());

    std::fs::write(&key, b"short").unwrap();
    let e = open().err().unwrap();
    assert_eq!(e.code, ErrorCode::StorageUnavailable);
    assert!(e.to_string().contains("delete it"), "{e}");
    assert_eq!(std::fs::read(&key).unwrap(), b"short", "never overwritten");
}
