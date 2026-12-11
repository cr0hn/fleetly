//! Authentication comes before body validation on every authenticated route.

mod server_support;

use serde_json::json;
use server_support::{Server, code, fresh};

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_unknown_token_is_401_before_any_body_or_query_check() {
    let (_dir, store, _inst) = fresh();
    let srv = Server::start(store).await;
    let bogus_session = format!("fls_{}", "A".repeat(43));
    let bogus_install = format!("flt_{}", "A".repeat(43));
    // Bodies that would each fail validation (unknown field, bad enum, wrong type).
    let bad = json!({"nonsense": 1, "mode": "zzz", "activity": 7});
    for path in [
        "heartbeat",
        "close",
        "claim",
        "release",
        "begin_dispatch",
        "report",
        "tools/list_sessions",
        "tools/send_message",
        "tools/message_status",
        "tools/reply_message",
        "tools/receive_messages",
        "tools/ack_message",
        "tools/session_mode",
        "attachments",
    ] {
        let (status, v) = srv.post(path, &bogus_session, bad.clone()).await;
        assert_eq!((status, code(&v)), (401, "unauthenticated"), "{path}");
    }
    let (status, v) = srv.post("register", &bogus_install, bad.clone()).await;
    assert_eq!((status, code(&v)), (401, "unauthenticated"), "register");
    // The attachment download and a malformed token are 401 too.
    let r = srv
        .http
        .get(format!("{}/v1/attachments/anything", srv.url))
        .bearer_auth(&bogus_session)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status().as_u16(), 401, "download");
    let (status, _) = srv.post("tools/send_message", "garbage", bad).await;
    assert_eq!(status, 401);
    srv.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_real_token_still_gets_400_for_a_bad_body() {
    let (_dir, store, inst) = fresh();
    let srv = Server::start(store).await;
    let (_id, tok) = srv.register(&inst, "a", &["wake_idle"]).await;
    let (status, v) = srv
        .post("tools/send_message", &tok, json!({"nonsense": 1}))
        .await;
    assert_eq!((status, code(&v)), (400, "invalid_request"));
    srv.stop().await;
}
