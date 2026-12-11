//! Unit tests against a fake app-server speaking the same WebSocket-over-unix JSON-RPC.

use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio::net::UnixListener;
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::Message;

use super::*;

struct Reply {
    result: Value,
    /// Extra messages pushed after the response (notifications, server requests).
    push: Vec<Value>,
}

fn ok(result: Value) -> Option<Reply> {
    Some(Reply {
        result,
        push: vec![],
    })
}

type Log = Arc<Mutex<Vec<(String, Value)>>>;

async fn accept(listener: &UnixListener) -> WebSocketStream<tokio::net::UnixStream> {
    let (s, _) = listener.accept().await.unwrap();
    tokio_tungstenite::accept_hdr_async(
        s,
        |r: &tokio_tungstenite::tungstenite::handshake::server::Request, resp| {
            assert_eq!(r.uri().path(), "/");
            Ok(resp)
        },
    )
    .await
    .unwrap()
}

async fn write_frame(ws: &mut WebSocketStream<tokio::net::UnixStream>, text: &str) {
    ws.send(Message::text(text)).await.unwrap();
}

/// Starts a fake server; `handler(method, params)` returning `None` drops the connection.
async fn fake_server(
    mut handler: impl FnMut(&str, &Value) -> Option<Reply> + Send + 'static,
) -> (tempfile::TempDir, PathBuf, Log) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("s.sock");
    let listener = UnixListener::bind(&path).unwrap();
    let log: Log = Arc::default();
    let log2 = log.clone();
    tokio::spawn(async move {
        let mut s = accept(&listener).await;
        loop {
            let Some(Ok(m)) = s.next().await else { return };
            let Message::Text(p) = m else { continue };
            let msg: Value = serde_json::from_str(p.as_str()).unwrap();
            let Some(method) = msg["method"].as_str() else {
                continue;
            };
            log2.lock()
                .unwrap()
                .push((method.to_owned(), msg["params"].clone()));
            if msg.get("id").is_none() {
                continue;
            }
            match handler(method, &msg["params"]) {
                None => return,
                Some(r) => {
                    write_frame(
                        &mut s,
                        &json!({"id": msg["id"], "result": r.result}).to_string(),
                    )
                    .await;
                    for m in r.push {
                        write_frame(&mut s, &m.to_string()).await;
                    }
                }
            }
        }
    });
    (dir, path, log)
}

fn thread(status: Value, name: Value, ephemeral: bool) -> Value {
    json!({"thread": {"id": "t1", "name": name, "cwd": "/work/proj", "ephemeral": ephemeral, "status": status}})
}

fn turn(id: &str, status: &str, items: Value) -> Value {
    json!({"id": id, "status": status, "items": items, "error": null})
}

fn user(client_id: &str) -> Value {
    json!({"type": "userMessage", "id": "u", "clientId": client_id, "content": []})
}

fn agent(text: &str, phase: &str) -> Value {
    json!({"type": "agentMessage", "id": "a", "text": text, "phase": phase})
}

fn count(log: &Log, method: &str) -> usize {
    log.lock()
        .unwrap()
        .iter()
        .filter(|(m, _)| m == method)
        .count()
}

#[tokio::test]
async fn handshake_then_lists_only_real_threads_with_alias() {
    let (_d, path, log) = fake_server(|m, p| match m {
        "initialize" => ok(json!({})),
        "thread/loaded/list" => ok(json!({"data": ["t1", "helper"]})),
        "thread/read" if p["threadId"] == "t1" => {
            ok(thread(json!({"type": "idle"}), json!("Fix bug"), false))
        }
        "thread/read" => ok(thread(json!({"type": "idle"}), Value::Null, true)),
        _ => None,
    })
    .await;
    let client = CodexClient::connect_socket(&path).await.unwrap();
    let threads = client.threads().await.unwrap();
    assert_eq!(threads.len(), 1);
    assert_eq!(threads[0].alias("mac"), "Fix bug");
    assert_eq!(threads[0].activity, Activity::Idle);
    let methods: Vec<_> = log.lock().unwrap().iter().map(|(m, _)| m.clone()).collect();
    assert_eq!(&methods[..2], ["initialize", "initialized"]);
    assert_eq!(
        log.lock().unwrap()[0].1["capabilities"]["experimentalApi"],
        true
    );
}

#[test]
fn alias_falls_back_to_machine_harness_folder() {
    let t = ThreadInfo {
        id: "x".into(),
        name: Some("  ".into()),
        cwd: "/a/b/proj".into(),
        activity: Activity::Idle,
        started: false,
    };
    assert_eq!(t.alias("mac"), "mac/codex/proj");
}

#[tokio::test]
async fn busy_states_map_to_activity() {
    let (_d, path, _l) = fake_server(|m, _| match m {
        "initialize" => ok(json!({})),
        _ => ok(thread(
            json!({"type": "active", "activeFlags": ["waitingOnApproval"]}),
            Value::Null,
            false,
        )),
    })
    .await;
    let c = CodexClient::connect_socket(&path).await.unwrap();
    assert_eq!(
        c.session("t1").info().await.unwrap().activity,
        Activity::WaitingOnUser
    );
}

/// Fake whose thread is idle until `turn/start`, then shows the user message.
async fn idle_then_started() -> (tempfile::TempDir, PathBuf, Log) {
    let started = Arc::new(Mutex::new(false));
    fake_server(move |m, p| match m {
        "initialize" => ok(json!({})),
        "thread/read" => ok(thread(json!({"type": "idle"}), Value::Null, false)),
        "turn/start" => {
            assert_eq!(p["input"][0]["text"], "do it");
            *started.lock().unwrap() = true;
            ok(json!({"turn": {"id": "turn-1", "status": "inProgress", "items": []}}))
        }
        "thread/turns/list" if *started.lock().unwrap() => {
            ok(json!({"data": [turn("turn-1", "inProgress", json!([user("msg-1")]))]}))
        }
        "thread/turns/list" => ok(json!({"data": []})),
        _ => None,
    })
    .await
}

#[tokio::test]
async fn deliver_on_idle_starts_turn_without_overrides_and_confirms() {
    let (_d, path, log) = idle_then_started().await;
    let s = CodexClient::connect_socket(&path)
        .await
        .unwrap()
        .session("t1");
    let ev = s
        .deliver("do it", DeliveryMode::Queue, "msg-1")
        .await
        .unwrap();
    assert_eq!(ev.outcome, DeliveryOutcome::Started);
    assert_eq!(ev.turn_id.as_deref(), Some("turn-1"));
    assert!(ev.confirmed_in_history);
    let params = log
        .lock()
        .unwrap()
        .iter()
        .find(|(m, _)| m == "turn/start")
        .unwrap()
        .1
        .clone();
    assert_eq!(params["clientUserMessageId"], "msg-1");
    let keys: Vec<_> = params.as_object().unwrap().keys().cloned().collect();
    for forbidden in [
        "model",
        "cwd",
        "approvalPolicy",
        "sandboxPolicy",
        "effort",
        "personality",
    ] {
        assert!(
            !keys.contains(&forbidden.to_owned()),
            "override {forbidden} must not be sent"
        );
    }
}

#[tokio::test]
async fn same_message_id_is_not_delivered_twice() {
    let (_d, path, log) = fake_server(|m, _| match m {
        "initialize" => ok(json!({})),
        "thread/turns/list" => {
            ok(json!({"data": [turn("turn-9", "completed", json!([user("msg-1")]))]}))
        }
        _ => None,
    })
    .await;
    let s = CodexClient::connect_socket(&path)
        .await
        .unwrap()
        .session("t1");
    let ev = s
        .deliver("again", DeliveryMode::Queue, "msg-1")
        .await
        .unwrap();
    assert_eq!(ev.outcome, DeliveryOutcome::AlreadyDelivered);
    assert_eq!(ev.turn_id.as_deref(), Some("turn-9"));
    assert_eq!(count(&log, "turn/start"), 0);
}

async fn busy_server() -> (tempfile::TempDir, PathBuf, Log) {
    fake_server(|m, p| match m {
        "initialize" => ok(json!({})),
        "thread/read" => ok(thread(
            json!({"type": "active", "activeFlags": []}),
            Value::Null,
            false,
        )),
        "thread/turns/list" => {
            ok(json!({"data": [turn("turn-7", "inProgress", json!([user("old")]))]}))
        }
        "turn/steer" => {
            assert_eq!(p["expectedTurnId"], "turn-7");
            ok(json!({"turnId": "turn-7"}))
        }
        _ => None,
    })
    .await
}

#[tokio::test]
async fn queue_mode_on_busy_thread_sends_nothing() {
    let (_d, path, log) = busy_server().await;
    let s = CodexClient::connect_socket(&path)
        .await
        .unwrap()
        .session("t1");
    let ev = s.deliver("x", DeliveryMode::Queue, "m2").await.unwrap();
    assert_eq!(ev.outcome, DeliveryOutcome::Busy);
    assert_eq!(count(&log, "turn/start") + count(&log, "turn/steer"), 0);
}

#[tokio::test]
async fn steer_mode_targets_the_active_turn() {
    let (_d, path, log) = busy_server().await;
    let s = CodexClient::connect_socket(&path)
        .await
        .unwrap()
        .session("t1");
    let ev = s.deliver("x", DeliveryMode::Steer, "m2").await.unwrap();
    assert_eq!(ev.outcome, DeliveryOutcome::Steered);
    assert_eq!(ev.turn_id.as_deref(), Some("turn-7"));
    assert!(!ev.confirmed_in_history, "fake history never shows m2");
    assert_eq!(count(&log, "turn/steer"), 1);
}

#[tokio::test]
async fn not_loaded_thread_is_reported_not_started() {
    let (_d, path, log) = fake_server(|m, _| match m {
        "initialize" => ok(json!({})),
        "thread/read" => ok(thread(json!({"type": "notLoaded"}), Value::Null, false)),
        "thread/turns/list" => ok(json!({"data": []})),
        _ => None,
    })
    .await;
    let s = CodexClient::connect_socket(&path)
        .await
        .unwrap()
        .session("t1");
    assert_eq!(
        s.deliver("x", DeliveryMode::Steer, "m")
            .await
            .unwrap()
            .outcome,
        DeliveryOutcome::NotLoaded
    );
    assert_eq!(count(&log, "turn/start"), 0);
}

#[tokio::test]
async fn wait_turn_end_captures_the_message_of_that_exact_turn() {
    let polls = Arc::new(Mutex::new(0));
    let (_d, path, _l) = fake_server(move |m, _| match m {
        "initialize" => ok(json!({})),
        "thread/turns/list" => {
            let mut n = polls.lock().unwrap();
            *n += 1;
            let mine = if *n < 2 {
                turn("mine", "inProgress", json!([user("m")]))
            } else {
                turn("mine", "completed", json!([user("m"), agent("working", "commentary"), agent("FINAL", "final_answer"), agent("tail", "commentary")]))
            };
            ok(json!({"data": [mine, turn("older", "completed", json!([agent("OLD", "final_answer")]))]}))
        }
        _ => None,
    })
    .await;
    let s = CodexClient::connect_socket(&path)
        .await
        .unwrap()
        .session("t1");
    let out = s
        .wait_turn_end("mine", Duration::from_secs(10))
        .await
        .unwrap();
    assert_eq!(out.status, TurnStatus::Completed);
    assert_eq!(out.final_message.as_deref(), Some("FINAL"));
}

#[tokio::test]
async fn interrupted_turn_is_reported_without_message() {
    let (_d, path, _l) = fake_server(|m, _| match m {
        "initialize" => ok(json!({})),
        _ => ok(json!({"data": [turn("mine", "interrupted", json!([user("m"), agent("partial plan", "commentary")]))]})),
    })
    .await;
    let s = CodexClient::connect_socket(&path)
        .await
        .unwrap()
        .session("t1");
    let out = s
        .wait_turn_end("mine", Duration::from_secs(5))
        .await
        .unwrap();
    assert_eq!(out.status, TurnStatus::Interrupted);
    assert_eq!(out.final_message, None);
}

#[tokio::test]
async fn wait_turn_end_times_out_while_in_progress() {
    let (_d, path, _l) = fake_server(|m, _| match m {
        "initialize" => ok(json!({})),
        _ => ok(json!({"data": [turn("mine", "inProgress", json!([]))]})),
    })
    .await;
    let s = CodexClient::connect_socket(&path)
        .await
        .unwrap()
        .session("t1");
    let err = s
        .wait_turn_end("mine", Duration::from_millis(300))
        .await
        .unwrap_err();
    assert!(matches!(err, CodexError::Timeout));
}

#[tokio::test]
async fn closed_connection_fails_the_pending_request() {
    let (_d, path, _l) = fake_server(|m, _| {
        if m == "initialize" {
            ok(json!({}))
        } else {
            None
        }
    })
    .await;
    let s = CodexClient::connect_socket(&path)
        .await
        .unwrap()
        .session("t1");
    assert!(matches!(s.info().await.unwrap_err(), CodexError::Closed));
}

#[tokio::test]
async fn notifications_and_server_requests_are_surfaced_never_answered() {
    let (_d, path, log) = fake_server(|m, _| match m {
        "ping" => Some(Reply {
            result: json!({}),
            push: vec![
                json!({"id": 99, "method": "item/commandExecution/requestApproval", "params": {"x": 1}}),
                json!({"method": "turn/started", "params": {"threadId": "t1"}}),
            ],
        }),
        _ => ok(json!({})),
    })
    .await;
    let rpc = RpcClient::connect(&path).await.unwrap();
    let mut events = rpc.subscribe();
    rpc.request("ping", json!({})).await.unwrap();
    assert!(
        matches!(events.recv().await.unwrap(), Event::ServerRequest { method, .. } if method.ends_with("requestApproval"))
    );
    assert!(
        matches!(events.recv().await.unwrap(), Event::Notification { method, .. } if method == "turn/started")
    );
    // Round-trip once more so any (wrong) approval answer would have reached the log.
    rpc.request("ping2", json!({})).await.unwrap();
    assert!(
        log.lock()
            .unwrap()
            .iter()
            .all(|(m, _)| m != "item/commandExecution/requestApproval")
    );
}

#[tokio::test]
async fn rpc_error_responses_become_errors() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("e.sock");
    let listener = UnixListener::bind(&path).unwrap();
    tokio::spawn(async move {
        let mut s = accept(&listener).await;
        // Answer every request with an rpc error, skipping the client's masked frames.
        let mut n = 0;
        loop {
            let Some(Ok(Message::Text(_))) = s.next().await else {
                return;
            };
            n += 1;
            let body = if n == 1 {
                json!({"id": 1, "result": {}})
            } else {
                json!({"id": 2, "error": {"code": -32600, "message": "boom"}})
            };
            if n <= 2 {
                write_frame(&mut s, &body.to_string()).await;
            }
        }
    });
    let rpc = RpcClient::connect(&path).await.unwrap();
    let err = rpc.request("turn/steer", json!({})).await.unwrap_err();
    assert!(matches!(err, CodexError::Rpc { code: -32600, ref message } if message == "boom"));
}

#[tokio::test]
async fn unmaterialized_thread_has_no_turns_instead_of_failing() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("m.sock");
    let listener = UnixListener::bind(&path).unwrap();
    tokio::spawn(async move {
        let mut s = accept(&listener).await;
        let mut answered = 0;
        while answered < 2 {
            let Some(Ok(Message::Text(_))) = s.next().await else {
                return;
            };
            answered += 1;
            let body = if answered == 1 {
                json!({"id": 1, "result": {}})
            } else {
                json!({"id": 2, "error": {"code": -32600, "message": "thread t1 is not materialized yet; thread/turns/list is unavailable before first user message"}})
            };
            write_frame(&mut s, &body.to_string()).await;
        }
        tokio::time::sleep(Duration::from_secs(2)).await;
    });
    let s = CodexClient::connect_socket(&path)
        .await
        .unwrap()
        .session("t1");
    assert_eq!(s.active_turn().await.unwrap(), None);
}

#[tokio::test]
async fn a_socket_path_over_the_os_limit_is_refused_with_its_length_and_the_fix() {
    let ok = PathBuf::from(format!("/{}", "a".repeat(MAX_SOCKET_PATH - 1)));
    assert!(check_socket_path(&ok).is_ok());
    let long = PathBuf::from(format!("/{}", "a".repeat(MAX_SOCKET_PATH)));
    let e = RpcClient::connect(&long).await.err().expect("refused");
    let msg = e.to_string();
    assert!(
        msg.starts_with(&format!(
            "the Codex control socket path {} is {} bytes, over the {MAX_SOCKET_PATH}-byte limit",
            long.display(),
            MAX_SOCKET_PATH + 1
        )),
        "{msg}"
    );
    assert!(msg.contains("shorter CODEX_HOME (or HOME)"), "{msg}");
}

#[test]
fn alias_tracker_is_fixed_at_the_first_read() {
    let fb = || "m/codex/proj".to_owned();
    // unnamed and not started: fallback; no later name or title moves it
    let mut t = AliasTracker::default();
    assert_eq!(t.resolve(None, false, fb), "m/codex/proj");
    assert_eq!(t.resolve(Some("codex-a"), false, fb), "m/codex/proj");
    assert_eq!(t.resolve(Some("Auto title"), true, fb), "m/codex/proj");
    assert_eq!(t.resolve(Some("renamed"), true, fb), "m/codex/proj");
    // named before the first message (codex --name): the user's, and fixed
    let mut t = AliasTracker::default();
    assert_eq!(t.resolve(Some("  codex-a "), false, fb), "codex-a");
    assert_eq!(t.resolve(Some("Auto title"), true, fb), "codex-a");
    assert_eq!(t.resolve(None, true, fb), "codex-a");
    // a name seen first on a thread with turns may be the automatic title: fallback
    let mut t = AliasTracker::default();
    assert_eq!(t.resolve(Some("Auto title"), true, fb), "m/codex/proj");
    assert_eq!(t.resolve(Some("other"), false, fb), "m/codex/proj");
    // the alias saved by an earlier run wins
    let mut t = AliasTracker::default();
    t.restore("mine".into());
    assert_eq!(t.resolve(Some("Auto title"), true, fb), "mine");
    assert_eq!(t.resolve(Some("renamed"), false, fb), "mine");
}
