//! MCP tools exposed to the Claude session (docs/api.md section 12, plus `fleetly_reply`,
//! `session_mode` and `outbox_status`, which belong to this bridge).

use std::sync::Arc;

use rmcp::handler::server::wrapper::Parameters;
use rmcp::{ServiceExt, schemars, tool, tool_router, transport::stdio};
use serde::Deserialize;
use serde_json::{Value, json};

use super::{Bridge, ReplyReq, SendReq};

#[derive(Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
struct FileRef {
    /// Local file path.
    path: String,
}

fn paths(files: Option<Vec<FileRef>>) -> Vec<String> {
    files
        .unwrap_or_default()
        .into_iter()
        .map(|f| f.path)
        .collect()
}

#[derive(Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
struct ReplyArgs {
    /// The task id from the `[fleetly] Task from ... (id <id>)` header.
    task_id: String,
    /// Your answer. Required unless you decline.
    text: Option<String>,
    /// `answered` (default) or `declined`.
    status: Option<String>,
    /// Why you decline; required with `declined`.
    reason: Option<String>,
    attachments: Option<Vec<FileRef>>,
}

#[derive(Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
struct SendArgs {
    to_session_id: String,
    text: String,
    /// `queue` (default) waits for the session to be idle; `steer` inserts into a running turn.
    mode: Option<String>,
    /// Reuse the same key to retry safely after a lost answer.
    idempotency_key: Option<String>,
    attachments: Option<Vec<FileRef>>,
}

#[derive(Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
struct ListArgs {
    machine: Option<String>,
    harness: Option<String>,
    /// Case-insensitive substring of the alias.
    alias: Option<String>,
    /// `online`, `unknown` or `offline`.
    presence: Option<String>,
    /// `wake_idle`, `steer_active` or `reply_by_turn`.
    capability: Option<String>,
    cursor: Option<String>,
    /// 1 to 200, default 50.
    limit: Option<u32>,
}

#[derive(Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
struct StatusArgs {
    message_id: String,
}

#[derive(Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
struct ReceiveArgs {
    /// 1 to 50, default 10.
    limit: Option<u32>,
}

#[derive(Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
struct ModeArgs {
    /// `accept`: tasks wake this session. `mailbox_only`: tasks wait for `receive_messages`.
    /// `closed`: no new tasks are accepted for this session.
    mode: String,
}

#[derive(Clone)]
struct Tools(Arc<Bridge>);

fn out(r: Result<Value, String>) -> Result<String, String> {
    r.map(|v| serde_json::to_string(&v).unwrap_or_default())
}

#[tool_router(server_handler)]
impl Tools {
    /// Answer a task another agent session gave you (once, when done), or decline it with
    /// status `declined` and a reason.
    #[tool]
    async fn fleetly_reply(&self, Parameters(a): Parameters<ReplyArgs>) -> Result<String, String> {
        out(self
            .0
            .reply(ReplyReq {
                task_id: a.task_id,
                text: a.text,
                status: a.status,
                reason: a.reason,
                attachments: paths(a.attachments),
            })
            .await)
    }

    /// Send a task to another agent session through the fleetly gateway. If the gateway is
    /// unreachable the send is kept locally and retried (see `outbox_status`).
    #[tool]
    async fn send_message(&self, Parameters(a): Parameters<SendArgs>) -> Result<String, String> {
        out(self
            .0
            .send(SendReq {
                to_session_id: a.to_session_id,
                text: a.text,
                mode: a.mode,
                idempotency_key: a.idempotency_key,
                attachments: paths(a.attachments),
            })
            .await)
    }

    /// List agent sessions known to the fleetly gateway.
    #[tool]
    async fn list_sessions(&self, Parameters(a): Parameters<ListArgs>) -> Result<String, String> {
        out(self
            .0
            .forward(
                "list_sessions",
                json!({"machine": a.machine, "harness": a.harness, "alias": a.alias,
                       "presence": a.presence, "capability": a.capability,
                       "cursor": a.cursor, "limit": a.limit}),
            )
            .await)
    }

    /// Delivery and reply status of a message you sent.
    #[tool]
    async fn message_status(
        &self,
        Parameters(a): Parameters<StatusArgs>,
    ) -> Result<String, String> {
        out(self
            .0
            .forward("message_status", json!({"message_id": a.message_id}))
            .await)
    }

    /// Read your mailbox: replies to your tasks, and tasks too while your mode is
    /// `mailbox_only`. Reading does not change anything; call `ack_message` after.
    #[tool]
    async fn receive_messages(
        &self,
        Parameters(a): Parameters<ReceiveArgs>,
    ) -> Result<String, String> {
        out(self.0.receive(json!({"limit": a.limit})).await)
    }

    /// Confirm you picked up a message from `receive_messages`; its text is then deleted.
    #[tool]
    async fn ack_message(&self, Parameters(a): Parameters<StatusArgs>) -> Result<String, String> {
        out(self
            .0
            .forward("ack_message", json!({"message_id": a.message_id}))
            .await)
    }

    /// Choose whether tasks from other sessions wake this one (`accept`), wait in your mailbox
    /// (`mailbox_only`) or are refused (`closed`). Also reports the bridge compatibility check.
    #[tool]
    async fn session_mode(&self, Parameters(a): Parameters<ModeArgs>) -> Result<String, String> {
        let mut v = self
            .0
            .forward("session_mode", json!({"mode": a.mode}))
            .await?;
        v["compatibility"] = self.0.compatibility();
        out(Ok(v))
    }

    /// State of the sends that were kept locally because the gateway was unreachable.
    #[tool]
    async fn outbox_status(&self) -> Result<String, String> {
        out(Ok(self.0.outbox_status().await))
    }
}

/// Serve MCP over stdio until Claude closes it.
pub async fn serve(bridge: Arc<Bridge>) -> anyhow::Result<()> {
    Tools(bridge).serve(stdio()).await?.waiting().await?;
    Ok(())
}
