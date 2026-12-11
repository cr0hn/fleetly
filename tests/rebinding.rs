//! A harness restart keeps its identity: same `(installation, harness, external_id)` gives
//! the same session back, with its queue and its replies.

mod common;

use common::*;
use fleetly::domain::{Activation, Activity, DeliveryState, ErrorCode, Kind};
use fleetly::store::{RegisterRequest, ReplyRequest};

fn state(env: &Env, id: &fleetly::domain::MessageId) -> (String, Option<String>) {
    env.db()
        .query_row(
            "SELECT delivery_state, reason FROM messages WHERE id = ?",
            [id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap()
}

#[test]
fn the_registration_key_is_installation_harness_and_external_id() {
    let env = Env::new();
    let store = env.open();
    let inst = install(&store);
    let first = register_with(&store, &inst, "ext", &ALL).unwrap();
    assert_eq!(
        (first.session.generation, first.activation),
        (1, Activation::Automatic)
    );
    assert_eq!((first.lease_ms, first.heartbeat_ms), (30_000, 10_000));

    // Another external id, another harness, another installation: three new sessions.
    let other_ext = register_with(&store, &inst, "ext2", &ALL).unwrap();
    let other_harness = store
        .register(
            &inst,
            RegisterRequest {
                harness: "codex".into(),
                machine: "studio".into(),
                alias: "x".into(),
                external_id: "ext".into(),
                capabilities: vec![],
            },
        )
        .unwrap();
    let other_inst = register_with(&store, &install(&store), "ext", &ALL).unwrap();
    let ids = [&first, &other_ext, &other_harness, &other_inst].map(|r| r.session.id.clone());
    for i in 0..4 {
        for j in i + 1..4 {
            assert_ne!(ids[i], ids[j]);
        }
    }

    // Same key after expiry: same session, next generation, new token.
    env.clock.advance_ms(30_000);
    let again = register_with(&store, &inst, "ext", &["wake_idle"]).unwrap();
    assert_eq!(
        (again.session.id.clone(), again.session.generation),
        (first.session.id.clone(), 2)
    );
    assert_ne!(again.token, first.token);
    assert_eq!(
        again.session.capabilities.len(),
        1,
        "capabilities are re-declared at each register"
    );
    assert_eq!(again.session.alias, "alias-ext");
}

#[test]
fn a_live_lease_is_never_displaced_and_says_when_to_retry() {
    let env = Env::new();
    let store = env.open();
    let inst = install(&store);
    let r = register_with(&store, &inst, "ext", &ALL).unwrap();
    env.clock.advance_ms(12_000);
    let e = register_with(&store, &inst, "ext", &ALL).unwrap_err();
    assert_eq!(
        (e.code, e.retry_after_ms),
        (ErrorCode::SessionLeaseHeld, Some(18_000))
    );
    assert!(e.code.retryable());
    // The holder is untouched and a heartbeat pushes the deadline out.
    store.heartbeat(&r.token, "x", Activity::Idle).unwrap();
    assert_eq!(
        register_with(&store, &inst, "ext", &ALL)
            .unwrap_err()
            .retry_after_ms,
        Some(30_000)
    );
    // At exactly the deadline the lease is over (`now >= t`).
    env.clock.advance_ms(30_000);
    assert_eq!(
        register_with(&store, &inst, "ext", &ALL)
            .unwrap()
            .session
            .generation,
        2
    );
}

#[test]
fn a_closed_session_can_be_reopened_at_once() {
    let env = Env::new();
    let store = env.open();
    let inst = install(&store);
    let r = register_with(&store, &inst, "ext", &ALL).unwrap();
    store.close_session(&r.token).unwrap();
    let r2 = register_with(&store, &inst, "ext", &ALL).unwrap();
    assert_eq!((r2.session.id, r2.session.generation), (r.session.id, 2));
}

#[test]
fn pending_work_follows_the_rebound_session() {
    let env = Env::new();
    let store = env.open();
    let (a, b) = (session(&store, false), session(&store, false));
    let queued = send(&store, &a, &b, "while you were away", "k").message_id;
    store.close_session(&b.token).unwrap(); // harness exits
    let more = send(&store, &a, &b, "to an offline session", "k2");
    assert_eq!(
        more.wait_reason,
        Some(fleetly::domain::WaitReason::TargetOffline),
        "an offline target still accepts"
    );
    let r2 = register_with(&store, &b.installation, &b.external_id, &ALL).unwrap();
    assert_eq!(r2.session.id, b.id);
    let c = store
        .claim_next(&r2.token, Some(Activity::Idle))
        .unwrap()
        .unwrap();
    assert_eq!(c.message.id, queued, "oldest first, under the new token");
    assert_eq!(c.message.from, a.id);
    assert_eq!(c.message.from_alias, format!("alias-{}", a.external_id));
}

#[test]
fn replies_follow_the_rebound_sender_session() {
    let env = Env::new();
    let store = env.open();
    let (a, b) = (session(&store, false), session(&store, false));
    let (task, _) = dispatching(&store, &a, &b, "k");
    // A's harness restarts before B answers.
    store.close_session(&a.token).unwrap();
    let a2 = register_with(&store, &a.installation, &a.external_id, &ALL).unwrap();
    assert_eq!(a2.session.id, a.id);
    let reply = store
        .reply_message(&b.token, ReplyRequest::answer(&task, "done", "r"))
        .unwrap();
    // The reply reaches the restarted session, by mailbox and by claim.
    let inbox = store.receive_messages(&a2.token, 10).unwrap();
    assert_eq!(inbox[0].id, reply.message_id);
    let c = store
        .claim_next(&a2.token, Some(Activity::Idle))
        .unwrap()
        .unwrap();
    assert_eq!(
        (c.message.kind, c.message.in_reply_to),
        (Kind::Reply, Some(task.clone()))
    );
    // And the restarted B can still answer a task its previous generation was given.
    let a2p = fleetly_peer(&a, &a2.token);
    let (t2, _) = dispatching(&store, &a2p, &b, "k2");
    store.close_session(&b.token).unwrap();
    let b2 = register_with(&store, &b.installation, &b.external_id, &ALL).unwrap();
    store
        .reply_message(&b2.token, ReplyRequest::answer(&t2, "late but fine", "r2"))
        .unwrap();
    assert_eq!(
        store
            .message_status(&a2.token, &t2)
            .unwrap()
            .message
            .delivery,
        DeliveryState::Delivered
    );
}

#[test]
fn open_attempts_of_the_previous_generation_are_invalidated() {
    let env = Env::new();
    let store = env.open();
    let (a, b) = (session(&store, false), session(&store, false));
    // claimed -> pending (close), dispatching -> unknown (close)
    let m_claimed = send(&store, &a, &b, "c", "k1").message_id;
    let claimed = claim(&store, &b).unwrap().attempt;
    store.close_session(&b.token).unwrap();
    assert_eq!(
        state(&env, &m_claimed),
        ("pending".into(), Some("session_closed".into()))
    );
    let r2 = register_with(&store, &b.installation, &b.external_id, &ALL).unwrap();
    assert_eq!(
        code(store.begin_dispatch(&r2.token, &claimed)),
        ErrorCode::StaleClaim
    );
    let c2 = store
        .claim_next(&r2.token, Some(Activity::Idle))
        .unwrap()
        .unwrap();
    assert_eq!(c2.message.id, m_claimed);
    store.begin_dispatch(&r2.token, &c2.attempt).unwrap();
    // dispatching -> unknown (rebind after the lease lapsed)
    env.clock.advance_ms(31_000);
    let r3 = register_with(&store, &b.installation, &b.external_id, &ALL).unwrap();
    assert_eq!(
        state(&env, &m_claimed),
        ("unknown".into(), Some("session_rebound".into()))
    );
    // Never resent, but the old token still proves delivery of that same attempt.
    store.heartbeat(&r3.token, "b", Activity::Idle).unwrap();
    assert!(
        store
            .claim_next(&r3.token, Some(Activity::Idle))
            .unwrap()
            .is_none()
    );
    assert_eq!(
        delivered(&store, &fleetly_peer(&b, &r2.token), &c2.attempt)
            .unwrap()
            .delivery,
        DeliveryState::Delivered
    );
}

fn fleetly_peer(p: &Peer, token: &str) -> Peer {
    Peer {
        token: token.to_owned(),
        ..p.clone()
    }
}

#[test]
fn registration_fields_are_validated() {
    let env = Env::new();
    let store = env.open();
    let inst = install(&store);
    let req = |f: fn(&mut RegisterRequest)| {
        let mut r = RegisterRequest {
            harness: "claude".into(),
            machine: "m".into(),
            alias: "a".into(),
            external_id: "e".into(),
            capabilities: vec!["wake_idle".into(), "something_new".into()],
        };
        f(&mut r);
        store.register(&inst, r)
    };
    assert!(req(|_| {}).is_ok(), "unknown capabilities are ignored");
    assert_eq!(
        code(req(|r| r.harness = String::new())),
        ErrorCode::InvalidRequest
    );
    assert_eq!(
        code(req(|r| r.harness = "Claude".into())),
        ErrorCode::InvalidRequest
    );
    assert_eq!(
        code(req(|r| r.harness = "x".repeat(33))),
        ErrorCode::InvalidRequest
    );
    assert_eq!(
        code(req(|r| r.machine = "x".repeat(129))),
        ErrorCode::InvalidRequest
    );
    assert_eq!(
        code(req(|r| r.alias = String::new())),
        ErrorCode::InvalidRequest
    );
    assert_eq!(
        code(req(|r| r.external_id = "x".repeat(257))),
        ErrorCode::InvalidRequest
    );
}
