//! End-to-end through the real server: every direction between Codex, Claude Code and OMP with
//! the real TUIs and a scripted fake model per TUI (zero quota). Run with `make e2e`.
//!
//! Each scenario starts a same-alias decoy of the target harness next to the target, so
//! delivery to the wrong session cannot pass. The sender is also a real TUI: its fake model calls
//! `send_message` when the test types a `[[send:...]]` prompt, and `message_status` when the
//! reply wakes it.

mod e2e_support;

use e2e_support::{H, Tui, World, clean, local_busy, row, send};

const WAIT: u64 = 120;

async fn rig(sender: H, target: H, label: &str) -> (World, Tui, Tui, Tui) {
    let mut w = World::new(label).await;
    let decoy = w.tui(target, "decoy", "shared").await;
    let t = w.tui(target, "target", "shared").await;
    let s = w.tui(sender, "sender", "sender").await;
    assert_eq!(
        decoy.alias, t.alias,
        "decoy and target must share the alias"
    );
    assert_ne!(decoy.id, t.id);
    (w, decoy, t, s)
}

async fn idle(sender: H, target: H) {
    let label = format!("{}-{}", &sender.name()[..2], &target.name()[..2]);
    let (w, decoy, t, s) = rig(sender, target, &label).await;
    let task = send(&w, &s, &t, "queue", "TASK-A1 {{reply}}").await;
    let all = [&decoy, &t, &s];

    // The task starts a turn in the chosen target, with the exact provenance header.
    w.wait(&all, WAIT, "target model request with the task", || {
        t.fake.count_text("TASK-A1") == 1
    })
    .await;
    w.wait(&all, WAIT, "task visible in the target TUI", || {
        w.pane(&t).contains("TASK-A1")
    })
    .await;
    let hdr = t
        .fake
        .recs()
        .into_iter()
        .find(|r| r.text.contains("TASK-A1"))
        .unwrap()
        .text;
    assert!(
        hdr.contains(&format!("(id {task})")),
        "header without the task id: {hdr}"
    );

    // The reply is correlated to the task, addressed to the sender, and wakes it.
    w.wait(&all, WAIT, "reply delivered to the sender", || {
        w.stack
            .reply_to(&task)
            .is_some_and(|r| r.from == t.id && r.to == s.id && r.delivery == "delivered")
    })
    .await;
    w.wait(&all, WAIT, "sender woken by the reply", || {
        s.fake.recs().iter().any(|r| {
            r.text.contains("[fleetly] Reply from")
                && r.text.contains("REPLY-TEXT")
                && r.text.contains(&task)
        })
    })
    .await;
    // The woken sender reads message_status: it names the task and shows the answered reply.
    w.wait(&all, WAIT, "message_status at the sender", || {
        s.fake.tool_result_containing("from_session_id").is_some()
    })
    .await;
    let status = s.fake.tool_result_containing("from_session_id").unwrap();
    assert!(status.contains(&task), "{status}");
    assert!(
        status.contains("answered") || status.contains("picked_up"),
        "{status}"
    );
    w.wait(&all, WAIT, "task succeeded", || {
        row(&w, &task).execution == "succeeded"
    })
    .await;

    // Exactly once, only in the target.
    tokio::time::sleep(std::time::Duration::from_secs(3)).await;
    let r = row(&w, &task);
    assert_eq!(
        (r.to.as_str(), r.delivery.as_str()),
        (t.id.as_str(), "delivered")
    );
    assert_eq!(w.stack.tasks_from(&s.id).len(), 1);
    assert_eq!(t.fake.count_text("TASK-A1"), 1);
    assert!(
        !w.pane(&decoy).contains("TASK-A1"),
        "task leaked into the decoy TUI"
    );
    assert_eq!(decoy.fake.total(), 0, "the decoy ran a model turn");
    clean(w, &["TASK-A1", "REPLY-TEXT"]);
}

macro_rules! direction {
    ($name:ident, $s:expr, $t:expr) => {
        #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
        #[ignore = "e2e: needs tmux, claude, codex and omp; run with make e2e"]
        async fn $name() {
            idle($s, $t).await;
        }
    };
}

direction!(codex_to_claude_idle, H::Codex, H::Claude);
direction!(claude_to_codex_idle, H::Claude, H::Codex);
direction!(codex_to_omp_idle, H::Codex, H::Omp);
direction!(omp_to_codex_idle, H::Omp, H::Codex);
direction!(claude_to_omp_idle, H::Claude, H::Omp);
direction!(omp_to_claude_idle, H::Omp, H::Claude);

/// Busy target, `queue`: the server holds the task until the user's turn ends, then it runs
/// as its own turn and its final text is captured.
async fn busy_queue(sender: H, target: H) {
    let (w, decoy, t, s) = rig(
        sender,
        target,
        &format!("bq-{}-{}", &sender.name()[..2], &target.name()[..2]),
    )
    .await;
    let all = [&decoy, &t, &s];
    local_busy(&w, &t).await;
    let task = send(&w, &s, &t, "queue", "TASK-Q1 {{plain}}").await;
    tokio::time::sleep(std::time::Duration::from_secs(3)).await;
    assert_eq!(
        row(&w, &task).delivery,
        "pending",
        "a queued task must wait for the busy target"
    );
    assert!(!w.pane(&t).contains("TASK-Q1") && t.fake.count_text("TASK-Q1") == 0);
    w.wait(&all, WAIT, "queued task delivered after the turn", || {
        let r = row(&w, &task);
        r.delivery == "delivered" && r.execution == "succeeded"
    })
    .await;
    assert!(w.pane(&t).contains("TASK-Q1"));
    if target == H::Claude {
        // Claude declares no `reply_by_turn` (docs/api.md 9.2): its turn text is never captured.
        tokio::time::sleep(std::time::Duration::from_secs(3)).await;
        assert!(w.stack.reply_to(&task).is_none(), "Claude cannot capture");
    } else {
        w.wait(&all, WAIT, "captured reply", || {
            w.stack.reply_to(&task).is_some()
        })
        .await;
    }
    assert_eq!(t.fake.count_text("TASK-Q1"), 1);
    assert_eq!(decoy.fake.total(), 0);
    clean(w, &["TASK-Q1", "PLAIN-ANSWER"]);
}

/// Busy target, `steer`: the task enters the running turn (delivered while the user's long
/// turn runs) and that shared turn's text is never captured as its reply.
async fn busy_steer(sender: H, target: H) {
    let (w, decoy, t, s) = rig(
        sender,
        target,
        &format!("bs-{}-{}", &sender.name()[..2], &target.name()[..2]),
    )
    .await;
    let all = [&decoy, &t, &s];
    local_busy(&w, &t).await;
    if target == H::Claude {
        // Claude declares no `steer_active`: the send is refused and nothing reaches the target.
        w.type_line(
            &s,
            &format!("go [[send:{}:steer:TASK-S1 {{{{plain}}}}]]", t.id),
        );
        w.wait(&all, WAIT, "steer refused at the sender", || {
            s.fake
                .tool_result_containing("unsupported_capability")
                .is_some()
        })
        .await;
        assert!(w.stack.tasks_from(&s.id).is_empty());
        assert_eq!(t.fake.count_text("TASK-S1"), 0);
        assert_eq!(decoy.fake.total(), 0);
        return clean(w, &["TASK-S1"]);
    }
    let task = send(&w, &s, &t, "steer", "TASK-S1 {{plain}}").await;
    w.wait(&all, WAIT, "steered task delivered", || {
        row(&w, &task).delivery == "delivered"
    })
    .await;
    w.wait(&all, WAIT, "steered task visible", || {
        w.pane(&t).contains("TASK-S1")
    })
    .await;
    w.wait(&all, WAIT, "steered task finished", || {
        row(&w, &task).execution == "succeeded"
    })
    .await;
    tokio::time::sleep(std::time::Duration::from_secs(3)).await;
    assert!(
        w.stack.reply_to(&task).is_none(),
        "a steered turn must never be captured"
    );
    assert_eq!(decoy.fake.total(), 0);
    clean(w, &["TASK-S1", "PLAIN-ANSWER"]);
}

/// Esc on the target: cancelled, and the bridge never relaunches the task.
async fn esc(sender: H, target: H) {
    let (w, decoy, t, s) = rig(
        sender,
        target,
        &format!("es-{}-{}", &sender.name()[..2], &target.name()[..2]),
    )
    .await;
    let all = [&decoy, &t, &s];
    let task = send(&w, &s, &t, "queue", "TASK-E1 {{slow}}").await;
    w.wait(&all, WAIT, "task running", || {
        t.fake.count_text("TASK-E1") == 1 && row(&w, &task).delivery == "delivered"
    })
    .await;
    tokio::time::sleep(std::time::Duration::from_secs(2)).await;
    w.keys(&t, &["Escape"]);
    w.wait(&all, 60, "execution cancelled", || {
        row(&w, &task).execution == "cancelled"
    })
    .await;
    tokio::time::sleep(std::time::Duration::from_secs(8)).await;
    assert_eq!(
        t.fake.count_text("TASK-E1"),
        1,
        "the cancelled task was relaunched"
    );
    assert_eq!(row(&w, &task).delivery, "delivered");
    assert_eq!(w.stack.tasks_from(&s.id).len(), 1);
    assert_eq!(decoy.fake.total(), 0);
    clean(w, &["TASK-E1"]);
}

/// The target refuses with `fleetly_reply status=declined`: the sender is woken with the reason.
async fn declined(sender: H, target: H) {
    let (w, decoy, t, s) = rig(
        sender,
        target,
        &format!("dc-{}-{}", &sender.name()[..2], &target.name()[..2]),
    )
    .await;
    let all = [&decoy, &t, &s];
    let task = send(&w, &s, &t, "queue", "TASK-D1 {{decline}}").await;
    w.wait(&all, WAIT, "sender woken by the refusal", || {
        s.fake
            .recs()
            .iter()
            .any(|r| r.text.contains("NOT-MY-JOB") && r.text.contains(&task))
    })
    .await;
    let n = s
        .fake
        .recs()
        .into_iter()
        .find(|r| r.text.contains("NOT-MY-JOB"))
        .unwrap()
        .text;
    assert!(n.to_lowercase().contains("declined"), "{n}");
    assert_eq!(decoy.fake.total(), 0);
    clean(w, &["TASK-D1", "NOT-MY-JOB"]);
}

macro_rules! scenarios {
    ($($name:ident: $f:ident($s:expr, $t:expr);)*) => {$(
        #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
        #[ignore = "e2e: needs tmux, claude, codex and omp; run with make e2e"]
        async fn $name() {
            $f($s, $t).await;
        }
    )*};
}

scenarios! {
    codex_to_claude_busy_queue: busy_queue(H::Codex, H::Claude);
    claude_to_codex_busy_queue: busy_queue(H::Claude, H::Codex);
    codex_to_omp_busy_queue: busy_queue(H::Codex, H::Omp);
    omp_to_codex_busy_queue: busy_queue(H::Omp, H::Codex);
    claude_to_omp_busy_queue: busy_queue(H::Claude, H::Omp);
    omp_to_claude_busy_queue: busy_queue(H::Omp, H::Claude);
    codex_to_claude_busy_steer: busy_steer(H::Codex, H::Claude);
    claude_to_codex_busy_steer: busy_steer(H::Claude, H::Codex);
    codex_to_omp_busy_steer: busy_steer(H::Codex, H::Omp);
    omp_to_codex_busy_steer: busy_steer(H::Omp, H::Codex);
    claude_to_omp_busy_steer: busy_steer(H::Claude, H::Omp);
    omp_to_claude_busy_steer: busy_steer(H::Omp, H::Claude);
    codex_to_claude_esc: esc(H::Codex, H::Claude);
    claude_to_codex_esc: esc(H::Claude, H::Codex);
    codex_to_omp_esc: esc(H::Codex, H::Omp);
    omp_to_codex_esc: esc(H::Omp, H::Codex);
    claude_to_omp_esc: esc(H::Claude, H::Omp);
    omp_to_claude_esc: esc(H::Omp, H::Claude);
    codex_to_claude_declined: declined(H::Codex, H::Claude);
    claude_to_codex_declined: declined(H::Claude, H::Codex);
    codex_to_omp_declined: declined(H::Codex, H::Omp);
    omp_to_codex_declined: declined(H::Omp, H::Codex);
    claude_to_omp_declined: declined(H::Claude, H::Omp);
    omp_to_claude_declined: declined(H::Omp, H::Claude);
}

/// `fleetly setup` approves fleetly's own tools only: a shell command in the same session still
/// waits for the user, and runs once the user accepts.
async fn shell_still_prompts(h: H) {
    let mut w = World::new(&format!("ap-{}", &h.name()[..2])).await;
    let t = w.tui(h, "target", "proj").await;
    w.type_line(&t, "please {{shell}}");
    w.wait(
        &[&t],
        WAIT,
        "the model asks to run the shell command",
        || t.fake.count_text("{{shell}}") == 1,
    )
    .await;
    tokio::time::sleep(std::time::Duration::from_secs(8)).await;
    let ran = t.dir.join("shell-ran.txt");
    assert!(
        !ran.exists(),
        "the shell command ran without an approval:\n{}",
        w.pane(&t)
    );
    let pane = w.pane(&t).to_lowercase();
    assert!(
        ["allow", "approve", "proceed", "yes"]
            .iter()
            .any(|k| pane.contains(k)),
        "no approval prompt on screen:\n{pane}"
    );
    w.keys(&t, &["Enter"]);
    w.wait(&[&t], WAIT, "the command runs once approved", || {
        ran.exists()
    })
    .await;
    clean(w, &[]);
}

macro_rules! shell_prompts {
    ($($name:ident: $h:expr;)*) => {$(
        #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
        #[ignore = "e2e: needs tmux, claude, codex and omp; run with make e2e"]
        async fn $name() {
            shell_still_prompts($h).await;
        }
    )*};
}

shell_prompts! {
    claude_shell_still_prompts: H::Claude;
    codex_shell_still_prompts: H::Codex;
    omp_shell_still_prompts: H::Omp;
}
