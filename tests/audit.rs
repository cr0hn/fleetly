mod common;

use common::*;
use fleetly::store::{ReplyRequest, SendRequest};
use rusqlite::Connection;

const SECRET: &str = "TOP-SECRET-BODY-TEXT-93f1";

#[test]
fn audit_table_never_contains_body_text() {
    let env = Env::new();
    let store = env.open();
    let (a, b) = (session(&store, false), session(&store, false));
    let id = send(&store, &a, &b, SECRET, "k").message_id;
    let c = claim(&store, &b).unwrap();
    store.begin_dispatch(&b.token, &c.attempt).unwrap();
    delivered(&store, &b, &c.attempt).unwrap();
    store
        .reply_message(
            &b.token,
            ReplyRequest::answer(&id, &format!("{SECRET} reply"), "r"),
        )
        .unwrap();
    // Idempotency conflict and expiry also leave audit rows; make sure they carry no text either.
    let _ = store.send_message(
        &a.token,
        SendRequest::new(&b.id, &format!("{SECRET} changed"), "k"),
    );
    env.clock.set(T0 + 8 * DAY);
    store.purge_expired().unwrap();
    store.checkpoint().unwrap();

    let conn = Connection::open(env.path().join("fleetly.db")).unwrap();
    let rows: Vec<String> = conn
        .prepare("SELECT at || '|' || operation || '|' || ifnull(principal,'') || '|' || ifnull(message_id,'') || '|' || ifnull(target,'') || '|' || result FROM audit_events")
        .unwrap()
        .query_map([], |r| r.get(0))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert!(rows.len() >= 6, "audit rows were written: {rows:?}");
    assert!(rows.iter().all(|r| !r.contains("SECRET")), "{rows:?}");
}

#[test]
fn expired_body_text_is_not_left_in_database_file() {
    let env = Env::new();
    let store = env.open();
    let (a, b) = (session(&store, false), session(&store, false));
    // Long enough to spill into overflow pages, which SQLite frees without zeroing by default.
    let body = SECRET.repeat(400); // 14 KB, over a page
    store
        .send_message(&a.token, SendRequest::new(&b.id, &body, "k"))
        .unwrap();
    store.checkpoint().unwrap();
    let needle = SECRET.as_bytes();
    let contains = |bytes: &[u8]| bytes.windows(needle.len()).any(|w| w == needle);
    let db = env.path().join("fleetly.db");
    assert!(
        contains(&std::fs::read(&db).unwrap()),
        "precondition: body is on disk"
    );

    env.clock.set(T0 + 8 * DAY);
    store.purge_expired().unwrap();
    store.checkpoint().unwrap();

    assert!(
        !contains(&std::fs::read(&db).unwrap()),
        "body text still present in the database file"
    );
}
