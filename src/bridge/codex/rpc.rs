//! JSON-RPC client for the Codex app-server control socket.
//!
//! The connection stays open for the life of the client: closing it before a
//! response arrives is the known gotcha that loses the answer of a request.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use futures_util::stream::SplitSink;
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio::net::UnixStream;
use tokio::sync::{Mutex, broadcast, oneshot};
use tokio::task::JoinHandle;
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::Message;

type WsWriter = SplitSink<WebSocketStream<UnixStream>, Message>;

#[derive(Debug, thiserror::Error)]
pub enum CodexError {
    #[error("codex socket i/o: {0}")]
    Io(#[from] std::io::Error),
    #[error("codex connection closed before the response arrived")]
    Closed,
    #[error("codex rpc error {code}: {message}")]
    Rpc { code: i64, message: String },
    #[error("unexpected codex payload: {0}")]
    Payload(String),
    #[error("timed out waiting for the turn to end")]
    Timeout,
    #[error(
        "the Codex control socket path {} is {len} bytes, over the {max}-byte limit of unix socket paths on this system, so nothing can connect to the Codex app-server; start codex with a shorter CODEX_HOME (or HOME), for example a symlink such as /tmp/cx",
        path.display()
    )]
    SocketPathTooLong {
        path: PathBuf,
        len: usize,
        max: usize,
    },
}

/// Longest unix socket path the OS accepts: `sun_path` minus its NUL (104 bytes on macOS and the BSDs, 108 on Linux).
pub const MAX_SOCKET_PATH: usize = if cfg!(any(target_os = "linux", target_os = "android")) {
    107
} else {
    103
};

/// The OS refuses a longer path with a bare "path too long"; say which path and what to do instead.
pub fn check_socket_path(socket: &Path) -> Result<(), CodexError> {
    let len = socket.as_os_str().len();
    if len > MAX_SOCKET_PATH {
        return Err(CodexError::SocketPathTooLong {
            path: socket.to_owned(),
            len,
            max: MAX_SOCKET_PATH,
        });
    }
    Ok(())
}

/// Something the server pushed that is not the answer to one of our requests.
#[derive(Debug, Clone)]
pub enum Event {
    Notification {
        method: String,
        params: Value,
    },
    /// A request addressed to us (for example an approval). We never answer these:
    /// the TUI user must be the one who decides.
    ServerRequest {
        method: String,
        params: Value,
    },
}

type Pending = Arc<Mutex<HashMap<u64, oneshot::Sender<Result<Value, CodexError>>>>>;

pub struct RpcClient {
    writer: Arc<Mutex<WsWriter>>,
    pending: Pending,
    next_id: AtomicU64,
    events: broadcast::Sender<Event>,
    reader: JoinHandle<()>,
}

/// `CODEX_HOME` if set, else `~/.codex`.
pub fn default_codex_home() -> PathBuf {
    std::env::var_os("CODEX_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            PathBuf::from(std::env::var_os("HOME").unwrap_or_default()).join(".codex")
        })
}

pub fn control_socket(codex_home: &Path) -> PathBuf {
    codex_home
        .join("app-server-control")
        .join("app-server-control.sock")
}

impl RpcClient {
    /// Connects to a control socket and performs the `initialize` handshake.
    pub async fn connect(socket: &Path) -> Result<Self, CodexError> {
        check_socket_path(socket)?;
        let (ws, _) =
            tokio_tungstenite::client_async("ws://localhost/", UnixStream::connect(socket).await?)
                .await
                .map_err(ws_error)?;
        let (writer, mut reader) = ws.split();
        let writer = Arc::new(Mutex::new(writer));
        let pending: Pending = Arc::default();
        let (events, _) = broadcast::channel(256);
        let task = {
            let (pending, events) = (pending.clone(), events.clone());
            tokio::spawn(async move {
                // tungstenite queues pong replies; they go out with our next write.
                while let Some(Ok(msg)) = reader.next().await {
                    match msg {
                        Message::Text(text) => dispatch(text.as_str(), &pending, &events).await,
                        Message::Close(_) => break,
                        _ => {}
                    }
                }
                for (_, tx) in pending.lock().await.drain() {
                    let _ = tx.send(Err(CodexError::Closed));
                }
            })
        };
        let client = Self {
            writer,
            pending,
            next_id: AtomicU64::new(1),
            events,
            reader: task,
        };
        client
            .request(
                "initialize",
                json!({"clientInfo": {"name": "fleetly", "version": env!("CARGO_PKG_VERSION")},
                       "capabilities": {"experimentalApi": true}}),
            )
            .await?;
        client
            .writer
            .lock()
            .await
            .send(Message::text(json!({"method": "initialized"}).to_string()))
            .await
            .map_err(ws_error)?;
        Ok(client)
    }

    pub fn subscribe(&self) -> broadcast::Receiver<Event> {
        self.events.subscribe()
    }

    /// Sends a request and waits for its response (the connection must stay open).
    pub async fn request(&self, method: &str, params: Value) -> Result<Value, CodexError> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = oneshot::channel();
        self.pending.lock().await.insert(id, tx);
        let body = json!({"id": id, "method": method, "params": params}).to_string();
        if let Err(e) = self.writer.lock().await.send(Message::text(body)).await {
            self.pending.lock().await.remove(&id);
            return Err(ws_error(e));
        }
        rx.await.map_err(|_| CodexError::Closed)?
    }
}

fn ws_error(e: tokio_tungstenite::tungstenite::Error) -> CodexError {
    CodexError::Io(std::io::Error::other(e))
}

impl Drop for RpcClient {
    fn drop(&mut self) {
        self.reader.abort();
    }
}

async fn dispatch(text: &str, pending: &Pending, events: &broadcast::Sender<Event>) {
    let Ok(v) = serde_json::from_str::<Value>(text) else {
        return;
    };
    let method = v.get("method").and_then(Value::as_str).map(str::to_owned);
    let params = v.get("params").cloned().unwrap_or(Value::Null);
    match (method, v.get("id")) {
        (Some(method), Some(_)) => {
            let _ = events.send(Event::ServerRequest { method, params });
        }
        (Some(method), None) => {
            let _ = events.send(Event::Notification { method, params });
        }
        (None, Some(id)) => {
            let Some(tx) = pending
                .lock()
                .await
                .remove(&id.as_u64().unwrap_or(u64::MAX))
            else {
                return;
            };
            let _ = tx.send(match v.get("error") {
                Some(e) => Err(CodexError::Rpc {
                    code: e.get("code").and_then(Value::as_i64).unwrap_or(0),
                    message: e
                        .get("message")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_owned(),
                }),
                None => Ok(v.get("result").cloned().unwrap_or(Value::Null)),
            });
        }
        _ => {}
    }
}
