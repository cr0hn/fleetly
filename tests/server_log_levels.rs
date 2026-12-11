//! Heartbeats and successful claims log at debug; other requests and errors stay at info.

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

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn heartbeat_and_claim_requests_are_not_logged_at_info() {
    let cap = Capture::default();
    let writer = cap.clone();
    tracing_subscriber::fmt()
        .json()
        .with_max_level(tracing::Level::INFO)
        .with_writer(move || writer.clone())
        .init();
    let (_dir, store, inst) = fresh();
    let srv = Server::start(store).await;
    let (_id, tok) = srv.register(&inst, "a", &ALL).await; // register + heartbeat
    srv.post("claim", &tok, json!({"wait_ms": 0})).await; // 204
    srv.post("claim", "fls_bad", json!({})).await; // an error
    srv.stop().await;
    let logs = String::from_utf8(cap.0.lock().unwrap().clone()).unwrap();
    assert!(
        logs.contains("/v1/register"),
        "other requests stay at info: {logs}"
    );
    assert!(logs.contains("\"status\":401"), "errors stay at info");
    assert!(!logs.contains("/v1/heartbeat"), "heartbeat is debug");
    assert!(
        logs.lines()
            .filter(|l| l.contains("/v1/claim"))
            .all(|l| l.contains("\"status\":401")),
        "a successful claim is debug, a refused one info: {logs}"
    );
}
