//! The built `fleetly serve` binary: config from the environment, `/healthz`, graceful stop
//! on SIGTERM and SIGINT, and the data directory lock released afterwards.

use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

use fleetly::domain::SystemClock;
use fleetly::store::{Config, Store};

fn start(dir: &std::path::Path, port: u16) -> Child {
    Command::new(env!("CARGO_BIN_EXE_fleetly"))
        .arg("serve")
        .env("FLEETLY_CONFIG", dir.join("none.toml"))
        .env("FLEETLY_SERVER_BIND", format!("127.0.0.1:{port}"))
        .env("FLEETLY_SERVER_DATA_DIR", dir.join("data"))
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap()
}

async fn wait_healthy(port: u16, child: &mut Child) {
    let url = format!("http://127.0.0.1:{port}/healthz");
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        if let Ok(r) = reqwest::get(&url).await {
            assert_eq!(r.status(), 200);
            assert_eq!(r.text().await.unwrap(), "ok");
            return;
        }
        assert!(child.try_wait().unwrap().is_none(), "server exited early");
        assert!(Instant::now() < deadline, "server never became healthy");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

async fn stop_with(signal: &str) {
    let dir = tempfile::tempdir().unwrap();
    let port = free_port();
    let mut child = start(dir.path(), port);
    wait_healthy(port, &mut child).await;

    // While it runs, a second server on the same data dir must be refused by the lock.
    let second = Command::new(env!("CARGO_BIN_EXE_fleetly"))
        .arg("serve")
        .env("FLEETLY_CONFIG", dir.path().join("none.toml"))
        .env("FLEETLY_SERVER_BIND", format!("127.0.0.1:{}", free_port()))
        .env("FLEETLY_SERVER_DATA_DIR", dir.path().join("data"))
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .unwrap();
    assert!(!second.success(), "second server on the same data dir");

    let killed = Command::new("kill")
        .args([signal, &child.id().to_string()])
        .status()
        .unwrap();
    assert!(killed.success());
    let deadline = Instant::now() + Duration::from_secs(15);
    let status = loop {
        if let Some(s) = child.try_wait().unwrap() {
            break s;
        }
        if Instant::now() >= deadline {
            child.kill().unwrap();
            panic!("server did not stop on {signal}");
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    };
    assert!(status.success(), "graceful stop exits 0: {status}");

    // The lock is released: the same data dir opens again.
    Store::open(Config::new(dir.path().join("data")), Arc::new(SystemClock))
        .expect("data dir lock released");
}

#[tokio::test]
async fn serve_answers_healthz_and_stops_on_sigterm() {
    stop_with("-TERM").await;
}

#[tokio::test]
async fn serve_stops_on_sigint() {
    stop_with("-INT").await;
}
