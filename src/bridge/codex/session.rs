//! Codex threads over the app-server control socket: discovery, idle/busy
//! detection, delivery (`turn/start`, `turn/steer`) and turn observation.

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use serde::Deserialize;
use serde_json::{Value, json};
use tokio::time::{Instant, sleep, timeout};

use super::rpc::{CodexError, Event, RpcClient, control_socket};

/// How many recent turns are inspected for ids, dedup and replies.
const RECENT_TURNS: u32 = 8;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Activity {
    Idle,
    Busy,
    /// A turn is running and blocked on an approval or a question for the TUI user.
    WaitingOnUser,
    NotLoaded,
    Error,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ThreadInfo {
    pub id: String,
    /// The user-facing thread title (`/rename` or the one Codex generates), if any.
    pub name: Option<String>,
    pub cwd: String,
    pub activity: Activity,
    /// A first user message exists (`thread.preview`): Codex titles a thread only after this.
    pub started: bool,
}

impl ThreadInfo {
    /// Session alias: the thread name, else `machine/codex/<cwd basename>`.
    pub fn alias(&self, machine: &str) -> String {
        match self.name.as_deref().map(str::trim) {
            Some(n) if !n.is_empty() => n.to_owned(),
            _ => self.fallback_alias(machine),
        }
    }

    pub fn fallback_alias(&self, machine: &str) -> String {
        let base = Path::new(&self.cwd)
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("");
        format!("{machine}/codex/{base}")
    }
}

/// Fixes the alias the first time the thread is read and never changes it afterwards: the name the
/// user gave before the first message (`codex --name`), else the fallback. Every later name or
/// automatic title (it arrives after the first turn, even while idle) is ignored, and so is an
/// explicit rename. A previous run's saved alias wins (see `restore`).
#[derive(Debug, Default)]
pub struct AliasTracker {
    alias: Option<String>,
}

impl AliasTracker {
    pub fn current(&self) -> Option<String> {
        self.alias.clone()
    }

    /// Alias saved by an earlier run of this thread's bridge (resume, bridge restart).
    pub fn restore(&mut self, alias: String) {
        self.alias.get_or_insert(alias);
    }

    pub fn resolve(
        &mut self,
        name: Option<&str>,
        started: bool,
        fallback: impl FnOnce() -> String,
    ) -> String {
        self.alias
            .get_or_insert_with(|| match name.map(str::trim) {
                // A name on a thread with turns may be the automatic title.
                Some(n) if !n.is_empty() && !started => n.to_owned(),
                _ => fallback(),
            })
            .clone()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeliveryMode {
    /// Only start a turn when the thread is idle; otherwise report `Busy`.
    Queue,
    /// Add the text to the running turn (`turn/steer`).
    Steer,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DeliveryOutcome {
    Started,
    Steered,
    /// A user message with this id already exists in the thread; nothing was sent.
    AlreadyDelivered,
    /// Queue mode and a turn is running; nothing was sent.
    Busy,
    /// The thread is not loaded in the daemon (session closed); nothing was sent.
    NotLoaded,
    /// Steer mode but no turn is running; nothing was sent.
    NotRunning,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeliveryEvidence {
    pub outcome: DeliveryOutcome,
    pub thread_id: String,
    /// The turn that carries (or carried) the message.
    pub turn_id: Option<String>,
    /// The thread history shows a user message with our `clientId` in that turn.
    pub confirmed_in_history: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TurnStatus {
    Completed,
    Interrupted,
    Failed,
    InProgress,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TurnOutcome {
    pub turn_id: String,
    pub status: TurnStatus,
    /// Text of the last agent message of this exact turn (final answer preferred).
    pub final_message: Option<String>,
    pub error: Option<String>,
}

#[derive(Deserialize)]
struct Turn {
    id: String,
    status: String,
    #[serde(default)]
    items: Vec<Item>,
    error: Option<Value>,
}

#[derive(Deserialize)]
#[serde(tag = "type")]
enum Item {
    #[serde(rename = "userMessage")]
    User {
        #[serde(rename = "clientId")]
        client_id: Option<String>,
    },
    #[serde(rename = "agentMessage")]
    Agent { text: String, phase: Option<String> },
    #[serde(other)]
    Other,
}

impl Turn {
    fn status(&self) -> TurnStatus {
        match self.status.as_str() {
            "completed" => TurnStatus::Completed,
            "interrupted" => TurnStatus::Interrupted,
            "failed" => TurnStatus::Failed,
            _ => TurnStatus::InProgress,
        }
    }

    fn has_client_id(&self, id: &str) -> bool {
        self.items
            .iter()
            .any(|i| matches!(i, Item::User { client_id: Some(c) } if c == id))
    }

    /// Last agent message of the turn. A turn that did not complete only yields a real
    /// final answer: an interrupted turn's partial commentary is not a reply.
    fn final_message(&self) -> Option<String> {
        let all: Vec<_> = self
            .items
            .iter()
            .filter_map(|i| match i {
                Item::Agent { text, phase } => {
                    Some((text, phase.as_deref() == Some("final_answer")))
                }
                _ => None,
            })
            .collect();
        let pick = all.iter().rfind(|(_, fin)| *fin);
        let pick = if self.status() == TurnStatus::Completed {
            pick.or(all.last())
        } else {
            pick
        };
        pick.map(|(t, _)| (*t).clone())
    }
}

/// One connection to the shared app-server; keep it alive while sessions are used.
#[derive(Clone)]
pub struct CodexClient {
    rpc: Arc<RpcClient>,
}

impl CodexClient {
    pub async fn connect(codex_home: &Path) -> Result<Self, CodexError> {
        Self::connect_socket(&control_socket(codex_home)).await
    }

    pub async fn connect_socket(socket: &Path) -> Result<Self, CodexError> {
        Ok(Self {
            rpc: Arc::new(RpcClient::connect(socket).await?),
        })
    }

    pub fn rpc(&self) -> &RpcClient {
        &self.rpc
    }

    /// Loaded, non-ephemeral threads (ephemeral ones are Codex helper threads).
    pub async fn threads(&self) -> Result<Vec<ThreadInfo>, CodexError> {
        let listed = self.rpc.request("thread/loaded/list", json!({})).await?;
        let mut out = Vec::new();
        for id in listed["data"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
        {
            let info = self.session(id).info_raw().await?;
            if info.1 {
                out.push(info.0);
            }
        }
        Ok(out)
    }

    pub fn session(&self, thread_id: &str) -> CodexSession {
        CodexSession {
            client: self.clone(),
            thread_id: thread_id.to_owned(),
        }
    }
}

pub struct CodexSession {
    client: CodexClient,
    thread_id: String,
}

impl CodexSession {
    pub fn thread_id(&self) -> &str {
        &self.thread_id
    }

    /// Returns the thread info and whether it is a real (non-ephemeral) thread.
    async fn info_raw(&self) -> Result<(ThreadInfo, bool), CodexError> {
        let r = self
            .client
            .rpc
            .request("thread/read", json!({"threadId": self.thread_id}))
            .await?;
        let t = &r["thread"];
        let flags = t["status"]["activeFlags"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        let activity = match t["status"]["type"].as_str() {
            Some("idle") => Activity::Idle,
            Some("active")
                if flags
                    .iter()
                    .any(|f| f.as_str().is_some_and(|f| f.starts_with("waitingOn"))) =>
            {
                Activity::WaitingOnUser
            }
            Some("active") => Activity::Busy,
            Some("notLoaded") => Activity::NotLoaded,
            _ => Activity::Error,
        };
        let info = ThreadInfo {
            id: self.thread_id.clone(),
            name: t["name"].as_str().map(str::to_owned),
            started: t["preview"].as_str().is_some_and(|p| !p.is_empty()),
            cwd: t["cwd"].as_str().unwrap_or_default().to_owned(),
            activity,
        };
        Ok((info, !t["ephemeral"].as_bool().unwrap_or(false)))
    }

    pub async fn info(&self) -> Result<ThreadInfo, CodexError> {
        Ok(self.info_raw().await?.0)
    }

    /// Most recent turns, newest first, with their items.
    async fn recent_turns(&self) -> Result<Vec<Turn>, CodexError> {
        let r = match self
            .client
            .rpc
            .request(
                "thread/turns/list",
                json!({"threadId": self.thread_id, "limit": RECENT_TURNS, "itemsView": "full"}),
            )
            .await
        {
            // A thread with no rollout yet (never got a user message, or the first one is
            // still being written) has no history: real Codex answers with these errors
            // instead of an empty page. shortcut: matched by message text.
            Err(CodexError::Rpc { message, .. })
                if message.contains("not materialized")
                    || message.contains("list_turns is not supported yet") =>
            {
                return Ok(Vec::new());
            }
            other => other?,
        };
        serde_json::from_value(r["data"].clone()).map_err(|e| CodexError::Payload(e.to_string()))
    }

    /// Id of the turn currently running, if any.
    pub async fn active_turn(&self) -> Result<Option<String>, CodexError> {
        let turns = self.recent_turns().await?;
        Ok(turns
            .into_iter()
            .find(|t| t.status() == TurnStatus::InProgress)
            .map(|t| t.id))
    }

    /// Delivers `text` to the session. `message_id` is the gateway message id: it is
    /// sent as `clientUserMessageId` and checked against the history first, so a retry
    /// never types the same message twice.
    pub async fn deliver(
        &self,
        text: &str,
        mode: DeliveryMode,
        message_id: &str,
    ) -> Result<DeliveryEvidence, CodexError> {
        let evidence = |outcome, turn_id, confirmed| DeliveryEvidence {
            outcome,
            thread_id: self.thread_id.clone(),
            turn_id,
            confirmed_in_history: confirmed,
        };
        if let Some(t) = self
            .recent_turns()
            .await?
            .into_iter()
            .find(|t| t.has_client_id(message_id))
        {
            return Ok(evidence(
                DeliveryOutcome::AlreadyDelivered,
                Some(t.id),
                true,
            ));
        }
        let input = json!([{"type": "text", "text": text}]);
        let (outcome, sent_turn) = match (self.info().await?.activity, mode) {
            (Activity::NotLoaded | Activity::Error, _) => {
                return Ok(evidence(DeliveryOutcome::NotLoaded, None, false));
            }
            (Activity::Idle, _) => {
                // No overrides: the thread keeps its model, cwd, sandbox and approval policy.
                let r = self
                    .client
                    .rpc
                    .request(
                        "turn/start",
                        json!({"threadId": self.thread_id, "clientUserMessageId": message_id, "input": input}),
                    )
                    .await?;
                (
                    DeliveryOutcome::Started,
                    r["turn"]["id"].as_str().map(str::to_owned),
                )
            }
            (_, DeliveryMode::Queue) => return Ok(evidence(DeliveryOutcome::Busy, None, false)),
            (_, DeliveryMode::Steer) => {
                let Some(turn) = self.active_turn().await? else {
                    return Ok(evidence(DeliveryOutcome::NotRunning, None, false));
                };
                let r = self
                    .client
                    .rpc
                    .request(
                        "turn/steer",
                        json!({"threadId": self.thread_id, "expectedTurnId": turn,
                               "clientUserMessageId": message_id, "input": input}),
                    )
                    .await?;
                (
                    DeliveryOutcome::Steered,
                    r["turnId"].as_str().map(str::to_owned).or(Some(turn)),
                )
            }
        };
        // Confirm in the history; the turn that holds our message is authoritative.
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            if let Some(t) = self
                .recent_turns()
                .await?
                .into_iter()
                .find(|t| t.has_client_id(message_id))
            {
                return Ok(evidence(outcome, Some(t.id), true));
            }
            if Instant::now() >= deadline {
                return Ok(evidence(outcome, sent_turn, false));
            }
            sleep(Duration::from_millis(250)).await;
        }
    }

    /// Waits until `turn_id` is no longer in progress and returns its outcome. Wakes
    /// on server notifications and re-reads the history every second, so a missed
    /// notification only costs a second.
    pub async fn wait_turn_end(
        &self,
        turn_id: &str,
        limit: Duration,
    ) -> Result<TurnOutcome, CodexError> {
        let mut events = self.client.rpc.subscribe();
        timeout(limit, async {
            loop {
                if let Some(t) = self
                    .recent_turns()
                    .await?
                    .into_iter()
                    .find(|t| t.id == turn_id)
                    && t.status() != TurnStatus::InProgress
                {
                    return Ok(TurnOutcome {
                        turn_id: t.id.clone(),
                        status: t.status(),
                        final_message: t.final_message(),
                        error: t.error.as_ref().map(|e| e.to_string()),
                    });
                }
                let wake = async {
                    while let Ok(ev) = events.recv().await {
                        if matches!(&ev, Event::Notification { method, params }
                            if (method == "turn/completed" || method == "thread/status/changed")
                                && params["threadId"] == self.thread_id.as_str())
                        {
                            return;
                        }
                    }
                };
                let _ = timeout(Duration::from_secs(1), wake).await;
            }
        })
        .await
        .map_err(|_| CodexError::Timeout)?
    }
}
