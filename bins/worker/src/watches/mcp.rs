//! The `mcp` watch kind (MEM-20 M1–M3 state rules): the outcome
//! computation is the core's; polling an MCP events server is
//! MEM-28's client behind this port. TS source:
//! `routine-mcp-watch.ts` (`checkRoutineMcpWatch`). Without the
//! port the kind is unavailable, exactly as TS without a client.

use std::sync::Arc;

use async_trait::async_trait;

use rakazo_contracts::routines::{McpRoutineEvent, RoutineWatchMcpState};
use rakazo_core::routines::watch::{McpPoll, mcp_watch_outcome, parse_stored_watch_state};

use super::{WatchError, WatchKind, WatchOutcome, WatchTarget};

/// How a poll failed (TS `isMcpEventRetryable` / request errors).
#[derive(Clone, Debug)]
pub enum McpPollError {
    /// Worth another check soon, with this text recorded.
    Retryable(String),
    /// The routine pauses with this text.
    Request(String),
    /// Anything else (MEM-20 T8: the slot stays due, unwritten).
    Other,
}

/// MEM-28's events client, narrowed to what the tick needs.
#[async_trait]
pub trait McpEventsPort: Send + Sync {
    async fn poll(
        &self,
        target: &WatchTarget,
        event: &McpRoutineEvent,
        previous: Option<&RoutineWatchMcpState>,
    ) -> Result<McpPoll, McpPollError>;

    /// Whether the owner still authorizes this server after the
    /// check (read inside the firing transaction in TS; the port
    /// reads current state).
    async fn still_authorized(
        &self,
        target: &WatchTarget,
        server_id: &str,
        revision: i64,
    ) -> bool;
}

pub struct McpWatchKind {
    port: Option<Arc<dyn McpEventsPort>>,
}

impl McpWatchKind {
    pub fn new(port: Option<Arc<dyn McpEventsPort>>) -> Self {
        Self { port }
    }
}

#[async_trait]
impl WatchKind for McpWatchKind {
    async fn check(
        &self,
        target: &WatchTarget,
        now_iso: &str,
    ) -> Result<WatchOutcome, WatchError> {
        let (Some(port), Some(event)) = (&self.port, &target.watch.mcp_event) else {
            return Err(WatchError::Permanent(
                "MCP events are unavailable.".to_owned(),
            ));
        };
        // A stored cursor that cannot be read pauses strictly (T8).
        let previous = parse_stored_watch_state(&target.watch_state_json)
            .map_err(|_| WatchError::CorruptMcpState)?;
        let previous_mcp = previous.as_ref().and_then(|state| state.mcp.as_ref());
        let poll = port
            .poll(target, event, previous_mcp)
            .await
            .map_err(|error| match error {
                McpPollError::Retryable(text) => WatchError::Retry(Some(text)),
                McpPollError::Request(text) => WatchError::Permanent(text),
                McpPollError::Other => WatchError::Other,
            })?;
        let (changed, state, batch, delay_ms) = mcp_watch_outcome(
            poll,
            previous.as_ref(),
            now_iso,
            target.event_filter.as_ref(),
        );
        Ok(WatchOutcome {
            changed,
            state,
            batch: Some(batch),
            delay_ms,
        })
    }
}
