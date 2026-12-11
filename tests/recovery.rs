mod common;

use common::*;
use fleetly::domain::{DeliveryState, ErrorCode, ExecutionState};
use fleetly::store::{ReportKind, SendRequest};

#[test]
fn restart_keeps_pending_and_leaves_dispatching_uncertain() {
    let env = Env::new();
    let (a, b, pending, dispatching_id, attempt);
    {
        let store = env.open();
        a = session(&store, false);
        b = session(&store, false);
        dispatching_id = send(&store, &a, &b, "first", "k1").message_id;
        pending = send(&store, &a, &b, "second", "k2").message_id;
        let c = claim(&store, &b).unwrap();
        store.begin_dispatch(&b.token, &c.attempt).unwrap();
        attempt = c.attempt;
    } // store dropped: simulated crash after the durable dispatching ack

    let store = env.open();
    let st = |id| store.message_status(&a.token, id).unwrap().message;
    let d = st(&dispatching_id);
    assert_eq!(
        (d.delivery, d.reason.as_deref()),
        (DeliveryState::Unknown, Some("server_restart")),
        "uncertain, never silently requeued"
    );
    assert_eq!(st(&pending).delivery, DeliveryState::Pending);

    // Tokens survive the restart. The unknown one is not re-offered.
    store
        .heartbeat(&b.token, "b", fleetly::domain::Activity::Idle)
        .unwrap();
    assert_eq!(claim(&store, &b).unwrap().message.id, pending);
    // The old attempt can still prove delivery (late acknowledgement of the same attempt).
    delivered(&store, &b, &attempt).unwrap();
    assert_eq!(st(&dispatching_id).delivery, DeliveryState::Delivered);
}

#[test]
fn restart_keeps_idempotency_sessions_and_tokens() {
    let env = Env::new();
    let (a, b, id) = {
        let store = env.open();
        let (a, b) = (session(&store, false), session(&store, true));
        let id = send(&store, &a, &b, "same", "k").message_id;
        (a, b, id)
    };
    let store = env.open();
    assert_eq!(send(&store, &a, &b, "same", "k").message_id, id);
    assert_eq!(
        code(store.send_message(&a.token, SendRequest::new(&b.id, "other", "k"))),
        ErrorCode::IdempotencyConflict
    );
    let s = store.session(&b.token).unwrap();
    assert_eq!((s.id, s.generation), (b.id, b.generation));
}

#[test]
fn reopening_a_corrupt_file_fails_instead_of_serving() {
    let env = Env::new();
    drop(env.open());
    std::fs::write(
        env.path().join("fleetly.db"),
        b"this is not a sqlite database at all",
    )
    .unwrap();
    let cfg = fleetly::store::Config::new(env.path());
    let err = fleetly::store::Store::open(cfg, env.clock.clone())
        .err()
        .expect("must refuse to open");
    assert_eq!(err.code, ErrorCode::StorageUnavailable);
}

#[test]
fn attachment_files_live_outside_the_database_and_follow_the_pickup() {
    let env = Env::new();
    let store = env.open();
    let (a, m) = (session(&store, false), session(&store, true));
    let secret = b"ATTACHMENT-BYTES-0123456789".to_vec();
    let up = store
        .upload_attachment(&a.token, "f.txt", "text/plain", &secret)
        .unwrap();
    let mut req = SendRequest::new(&m.id, "see file", "k");
    req.attachments = vec![up.reference.id.clone()];
    let id = store.send_message(&a.token, req).unwrap().message_id;
    let dl = store
        .download_attachment(&m.token, &up.reference.id)
        .unwrap();
    assert_eq!(std::fs::read(&dl.path).unwrap(), secret);
    assert_eq!(dl.reference.sha256, up.reference.sha256);

    store.checkpoint().unwrap();
    let db = std::fs::read(env.path().join("fleetly.db")).unwrap();
    assert!(
        !db.windows(secret.len()).any(|w| w == secret.as_slice()),
        "bytes must not be in the database"
    );

    store.ack_message(&m.token, &id).unwrap();
    assert!(!dl.path.exists());
}

#[test]
fn a_late_report_after_a_restart_still_records_execution() {
    let env = Env::new();
    let (a, b, attempt) = {
        let store = env.open();
        let (a, b) = (session(&store, false), session(&store, false));
        let (_, at) = dispatching(&store, &a, &b, "k");
        (a, b, at)
    };
    let store = env.open();
    let r = report(
        &store,
        &b,
        &attempt,
        ReportKind::Execution {
            state: ExecutionState::Running,
        },
    )
    .unwrap();
    assert_eq!(
        (r.delivery, r.execution),
        (DeliveryState::Delivered, Some(ExecutionState::Running))
    );
    let _ = a;
}

#[test]
fn checkpoint_truncates_the_wal() {
    let env = Env::new();
    let store = env.open();
    let (a, b) = (session(&store, false), session(&store, false));
    for i in 0..20 {
        send(&store, &a, &b, "x", &format!("k{i}"));
    }
    store.checkpoint().unwrap();
    let wal = env.path().join("fleetly.db-wal");
    assert_eq!(std::fs::metadata(wal).map(|m| m.len()).unwrap_or(0), 0);
}
