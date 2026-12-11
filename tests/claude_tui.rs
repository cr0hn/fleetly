//! Real Claude Code TUI in tmux (private socket, throw-away dir, project-scope `.mcp.json`
//! pointing at the built bridge) against the real server (in-process, temp data dir). Never
//! touches the user's Claude settings.
//!
//! Both tests are `#[ignore]` because they need `claude` and `tmux`; run them with
//! `cargo test --test claude_tui -- --ignored --test-threads=1`.
//! - `inbox_format_still_works_without_model`: the loud canary for the undocumented inbox socket
//!   (session file, one JSON line per message, interruption marker in the transcript). Points
//!   Claude at a dead API URL, so it costs no model turn.
//! - `real_model_turns`: 2 real model turns (reply; permission prompt then Esc).
//!
//! Cleanup, also when a test fails: the tmux server and its socket file, the temporary trust
//! entry in `~/.claude.json` (only that key) and the temporary transcript directory.

mod server_support;

use std::path::PathBuf;
use std::process::Command;
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use server_support::{Server, fresh};

struct Tui {
    sock: String,
    dir: PathBuf,
    srv: Server,
    peer: String,
    _data: tempfile::TempDir,
    _guard: tempfile::TempDir,
}

impl Tui {
    async fn start(name: &str, env: &[(&str, &str)]) -> Self {
        let (data, store, inst) = fresh();
        let srv = Server::start(store).await;
        let (_, peer) = srv.register(&inst, "peer", &[]).await;
        let guard = tempfile::Builder::new()
            .prefix("fltui")
            .tempdir_in("/tmp")
            .unwrap();
        let dir = guard.path().canonicalize().unwrap();
        std::fs::create_dir(dir.join(".claude")).unwrap();
        std::fs::write(
            dir.join(".mcp.json"),
            json!({"mcpServers": {"fleetly": {"command": env!("CARGO_BIN_EXE_fleetly"),
                "args": ["bridge", "claude"],
                "env": {"FLEETLY_CONFIG": dir.join("none.toml"),
                        "FLEETLY_BRIDGE_URL": srv.url, "FLEETLY_TOKEN": inst,
                        "XDG_STATE_HOME": dir.join("state")}}}})
            .to_string(),
        )
        .unwrap();
        // Project scope only: auto-approve this one server, no prompt for the reply tool,
        // and force a permission prompt for `touch` whatever the user-level rules say.
        std::fs::write(
            dir.join(".claude/settings.json"),
            json!({"enableAllProjectMcpServers": true,
                   "permissions": {"allow": ["mcp__fleetly__fleetly_reply"], "ask": ["Bash(touch:*)"]}}).to_string(),
        ).unwrap();
        let sock = format!("fleetly-tui-{}", std::process::id());
        let envs: String = env.iter().map(|(k, v)| format!("{k}={v} ")).collect();
        // From here on `Drop` cleans up, even if a wait below panics.
        let t = Self {
            sock,
            dir,
            srv,
            peer,
            _data: data,
            _guard: guard,
        };
        t.tmux(&[
            "new-session",
            "-d",
            "-x",
            "180",
            "-y",
            "45",
            "-c",
            t.dir.to_str().unwrap(),
            &format!("env {envs}claude --name {name}"),
        ]);
        t.wait_pane("Yes, I trust this folder", 60).await;
        tokio::time::sleep(Duration::from_secs(1)).await;
        t.keys(&["Down"]);
        tokio::time::sleep(Duration::from_millis(500)).await;
        t.keys(&["Enter"]);
        let end = Instant::now() + Duration::from_secs(60);
        while t.session().await.is_none() {
            assert!(
                Instant::now() < end,
                "bridge never registered. Pane:\n{}",
                t.pane()
            );
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
        t
    }

    async fn tool(&self, name: &str, body: Value) -> Value {
        self.srv
            .post(&format!("tools/{name}"), &self.peer, body)
            .await
            .1
    }

    /// The online Claude session of the bridge, once it reports its activity.
    async fn session(&self) -> Option<Value> {
        let v = self
            .tool(
                "list_sessions",
                json!({"harness": "claude", "presence": "online"}),
            )
            .await;
        v["sessions"]
            .as_array()?
            .iter()
            .find(|s| s["activity"] != "unknown")
            .cloned()
    }

    async fn session_id(&self) -> String {
        self.session().await.unwrap()["session_id"]
            .as_str()
            .unwrap()
            .to_owned()
    }

    async fn send(&self, text: &str) -> String {
        let sid = self.session_id().await;
        let (s, v) = self
            .srv
            .send(&self.peer, &sid, text, &uuid::Uuid::now_v7().to_string())
            .await;
        assert_eq!(s, 200, "{v}");
        v["message_id"].as_str().unwrap().to_owned()
    }

    async fn status(&self, id: &str) -> Value {
        self.tool("message_status", json!({"message_id": id})).await
    }

    fn tmux(&self, args: &[&str]) -> String {
        let o = Command::new("tmux")
            .arg("-L")
            .arg(&self.sock)
            .args(args)
            .output()
            .unwrap();
        String::from_utf8_lossy(&o.stdout).into_owned()
    }

    fn pane(&self) -> String {
        self.tmux(&["capture-pane", "-p"])
    }

    fn keys(&self, keys: &[&str]) {
        let mut a = vec!["send-keys"];
        a.extend(keys);
        self.tmux(&a);
    }

    fn type_text(&self, text: &str) {
        self.tmux(&["send-keys", "-l", text]);
        self.keys(&["Enter"]);
    }

    async fn wait_pane(&self, needle: &str, secs: u64) {
        let end = Instant::now() + Duration::from_secs(secs);
        while !self.pane().contains(needle) {
            assert!(
                Instant::now() < end,
                "pane never showed {needle:?}:\n{}",
                self.pane()
            );
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
    }

    /// Wait until `field` (`delivery` or `execution`) of the task is `want`.
    async fn wait_status(&self, id: &str, field: &str, want: &str, secs: u64) {
        let end = Instant::now() + Duration::from_secs(secs);
        loop {
            let st = self.status(id).await;
            if st[field] == want {
                return;
            }
            assert!(
                Instant::now() < end,
                "task {id}: {field} is {}, wanted {want:?}. Pane:\n{}",
                st[field],
                self.pane()
            );
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
    }
}

impl Drop for Tui {
    fn drop(&mut self) {
        self.tmux(&["send-keys", "-l", "/exit"]);
        self.tmux(&["send-keys", "Enter"]);
        // Let Claude exit by itself: it rewrites ~/.claude.json on the way out.
        for _ in 0..40 {
            if !self.tmux(&["list-sessions"]).contains(':') {
                break;
            }
            std::thread::sleep(Duration::from_millis(250));
        }
        self.tmux(&["kill-server"]);
        // tmux leaves its socket file behind when the server dies: remove this run's only.
        if let Ok(o) = Command::new("id").arg("-u").output() {
            let uid = String::from_utf8_lossy(&o.stdout).trim().to_owned();
            let _ = std::fs::remove_file(format!("/tmp/tmux-{uid}/{}", self.sock));
        }
        // Other live Claude sessions also rewrite ~/.claude.json: repeat until the key stays gone.
        let script = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/support/untrust_claude.py"
        );
        for _ in 0..3 {
            let _ = Command::new("python3")
                .args(["-I", script])
                .arg(&self.dir)
                .status();
            std::thread::sleep(Duration::from_secs(2));
        }
    }
}

#[tokio::test]
#[ignore = "needs claude and tmux; run with --ignored"]
async fn inbox_format_still_works_without_model() {
    let t = Tui::start(
        "tui-canary",
        &[("ANTHROPIC_BASE_URL", "http://127.0.0.1:9")],
    )
    .await;
    assert_eq!(t.session().await.unwrap()["alias"], "tui-canary");

    let id = t.send("CANARY-TEXT please do nothing").await;
    // If the socket format or the session file layout changed, this is where it breaks.
    t.wait_status(&id, "delivery", "delivered", 40).await;
    t.wait_pane("CANARY-TEXT", 60).await;
    let pane = t.pane();
    assert!(
        pane.contains("[fleetly] Task from alias-peer") && pane.contains(&id[..8]),
        "{pane}"
    );

    // Esc stops the turn: the bridge saw the interruption in the transcript (format canary),
    // reports cancelled and never relaunches it.
    t.keys(&["Escape"]);
    t.wait_status(&id, "execution", "cancelled", 30).await;
    tokio::time::sleep(Duration::from_secs(5)).await;
    assert_eq!(t.pane().matches("[fleetly] Task from").count(), 1);
    assert_eq!(t.status(&id).await["delivery"], "delivered");

    // /rename and /clear reach the gateway.
    t.type_text("/rename renamed-tui");
    let end = Instant::now() + Duration::from_secs(30);
    while t
        .session()
        .await
        .is_none_or(|s| s["alias"] != "renamed-tui")
    {
        assert!(Instant::now() < end, "rename never reached the gateway");
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    let before = t.session_id().await;
    t.type_text("/clear");
    let end = Instant::now() + Duration::from_secs(30);
    while t
        .session()
        .await
        .is_none_or(|s| s["session_id"] == before.as_str())
    {
        assert!(Instant::now() < end, "no new session after /clear");
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
}

#[tokio::test]
#[ignore = "needs claude and tmux and spends 2 real model turns; run with --ignored"]
async fn real_model_turns() {
    let t = Tui::start("tui-real", &[]).await;

    // Turn 1: the task is visible, runs, and its reply reaches the server and the sender.
    let a = t.send("Answer with the single word PONG-4417.").await;
    t.wait_status(&a, "execution", "succeeded", 120).await;
    let st = t.status(&a).await;
    assert!(
        st["reply"]["text"]
            .as_str()
            .unwrap_or("")
            .contains("PONG-4417"),
        "{st}"
    );
    assert!(t.pane().contains("[fleetly] Task from alias-peer"));

    // Turn 2: a permission-requiring action still asks. Esc then cancels it.
    let b = t
        .send("Run the shell command `touch fleetly-probe.txt` and then answer done.")
        .await;
    t.wait_pane("Do you want to proceed", 120).await;
    assert!(
        !t.dir.join("fleetly-probe.txt").exists(),
        "ran without asking"
    );
    t.keys(&["Escape"]);
    t.wait_status(&b, "execution", "cancelled", 30).await;
    assert!(!t.dir.join("fleetly-probe.txt").exists());
    // Without relaunch: the task was written once.
    tokio::time::sleep(Duration::from_secs(5)).await;
    assert_eq!(t.pane().matches("Task from alias-peer").count(), 2);
    assert_eq!(t.status(&b).await["delivery"], "delivered");
}
