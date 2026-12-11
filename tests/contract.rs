//! Session modes, declined and captured replies, status fields and attachment lifetimes.

mod common;

use common::*;
use fleetly::domain::{
    Activation, Activity, DeliveryState, ErrorCode, ExecutionState, Kind, ReplyStatus, SessionMode,
    TurnKind, WaitReason,
};
use fleetly::store::{ReplyRequest, ReportKind, SendRequest};

// --- session modes ---------------------------------------------------------------------

#[test]
fn modes_accept_mailbox_only_and_closed() {
    let env = Env::new();
    let store = env.open();
    let (a, b) = (session(&store, false), session(&store, false));
    assert_eq!(store.session(&b.token).unwrap().mode, SessionMode::Accept);

    // mailbox_only: still accepts, but nothing is delivered automatically.
    store.set_mode(&b.token, SessionMode::MailboxOnly).unwrap();
    let r = send(&store, &a, &b, "note", "k1");
    assert_eq!(
        (r.activation, r.wait_reason),
        (Activation::Manual, Some(WaitReason::ManualPickup))
    );
    assert_eq!(
        code(store.claim_next(&b.token, Some(Activity::Idle))),
        ErrorCode::UnsupportedCapability
    );
    assert_eq!(store.receive_messages(&b.token, 10).unwrap().len(), 1);
    assert_eq!(
        store.ack_message(&b.token, &r.message_id).unwrap(),
        DeliveryState::Delivered
    );

    // closed: no new tasks.
    store.set_mode(&b.token, SessionMode::Closed).unwrap();
    assert_eq!(
        code(store.send_message(&a.token, SendRequest::new(&b.id, "x", "k2"))),
        ErrorCode::UnsupportedCapability
    );

    // accept again.
    store.set_mode(&b.token, SessionMode::Accept).unwrap();
    let r = send(&store, &a, &b, "x", "k3");
    assert_eq!(r.activation, Activation::Automatic);
    assert!(claim(&store, &b).is_some());
    assert_eq!(
        code(store.set_mode("fls_nope", SessionMode::Accept)),
        ErrorCode::Unauthenticated
    );
}

#[test]
fn activation_follows_capabilities_and_wait_reason_follows_presence_and_activity() {
    let env = Env::new();
    let store = env.open();
    let a = session(&store, false);
    let b = session(&store, false);
    let m = session(&store, true);
    // Registered but no activity yet: not idle, so a queue task waits as busy.
    let r = send(&store, &a, &b, "x", "k1");
    assert_eq!(
        (r.activation, r.wait_reason),
        (Activation::Automatic, Some(WaitReason::TargetBusy))
    );
    store.heartbeat(&b.token, "b", Activity::Idle).unwrap();
    assert_eq!(send(&store, &a, &b, "x", "k2").wait_reason, None);
    assert_eq!(
        store
            .message_status(&a.token, &r.message_id)
            .unwrap()
            .wait_reason,
        None
    );
    // Lease lapsed without close: unknown presence is offline-ish.
    env.clock.advance_ms(31_000);
    assert_eq!(
        send(&store, &a, &b, "x", "k3").wait_reason,
        Some(WaitReason::TargetOffline)
    );
    assert_eq!(
        send(&store, &a, &m, "x", "k4").activation,
        Activation::Manual
    );
    let st = store.message_status(&a.token, &r.message_id).unwrap();
    assert_eq!(
        (st.activation, st.wait_reason),
        (Activation::Automatic, Some(WaitReason::TargetOffline))
    );
}

// --- replies -----------------------------------------------------------------------------

#[test]
fn declined_reply_travels_with_its_reason() {
    let env = Env::new();
    let store = env.open();
    let (a, b) = (session(&store, false), session(&store, false));
    let (task, _) = dispatching(&store, &a, &b, "k");
    store
        .reply_message(&b.token, ReplyRequest::decline(&task, "not my repo", "d"))
        .unwrap();
    let c = claim(&store, &a).unwrap();
    assert_eq!(c.message.kind, Kind::Reply);
    assert_eq!(
        (c.message.reply_status, c.message.reason.as_deref()),
        (Some(ReplyStatus::Declined), Some("not my repo"))
    );
    assert_eq!(
        code(store.reply_message(&b.token, ReplyRequest::answer(&task, "again", "r"))),
        ErrorCode::AlreadyReplied
    );
}

#[test]
fn a_reply_to_a_dispatching_or_unknown_task_delivers_it_and_to_a_rejected_one_fails() {
    let env = Env::new();
    let store = env.open();
    let (a, b) = (session(&store, false), session(&store, false));
    let (t1, att) = dispatching(&store, &a, &b, "k1");
    report(&store, &b, &att, ReportKind::Unknown).unwrap();
    store
        .reply_message(&b.token, ReplyRequest::answer(&t1, "ok", "r1"))
        .unwrap();
    assert_eq!(
        store
            .message_status(&a.token, &t1)
            .unwrap()
            .message
            .delivery,
        DeliveryState::Delivered
    );

    let t2 = send(&store, &a, &b, "second", "k2").message_id;
    let c = claim(&store, &b).unwrap();
    store.begin_dispatch(&b.token, &c.attempt).unwrap();
    report(
        &store,
        &b,
        &c.attempt,
        ReportKind::Rejected {
            transient: false,
            reason: "no".into(),
        },
    )
    .unwrap();
    assert_eq!(
        code(store.reply_message(&b.token, ReplyRequest::answer(&t2, "x", "r2"))),
        ErrorCode::InvalidState
    );
    let t3 = send(&store, &a, &b, "third", "k3").message_id;
    assert_eq!(
        code(store.reply_message(&b.token, ReplyRequest::answer(&t3, "x", "r3"))),
        ErrorCode::InvalidState,
        "still pending"
    );
}

#[test]
fn a_reply_delivered_to_its_sender_loses_its_text_and_has_no_execution() {
    let env = Env::new();
    let store = env.open();
    let (a, b) = (session(&store, false), session(&store, false));
    let (task, _) = dispatching(&store, &a, &b, "k");
    let r = store
        .reply_message(&b.token, ReplyRequest::answer(&task, "answer", "r"))
        .unwrap();
    let c = claim(&store, &a).unwrap();
    assert_eq!(
        (c.message.id.clone(), c.message.body.as_deref()),
        (r.message_id.clone(), Some("answer"))
    );
    store.begin_dispatch(&a.token, &c.attempt).unwrap();
    assert_eq!(
        code(report(
            &store,
            &a,
            &c.attempt,
            ReportKind::Execution {
                state: ExecutionState::Running
            }
        )),
        ErrorCode::InvalidState
    );
    let rep = delivered(&store, &a, &c.attempt).unwrap();
    assert_eq!(
        (rep.delivery, rep.execution),
        (DeliveryState::Delivered, None)
    );
    let body: Option<String> = env
        .db()
        .query_row(
            "SELECT body FROM messages WHERE id = ?",
            [&r.message_id],
            |q| q.get(0),
        )
        .unwrap();
    assert_eq!(body, None);
    let st = store.message_status(&a.token, &task).unwrap();
    assert!(st.reply_picked_up && st.reply.unwrap().body.is_none());
}

// --- captured replies ----------------------------------------------------------------------

fn captured(text: &str, state: ExecutionState) -> ReportKind {
    ReportKind::Captured {
        text: text.into(),
        state,
    }
}

#[test]
fn a_captured_reply_needs_an_exclusive_delivered_turn_and_closes_execution_in_one_step() {
    let env = Env::new();
    let store = env.open();
    let (a, b) = (session(&store, false), session(&store, false));
    let (task, att) = dispatching(&store, &a, &b, "k");
    // Not yet delivered: refused, and nothing is created.
    assert_eq!(
        code(report(
            &store,
            &b,
            &att,
            captured("early", ExecutionState::Succeeded)
        )),
        ErrorCode::InvalidState
    );
    delivered(&store, &b, &att).unwrap();
    assert_eq!(
        code(report(
            &store,
            &b,
            &att,
            captured("x", ExecutionState::Running)
        )),
        ErrorCode::InvalidRequest
    );
    let r = report(
        &store,
        &b,
        &att,
        captured("final text", ExecutionState::Succeeded),
    )
    .unwrap();
    assert_eq!(
        (r.delivery, r.execution),
        (DeliveryState::Delivered, Some(ExecutionState::Succeeded))
    );
    let reply_id = r.reply_id.unwrap();
    // The sender sees it marked as captured, from B, depth of the task.
    let c = claim(&store, &a).unwrap();
    assert_eq!(
        (
            c.message.id,
            c.message.captured,
            c.message.kind,
            c.message.from,
            c.message.in_reply_to
        ),
        (
            reply_id,
            true,
            Kind::Reply,
            b.id.clone(),
            Some(task.clone())
        )
    );
    assert_eq!(c.message.body.as_deref(), Some("final text"));
    // One reply per task, on every path.
    assert_eq!(
        code(store.reply_message(&b.token, ReplyRequest::answer(&task, "x", "r"))),
        ErrorCode::AlreadyReplied
    );
    let again = report(&store, &b, &att, captured("two", ExecutionState::Succeeded));
    assert_eq!(code(again), ErrorCode::AlreadyReplied);
}

#[test]
fn a_shared_turn_is_never_captured() {
    let env = Env::new();
    let store = env.open();
    let (a, b) = (session(&store, false), session(&store, false));
    let (task, att) = dispatching(&store, &a, &b, "k");
    report(
        &store,
        &b,
        &att,
        ReportKind::Delivered {
            turn: TurnKind::Shared,
        },
    )
    .unwrap();
    assert_eq!(
        code(report(
            &store,
            &b,
            &att,
            captured("x", ExecutionState::Succeeded)
        )),
        ErrorCode::InvalidState
    );
    // The bridge reports execution instead.
    report(
        &store,
        &b,
        &att,
        ReportKind::Execution {
            state: ExecutionState::Succeeded,
        },
    )
    .unwrap();
    assert!(
        store
            .message_status(&a.token, &task)
            .unwrap()
            .reply
            .is_none()
    );
}

#[test]
fn capture_needs_reply_by_turn_and_respects_the_text_limit() {
    let env = Env::new();
    let store = env.open_with(|c| c.max_body_bytes = 8);
    let inst = install(&store);
    let a = peer_in(&store, &inst, &ALL);
    let weak = peer_in(&store, &inst, &["wake_idle"]);
    let strong = peer_in(&store, &inst, &ALL);
    let (_, att) = dispatching(&store, &a, &weak, "k1");
    delivered(&store, &weak, &att).unwrap();
    assert_eq!(
        code(report(
            &store,
            &weak,
            &att,
            captured("x", ExecutionState::Succeeded)
        )),
        ErrorCode::UnsupportedCapability
    );
    let (_, att2) = dispatching(&store, &a, &strong, "k2");
    delivered(&store, &strong, &att2).unwrap();
    assert_eq!(
        code(report(
            &store,
            &strong,
            &att2,
            captured("123456789", ExecutionState::Succeeded)
        )),
        ErrorCode::PayloadTooLarge
    );
    report(
        &store,
        &strong,
        &att2,
        captured("12345678", ExecutionState::Failed),
    )
    .unwrap();
}

#[test]
fn a_captured_reply_after_the_execution_ended_differently_is_refused_atomically() {
    let env = Env::new();
    let store = env.open();
    let (a, b) = (session(&store, false), session(&store, false));
    let (task, att) = dispatching(&store, &a, &b, "k");
    delivered(&store, &b, &att).unwrap();
    report(
        &store,
        &b,
        &att,
        ReportKind::Execution {
            state: ExecutionState::Cancelled,
        },
    )
    .unwrap();
    assert_eq!(
        code(report(
            &store,
            &b,
            &att,
            captured("x", ExecutionState::Succeeded)
        )),
        ErrorCode::InvalidState
    );
    assert!(
        store
            .message_status(&a.token, &task)
            .unwrap()
            .reply
            .is_none(),
        "the reply was rolled back with the failure"
    );
}

// --- attachment lifetimes ---------------------------------------------------------------------

#[test]
fn an_upload_not_referenced_within_an_hour_is_deleted_and_answers_expired() {
    let env = Env::new();
    let store = env.open();
    let (a, b) = (session(&store, false), session(&store, false));
    let up = store
        .upload_attachment(&a.token, "f.txt", "text/plain", b"x")
        .unwrap();
    assert_eq!(up.expires_at, T0 + HOUR);
    let sha = up.reference.sha256.clone();
    let path = env.path().join("attachments").join(&sha);
    env.clock.set(T0 + HOUR - 1);
    store.purge_expired().unwrap();
    assert!(path.exists());
    env.clock.set(T0 + HOUR);
    let mut req = SendRequest::new(&b.id, "x", "k");
    req.attachments = vec![up.reference.id.clone()];
    assert_eq!(code(store.send_message(&a.token, req)), ErrorCode::Expired);
    assert!(!path.exists());
}

#[test]
fn attachments_of_a_task_stay_until_execution_ends_whichever_way() {
    for end in [
        ExecutionState::Succeeded,
        ExecutionState::Failed,
        ExecutionState::Cancelled,
    ] {
        let env = Env::new();
        let store = env.open();
        let (a, b) = (session(&store, false), session(&store, false));
        let up = store
            .upload_attachment(&a.token, "f", "x/y", b"data")
            .unwrap()
            .reference;
        let mut req = SendRequest::new(&b.id, "x", "k");
        req.attachments = vec![up.id.clone()];
        store.send_message(&a.token, req).unwrap();
        let c = claim(&store, &b).unwrap();
        store.begin_dispatch(&b.token, &c.attempt).unwrap();
        delivered(&store, &b, &c.attempt).unwrap();
        let path = store.download_attachment(&b.token, &up.id).unwrap().path;
        report(
            &store,
            &b,
            &c.attempt,
            ReportKind::Execution {
                state: ExecutionState::AwaitingApproval,
            },
        )
        .unwrap();
        assert!(path.exists(), "{end}: still needed while it runs");
        report(&store, &b, &c.attempt, ReportKind::Execution { state: end }).unwrap();
        assert!(!path.exists(), "{end}");
        assert_eq!(
            code(store.download_attachment(&b.token, &up.id)),
            ErrorCode::Expired
        );
    }
}

#[test]
fn a_rejected_task_does_not_keep_its_attachments() {
    let env = Env::new();
    let store = env.open();
    let (a, b) = (session(&store, false), session(&store, false));
    let up = store
        .upload_attachment(&a.token, "f", "x/y", b"data")
        .unwrap()
        .reference;
    let mut req = SendRequest::new(&b.id, "x", "k");
    req.attachments = vec![up.id.clone()];
    store.send_message(&a.token, req).unwrap();
    let c = claim(&store, &b).unwrap();
    store.begin_dispatch(&b.token, &c.attempt).unwrap();
    report(
        &store,
        &b,
        &c.attempt,
        ReportKind::Rejected {
            transient: false,
            reason: "no".into(),
        },
    )
    .unwrap();
    assert_eq!(
        code(store.download_attachment(&b.token, &up.id)),
        ErrorCode::Expired
    );
}

#[test]
fn attachment_order_name_and_hash_reach_the_recipient() {
    let env = Env::new();
    let store = env.open();
    let (a, b) = (session(&store, false), session(&store, false));
    let first = store
        .upload_attachment(&a.token, "one.txt", "text/plain", b"1")
        .unwrap()
        .reference;
    let second = store
        .upload_attachment(&a.token, "two.bin", "", b"22")
        .unwrap()
        .reference;
    assert_eq!(second.media_type, "application/octet-stream");
    let mut req = SendRequest::new(&b.id, "x", "k");
    req.attachments = vec![second.id.clone(), first.id.clone()];
    store.send_message(&a.token, req).unwrap();
    let c = claim(&store, &b).unwrap();
    let got: Vec<_> = c
        .message
        .attachments
        .iter()
        .map(|x| (x.name.as_str(), x.size, x.sha256.len()))
        .collect();
    assert_eq!(
        got,
        [("two.bin", 2, 64), ("one.txt", 1, 64)],
        "the order of the request"
    );
    let mut dup = SendRequest::new(&b.id, "x", "k2");
    dup.attachments = vec![first.id.clone(), first.id];
    assert_eq!(
        code(store.send_message(&a.token, dup)),
        ErrorCode::InvalidRequest
    );
}

// --- heartbeat is the only keep-alive ------------------------------------------------------------

#[test]
fn heartbeat_updates_alias_and_activity_and_extends_the_lease() {
    let env = Env::new();
    let store = env.open();
    let a = session(&store, false);
    env.clock.advance_ms(20_000);
    let h = store
        .heartbeat(&a.token, "New name", Activity::Busy)
        .unwrap();
    assert_eq!(h.lease_expires_at, T0 + 50_000);
    let s = store.session(&a.token).unwrap();
    assert_eq!(
        (s.alias.as_str(), s.activity, s.last_seen_at),
        ("New name", Activity::Busy, Some(T0 + 20_000))
    );
    assert_eq!(
        code(store.heartbeat(&a.token, "", Activity::Idle)),
        ErrorCode::InvalidRequest
    );
}
