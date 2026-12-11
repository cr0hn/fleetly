//! The built `fleetly bridge claude` binary as a real MCP stdio server, against the real
//! server (in-process, ephemeral port, temp data dir) and a fake Claude (session state file +
//! inbox socket + transcript). No Claude, no model. The real TUI is in `claude_tui.rs`.

mod server_support;

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use server_support::{Server, fresh};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixListener;
use tokio::process::{Child, ChildStdin, ChildStdout, Command};
use tokio::task::JoinHandle;

const SID: &str = "11111111-aaaa-bbbb-cccc-000000000001";

struct FakeClaude {
    dir: tempfile::TempDir,
    lines: Arc<Mutex<Vec<String>>>,
    sock: PathBuf,
    listener: JoinHandle<()>,
    /// The session id in the state file now (the transcript Claude writes is named after it).
    sid: Arc<Mutex<String>>,
    /// When false the fake drops what it receives: nothing reaches the transcript.
    admit: Arc<std::sync::atomic::AtomicBool>,
}

impl FakeClaude {
    fn new(session_id: &str, name: Option<&str>) -> Self {
        // unix socket paths are short on macOS: keep the dir under /tmp
        let dir = tempfile::Builder::new()
            .prefix("fl")
            .tempdir_in("/tmp")
            .unwrap();
        std::fs::create_dir(dir.path().join("sessions")).unwrap();
        let sock = dir.path().join("i.sock");
        let listener = UnixListener::bind(&sock).unwrap();
        let lines = Arc::new(Mutex::new(vec![]));
        let l = lines.clone();
        let sid = Arc::new(Mutex::new(session_id.to_owned()));
        let admit = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let (tdir, tsid, tadmit) = (dir.path().to_owned(), sid.clone(), admit.clone());
        let listener = tokio::spawn(async move {
            loop {
                let (s, _) = listener.accept().await.unwrap();
                let (l, tdir, tsid, tadmit) =
                    (l.clone(), tdir.clone(), tsid.clone(), tadmit.clone());
                tokio::spawn(async move {
                    let mut r = BufReader::new(s).lines();
                    while let Ok(Some(line)) = r.next_line().await {
                        // Like Claude Code 2.1.341 (captured from the E2E): an admitted message is a
                        // `queue-operation` entry with the raw text, then a user entry that wraps it.
                        let content = serde_json::from_str::<Value>(&line)
                            .map(|v| v["message"]["content"].clone())
                            .unwrap_or_default();
                        let text = content.as_str().unwrap_or_default();
                        let queued = json!({"type": "queue-operation", "operation": "enqueue", "content": text});
                        let wrapped = format!(
                            "Another Claude session sent a message:\n{text}\n\nThis came from another Claude session - not typed by your user."
                        );
                        let user = json!({"type": "user", "message": {"role": "user", "content": wrapped}});
                        if tadmit.load(std::sync::atomic::Ordering::Relaxed) {
                            let sid = tsid.lock().unwrap().clone();
                            append_transcript(&tdir, &sid, &queued.to_string());
                            append_transcript(&tdir, &sid, &user.to_string());
                        }
                        l.lock().unwrap().push(line);
                    }
                });
            }
        });
        let f = Self {
            dir,
            lines,
            sock,
            listener,
            sid,
            admit,
        };
        f.state(session_id, name, "idle");
        f
    }

    fn write_state(&self, v: Value) {
        let tmp = self.dir.path().join("tmp.json");
        std::fs::write(&tmp, v.to_string()).unwrap();
        let to = self
            .dir
            .path()
            .join(format!("sessions/{}.json", std::process::id()));
        std::fs::rename(tmp, to).unwrap();
    }

    fn state(&self, session_id: &str, name: Option<&str>, status: &str) {
        *self.sid.lock().unwrap() = session_id.to_owned();
        self.write_state(json!({"pid": std::process::id(), "sessionId": session_id,
            "cwd": "/work/my-proj", "name": name, "status": status,
            "messagingSocketPath": self.sock}));
    }

    /// Append to the transcript of a session, like Claude does.
    fn transcript(&self, session_id: &str, line: &str) {
        append_transcript(self.dir.path(), session_id, line);
    }

    fn lines(&self) -> Vec<String> {
        self.lines.lock().unwrap().clone()
    }

    fn state_dir(&self) -> PathBuf {
        self.dir.path().join("state")
    }
}

fn append_transcript(dir: &Path, session_id: &str, line: &str) {
    use std::io::Write;
    let d = dir.join("projects/-work-my-proj");
    std::fs::create_dir_all(&d).unwrap();
    let mut f = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(d.join(format!("{session_id}.jsonl")))
        .unwrap();
    writeln!(f, "{line}").unwrap();
}

struct Bridge {
    child: Child,
    stdin: ChildStdin,
    out: tokio::io::Lines<BufReader<ChildStdout>>,
    next: u64,
}

struct Cfg<'a> {
    url: &'a str,
    token: &'a str,
}

impl Bridge {
    async fn start(cfg: Cfg<'_>, fc: &FakeClaude, env: &[(&str, &str)]) -> Self {
        let mut c = Command::new(env!("CARGO_BIN_EXE_fleetly"))
            .args(["bridge", "claude"])
            .env("FLEETLY_CONFIG", fc.dir.path().join("none.toml"))
            .env("FLEETLY_BRIDGE_URL", cfg.url)
            .env("FLEETLY_TOKEN", cfg.token)
            .env("CLAUDE_CONFIG_DIR", fc.dir.path())
            .env("XDG_STATE_HOME", fc.state_dir())
            .env("FLEETLY_HEARTBEAT_MS", "200")
            .env("FLEETLY_CLAIM_WAIT_MS", "500")
            .env("FLEETLY_OUTBOX_BASE_MS", "100")
            .env("FLEETLY_OUTBOX_TICK_MS", "50")
            .env("FLEETLY_COMPAT_WAIT_MS", "300")
            .envs(env.iter().copied())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let stdin = c.stdin.take().unwrap();
        let out = BufReader::new(c.stdout.take().unwrap()).lines();
        let mut b = Self {
            child: c,
            stdin,
            out,
            next: 0,
        };
        b.rpc(
            "initialize",
            json!({"protocolVersion": "2025-11-25", "capabilities": {},
            "clientInfo": {"name": "test", "version": "0"}}),
        )
        .await;
        b.send(json!({"jsonrpc": "2.0", "method": "notifications/initialized"}))
            .await;
        b
    }

    async fn send(&mut self, v: Value) {
        self.stdin
            .write_all(format!("{v}\n").as_bytes())
            .await
            .unwrap();
    }

    async fn rpc(&mut self, method: &str, params: Value) -> Value {
        self.next += 1;
        let id = self.next;
        self.send(json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}))
            .await;
        loop {
            let line = tokio::time::timeout(Duration::from_secs(20), self.out.next_line())
                .await
                .expect("mcp answer")
                .unwrap()
                .expect("bridge closed stdout");
            let v: Value = serde_json::from_str(&line).unwrap();
            if v["id"] == id {
                return v;
            }
        }
    }

    async fn call(&mut self, tool: &str, args: Value) -> Value {
        self.rpc("tools/call", json!({"name": tool, "arguments": args}))
            .await
    }

    /// The tool result parsed as JSON (panics if the tool failed).
    async fn ok(&mut self, tool: &str, args: Value) -> Value {
        let r = self.call(tool, args).await;
        assert_ne!(r["result"]["isError"], true, "{tool}: {r}");
        serde_json::from_str(r["result"]["content"][0]["text"].as_str().unwrap()).unwrap()
    }
}

/// A real server, one installation token and a peer session that sends tasks to the bridge.
struct World {
    srv: Server,
    _dir: tempfile::TempDir,
    inst: String,
    peer: String,
    peer_id: String,
}

impl World {
    async fn new() -> Self {
        let (dir, store, inst) = fresh();
        let srv = Server::start(store).await;
        // The peer declares no capability: a manual mailbox that can send and receive.
        let (peer_id, peer) = srv.register(&inst, "peer", &[]).await;
        Self {
            srv,
            _dir: dir,
            inst,
            peer,
            peer_id,
        }
    }

    fn cfg(&self) -> Cfg<'_> {
        Cfg {
            url: &self.srv.url,
            token: &self.inst,
        }
    }

    async fn tool(&self, name: &str, body: Value) -> (u16, Value) {
        self.srv
            .post(&format!("tools/{name}"), &self.peer, body)
            .await
    }

    async fn sessions(&self, extra: Value) -> Vec<Value> {
        let mut b = json!({"harness": "claude"});
        for (k, v) in extra.as_object().unwrap() {
            b[k] = v.clone();
        }
        let (_, v) = self.tool("list_sessions", b).await;
        v["sessions"].as_array().cloned().unwrap_or_default()
    }

    async fn until<T>(&self, what: &str, mut f: impl AsyncFnMut() -> Option<T>) -> T {
        let end = Instant::now() + Duration::from_secs(20);
        loop {
            if let Some(v) = f().await {
                return v;
            }
            assert!(Instant::now() < end, "timed out waiting for {what}");
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    /// The online Claude session (waits for the bridge to register and heartbeat).
    async fn bridge_session(&self) -> Value {
        self.until("the bridge session", async || {
            self.sessions(json!({"presence": "online"}))
                .await
                .into_iter()
                .find(|s| s["activity"] != "unknown")
        })
        .await
    }

    async fn send_task(&self, to: &str, text: &str) -> String {
        let (s, v) = self
            .srv
            .send(&self.peer, to, text, &uuid::Uuid::now_v7().to_string())
            .await;
        assert_eq!(s, 200, "{v}");
        v["message_id"].as_str().unwrap().to_owned()
    }

    async fn status(&self, id: &str) -> Value {
        self.tool("message_status", json!({"message_id": id}))
            .await
            .1
    }

    async fn wait_delivery(&self, id: &str, want: &str) {
        self.until(&format!("delivery {want}"), async || {
            (self.status(id).await["delivery"] == want).then_some(())
        })
        .await;
    }

    async fn wait_execution(&self, id: &str, want: &str) {
        self.until(&format!("execution {want}"), async || {
            (self.status(id).await["execution"] == want).then_some(())
        })
        .await;
    }
}

fn pause() -> impl std::future::Future<Output = ()> {
    tokio::time::sleep(Duration::from_millis(150))
}

fn task_id(line: &str) -> String {
    let v: Value = serde_json::from_str(line).unwrap();
    let c = v["message"]["content"].as_str().unwrap();
    c.split("(id ")
        .nth(1)
        .unwrap()
        .split(')')
        .next()
        .unwrap()
        .to_owned()
}

async fn first_line(fc: &FakeClaude) -> String {
    let end = Instant::now() + Duration::from_secs(20);
    loop {
        if let Some(l) = fc.lines().first() {
            return l.clone();
        }
        assert!(Instant::now() < end, "nothing was written to the inbox");
        pause().await;
    }
}

#[tokio::test]
async fn task_reaches_the_inbox_and_the_reply_reaches_the_sender() {
    let w = World::new().await;
    let fc = FakeClaude::new(SID, Some("pulse"));
    let mut b = Bridge::start(w.cfg(), &fc, &[]).await;

    let tools = b.rpc("tools/list", json!({})).await;
    let names: Vec<&str> = tools["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap())
        .collect();
    for n in [
        "fleetly_reply",
        "send_message",
        "list_sessions",
        "message_status",
        "receive_messages",
        "ack_message",
        "session_mode",
        "outbox_status",
    ] {
        assert!(names.contains(&n), "missing tool {n}: {names:?}");
    }

    let s = w.bridge_session().await;
    assert_eq!(s["alias"], "pulse");
    assert_eq!(s["activation"], "automatic");
    assert_eq!(s["mode"], "accept");
    let sid = s["session_id"].as_str().unwrap();
    let secret = "do the thing\nwith \"quotes\" SECRET-77";

    // Busy session: the gateway does not even hand the task out until it is idle.
    fc.state(SID, Some("pulse"), "busy");
    w.until("busy", async || {
        (w.bridge_session().await["activity"] == "busy").then_some(())
    })
    .await;
    let id = w.send_task(sid, secret).await;
    pause().await;
    assert_eq!(w.status(&id).await["delivery"], "pending");
    assert!(fc.lines().is_empty(), "wrote into a busy session");

    fc.state(SID, Some("pulse"), "idle");
    let line = first_line(&fc).await;
    let v: Value = serde_json::from_str(&line).unwrap();
    assert_eq!(
        (v["type"].as_str(), v["message"]["role"].as_str()),
        (Some("user"), Some("user"))
    );
    // The provenance header is exact; the text follows untouched.
    let content = v["message"]["content"].as_str().unwrap();
    assert_eq!(
        content,
        format!("[fleetly] Task from alias-peer (id {id}). Reply with fleetly_reply.\n{secret}")
    );
    assert_eq!(task_id(&line), id);
    assert_eq!(w.status(&id).await["delivery"], "dispatching");

    // The turn starts: delivered and running. The model answers with fleetly_reply.
    fc.state(SID, Some("pulse"), "busy");
    w.wait_delivery(&id, "delivered").await;
    w.wait_execution(&id, "running").await;
    let bad = b
        .call("fleetly_reply", json!({"task_id": "nope", "text": "x"}))
        .await;
    assert_eq!(bad["result"]["isError"], true);

    // A send during the task carries the task as parent (depth 2), not chosen by the model.
    let sent = b
        .ok(
            "send_message",
            json!({"to_session_id": w.peer_id, "text": "hi"}),
        )
        .await;
    let child = sent["message_id"].as_str().unwrap();
    assert_eq!(sent["depth"], 2);
    assert_eq!(w.status(child).await["depth"], 2);

    b.ok("fleetly_reply", json!({"task_id": id, "text": "done it"}))
        .await;
    let st = w.status(&id).await;
    assert_eq!(st["reply"]["text"], "done it");

    // The turn ends with a reply: succeeded, not paused, the next task is written.
    fc.state(SID, Some("pulse"), "idle");
    w.wait_execution(&id, "succeeded").await;
    let id2 = w.send_task(sid, "second").await;
    w.until("second write", async || {
        (fc.lines().len() == 2).then_some(())
    })
    .await;
    assert_eq!(task_id(&fc.lines()[1]), id2);

    // After the user's turn ends nothing is open: a send has no parent (depth 1).
    fc.state(SID, Some("pulse"), "busy");
    w.wait_delivery(&id2, "delivered").await;
    b.ok("fleetly_reply", json!({"task_id": id2, "text": "ok"}))
        .await;
    fc.state(SID, Some("pulse"), "idle");
    w.wait_execution(&id2, "succeeded").await;
    let sent = b
        .ok(
            "send_message",
            json!({"to_session_id": w.peer_id, "text": "hi again"}),
        )
        .await;
    assert_eq!(sent["depth"], 1);
}

#[tokio::test]
async fn esc_cancels_the_task_and_nothing_is_relaunched_until_the_user_acts() {
    let w = World::new().await;
    let fc = FakeClaude::new(SID, None);
    let _b = Bridge::start(w.cfg(), &fc, &[]).await;
    let s = w.bridge_session().await;
    assert_eq!(
        s["alias"],
        format!(
            "{}/claude/my-proj",
            gethostname::gethostname().to_string_lossy()
        )
    );
    let sid = s["session_id"].as_str().unwrap();

    let id = w.send_task(sid, "long job").await;
    first_line(&fc).await;
    fc.state(SID, None, "busy");
    w.wait_delivery(&id, "delivered").await;
    let id2 = w.send_task(sid, "next job").await;

    // Esc: the transcript records the interruption and the turn ends without fleetly_reply.
    fc.transcript(SID, r#"{"type":"user","message":{"content":[{"type":"text","text":"[Request interrupted by user]"}]}}"#);
    fc.state(SID, None, "idle");
    w.wait_execution(&id, "cancelled").await;
    w.until("paused heartbeat", async || {
        (w.bridge_session().await["activity"] == "paused").then_some(())
    })
    .await;
    tokio::time::sleep(Duration::from_millis(1200)).await;
    assert_eq!(fc.lines().len(), 1, "a task was written again");
    assert_eq!(w.status(&id2).await["delivery"], "pending");
    assert_eq!(w.status(&id).await["delivery"], "delivered");

    // The user types something: the bridge resumes with the next task.
    fc.state(SID, None, "busy");
    pause().await;
    fc.state(SID, None, "idle");
    w.wait_delivery(&id2, "dispatching").await;
    assert_eq!(fc.lines().len(), 2);
}

#[tokio::test]
async fn a_turn_that_ends_without_reply_and_without_interruption_is_not_a_cancellation() {
    let w = World::new().await;
    let fc = FakeClaude::new(SID, Some("a"));
    let _b = Bridge::start(w.cfg(), &fc, &[]).await;
    let sid = w.bridge_session().await["session_id"]
        .as_str()
        .unwrap()
        .to_owned();
    fc.transcript(
        SID,
        r#"{"type":"user","message":{"content":"earlier turn"}}"#,
    );
    let id = w.send_task(&sid, "x").await;
    first_line(&fc).await;
    fc.state(SID, Some("a"), "busy");
    w.wait_delivery(&id, "delivered").await;
    fc.transcript(SID, r#"{"type":"assistant","message":{"content":"done"}}"#);
    fc.state(SID, Some("a"), "idle");
    w.wait_execution(&id, "succeeded").await;
    // Not paused: the next task is delivered.
    let id2 = w.send_task(&sid, "y").await;
    w.until("next write", async || (fc.lines().len() == 2).then_some(()))
        .await;
    assert_eq!(task_id(&fc.lines()[1]), id2);
}

#[tokio::test]
async fn a_user_interruption_from_an_earlier_turn_does_not_cancel_this_one() {
    let w = World::new().await;
    let fc = FakeClaude::new(SID, Some("a"));
    fc.transcript(SID, "[Request interrupted by user] long ago");
    let _b = Bridge::start(w.cfg(), &fc, &[]).await;
    let sid = w.bridge_session().await["session_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let id = w.send_task(&sid, "x").await;
    first_line(&fc).await;
    fc.state(SID, Some("a"), "busy");
    w.wait_delivery(&id, "delivered").await;
    fc.state(SID, Some("a"), "idle");
    w.wait_execution(&id, "succeeded").await;
}

#[tokio::test]
async fn no_evidence_of_a_started_turn_reports_unknown_and_never_resends() {
    let w = World::new().await;
    let fc = FakeClaude::new(SID, Some("a"));
    let _b = Bridge::start(w.cfg(), &fc, &[("FLEETLY_EVIDENCE_WAIT_MS", "400")]).await;
    let sid = w.bridge_session().await["session_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let id = w.send_task(&sid, "x").await;
    w.wait_delivery(&id, "unknown").await;
    tokio::time::sleep(Duration::from_millis(800)).await;
    assert_eq!(fc.lines().len(), 1);
    assert_eq!(w.status(&id).await["delivery"], "unknown");
}

#[tokio::test]
async fn a_dead_inbox_listener_reports_unknown() {
    let w = World::new().await;
    let fc = FakeClaude::new(SID, Some("a"));
    let _b = Bridge::start(w.cfg(), &fc, &[]).await;
    let sid = w.bridge_session().await["session_id"]
        .as_str()
        .unwrap()
        .to_owned();
    // The socket file is still there but nobody listens: connect fails.
    fc.listener.abort();
    pause().await;
    let id = w.send_task(&sid, "x").await;
    w.wait_delivery(&id, "unknown").await;
}

#[tokio::test]
async fn a_pid_reused_by_another_session_is_never_written_to() {
    let w = World::new().await;
    let fc = FakeClaude::new(SID, Some("a"));
    // Slow heartbeat and long claim wait: the gateway still believes the session is idle
    // when the task is sent, so it hands the task out while the prompt is busy.
    let _b = Bridge::start(
        w.cfg(),
        &fc,
        &[
            ("FLEETLY_HEARTBEAT_MS", "60000"),
            ("FLEETLY_CLAIM_WAIT_MS", "30000"),
        ],
    )
    .await;
    let sid = w.bridge_session().await["session_id"]
        .as_str()
        .unwrap()
        .to_owned();
    fc.state(SID, Some("a"), "busy");
    let id = w.send_task(&sid, "secret for the old session").await;
    w.wait_delivery(&id, "claimed").await;
    // The pid file now belongs to a different Claude session, at an idle prompt.
    fc.state("22222222-other-session", Some("a"), "idle");
    w.until("the refusal", async || {
        let st = w.status(&id).await;
        (st["reason"] == "session_changed").then_some(())
    })
    .await;
    pause().await;
    assert!(
        fc.lines().is_empty(),
        "wrote into a session that was not registered"
    );
}

#[tokio::test]
async fn rename_and_clear_reach_the_gateway() {
    let w = World::new().await;
    let fc = FakeClaude::new(SID, Some("old"));
    let _b = Bridge::start(w.cfg(), &fc, &[]).await;
    let first = w.bridge_session().await;

    fc.state(SID, Some("renamed"), "idle");
    w.until("rename", async || {
        (w.bridge_session().await["alias"] == "renamed").then_some(())
    })
    .await;

    // /clear: a new Claude session id is a new gateway session; the old one is closed.
    fc.state("33333333-new", Some("renamed"), "idle");
    let second = w
        .until("re-register", async || {
            w.sessions(json!({"presence": "online"}))
                .await
                .into_iter()
                .find(|s| s["session_id"] != first["session_id"])
        })
        .await;
    assert_ne!(first["session_id"], second["session_id"]);
    let offline = w.sessions(json!({"presence": "offline"})).await;
    assert!(
        offline
            .iter()
            .any(|s| s["session_id"] == first["session_id"])
    );
}

#[tokio::test]
async fn a_restarted_bridge_keeps_the_session_identity_of_the_same_claude_session() {
    let w = World::new().await;
    let fc = FakeClaude::new(SID, Some("a"));
    let mut b = Bridge::start(w.cfg(), &fc, &[]).await;
    let first = w.bridge_session().await;
    drop(b.stdin);
    let _ = tokio::time::timeout(Duration::from_secs(10), b.child.wait()).await;
    let _b2 = Bridge::start(w.cfg(), &fc, &[]).await;
    let again = w.bridge_session().await;
    assert_eq!(first["session_id"], again["session_id"]);
}

#[tokio::test]
async fn closing_stdin_closes_the_session_and_leaves_an_open_task_unknown() {
    let w = World::new().await;
    let fc = FakeClaude::new(SID, Some("a"));
    let mut b = Bridge::start(w.cfg(), &fc, &[]).await;
    let sid = w.bridge_session().await["session_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let id = w.send_task(&sid, "x").await;
    first_line(&fc).await;
    fc.state(SID, Some("a"), "busy");
    w.wait_delivery(&id, "delivered").await;
    drop(b.stdin);
    let _ = tokio::time::timeout(Duration::from_secs(10), b.child.wait())
        .await
        .expect("exit");
    w.wait_execution(&id, "unknown").await;
    assert!(w.sessions(json!({"presence": "online"})).await.is_empty());
}

#[tokio::test]
async fn declining_a_task_reaches_the_sender_with_its_reason() {
    let w = World::new().await;
    let fc = FakeClaude::new(SID, Some("a"));
    let mut b = Bridge::start(w.cfg(), &fc, &[]).await;
    let sid = w.bridge_session().await["session_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let id = w.send_task(&sid, "do something odd").await;
    first_line(&fc).await;
    fc.state(SID, Some("a"), "busy");
    w.wait_delivery(&id, "delivered").await;
    b.ok(
        "fleetly_reply",
        json!({"task_id": id, "status": "declined", "reason": "out of scope"}),
    )
    .await;
    let st = w.status(&id).await;
    assert_eq!(st["reply"]["status"], "declined");
    assert_eq!(st["reply"]["reason"], "out of scope");
}

#[tokio::test]
async fn a_declined_reply_wakes_the_sender_with_the_reason() {
    let w = World::new().await;
    let fc = FakeClaude::new(SID, Some("a"));
    let mut b = Bridge::start(w.cfg(), &fc, &[]).await;
    w.bridge_session().await;
    let sent = b
        .ok(
            "send_message",
            json!({"to_session_id": w.peer_id, "text": "please"}),
        )
        .await;
    let task = sent["message_id"].as_str().unwrap().to_owned();
    let (_, got) = w.tool("receive_messages", json!({})).await;
    assert_eq!(got["messages"][0]["id"], task.as_str(), "{got}");
    w.tool("ack_message", json!({"message_id": task})).await;
    let (code, v) = w
        .tool(
            "reply_message",
            json!({"in_reply_to": task, "status": "declined", "reason": "out of scope", "idempotency_key": "d1"}),
        )
        .await;
    assert_eq!(code, 200, "{v}");
    // The wake notice tells the model it was a refusal and why, not an empty answer.
    let line = first_line(&fc).await;
    let v: Value = serde_json::from_str(&line).unwrap();
    let content = v["message"]["content"].as_str().unwrap();
    assert!(content.contains(&task), "{content}");
    assert!(content.contains("Declined: out of scope."), "{content}");
}

#[tokio::test]
async fn session_mode_controls_activation_and_a_mailbox_task_is_read_by_the_agent() {
    let w = World::new().await;
    let fc = FakeClaude::new(SID, Some("a"));
    let mut b = Bridge::start(w.cfg(), &fc, &[]).await;
    let sid = w.bridge_session().await["session_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let m = b.ok("session_mode", json!({"mode": "mailbox_only"})).await;
    assert_eq!(m["mode"], "mailbox_only");
    assert_eq!(m["compatibility"]["compatibility"], "ok");
    let s = w.bridge_session().await;
    assert_eq!(
        (s["mode"].as_str(), s["activation"].as_str()),
        (Some("mailbox_only"), Some("manual"))
    );

    let id = w.send_task(&sid, "read me").await;
    assert_eq!(w.status(&id).await["wait_reason"], "manual_pickup");
    pause().await;
    assert!(
        fc.lines().is_empty(),
        "mailbox_only must not wake the session"
    );
    let got = b.ok("receive_messages", json!({})).await;
    assert_eq!(got["messages"][0]["text"], "read me");
    b.ok("ack_message", json!({"message_id": id})).await;
    assert_eq!(w.status(&id).await["delivery"], "delivered");

    // Back to accept: tasks wake it again.
    b.ok("session_mode", json!({"mode": "accept"})).await;
    let id2 = w.send_task(&sid, "wake up").await;
    first_line(&fc).await;
    w.wait_delivery(&id2, "dispatching").await;
}

#[tokio::test]
async fn an_incompatible_claude_registers_as_a_manual_mailbox_with_the_reason_and_never_writes() {
    let w = World::new().await;
    let fc = FakeClaude::new(SID, Some("a"));
    // The format changed: the session file has no messaging socket any more.
    fc.write_state(
        json!({"pid": std::process::id(), "sessionId": SID, "cwd": "/w/p",
        "name": "a", "status": "idle"}),
    );
    let mut b = Bridge::start(w.cfg(), &fc, &[]).await;
    let s = w
        .until("manual session", async || {
            w.sessions(json!({"presence": "online"}))
                .await
                .into_iter()
                .next()
        })
        .await;
    assert_eq!(s["activation"], "manual");
    assert_eq!(s["capabilities"], json!([]));
    let sid = s["session_id"].as_str().unwrap();
    let id = w.send_task(sid, "hello").await;
    assert_eq!(w.status(&id).await["activation"], "manual");
    pause().await;
    assert!(fc.lines().is_empty());
    let m = b.ok("session_mode", json!({"mode": "accept"})).await;
    assert_eq!(m["compatibility"]["compatibility"], "manual_mailbox");
    assert!(
        m["compatibility"]["reason"]
            .as_str()
            .unwrap()
            .contains("no inbox socket")
    );
    // The agent can still read the task from its mailbox.
    assert_eq!(
        b.ok("receive_messages", json!({})).await["messages"][0]["text"],
        "hello"
    );
}

#[tokio::test]
async fn missing_gateway_config_is_a_clear_error() {
    let fc = FakeClaude::new(SID, Some("a"));
    let out = Command::new(env!("CARGO_BIN_EXE_fleetly"))
        .args(["bridge", "claude"])
        .env("FLEETLY_CONFIG", fc.dir.path().join("none.toml"))
        .env_remove("FLEETLY_BRIDGE_URL")
        .env_remove("FLEETLY_TOKEN")
        .stdin(Stdio::null())
        .output()
        .await
        .unwrap();
    assert!(!out.status.success());
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(
        err.contains("gateway url") && err.contains("fleetly setup"),
        "{err}"
    );
}

#[tokio::test]
async fn a_claimed_task_with_attachments_gets_local_paths_that_are_removed_after_the_turn() {
    let w = World::new().await;
    let fc = FakeClaude::new(SID, Some("a"));
    let _b = Bridge::start(w.cfg(), &fc, &[]).await;
    let sid = w.bridge_session().await["session_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let up = w
        .srv
        .http
        .post(format!("{}/v1/attachments?name=diff.patch", w.srv.url))
        .bearer_auth(&w.peer)
        .header("content-type", "text/x-diff")
        .body("the patch bytes")
        .send()
        .await
        .unwrap();
    assert_eq!(up.status(), 201);
    let att = up.json::<Value>().await.unwrap()["attachment_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let (s, v) = w
        .tool(
            "send_message",
            json!({"to_session_id": sid, "text": "review", "idempotency_key": "att-1",
                   "attachment_ids": [att]}),
        )
        .await;
    assert_eq!(s, 200, "{v}");
    let id = v["message_id"].as_str().unwrap().to_owned();
    let line = first_line(&fc).await;
    let content = serde_json::from_str::<Value>(&line).unwrap()["message"]["content"]
        .as_str()
        .unwrap()
        .to_owned();
    let path = content
        .split("\n- ")
        .nth(1)
        .expect("a local path")
        .trim()
        .to_owned();
    assert!(path.ends_with("diff.patch"), "{path}");
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "the patch bytes");
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }
    fc.state(SID, Some("a"), "busy");
    w.wait_delivery(&id, "delivered").await;
    fc.transcript(SID, "{}");
    fc.state(SID, Some("a"), "idle");
    w.wait_execution(&id, "succeeded").await;
    w.until("local copy removed", async || {
        (!Path::new(&path).exists()).then_some(())
    })
    .await;
}

#[tokio::test]
async fn send_message_survives_an_unreachable_gateway_through_the_durable_outbox() {
    use fleetly::domain::SystemClock;
    use fleetly::server::{ServerConfig, serve_on};
    use fleetly::store::{Config, Store};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU16, Ordering};

    // A fixed port so the server can come back at the same address, with the same data dir.
    let data = tempfile::tempdir().unwrap();
    let store = Store::open(Config::new(data.path()), Arc::new(SystemClock)).unwrap();
    let inst = store.create_installation("t").unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let url = format!("http://{addr}");
    let (stop, rx) = tokio::sync::oneshot::channel::<()>();
    let task = tokio::spawn(serve_on(
        listener,
        ServerConfig::default(),
        store,
        async move {
            let _ = rx.await;
        },
    ));
    let http = reqwest::Client::new();
    let post = |path: &'static str, tok: String, body: Value| {
        let (http, url) = (http.clone(), url.clone());
        async move {
            let r = http
                .post(format!("{url}/v1/{path}"))
                .bearer_auth(tok)
                .json(&body)
                .send()
                .await
                .unwrap();
            (
                r.status().as_u16(),
                r.json::<Value>().await.unwrap_or(Value::Null),
            )
        }
    };
    let (_, peer) = post(
        "register",
        inst.clone(),
        json!({"harness": "omp", "machine": "m", "alias": "peer", "external_id": "p", "capabilities": []}),
    )
    .await;
    let (peer_id, peer_tok) = (
        peer["session_id"].as_str().unwrap().to_owned(),
        peer["session_token"].as_str().unwrap().to_owned(),
    );

    let fc = FakeClaude::new(SID, Some("a"));
    let mut b = Bridge::start(
        Cfg {
            url: &url,
            token: &inst,
        },
        &fc,
        &[],
    )
    .await;
    tokio::time::sleep(Duration::from_millis(600)).await;

    // The gateway goes away (graceful stop releases the data dir).
    let _ = stop.send(());
    task.await.unwrap().unwrap();
    let k = b
        .ok(
            "send_message",
            json!({"to_session_id": peer_id, "text": "kept SECRET-OUTBOX", "idempotency_key": "key-1"}),
        )
        .await;
    assert_eq!(k["queued"], true);
    let bad = b
        .ok(
            "send_message",
            json!({"to_session_id": "does-not-exist", "text": "x", "idempotency_key": "key-2"}),
        )
        .await;
    assert_eq!(bad["queued"], true);

    // The file is private, under the XDG state dir, and kept the key.
    let file = fc
        .state_dir()
        .join("fleetly/outbox")
        .join(format!("{SID}.json"));
    let raw = std::fs::read_to_string(&file).unwrap();
    assert!(raw.contains("key-1") && raw.contains("key-2"));
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            std::fs::metadata(&file).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }
    let _ = AtomicU16::new(0).load(Ordering::Relaxed);

    // The gateway comes back on the same address and data dir: both are retried.
    let store = Store::open(Config::new(data.path()), Arc::new(SystemClock)).unwrap();
    let listener = tokio::net::TcpListener::bind(addr).await.unwrap();
    let (stop, rx) = tokio::sync::oneshot::channel::<()>();
    let task = tokio::spawn(serve_on(
        listener,
        ServerConfig::default(),
        store,
        async move {
            let _ = rx.await;
        },
    ));
    let end = Instant::now() + Duration::from_secs(30);
    let status = loop {
        let s = b.ok("outbox_status", json!({})).await;
        let sends = s["sends"].as_array().unwrap().clone();
        if sends.iter().all(|e| e["state"] != "queued") {
            break sends;
        }
        assert!(Instant::now() < end, "outbox never settled: {sends:?}");
        tokio::time::sleep(Duration::from_millis(100)).await;
    };
    let by = |key: &str| {
        status
            .iter()
            .find(|e| e["idempotency_key"] == key)
            .unwrap()
            .clone()
    };
    assert_eq!(by("key-1")["state"], "accepted");
    assert_eq!(by("key-2")["state"], "failed");
    assert_eq!(by("key-2")["error"], "unavailable_or_forbidden");

    // Exactly one task reached the peer, with the original text; the file kept no content.
    let (_, got) = post("tools/receive_messages", peer_tok.clone(), json!({})).await;
    let msgs = got["messages"].as_array().unwrap();
    assert_eq!(msgs.len(), 1, "{got}");
    assert_eq!(msgs[0]["text"], "kept SECRET-OUTBOX");
    assert!(
        !std::fs::read_to_string(&file)
            .unwrap()
            .contains("SECRET-OUTBOX")
    );
    drop(b);
    let _ = stop.send(());
    task.await.unwrap().unwrap();
}

/// A gateway that can be stopped and started again at the same address and data dir.
struct Gw {
    data: tempfile::TempDir,
    addr: std::net::SocketAddr,
    inst: String,
    http: reqwest::Client,
    stop: Option<tokio::sync::oneshot::Sender<()>>,
    task: Option<JoinHandle<fleetly::domain::Result<()>>>,
}

impl Gw {
    async fn new() -> Self {
        use fleetly::domain::SystemClock;
        use fleetly::store::{Config, Store};
        let data = tempfile::tempdir().unwrap();
        let store = Store::open(Config::new(data.path()), Arc::new(SystemClock)).unwrap();
        let inst = store.create_installation("t").unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let mut g = Self {
            data,
            addr,
            inst,
            http: reqwest::Client::new(),
            stop: None,
            task: None,
        };
        g.serve(store, listener);
        g
    }

    fn serve(&mut self, store: fleetly::store::Store, listener: tokio::net::TcpListener) {
        let (tx, rx) = tokio::sync::oneshot::channel::<()>();
        self.task = Some(tokio::spawn(fleetly::server::serve_on(
            listener,
            fleetly::server::ServerConfig::default(),
            store,
            async move {
                let _ = rx.await;
            },
        )));
        self.stop = Some(tx);
    }

    fn url(&self) -> String {
        format!("http://{}", self.addr)
    }

    async fn down(&mut self) {
        let _ = self.stop.take().unwrap().send(());
        self.task.take().unwrap().await.unwrap().unwrap();
    }

    async fn up(&mut self) {
        use fleetly::domain::SystemClock;
        use fleetly::store::{Config, Store};
        let store = Store::open(Config::new(self.data.path()), Arc::new(SystemClock)).unwrap();
        let listener = tokio::net::TcpListener::bind(self.addr).await.unwrap();
        self.serve(store, listener);
    }

    async fn post(&self, path: &str, tok: &str, body: Value) -> (u16, Value) {
        let r = self
            .http
            .post(format!("{}/v1/{path}", self.url()))
            .bearer_auth(tok)
            .json(&body)
            .send()
            .await
            .unwrap();
        (
            r.status().as_u16(),
            r.json::<Value>().await.unwrap_or(Value::Null),
        )
    }

    /// A peer session; returns (session id, session token).
    async fn peer(&self) -> (String, String) {
        let (_, p) = self
            .post(
                "register",
                &self.inst,
                json!({"harness": "omp", "machine": "m", "alias": "peer", "external_id": "p", "capabilities": []}),
            )
            .await;
        (
            p["session_id"].as_str().unwrap().to_owned(),
            p["session_token"].as_str().unwrap().to_owned(),
        )
    }

    async fn wait_for<T>(&self, what: &str, mut f: impl AsyncFnMut() -> Option<T>) -> T {
        let end = Instant::now() + Duration::from_secs(40);
        loop {
            if let Some(v) = f().await {
                return v;
            }
            assert!(Instant::now() < end, "timed out waiting for {what}");
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }
}

fn start_cfg<'a>(g: &'a Gw, url: &'a str) -> Cfg<'a> {
    Cfg {
        url,
        token: &g.inst,
    }
}

#[tokio::test]
async fn reports_survive_a_gateway_outage_longer_than_a_few_seconds() {
    let mut g = Gw::new().await;
    let (_, peer) = g.peer().await;
    let fc = FakeClaude::new(SID, Some("a"));
    let url = g.url();
    let _b = Bridge::start(start_cfg(&g, &url), &fc, &[]).await;
    let target = g
        .wait_for("the bridge session", async || {
            let (_, v) = g
                .post("tools/list_sessions", &peer, json!({"harness": "claude"}))
                .await;
            v["sessions"]
                .as_array()?
                .iter()
                .find(|s| s["activity"] != "unknown")
                .map(|s| s["session_id"].as_str().unwrap().to_owned())
        })
        .await;
    let (_, sent) = g
        .post(
            "tools/send_message",
            &peer,
            json!({"to_session_id": target, "text": "work", "idempotency_key": "r-1"}),
        )
        .await;
    let id = sent["message_id"].as_str().unwrap().to_owned();
    first_line(&fc).await;

    // The gateway is away for longer than the old in-line retries (about 3 s) lasted.
    g.down().await;
    fc.state(SID, Some("a"), "busy");
    let reports = fc.state_dir().join("fleetly/reports");
    g.wait_for("the report to be saved", async || {
        let saved = std::fs::read_dir(&reports)
            .ok()?
            .flatten()
            .any(|f| f.path().extension().is_some_and(|e| e == "json"));
        saved.then_some(())
    })
    .await;
    fc.state(SID, Some("a"), "idle");
    tokio::time::sleep(Duration::from_secs(4)).await;
    g.up().await;
    g.wait_for("delivered and succeeded", async || {
        let (_, v) = g
            .post("tools/message_status", &peer, json!({"message_id": id}))
            .await;
        (v["delivery"] == "delivered" && v["execution"] == "succeeded").then_some(())
    })
    .await;
    g.down().await;
}

#[tokio::test]
async fn a_user_turn_alone_is_not_evidence_that_the_message_was_admitted() {
    let w = World::new().await;
    let fc = FakeClaude::new(SID, Some("a"));
    let _b = Bridge::start(w.cfg(), &fc, &[]).await;
    let sid = w.bridge_session().await["session_id"]
        .as_str()
        .unwrap()
        .to_owned();
    // The inbox drops the line, then the user types something of their own.
    fc.admit.store(false, std::sync::atomic::Ordering::Relaxed);
    let id = w.send_task(&sid, "x").await;
    first_line(&fc).await;
    fc.transcript(
        SID,
        r#"{"type":"user","message":{"role":"user","content":"hello, typed by the user"}}"#,
    );
    fc.state(SID, Some("a"), "busy");
    w.wait_delivery(&id, "unknown").await;
}

#[tokio::test]
async fn sends_queued_before_a_clear_are_still_retried_afterwards() {
    let mut g = Gw::new().await;
    let (peer_id, _) = g.peer().await;
    let fc = FakeClaude::new(SID, Some("a"));
    let url = g.url();
    let mut b = Bridge::start(start_cfg(&g, &url), &fc, &[]).await;
    tokio::time::sleep(Duration::from_millis(600)).await;
    g.down().await;
    let k = b
        .ok(
            "send_message",
            json!({"to_session_id": peer_id, "text": "before clear", "idempotency_key": "clr-1"}),
        )
        .await;
    assert_eq!(k["queued"], true);
    // /clear: Claude keeps the process and starts a new session id.
    fc.state("22222222-aaaa-bbbb-cccc-000000000002", Some("a"), "idle");
    let status = b.ok("outbox_status", json!({})).await;
    assert_eq!(status["sends"].as_array().unwrap().len(), 1, "{status}");
    g.up().await;
    let end = Instant::now() + Duration::from_secs(40);
    loop {
        let s = b.ok("outbox_status", json!({})).await;
        if s["sends"][0]["state"] == "accepted" {
            break;
        }
        assert!(Instant::now() < end, "never retried after /clear: {s}");
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    g.down().await;
}

/// Session id of the bridge's session as the peer sees it.
async fn bridge_sid(g: &Gw, peer_tok: &str) -> String {
    g.wait_for("the bridge session", async || {
        let (_, v) = g
            .post(
                "tools/list_sessions",
                peer_tok,
                json!({"harness": "claude"}),
            )
            .await;
        v["sessions"]
            .as_array()?
            .iter()
            .find(|s| s["activity"] != "unknown")
            .map(|s| s["session_id"].as_str().unwrap().to_owned())
    })
    .await
}

/// One message at the peer, sent by `sender`, accepted in the outbox of `b`.
async fn settle_and_check_sender(g: &Gw, b: &mut Bridge, peer_tok: &str, sender: &str) {
    let end = Instant::now() + Duration::from_secs(40);
    loop {
        let s = b.ok("outbox_status", json!({})).await;
        if s["sends"][0]["state"] == "accepted" {
            break;
        }
        assert!(Instant::now() < end, "never delivered: {s}");
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    let (_, got) = g.post("tools/receive_messages", peer_tok, json!({})).await;
    let msgs = got["messages"].as_array().unwrap();
    assert_eq!(msgs.len(), 1, "{got}");
    assert_eq!(msgs[0]["from_session_id"], sender, "{got}");
}

#[tokio::test]
async fn a_send_queued_before_a_clear_keeps_its_own_sender_session() {
    let mut g = Gw::new().await;
    let (peer_id, peer_tok) = g.peer().await;
    let fc = FakeClaude::new(SID, Some("a"));
    let url = g.url();
    let mut b = Bridge::start(start_cfg(&g, &url), &fc, &[]).await;
    let old = bridge_sid(&g, &peer_tok).await;
    g.down().await;
    b.ok(
        "send_message",
        json!({"to_session_id": peer_id, "text": "before clear", "idempotency_key": "own-1"}),
    )
    .await;
    fc.state("22222222-aaaa-bbbb-cccc-000000000002", Some("a"), "idle");
    g.up().await;
    settle_and_check_sender(&g, &mut b, &peer_tok, &old).await;
    g.down().await;
}

#[tokio::test]
async fn a_send_left_by_a_restarted_claude_drains_as_its_own_session() {
    let mut g = Gw::new().await;
    let (peer_id, peer_tok) = g.peer().await;
    let fc = FakeClaude::new(SID, Some("a"));
    let url = g.url();
    let mut b = Bridge::start(start_cfg(&g, &url), &fc, &[]).await;
    let old = bridge_sid(&g, &peer_tok).await;
    g.down().await;
    b.ok(
        "send_message",
        json!({"to_session_id": peer_id, "text": "left behind", "idempotency_key": "own-2"}),
    )
    .await;
    drop(b.stdin);
    let _ = tokio::time::timeout(Duration::from_secs(10), b.child.wait()).await;
    // Claude restarted without --resume: a different session id.
    fc.state("33333333-aaaa-bbbb-cccc-000000000003", Some("a"), "idle");
    let mut b2 = Bridge::start(start_cfg(&g, &url), &fc, &[]).await;
    g.up().await;
    settle_and_check_sender(&g, &mut b2, &peer_tok, &old).await;
    g.down().await;
}

#[tokio::test]
async fn the_model_can_only_attach_files_from_the_session_folders() {
    let w = World::new().await;
    let fc = FakeClaude::new(SID, Some("a"));
    let allowed = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    std::fs::write(allowed.path().join("ok.txt"), "fine").unwrap();
    std::fs::write(outside.path().join("id_rsa"), "PRIVATE KEY").unwrap();
    std::os::unix::fs::symlink(
        outside.path().join("id_rsa"),
        allowed.path().join("innocent.txt"),
    )
    .unwrap();
    std::fs::File::create(allowed.path().join("big.bin"))
        .unwrap()
        .set_len(26 * 1024 * 1024)
        .unwrap();
    let dirs = allowed.path().to_string_lossy().into_owned();
    let mut b = Bridge::start(
        w.cfg(),
        &fc,
        &[("FLEETLY_BRIDGE_ATTACHMENT_DIRS", dirs.as_str())],
    )
    .await;
    let p = |f: &Path| f.to_string_lossy().into_owned();
    for (what, path) in [
        ("outside the folders", p(&outside.path().join("id_rsa"))),
        (
            "a symlink out of them",
            p(&allowed.path().join("innocent.txt")),
        ),
        ("a device", "/dev/zero".to_owned()),
        ("over 25 MB", p(&allowed.path().join("big.bin"))),
    ] {
        let r = b
            .call(
                "send_message",
                json!({"to_session_id": w.peer_id, "text": "x", "attachments": [{"path": path}]}),
            )
            .await;
        assert_eq!(r["result"]["isError"], true, "{what}: {r}");
        let msg = r["result"]["content"][0]["text"].as_str().unwrap();
        assert!(msg.contains("attachment_not_allowed"), "{what}: {msg}");
    }
    let ok = b
        .ok(
            "send_message",
            json!({"to_session_id": w.peer_id, "text": "x",
                   "attachments": [{"path": p(&allowed.path().join("ok.txt"))}]}),
        )
        .await;
    assert!(ok["message_id"].is_string(), "{ok}");
}
