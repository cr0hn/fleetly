//! Captured logs never contain message text, attachment bytes, tokens or verifiers.

mod server_support;

use serde_json::json;
use server_support::{ALL, Server, fresh};
use std::io::Write;
use std::sync::{Arc, Mutex};

#[derive(Clone, Default)]
struct Capture(Arc<Mutex<Vec<u8>>>);

impl Write for Capture {
    fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(b);
        Ok(b.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn logs_carry_no_content_or_secrets() {
    let cap = Capture::default();
    let writer = cap.clone();
    tracing_subscriber::fmt()
        .json()
        .with_max_level(tracing::Level::TRACE)
        .with_writer(move || writer.clone())
        .init();

    let (_dir, store, inst) = fresh();
    let srv = Server::start(store).await;
    let (_a_id, a) = srv.register(&inst, "a", &ALL).await;
    let (b_id, b) = srv.register(&inst, "b", &ALL).await;
    let secret_text = "SECRET-TASK-TEXT-6b1f";
    let (_, sent) = srv.send(&a, &b_id, secret_text, "k1").await;
    let c = srv.ok("claim", &b, json!({"wait_ms": 0})).await;
    let verifier = c["attempt"]["verifier"].as_str().unwrap().to_owned();
    let attempt = json!({"attempt_id": c["attempt"]["id"], "verifier": verifier});
    srv.ok("begin_dispatch", &b, attempt.clone()).await;
    let mut rep = attempt;
    rep["event_id"] = json!("e1");
    rep["kind"] = json!("delivered");
    rep["turn"] = json!("exclusive");
    srv.ok("report", &b, rep).await;
    srv.ok(
        "tools/reply_message",
        &b,
        json!({"in_reply_to": sent["message_id"], "text": "SECRET-REPLY-TEXT-9c2e", "idempotency_key": "r"}),
    )
    .await;
    let up = srv
        .http
        .post(format!("{}/v1/attachments?name=SECRET-NAME.txt", srv.url))
        .bearer_auth(&a)
        .body("SECRET-ATTACHMENT-BYTES")
        .send()
        .await
        .unwrap();
    assert_eq!(up.status(), 201);
    // Errors too: a rejected body and a bad token.
    srv.send(
        &a,
        &b_id,
        &format!("SECRET-BIG-{}", "z".repeat(300 * 1024)),
        "k2",
    )
    .await;
    srv.post("claim", "fls_SECRET-BAD-TOKEN", json!({})).await;
    srv.stop().await;

    let logs = String::from_utf8(cap.0.lock().unwrap().clone()).unwrap();
    assert!(logs.contains("\"request\""), "request lines are logged");
    for needle in [
        secret_text,
        "SECRET-REPLY-TEXT",
        "SECRET-ATTACHMENT-BYTES",
        "SECRET-NAME",
        "SECRET-BIG",
        "SECRET-BAD-TOKEN",
        inst.as_str(),
        a.as_str(),
        b.as_str(),
        verifier.as_str(),
        "fls_",
        "flt_",
        "flv_",
    ] {
        assert!(!logs.contains(needle), "logs leak {needle}");
    }
}
