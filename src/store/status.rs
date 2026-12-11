//! Operator view of the server: who is connected and how much work is in flight.
//! Counts and labels only; no message content, ids or tokens ever leave this module.

use super::{Store, map_session};
use crate::domain::Result;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionStatus {
    pub alias: String,
    pub harness: String,
    pub machine: String,
    pub presence: String,
    pub activity: String,
    pub mode: String,
    pub capabilities: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StatusReport {
    /// Open (not closed) sessions.
    pub sessions: Vec<SessionStatus>,
    /// Tasks in flight by state: `pending`, `claimed`, `dispatching`, `unknown` (delivery
    /// unproven) or, once delivered, `unobserved`, `running`, `awaiting_approval`. A task past its
    /// deadline is no longer in flight, even while its row is kept for the retention period.
    pub tasks: BTreeMap<String, i64>,
}

impl Store {
    pub fn status(&self) -> Result<StatusReport> {
        self.write(|ctx| {
            let sessions = ctx
                .tx
                .prepare(&format!(
                    "SELECT {} FROM sessions WHERE closed_at IS NULL ORDER BY harness, machine, alias, id",
                    super::SESSION_COLS
                ))?
                .query_map([], map_session)?
                .collect::<std::result::Result<Vec<_>, _>>()?
                .into_iter()
                .map(|s| SessionStatus {
                    presence: s.presence(ctx.now).as_str().to_owned(),
                    activity: s.activity.as_str().to_owned(),
                    mode: s.mode.as_str().to_owned(),
                    capabilities: s.capabilities.iter().map(|c| c.as_str().to_owned()).collect(),
                    alias: s.alias,
                    harness: s.harness,
                    machine: s.machine,
                })
                .collect();
            let tasks = ctx
                .tx
                .prepare(
                    "SELECT CASE delivery_state WHEN 'delivered' THEN execution_state ELSE delivery_state END AS s, COUNT(*)
                     FROM messages
                     WHERE kind = 'task' AND delivery_state NOT IN ('expired', 'rejected')
                       AND execution_state NOT IN ('succeeded', 'failed', 'cancelled')
                       AND expires_at > ?1
                     GROUP BY s",
                )?
                .query_map([ctx.now], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)))?
                .collect::<std::result::Result<_, _>>()?;
            Ok(StatusReport { sessions, tasks })
        })
    }
}
