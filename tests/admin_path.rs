//! The admin socket survives a data directory too long for `sun_path`, and its failure never
//! takes the API down.
#![cfg(unix)]

mod server_support;

use server_support::{ALL, Server, open};
use std::path::Path;
use std::time::Duration;

const EXE: &str = env!("CARGO_BIN_EXE_fleetly");

async fn up(dir: &Path) {
    let sock = fleetly::server::admin_socket_path(dir);
    for _ in 0..100 {
        if sock.exists() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(30)).await;
    }
    panic!("admin socket never appeared at {}", sock.display());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_long_data_dir_still_gets_an_owner_only_admin_socket_the_cli_finds() {
    use std::os::unix::fs::PermissionsExt;
    let tmp = tempfile::TempDir::new().unwrap();
    let dir = tmp
        .path()
        .join("d".repeat(60))
        .join("e".repeat(60))
        .join("data");
    let store = open(&dir);
    let inst = store.create_installation("test").unwrap();
    let sock = fleetly::server::admin_socket_path(&dir);
    assert!(sock.as_os_str().len() < 100, "{}", sock.display());
    assert!(!sock.starts_with(&dir));
    let srv = Server::start(store).await;
    up(&dir).await;
    let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode(&sock), 0o600);
    assert_eq!(mode(sock.parent().unwrap()), 0o700);
    // The real binary cannot open the store (locked): it only works through the socket.
    let out = tokio::process::Command::new(EXE)
        .args(["token", "list"])
        .env("FLEETLY_CONFIG", dir.join("none.toml"))
        .env("FLEETLY_SERVER_DATA_DIR", &dir)
        .output()
        .await
        .unwrap();
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(out.status.success() && text.contains("test"), "{text}");
    drop(inst);
    srv.stop().await;
    assert!(!sock.exists());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_admin_socket_that_cannot_bind_does_not_stop_the_server() {
    let (dir, store, inst) = server_support::fresh();
    // A non-empty directory where the socket goes: it can neither be replaced nor bound.
    let blocker = fleetly::server::admin_socket_path(dir.path());
    std::fs::create_dir_all(blocker.join("x")).unwrap();
    let srv = Server::start(store).await;
    let (_id, tok) = srv.register(&inst, "a", &ALL).await;
    assert!(tok.starts_with("fls_"));
    srv.stop().await;
}
