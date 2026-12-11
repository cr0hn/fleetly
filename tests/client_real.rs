//! `bridge::client::Client` against the real server: the contract shapes, error mapping,
//! attachments with hash checks, version check and secret hygiene.

mod server_support;

use std::time::Duration;

use fleetly::bridge::client::{Activity, Client, ExecState, ReportKind, Turn};
use server_support::{Server, fresh};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

#[tokio::test]
async fn register_heartbeat_claim_dispatch_report_close_over_the_real_server() {
    let (_d, store, inst) = fresh();
    let srv = Server::start(store).await;
    let c = Client::new(&srv.url, &inst);
    let reg = c
        .register("claude", "m", "alias-a", "ext-a", &["wake_idle"])
        .await
        .unwrap();
    assert_eq!((reg.generation, reg.activation.as_str()), (1, "automatic"));
    assert!(reg.heartbeat_ms > 0 && reg.lease_ms > 0);
    assert!(
        !format!("{reg:?}").contains("fls_"),
        "debug must not print the token"
    );
    let s = reg.session();
    let hb = c.heartbeat(&s, "alias-a", Activity::Idle).await.unwrap();
    assert!(hb.lease_expires_at > 0);

    // The installation token is not a session credential.
    let (_, peer_tok) = srv.register(&inst, "peer", &[]).await;
    let sent = srv.send(&peer_tok, &s.session_id, "hello", "k1").await.1;
    let claim = c
        .claim(&s, Duration::from_secs(2), Activity::Idle)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(claim.message.text, "hello");
    assert_eq!(claim.message.kind, "task");
    assert_eq!(claim.message.from_alias, "alias-peer");
    assert_eq!(claim.message.depth, 1);
    let a = claim.attempt();
    assert!(!format!("{a:?} {claim:?}").contains("flv_"));
    let t = c.begin_dispatch(&s, &a).await.unwrap();
    assert!(!t.repeated && t.dispatch_deadline.is_some());
    assert!(c.begin_dispatch(&s, &a).await.unwrap().repeated);
    let k = ReportKind::Delivered {
        turn: Turn::Exclusive,
    };
    let r = c.report(&s, &a, "ev-1", &k).await.unwrap();
    assert_eq!(r.delivery, "delivered");
    let again = c.report(&s, &a, "ev-1", &k).await.unwrap();
    assert!(again.repeated);
    let ex = ReportKind::Execution {
        state: ExecState::Succeeded,
    };
    assert_eq!(
        c.report(&s, &a, "ev-2", &ex)
            .await
            .unwrap()
            .execution
            .as_deref(),
        Some("succeeded")
    );
    assert_eq!(sent["delivery"], "pending");

    // Idle claim with nothing to do: None.
    assert!(
        c.claim(&s, Duration::from_millis(100), Activity::Idle)
            .await
            .unwrap()
            .is_none()
    );
    c.close(&s).await.unwrap();
    let e = c
        .heartbeat(&s, "alias-a", Activity::Idle)
        .await
        .unwrap_err();
    assert!(e.needs_register(), "{e:?}");
    assert!(!e.retryable);
}

#[tokio::test]
async fn errors_carry_code_retryable_and_retry_after() {
    let (_d, store, inst) = fresh();
    let srv = Server::start(store).await;
    let c = Client::new(&srv.url, &inst);
    c.register("claude", "m", "a", "ext", &["wake_idle"])
        .await
        .unwrap();
    // A live lease is never displaced.
    let e = c
        .register("claude", "m", "a", "ext", &["wake_idle"])
        .await
        .unwrap_err();
    assert_eq!(e.code, "session_lease_held");
    assert!(
        e.retryable && e.retry_after_ms.is_some_and(|ms| ms > 0),
        "{e:?}"
    );
    // A wrong token is not retryable.
    let bad = Client::new(&srv.url, "flt_aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa");
    let e = bad
        .register("claude", "m", "a", "ext2", &[])
        .await
        .unwrap_err();
    assert_eq!(
        (e.code.as_str(), e.status, e.retryable),
        ("unauthenticated", 401, false)
    );
    // Nothing listening: synthesized `unavailable`, retryable, status 0.
    let dead = Client::new("http://127.0.0.1:1", &inst);
    let e = dead
        .register("claude", "m", "a", "ext3", &[])
        .await
        .unwrap_err();
    assert_eq!(
        (e.code.as_str(), e.status, e.retryable),
        ("unavailable", 0, true)
    );
}

#[tokio::test]
async fn attachments_round_trip_and_a_wrong_hash_is_refused() {
    let (_d, store, inst) = fresh();
    let srv = Server::start(store).await;
    let c = Client::new(&srv.url, &inst);
    let a = c
        .register("claude", "m", "a", "ea", &["wake_idle"])
        .await
        .unwrap()
        .session();
    let b = c
        .register("claude", "m", "b", "eb", &["wake_idle"])
        .await
        .unwrap()
        .session();
    c.heartbeat(&b, "b", Activity::Idle).await.unwrap();

    let up = c
        .upload(&a, "../../evil name.txt", "text/plain", b"payload".to_vec())
        .await
        .unwrap();
    assert_eq!(up.size, 7);
    c.tool(
        "send_message",
        &a,
        &serde_json::json!({
        "to_session_id": b.session_id, "text": "t", "idempotency_key": "k",
        "attachment_ids": [up.attachment_id]}),
    )
    .await
    .unwrap();
    let claim = c
        .claim(&b, Duration::from_secs(2), Activity::Idle)
        .await
        .unwrap()
        .unwrap();
    let dir = tempfile::tempdir().unwrap();
    let r = &claim.message.attachments[0];
    let path = c.download(&b, r, dir.path()).await.unwrap();
    assert_eq!(std::fs::read(&path).unwrap(), b"payload");
    assert!(
        path.starts_with(dir.path()),
        "name cannot escape the directory: {path:?}"
    );

    // Tampered metadata: the download is refused and nothing is left behind.
    let mut wrong = r.clone();
    wrong.sha256 = "0".repeat(64);
    let e = c
        .download(&b, &wrong, dir.path().join("x").as_path())
        .await
        .unwrap_err();
    assert_eq!(e.code, "bad_response");
    let left: Vec<_> = walk(&dir.path().join("x"));
    assert!(left.is_empty(), "partial file kept: {left:?}");
}

fn walk(p: &std::path::Path) -> Vec<std::path::PathBuf> {
    let mut v = vec![];
    if let Ok(rd) = std::fs::read_dir(p) {
        for e in rd.flatten() {
            let path = e.path();
            if path.is_dir() {
                v.extend(walk(&path));
            } else {
                v.push(path);
            }
        }
    }
    v
}

#[tokio::test]
async fn a_server_speaking_another_major_version_is_refused() {
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", l.local_addr().unwrap());
    tokio::spawn(async move {
        loop {
            let (mut s, _) = l.accept().await.unwrap();
            tokio::spawn(async move {
                let mut buf = [0u8; 4096];
                let _ = s.read(&mut buf).await;
                let body = r#"{"session_id":"x","generation":1,"session_token":"fls_x"}"#;
                let _ = s.write_all(format!("HTTP/1.1 200 OK\r\nfleetly-api-version: 2.0.0\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}", body.len()).as_bytes()).await;
            });
        }
    });
    let e = Client::new(&url, "flt_x")
        .register("claude", "m", "a", "e", &[])
        .await
        .unwrap_err();
    assert_eq!(e.code, "incompatible_api_version");
    assert!(!e.retryable);
}
