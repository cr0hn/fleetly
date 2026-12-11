//! Several bridge processes append to the same outbox file at once: nothing may be lost.
//! The test binary re-runs itself as the children (`FLEETLY_TEST_OUTBOX_DIR` set).

use fleetly::bridge::outbox::{Entry, Outbox, State, now_ms};

const CHILDREN: usize = 4;
const EACH: usize = 25;

fn entry(key: String) -> Entry {
    Entry {
        idempotency_key: key,
        to_session_id: "t".into(),
        text: "synthetic".into(),
        mode: "queue".into(),
        parent_id: None,
        attachments: vec![],
        created_ms: now_ms(),
        expires_ms: u64::MAX,
        attempts: 0,
        next_at_ms: 0,
        state: State::Queued,
        message_id: None,
        error: None,
        finished_ms: None,
        payload: None,
    }
}

#[tokio::test]
async fn child_appends() {
    let Some(dir) = std::env::var_os("FLEETLY_TEST_OUTBOX_DIR") else {
        return; // not a child: the parent test below drives this one
    };
    let n = std::env::var("FLEETLY_TEST_OUTBOX_CHILD").unwrap();
    let o = Outbox::new(std::path::Path::new(&dir), 1);
    for i in 0..EACH {
        o.add("shared", entry(format!("c{n}-{i}"))).await.unwrap();
    }
}

#[tokio::test]
async fn concurrent_processes_lose_no_entry() {
    if std::env::var_os("FLEETLY_TEST_OUTBOX_DIR").is_some() {
        return;
    }
    let d = tempfile::tempdir().unwrap();
    let exe = std::env::current_exe().unwrap();
    let mut kids: Vec<_> = (0..CHILDREN)
        .map(|n| {
            std::process::Command::new(&exe)
                .args(["--exact", "child_appends", "--test-threads=1"])
                .env("FLEETLY_TEST_OUTBOX_DIR", d.path())
                .env("FLEETLY_TEST_OUTBOX_CHILD", n.to_string())
                .stdout(std::process::Stdio::null())
                .spawn()
                .unwrap()
        })
        .collect();
    for k in &mut kids {
        assert!(k.wait().unwrap().success());
    }
    let all = Outbox::new(d.path(), 1).list("shared").await;
    let mut keys: Vec<_> = all.iter().map(|e| e.idempotency_key.clone()).collect();
    keys.sort();
    keys.dedup();
    assert_eq!((all.len(), keys.len()), (CHILDREN * EACH, CHILDREN * EACH));
}
