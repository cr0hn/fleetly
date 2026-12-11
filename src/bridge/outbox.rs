//! Durable local queue shared by the Claude and Codex bridges: `send_message` when the gateway
//! cannot take it right now, and delivery reports of a task.
//!
//! One file per harness session id under `$XDG_STATE_HOME/fleetly/outbox/` (else
//! `~/.local/state/fleetly/outbox/`), mode 0600 in a 0700 directory, written atomically
//! (temp file, fsync, rename).
//! An entry keeps its idempotency key, so a retry after a lost answer never duplicates the
//! task. Entries are retried with exponential backoff and jitter until the gateway accepts
//! them, answers with a permanent error, or they expire. The final state stays visible
//! (`outbox_status`) for a day, then the entry is dropped.

use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::client::GatewayError;

const KEEP_FINISHED_MS: u64 = 24 * 3600 * 1000;
const MAX_BACKOFF_MS: u64 = 5 * 60 * 1000;

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum State {
    Queued,
    Accepted,
    Failed,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Entry {
    pub idempotency_key: String,
    pub to_session_id: String,
    pub text: String,
    pub mode: String,
    pub parent_id: Option<String>,
    /// Local file paths, uploaded at each delivery attempt (staged uploads expire in an hour).
    pub attachments: Vec<String>,
    pub created_ms: u64,
    /// Message body lifetime: past this the entry is dropped as expired.
    pub expires_ms: u64,
    pub attempts: u32,
    pub next_at_ms: u64,
    pub state: State,
    pub message_id: Option<String>,
    /// Gateway error code of the last failure.
    pub error: Option<String>,
    pub finished_ms: Option<u64>,
    /// Job data of entries that are not sends (a delivery report).
    #[serde(default)]
    pub payload: Option<Value>,
}

pub fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

/// `$XDG_STATE_HOME/fleetly`, else `~/.local/state/fleetly`.
pub fn state_dir() -> PathBuf {
    std::env::var_os("XDG_STATE_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .or_else(|| std::env::home_dir().map(|h| h.join(".local/state")))
        .unwrap_or_else(|| PathBuf::from("."))
        .join("fleetly")
}

/// Exponential backoff with jitter: `base * 2^attempts` capped at five minutes, plus up to half
/// of it at random. `retry_after_ms` from the gateway is a floor.
pub fn backoff_ms(base_ms: u64, attempts: u32, retry_after_ms: Option<u64>) -> u64 {
    let d = base_ms
        .saturating_mul(1u64 << attempts.min(20))
        .min(MAX_BACKOFF_MS);
    let mut r = [0u8; 4];
    let _ = getrandom::fill(&mut r);
    let jitter = u64::from(u32::from_le_bytes(r)) % (d / 2).max(1);
    (d + jitter).max(retry_after_ms.unwrap_or(0))
}

pub struct Outbox {
    dir: PathBuf,
    base_ms: u64,
    lock: tokio::sync::Mutex<()>,
}

impl Outbox {
    pub fn new(state_dir: &Path, base_ms: u64) -> Self {
        Self::named(state_dir, "outbox", base_ms)
    }

    /// Another queue of the same kind in its own directory (`reports`).
    pub fn named(state_dir: &Path, name: &str, base_ms: u64) -> Self {
        Self {
            dir: state_dir.join(name),
            base_ms,
            lock: tokio::sync::Mutex::new(()),
        }
    }

    pub fn base_ms(&self) -> u64 {
        self.base_ms
    }

    fn file(&self, external_id: &str) -> PathBuf {
        let safe: String = external_id
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                    c
                } else {
                    '_'
                }
            })
            .collect();
        self.dir.join(format!("{safe}.json"))
    }

    /// The entries of one session. A missing file is an empty queue; a file that is not valid
    /// JSON is kept aside as `<name>.corrupt-<ms>` and reported, never read as empty and then
    /// overwritten.
    fn read(&self, external_id: &str) -> std::io::Result<Vec<Entry>> {
        let path = self.file(external_id);
        let raw = match std::fs::read(&path) {
            Ok(r) => r,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(e),
        };
        serde_json::from_slice(&raw).map_err(|_| {
            let aside = path.with_extension(format!("json.corrupt-{}", now_ms()));
            let _ = std::fs::rename(&path, &aside);
            tracing::error!(file = %aside.display(), "outbox file is corrupt; kept aside");
            std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("outbox file is corrupt; kept as {}", aside.display()),
            )
        })
    }

    /// Exclusive OS lock of one session's file, shared with other bridge processes (the file
    /// is also written by every bridge of the same harness session). Released on drop.
    fn lock_file(&self, external_id: &str) -> std::io::Result<std::fs::File> {
        use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&self.dir)?;
        let f = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .open(self.file(external_id).with_extension("lock"))?;
        f.lock()?;
        Ok(f)
    }

    /// Temp file, fsync, rename, fsync of the directory. Call with the lock held.
    fn write(&self, external_id: &str, entries: &[Entry]) -> std::io::Result<()> {
        use std::io::Write;
        use std::os::unix::fs::OpenOptionsExt;
        let path = self.file(external_id);
        let mut r = [0u8; 8];
        let _ = getrandom::fill(&mut r);
        let tmp = path.with_extension(format!(
            "{}.{}.tmp",
            std::process::id(),
            u64::from_le_bytes(r)
        ));
        let mut f = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&tmp)?;
        let done = f
            .write_all(&serde_json::to_vec(entries)?)
            .and_then(|()| f.sync_all())
            .and_then(|()| std::fs::rename(&tmp, &path));
        if done.is_err() {
            let _ = std::fs::remove_file(&tmp);
        }
        done?;
        std::fs::File::open(&self.dir)?.sync_all()
    }

    /// Queue an entry (persisted before this returns).
    pub async fn add(&self, external_id: &str, e: Entry) -> std::io::Result<()> {
        let _g = self.lock.lock().await;
        let _f = self.lock_file(external_id)?;
        let mut all = self.read(external_id)?;
        if all.iter().any(|x| x.idempotency_key == e.idempotency_key) {
            return Ok(());
        }
        all.push(e);
        self.write(external_id, &all)
    }

    pub async fn list(&self, external_id: &str) -> Vec<Entry> {
        let _g = self.lock.lock().await;
        let Ok(_f) = self.lock_file(external_id) else {
            return Vec::new();
        };
        self.read(external_id).unwrap_or_default()
    }

    /// Session ids (file names) that still hold a queued entry: leftovers of an earlier process.
    pub async fn queued_ids(&self) -> Vec<String> {
        let Ok(rd) = std::fs::read_dir(&self.dir) else {
            return Vec::new();
        };
        let stems: Vec<String> = rd
            .flatten()
            .filter(|f| f.path().extension().is_some_and(|x| x == "json"))
            .filter_map(|f| {
                f.path()
                    .file_stem()
                    .map(|s| s.to_string_lossy().into_owned())
            })
            .collect();
        let mut out = Vec::new();
        for id in stems {
            if self
                .list(&id)
                .await
                .iter()
                .any(|e| e.state == State::Queued)
            {
                out.push(id);
            }
        }
        out
    }

    /// Queued entries whose time has come. Expired ones are failed here, finished ones past
    /// their retention are dropped.
    pub async fn due(&self, external_id: &str, now: u64) -> Vec<Entry> {
        let _g = self.lock.lock().await;
        let Ok(_f) = self.lock_file(external_id) else {
            return Vec::new();
        };
        let mut all = self.read(external_id).unwrap_or_default();
        let before = serde_json::to_vec(&all).unwrap_or_default();
        all.retain(|e| e.finished_ms.is_none_or(|f| now < f + KEEP_FINISHED_MS));
        for e in all.iter_mut().filter(|e| e.state == State::Queued) {
            if now >= e.expires_ms {
                e.state = State::Failed;
                e.error = Some("expired".into());
                e.finished_ms = Some(now);
                e.text.clear();
                e.payload = None;
            }
        }
        if serde_json::to_vec(&all).unwrap_or_default() != before {
            let _ = self.write(external_id, &all);
        }
        all.into_iter()
            .filter(|e| e.state == State::Queued && now >= e.next_at_ms)
            .collect()
    }

    /// Record the outcome of one delivery attempt.
    pub async fn settle(&self, external_id: &str, key: &str, outcome: Outcome) {
        let _g = self.lock.lock().await;
        let Ok(_f) = self.lock_file(external_id) else {
            return;
        };
        let Ok(mut all) = self.read(external_id) else {
            return;
        };
        let now = now_ms();
        if let Some(e) = all.iter_mut().find(|e| e.idempotency_key == key) {
            match outcome {
                Outcome::Accepted(id) => {
                    e.state = State::Accepted;
                    e.message_id = Some(id);
                    e.error = None;
                    e.finished_ms = Some(now);
                    e.text.clear(); // the content is no longer needed on disk
                    e.payload = None;
                }
                Outcome::Retry {
                    code,
                    retry_after_ms,
                } => {
                    e.attempts += 1;
                    e.error = Some(code);
                    e.next_at_ms = now + backoff_ms(self.base_ms, e.attempts, retry_after_ms);
                }
                Outcome::Failed(code) => {
                    e.state = State::Failed;
                    e.error = Some(code);
                    e.finished_ms = Some(now);
                    e.text.clear();
                    e.payload = None;
                }
            }
            let _ = self.write(external_id, &all);
        }
    }

    /// Try every due entry of `id` with `deliver`: accepted, permanently refused (not
    /// `retryable`) or kept for a later try with backoff. `ordered` makes it a strict line:
    /// the oldest queued entry goes first and a retry stops the pass.
    pub async fn drain<F, Fut>(&self, id: &str, ordered: bool, deliver: F)
    where
        F: Fn(Entry) -> Fut,
        Fut: std::future::Future<Output = Result<Value, GatewayError>>,
    {
        loop {
            let mut due = self.due(id, now_ms()).await;
            if ordered {
                let head = self
                    .list(id)
                    .await
                    .into_iter()
                    .find(|e| e.state == State::Queued);
                due.retain(|e| {
                    head.as_ref()
                        .is_some_and(|h| h.idempotency_key == e.idempotency_key)
                });
            }
            let mut retried = false;
            let mut any = false;
            for e in due {
                any = true;
                let outcome = match deliver(e.clone()).await {
                    Ok(v) => {
                        Outcome::Accepted(v["message_id"].as_str().unwrap_or_default().to_owned())
                    }
                    Err(g) if g.retryable => {
                        retried = true;
                        Outcome::Retry {
                            code: g.code,
                            retry_after_ms: g.retry_after_ms,
                        }
                    }
                    Err(g) => Outcome::Failed(g.code),
                };
                self.settle(id, &e.idempotency_key, outcome).await;
                if ordered {
                    break;
                }
            }
            if !ordered || retried || !any {
                return;
            }
        }
    }

    /// Remove entries and files of sessions that have not been touched for `max_age_ms`.
    pub fn purge_old(&self, max_age_ms: u64) {
        let Ok(rd) = std::fs::read_dir(&self.dir) else {
            return;
        };
        for e in rd.flatten() {
            let old = e
                .metadata()
                .and_then(|m| m.modified())
                .ok()
                .and_then(|t| t.elapsed().ok())
                .is_some_and(|age| age.as_millis() as u64 > max_age_ms);
            if old {
                let _ = std::fs::remove_file(e.path());
            }
        }
    }
}

pub enum Outcome {
    Accepted(String),
    Retry {
        code: String,
        retry_after_ms: Option<u64>,
    },
    Failed(String),
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(key: &str) -> Entry {
        Entry {
            idempotency_key: key.into(),
            to_session_id: "t".into(),
            text: "secret text".into(),
            mode: "queue".into(),
            parent_id: None,
            attachments: vec![],
            created_ms: 0,
            expires_ms: 10_000,
            attempts: 0,
            next_at_ms: 0,
            state: State::Queued,
            message_id: None,
            error: None,
            finished_ms: None,
            payload: None,
        }
    }

    #[test]
    fn backoff_grows_is_capped_and_honours_retry_after() {
        let lo = backoff_ms(1000, 0, None);
        assert!((1000..1500).contains(&lo), "{lo}");
        let hi = backoff_ms(1000, 30, None);
        assert!(
            (MAX_BACKOFF_MS..MAX_BACKOFF_MS * 3 / 2).contains(&hi),
            "{hi}"
        );
        assert!(backoff_ms(1000, 0, Some(900_000)) >= 900_000);
    }

    #[tokio::test]
    async fn queued_ids_lists_only_sessions_with_pending_entries() {
        let d = tempfile::tempdir().unwrap();
        let o = Outbox::new(d.path(), 1);
        o.add("pending", entry("k1")).await.unwrap();
        o.add("done", entry("k2")).await.unwrap();
        o.settle("done", "k2", Outcome::Accepted("m".into())).await;
        assert_eq!(o.queued_ids().await, vec!["pending".to_owned()]);
    }

    #[tokio::test]
    async fn file_is_private_keeps_the_key_and_settles() {
        use std::os::unix::fs::PermissionsExt;
        let d = tempfile::tempdir().unwrap();
        let o = Outbox::new(d.path(), 1);
        o.add("sess/1", entry("k1")).await.unwrap();
        o.add("sess/1", entry("k1")).await.unwrap();
        let f = o.file("sess/1");
        assert_eq!(f.file_name().unwrap(), "sess_1.json");
        assert_eq!(
            std::fs::metadata(&f).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert_eq!(
            std::fs::metadata(&o.dir).unwrap().permissions().mode() & 0o777,
            0o700
        );
        assert_eq!(o.list("sess/1").await.len(), 1, "same key is one entry");
        assert_eq!(o.due("sess/1", 5).await.len(), 1);
        o.settle(
            "sess/1",
            "k1",
            Outcome::Retry {
                code: "unavailable".into(),
                retry_after_ms: Some(60_000),
            },
        )
        .await;
        assert!(o.due("sess/1", 5).await.is_empty(), "waits for its backoff");
        o.settle("sess/1", "k1", Outcome::Accepted("m1".into()))
            .await;
        let e = &o.list("sess/1").await[0];
        assert_eq!(
            (e.state, e.message_id.as_deref()),
            (State::Accepted, Some("m1"))
        );
        assert!(e.text.is_empty(), "no content kept after acceptance");
    }

    fn gw_err(code: &str, retryable: bool, retry_after_ms: Option<u64>) -> GatewayError {
        GatewayError {
            code: code.into(),
            status: 429,
            retryable,
            retry_after_ms,
            message: String::new(),
        }
    }

    #[tokio::test]
    async fn drain_follows_the_server_retryable_flag_and_retry_after() {
        let d = tempfile::tempdir().unwrap();
        let o = Outbox::new(d.path(), 1);
        for k in ["quota", "refused", "ok"] {
            let mut e = entry(k);
            e.expires_ms = u64::MAX;
            o.add("s", e).await.unwrap();
        }
        o.drain("s", false, |e| async move {
            match e.idempotency_key.as_str() {
                "quota" => Err(gw_err("quota_exceeded", true, Some(3_600_000))),
                "refused" => Err(gw_err("unknown_session", false, None)),
                _ => Ok(serde_json::json!({"message_id": "m1"})),
            }
        })
        .await;
        let all = o.list("s").await;
        let by = |k: &str| all.iter().find(|e| e.idempotency_key == k).unwrap().clone();
        let q = by("quota");
        assert_eq!((q.state, q.attempts), (State::Queued, 1));
        assert!(
            q.next_at_ms >= now_ms() + 3_500_000,
            "retry_after is a floor"
        );
        let r = by("refused");
        assert_eq!(
            (r.state, r.error.as_deref()),
            (State::Failed, Some("unknown_session"))
        );
        assert!(
            r.text.is_empty(),
            "no content kept after a permanent refusal"
        );
        assert_eq!(by("ok").state, State::Accepted);
    }

    #[tokio::test]
    async fn an_ordered_drain_stops_at_the_first_retry() {
        let d = tempfile::tempdir().unwrap();
        let o = Outbox::new(d.path(), 1);
        for k in ["a", "b"] {
            let mut e = entry(k);
            e.expires_ms = u64::MAX;
            o.add("s", e).await.unwrap();
        }
        let seen = std::sync::Mutex::new(vec![]);
        o.drain("s", true, |e| {
            seen.lock().unwrap().push(e.idempotency_key.clone());
            async { Err(gw_err("unavailable", true, None)) }
        })
        .await;
        assert_eq!(*seen.lock().unwrap(), ["a"], "b never jumps ahead of a");
        let all = o.list("s").await;
        assert!(all.iter().all(|e| e.state == State::Queued));
    }

    #[tokio::test]
    async fn a_corrupt_file_is_kept_aside_and_reported_not_overwritten() {
        let d = tempfile::tempdir().unwrap();
        let o = Outbox::new(d.path(), 1);
        o.add("s", entry("k0")).await.unwrap();
        std::fs::write(o.file("s"), b"{ not json").unwrap();
        let e = o.add("s", entry("k1")).await.unwrap_err();
        assert_eq!(e.kind(), std::io::ErrorKind::InvalidData);
        let aside: Vec<_> = std::fs::read_dir(&o.dir)
            .unwrap()
            .flatten()
            .filter(|f| f.file_name().to_string_lossy().contains(".corrupt-"))
            .collect();
        assert_eq!(aside.len(), 1);
        assert_eq!(std::fs::read(aside[0].path()).unwrap(), b"{ not json");
        o.add("s", entry("k1")).await.unwrap(); // the queue works again
        assert_eq!(o.list("s").await.len(), 1);
    }

    #[tokio::test]
    async fn writes_leave_no_temp_files() {
        let d = tempfile::tempdir().unwrap();
        let o = Outbox::new(d.path(), 1);
        o.add("s", entry("k")).await.unwrap();
        let names: Vec<String> = std::fs::read_dir(&o.dir)
            .unwrap()
            .flatten()
            .map(|f| f.file_name().to_string_lossy().into_owned())
            .collect();
        assert!(names.iter().all(|n| !n.ends_with(".tmp")), "{names:?}");
    }

    #[tokio::test]
    async fn expiry_fails_the_entry() {
        let d = tempfile::tempdir().unwrap();
        let o = Outbox::new(d.path(), 1);
        o.add("s", entry("k")).await.unwrap();
        assert!(o.due("s", 20_000).await.is_empty());
        let e = &o.list("s").await[0];
        assert_eq!(
            (e.state, e.error.as_deref()),
            (State::Failed, Some("expired"))
        );
    }
}
