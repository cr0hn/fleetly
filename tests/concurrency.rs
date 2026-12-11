mod common;

use common::*;
use fleetly::domain::{Activity, ErrorCode, MessageId};
use fleetly::store::{Config, SendRequest, Store};
use std::sync::{Arc, Barrier};
use std::thread;

// Threads share one `Store`, so its mutex serializes them: this checks the idempotency
// rule under interleaving, not SQLite locking. Two processes are kept apart by the
// data-dir lock (see the test below).
#[test]
fn threads_sharing_one_store_same_key_different_body_one_wins_one_conflicts() {
    for round in 0..20 {
        let env = Env::new();
        let store = Arc::new(env.open());
        let (a, b) = (session(&store, false), session(&store, false));
        let barrier = Arc::new(Barrier::new(2));
        let handles: Vec<_> = ["body one", "body two"]
            .into_iter()
            .map(|body| {
                let (store, barrier, a, b) =
                    (store.clone(), barrier.clone(), a.clone(), b.id.clone());
                thread::spawn(move || {
                    barrier.wait();
                    store.send_message(&a.token, SendRequest::new(&b, body, "race"))
                })
            })
            .collect();
        let results: Vec<_> = handles.into_iter().map(|h| h.join().unwrap()).collect();
        let ok = results.iter().filter(|r| r.is_ok()).count();
        let conflicts = results
            .iter()
            .filter(|r| matches!(r, Err(e) if e.code == ErrorCode::IdempotencyConflict))
            .count();
        assert_eq!((ok, conflicts), (1, 1), "round {round}");
    }
}

#[test]
fn second_open_of_the_same_data_dir_is_refused_until_the_first_is_dropped() {
    let env = Env::new();
    let first = env.open();
    let err = Store::open(Config::new(env.path()), env.clock.clone())
        .err()
        .expect("second open must fail while the first holds the lock");
    assert_eq!(err.code, ErrorCode::StorageUnavailable);
    // The first store is unharmed by the refused attempt.
    session(&first, false);
    drop(first);
    drop(env.open());
}

#[test]
fn threads_sharing_one_store_same_key_same_body_get_one_message() {
    let env = Env::new();
    let store = Arc::new(env.open());
    let (a, b) = (session(&store, false), session(&store, false));
    let barrier = Arc::new(Barrier::new(2));
    let handles: Vec<_> = (0..2)
        .map(|_| {
            let (s, barrier, a, b) = (store.clone(), barrier.clone(), a.clone(), b.id.clone());
            thread::spawn(move || {
                barrier.wait();
                s.send_message(&a.token, SendRequest::new(&b, "same", "race"))
                    .unwrap()
            })
        })
        .collect();
    let ids: Vec<MessageId> = handles
        .into_iter()
        .map(|h| h.join().unwrap().message_id)
        .collect();
    assert_eq!(ids[0], ids[1]);
}

#[test]
fn duplicate_claims_only_one_adapter_gets_the_task() {
    let env = Env::new();
    let store = Arc::new(env.open());
    let (a, b) = (session(&store, false), session(&store, false));
    send(&store, &a, &b, "only one", "k");
    let barrier = Arc::new(Barrier::new(8));
    let handles: Vec<_> = (0..8)
        .map(|_| {
            let (store, barrier, b) = (store.clone(), barrier.clone(), b.clone());
            thread::spawn(move || {
                barrier.wait();
                claim(&store, &b).is_some()
            })
        })
        .collect();
    let winners = handles
        .into_iter()
        .map(|h| h.join().unwrap())
        .filter(|w| *w)
        .count();
    assert_eq!(winners, 1);
}

#[test]
fn old_owner_cannot_displace_the_new_one() {
    let env = Env::new();
    let store = env.open();
    let (a, b) = (session(&store, false), session(&store, false));
    send(&store, &a, &b, "x", "k");
    env.clock.advance_ms(61_000);
    let new_owner = register_with(&store, &b.installation, &b.external_id, &ALL).unwrap();
    assert_eq!(
        code(store.claim_next(&b.token, Some(Activity::Idle))),
        ErrorCode::StaleGeneration
    );
    assert_eq!(
        code(register_with(&store, &b.installation, &b.external_id, &ALL)),
        ErrorCode::SessionLeaseHeld,
        "live lease is not displaced"
    );
    assert!(
        store
            .claim_next(&new_owner.token, Some(Activity::Idle))
            .unwrap()
            .is_some()
    );
}
