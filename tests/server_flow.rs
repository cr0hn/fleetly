//! End-to-end wiring over real HTTP: auth, delivery flow, long-poll wake-ups, limits.

mod server_support;

use serde_json::json;
use server_support::{ALL, Server, code, fresh};
use std::time::{Duration, Instant};

/// Bound for "promptly": far below the 5 s fallback recheck, so only a wake-up meets it.
const WAKE_BOUND: Duration = Duration::from_millis(1000);

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn full_flow_with_long_poll_wake_ups() {
    let (_dir, store, inst) = fresh();
    let srv = Server::start(store).await;
    let (a_id, a) = srv.register(&inst, "a", &ALL).await;
    let (b_id, b) = srv.register(&inst, "b", &ALL).await;

    // Health and headers.
    let r = srv
        .http
        .get(format!("{}/readyz", srv.url))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    let r = srv
        .http
        .post(format!("{}/v1/claim", srv.url))
        .bearer_auth(&b)
        .json(&json!({"wait_ms": 0}))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 204);
    assert_eq!(r.headers()["fleetly-api-version"], "1.0.0-draft");
    assert!(r.headers().contains_key("fleetly-request-id"));

    // B waits; A's send wakes it well before the fallback recheck.
    let waiter = {
        let (url, b) = (srv.url.clone(), b.clone());
        tokio::spawn(async move {
            let t = Instant::now();
            let r = reqwest::Client::new()
                .post(format!("{url}/v1/claim"))
                .bearer_auth(b)
                .json(&json!({"wait_ms": 25000, "activity": "idle"}))
                .send()
                .await
                .unwrap();
            let status = r.status().as_u16();
            (status, r.json::<serde_json::Value>().await.unwrap(), t)
        })
    };
    tokio::time::sleep(Duration::from_millis(300)).await;
    let sent_at = Instant::now();
    let (s, sent) = srv.send(&a, &b_id, "review the diff", "k1").await;
    assert_eq!(s, 200, "{sent}");
    assert_eq!(
        (sent["activation"].as_str(), sent["depth"].as_i64()),
        (Some("automatic"), Some(1))
    );
    let (status, claimed, _) = waiter.await.unwrap();
    assert_eq!(status, 200);
    assert!(
        sent_at.elapsed() < WAKE_BOUND,
        "claim woke after {:?}",
        sent_at.elapsed()
    );
    let task_id = sent["message_id"].as_str().unwrap();
    assert_eq!(claimed["message"]["id"], task_id);
    assert_eq!(claimed["message"]["text"], "review the diff");
    assert_eq!(claimed["message"]["from_session_id"], a_id.as_str());
    let attempt = json!({
        "attempt_id": claimed["attempt"]["id"],
        "verifier": claimed["attempt"]["verifier"],
    });

    // Duplicate send is idempotent; a changed one conflicts.
    let (_, dup) = srv.send(&a, &b_id, "review the diff", "k1").await;
    assert_eq!(
        (dup["duplicate"].as_bool(), dup["message_id"].as_str()),
        (Some(true), Some(task_id))
    );
    let (s, v) = srv.send(&a, &b_id, "other", "k1").await;
    assert_eq!((s, code(&v)), (409, "idempotency_conflict"));

    // Dispatch and report.
    let d = srv.ok("begin_dispatch", &b, attempt.clone()).await;
    assert_eq!(
        (d["delivery"].as_str(), d["repeated"].as_bool()),
        (Some("dispatching"), Some(false))
    );
    assert!(d["dispatch_deadline"].as_i64().is_some());
    let d = srv.ok("begin_dispatch", &b, attempt.clone()).await;
    assert_eq!(d["repeated"], true);
    let mut rep = attempt.clone();
    rep["event_id"] = json!("e1");
    rep["kind"] = json!("delivered");
    rep["turn"] = json!("exclusive");
    let r = srv.ok("report", &b, rep.clone()).await;
    assert_eq!(
        (r["delivery"].as_str(), r["execution"].as_str()),
        (Some("delivered"), Some("unobserved"))
    );
    assert_eq!(srv.ok("report", &b, rep).await["repeated"], true);

    // A waits for the reply; B's reply wakes A's claim promptly.
    let waiter = {
        let (url, a) = (srv.url.clone(), a.clone());
        tokio::spawn(async move {
            reqwest::Client::new()
                .post(format!("{url}/v1/claim"))
                .bearer_auth(a)
                .json(&json!({"wait_ms": 25000}))
                .send()
                .await
                .unwrap()
                .json::<serde_json::Value>()
                .await
                .unwrap()
        })
    };
    tokio::time::sleep(Duration::from_millis(300)).await;
    let replied_at = Instant::now();
    let r = srv
        .ok(
            "tools/reply_message",
            &b,
            json!({"in_reply_to": task_id, "text": "LGTM", "idempotency_key": "r1"}),
        )
        .await;
    let got = waiter.await.unwrap();
    assert!(
        replied_at.elapsed() < WAKE_BOUND,
        "reply woke after {:?}",
        replied_at.elapsed()
    );
    assert_eq!(got["message"]["kind"], "reply");
    assert_eq!(got["message"]["in_reply_to"], task_id);
    assert_eq!(got["message"]["id"], r["reply_id"]);

    // Status: sender sees the reply text, both see the state.
    let st = srv
        .ok("tools/message_status", &a, json!({"message_id": task_id}))
        .await;
    assert_eq!(
        (st["delivery"].as_str(), st["reply"]["text"].as_str()),
        (Some("delivered"), Some("LGTM"))
    );
    let st = srv
        .ok("tools/message_status", &b, json!({"message_id": task_id}))
        .await;
    assert!(
        st["reply"]["text"].is_null(),
        "recipient never sees the reply text"
    );

    // Discovery.
    let l = srv
        .ok("tools/list_sessions", &a, json!({"alias": "ALIAS-B"}))
        .await;
    assert_eq!(l["sessions"][0]["session_id"], b_id.as_str());
    assert_eq!(l["sessions"][0]["is_self"], false);
    assert_eq!(l["sessions"][0]["presence"], "online");

    srv.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn impersonation_and_bad_credentials_are_rejected() {
    let (dir, store, inst) = fresh();
    let other = store.create_installation("other").unwrap();
    let srv = Server::start(store).await;
    let (_a_id, a) = srv.register(&inst, "a", &ALL).await;
    let (b_id, b) = srv.register(&inst, "b", &ALL).await;
    let (_c_id, c) = srv.register(&inst, "c", &ALL).await;
    let (_, sent) = srv.send(&a, &b_id, "secret work", "k1").await;
    let task = sent["message_id"].as_str().unwrap().to_owned();

    // No token, malformed token, wrong kind of token.
    let r = srv
        .http
        .post(format!("{}/v1/claim", srv.url))
        .json(&json!({}))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 401);
    let (s, v) = srv.post("claim", "fls_short", json!({"wait_ms": 0})).await;
    assert_eq!((s, code(&v)), (401, "unauthenticated"));
    let (s, v) = srv.post("claim", &inst, json!({"wait_ms": 0})).await;
    assert_eq!(
        (s, code(&v)),
        (401, "unauthenticated"),
        "installation token on a session endpoint"
    );
    let (s, v) = srv
        .post("register", &b, json!({"harness": "omp", "machine": "m", "alias": "x", "external_id": "z", "capabilities": []}))
        .await;
    assert_eq!(
        (s, code(&v)),
        (401, "unauthenticated"),
        "session token on register"
    );
    let forged = format!("fls_{}", "A".repeat(43));
    let (s, v) = srv.post("claim", &forged, json!({"wait_ms": 0})).await;
    assert_eq!((s, code(&v)), (401, "unauthenticated"));

    // B claims; C tries to drive B's attempt with B's attempt id and verifier.
    let claimed = srv.ok("claim", &b, json!({"wait_ms": 0})).await;
    let attempt =
        json!({"attempt_id": claimed["attempt"]["id"], "verifier": claimed["attempt"]["verifier"]});
    let (s, v) = srv.post("begin_dispatch", &c, attempt.clone()).await;
    assert_eq!((s, code(&v)), (409, "stale_claim"));
    let mut wrong = attempt.clone();
    wrong["verifier"] = json!(format!("flv_{}", "x".repeat(43)));
    let (s, v) = srv.post("begin_dispatch", &b, wrong).await;
    assert_eq!((s, code(&v)), (409, "stale_claim"), "wrong verifier");

    // C cannot see, reply to or acknowledge someone else's task.
    let (s, v) = srv
        .post("tools/message_status", &c, json!({"message_id": task}))
        .await;
    assert_eq!((s, code(&v)), (404, "unavailable_or_forbidden"));
    let (s, v) = srv
        .post(
            "tools/reply_message",
            &c,
            json!({"in_reply_to": task, "text": "fake", "idempotency_key": "x"}),
        )
        .await;
    assert_eq!((s, code(&v)), (404, "unavailable_or_forbidden"));
    let (s, v) = srv
        .post("tools/ack_message", &c, json!({"message_id": task}))
        .await;
    assert_eq!((s, code(&v)), (404, "unavailable_or_forbidden"));

    // A sender id in the body is not a field: the sender comes from the token.
    let (s, v) = srv
        .post("tools/send_message", &c, json!({"to_session_id": b_id, "text": "x", "idempotency_key": "y", "from_session_id": "a"}))
        .await;
    assert_eq!((s, code(&v)), (400, "invalid_request"));

    // Attachment of a task to B is not downloadable by C.
    let up = srv
        .http
        .post(format!("{}/v1/attachments?name=a.txt", srv.url))
        .bearer_auth(&a)
        .header("content-type", "text/plain")
        .body("attachment bytes")
        .send()
        .await
        .unwrap();
    assert_eq!(up.status(), 201);
    let up: serde_json::Value = up.json().await.unwrap();
    let att = up["attachment_id"].as_str().unwrap();
    let (s, _) = srv
        .post("tools/send_message", &a, json!({"to_session_id": b_id, "text": "with file", "idempotency_key": "k2", "attachment_ids": [att]}))
        .await;
    assert_eq!(s, 200);
    let get = |tok: String| {
        let (http, url) = (
            srv.http.clone(),
            format!("{}/v1/attachments/{att}", srv.url),
        );
        async move { http.get(url).bearer_auth(tok).send().await.unwrap() }
    };
    assert_eq!(get(c.clone()).await.status(), 404);
    let ok = get(b.clone()).await;
    assert_eq!(ok.status(), 200);
    assert_eq!(ok.headers()["x-content-type-options"], "nosniff");
    assert_eq!(ok.bytes().await.unwrap().as_ref(), b"attachment bytes");

    // A browser origin is refused even with a valid token.
    let r = srv
        .http
        .post(format!("{}/v1/tools/list_sessions", srv.url))
        .bearer_auth(&a)
        .header("origin", "https://evil.example")
        .json(&json!({}))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 400);

    // A rebind supersedes the old token: stale_generation.
    let (s, v) = srv.post("close", &b, json!({})).await;
    assert_eq!(s, 204, "{v}");
    let (s, v) = srv.post("claim", &b, json!({"wait_ms": 0})).await;
    assert_eq!((s, code(&v)), (409, "stale_generation"));
    // A closed session may rebind: the task is accepted, waits, and the sender sees why.
    let (s, v) = srv.send(&a, &b_id, "to a closed session", "kc").await;
    assert_eq!(
        (s, v["wait_reason"].as_str()),
        (200, Some("target_offline")),
        "{v}"
    );
    let st = srv
        .ok(
            "tools/message_status",
            &a,
            json!({"message_id": v["message_id"]}),
        )
        .await;
    assert_eq!(
        (st["delivery"].as_str(), st["wait_reason"].as_str()),
        (Some("pending"), Some("target_offline")),
        "{st}"
    );

    // A session of a revoked installation never comes back: refused like an unknown one.
    let (d_id, _d) = srv.register(&other, "d", &ALL).await;
    srv.stop().await;
    let store = server_support::open(dir.path());
    store.revoke_installation("other").unwrap();
    let srv = Server::start(store).await;
    let (s, v) = srv.send(&a, &d_id, "to a revoked session", "kr").await;
    assert_eq!((s, code(&v)), (404, "unavailable_or_forbidden"));

    srv.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn limits_quota_and_error_envelope() {
    let (_dir, store, inst) = fresh();
    let srv = Server::start(store).await;
    let (_a_id, a) = srv.register(&inst, "a", &ALL).await;
    let (b_id, _b) = srv.register(&inst, "b", &ALL).await;

    // JSON body over 1 MiB.
    let big = "x".repeat(1024 * 1024 + 10);
    let (s, v) = srv.send(&a, &b_id, &big, "big").await;
    assert_eq!((s, code(&v)), (413, "payload_too_large"));
    assert_eq!(v["error"]["retryable"], false);
    assert!(
        v["error"]["request_id"]
            .as_str()
            .is_some_and(|r| !r.is_empty())
    );
    // Over 1 MiB with a small text: only the request size limit catches it.
    let (s, v) = srv
        .post("tools/send_message", &a, json!({"to_session_id": b_id, "text": "t", "idempotency_key": "p", "parent_id": "p".repeat(1024 * 1024)}))
        .await;
    assert_eq!((s, code(&v)), (413, "payload_too_large"));
    // Text over 256 KiB inside a valid body.
    let (s, v) = srv
        .send(&a, &b_id, &"y".repeat(256 * 1024 + 1), "text")
        .await;
    assert_eq!((s, code(&v)), (413, "payload_too_large"));
    // Attachment over 25 MB, refused from Content-Length.
    let r = srv
        .http
        .post(format!("{}/v1/attachments?name=big.bin", srv.url))
        .bearer_auth(&a)
        .body(vec![0u8; 25 * 1024 * 1024 + 1])
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 413);

    // Unknown field and bad values.
    let (s, v) = srv.post("claim", &a, json!({"wait_ms": 30001})).await;
    assert_eq!((s, code(&v)), (400, "invalid_request"));
    let (s, v) = srv
        .post(
            "heartbeat",
            &a,
            json!({"alias": "a", "activity": "sleeping"}),
        )
        .await;
    assert_eq!((s, code(&v)), (400, "invalid_request"));
    let r = srv
        .http
        .get(format!("{}/v1/nope", srv.url))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 404);

    // Quota: 20 tasks per hour from A to B.
    for i in 0..20 {
        let (s, v) = srv.send(&a, &b_id, "t", &format!("q{i}")).await;
        assert_eq!(s, 200, "{v}");
    }
    let (s, v) = srv.send(&a, &b_id, "t", "q20").await;
    assert_eq!((s, code(&v)), (429, "quota_exceeded"));
    assert_eq!(v["error"]["retryable"], true);
    assert!(
        v["error"]["retry_after_ms"]
            .as_i64()
            .is_some_and(|ms| ms > 0)
    );

    srv.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn register_does_not_displace_a_live_lease() {
    let (_dir, store, inst) = fresh();
    let srv = Server::start(store).await;
    srv.register(&inst, "a", &ALL).await;
    let (s, v) = srv
        .post("register", &inst, json!({"harness": "omp", "machine": "m1", "alias": "x", "external_id": "a", "capabilities": []}))
        .await;
    assert_eq!((s, code(&v)), (409, "session_lease_held"));
    assert_eq!(v["error"]["retryable"], true);
    assert!(
        v["error"]["retry_after_ms"]
            .as_i64()
            .is_some_and(|ms| ms > 0)
    );
    srv.stop().await;
}
