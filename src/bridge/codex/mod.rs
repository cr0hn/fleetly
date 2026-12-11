//! Codex bridge: talks to the shared app-server daemon that a plain `codex` TUI
//! attaches to, over `CODEX_HOME/app-server-control/app-server-control.sock`.
//!
//! Delivery is `turn/start` (idle) or `turn/steer` (busy) with no overrides, so the
//! thread keeps its own model, sandbox and approval policy and approvals go to the
//! TUI user exactly as if they had typed the message.

mod bridge;
mod mcp;
mod rpc;
mod session;
#[cfg(test)]
mod tests;

pub use bridge::{Bridge, Settings, run};
pub use rpc::{
    CodexError, Event, MAX_SOCKET_PATH, RpcClient, check_socket_path, control_socket,
    default_codex_home,
};
pub use session::{
    Activity, AliasTracker, CodexClient, CodexSession, DeliveryEvidence, DeliveryMode,
    DeliveryOutcome, ThreadInfo, TurnOutcome, TurnStatus,
};
