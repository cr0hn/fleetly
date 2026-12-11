mod common;

use common::*;
use fleetly::domain::{DeliveryState, ErrorCode, ExecutionState};
use fleetly::store::{ReplyRequest, ReportKind};
use rusqlite::Connection;
use std::time::Duration;

fn open_short(env: &Env) -> fleetly::store::Store {
    // Retention shorter than the 7-day ttl, so the idempotency-window guard is what holds.
    env.open_with(|c| {
        c.metadata_retention = Duration::from_secs(24 * 3600);
        c.lease = Duration::from_secs(365 * 24 * 3600);
    })
}

fn count(env: &Env, table: &str) -> i64 {
    Connection::open(env.path().join("fleetly.db"))
        .unwrap()
        .query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |r| r.get(0))
        .unwrap()
}

fn deliver(store: &fleetly::store::Store, to: &Peer) -> fleetly::store::Attempt {
    let c = claim(store, to).unwrap();
    store.begin_dispatch(&to.token, &c.attempt).unwrap();
    delivered(store, to, &c.attempt).unwrap();
    c.attempt
}

#[test]
fn settled_metadata_is_purged_only_after_retention_and_the_idempotency_window() {
    let env = Env::new();
    let store = open_short(&env);
    let (a, b) = (session(&store, false), session(&store, false));
    let first = send(&store, &a, &b, "x", "k");
    deliver(&store, &b);
    store.close_session(&b.token).unwrap();

    // Retention (1 day) is over, but the key's 7-day window is still open: replay finds it.
    env.clock.set(T0 + 2 * DAY);
    let again = send(&store, &a, &b, "x", "k");
    assert!(again.duplicate);
    assert_eq!(again.message_id, first.message_id);
    assert_eq!(count(&env, "messages"), 1);

    // Window closed and retention over: state row, closed session and old audit go.
    env.clock.set(T0 + 7 * DAY);
    store.purge_expired().unwrap();
    assert_eq!(count(&env, "messages"), 0);
    assert_eq!(
        code(store.message_status(&a.token, &first.message_id)),
        ErrorCode::UnavailableOrForbidden
    );
    assert_eq!(
        code(store.session(&b.token)),
        ErrorCode::Unauthenticated,
        "the closed session and its tokens are gone"
    );
    assert!(
        store.session(&a.token).is_ok(),
        "open sessions are never purged"
    );
    let old_audit: i64 = Connection::open(env.path().join("fleetly.db"))
        .unwrap()
        .query_row(
            "SELECT COUNT(*) FROM audit_events WHERE at <= ?",
            [T0 + 6 * DAY],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(old_audit, 0);
}

#[test]
fn open_work_is_never_purged_and_retention_restarts_when_it_finishes() {
    let env = Env::new();
    let store = open_short(&env);
    let (a, b) = (session(&store, false), session(&store, false));
    send(&store, &a, &b, "x", "k");
    let c = claim(&store, &b).unwrap();
    store.begin_dispatch(&b.token, &c.attempt).unwrap();
    delivered(&store, &b, &c.attempt).unwrap();
    let id = c.message.id.clone();
    report(
        &store,
        &b,
        &c.attempt,
        ReportKind::Execution {
            state: ExecutionState::Running,
        },
    )
    .unwrap();

    env.clock.set(T0 + 6 * DAY);
    store
        .heartbeat(&b.token, "b", fleetly::domain::Activity::Idle)
        .unwrap();
    let m = store.message_status(&a.token, &id).unwrap().message;
    assert_eq!(
        (m.delivery, m.execution),
        (DeliveryState::Delivered, ExecutionState::Running)
    );

    report(
        &store,
        &b,
        &c.attempt,
        ReportKind::Execution {
            state: ExecutionState::Succeeded,
        },
    )
    .unwrap();
    env.clock.advance_ms(DAY - 1);
    assert_eq!(
        count(&env, "messages"),
        1,
        "retention counts from the finish"
    );
    env.clock.advance_ms(1);
    store.purge_expired().unwrap();
    assert_eq!(count(&env, "messages"), 0);
}

#[test]
fn a_task_still_open_when_its_message_expires_becomes_unknown_and_is_then_purged() {
    for open in [ExecutionState::Running, ExecutionState::AwaitingApproval] {
        let env = Env::new();
        let store = open_short(&env);
        let (a, b) = (session(&store, false), session(&store, false));
        let id = send(&store, &a, &b, "x", "k").message_id;
        let attempt = deliver(&store, &b);
        report(&store, &b, &attempt, ReportKind::Execution { state: open }).unwrap();

        env.clock.set(T0 + 6 * DAY);
        store.purge_expired().unwrap();
        let m = store.message_status(&a.token, &id).unwrap().message;
        assert_eq!(m.execution, open, "still open before the message expires");

        env.clock.set(T0 + 8 * DAY);
        store.purge_expired().unwrap();
        let m = store.message_status(&a.token, &id).unwrap().message;
        assert_eq!(
            (m.delivery, m.execution),
            (DeliveryState::Delivered, ExecutionState::Unknown),
            "the sender sees unknown"
        );

        // Retention counts from the moment it became unknown.
        env.clock.advance_ms(DAY - 1);
        store.purge_expired().unwrap();
        assert_eq!(count(&env, "messages"), 1);
        env.clock.advance_ms(1);
        store.purge_expired().unwrap();
        assert_eq!(count(&env, "messages"), 0, "{open}");
    }
}

#[test]
fn replies_and_their_tasks_are_purged_without_foreign_key_errors() {
    let env = Env::new();
    let store = open_short(&env);
    let (a, b) = (session(&store, false), session(&store, false));
    let task = send(&store, &a, &b, "x", "k").message_id;
    deliver(&store, &b);
    store
        .reply_message(&b.token, ReplyRequest::answer(&task, "done", "r"))
        .unwrap();
    let reply = store.receive_messages(&a.token, 10).unwrap().remove(0);
    store.ack_message(&a.token, &reply.id).unwrap();

    env.clock.set(T0 + 30 * DAY);
    store.purge_expired().unwrap();
    store.purge_expired().unwrap();
    assert_eq!(count(&env, "messages"), 0);
    assert_eq!(count(&env, "attempt_events"), 0);
}

#[test]
fn a_session_idle_for_the_whole_retention_closes_unless_it_has_open_messages() {
    let env = Env::new();
    let store = env.open_with(|c| c.metadata_retention = Duration::from_secs(24 * 3600));
    let (idle, sender, target) = (
        session(&store, false),
        session(&store, false),
        session(&store, false),
    );
    send(&store, &sender, &target, "x", "k");
    env.clock.set(T0 + 2 * DAY);
    store.purge_expired().unwrap();
    assert_eq!(
        code(store.session(&idle.token)),
        ErrorCode::Unauthenticated,
        "closed, then purged"
    );
    assert_eq!(
        code(store.session(&sender.token)),
        ErrorCode::StaleGeneration,
        "closed, still referenced"
    );
    assert!(
        store.session(&target.token).is_ok(),
        "a pending message keeps the session open"
    );
    env.clock.set(T0 + 9 * DAY);
    store.purge_expired().unwrap();
    assert_eq!(
        code(store.session(&target.token)),
        ErrorCode::StaleGeneration,
        "closed once its message expired"
    );
}
