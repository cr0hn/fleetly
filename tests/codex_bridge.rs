//! The built `fleetly bridge codex` binary as an MCP stdio server, against the real fleetly
//! server (ephemeral port, temp data dir) and a fake Codex app-server on a unix socket. The
//! test plays the daemon: it owns the bridge's stdio and routes `mcpServer/tool/call` to it
//! with `_meta.threadId`, exactly as Codex does. No Codex, no model.

mod server_support;

use std::collections::HashMap;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use server_support::{ALL, Server, fresh};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixListener;
use tokio::process::Command;
use tokio::sync::{mpsc, oneshot};
use tokio_tungstenite::tungstenite::Message;

// ---------------------------------------------------------------- fake app-server

struct FakeTurn {
    id: String,
    status: &'static str,
    client_ids: Vec<String>,
    text: Option<String>,
}

#[derive(Default)]
struct Fake {
    threads: HashMap<String, Vec<FakeTurn>>,
    log: Vec<(String, Value)>,
    n: u32,
    /// Turn history still shows every turn in progress (the bridge has not seen the end yet).
    hide_end: bool,
    /// `thread.name` as `thread/read` reports it.
    name: Option<String>,
    /// `thread.preview`: the first user message, once there is one.
    preview: Option<String>,
}

type Shared = Arc<Mutex<Fake>>;
type ToolCall = (Value, oneshot::Sender<Result<Value, String>>);

impl Fake {
    fn count(&self, method: &str) -> usize {
        self.log.iter().filter(|(m, _)| m == method).count()
    }

    fn active(&self, t: &str) -> Option<&FakeTurn> {
        self.threads[t].iter().find(|x| x.status == "inProgress")
    }
}

fn handle(f: &mut Fake, method: &str, p: &Value) -> Result<Value, (i64, String)> {
    f.log.push((method.to_owned(), p.clone()));
    let t = p["threadId"].as_str().unwrap_or_default().to_owned();
    Ok(match method {
        "initialize" => json!({}),
        "thread/loaded/list" => json!({"data": f.threads.keys().collect::<Vec<_>>()}),
        "thread/read" => {
            let busy = f.active(&t).is_some();
            json!({"thread": {"name": f.name, "preview": f.preview, "cwd": "/work/proj", "ephemeral": false,
                "status": {"type": if busy {"active"} else {"idle"}, "activeFlags": []}}})
        }
        "thread/turns/list" => {
            let turns: Vec<Value> = f.threads[&t]
                .iter()
                .rev()
                .map(|x| {
                    let mut items: Vec<Value> = x
                        .client_ids
                        .iter()
                        .map(|c| json!({"type": "userMessage", "clientId": c}))
                        .collect();
                    if let Some(text) = &x.text {
                        items.push(
                            json!({"type": "agentMessage", "text": text, "phase": "final_answer"}),
                        );
                    }
                    let status = if f.hide_end { "inProgress" } else { x.status };
                    json!({"id": x.id, "status": status, "items": items})
                })
                .collect();
            json!({"data": turns})
        }
        "turn/start" => {
            if f.active(&t).is_some() {
                return Err((
                    -32000,
                    "thread already has an active or pending turn".into(),
                ));
            }
            f.n += 1;
            let id = format!("turn-{}", f.n);
            let c = p["clientUserMessageId"].as_str().unwrap().to_owned();
            f.threads.get_mut(&t).unwrap().push(FakeTurn {
                id: id.clone(),
                status: "inProgress",
                client_ids: vec![c],
                text: None,
            });
            json!({"turn": {"id": id}})
        }
        "turn/steer" => {
            let c = p["clientUserMessageId"].as_str().unwrap().to_owned();
            let turn = f
                .threads
                .get_mut(&t)
                .unwrap()
                .iter_mut()
                .find(|x| x.status == "inProgress");
            let Some(turn) = turn.filter(|x| x.id == p["expectedTurnId"].as_str().unwrap()) else {
                return Err((-32000, "expected turn id mismatch".into()));
            };
            turn.client_ids.push(c);
            json!({"turnId": turn.id})
        }
        _ => json!({}),
    })
}

async fn fake_app_server(home: &Path, fake: Shared, tools: mpsc::Sender<ToolCall>) {
    let dir = home.join("app-server-control");
    std::fs::create_dir_all(&dir).unwrap();
    let listener = UnixListener::bind(dir.join("app-server-control.sock")).unwrap();
    tokio::spawn(async move {
        loop {
            let (s, _) = listener.accept().await.unwrap();
            let (fake, tools) = (fake.clone(), tools.clone());
            tokio::spawn(async move {
                let mut ws = tokio_tungstenite::accept_async(s).await.unwrap();
                while let Some(Ok(Message::Text(text))) = ws.next().await {
                    let v: Value = serde_json::from_str(text.as_str()).unwrap();
                    let (Some(method), Some(id)) = (v["method"].as_str(), v.get("id")) else {
                        continue;
                    };
                    let res = if method == "mcpServer/tool/call" {
                        let (tx, rx) = oneshot::channel();
                        tools.send((v["params"].clone(), tx)).await.unwrap();
                        rx.await.unwrap().map_err(|e| (-32000, e))
                    } else {
                        handle(&mut fake.lock().unwrap(), method, &v["params"])
                    };
                    let reply = match res {
                        Ok(r) => json!({"id": id, "result": r}),
                        Err((code, message)) => {
                            json!({"id": id, "error": {"code": code, "message": message}})
                        }
                    };
                    ws.send(Message::text(reply.to_string())).await.unwrap();
                }
            });
        }
    });
}

// ---------------------------------------------------------------- the bridge as an MCP peer

type McpReq = (String, Value, oneshot::Sender<Value>);

#[derive(Clone)]
struct Mcp(mpsc::Sender<McpReq>);

impl Mcp {
    async fn call_raw(&self, method: &str, params: Value) -> Value {
        let (tx, rx) = oneshot::channel();
        self.0.send((method.to_owned(), params, tx)).await.unwrap();
        tokio::time::timeout(Duration::from_secs(15), rx)
            .await
            .expect("mcp answer")
            .unwrap()
    }

    /// A `tools/call` as Codex sends it: `_meta.threadId` set by the daemon.
    async fn tool(&self, thread: Option<&str>, name: &str, args: Value) -> Result<String, String> {
        let mut params = json!({"name": name, "arguments": args});
        if let Some(t) = thread {
            params["_meta"] = json!({"threadId": t});
        }
        let r = self.call_raw("tools/call", params).await;
        let text = r["result"]["content"][0]["text"]
            .as_str()
            .unwrap_or("")
            .to_owned();
        if r["error"].is_object() || r["result"]["isError"] == true {
            Err(if text.is_empty() {
                r["error"].to_string()
            } else {
                text
            })
        } else {
            Ok(text)
        }
    }
}

struct Rig {
    srv: Server,
    inst: String,
    mcp: Mcp,
    fake: Shared,
    child: tokio::process::Child,
    _data: tempfile::TempDir,
    _tmp: tempfile::TempDir,
    cfg_home: PathBuf,
}

fn fake_codex(dir: &Path, version: &str) -> PathBuf {
    let p = dir.join("codex");
    std::fs::write(&p, format!("#!/bin/sh\necho 'codex-cli {version}'\n")).unwrap();
    std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
    p
}

async fn rig(version: &str, threads: &[&str]) -> Rig {
    rig_wait(version, threads, "500").await
}

/// `claim_wait_ms` long enough keeps a claim long-poll open across the moment under test.
async fn rig_wait(version: &str, threads: &[&str], claim_wait_ms: &str) -> Rig {
    rig_opts(version, threads, claim_wait_ms, false).await
}

/// `slow_first`: `codex --version` outlasts the self-check limit until `<tmp>/slow` is removed.
async fn rig_opts(version: &str, threads: &[&str], claim_wait_ms: &str, slow_first: bool) -> Rig {
    rig_setup(version, threads, claim_wait_ms, slow_first, |_, _| {}).await
}

/// `setup(fake, state_home)` runs before the bridge starts: a thread that already has history,
/// or what an earlier run of the bridge left on disk.
async fn rig_setup(
    version: &str,
    threads: &[&str],
    claim_wait_ms: &str,
    slow_first: bool,
    setup: impl FnOnce(&Shared, &Path),
) -> Rig {
    let (data, store, inst) = fresh();
    let srv = Server::start(store).await;
    // unix socket paths are short on macOS: keep the home under /tmp
    let tmp = tempfile::Builder::new()
        .prefix("fc")
        .tempdir_in("/tmp")
        .unwrap();
    let home = tmp.path().join("home");
    let fake: Shared = Arc::default();
    for t in threads {
        fake.lock().unwrap().threads.insert((*t).to_owned(), vec![]);
    }
    let (tool_tx, mut tool_rx) = mpsc::channel::<ToolCall>(8);
    fake_app_server(&home, fake.clone(), tool_tx).await;
    let bin = fake_codex(tmp.path(), version);
    if slow_first {
        let slow = tmp.path().join("slow");
        std::fs::write(&slow, "").unwrap();
        std::fs::write(
            &bin,
            format!(
                "#!/bin/sh\nif [ -e '{m}' ]; then sleep 3; fi\necho 'codex-cli {version}'\n",
                m = slow.display()
            ),
        )
        .unwrap();
    }
    let cfg_home = tmp.path().join("xdg");
    setup(&fake, &cfg_home.join("state/fleetly"));
    let cfg = tmp.path().join("config.toml");
    std::fs::write(&cfg, format!("[bridge]\nurl = \"{}\"\n", srv.url)).unwrap();
    let mut child = Command::new(env!("CARGO_BIN_EXE_fleetly"))
        .args(["bridge", "codex"])
        .env("FLEETLY_CONFIG", &cfg)
        .env("FLEETLY_TOKEN", &inst)
        .env("XDG_CONFIG_HOME", &cfg_home)
        .env("XDG_STATE_HOME", cfg_home.join("state"))
        .env("FLEETLY_OUTBOX_BASE_MS", "100")
        .env("CODEX_HOME", &home)
        .env("FLEETLY_CODEX_BIN", &bin)
        .env(
            "FLEETLY_CODEX_CHECK_TIMEOUT_MS",
            if slow_first { "300" } else { "20000" },
        )
        .env("FLEETLY_CODEX_RECHECK_MS", "100")
        .env("FLEETLY_CLAIM_WAIT_MS", claim_wait_ms)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let mut out = BufReader::new(child.stdout.take().unwrap()).lines();
    let (tx, mut rx) = mpsc::channel::<McpReq>(8);
    let mcp = Mcp(tx);
    // The actor that owns the bridge's stdio.
    tokio::spawn(async move {
        let mut pending: HashMap<u64, oneshot::Sender<Value>> = HashMap::new();
        let mut next = 0u64;
        loop {
            tokio::select! {
                Some((method, params, resp)) = rx.recv() => {
                    next += 1;
                    pending.insert(next, resp);
                    let m = json!({"jsonrpc": "2.0", "id": next, "method": method, "params": params});
                    stdin.write_all(format!("{m}\n").as_bytes()).await.unwrap();
                }
                line = out.next_line() => {
                    let Ok(Some(line)) = line else { return };
                    let v: Value = serde_json::from_str(&line).unwrap();
                    if let Some(tx) = v["id"].as_u64().and_then(|i| pending.remove(&i)) {
                        let _ = tx.send(v);
                    }
                }
            }
        }
    });
    mcp.call_raw(
        "initialize",
        json!({"protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": {"name": "codex-mcp-client", "version": "0"}}),
    )
    .await;
    // the daemon's routing of `mcpServer/tool/call` to the thread's own MCP process
    let m = mcp.clone();
    tokio::spawn(async move {
        while let Some((p, resp)) = tool_rx.recv().await {
            // Real Codex routes the call to the MCP process of that thread; this one is T1's.
            if p["threadId"] != T1 {
                let _ = resp.send(Err("no MCP process for that thread here".into()));
                continue;
            }
            let r = m
                .tool(
                    p["threadId"].as_str(),
                    p["tool"].as_str().unwrap(),
                    p["arguments"].clone(),
                )
                .await;
            let _ = resp.send(r.map(|t| json!({"content": [{"type": "text", "text": t}]})));
        }
    });
    Rig {
        srv,
        inst,
        mcp,
        fake,
        child,
        _data: data,
        _tmp: tmp,
        cfg_home,
    }
}

impl Rig {
    async fn sender(&self) -> String {
        self.srv.register(&self.inst, "sender", &ALL).await.1
    }

    async fn until<T>(&self, what: &str, mut f: impl AsyncFnMut() -> Option<T>) -> T {
        let end = Instant::now() + Duration::from_secs(45);
        loop {
            if let Some(v) = f().await {
                return v;
            }
            assert!(Instant::now() < end, "timed out waiting for {what}");
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }

    /// The bridge's session as listed by another session.
    async fn bridge_session(&self, tok: &str) -> Value {
        self.until("codex session", async || {
            let r = self
                .srv
                .ok("tools/list_sessions", tok, json!({"harness": "codex"}))
                .await;
            r["sessions"].as_array()?.first().cloned()
        })
        .await
    }

    async fn status(&self, tok: &str, id: &str) -> Value {
        self.srv
            .ok("tools/message_status", tok, json!({"message_id": id}))
            .await
    }

    fn finish(&self, thread: &str, status: &'static str, text: Option<&str>) {
        let mut f = self.fake.lock().unwrap();
        let t = f.threads.get_mut(thread).unwrap().last_mut().unwrap();
        t.status = status;
        t.text = text.map(str::to_owned);
    }

    /// Stops what the test started and checks nothing is left.
    async fn stop(mut self) {
        let _ = self.child.kill().await;
        self.srv.stop().await;
    }
}

const T1: &str = "thread-1";

// ---------------------------------------------------------------- tests

#[tokio::test(flavor = "multi_thread")]
async fn binds_to_its_thread_delivers_captures_and_never_relaunches_after_esc() {
    let rig = rig("0.173.0", &[T1]).await;
    let tok = rig.sender().await;
    let s = rig.bridge_session(&tok).await;
    assert_eq!(s["harness"], "codex");
    assert_eq!(s["activation"], "automatic");
    assert!(s["alias"].as_str().unwrap().ends_with("/codex/proj"), "{s}");

    // Exclusive turn from idle, provenance header, captured reply from the final text.
    let sid = s["session_id"].as_str().unwrap();
    let (_, sent) = rig
        .srv
        .send(&tok, sid, "do the thing SECRET-77", "k1")
        .await;
    let id = sent["message_id"].as_str().unwrap().to_owned();
    rig.until("turn/start", async || {
        (rig.fake.lock().unwrap().count("turn/start") == 1).then_some(())
    })
    .await;
    {
        let f = rig.fake.lock().unwrap();
        let p = &f.log.iter().find(|(m, _)| m == "turn/start").unwrap().1;
        assert_eq!(p["clientUserMessageId"], id.as_str());
        assert_eq!(p["threadId"], T1);
        assert!(
            p.get("model").is_none() && p.get("sandboxPolicy").is_none(),
            "no overrides: {p}"
        );
        let text = p["input"][0]["text"].as_str().unwrap();
        assert!(
            text.starts_with("[fleetly] Task from alias-sender (id "),
            "{text}"
        );
        assert!(
            text.contains(&format!(
                "(id {id}). Reply with fleetly_reply.\n\ndo the thing SECRET-77"
            )),
            "{text}"
        );
    }
    let st = rig
        .until("delivered", async || {
            let st = rig.status(&tok, &id).await;
            (st["delivery"] == "delivered" && st["execution"] == "running").then_some(st)
        })
        .await;
    assert_eq!(st["delivery"], "delivered");
    rig.finish(T1, "completed", Some("the answer"));
    let st = rig
        .until("captured reply", async || {
            let st = rig.status(&tok, &id).await;
            (!st["reply"].is_null()).then_some(st)
        })
        .await;
    assert_eq!(st["reply"]["captured"], true);
    assert_eq!(st["reply"]["text"], "the answer");
    assert_eq!(st["execution"], "succeeded");

    // Esc: the turn ends interrupted -> cancelled, no reply, never relaunched.
    let (_, sent) = rig.srv.send(&tok, sid, "second", "k2").await;
    let id2 = sent["message_id"].as_str().unwrap().to_owned();
    rig.until("second turn", async || {
        (rig.fake.lock().unwrap().count("turn/start") == 2).then_some(())
    })
    .await;
    rig.finish(T1, "interrupted", Some("partial commentary"));
    let st = rig
        .until("cancelled", async || {
            let st = rig.status(&tok, &id2).await;
            (st["execution"] == "cancelled").then_some(st)
        })
        .await;
    assert!(
        st["reply"].is_null(),
        "an interrupted turn is not a reply: {st}"
    );
    // A task sent after Esc waits: the bridge is paused until the user acts.
    let (_, sent) = rig.srv.send(&tok, sid, "third", "k3").await;
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert_eq!(
        rig.fake.lock().unwrap().count("turn/start"),
        2,
        "relaunched after Esc"
    );
    assert_eq!(
        rig.status(&tok, sent["message_id"].as_str().unwrap()).await["delivery"],
        "pending"
    );
    rig.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_claim_long_poll_open_across_esc_never_starts_its_task() {
    // Regression: the claim loop checked the pause only before polling, so a poll already open
    // when the user pressed Esc handed the next task straight to the paused thread.
    let rig = rig_wait("0.173.0", &[T1], "3000").await;
    let tok = rig.sender().await;
    let s = rig.bridge_session(&tok).await;
    let sid = s["session_id"].as_str().unwrap();
    let (_, sent) = rig.srv.send(&tok, sid, "first", "k1").await;
    let id = sent["message_id"].as_str().unwrap().to_owned();
    rig.until("turn", async || {
        (rig.fake.lock().unwrap().count("turn/start") == 1).then_some(())
    })
    .await;
    rig.until("running", async || {
        (rig.status(&tok, &id).await["execution"] == "running").then_some(())
    })
    .await;
    // Esc lands, but the bridge sees the idle thread before it sees the interrupted turn: the
    // claim loop opens a 3 s long-poll as idle, and that poll is still open once paused.
    rig.fake.lock().unwrap().hide_end = true;
    let reads = rig.fake.lock().unwrap().count("thread/read");
    rig.finish(T1, "interrupted", None);
    // The claim loop reads the thread right before each poll: the next read opens the idle poll.
    rig.until("idle poll", async || {
        (rig.fake.lock().unwrap().count("thread/read") > reads).then_some(())
    })
    .await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    rig.fake.lock().unwrap().hide_end = false;
    rig.until("cancelled", async || {
        (rig.status(&tok, &id).await["execution"] == "cancelled").then_some(())
    })
    .await;
    let (_, sent) = rig.srv.send(&tok, sid, "after esc", "k2").await;
    let id2 = sent["message_id"].as_str().unwrap().to_owned();
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert_eq!(
        rig.fake.lock().unwrap().count("turn/start"),
        1,
        "relaunched after Esc"
    );
    assert_eq!(rig.status(&tok, &id2).await["delivery"], "pending");
    rig.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_task_claimed_before_the_bridge_sees_esc_is_not_started() {
    // Regression: the thread reads idle right after Esc, before the bridge processes the
    // interrupted turn; a task claimed in that gap must not start in the user's session.
    let rig = rig("0.173.0", &[T1]).await;
    let tok = rig.sender().await;
    let s = rig.bridge_session(&tok).await;
    let sid = s["session_id"].as_str().unwrap();
    let (_, sent) = rig.srv.send(&tok, sid, "first", "k1").await;
    let id = sent["message_id"].as_str().unwrap().to_owned();
    rig.until("running", async || {
        (rig.status(&tok, &id).await["execution"] == "running").then_some(())
    })
    .await;
    rig.fake.lock().unwrap().hide_end = true;
    rig.finish(T1, "interrupted", None);
    let (_, sent) = rig.srv.send(&tok, sid, "in the gap", "k2").await;
    let id2 = sent["message_id"].as_str().unwrap().to_owned();
    // Several claim/dispatch rounds happen while the end stays hidden.
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert_eq!(
        rig.fake.lock().unwrap().count("turn/start"),
        1,
        "started in the Esc gap"
    );
    rig.fake.lock().unwrap().hide_end = false;
    rig.until("cancelled", async || {
        (rig.status(&tok, &id).await["execution"] == "cancelled").then_some(())
    })
    .await;
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert_eq!(
        rig.fake.lock().unwrap().count("turn/start"),
        1,
        "relaunched after Esc"
    );
    assert_eq!(rig.status(&tok, &id2).await["delivery"], "pending");
    rig.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn explicit_reply_and_parent_are_set_by_the_bridge_and_foreign_threads_are_refused() {
    let rig = rig("0.173.0", &[T1, "thread-2"]).await;
    let tok = rig.sender().await;
    let s = rig.bridge_session(&tok).await;
    let sid = s["session_id"].as_str().unwrap();
    let (_, sent) = rig.srv.send(&tok, sid, "ask", "k1").await;
    let id = sent["message_id"].as_str().unwrap().to_owned();
    rig.until("turn", async || {
        (rig.fake.lock().unwrap().count("turn/start") == 1).then_some(())
    })
    .await;

    // Calls from another thread, or without a thread id, never use this session's credential.
    let other = rig
        .mcp
        .tool(Some("thread-2"), "list_sessions", json!({}))
        .await;
    assert!(other.unwrap_err().contains("another Codex thread"));
    let none = rig.mcp.tool(None, "list_sessions", json!({})).await;
    assert!(none.unwrap_err().contains("cannot tell which Codex thread"));
    let wrong_nonce = rig
        .mcp
        .tool(Some("thread-2"), "fleetly_bind", json!({"nonce": "x"}))
        .await;
    assert!(wrong_nonce.is_err());

    // session_mode is forwarded to the gateway and shows in list_sessions.
    let m = rig
        .mcp
        .tool(Some(T1), "session_mode", json!({"mode": "mailbox_only"}))
        .await
        .unwrap();
    assert!(m.contains("mailbox_only"), "{m}");
    let listed = rig
        .mcp
        .tool(Some(T1), "list_sessions", json!({"presence": "online"}))
        .await
        .unwrap();
    assert!(listed.contains(r#""mode":"mailbox_only""#), "{listed}");
    rig.mcp
        .tool(Some(T1), "session_mode", json!({"mode": "accept"}))
        .await
        .unwrap();

    // A send during the open turn carries the delivered message as parent (depth 2).
    let sent = rig
        .mcp
        .tool(
            Some(T1),
            "send_message",
            json!({"to_session_id": rig.sender_id(&tok).await, "text": "sub"}),
        )
        .await
        .unwrap();
    let sent: Value = serde_json::from_str(&sent).unwrap();
    assert_eq!(sent["depth"], 2, "{sent}");

    let r = rig
        .mcp
        .tool(
            Some(T1),
            "fleetly_reply",
            json!({"task_id": id, "text": "done"}),
        )
        .await
        .unwrap();
    assert!(r.contains("reply_id"), "{r}");
    rig.finish(T1, "completed", Some("final text after a reply"));
    let st = rig
        .until("reply", async || {
            let st = rig.status(&tok, &id).await;
            (!st["reply"].is_null() && st["execution"] == "succeeded").then_some(st)
        })
        .await;
    assert_eq!(st["reply"]["captured"], false);
    assert_eq!(st["reply"]["text"], "done");
    rig.stop().await;
}

#[tokio::test]
async fn a_task_can_be_declined_with_a_reason() {
    let rig = rig("0.173.0", &[T1]).await;
    let tok = rig.sender().await;
    let s = rig.bridge_session(&tok).await;
    let sid = s["session_id"].as_str().unwrap();
    let (_, sent) = rig.srv.send(&tok, sid, "ask", "k1").await;
    let id = sent["message_id"].as_str().unwrap().to_owned();
    rig.until("turn", async || {
        (rig.fake.lock().unwrap().count("turn/start") == 1).then_some(())
    })
    .await;
    let missing = rig
        .mcp
        .tool(
            Some(T1),
            "fleetly_reply",
            json!({"task_id": id, "status": "declined"}),
        )
        .await;
    assert!(missing.is_err(), "a refusal needs a reason");
    rig.mcp
        .tool(
            Some(T1),
            "fleetly_reply",
            json!({"task_id": id, "status": "declined", "reason": "not my repo"}),
        )
        .await
        .unwrap();
    let st = rig.status(&tok, &id).await;
    assert_eq!(st["reply"]["status"], "declined", "{st}");
    assert_eq!(st["reply"]["reason"], "not my repo", "{st}");
    rig.stop().await;
}

impl Rig {
    async fn sender_id(&self, tok: &str) -> String {
        let r = self
            .srv
            .ok("tools/list_sessions", tok, json!({"harness": "omp"}))
            .await;
        r["sessions"][0]["session_id"].as_str().unwrap().to_owned()
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn steer_inserts_into_the_running_turn_and_is_never_captured() {
    let rig = rig("0.173.0", &[T1]).await;
    let tok = rig.sender().await;
    let s = rig.bridge_session(&tok).await;
    let sid = s["session_id"].as_str().unwrap();
    // The user's own turn is running.
    rig.fake
        .lock()
        .unwrap()
        .threads
        .get_mut(T1)
        .unwrap()
        .push(FakeTurn {
            id: "user-turn".into(),
            status: "inProgress",
            client_ids: vec![],
            text: None,
        });
    let (_, sent) = rig
        .srv
        .post(
            "tools/send_message",
            &tok,
            json!({"to_session_id": sid, "text": "now", "mode": "steer", "idempotency_key": "s1"}),
        )
        .await;
    let id = sent["message_id"].as_str().unwrap().to_owned();
    rig.until("turn/steer", async || {
        (rig.fake.lock().unwrap().count("turn/steer") == 1).then_some(())
    })
    .await;
    assert_eq!(rig.fake.lock().unwrap().count("turn/start"), 0);
    {
        let f = rig.fake.lock().unwrap();
        let p = &f.log.iter().find(|(m, _)| m == "turn/steer").unwrap().1;
        assert_eq!(p["expectedTurnId"], "user-turn");
    }
    rig.finish(T1, "completed", Some("user turn text"));
    let st = rig
        .until("succeeded", async || {
            let st = rig.status(&tok, &id).await;
            (st["execution"] == "succeeded").then_some(st)
        })
        .await;
    assert!(
        st["reply"].is_null(),
        "a shared turn is never captured: {st}"
    );
    rig.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn old_codex_is_a_manual_mailbox_with_the_reason_visible() {
    let rig = rig("0.100.0", &[T1]).await;
    let tok = rig.sender().await;
    // No socket handshake is attempted for activation; the thread is learned from a tool call.
    let out = rig
        .mcp
        .tool(Some(T1), "receive_messages", json!({}))
        .await
        .unwrap();
    assert!(out.contains("manual mailbox, no activation"), "{out}");
    assert!(out.contains("older than 0.173.0"), "{out}");
    let s = rig.bridge_session(&tok).await;
    assert_eq!(s["activation"], "manual");
    let (_, sent) = rig
        .srv
        .send(&tok, s["session_id"].as_str().unwrap(), "hello", "k1")
        .await;
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert_eq!(
        rig.fake.lock().unwrap().count("turn/start"),
        0,
        "a manual mailbox never delivers"
    );
    assert_eq!(
        rig.status(&tok, sent["message_id"].as_str().unwrap()).await["delivery"],
        "pending"
    );
    rig.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_slow_self_check_at_start_is_retried_and_the_session_becomes_automatic() {
    let rig = rig_opts("0.173.0", &[T1], "500", true).await;
    let tok = rig.sender().await;
    // The check keeps timing out: the session is a manual mailbox ...
    let out = rig
        .mcp
        .tool(Some(T1), "receive_messages", json!({}))
        .await
        .unwrap();
    assert!(out.contains("manual mailbox"), "{out}");
    let first = rig.bridge_session(&tok).await;
    assert_eq!(first["activation"], "manual");
    // ... and the same session becomes automatic once the machine is fast again.
    std::fs::remove_file(rig._tmp.path().join("slow")).unwrap();
    let s = rig
        .until("automatic registration", async || {
            let r = rig
                .srv
                .ok("tools/list_sessions", &tok, json!({"harness": "codex"}))
                .await;
            r["sessions"]
                .as_array()?
                .iter()
                .find(|s| s["activation"] == "automatic")
                .cloned()
        })
        .await;
    assert_eq!(s["session_id"], first["session_id"]);
    rig.srv
        .send(&tok, s["session_id"].as_str().unwrap(), "hello", "k-slow")
        .await;
    rig.until("turn started", async || {
        (rig.fake.lock().unwrap().count("turn/start") > 0).then_some(())
    })
    .await;
    rig.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn the_model_cannot_attach_files_outside_the_thread_folders() {
    let rig = rig("0.173.0", &[T1]).await;
    let tok = rig.sender().await;
    let _s = rig.bridge_session(&tok).await;
    let sender = rig.sender_id(&tok).await;
    let outside = tempfile::tempdir().unwrap();
    let key = outside.path().join("id_rsa");
    std::fs::write(&key, "PRIVATE KEY").unwrap();
    for path in [key.to_string_lossy().into_owned(), "/dev/zero".to_owned()] {
        let e = rig
            .mcp
            .tool(
                Some(T1),
                "send_message",
                json!({"to_session_id": sender, "text": "x", "attachments": [path]}),
            )
            .await
            .unwrap_err();
        assert!(e.contains("attachment_not_allowed"), "{path}: {e}");
    }
    rig.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn sends_survive_an_unreachable_server_through_the_durable_outbox() {
    let rig = rig("0.173.0", &[T1]).await;
    let tok = rig.sender().await;
    let s = rig.bridge_session(&tok).await;
    let sender = rig.sender_id(&tok).await;
    drop(s);
    // Take the server down; the send is saved instead of lost.
    let Rig {
        srv,
        inst,
        mcp,
        fake,
        child,
        _data,
        _tmp,
        cfg_home,
    } = rig;
    let url = srv.url.clone();
    let port: u16 = url.rsplit(':').next().unwrap().parse().unwrap();
    srv.stop().await;
    let sent = mcp
        .tool(
            Some(T1),
            "send_message",
            json!({"to_session_id": sender, "text": "later SECRET-9", "idempotency_key": "ob-1"}),
        )
        .await
        .unwrap();
    assert!(sent.contains("\"queued\":true"), "{sent}");
    let outbox = cfg_home.join("state/fleetly/outbox");
    // One queued entry (the outbox also keeps a per-thread `.lock` file beside it).
    let queued = |d: &std::path::Path| {
        std::fs::read_dir(d)
            .unwrap()
            .flatten()
            .filter(|e| e.path().extension().is_some_and(|x| x == "json"))
            .count()
    };
    assert_eq!(queued(&outbox), 1);

    // Same data dir, same port: the bridge flushes with the same idempotency key.
    let store = server_support::open(_data.path());
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", port))
        .await
        .unwrap();
    let (stop_tx, stop_rx) = oneshot::channel::<()>();
    let task = tokio::spawn(fleetly::server::serve_on(
        listener,
        fleetly::server::ServerConfig::default(),
        store,
        async move {
            let _ = stop_rx.await;
        },
    ));
    let http = reqwest::Client::new();
    let end = Instant::now() + Duration::from_secs(30);
    loop {
        let r: Value = http
            .post(format!("{url}/v1/tools/receive_messages"))
            .bearer_auth(&tok)
            .json(&json!({}))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        // Accepted entries stay a day as state, without their content.
        let raw: String = std::fs::read_dir(&outbox)
            .unwrap()
            .flatten()
            .map(|e| std::fs::read_to_string(e.path()).unwrap())
            .collect();
        if raw.contains("\"accepted\"") && !raw.contains("SECRET-9") {
            drop(r);
            break;
        }
        assert!(Instant::now() < end, "outbox never flushed");
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    let _ = (inst, fake);
    let mut child = child;
    let _ = child.kill().await;
    let _ = stop_tx.send(());
    task.await.unwrap().unwrap();
}

/// A long HOME puts `<CODEX_HOME>/app-server-control/app-server-control.sock` past the unix socket path limit
/// (real run 2026-12-10). The bridge must say so, on stderr and in the tool error the model sees, not just "not bound".
#[tokio::test(flavor = "multi_thread")]
async fn a_socket_path_over_the_unix_limit_is_named_in_the_log_and_the_tool_error() {
    let (_data, store, inst) = fresh();
    let srv = Server::start(store).await;
    let tmp = tempfile::Builder::new()
        .prefix("fc")
        .tempdir_in("/tmp")
        .unwrap();
    let home = tmp.path().join("h".repeat(110));
    let bin = fake_codex(tmp.path(), "0.173.0");
    let cfg = tmp.path().join("config.toml");
    std::fs::write(&cfg, format!("[bridge]\nurl = \"{}\"\n", srv.url)).unwrap();
    let mut child = Command::new(env!("CARGO_BIN_EXE_fleetly"))
        .args(["bridge", "codex"])
        .env("FLEETLY_CONFIG", &cfg)
        .env("FLEETLY_TOKEN", &inst)
        .env("XDG_CONFIG_HOME", tmp.path().join("xdg"))
        .env("XDG_STATE_HOME", tmp.path().join("xdg/state"))
        .env("CODEX_HOME", &home)
        .env("FLEETLY_CODEX_BIN", &bin)
        .env("FLEETLY_CODEX_RECHECK_MS", "60000")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let mut out = BufReader::new(child.stdout.take().unwrap()).lines();
    let mut err = BufReader::new(child.stderr.take().unwrap()).lines();
    let sock = home.join("app-server-control/app-server-control.sock");
    let why = format!(
        "the Codex control socket path {} is {} bytes, over the ",
        sock.display(),
        sock.as_os_str().len()
    );
    let line = tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            let l = err.next_line().await.unwrap().expect("stderr open");
            if l.contains("manual mailbox") {
                return l;
            }
        }
    })
    .await
    .expect("the reason on stderr");
    assert!(line.contains(&why), "{line}");
    assert!(line.contains("shorter CODEX_HOME"), "{line}");
    for m in [
        json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": {"name": "codex-mcp-client", "version": "0"}}}),
        json!({"jsonrpc": "2.0", "id": 2, "method": "tools/call", "params": {"name": "fleetly_reply", "arguments": {"task_id": "t", "text": "x"}, "_meta": {"threadId": T1}}}),
    ] {
        stdin.write_all(format!("{m}\n").as_bytes()).await.unwrap();
    }
    let reply = loop {
        let l = tokio::time::timeout(Duration::from_secs(15), out.next_line())
            .await
            .expect("mcp answer")
            .unwrap()
            .unwrap();
        let v: Value = serde_json::from_str(&l).unwrap();
        if v["id"] == 2 {
            break v;
        }
    };
    let text = reply.to_string();
    assert!(
        text.contains("this bridge is not bound to a Codex thread yet: "),
        "{text}"
    );
    assert!(text.contains(&why), "{text}");
    child.kill().await.unwrap();
    srv.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn the_alias_ignores_an_automatic_title_and_a_later_rename() {
    let rig = rig("0.173.0", &[T1]).await;
    let tok = rig.sender().await;
    let first = rig.bridge_session(&tok).await["alias"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(first.ends_with("/codex/proj"), "{first}");

    // Codex's automatic title appears after the first turn, while idle: the alias must not move.
    {
        let mut f = rig.fake.lock().unwrap();
        f.preview = Some("Ask claude-a for PINEAPPLE".into());
        f.name = Some("Ask claude-a for PINEAPPLE".into());
    }
    // longer than the 10 s heartbeat, so a heartbeat has certainly read the title
    tokio::time::sleep(Duration::from_secs(11)).await;
    assert_eq!(rig.bridge_session(&tok).await["alias"], first);

    // An explicit rename is not followed either (documented limitation).
    rig.fake.lock().unwrap().name = Some("my-codex".into());
    tokio::time::sleep(Duration::from_secs(11)).await;
    assert_eq!(rig.bridge_session(&tok).await["alias"], first);
    rig.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn the_alias_ignores_a_title_that_arrives_before_the_preview() {
    let rig = rig("0.173.0", &[T1]).await;
    let tok = rig.sender().await;
    let first = rig.bridge_session(&tok).await["alias"]
        .as_str()
        .unwrap()
        .to_owned();
    // The title shows up while `thread/read` still reports no first message.
    rig.fake.lock().unwrap().name = Some("codex-a".into());
    tokio::time::sleep(Duration::from_secs(11)).await;
    assert_eq!(rig.bridge_session(&tok).await["alias"], first);
    rig.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_resumed_thread_does_not_adopt_its_automatic_title_as_the_alias() {
    let rig = rig_setup("0.173.0", &[T1], "500", false, |fake, _| {
        let mut f = fake.lock().unwrap();
        f.preview = Some("Ask claude-a for PINEAPPLE".into());
        f.name = Some("Ask claude-a for PINEAPPLE".into());
    })
    .await;
    let tok = rig.sender().await;
    let alias = rig.bridge_session(&tok).await["alias"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(alias.ends_with("/codex/proj"), "{alias}");
    rig.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_restarted_bridge_keeps_the_alias_the_user_chose() {
    // An earlier run saved "my-codex"; the thread now shows an automatic-looking title.
    let rig = rig_setup("0.173.0", &[T1], "500", false, |fake, state| {
        std::fs::create_dir_all(state.join("codex-alias")).unwrap();
        std::fs::write(state.join("codex-alias").join(T1), "my-codex").unwrap();
        let mut f = fake.lock().unwrap();
        f.preview = Some("Ask claude-a for PINEAPPLE".into());
        f.name = Some("Ask claude-a for PINEAPPLE".into());
    })
    .await;
    let tok = rig.sender().await;
    assert_eq!(rig.bridge_session(&tok).await["alias"], "my-codex");
    tokio::time::sleep(Duration::from_secs(11)).await; // a heartbeat has read the title
    assert_eq!(rig.bridge_session(&tok).await["alias"], "my-codex");
    rig.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn an_unbound_bridge_names_the_socket_it_tried() {
    let rig = rig("0.173.0", &[]).await; // no thread bound yet
    let err = rig
        .mcp
        .tool(Some("thread-9"), "list_sessions", json!({}))
        .await
        .unwrap_err();
    assert!(
        err.contains("not bound")
            && err.contains("app-server-control.sock")
            && err.contains("CODEX_HOME"),
        "{err}"
    );
    rig.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_name_the_thread_has_before_its_first_message_is_the_alias_and_stays() {
    let rig = rig_setup("0.173.0", &[T1], "500", false, |fake, _| {
        fake.lock().unwrap().name = Some("codex-a".into()); // codex --name; no preview yet
    })
    .await;
    let tok = rig.sender().await;
    assert_eq!(rig.bridge_session(&tok).await["alias"], "codex-a");
    {
        let mut f = rig.fake.lock().unwrap();
        f.preview = Some("Reply with WARM-C1".into());
        f.name = Some("Reply with WARM-C1".into());
    }
    tokio::time::sleep(Duration::from_secs(11)).await;
    assert_eq!(rig.bridge_session(&tok).await["alias"], "codex-a");
    rig.stop().await;
}
