//! Quotas per pair and per session per hour, and the delegation depth limit.

mod common;

use common::*;
use fleetly::domain::{ErrorCode, MessageId};
use fleetly::store::{ReplyRequest, SendRequest};

fn try_send(
    store: &fleetly::store::Store,
    from: &Peer,
    to: &Peer,
    key: &str,
) -> fleetly::domain::Result<fleetly::store::Accepted> {
    store.send_message(&from.token, SendRequest::new(&to.id, "x", key))
}

#[test]
fn twenty_tasks_per_hour_from_a_to_b_and_the_window_slides() {
    let env = Env::new();
    let store = env.open();
    let (a, b, c) = (
        session(&store, false),
        session(&store, false),
        session(&store, false),
    );
    // One task every minute: the first leaves the window an hour after it was accepted.
    for i in 0..20 {
        try_send(&store, &a, &b, &format!("k{i}")).unwrap();
        env.clock.advance_ms(60_000);
    }
    // now = T0 + 20 min; oldest at T0.
    let e = try_send(&store, &a, &b, "over").unwrap_err();
    assert_eq!(e.code, ErrorCode::QuotaExceeded);
    assert!(e.code.retryable());
    assert_eq!(e.retry_after_ms, Some(HOUR - 20 * 60_000));
    // Other targets and other senders are unaffected.
    try_send(&store, &a, &c, "other-target").unwrap();
    try_send(&store, &c, &b, "other-sender").unwrap();
    // One millisecond before the oldest leaves: still refused, retry in 1 ms.
    env.clock.set(T0 + HOUR - 1);
    assert_eq!(
        try_send(&store, &a, &b, "over").unwrap_err().retry_after_ms,
        Some(1)
    );
    // At the boundary the oldest is out of the window (`accepted_at > now - 1h`).
    env.clock.set(T0 + HOUR);
    try_send(&store, &a, &b, "over").unwrap();
    assert_eq!(
        try_send(&store, &a, &b, "over2")
            .unwrap_err()
            .retry_after_ms,
        Some(60_000),
        "next to leave is the 2nd"
    );
}

#[test]
fn a_retry_with_the_same_key_after_the_wait_succeeds_and_replays_do_not_count() {
    let env = Env::new();
    let store = env.open_with(|c| c.quota_pair_per_hour = 2);
    let (a, b) = (session(&store, false), session(&store, false));
    try_send(&store, &a, &b, "k1").unwrap();
    try_send(&store, &a, &b, "k2").unwrap();
    assert!(
        try_send(&store, &a, &b, "k1").unwrap().duplicate,
        "replay of an accepted task is free at the cap"
    );
    assert_eq!(
        try_send(&store, &a, &b, "k3").unwrap_err().code,
        ErrorCode::QuotaExceeded
    );
    env.clock.advance_ms(HOUR);
    let k3 = try_send(&store, &a, &b, "k3").unwrap();
    assert!(!k3.duplicate);
}

#[test]
fn a_hundred_tasks_per_hour_per_session_across_targets() {
    let env = Env::new();
    let store = env.open();
    let a = session(&store, false);
    let targets: Vec<Peer> = (0..6).map(|_| session(&store, false)).collect();
    for (i, t) in targets.iter().take(5).enumerate() {
        for j in 0..20 {
            try_send(&store, &a, t, &format!("k{i}-{j}")).unwrap();
        }
    }
    let e = try_send(&store, &a, &targets[5], "k-over").unwrap_err();
    assert_eq!(e.code, ErrorCode::QuotaExceeded);
    assert_eq!(
        e.retry_after_ms,
        Some(HOUR),
        "all 100 were accepted at the same instant"
    );
    env.clock.advance_ms(HOUR);
    try_send(&store, &a, &targets[5], "k-over").unwrap();
}

#[test]
fn quotas_are_configurable_and_a_refused_task_leaves_nothing_behind() {
    let env = Env::new();
    let store = env.open_with(|c| {
        c.quota_pair_per_hour = 1;
        c.quota_session_per_hour = 2;
    });
    let (a, b, c, d) = (
        session(&store, false),
        session(&store, false),
        session(&store, false),
        session(&store, false),
    );
    try_send(&store, &a, &b, "k1").unwrap();
    assert_eq!(
        try_send(&store, &a, &b, "k2").unwrap_err().code,
        ErrorCode::QuotaExceeded
    );
    try_send(&store, &a, &c, "k3").unwrap();
    assert_eq!(
        try_send(&store, &a, &d, "k4").unwrap_err().code,
        ErrorCode::QuotaExceeded,
        "session cap of 2"
    );
    let n: i64 = env
        .db()
        .query_row("SELECT count(*) FROM messages", [], |r| r.get(0))
        .unwrap();
    assert_eq!(n, 2);
}

#[test]
fn replies_do_not_count_against_any_quota() {
    let env = Env::new();
    let store = env.open_with(|c| {
        c.quota_pair_per_hour = 2;
        c.quota_session_per_hour = 2;
    });
    let (a, b) = (session(&store, false), session(&store, false));
    // B replies to both and still has its full quota of 2 tasks of its own.
    for i in 0..2 {
        let (t, _) = dispatching(&store, &a, &b, &format!("k{i}"));
        store
            .reply_message(&b.token, ReplyRequest::answer(&t, "done", &format!("r{i}")))
            .unwrap();
    }
    try_send(&store, &b, &a, "b1").unwrap();
    try_send(&store, &b, &a, "b2").unwrap();
    assert_eq!(
        try_send(&store, &b, &a, "b3").unwrap_err().code,
        ErrorCode::QuotaExceeded
    );
}

#[test]
fn delegation_depth_five_is_allowed_and_six_is_refused() {
    let env = Env::new();
    let store = env.open();
    let chain: Vec<Peer> = (0..7).map(|_| session(&store, false)).collect();
    let mut parent: Option<MessageId> = None;
    for hop in 1..=5i64 {
        let from = &chain[hop as usize - 1];
        let to = &chain[hop as usize];
        let mut req = SendRequest::new(&to.id, "go", "k");
        req.parent = parent.clone();
        let acc = store.send_message(&from.token, req).unwrap();
        assert_eq!(acc.depth, hop);
        // The bridge of `to` delivers it, so it is the open message of its next send.
        let c = claim(&store, to).unwrap();
        store.begin_dispatch(&to.token, &c.attempt).unwrap();
        parent = Some(acc.message_id);
    }
    let mut sixth = SendRequest::new(&chain[6].id, "go", "k");
    sixth.parent = parent.clone();
    let e = store.send_message(&chain[5].token, sixth).unwrap_err();
    assert_eq!(e.code, ErrorCode::DelegationTooDeep);
    assert!(!e.code.retryable());
    let n: i64 = env
        .db()
        .query_row("SELECT count(*) FROM messages", [], |r| r.get(0))
        .unwrap();
    assert_eq!(n, 5, "the sixth hop created nothing");
}

#[test]
fn replies_in_a_chain_are_not_hops() {
    let env = Env::new();
    let store = env.open();
    let (a, b) = (session(&store, false), session(&store, false));
    // A and B bounce work: task, reply, follow-up task (parent = the reply), ...
    // Each task is one hop and each reply none, so the sixth task is the one refused.
    let mut parent: Option<MessageId> = None;
    for hop in 1..=6i64 {
        let mut req = SendRequest::new(&b.id, "ping", &format!("k{hop}"));
        req.parent = parent.clone();
        let sent = store.send_message(&a.token, req);
        if hop == 6 {
            assert_eq!(code(sent), ErrorCode::DelegationTooDeep);
            break;
        }
        let task = sent.unwrap();
        assert_eq!(task.depth, hop, "hop {hop}");
        let c = claim(&store, &b).unwrap();
        store.begin_dispatch(&b.token, &c.attempt).unwrap();
        let reply = store
            .reply_message(
                &b.token,
                ReplyRequest::answer(&task.message_id, "pong", &format!("r{hop}")),
            )
            .unwrap();
        // The reply wakes A like a task would; its depth is its task's.
        let rc = claim(&store, &a).unwrap();
        assert_eq!(rc.message.depth, hop, "a reply keeps the depth of its task");
        store.begin_dispatch(&a.token, &rc.attempt).unwrap();
        delivered(&store, &a, &rc.attempt).unwrap();
        parent = Some(reply.message_id);
    }
}
