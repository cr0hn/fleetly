//! End-to-end failure paths through the real server and real TUIs (fake models, zero quota):
//! a server crash with a task pending, and a sender whose server is down when it sends.
//! Run with `make e2e`.

mod e2e_support;

use std::time::Duration;

use e2e_support::{H, World, clean, local_busy, row, send};

const WAIT: u64 = 120;

/// The task waits (pending) for a busy target, the server is killed and restarted, the task is
/// still pending, and once the target is free it is delivered exactly once and answered.
/// Not covered: a crash while a task is `dispatching` (becomes `unknown`, see tests/server_restart.rs).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "e2e: needs tmux, claude and omp; run with make e2e"]
async fn server_restart_keeps_pending_and_delivers_once() {
    let mut w = World::new("rs").await;
    let t = w.tui(H::Claude, "target", "proj").await;
    let s = w.tui(H::Omp, "sender", "sender").await;
    let all = [&t, &s];
    local_busy(&w, &t).await;
    let task = send(&w, &s, &t, "queue", "TASK-R1 {{reply}}").await;
    assert_eq!(row(&w, &task).delivery, "pending");

    w.stack.crash();
    tokio::time::sleep(Duration::from_secs(2)).await;
    w.stack.up().await;
    assert_eq!(
        row(&w, &task).delivery,
        "pending",
        "a pending task must survive the restart"
    );

    // Free the target the way the user would: Esc, then type something.
    w.keys(&t, &["Escape"]);
    tokio::time::sleep(Duration::from_secs(2)).await;
    w.type_line(&t, "back {{plain}}");
    w.wait(
        &all,
        WAIT,
        "task delivered and answered after the restart",
        || {
            let r = row(&w, &task);
            r.delivery == "delivered"
                && r.execution == "succeeded"
                && w.stack.reply_to(&task).is_some()
        },
    )
    .await;
    tokio::time::sleep(Duration::from_secs(4)).await;
    assert_eq!(t.fake.count_text("TASK-R1"), 1, "delivered more than once");
    assert_eq!(w.stack.tasks_from(&s.id).len(), 1);
    clean(w, &["TASK-R1", "REPLY-TEXT"]);
}

/// The sender's `send_message` runs while the server is down: its bridge keeps the send in its
/// local outbox and delivers it once, with the same idempotency key, when the server is back.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "e2e: needs tmux, claude and omp; run with make e2e"]
async fn sender_outbox_delivers_once_when_the_server_returns() {
    let mut w = World::new("ob").await;
    let t = w.tui(H::Omp, "target", "proj").await;
    let s = w.tui(H::Claude, "sender", "sender").await;
    let all = [&t, &s];
    w.stack.crash();
    w.type_line(
        &s,
        &format!("go [[send:{}:queue:TASK-O1 {{{{reply}}}}]]", t.id),
    );
    w.wait(
        &all,
        WAIT,
        "the sender's tool call returned while the server is down",
        || s.fake.recs().iter().any(|r| !r.tool_results.is_empty()),
    )
    .await;
    assert_eq!(w.stack.tasks_from(&s.id).len(), 0);
    assert_eq!(t.fake.count_text("TASK-O1"), 0);

    w.stack.up().await;
    w.wait(&all, WAIT, "the outbox send reaches the target", || {
        let tasks = w.stack.tasks_from(&s.id);
        tasks.len() == 1 && tasks[0].delivery == "delivered"
    })
    .await;
    let task = w.stack.tasks_from(&s.id)[0].id.clone();
    w.wait(&all, WAIT, "reply back at the sender", || {
        w.stack
            .reply_to(&task)
            .is_some_and(|r| r.delivery == "delivered")
    })
    .await;
    tokio::time::sleep(Duration::from_secs(5)).await;
    assert_eq!(
        w.stack.tasks_from(&s.id).len(),
        1,
        "the outbox delivered twice"
    );
    assert_eq!(t.fake.count_text("TASK-O1"), 1);
    clean(w, &["TASK-O1", "REPLY-TEXT"]);
}
