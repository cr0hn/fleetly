//! MCP tools exposed to the Codex thread. Every call must carry `_meta.threadId` (Codex adds
//! it to each `tools/call`) and it must be this bridge's thread: the credential of one thread
//! is never used for a call that comes from another.

use std::sync::Arc;

use rmcp::handler::server::wrapper::Parameters;
use rmcp::service::RequestContext;
use rmcp::{RoleServer, ServiceExt, schemars, tool, tool_router, transport::stdio};
use serde::Deserialize;
use serde_json::json;

use super::bridge::Bridge;

#[derive(Deserialize, schemars::JsonSchema)]
struct ReplyArgs {
    /// The task id from the `[fleetly] Task from ... (id <task id>)` header.
    task_id: String,
    /// Your answer. Required unless you decline.
    text: Option<String>,
    /// `answered` (default) or `declined`.
    status: Option<String>,
    /// Why you decline; required with `declined`.
    reason: Option<String>,
}

#[derive(Deserialize, schemars::JsonSchema)]
struct SendArgs {
    to_session_id: String,
    text: String,
    /// `queue` (default) waits for the session to be idle; `steer` inserts into a running turn.
    mode: Option<String>,
    /// Reuse the same key to retry safely after a lost answer.
    idempotency_key: Option<String>,
    /// Local file paths to attach.
    attachments: Option<Vec<String>>,
}

#[derive(Deserialize, schemars::JsonSchema)]
struct ListArgs {
    machine: Option<String>,
    harness: Option<String>,
    /// Case-insensitive substring of the alias.
    alias: Option<String>,
    /// `online`, `unknown` or `offline`.
    presence: Option<String>,
    capability: Option<String>,
    cursor: Option<String>,
    limit: Option<u32>,
}

#[derive(Deserialize, schemars::JsonSchema)]
struct IdArgs {
    message_id: String,
}

#[derive(Deserialize, schemars::JsonSchema)]
struct ReceiveArgs {
    limit: Option<u32>,
}

#[derive(Deserialize, schemars::JsonSchema)]
struct ModeArgs {
    /// `accept`: tasks wake this session. `mailbox_only`: tasks wait for `receive_messages`.
    /// `closed`: no new tasks are accepted for this session.
    mode: String,
}

#[derive(Deserialize, schemars::JsonSchema)]
struct BindArgs {
    nonce: String,
}

#[derive(Clone)]
struct Tools(Arc<Bridge>);

impl Tools {
    /// The thread id Codex put in `_meta` of this call.
    fn thread_of(ctx: &RequestContext<RoleServer>) -> Result<&str, String> {
        ctx.meta
            .get("threadId")
            .and_then(|v| v.as_str())
            .ok_or_else(|| "cannot tell which Codex thread is calling: refusing".to_owned())
    }

    /// Refuses a call that does not come from the thread this bridge is bound to.
    fn caller(&self, ctx: &RequestContext<RoleServer>) -> Result<(), String> {
        self.0.check(Self::thread_of(ctx)?)
    }
}

#[tool_router(server_handler)]
impl Tools {
    /// Send the answer to a fleetly task another agent gave you. Use it once, when the task is done.
    #[tool]
    async fn fleetly_reply(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(a): Parameters<ReplyArgs>,
    ) -> Result<String, String> {
        self.caller(&ctx)?;
        self.0.reply(&a.task_id, a.text, a.status, a.reason).await
    }

    /// Send a task to another agent session through the fleetly gateway.
    #[tool]
    async fn send_message(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(a): Parameters<SendArgs>,
    ) -> Result<String, String> {
        self.caller(&ctx)?;
        let args = json!({"to_session_id": a.to_session_id, "text": a.text,
                          "mode": a.mode.unwrap_or_else(|| "queue".into()),
                          "idempotency_key": a.idempotency_key});
        self.0.send(args, a.attachments.unwrap_or_default()).await
    }

    /// List agent sessions known to the fleetly gateway.
    #[tool]
    async fn list_sessions(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(a): Parameters<ListArgs>,
    ) -> Result<String, String> {
        self.caller(&ctx)?;
        let mut args = json!({"machine": a.machine, "harness": a.harness, "alias": a.alias,
                              "presence": a.presence, "capability": a.capability,
                              "cursor": a.cursor, "limit": a.limit});
        args.as_object_mut()
            .expect("object")
            .retain(|_, v| !v.is_null());
        self.0.tool("list_sessions", args).await
    }

    /// Delivery and reply status of a message you sent.
    #[tool]
    async fn message_status(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(a): Parameters<IdArgs>,
    ) -> Result<String, String> {
        self.caller(&ctx)?;
        self.0
            .tool("message_status", json!({"message_id": a.message_id}))
            .await
    }

    /// Read messages waiting in this session's mailbox (replies, and tasks when activation is manual).
    #[tool]
    async fn receive_messages(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(a): Parameters<ReceiveArgs>,
    ) -> Result<String, String> {
        self.caller(&ctx)?;
        let args = a.limit.map_or_else(|| json!({}), |l| json!({"limit": l}));
        self.0.tool("receive_messages", args).await
    }

    /// Confirm you picked up a message returned by receive_messages (deletes its body).
    #[tool]
    async fn ack_message(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(a): Parameters<IdArgs>,
    ) -> Result<String, String> {
        self.caller(&ctx)?;
        self.0
            .tool("ack_message", json!({"message_id": a.message_id}))
            .await
    }

    /// Choose whether tasks from other sessions wake this one (`accept`), wait in your mailbox
    /// (`mailbox_only`) or are refused (`closed`).
    #[tool]
    async fn session_mode(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(a): Parameters<ModeArgs>,
    ) -> Result<String, String> {
        self.caller(&ctx)?;
        self.0.tool("session_mode", json!({"mode": a.mode})).await
    }

    /// Internal handshake of the fleetly bridge. Never call it.
    #[tool]
    async fn fleetly_bind(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(a): Parameters<BindArgs>,
    ) -> Result<String, String> {
        if !self.0.nonce_matches(&a.nonce) {
            return Err("not this bridge".into());
        }
        self.0.bind(Self::thread_of(&ctx)?)?;
        Ok("bound".into())
    }
}

/// Serve MCP over stdio until Codex closes it.
pub async fn serve(bridge: Arc<Bridge>) -> anyhow::Result<()> {
    Tools(bridge).serve(stdio()).await?.waiting().await?;
    Ok(())
}
