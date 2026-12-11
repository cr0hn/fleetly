//! Restart recovery over real HTTP: pending survives, dispatching becomes unknown.

mod server_support;

use serde_json::json;
use server_support::{ALL, Server, fresh, open};
use std::time::Duration;

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn restart_keeps_pending_and_marks_dispatching_unknown() {
    let (dir, store, inst) = fresh();
    let srv = Server::start(store).await;
    let (_a_id, a) = srv.register(&inst, "a", &ALL).await;
    let (b_id, b) = srv.register(&inst, "b", &ALL).await;
    let (_, first) = srv.send(&a, &b_id, "first", "k1").await;
    let c = srv.ok("claim", &b, json!({"wait_ms": 0})).await;
    let attempt = json!({"attempt_id": c["attempt"]["id"], "verifier": c["attempt"]["verifier"]});
    srv.ok("begin_dispatch", &b, attempt.clone()).await;
    let (_, second) = srv.send(&a, &b_id, "second", "k2").await;
    srv.stop().await;

    let srv = Server::start(open(dir.path())).await;
    let st = srv
        .ok(
            "tools/message_status",
            &a,
            json!({"message_id": first["message_id"]}),
        )
        .await;
    assert_eq!(
        (st["delivery"].as_str(), st["reason"].as_str()),
        (Some("unknown"), Some("server_restart"))
    );
    let st = srv
        .ok(
            "tools/message_status",
            &a,
            json!({"message_id": second["message_id"]}),
        )
        .await;
    assert_eq!(st["delivery"], "pending");

    // A late report of the same attempt still records delivery.
    let mut rep = attempt;
    rep["event_id"] = json!("late");
    rep["kind"] = json!("delivered");
    rep["turn"] = json!("exclusive");
    assert_eq!(srv.ok("report", &b, rep).await["delivery"], "delivered");

    // The pending task is still claimable after the restart; the unknown one is never resent.
    let c = srv
        .ok("claim", &b, json!({"wait_ms": 0, "activity": "idle"}))
        .await;
    assert_eq!(c["message"]["id"], second["message_id"]);
    assert_eq!(c["message"]["text"], "second");
    tokio::time::sleep(Duration::from_millis(10)).await;
    srv.stop().await;
}
