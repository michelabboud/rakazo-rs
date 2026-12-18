//! Routine change watches in the worker (MEM-20): the registry of
//! watch kinds, the per-kind checks (`http` here; `files`,
//! `command`, `tool` are MEM-26's slots; `mcp` events read through
//! MEM-28's port), and the tick that claims due watch slots,
//! checks them outside any transaction, and writes the outcome
//! under the slot predicate.
//!
//! TS source: `packages/adapters/src/routines/routine-watch.ts`
//! (`checkRoutineWatch`, `tickRoutineWatch`) and
//! `routine-watch-errors.ts` (the error classes, here variants).

pub mod args;
pub mod computer;
pub mod http;
pub mod mcp;
pub mod tick;
pub mod tool;

use std::sync::Arc;

use async_trait::async_trait;
use serde_json::Value;
use rakazo_contracts::routines::{
    RoutineEventFilter, RoutineWatch, RoutineWatchKind, RoutineWatchState,
    StoredRoutineWatchState,
};
use rakazo_core::routines::watch::McpBatch;

pub use http::{HttpWatchKind, SafeHttpFetch, WatchHttpFetch};
pub use mcp::{McpEventsPort, McpPollError, McpWatchKind};
pub use tick::{WatchTickStats, tick_watches_pg};

/// How a check ended without a reading (TS `routine-watch-errors.ts`).
#[derive(Clone, Debug)]
pub enum WatchError {
    /// The routine pauses with this text (TS `RoutineWatchError`).
    Permanent(String),
    /// Try again shortly; `Some(text)` is recorded where the kind
    /// records retries (TS `RoutineWatchRetry`).
    Retry(Option<String>),
    /// An integration could not be read: the routine pauses only
    /// when its next check fails too (TS `RoutineWatchToolFailure`).
    ToolFailed(String),
    /// The vault key service is unreachable: defer without waking
    /// the computer (MEM-20 T5).
    KeysUnavailable,
    /// The stored MCP cursor state cannot be read (MEM-20 T8): pause
    /// with the strict state (no fingerprint, entries or MCP part).
    CorruptMcpState,
    /// Anything else: pauses with the fixed text, never the raw error.
    Other,
}

/// What one successful check decided.
#[derive(Clone, Debug)]
pub struct WatchOutcome {
    pub changed: bool,
    pub state: StoredRoutineWatchState,
    pub batch: Option<McpBatch>,
    pub delay_ms: u64,
}

/// The routine a check runs for.
#[derive(Clone, Debug)]
pub struct WatchTarget {
    pub id: String,
    pub space_id: String,
    pub user_id: String,
    pub bot_id: String,
    pub timezone: Option<String>,
    pub member_user_id: Option<String>,
    pub watch: RoutineWatch,
    /// The last state as the client view (cursor stripped).
    pub watch_state: Option<RoutineWatchState>,
    /// The stored state as saved, MCP cursor included.
    pub watch_state_json: Value,
    /// Its conditions for the watch trigger.
    pub event_filter: Option<RoutineEventFilter>,
}

/// One watch kind's check (MEM-26's files/command/tool slots fill
/// the same trait).
#[async_trait]
pub trait WatchKind: Send + Sync {
    async fn check(
        &self,
        target: &WatchTarget,
        now_iso: &str,
    ) -> Result<WatchOutcome, WatchError>;
}

/// The registered kinds. An unregistered kind pauses with the
/// unavailable text; MEM-26 and MEM-27 fill their slots here.
#[derive(Clone)]
pub struct WatchKinds {
    pub http: Option<Arc<dyn WatchKind>>,
    pub files: Option<Arc<dyn WatchKind>>,
    pub command: Option<Arc<dyn WatchKind>>,
    pub tool: Option<Arc<dyn WatchKind>>,
    pub mcp: Option<Arc<dyn WatchKind>>,
    pub restock: Option<Arc<dyn WatchKind>>,
    mcp_port: Option<Arc<dyn McpEventsPort>>,
}

impl WatchKinds {
    pub fn empty() -> Self {
        Self {
            http: None,
            files: None,
            command: None,
            tool: None,
            mcp: None,
            restock: None,
            mcp_port: None,
        }
    }

    /// The composition the app mounts: HTTP through the safe fetch,
    /// MCP events behind MEM-28's port (absent until it lands).
    pub fn mounted(
        http_fetch: Arc<dyn WatchHttpFetch>,
        mcp_port: Option<Arc<dyn McpEventsPort>>,
    ) -> Self {
        let mcp = McpWatchKind::new(mcp_port.clone());
        Self {
            http: Some(Arc::new(HttpWatchKind::new(http_fetch))),
            files: None,
            command: None,
            tool: None,
            mcp: Some(Arc::new(mcp)),
            restock: None,
            mcp_port,
        }
    }

    pub fn mcp_port(&self) -> Option<&Arc<dyn McpEventsPort>> {
        self.mcp_port.as_ref()
    }

    fn slot(&self, kind: RoutineWatchKind) -> &Option<Arc<dyn WatchKind>> {
        match kind {
            RoutineWatchKind::Http => &self.http,
            RoutineWatchKind::Files => &self.files,
            RoutineWatchKind::Command => &self.command,
            RoutineWatchKind::Tool => &self.tool,
            RoutineWatchKind::Mcp => &self.mcp,
            RoutineWatchKind::Restock => &self.restock,
        }
    }
}

/// Run the registered check for the target's kind (TS
/// `checkRoutineWatch`'s dispatch).
pub async fn check_watch(
    kinds: &WatchKinds,
    target: &WatchTarget,
    now_iso: &str,
) -> Result<WatchOutcome, WatchError> {
    match kinds.slot(target.watch.kind) {
        Some(kind) => kind.check(target, now_iso).await,
        None => Err(WatchError::Permanent(
            "This change trigger is not available on this server.".to_owned(),
        )),
    }
}
