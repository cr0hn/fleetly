mod common;

use common::*;
use fleetly::domain::ErrorCode;
use fleetly::store::SendRequest;

fn files(env: &Env) -> usize {
    env.path().join("attachments").read_dir().unwrap().count()
}

#[test]
fn defaults_refuse_a_big_text_and_too_many_attachments_and_write_nothing() {
    let env = Env::new();
    let store = env.open();
    let (a, b) = (session(&store, false), session(&store, false));
    let text = "x".repeat(256 * 1024 + 1);
    assert_eq!(
        code(store.send_message(&a.token, SendRequest::new(&b.id, &text, "k1"))),
        ErrorCode::PayloadTooLarge
    );
    let mut req = SendRequest::new(&b.id, "x", "k2");
    for i in 0..11u8 {
        let up = store
            .upload_attachment(&a.token, "f", "x/y", &[i; 4])
            .unwrap();
        req.attachments.push(up.reference.id);
    }
    assert_eq!(
        code(store.send_message(&a.token, req.clone())),
        ErrorCode::PayloadTooLarge
    );
    req.attachments.truncate(10);
    store.send_message(&a.token, req).unwrap();
    // Text of exactly 256 KiB is fine; one byte more was refused above, before any write.
    let ok = "x".repeat(256 * 1024);
    store
        .send_message(&a.token, SendRequest::new(&b.id, &ok, "k3"))
        .unwrap();
    let n: i64 = env
        .db()
        .query_row("SELECT count(*) FROM messages", [], |r| r.get(0))
        .unwrap();
    assert_eq!(n, 2, "only the two accepted messages exist");
}

#[test]
fn total_attachment_bytes_are_capped_per_message() {
    let env = Env::new();
    let store = env.open_with(|c| c.max_total_attachment_bytes = 8);
    let (a, b) = (session(&store, false), session(&store, false));
    let mut req = SendRequest::new(&b.id, "x", "k");
    for n in [5u8, 6] {
        req.attachments.push(
            store
                .upload_attachment(&a.token, "f", "x/y", &[n; 5])
                .unwrap()
                .reference
                .id,
        );
    }
    assert_eq!(
        code(store.send_message(&a.token, req)),
        ErrorCode::PayloadTooLarge
    );
    assert_eq!(
        files(&env),
        2,
        "uploads stay staged until their hour is over"
    );
    env.clock.advance_ms(HOUR);
    store.purge_expired().unwrap();
    assert_eq!(
        files(&env),
        0,
        "unreferenced uploads are deleted after an hour"
    );
}

#[test]
fn a_single_attachment_over_25_mb_is_refused_at_upload() {
    let env = Env::new();
    let store = env.open();
    let a = session(&store, false);
    let big = vec![0u8; 25 * 1024 * 1024 + 1];
    assert_eq!(
        code(store.upload_attachment(&a.token, "f", "x/y", &big)),
        ErrorCode::PayloadTooLarge
    );
    assert_eq!(files(&env), 0);
    assert_eq!(
        code(store.upload_attachment(&a.token, "", "x/y", b"x")),
        ErrorCode::InvalidRequest
    );
}
