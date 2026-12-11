//! A token the store never issued is refused before the single writer is touched.

mod common;

use common::*;
use fleetly::domain::{Activity, ErrorCode};
use std::time::{Duration, Instant};

#[test]
fn a_bogus_token_neither_waits_for_nor_takes_the_writer() {
    let env = Env::new();
    let store = env.open();
    let a = session(&store, false);
    let b = session(&store, false);
    let id = send(&store, &a, &b, "x", "k").message_id;
    // Another process holds the write lock; the store's own writer would wait 10 s.
    let other = env.db();
    other.execute_batch("BEGIN IMMEDIATE").unwrap();
    // Past the message expiry, so a sweep would commit changes if the writer were taken.
    env.clock.advance_ms(8 * DAY);
    let bogus = format!("fls_{}", "A".repeat(43));
    let t = Instant::now();
    assert_eq!(
        store
            .heartbeat(&bogus, "x", Activity::Idle)
            .unwrap_err()
            .code,
        ErrorCode::Unauthenticated
    );
    assert_eq!(
        store
            .register(&format!("flt_{}", "A".repeat(43)), register_req())
            .unwrap_err()
            .code,
        ErrorCode::Unauthenticated
    );
    assert!(t.elapsed() < Duration::from_secs(2), "{:?}", t.elapsed());
    other.execute_batch("ROLLBACK").unwrap();
    let state: String = other
        .query_row(
            "SELECT delivery_state FROM messages WHERE id = ?",
            [&id],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(state, "pending", "no sweep ran for a bogus token");
}

fn register_req() -> fleetly::store::RegisterRequest {
    fleetly::store::RegisterRequest {
        harness: "omp".into(),
        machine: "m".into(),
        alias: "a".into(),
        external_id: "e".into(),
        capabilities: vec![],
    }
}
