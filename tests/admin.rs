//! The admin socket of a running server, and `fleetly token` / `fleetly status` through it.
#![cfg(unix)]

mod server_support;

use serde_json::{Value, json};
use server_support::{ALL, Server, fresh};
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::time::{Duration, Instant};

const EXE: &str = env!("CARGO_BIN_EXE_fleetly");

fn sock(dir: &Path) -> std::path::PathBuf {
    fleetly::server::admin_socket_path(dir)
}

fn admin(dir: &Path) -> reqwest::Client {
    reqwest::Client::builder()
        .unix_socket(sock(dir))
        .build()
        .unwrap()
}

/// `serve_on` runs in a spawned task: wait until it has bound the socket.
async fn up(dir: &Path) {
    for _ in 0..100 {
        if sock(dir).exists() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(30)).await;
    }
    panic!("admin socket never appeared");
}

/// Runs the real binary against `dir` without blocking the runtime that serves it.
async fn cli(dir: &Path, args: &[&str]) -> (bool, String, String) {
    let cfg = dir.join("none.toml");
    let out = tokio::process::Command::new(EXE)
        .args(args)
        .env("FLEETLY_CONFIG", cfg)
        .env("FLEETLY_SERVER_DATA_DIR", dir)
        .output()
        .await
        .unwrap();
    (
        out.status.success(),
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_socket_is_owner_only_and_removed_on_shutdown() {
    let (dir, store, _inst) = fresh();
    let srv = Server::start(store).await;
    up(dir.path()).await;
    let mode = std::fs::metadata(sock(dir.path()))
        .unwrap()
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(mode, 0o600);
    srv.stop().await;
    assert!(!sock(dir.path()).exists());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn token_commands_go_through_the_socket_while_serving_and_revoke_cuts_long_polls() {
    let (dir, store, _inst) = fresh();
    let cfg = fleetly::server::ServerConfig {
        // Only an explicit wake may end the long-poll below within the test's time bound.
        sweep_interval: Duration::from_secs(3600),
        ..Default::default()
    };
    let srv = Server::start_with(store, cfg).await;
    up(dir.path()).await;

    // The real binary cannot open the store (the server holds its lock): it must use the socket.
    let (ok, out, err) = cli(dir.path(), &["token", "create", "laptop"]).await;
    assert!(ok, "{err}");
    let inst = out.trim().to_owned();
    let (_id, session) = srv.register(&inst, "x", &ALL).await;
    let (ok, out, _) = cli(dir.path(), &["token", "list"]).await;
    assert!(
        ok && out.contains("laptop") && out.contains("active"),
        "{out}"
    );

    let long_poll = {
        let (http, url, tok) = (srv.http.clone(), srv.url.clone(), session.clone());
        tokio::spawn(async move {
            http.post(format!("{url}/v1/claim"))
                .bearer_auth(tok)
                .json(&json!({"wait_ms": 30000}))
                .send()
                .await
                .unwrap()
                .status()
                .as_u16()
        })
    };
    while tokio::net::UnixStream::connect(sock(dir.path()))
        .await
        .is_err()
    {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let t = Instant::now();
    let (ok, out, err) = cli(dir.path(), &["token", "revoke", "laptop"]).await;
    assert!(ok, "{err}");
    assert!(out.contains("Revoked"));
    let status = tokio::time::timeout(Duration::from_secs(3), long_poll)
        .await
        .expect("revoke cuts the long-poll")
        .unwrap();
    assert!(status >= 400, "{status}");
    assert!(t.elapsed() < Duration::from_secs(3));
    // New requests fail at once, both with the session token and the installation token.
    let (s, _) = srv
        .post(
            "heartbeat",
            &session,
            json!({"alias": "x", "activity": "idle"}),
        )
        .await;
    assert!(s == 409 || s == 401, "{s}");
    let (s, _) = srv.post("register", &inst, json!({})).await;
    assert!(s >= 400);
    let (_, out, _) = cli(dir.path(), &["token", "list"]).await;
    assert!(out.contains("revoked"), "{out}");
    srv.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn status_shows_sessions_and_task_counts_but_never_content() {
    let (dir, store, inst) = fresh();
    let srv = Server::start(store).await;
    up(dir.path()).await;
    let (_a_id, a) = srv.register(&inst, "a", &ALL).await;
    let (b_id, _b) = srv.register(&inst, "b", &["wake_idle"]).await;
    srv.send(&a, &b_id, "SECRET-TASK-TEXT-1", "k1").await;

    let v: Value = admin(dir.path())
        .get("http://fleetly/status")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(v["sessions"].as_array().unwrap().len(), 2);
    let s = v["sessions"][0].clone();
    for k in [
        "alias",
        "harness",
        "machine",
        "presence",
        "activity",
        "mode",
        "capabilities",
    ] {
        assert!(!s[k].is_null(), "{k}");
    }
    assert_eq!(v["tasks"]["pending"], 1);
    assert!(!v.to_string().contains("SECRET"));

    let (ok, out, err) = cli(dir.path(), &["status"]).await;
    assert!(ok, "{err}");
    assert!(
        out.contains("alias-a") && out.contains("online") && out.contains("pending"),
        "{out}"
    );
    assert!(!out.contains("SECRET"));
    srv.stop().await;

    // Without a server the same command reads the data directory.
    let (ok, out, err) = cli(dir.path(), &["status"]).await;
    assert!(ok, "{err}");
    assert!(
        out.contains("Sessions: 2") && out.contains("pending"),
        "{out}"
    );
    let (ok, out, _) = cli(dir.path(), &["token", "create", "second"]).await;
    assert!(ok && out.trim().starts_with("flt_"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_stale_socket_file_does_not_stop_a_new_server_nor_the_direct_fallback() {
    let (dir, store, _inst) = fresh();
    drop(store);
    // A crashed server leaves its socket file behind.
    drop(std::os::unix::net::UnixListener::bind(sock(dir.path())).unwrap());
    assert!(sock(dir.path()).exists());
    let (ok, out, err) = cli(dir.path(), &["token", "create", "direct"]).await;
    assert!(ok, "{err}");
    assert!(out.trim().starts_with("flt_"));
    let srv = Server::start(server_support::open(dir.path())).await;
    // The stale file is replaced, not mistaken for a live server.
    while tokio::net::UnixStream::connect(sock(dir.path()))
        .await
        .is_err()
    {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let (ok, _, err) = cli(dir.path(), &["token", "create", "viasocket"]).await;
    assert!(ok, "{err}");
    srv.stop().await;
}
