//! Real Codex: a private `CODEX_HOME` with a daemon, a plain TUI thread plus one more thread,
//! and the built `fleetly bridge codex` as their MCP server. Spends at most one model turn, so
//! it runs only with `FLEETLY_REAL_CODEX=1`. `auth.json` is copied in and deleted with the dir.

mod server_support;

use std::process::Command;
use std::time::{Duration, Instant};

use fleetly::bridge::codex::CodexClient;
use serde_json::json;
use server_support::{ALL, Server, fresh};

fn run(home: &std::path::Path, args: &[&str]) -> String {
    let o = Command::new("codex")
        .env("CODEX_HOME", home)
        .args(args)
        .output()
        .unwrap();
    String::from_utf8_lossy(&o.stdout).into_owned()
}

fn ps() -> Vec<(u32, u32, String)> {
    let o = Command::new("ps")
        .args(["-axo", "pid=,ppid=,command="])
        .output()
        .unwrap();
    String::from_utf8_lossy(&o.stdout)
        .lines()
        .filter_map(|l| {
            let mut p = l.split_whitespace();
            let (pid, ppid) = (p.next()?.parse().ok()?, p.next()?.parse().ok()?);
            Some((pid, ppid, p.collect::<Vec<_>>().join(" ")))
        })
        .collect()
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs FLEETLY_REAL_CODEX=1 and spends quota"]
async fn real_codex_runs_one_bridge_per_thread_and_never_mixes_them() {
    assert_eq!(
        std::env::var("FLEETLY_REAL_CODEX").as_deref(),
        Ok("1"),
        "set FLEETLY_REAL_CODEX=1 to spend real Codex quota"
    );
    let (_data, store, inst) = fresh();
    let srv = Server::start(store).await;
    let home = tempfile::Builder::new()
        .prefix("fr")
        .tempdir_in("/tmp")
        .unwrap();
    let work = tempfile::tempdir().unwrap();
    let tmux = format!("fleetly-bridge-{}", std::process::id());
    let h = home.path();
    std::fs::copy(
        std::path::Path::new(&std::env::var("HOME").unwrap()).join(".codex/auth.json"),
        h.join("auth.json"),
    )
    .unwrap();
    let cfg = h.join("fleetly.toml");
    std::fs::write(&cfg, format!("[bridge]\nurl = \"{}\"\n", srv.url)).unwrap();
    std::fs::write(
        h.join("config.toml"),
        format!(
            "approval_policy = \"never\"\nsandbox_mode = \"read-only\"\n[mcp_servers.fleetly]\ncommand = \"{}\"\nargs = [\"bridge\", \"codex\"]\ndefault_tools_approval_mode = \"approve\"\nenv = {{ FLEETLY_CONFIG = \"{}\", FLEETLY_TOKEN = \"{inst}\", XDG_CONFIG_HOME = \"{}\", CODEX_HOME = \"{}\", PATH = \"{}\" }}\n",
            env!("CARGO_BIN_EXE_fleetly"),
            cfg.display(),
            h.join("xdg").display(),
            h.display(),
            std::env::var("PATH").unwrap(),
        ),
    )
    .unwrap();
    run(h, &["app-server", "daemon", "start"]);
    let launch = format!(
        "cd {} && CODEX_HOME={} codex",
        work.path().display(),
        h.display()
    );
    let tm = |a: &[&str]| {
        Command::new("tmux")
            .args(["-L", &tmux])
            .args(a)
            .output()
            .unwrap()
    };
    tm(&[
        "new-session",
        "-d",
        "-s",
        "t",
        "-x",
        "150",
        "-y",
        "40",
        &launch,
    ]);

    let end = Instant::now() + Duration::from_secs(40);
    let client = loop {
        if let Ok(c) = CodexClient::connect(h).await
            && !c.threads().await.unwrap().is_empty()
        {
            break c;
        }
        assert!(Instant::now() < end, "no TUI thread");
        tokio::time::sleep(Duration::from_millis(500)).await;
    };
    client
        .rpc()
        .request("thread/start", json!({"cwd": work.path()}))
        .await
        .unwrap();

    let tok = srv.register(&inst, "sender", &ALL).await.1;
    let sessions = loop {
        let r = srv
            .ok("tools/list_sessions", &tok, json!({"harness": "codex"}))
            .await;
        let s = r["sessions"].as_array().unwrap().clone();
        if s.len() == 2 {
            break s;
        }
        assert!(
            Instant::now() < end + Duration::from_secs(30),
            "bridges did not register: {r}"
        );
        tokio::time::sleep(Duration::from_millis(500)).await;
    };
    // Two private bridge processes, both children of the daemon (not of the TUI).
    let procs = ps();
    let daemon: Vec<u32> = procs
        .iter()
        .filter(|(_, _, c)| {
            c.contains(&h.display().to_string()) && c.contains("app-server --listen")
        })
        .map(|p| p.0)
        .collect();
    let bridges: Vec<&(u32, u32, String)> = procs
        .iter()
        .filter(|(_, pp, c)| c.ends_with("bridge codex") && daemon.contains(pp))
        .collect();
    eprintln!(
        "daemon {daemon:?} bridges {:?}",
        bridges.iter().map(|b| (b.0, b.1)).collect::<Vec<_>>()
    );
    assert_eq!(bridges.len(), 2, "one MCP process per thread");

    // One real model turn: the task asks the model to call fleetly_reply (needs `_meta.threadId`).
    let target = sessions[0]["session_id"].as_str().unwrap();
    let (_, sent) = srv
        .send(&tok, target, "Call the fleetly_reply tool exactly once with the task id from the header above and the text pong. Do nothing else.", "real-1")
        .await;
    let id = sent["message_id"].as_str().unwrap().to_owned();
    let end = Instant::now() + Duration::from_secs(120);
    let st = loop {
        let st = srv
            .ok("tools/message_status", &tok, json!({"message_id": id}))
            .await;
        if !st["reply"].is_null() && st["execution"] == "succeeded" {
            break st;
        }
        assert!(Instant::now() < end, "no reply: {st}");
        tokio::time::sleep(Duration::from_secs(1)).await;
    };
    eprintln!(
        "reply captured={} text={}",
        st["reply"]["captured"], st["reply"]["text"]
    );
    assert_eq!(st["delivery"], "delivered");
    // The model called the tool through the real daemon: `_meta.threadId` reached the bridge.
    assert_eq!(
        st["reply"]["captured"], false,
        "the explicit reply did not land: {st}"
    );
    assert_eq!(st["reply"]["text"], "pong");

    // Cleanup: only our own processes.
    tm(&["kill-server"]);
    run(h, &["app-server", "daemon", "stop"]);
    std::thread::sleep(Duration::from_secs(1));
    for (pid, _, c) in ps() {
        if c.contains(&h.display().to_string()) || c.contains(&tmux) {
            let _ = Command::new("kill").arg(pid.to_string()).output();
        }
    }
    eprintln!("cli: {}", run(h, &["--version"]).trim());
    srv.stop().await;
    let left: Vec<_> = bridges
        .iter()
        .filter(|b| ps().iter().any(|p| p.0 == b.0))
        .collect();
    assert!(left.is_empty(), "bridge processes left: {left:?}");
}
