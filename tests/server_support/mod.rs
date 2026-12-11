//! Real server on an ephemeral port over real HTTP, with a temp data dir.
#![allow(dead_code)]

use fleetly::domain::SystemClock;
use fleetly::server::{ServerConfig, serve_on};
use fleetly::store::{Config, Store};
use serde_json::{Value, json};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;
use tempfile::TempDir;
use tokio::sync::oneshot;
use tokio::task::JoinHandle;

pub const ALL: [&str; 3] = ["wake_idle", "steer_active", "reply_by_turn"];

pub struct Server {
    pub url: String,
    pub http: reqwest::Client,
    stop: Option<oneshot::Sender<()>>,
    task: Option<JoinHandle<fleetly::domain::Result<()>>>,
}

pub fn open(dir: &Path) -> Store {
    // The previous server releases the data dir lock when it returns.
    Store::open(Config::new(dir), Arc::new(SystemClock)).unwrap()
}

impl Server {
    pub async fn start(store: Store) -> Self {
        Self::start_with(store, ServerConfig::default()).await
    }

    pub async fn start_with(store: Store, cfg: ServerConfig) -> Self {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let (tx, rx) = oneshot::channel::<()>();
        let task = tokio::spawn(serve_on(listener, cfg, store, async move {
            let _ = rx.await;
        }));
        Self {
            url,
            http: reqwest::Client::new(),
            stop: Some(tx),
            task: Some(task),
        }
    }

    /// Graceful stop; returns once the store is closed.
    pub async fn stop(mut self) {
        let _ = self.stop.take().unwrap().send(());
        tokio::time::timeout(Duration::from_secs(10), self.task.take().unwrap())
            .await
            .expect("server stops promptly")
            .unwrap()
            .unwrap();
    }

    pub async fn post(&self, path: &str, token: &str, body: Value) -> (u16, Value) {
        let r = self
            .http
            .post(format!("{}/v1/{path}", self.url))
            .bearer_auth(token)
            .json(&body)
            .send()
            .await
            .unwrap();
        let status = r.status().as_u16();
        let text = r.text().await.unwrap();
        (status, serde_json::from_str(&text).unwrap_or(Value::Null))
    }

    pub async fn ok(&self, path: &str, token: &str, body: Value) -> Value {
        let (s, v) = self.post(path, token, body).await;
        assert_eq!(s, 200, "{path}: {v}");
        v
    }

    pub async fn register(&self, inst: &str, ext: &str, caps: &[&str]) -> (String, String) {
        let v = self
            .ok(
                "register",
                inst,
                json!({"harness": "omp", "machine": "m1", "alias": format!("alias-{ext}"),
                       "external_id": ext, "capabilities": caps}),
            )
            .await;
        let tok = v["session_token"].as_str().unwrap().to_owned();
        self.ok(
            "heartbeat",
            &tok,
            json!({"alias": format!("alias-{ext}"), "activity": "idle"}),
        )
        .await;
        (v["session_id"].as_str().unwrap().to_owned(), tok)
    }

    pub async fn send(&self, tok: &str, to: &str, text: &str, key: &str) -> (u16, Value) {
        self.post(
            "tools/send_message",
            tok,
            json!({"to_session_id": to, "text": text, "idempotency_key": key}),
        )
        .await
    }

    pub async fn metric(&self, name: &str) -> Option<f64> {
        let text = self
            .http
            .get(format!("{}/metrics", self.url))
            .send()
            .await
            .unwrap()
            .text()
            .await
            .unwrap();
        text.lines()
            .find(|l| l.starts_with(name) && !l.starts_with('#'))
            .and_then(|l| l.rsplit(' ').next())
            .and_then(|v| v.parse().ok())
    }
}

/// A temp data dir with one installation, and the store already open.
pub fn fresh() -> (TempDir, Store, String) {
    let dir = TempDir::new().unwrap();
    let store = open(dir.path());
    let inst = store.create_installation("test").unwrap();
    (dir, store, inst)
}

pub fn code(v: &Value) -> &str {
    v["error"]["code"].as_str().unwrap_or("<none>")
}
