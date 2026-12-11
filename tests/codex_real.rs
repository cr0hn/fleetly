//! Real Codex check: a plain `codex` TUI in tmux, attached to a private daemon, driven
//! through the bridge. Spends model quota (one turn per test), so it only runs with
//! `FLEETLY_REAL_CODEX=1`. Everything lives in a private temp `CODEX_HOME` (the only
//! file copied in is `auth.json`, deleted with the directory).

use std::path::Path;
use std::process::Command;
use std::time::{Duration, Instant};

use fleetly::bridge::codex::{
    Activity, CodexClient, DeliveryMode, DeliveryOutcome, ThreadInfo, TurnStatus,
};
use serde_json::json;
use tokio::time::sleep;

struct Env {
    home: tempfile::TempDir,
    work: tempfile::TempDir,
    tmux: String,
}

impl Env {
    fn codex(&self) -> Command {
        let mut c = Command::new("codex");
        c.env("CODEX_HOME", self.home.path());
        c
    }

    fn tmux(&self, args: &[&str]) -> String {
        let out = Command::new("tmux")
            .args(["-L", &self.tmux])
            .args(args)
            .output()
            .unwrap();
        String::from_utf8_lossy(&out.stdout).into_owned()
    }

    fn screen(&self) -> String {
        self.tmux(&["capture-pane", "-t", "t", "-p"])
    }

    /// Stops everything this test started and returns the leftovers (empty means clean).
    fn cleanup(&self) -> Vec<String> {
        self.tmux(&["kill-server"]);
        let _ = self.codex().args(["app-server", "daemon", "stop"]).output();
        let me = self.home.path().to_string_lossy().into_owned();
        let ps = Command::new("ps")
            .args(["-axo", "pid=,command="])
            .output()
            .unwrap();
        let mut left: Vec<String> = String::from_utf8_lossy(&ps.stdout)
            .lines()
            .filter(|l| l.contains(&me) || l.contains(&self.tmux))
            .map(str::to_owned)
            .collect();
        // Only our own pids; a stop can take a moment to land.
        for pid in left.iter().filter_map(|l| l.split_whitespace().next()) {
            let _ = Command::new("kill").arg(pid).output();
        }
        std::thread::sleep(Duration::from_millis(500));
        let ps = Command::new("ps")
            .args(["-axo", "pid=,command="])
            .output()
            .unwrap();
        left.retain(|l| String::from_utf8_lossy(&ps.stdout).contains(l.as_str()));
        left
    }
}

impl Drop for Env {
    fn drop(&mut self) {
        let left = self.cleanup();
        eprintln!("cleanup leftovers: {left:?}");
    }
}

async fn until<T, F: AsyncFnMut() -> Option<T>>(secs: u64, what: &str, mut f: F) -> T {
    let end = Instant::now() + Duration::from_secs(secs);
    loop {
        if let Some(v) = f().await {
            return v;
        }
        assert!(Instant::now() < end, "timed out waiting for {what}");
        sleep(Duration::from_millis(500)).await;
    }
}

async fn turn_count(c: &CodexClient, thread: &str) -> usize {
    let r = c
        .rpc()
        .request(
            "thread/turns/list",
            json!({"threadId": thread, "limit": 50, "itemsView": "summary"}),
        )
        .await
        .unwrap();
    r["data"].as_array().unwrap().len()
}

fn version(cmd: &mut Command) -> String {
    String::from_utf8_lossy(&cmd.output().unwrap().stdout)
        .trim()
        .to_owned()
}

/// Reached only through `--ignored`: refuses to spend quota unless explicitly enabled.
fn require_real() {
    assert_eq!(
        std::env::var("FLEETLY_REAL_CODEX").as_deref(),
        Ok("1"),
        "set FLEETLY_REAL_CODEX=1 to spend real Codex quota"
    );
}
/// Private home + daemon + a plain `codex` TUI in tmux; returns the connected client and the TUI thread.
async fn start(policy: &str, sandbox: &str) -> (Env, CodexClient, ThreadInfo) {
    let env = Env {
        home: tempfile::tempdir().unwrap(),
        work: tempfile::tempdir().unwrap(),
        tmux: format!(
            "fleetly-test-{}-{}",
            std::process::id(),
            Instant::now().elapsed().as_nanos()
        ),
    };
    let real_home = Path::new(&std::env::var("HOME").unwrap()).join(".codex");
    std::fs::copy(
        real_home.join("auth.json"),
        env.home.path().join("auth.json"),
    )
    .unwrap();
    // Persistent config, like a user's: read-only + on-request makes a write ask the TUI user first.
    std::fs::write(
        env.home.path().join("config.toml"),
        format!("approval_policy = \"{policy}\"\nsandbox_mode = \"{sandbox}\"\n"),
    )
    .unwrap();
    assert!(
        env.codex()
            .args(["app-server", "daemon", "start"])
            .output()
            .unwrap()
            .status
            .success()
    );
    // A plain `codex`: no flags. The shell command is the only thing that differs from a user's.
    let launch = format!(
        "cd {} && CODEX_HOME={} codex",
        env.work.path().display(),
        env.home.path().display()
    );
    env.tmux(&[
        "new-session",
        "-d",
        "-s",
        "t",
        "-x",
        "160",
        "-y",
        "50",
        &launch,
    ]);
    let client = until(30, "daemon socket", async || {
        CodexClient::connect(env.home.path()).await.ok()
    })
    .await;
    let info = until(30, "TUI thread", async || {
        client.threads().await.unwrap().into_iter().next()
    })
    .await;
    eprintln!(
        "thread {} name={:?} alias={}",
        info.id,
        info.name,
        info.alias("mac")
    );
    assert_eq!(info.activity, Activity::Idle);
    let work = std::fs::canonicalize(env.work.path()).unwrap();
    assert_eq!(std::fs::canonicalize(&info.cwd).unwrap(), work);
    assert_eq!(
        info.alias("mac"),
        format!("mac/codex/{}", work.file_name().unwrap().to_string_lossy())
    );
    (env, client, info)
}

fn finish(env: &Env) {
    // Versions at the END of the run (the daemon updates itself).
    eprintln!("cli: {}", version(env.codex().arg("--version")));
    eprintln!(
        "daemon: {}",
        version(env.codex().args(["app-server", "daemon", "version"]))
    );
    let left = env.cleanup();
    assert!(left.is_empty(), "leftover processes: {left:?}");
}

/// Idle delivery, visible in the TUI, reply captured for that exact turn, dedup by message id.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs FLEETLY_REAL_CODEX=1 and spends quota"]
async fn real_a_idle_delivery_reply_and_dedup() {
    require_real();
    let (env, client, info) = start("never", "workspace-write").await;
    let s = client.session(&info.id);
    let ev = s
        .deliver(
            "Reply with exactly: PONG-A",
            DeliveryMode::Queue,
            "fleetly-a",
        )
        .await
        .unwrap();
    eprintln!("A evidence: {ev:?}");
    assert_eq!(ev.outcome, DeliveryOutcome::Started);
    assert!(ev.confirmed_in_history);
    let out = s
        .wait_turn_end(&ev.turn_id.unwrap(), Duration::from_secs(120))
        .await
        .unwrap();
    eprintln!("A outcome: {out:?}");
    assert_eq!(out.status, TurnStatus::Completed);
    assert!(out.final_message.unwrap().contains("PONG-A"));
    assert!(
        env.screen().contains("PONG-A"),
        "task not visible in the TUI:\n{}",
        env.screen()
    );
    let turns = turn_count(&client, &info.id).await;
    let again = s
        .deliver(
            "Reply with exactly: PONG-A",
            DeliveryMode::Queue,
            "fleetly-a",
        )
        .await
        .unwrap();
    assert_eq!(again.outcome, DeliveryOutcome::AlreadyDelivered);
    assert_eq!(turn_count(&client, &info.id).await, turns);
    finish(&env);
}

/// A turn that needs approval: the TUI user gets the prompt, queue is refused while busy,
/// steer joins the turn, Esc stops it and nothing relaunches it.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs FLEETLY_REAL_CODEX=1 and spends quota"]
async fn real_b_approval_steer_esc() {
    require_real();
    let (env, client, info) = start("on-request", "read-only").await;
    let s = client.session(&info.id);
    let prompt = "Use the shell tool to run exactly this command: touch fleetly-b.txt . \
                  If it is denied or refused, stop and reply DENIED-B. Never retry.";
    let ev = s
        .deliver(prompt, DeliveryMode::Queue, "fleetly-b")
        .await
        .unwrap();
    eprintln!("B evidence: {ev:?}");
    assert_eq!(ev.outcome, DeliveryOutcome::Started);
    let turn_b = ev.turn_id.unwrap();
    let mut problems = Vec::new();
    // Wait for the approval state, or for the turn to end without ever asking.
    let end = Instant::now() + Duration::from_secs(90);
    let mut activity = Activity::Busy;
    while Instant::now() < end {
        activity = s.info().await.unwrap().activity;
        if activity != Activity::Busy {
            break;
        }
        sleep(Duration::from_millis(500)).await;
    }
    eprintln!("B activity: {activity:?}\nB screen:\n{}", env.screen());
    if activity != Activity::WaitingOnUser {
        problems.push(format!("no approval state, got {activity:?}"));
    }
    if !env.screen().contains("touch fleetly-b") {
        problems.push("approval prompt not visible in the TUI".to_owned());
    }
    let queued = s
        .deliver("ignored while busy", DeliveryMode::Queue, "fleetly-b2")
        .await;
    eprintln!("B queue while busy: {queued:?}");
    if !matches!(&queued, Ok(e) if e.outcome == DeliveryOutcome::Busy) {
        problems.push(format!("queue while busy: {queued:?}"));
    }
    let steer = s
        .deliver(
            "Also say STEER-B at the end.",
            DeliveryMode::Steer,
            "fleetly-b3",
        )
        .await;
    eprintln!("B steer: {steer:?}");
    if !matches!(&steer, Ok(e) if e.outcome == DeliveryOutcome::Steered && e.turn_id.as_deref() == Some(turn_b.as_str()))
    {
        problems.push(format!("steer: {steer:?}"));
    }
    env.tmux(&["send-keys", "-t", "t", "Escape"]);
    let out = s.wait_turn_end(&turn_b, Duration::from_secs(60)).await;
    eprintln!(
        "B outcome after Esc: {out:?}\nB screen after Esc:\n{}",
        env.screen()
    );
    if !matches!(&out, Ok(o) if o.status == TurnStatus::Interrupted) {
        problems.push(format!("outcome after Esc: {out:?}"));
    }
    let turns = turn_count(&client, &info.id).await;
    sleep(Duration::from_secs(20)).await;
    if turn_count(&client, &info.id).await != turns {
        problems.push("something relaunched the turn".to_owned());
    }
    if s.info().await.unwrap().activity != Activity::Idle {
        problems.push("thread not idle after Esc".to_owned());
    }
    if env.work.path().join("fleetly-b.txt").exists() {
        problems.push("the command ran although nobody approved it".to_owned());
    }
    eprintln!("B problems: {problems:?}");
    finish(&env);
    assert!(problems.is_empty(), "{problems:?}");
}

/// A running turn (a long shell command) stopped with Esc, not relaunched.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs FLEETLY_REAL_CODEX=1 and spends quota"]
async fn real_c_esc_on_running_turn() {
    require_real();
    let (env, client, info) = start("never", "workspace-write").await;
    let s = client.session(&info.id);
    let ev = s
        .deliver(
            "Run the shell command `sleep 90` and then reply DONE-C.",
            DeliveryMode::Queue,
            "fleetly-c",
        )
        .await
        .unwrap();
    let turn_c = ev.turn_id.unwrap();
    sleep(Duration::from_secs(8)).await;
    eprintln!(
        "C activity before Esc: {:?}\nC screen:\n{}",
        s.info().await.unwrap().activity,
        env.screen()
    );
    env.tmux(&["send-keys", "-t", "t", "Escape"]);
    let out = s
        .wait_turn_end(&turn_c, Duration::from_secs(60))
        .await
        .unwrap();
    eprintln!("C outcome after Esc: {out:?}");
    assert_eq!(out.status, TurnStatus::Interrupted);
    let turns = turn_count(&client, &info.id).await;
    sleep(Duration::from_secs(20)).await;
    assert_eq!(
        turn_count(&client, &info.id).await,
        turns,
        "something relaunched the turn"
    );
    assert_eq!(s.info().await.unwrap().activity, Activity::Idle);
    finish(&env);
}
