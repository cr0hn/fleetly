//! Credential rules: installation tokens, session tokens bound to session and generation,
//! attempt verifiers, and every impersonation attempt a bridge could make.

mod common;

use common::*;
use fleetly::domain::{Activity, DeliveryState, ErrorCode, ExecutionState, MessageId};
use fleetly::store::{Attempt, ReplyRequest, ReportKind, SendRequest};

fn sha256_hex(s: &str) -> String {
    use sha2::{Digest, Sha256};
    Sha256::digest(s.as_bytes())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

fn delivery(env: &Env, id: &MessageId) -> String {
    env.db()
        .query_row(
            "SELECT delivery_state FROM messages WHERE id = ?",
            [id],
            |r| r.get(0),
        )
        .unwrap()
}

// --- installation tokens -------------------------------------------------------------

#[test]
fn installation_tokens_are_stored_only_as_a_hash() {
    let env = Env::new();
    let store = env.open();
    let token = store.create_installation("studio").unwrap();
    assert!(token.starts_with("flt_") && token.len() == 47);
    let hash: String = env
        .db()
        .query_row(
            "SELECT token_hash FROM installations WHERE name = 'studio'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(hash, sha256_hex(&token));
    store.checkpoint().unwrap();
    for f in ["fleetly.db", "fleetly.db-wal"] {
        let bytes = std::fs::read(env.path().join(f)).unwrap_or_default();
        assert!(
            !bytes.windows(token.len()).any(|w| w == token.as_bytes()),
            "{f} holds the token"
        );
    }
    assert_eq!(store.list_installations().unwrap()[0].name, "studio");
    assert_eq!(
        code(store.create_installation("studio")),
        ErrorCode::InvalidRequest
    );
}

#[test]
fn an_installation_token_is_only_good_for_register_and_a_session_token_never_registers() {
    let env = Env::new();
    let store = env.open();
    let a = session(&store, false);
    let b = session(&store, false);
    // Installation token used as a session token everywhere.
    assert_eq!(
        code(store.send_message(&a.installation, SendRequest::new(&b.id, "x", "k"))),
        ErrorCode::Unauthenticated
    );
    assert_eq!(
        code(store.claim_next(&a.installation, None)),
        ErrorCode::Unauthenticated
    );
    assert_eq!(
        code(store.heartbeat(&a.installation, "x", Activity::Idle)),
        ErrorCode::Unauthenticated
    );
    // Session token used as an installation token.
    assert_eq!(
        code(register_with(&store, &a.token, "x", &ALL)),
        ErrorCode::Unauthenticated
    );
    assert_eq!(
        code(register_with(&store, "flt_garbage", "x", &ALL)),
        ErrorCode::Unauthenticated
    );
}

#[test]
fn revoking_an_installation_kills_its_session_tokens_at_once_and_closes_its_sessions() {
    let env = Env::new();
    let store = env.open();
    let inst = install(&store);
    let mine = peer_in(&store, &inst, &ALL);
    let other = session(&store, false);
    let (_, attempt) = dispatching(&store, &other, &mine, "k");
    let name: String = env
        .db()
        .query_row(
            "SELECT name FROM installations WHERE token_hash = ?",
            [sha256_hex(&inst)],
            |r| r.get(0),
        )
        .unwrap();
    store.revoke_installation(&name).unwrap();
    for r in [
        store.heartbeat(&mine.token, "x", Activity::Idle).map(drop),
        store.claim_next(&mine.token, None).map(drop),
        store
            .send_message(&mine.token, SendRequest::new(&other.id, "x", "k2"))
            .map(drop),
        store.session(&mine.token).map(drop),
    ] {
        assert_eq!(code(r), ErrorCode::StaleGeneration);
    }
    // No late-report exception for a revoked installation.
    assert_eq!(
        code(delivered(&store, &mine, &attempt)),
        ErrorCode::StaleGeneration
    );
    assert_eq!(
        code(register_with(&store, &inst, "again", &ALL)),
        ErrorCode::Unauthenticated
    );
    let closed: Option<i64> = env
        .db()
        .query_row(
            "SELECT closed_at FROM sessions WHERE id = ?",
            [&mine.id],
            |r| r.get(0),
        )
        .unwrap();
    assert!(closed.is_some());
    // Its open dispatch is uncertain, never silently dropped or retried.
    let s: String = env
        .db()
        .query_row(
            "SELECT delivery_state FROM messages WHERE attempt_id = ?",
            [&attempt.id],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(s, "unknown");
    assert!(
        other.id != mine.id && store.session(&other.token).is_ok(),
        "other installations are untouched"
    );
    assert_eq!(
        code(store.revoke_installation("nope")),
        ErrorCode::UnavailableOrForbidden
    );
}

// --- sender is derived from the token ----------------------------------------------------

#[test]
fn the_sender_of_every_message_is_the_session_behind_the_token() {
    let env = Env::new();
    let store = env.open();
    let (a, b, c) = (
        session(&store, false),
        session(&store, false),
        session(&store, false),
    );
    let id = send(&store, &a, &b, "hello", "k").message_id;
    let (from, to): (String, String) = env
        .db()
        .query_row(
            "SELECT from_session, to_session FROM messages WHERE id = ?",
            [&id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!((from.as_str(), to.as_str()), (a.id.as_str(), b.id.as_str()));
    // C's token cannot produce a message from A or B: there is nothing to choose.
    let from_c = send(&store, &c, &b, "hello", "k"); // same key, other sender: independent
    assert_ne!(from_c.message_id, id);
    let sender: String = env
        .db()
        .query_row(
            "SELECT from_session FROM messages WHERE id = ?",
            [&from_c.message_id],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(sender, c.id.as_str());
}

// --- impersonation: token A acting as session B ----------------------------------------------

#[test]
fn token_a_cannot_claim_what_is_addressed_to_session_b() {
    let env = Env::new();
    let store = env.open();
    let (a, b) = (session(&store, false), session(&store, false));
    let sender = session(&store, false);
    let id = send(&store, &sender, &b, "for b", "k").message_id;
    assert!(claim(&store, &a).is_none(), "A sees nothing of B's queue");
    assert_eq!(delivery(&env, &id), "pending");
    assert!(claim(&store, &b).is_some());
}

#[test]
fn token_a_cannot_drive_b_attempt_even_knowing_its_id_or_its_verifier() {
    let env = Env::new();
    let store = env.open();
    let (a, b, s) = (
        session(&store, false),
        session(&store, false),
        session(&store, false),
    );
    let (id, att) = dispatching(&store, &s, &b, "k");
    let forged_verifier = Attempt {
        verifier: "flv_".to_owned() + &"A".repeat(43),
        ..att.clone()
    };
    // A with B's full attempt, with B's id only, and B with a wrong verifier: all `stale_claim`.
    let who = &a;
    {
        assert_eq!(
            code(store.release_claim(&who.token, &att, "x")),
            ErrorCode::StaleClaim
        );
        assert_eq!(
            code(store.begin_dispatch(&who.token, &att)),
            ErrorCode::StaleClaim
        );
        assert_eq!(code(delivered(&store, who, &att)), ErrorCode::StaleClaim);
        assert_eq!(
            code(report(
                &store,
                who,
                &att,
                ReportKind::Execution {
                    state: ExecutionState::Failed
                }
            )),
            ErrorCode::StaleClaim
        );
        assert_eq!(
            code(report(&store, who, &att, ReportKind::Unknown)),
            ErrorCode::StaleClaim
        );
        assert_eq!(
            code(report(
                &store,
                who,
                &att,
                ReportKind::Captured {
                    text: "x".into(),
                    state: ExecutionState::Succeeded
                }
            )),
            ErrorCode::StaleClaim
        );
    }
    assert_eq!(
        code(delivered(&store, &b, &forged_verifier)),
        ErrorCode::StaleClaim
    );
    assert_eq!(
        code(report(&store, &b, &forged_verifier, ReportKind::Unknown)),
        ErrorCode::StaleClaim
    );
    assert_eq!(delivery(&env, &id), "dispatching", "nothing moved");
    assert!(delivered(&store, &b, &att).is_ok());
}

#[test]
fn a_verifier_is_stored_only_as_a_hash() {
    let env = Env::new();
    let store = env.open();
    let (a, b) = (session(&store, false), session(&store, false));
    send(&store, &a, &b, "x", "k");
    let c = claim(&store, &b).unwrap();
    let stored: String = env
        .db()
        .query_row(
            "SELECT verifier_hash FROM messages WHERE attempt_id = ?",
            [&c.attempt.id],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(stored, sha256_hex(&c.attempt.verifier));
    assert!(c.attempt.verifier.starts_with("flv_") && c.attempt.verifier.len() == 47);
}

#[test]
fn only_the_recipient_replies_and_only_the_sender_acknowledges_the_reply() {
    let env = Env::new();
    let store = env.open();
    let (a, b, evil) = (
        session(&store, false),
        session(&store, false),
        session(&store, false),
    );
    let (task, _) = dispatching(&store, &a, &b, "k");
    for who in [&a, &evil] {
        assert_eq!(
            code(store.reply_message(&who.token, ReplyRequest::answer(&task, "forged", "r"))),
            ErrorCode::UnavailableOrForbidden
        );
    }
    let r = store
        .reply_message(&b.token, ReplyRequest::answer(&task, "real", "r"))
        .unwrap();
    for who in [&b, &evil] {
        assert_eq!(
            code(store.ack_message(&who.token, &r.message_id)),
            ErrorCode::UnavailableOrForbidden
        );
    }
    assert!(store.receive_messages(&evil.token, 10).unwrap().is_empty());
    assert_eq!(delivery(&env, &r.message_id), "pending");
    // Nor can a third party read the status or the reply text.
    assert_eq!(
        code(store.message_status(&evil.token, &task)),
        ErrorCode::UnavailableOrForbidden
    );
    assert_eq!(
        store.ack_message(&a.token, &r.message_id).unwrap(),
        DeliveryState::Delivered
    );
}

#[test]
fn a_reply_cannot_be_claimed_or_reported_by_anyone_but_its_recipient() {
    let env = Env::new();
    let store = env.open();
    let (a, b, evil) = (
        session(&store, false),
        session(&store, false),
        session(&store, false),
    );
    let (task, _) = dispatching(&store, &a, &b, "k");
    store
        .reply_message(&b.token, ReplyRequest::answer(&task, "done", "r"))
        .unwrap();
    assert!(claim(&store, &evil).is_none());
    let c = claim(&store, &a).unwrap();
    assert_eq!(c.message.kind, fleetly::domain::Kind::Reply);
    assert_eq!(
        code(store.begin_dispatch(&evil.token, &c.attempt)),
        ErrorCode::StaleClaim
    );
    assert_eq!(
        code(store.begin_dispatch(&b.token, &c.attempt)),
        ErrorCode::StaleClaim
    );
}

#[test]
fn attachments_are_private_to_their_uploader_and_to_the_recipient() {
    let env = Env::new();
    let store = env.open();
    let (a, b, evil) = (
        session(&store, false),
        session(&store, false),
        session(&store, false),
    );
    let up = store
        .upload_attachment(&a.token, "f", "x/y", b"data")
        .unwrap()
        .reference
        .id;
    // Somebody else cannot attach A's staged upload to their own message...
    let mut steal = SendRequest::new(&b.id, "x", "k1");
    steal.attachments = vec![up.clone()];
    assert_eq!(
        code(store.send_message(&evil.token, steal)),
        ErrorCode::UnavailableOrForbidden
    );
    // ...A's own send works; then only the recipient downloads.
    let mut mine = SendRequest::new(&b.id, "x", "k2");
    mine.attachments = vec![up.clone()];
    store.send_message(&a.token, mine).unwrap();
    for who in [&a, &evil] {
        assert_eq!(
            code(store.download_attachment(&who.token, &up)),
            ErrorCode::UnavailableOrForbidden
        );
    }
    assert!(store.download_attachment(&b.token, &up).is_ok());
    // A bound upload cannot be attached a second time.
    let mut again = SendRequest::new(&b.id, "x", "k3");
    again.attachments = vec![up];
    assert_eq!(
        code(store.send_message(&a.token, again)),
        ErrorCode::UnavailableOrForbidden
    );
}

#[test]
fn a_parent_must_be_addressed_to_the_sender() {
    let env = Env::new();
    let store = env.open();
    let (a, b, c) = (
        session(&store, false),
        session(&store, false),
        session(&store, false),
    );
    let t = send(&store, &a, &b, "x", "k").message_id;
    let mut req = SendRequest::new(&a.id, "y", "k2");
    req.parent = Some(t);
    assert_eq!(
        code(store.send_message(&c.token, req)),
        ErrorCode::UnavailableOrForbidden,
        "C cannot hang its task on B's"
    );
}

// --- generations and late evidence --------------------------------------------------------------

#[test]
fn a_superseded_token_does_nothing_but_report_its_own_attempt() {
    let env = Env::new();
    let store = env.open();
    let (a, b) = (session(&store, false), session(&store, false));
    let (id, att) = dispatching(&store, &a, &b, "k");
    env.clock.advance_ms(40_000);
    let r2 = register_with(&store, &b.installation, &b.external_id, &ALL).unwrap();
    assert_eq!(delivery(&env, &id), "unknown");
    // The old token is out everywhere...
    assert_eq!(
        code(store.claim_next(&b.token, None)),
        ErrorCode::StaleGeneration
    );
    assert_eq!(
        code(store.heartbeat(&b.token, "x", Activity::Idle)),
        ErrorCode::StaleGeneration
    );
    assert_eq!(
        code(store.send_message(&b.token, SendRequest::new(&a.id, "x", "k2"))),
        ErrorCode::StaleGeneration
    );
    assert_eq!(
        code(store.reply_message(&b.token, ReplyRequest::answer(&id, "x", "r"))),
        ErrorCode::StaleGeneration
    );
    assert_eq!(
        code(store.begin_dispatch(&b.token, &att)),
        ErrorCode::StaleGeneration
    );
    assert_eq!(
        code(store.release_claim(&b.token, &att, "x")),
        ErrorCode::StaleGeneration
    );
    assert_eq!(
        code(store.close_session(&b.token)),
        ErrorCode::StaleGeneration
    );
    // ...except the late acknowledgement of the very same attempt.
    assert_eq!(
        delivered(&store, &b, &att).unwrap().delivery,
        DeliveryState::Delivered
    );
    // The new token cannot report an attempt of the previous generation.
    let (id2, att2) = {
        store.heartbeat(&r2.token, "b", Activity::Idle).unwrap();
        let id2 = send(&store, &a, &b, "second", "k3").message_id;
        let c = store
            .claim_next(&r2.token, Some(Activity::Idle))
            .unwrap()
            .unwrap();
        (id2, c.attempt)
    };
    assert_eq!(delivery(&env, &id2), "claimed");
    assert_eq!(
        code(store.report(&r2.token, &att, &ev(), ReportKind::Unknown)),
        ErrorCode::StaleClaim
    );
    assert_eq!(
        code(store.report(&b.token, &att2, &ev(), ReportKind::Unknown)),
        ErrorCode::StaleClaim,
        "old token, new attempt"
    );
}

#[test]
fn an_older_attempt_never_modifies_a_newer_one() {
    let env = Env::new();
    let store = env.open();
    let (a, b) = (session(&store, false), session(&store, false));
    let id = send(&store, &a, &b, "x", "k").message_id;
    let old = claim(&store, &b).unwrap().attempt;
    store.release_claim(&b.token, &old, "busy").unwrap();
    let new = claim(&store, &b).unwrap().attempt;
    assert_ne!(old.id, new.id);
    for r in [
        store.release_claim(&b.token, &old, "x").map(drop),
        store.begin_dispatch(&b.token, &old).map(drop),
        delivered(&store, &b, &old).map(drop),
        report(
            &store,
            &b,
            &old,
            ReportKind::Execution {
                state: ExecutionState::Succeeded,
            },
        )
        .map(drop),
    ] {
        assert_eq!(code(r), ErrorCode::StaleClaim);
    }
    assert_eq!(delivery(&env, &id), "claimed");
    // The old verifier does not unlock the new attempt id either.
    let mixed = Attempt {
        id: new.id.clone(),
        verifier: old.verifier.clone(),
        expires_at: 0,
    };
    assert_eq!(
        code(store.begin_dispatch(&b.token, &mixed)),
        ErrorCode::StaleClaim
    );
    store.begin_dispatch(&b.token, &new).unwrap();
}

#[test]
fn late_ack_of_the_same_attempt_is_allowed_after_close_and_a_new_register() {
    let env = Env::new();
    let store = env.open();
    let (a, b) = (session(&store, false), session(&store, false));
    let (id, att) = dispatching(&store, &a, &b, "k");
    store.close_session(&b.token).unwrap();
    assert_eq!(delivery(&env, &id), "unknown");
    register_with(&store, &b.installation, &b.external_id, &ALL).unwrap();
    assert_eq!(
        delivered(&store, &b, &att).unwrap().delivery,
        DeliveryState::Delivered
    );
}

#[test]
fn an_attempt_is_applied_once_per_event_id() {
    let env = Env::new();
    let store = env.open();
    let (a, b) = (session(&store, false), session(&store, false));
    let (_, att) = dispatching(&store, &a, &b, "k");
    let ev1 = "ev-same";
    let first = store
        .report(
            &b.token,
            &att,
            ev1,
            ReportKind::Execution {
                state: ExecutionState::Running,
            },
        )
        .unwrap();
    let again = store
        .report(
            &b.token,
            &att,
            ev1,
            ReportKind::Execution {
                state: ExecutionState::Running,
            },
        )
        .unwrap();
    assert_eq!((first.repeated, again.repeated), (false, true));
    // A different request under a used event id still gets the original answer; nothing changes.
    let other = store
        .report(
            &b.token,
            &att,
            ev1,
            ReportKind::Execution {
                state: ExecutionState::Failed,
            },
        )
        .unwrap();
    assert_eq!(other.execution, Some(ExecutionState::Running));
    assert_eq!(
        code(store.report(&b.token, &att, "", ReportKind::Unknown)),
        ErrorCode::InvalidRequest
    );
}
