//! A long-poll whose client goes away ends on the server: nothing keeps waiting.

mod server_support;

use serde_json::json;
use server_support::{ALL, Server, fresh};
use std::time::{Duration, Instant};

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn abandoned_long_polls_do_not_leak() {
    let (_dir, store, inst) = fresh();
    let srv = Server::start(store).await;
    let (_b_id, b) = srv.register(&inst, "b", &ALL).await;
    for _ in 0..5 {
        let r = reqwest::Client::builder()
            .timeout(Duration::from_millis(300))
            .build()
            .unwrap()
            .post(format!("{}/v1/claim", srv.url))
            .bearer_auth(&b)
            .json(&json!({"wait_ms": 25000}))
            .send()
            .await;
        assert!(r.unwrap_err().is_timeout());
    }
    let t = Instant::now();
    loop {
        let waiting = srv.metric("fleetly_claims_waiting").await.unwrap_or(0.0);
        if waiting == 0.0 {
            break;
        }
        assert!(
            t.elapsed() < Duration::from_secs(3),
            "{waiting} claims still waiting"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    // Shutdown also ends a live long-poll at once instead of waiting it out.
    let pending = {
        let (url, b) = (srv.url.clone(), b.clone());
        tokio::spawn(async move {
            reqwest::Client::new()
                .post(format!("{url}/v1/claim"))
                .bearer_auth(b)
                .json(&json!({"wait_ms": 25000}))
                .send()
                .await
                .unwrap()
                .status()
        })
    };
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(
        srv.metric("fleetly_claims_waiting").await,
        Some(1.0),
        "the gauge sees a live wait"
    );
    let t = Instant::now();
    srv.stop().await;
    assert_eq!(pending.await.unwrap(), 204);
    assert!(t.elapsed() < Duration::from_secs(2));
}
