//! The data directory is owner-only whatever the umask, and loose modes left by an older run
//! are tightened on open.

mod common;

use common::*;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

fn mode(p: &Path) -> u32 {
    std::fs::metadata(p).unwrap().permissions().mode() & 0o777
}

#[test]
fn data_dir_files_are_owner_only_under_umask_022() {
    // Process-wide, which is why this file holds no other test that depends on the umask.
    unsafe { libc::umask(0o022) };
    let env = Env::new();
    let parent = env.path().join("fresh");
    let store = fleetly::store::Store::open(
        fleetly::store::Config::new(parent.join("data")),
        env.clock.clone(),
    )
    .unwrap();
    let a = session(&store, false);
    store
        .upload_attachment(&a.token, "f", "x/y", b"secret")
        .unwrap();
    let data = parent.join("data");
    assert_eq!(mode(&data), 0o700);
    assert_eq!(mode(&data.join("attachments")), 0o700);
    for f in [
        "fleetly.db",
        "fleetly.db-wal",
        "fleetly.db-shm",
        "fleetly.lock",
        "fleetly.key",
    ] {
        assert_eq!(mode(&data.join(f)), 0o600, "{f}");
    }
    let files: Vec<_> = std::fs::read_dir(data.join("attachments"))
        .unwrap()
        .collect();
    assert_eq!(files.len(), 1);
    for f in files {
        assert_eq!(mode(&f.unwrap().path()), 0o600);
    }
}

#[test]
fn loose_modes_from_an_older_run_are_tightened_on_open() {
    let env = Env::new();
    let store = env.open();
    let a = session(&store, false);
    store
        .upload_attachment(&a.token, "f", "x/y", b"secret")
        .unwrap();
    drop(store);
    let d = env.path();
    let att = std::fs::read_dir(d.join("attachments"))
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    for (p, m) in [
        (d.to_path_buf(), 0o755),
        (d.join("attachments"), 0o755),
        (d.join("fleetly.db"), 0o644),
        (d.join("fleetly.key"), 0o644),
        (att.clone(), 0o644),
    ] {
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(m)).unwrap();
    }
    let _store = env.open();
    assert_eq!(mode(d), 0o700);
    assert_eq!(mode(&d.join("attachments")), 0o700);
    assert_eq!(mode(&d.join("fleetly.db")), 0o600);
    assert_eq!(mode(&d.join("fleetly.key")), 0o600);
    assert_eq!(mode(&att), 0o600);
}
