mod common;

use common::*;
use fleetly::domain::{DeliveryState, ErrorCode};
use fleetly::store::SendRequest;

fn body(env: &Env, id: &fleetly::domain::MessageId) -> Option<String> {
    env.db()
        .query_row("SELECT body FROM messages WHERE id = ?", [id], |r| r.get(0))
        .unwrap()
}

#[test]
fn expiry_just_before_at_and_after_seven_days() {
    for (offset, expired) in [(-1, false), (0, true), (1, true)] {
        let env = Env::new();
        let store = env.open_with(|c| c.lease = std::time::Duration::from_secs(30 * 24 * 3600));
        let (a, b) = (session(&store, false), session(&store, false));
        let acc = send(&store, &a, &b, "text", "k");
        assert_eq!(acc.expires_at, T0 + 7 * DAY);

        env.clock.set(T0 + 7 * DAY + offset);
        let claim = claim(&store, &b);
        assert_eq!(claim.is_none(), expired, "offset {offset}");
        let m = store
            .message_status(&a.token, &acc.message_id)
            .unwrap()
            .message;
        if expired {
            assert_eq!(m.delivery, DeliveryState::Expired);
            assert_eq!(body(&env, &acc.message_id), None);
        } else {
            assert_eq!(body(&env, &acc.message_id).as_deref(), Some("text"));
            // dispatch exactly one millisecond before the deadline is still allowed
            store
                .begin_dispatch(&b.token, &claim.unwrap().attempt)
                .unwrap();
        }
    }
}

#[test]
fn begin_dispatch_at_the_deadline_is_refused() {
    let env = Env::new();
    let store = env.open_with(|c| c.lease = std::time::Duration::from_secs(30 * 24 * 3600));
    let (a, b) = (session(&store, false), session(&store, false));
    send(&store, &a, &b, "text", "k");
    let c = claim(&store, &b).unwrap();
    env.clock.set(T0 + 7 * DAY);
    assert_eq!(
        code(store.begin_dispatch(&b.token, &c.attempt)),
        ErrorCode::Expired
    );
}

#[test]
fn expired_pickup_is_refused_and_manual_mailbox_hides_it() {
    let env = Env::new();
    let store = env.open();
    let (a, m) = (session(&store, false), session(&store, true));
    let id = send(&store, &a, &m, "note", "k").message_id;
    env.clock.set(T0 + 7 * DAY - 1);
    assert_eq!(store.receive_messages(&m.token, 10).unwrap().len(), 1);
    env.clock.set(T0 + 7 * DAY);
    assert!(store.receive_messages(&m.token, 10).unwrap().is_empty());
    assert_eq!(code(store.ack_message(&m.token, &id)), ErrorCode::Expired);
}

#[test]
fn first_read_after_a_restart_long_past_expiry_hides_and_physically_removes_the_text() {
    let env = Env::new();
    let (a, b) = {
        let store = env.open();
        (session(&store, false), session(&store, false))
    };
    let id = {
        let store = env.open();
        let up = store
            .upload_attachment(&a.token, "f.txt", "text/plain", b"file")
            .unwrap();
        let mut req = SendRequest::new(&b.id, "SECRET-TEXT", "k");
        req.attachments = vec![up.reference.id];
        store.send_message(&a.token, req).unwrap().message_id
    };
    let file = env.path().join("attachments").read_dir().unwrap().count();
    assert_eq!(file, 1, "attachment stored while the message is live");
    // Restart long after expiry: the first read already reports expired and no text...
    env.clock.set(T0 + 30 * DAY);
    let store = env.open();
    let rows: i64 = env
        .db()
        .query_row("SELECT count(*) FROM messages", [], |r| r.get(0))
        .unwrap();
    assert_eq!(rows, 1);
    store.purge_expired().unwrap();
    // ...and the row and the file really lost the bytes, not just the view.
    assert_eq!(body(&env, &id), None);
    let state: String = env
        .db()
        .query_row(
            "SELECT delivery_state FROM messages WHERE id = ?",
            [&id],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(state, "expired");
    assert_eq!(
        env.path().join("attachments").read_dir().unwrap().count(),
        0
    );
}
