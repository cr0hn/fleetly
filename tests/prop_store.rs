//! Property test: random operation sequences against the real store on a temp SQLite file.
//! After every step the database is checked against a small reference model and against the
//! contract (docs/api.md sections 5, 7 and 8). `PROPTEST_CASES` raises the case count.

mod common;

use common::*;
use fleetly::domain::{
    Activity, Clock, DeliveryState, ErrorCode, ExecutionState, MessageId, Result, TurnKind,
};
use fleetly::store::{Attempt, ReplyRequest, ReportKind, SendRequest, Store};
use proptest::prelude::*;
use std::collections::HashMap;

const MAX_BODY: usize = 40;
const PAIR_QUOTA: usize = 2;
const SESSION_QUOTA: usize = 4;
const MARK: &str = "BODYTEXT";
const ACTIVITIES: [Activity; 5] = [
    Activity::Idle,
    Activity::Busy,
    Activity::AwaitingApproval,
    Activity::Paused,
    Activity::Unknown,
];
const STEPS_MS: [i64; 6] = [5_000, 20_000, 31_000, 125_000, HOUR + 1, 8 * DAY];

#[derive(Debug, Clone)]
enum Op {
    Rebind(usize),
    Heartbeat(usize, usize),
    Close(usize),
    Send {
        from: usize,
        to: usize,
        size: usize,
        key: u8,
        steer: bool,
        parent: bool,
    },
    /// Claim, begin dispatch and report the newest attempt in one go.
    Flow(usize, u8),
    /// Move the clock to just before or exactly at a message expiry or quota edge.
    Jump(usize, u8),
    Claim(usize, usize),
    Begin(usize),
    Release(usize),
    Report {
        att: usize,
        event: u8,
        kind: u8,
    },
    Reply {
        who: usize,
        task: usize,
        declined: bool,
        key: u8,
    },
    Ack(usize, usize),
    Receive(usize),
    Advance(usize),
    Reopen,
}

fn op() -> impl Strategy<Value = Op> {
    let size = prop_oneof![6 => Just(14usize), 3 => Just(20usize), 2 => Just(MAX_BODY), 1 => Just(MAX_BODY + 1), 1 => Just(0usize)];
    prop_oneof![
        2 => (0usize..3).prop_map(Op::Rebind),
        3 => (0usize..3, 0usize..5).prop_map(|(a, b)| Op::Heartbeat(a, b)),
        1 => (0usize..3).prop_map(Op::Close),
        8 => (0usize..3, 0usize..3, size, 0u8..10, any::<bool>(), prop::bool::weighted(0.4))
            .prop_map(|(from, to, size, key, steer, parent)| Op::Send { from, to, size, key, steer, parent }),
        8 => (0usize..3, 0usize..2).prop_map(|(a, b)| Op::Claim(a, b)),
        6 => (0usize..8).prop_map(Op::Begin),
        5 => (0usize..8).prop_map(Op::Release),
        10 => (0usize..8, 0u8..3, 0u8..9).prop_map(|(att, event, kind)| Op::Report { att, event, kind }),
        4 => (0usize..3, 0usize..8, any::<bool>(), 0u8..3)
            .prop_map(|(who, task, declined, key)| Op::Reply { who, task, declined, key }),
        2 => (0usize..3, 0usize..8).prop_map(|(a, b)| Op::Ack(a, b)),
        2 => (0usize..3).prop_map(Op::Receive),
        4 => (0usize..STEPS_MS.len()).prop_map(Op::Advance),
        6 => (0usize..3, 0u8..9).prop_map(|(w, k)| Op::Flow(w, k)),
        2 => (0usize..8, 0u8..4).prop_map(|(i, k)| Op::Jump(i, k)),
        1 => Just(Op::Reopen),
    ]
}

fn report_kind(k: u8, n: usize) -> ReportKind {
    use ExecutionState::*;
    match k {
        0 => ReportKind::Delivered {
            turn: TurnKind::Exclusive,
        },
        1 => ReportKind::Delivered {
            turn: TurnKind::Shared,
        },
        2 => ReportKind::Rejected {
            transient: true,
            reason: "busy".into(),
        },
        3 => ReportKind::Rejected {
            transient: false,
            reason: "no".into(),
        },
        4 => ReportKind::Unknown,
        5 => ReportKind::Execution {
            state: [Running, AwaitingApproval, Unobserved][n % 3],
        },
        6 => ReportKind::Execution {
            state: [Succeeded, Failed, Cancelled, Unknown][n % 4],
        },
        7 => ReportKind::Captured {
            text: format!("{MARK}-cap{n}"),
            state: Succeeded,
        },
        _ => ReportKind::Captured {
            text: format!("{MARK}-cap{n}"),
            state: Failed,
        },
    }
}

struct Msg {
    id: MessageId,
    is_task: bool,
    from: usize,
    to: usize,
    expires_at: i64,
}

struct Att {
    msg: MessageId,
    attempt: Attempt,
    token: String,
}

/// (message id, target, body, expires_at, plain request) of an accepted task.
type Accepted5 = (MessageId, usize, String, i64, bool);

/// One row of the messages table, reduced to what the checks compare.
type Row = (String, String, String, i64, String, String, i64, String);

struct Run {
    env: Env,
    store: Option<Store>,
    peers: Vec<Peer>,
    caps: Vec<&'static [&'static str]>,
    msgs: Vec<Msg>,
    atts: Vec<Att>,
    /// Latest attempt (index into `atts`) per message.
    latest: HashMap<MessageId, usize>,
    /// (sender, key) -> (message id, to, body, expires_at) of accepted tasks.
    keys: HashMap<(usize, u8), Accepted5>,
    /// (sender, to, accepted_at) of accepted tasks.
    sent: Vec<(usize, usize, i64)>,
    /// Task id -> (reply key, reply message id).
    replies: HashMap<MessageId, (u8, MessageId)>,
    /// (attempt id, event id) -> original answer.
    events: HashMap<(String, String), fleetly::store::Report>,
    sender_of: HashMap<MessageId, usize>,
    before: HashMap<String, Row>,
    /// Snapshot after the previous step.
    prev: HashMap<String, Row>,
    /// True until a store call ran after the clock moved or the store was reopened.
    dirty: bool,
    counter: usize,
}

fn cfg(c: &mut fleetly::store::Config) {
    c.max_body_bytes = MAX_BODY as u64;
    c.quota_pair_per_hour = PAIR_QUOTA as u32;
    c.quota_session_per_hour = SESSION_QUOTA as u32;
}

/// Edges of docs/api.md section 8.1, written down independently of the implementation.
const DELIVERY_EDGES: [(&str, &str); 11] = [
    ("pending", "claimed"),
    ("pending", "delivered"),
    ("pending", "expired"),
    ("claimed", "pending"),
    ("claimed", "dispatching"),
    ("claimed", "expired"),
    ("dispatching", "delivered"),
    ("dispatching", "pending"),
    ("dispatching", "rejected"),
    ("dispatching", "unknown"),
    ("unknown", "delivered"),
];

/// Edges of docs/api.md section 8.2.
const EXEC_EDGES: [(&str, &str); 19] = [
    ("unobserved", "awaiting_approval"),
    ("unobserved", "running"),
    ("unobserved", "succeeded"),
    ("unobserved", "failed"),
    ("unobserved", "cancelled"),
    ("unobserved", "unknown"),
    ("running", "succeeded"),
    ("running", "failed"),
    ("running", "cancelled"),
    ("running", "unknown"),
    ("running", "awaiting_approval"),
    ("awaiting_approval", "running"),
    ("awaiting_approval", "succeeded"),
    ("awaiting_approval", "failed"),
    ("awaiting_approval", "cancelled"),
    ("awaiting_approval", "unknown"),
    ("unknown", "succeeded"),
    ("unknown", "failed"),
    ("unknown", "cancelled"),
];

/// Whether `to` is reachable from `from` in zero or more contract edges (one call may
/// chain a sweep and an operation).
fn reachable(edges: &[(&str, &str)], from: &str, to: &str) -> bool {
    let mut seen = vec![from];
    let mut stack = vec![from];
    while let Some(s) = stack.pop() {
        for (a, b) in edges {
            if *a == s && !seen.contains(b) {
                seen.push(b);
                stack.push(b);
            }
        }
    }
    seen.contains(&to)
}

impl Run {
    fn new() -> Self {
        let env = Env::new();
        let store = env.open_with(cfg);
        let caps: Vec<&'static [&'static str]> = vec![&ALL, &ALL, &[]];
        let peers = caps
            .iter()
            .map(|c| {
                let inst = install(&store);
                peer_in(&store, &inst, c)
            })
            .collect();
        Self {
            env,
            store: Some(store),
            peers,
            caps,
            msgs: vec![],
            atts: vec![],
            latest: HashMap::new(),
            keys: HashMap::new(),
            sent: vec![],
            replies: HashMap::new(),
            events: HashMap::new(),
            sender_of: HashMap::new(),
            before: HashMap::new(),
            prev: HashMap::new(),
            dirty: true,
            counter: 0,
        }
    }

    fn store(&self) -> &Store {
        self.store.as_ref().unwrap()
    }

    fn now(&self) -> i64 {
        self.env.clock.now_ms()
    }

    fn snapshot(&self) -> HashMap<String, Row> {
        let db = self.env.db();
        let mut st = db
            .prepare(
                "SELECT id, delivery_state, execution_state, ifnull(attempt_id, ''), attempt,
                        ifnull(body, '<null>'), ifnull(claim_expires_at, -1), ifnull(turn, '') || '/' || ifnull(reason, '')
                 FROM messages",
            )
            .unwrap();
        st.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                (
                    r.get(1)?,
                    r.get(2)?,
                    r.get(3)?,
                    r.get(4)?,
                    r.get(5)?,
                    String::new(),
                    r.get(6)?,
                    r.get(7)?,
                ),
            ))
        })
        .unwrap()
        .map(|x| x.unwrap())
        .collect()
    }

    /// Run one store call; returns its result after the generic per-call checks.
    fn call<T: std::fmt::Debug>(&mut self, f: impl FnOnce(&Store) -> Result<T>) -> Result<T> {
        self.before = self.snapshot();
        let r = f(self.store());
        if let Err(e) = &r {
            assert!(
                !matches!(
                    e.code,
                    ErrorCode::StorageUnavailable | ErrorCode::InternalError
                ),
                "constraint or internal failure: {e}"
            );
            if !self.dirty {
                assert_eq!(
                    self.before,
                    self.snapshot(),
                    "a failed call changed state: {e}"
                );
            }
        }
        // Requests refused before they reach the writer do not run the expiry sweep: invalid
        // or oversized ones, and tokens the store never issued (checked on the read connection).
        if !matches!(&r, Err(e) if matches!(e.code, ErrorCode::InvalidRequest | ErrorCode::PayloadTooLarge)
            || (e.code == ErrorCode::Unauthenticated && e.message == "unknown token"))
        {
            self.dirty = false;
        }
        r
    }

    /// Index into `v` biased to the three most recent entries, where the interesting states are.
    fn pick<T>(v: &[T], i: usize) -> Option<usize> {
        (!v.is_empty()).then(|| v.len() - 1 - i % v.len().min(3))
    }

    fn step(&mut self, op: Op) {
        self.counter += 1;
        let n = self.counter;
        let now = self.now();
        match op {
            Op::Rebind(w) => {
                let p = self.peers[w].clone();
                let caps = self.caps[w];
                let r = self.call(|s| register_with(s, &p.installation, &p.external_id, caps));
                if let Ok(reg) = r {
                    assert_eq!(reg.session.id, p.id, "rebind keeps the session id");
                    assert!(reg.session.generation > p.generation);
                    self.peers[w].token = reg.token;
                    self.peers[w].generation = reg.session.generation;
                    // The superseded token must not work any more.
                    let old = p.token.clone();
                    let r = self.call(|s| s.heartbeat(&old, "x", Activity::Idle));
                    assert_eq!(r.unwrap_err().code, ErrorCode::StaleGeneration);
                }
            }
            Op::Heartbeat(w, a) => {
                let t = self.peers[w].token.clone();
                let _ = self.call(|s| s.heartbeat(&t, "alias", ACTIVITIES[a]));
            }
            Op::Close(w) => {
                let t = self.peers[w].token.clone();
                let _ = self.call(|s| s.close_session(&t));
            }
            Op::Send {
                from,
                to,
                size,
                key,
                steer,
                parent,
            } => {
                // Deterministic per (from, to, key): the same request is a true replay.
                let mut body = format!("{MARK}-{from}{to}{key}-");
                while body.len() < size {
                    body.push('x');
                }
                body.truncate(size);
                // A bridge-set parent continues the newest chain: the receiver of the last
                // message sends on to the next session, so depth grows without any one pair
                // or session hitting its quota first.
                let last = parent.then(|| self.msgs.last()).flatten();
                let (from, to) = last.map_or((from, to), |m| (m.to, (m.to + 1) % 3));
                let parent = last.map(|m| m.id.clone());
                let mut req = SendRequest::new(&self.peers[to].id, &body, &format!("k{key}"));
                req.parent = parent.clone();
                if steer {
                    req.mode = fleetly::domain::DeliveryMode::Steer;
                }
                let tok = self.peers[from].token.clone();
                let prior = self.keys.get(&(from, key)).cloned();
                // Same key, but a different parent or mode is also a different request, so
                // only plain repeats (no parent, queue) are checked as replays.
                let plain = parent.is_none() && !steer;
                let in_window = |p: &Accepted5| p.3 > now;
                let pair = self
                    .sent
                    .iter()
                    .filter(|s| s.0 == from && s.1 == to && s.2 > now - HOUR)
                    .count();
                let all = self
                    .sent
                    .iter()
                    .filter(|s| s.0 == from && s.2 > now - HOUR)
                    .count();
                let r = self.call(|s| s.send_message(&tok, req));
                match r {
                    Ok(a) => {
                        assert!(body.len() <= MAX_BODY && !body.is_empty());
                        if a.duplicate {
                            let p = prior.expect("duplicate without a prior accepted request");
                            assert_eq!(a.message_id, p.0);
                        } else {
                            if let Some(p) = prior.as_ref().filter(|p| in_window(p)) {
                                // Only a request with another body, target, parent or mode may reuse the key
                                // of a live idempotency window, and then it must have been refused.
                                panic!("key of a live window accepted again as new: {p:?}");
                            }
                            assert!(a.depth >= 1);
                            self.sent.push((from, to, a.accepted_at));
                            self.keys.insert(
                                (from, key),
                                (a.message_id.clone(), to, body.clone(), a.expires_at, plain),
                            );
                            self.msgs.push(Msg {
                                id: a.message_id.clone(),
                                is_task: true,
                                from,
                                to,
                                expires_at: a.expires_at,
                            });
                            self.sender_of.insert(a.message_id, from);
                        }
                    }
                    Err(e) => {
                        if e.code == ErrorCode::QuotaExceeded {
                            assert!(
                                pair >= PAIR_QUOTA || all >= SESSION_QUOTA,
                                "quota refused below the limit: {pair} {all}"
                            );
                            assert!(e.retry_after_ms.is_some_and(|ms| (0..=HOUR).contains(&ms)));
                        }
                        if let Some(p) = prior
                            .filter(|p| in_window(p) && plain && p.4 && p.1 == to && p.2 == body)
                        {
                            assert_ne!(
                                e.code,
                                ErrorCode::QuotaExceeded,
                                "replay of {p:?} must be free"
                            );
                            assert_ne!(
                                e.code,
                                ErrorCode::IdempotencyConflict,
                                "identical replay conflicted"
                            );
                        }
                    }
                }
            }
            Op::Claim(w, a) => {
                let p = self.peers[w].clone();
                let r = self.call(|s| s.claim_next(&p.token, Some(ACTIVITIES[a])));
                if let Ok(Some(c)) = r {
                    assert_eq!(c.message.to, p.id);
                    assert!(c.message.expires_at > now, "claimed an expired message");
                    assert!(c.message.body.is_some());
                    let i = self.atts.len();
                    self.latest.insert(c.message.id.clone(), i);
                    self.atts.push(Att {
                        msg: c.message.id,
                        attempt: c.attempt,
                        token: p.token,
                    });
                }
            }
            Op::Begin(i) | Op::Release(i) => {
                let Some(i) = Self::pick(&self.atts, i) else {
                    return;
                };
                let (t, a, m) = (
                    self.atts[i].token.clone(),
                    self.atts[i].attempt.clone(),
                    self.atts[i].msg.clone(),
                );
                let stale = self.latest[&m] != i;
                let r = if matches!(op, Op::Begin(_)) {
                    self.call(|s| s.begin_dispatch(&t, &a)).map(|_| ())
                } else {
                    self.call(|s| s.release_claim(&t, &a, "busy")).map(|_| ())
                };
                if stale {
                    assert!(r.is_err(), "a superseded attempt was accepted");
                }
                if let (Ok(()), Op::Begin(_)) = (&r, &op) {
                    let exp = self.msgs.iter().find(|x| x.id == m).map(|x| x.expires_at);
                    assert!(exp.is_none_or(|e| now < e), "dispatch begun after expiry");
                }
            }
            Op::Report { att, event, kind } => {
                let Some(i) = Self::pick(&self.atts, att) else {
                    return;
                };
                let (t, a, m) = (
                    self.atts[i].token.clone(),
                    self.atts[i].attempt.clone(),
                    self.atts[i].msg.clone(),
                );
                let stale = self.latest[&m] != i;
                let ev = format!("e{event}");
                let k = report_kind(kind, n);
                let seen = self.events.get(&(a.id.clone(), ev.clone())).cloned();
                let r = self.call(|s| s.report(&t, &a, &ev, k));
                if let Ok(rep) = r {
                    assert!(!stale, "a superseded attempt reported");
                    if let Some(orig) = seen {
                        assert_eq!(
                            (
                                rep.delivery,
                                rep.execution,
                                rep.reply_id.clone(),
                                rep.repeated
                            ),
                            (orig.delivery, orig.execution, orig.reply_id.clone(), true),
                            "repeated event must return the original answer"
                        );
                    }
                    if let Some(rid) = rep.reply_id.clone().filter(|_| !rep.repeated) {
                        let to_of = self.msgs.iter().find(|x| x.id == m).map(|x| x.to).unwrap();
                        self.sender_of.insert(rid.clone(), to_of);
                        self.replies.insert(m.clone(), (255, rid));
                    }
                    self.events.entry((a.id, ev)).or_insert(rep);
                }
            }
            Op::Reply {
                who,
                task,
                declined,
                key,
            } => {
                let Some(ti) = Self::pick(&self.msgs, task) else {
                    return;
                };
                let tid = self.msgs[ti].id.clone();
                let is_task = self.msgs[ti].is_task;
                let is_recipient = self.msgs[ti].to == who;
                let tok = self.peers[who].token.clone();
                let k = format!("r{key}");
                let req = if declined {
                    ReplyRequest::decline(&tid, "BODYTEXT-no", &k)
                } else {
                    ReplyRequest::answer(&tid, &format!("{MARK}-r{n}"), &k)
                };
                let prior = self.replies.get(&tid).cloned();
                let r = self.call(|s| s.reply_message(&tok, req));
                match r {
                    Ok(a) => {
                        assert!(
                            is_task && is_recipient,
                            "only the recipient replies to a task"
                        );
                        match prior {
                            Some((_, id)) => {
                                assert_eq!(a.message_id, id, "second final reply accepted")
                            }
                            None => {
                                assert!(!a.duplicate);
                                self.sender_of.insert(a.message_id.clone(), who);
                                self.msgs.push(Msg {
                                    id: a.message_id.clone(),
                                    is_task: false,
                                    from: who,
                                    to: self.msgs[ti].from,
                                    expires_at: a.expires_at,
                                });
                                self.replies.insert(tid, (key, a.message_id));
                            }
                        }
                    }
                    Err(e) => {
                        if prior.is_some()
                            && is_recipient
                            && prior.as_ref().is_some_and(|p| p.0 != key)
                        {
                            assert!(
                                matches!(
                                    e.code,
                                    ErrorCode::AlreadyReplied
                                        | ErrorCode::Expired
                                        | ErrorCode::StaleGeneration
                                        | ErrorCode::IdempotencyConflict
                                ),
                                "second reply got {}",
                                e.code
                            );
                        }
                    }
                }
            }
            Op::Ack(w, m) => {
                let Some(mi) = Self::pick(&self.msgs, m) else {
                    return;
                };
                let id = self.msgs[mi].id.clone();
                let tok = self.peers[w].token.clone();
                if let Ok(st) = self.call(|s| s.ack_message(&tok, &id)) {
                    assert_eq!(st, DeliveryState::Delivered);
                    assert_eq!(self.msgs[mi].to, w, "only the recipient acknowledges");
                }
            }
            Op::Receive(w) => {
                let tok = self.peers[w].token.clone();
                if let Ok(views) = self.call(|s| s.receive_messages(&tok, 50)) {
                    for v in views {
                        assert_eq!(v.delivery, DeliveryState::Pending);
                        assert!(v.expires_at > now, "expired message readable");
                        assert_eq!(v.to, self.peers[w].id);
                        assert_eq!(
                            self.sender_of.get(&v.id).map(|&s| &self.peers[s].id),
                            Some(&v.from)
                        );
                    }
                }
            }
            Op::Flow(w, k) => {
                self.step(Op::Claim(w, 0));
                self.step(Op::Begin(0));
                self.step(Op::Report {
                    att: 0,
                    event: 0,
                    kind: k,
                });
            }
            Op::Jump(i, k) => {
                let target = match k {
                    0 | 1 => Self::pick(&self.msgs, i)
                        .map(|m| self.msgs[m].expires_at - 1 + i64::from(k)),
                    _ => Self::pick(&self.sent, i)
                        .map(|s| self.sent[s].2 + HOUR - 1 + i64::from(k - 2)),
                };
                if let Some(t) = target.filter(|t| *t > now) {
                    self.env.clock.set(t);
                    self.dirty = true;
                }
            }
            Op::Advance(i) => {
                self.env.clock.advance_ms(STEPS_MS[i]);
                self.dirty = true;
            }
            Op::Reopen => {
                self.store = None;
                self.store = Some(self.env.open_with(cfg));
                self.dirty = true;
            }
        }
    }

    /// Invariants over the whole database, after every step.
    fn check(&mut self, touched_store: bool) {
        let now = self.now();
        let db = self.env.db();
        let after = self.snapshot();
        for (id, a) in &after {
            if let Some(b) = self.prev.get(id) {
                assert!(
                    reachable(&DELIVERY_EDGES, &b.0, &a.0),
                    "{id}: delivery {} -> {} is outside the contract",
                    b.0,
                    a.0
                );
                assert!(
                    reachable(&EXEC_EDGES, &b.1, &a.1),
                    "{id}: execution {} -> {} is outside the contract",
                    b.1,
                    a.1
                );
                assert!(a.3 >= b.3, "{id}: attempt counter went back");
            }
            let st = DeliveryState::parse(&a.0).unwrap();
            // Nothing is readable once picked up (or expired and swept).
            if st == DeliveryState::Delivered {
                assert_eq!(a.4, "<null>", "{id}: body readable after pickup");
            }
            // The attempt on the row is the newest one the model ever saw.
            if matches!(st, DeliveryState::Claimed | DeliveryState::Dispatching) {
                let m = MessageId::from(id.as_str());
                let i = self.latest[&m];
                assert_eq!(
                    a.2, self.atts[i].attempt.id,
                    "{id}: a stale attempt owns the row"
                );
            }
        }
        if touched_store && !self.dirty {
            let n: i64 = db
                .query_row(
                    "SELECT count(*) FROM messages WHERE expires_at <= ?1 AND body IS NOT NULL",
                    [now],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(n, 0, "expired bodies are still stored");
        }
        // One live attempt per message and per queue-mode destination.
        let n: i64 = db
            .query_row(
                "SELECT count(*) FROM (SELECT to_session FROM messages WHERE mode = 'queue'
                 AND delivery_state IN ('claimed', 'dispatching') GROUP BY to_session HAVING count(*) > 1)",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(n, 0, "two queue messages in flight for one session");
        // No delegation chain is deeper than five hops.
        let n: i64 = db
            .query_row(
                "SELECT count(*) FROM messages WHERE depth > 5 OR depth < 1",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(n, 0, "delegation depth out of range");
        // At most one final reply per task.
        let n: i64 = db
            .query_row(
                "SELECT count(*) FROM (SELECT in_reply_to FROM messages WHERE kind = 'reply' GROUP BY in_reply_to HAVING count(*) > 1)",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(n, 0, "two final replies to one task");
        // Quotas: no task ever had more than the limit accepted inside its own hour.
        for (sql, limit) in [
            ("SELECT count(*) FROM messages a JOIN messages b ON b.kind = 'task' AND b.from_session = a.from_session
              AND b.to_session = a.to_session AND b.accepted_at > a.accepted_at - 3600000 AND b.accepted_at <= a.accepted_at
              WHERE a.kind = 'task' GROUP BY a.id ORDER BY 1 DESC LIMIT 1", PAIR_QUOTA),
            ("SELECT count(*) FROM messages a JOIN messages b ON b.kind = 'task' AND b.from_session = a.from_session
              AND b.accepted_at > a.accepted_at - 3600000 AND b.accepted_at <= a.accepted_at
              WHERE a.kind = 'task' GROUP BY a.id ORDER BY 1 DESC LIMIT 1", SESSION_QUOTA),
        ] {
            let worst: i64 = db.query_row(sql, [], |r| r.get(0)).unwrap_or(0);
            assert!(worst as usize <= limit, "quota exceeded: {worst} > {limit}");
        }
        // The sender of every message is the session that authenticated for it.
        let mut st = db.prepare("SELECT id, from_session FROM messages").unwrap();
        let rows: Vec<(String, String)> = st
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .map(|x| x.unwrap())
            .collect();
        for (id, from) in rows {
            if let Some(&s) = self.sender_of.get(&MessageId::from(id.as_str())) {
                assert_eq!(
                    from,
                    self.peers[s].id.as_str(),
                    "{id}: sender is not the authenticated session"
                );
            }
        }
        // Audit rows are metadata only.
        let mut st = db
            .prepare("SELECT operation || '|' || ifnull(principal,'') || '|' || ifnull(message_id,'') || '|' || ifnull(target,'') || '|' || result FROM audit_events")
            .unwrap();
        for row in st.query_map([], |r| r.get::<_, String>(0)).unwrap() {
            assert!(!row.unwrap().contains(MARK), "audit row carries body text");
        }
        self.prev = after;
    }
}

fn cases() -> u32 {
    std::env::var("PROPTEST_CASES")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(64)
}

proptest! {
    #![proptest_config(ProptestConfig { cases: cases(), ..ProptestConfig::default() })]

    #[test]
    fn random_operation_sequences_keep_the_contract(ops in proptest::collection::vec(op(), 1..60)) {
        let mut run = Run::new();
        run.prev = run.snapshot();
        for o in ops {
            let advanced = matches!(o, Op::Advance(_) | Op::Jump(..) | Op::Reopen);
            run.step(o);
            run.check(!advanced);
        }
    }
}
