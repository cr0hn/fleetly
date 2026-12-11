//! Shared fixtures for integration tests: real SQLite file in a temp dir, public API only.
#![allow(dead_code)]

use fleetly::domain::{
    Activity, Clock, ErrorCode, ManualClock, MessageId, Result, SessionId, TurnKind,
};
use fleetly::store::{
    Accepted, Attempt, Claim, Config, RegisterRequest, Registration, Report, ReportKind,
    SendRequest, Store,
};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use tempfile::TempDir;

pub const T0: i64 = 1_000_000;
pub const DAY: i64 = 24 * 3600 * 1000;
pub const HOUR: i64 = 3_600_000;
pub const ALL: [&str; 3] = ["wake_idle", "steer_active", "reply_by_turn"];

pub struct Env {
    pub dir: TempDir,
    pub clock: Arc<ManualClock>,
}

impl Env {
    pub fn new() -> Self {
        Self {
            dir: TempDir::new().unwrap(),
            clock: Arc::new(ManualClock::new(T0)),
        }
    }

    pub fn open(&self) -> Store {
        self.open_with(|_| {})
    }

    pub fn open_with(&self, f: impl FnOnce(&mut Config)) -> Store {
        let mut cfg = Config::new(self.dir.path());
        f(&mut cfg);
        Store::open(cfg, self.clock.clone() as Arc<dyn Clock>).unwrap()
    }

    pub fn path(&self) -> &Path {
        self.dir.path()
    }

    pub fn db(&self) -> rusqlite::Connection {
        rusqlite::Connection::open(self.path().join("fleetly.db")).unwrap()
    }
}

/// A registered session with its current token.
#[derive(Clone)]
pub struct Peer {
    pub id: SessionId,
    pub token: String,
    pub generation: i64,
    pub installation: String,
    pub external_id: String,
}

fn unique(prefix: &str) -> String {
    static N: AtomicU64 = AtomicU64::new(0);
    format!("{prefix}{}", N.fetch_add(1, Ordering::SeqCst))
}

pub fn install(store: &Store) -> String {
    store.create_installation(&unique("inst-")).unwrap()
}

pub fn register_with(
    store: &Store,
    installation: &str,
    external_id: &str,
    caps: &[&str],
) -> Result<Registration> {
    store.register(
        installation,
        RegisterRequest {
            harness: "claude".into(),
            machine: "studio".into(),
            alias: format!("alias-{external_id}"),
            external_id: external_id.into(),
            capabilities: caps.iter().map(|c| (*c).into()).collect(),
        },
    )
}

pub fn peer_in(store: &Store, installation: &str, caps: &[&str]) -> Peer {
    let ext = unique("ext-");
    let r = register_with(store, installation, &ext, caps).unwrap();
    Peer {
        id: r.session.id,
        token: r.token,
        generation: r.session.generation,
        installation: installation.to_owned(),
        external_id: ext,
    }
}

/// An automatic session in a fresh installation.
pub fn session(store: &Store, manual: bool) -> Peer {
    let inst = install(store);
    peer_in(store, &inst, if manual { &[] } else { &ALL })
}

pub fn code<T: std::fmt::Debug>(r: Result<T>) -> ErrorCode {
    r.unwrap_err().code
}

pub fn ev() -> String {
    unique("ev-")
}

pub fn send(store: &Store, from: &Peer, to: &Peer, body: &str, key: &str) -> Accepted {
    store
        .send_message(&from.token, SendRequest::new(&to.id, body, key))
        .unwrap()
}

pub fn claim(store: &Store, who: &Peer) -> Option<Claim> {
    store.claim_next(&who.token, Some(Activity::Idle)).unwrap()
}

pub fn report(store: &Store, who: &Peer, a: &Attempt, kind: ReportKind) -> Result<Report> {
    store.report(&who.token, a, &ev(), kind)
}

pub fn delivered(store: &Store, who: &Peer, a: &Attempt) -> Result<Report> {
    report(
        store,
        who,
        a,
        ReportKind::Delivered {
            turn: TurnKind::Exclusive,
        },
    )
}

/// Send, claim and begin dispatch of one task `from -> to`.
pub fn dispatching(store: &Store, from: &Peer, to: &Peer, key: &str) -> (MessageId, Attempt) {
    let id = send(store, from, to, "work", key).message_id;
    let c = claim(store, to).unwrap();
    store.begin_dispatch(&to.token, &c.attempt).unwrap();
    (id, c.attempt)
}
