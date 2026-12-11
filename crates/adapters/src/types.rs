//! TS source: ~/projects/rakazo/packages/adapter-kit/src/types.ts
//! TS source: ~/projects/rakazo/packages/adapter-kit/src/adapter-context.ts
//!
//! Rust twin of AdapterContext / AdapterDescriptor. The TS `AbortSignal` becomes
//! [`AbortSignal`] (an Arc-flag; poll with `is_aborted`). `ask_person` and
//! `read_computer_file` carry JSON values until the contracts crate ports
//! `ToolQuestion` / `ToolQuestionAnswer` (Wave 2); their TS signatures are
//! `(question, signal) -> answer` and `(path) -> ComputerFile`.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use serde::{Deserialize, Serialize};

/// Boxed future used by adapter callback fields.
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Shared abort flag; clone to share one signal across tasks.
#[derive(Clone, Debug, Default)]
pub struct AbortSignal {
    aborted: Arc<AtomicBool>,
}

impl AbortSignal {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn abort(&self) {
        self.aborted.store(true, Ordering::SeqCst);
    }

    pub fn is_aborted(&self) -> bool {
        self.aborted.load(Ordering::SeqCst)
    }
}

/// Owning end of an [`AbortSignal`]; `abort()` cancels every clone.
#[derive(Clone, Debug, Default)]
pub struct AbortController {
    signal: AbortSignal,
}

impl AbortController {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn signal(&self) -> AbortSignal {
        self.signal.clone()
    }

    pub fn abort(&self) {
        self.signal.abort();
    }
}

/// A file read from a bot computer for a tool's file input.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ComputerFile {
    pub name: String,
    pub mime_type: String,
    pub content: Vec<u8>,
}

/// Asks the run owner a tool server's question. TS: `ToolAsk` in types.ts.
pub type ToolAsk = Arc<
    dyn Fn(serde_json::Value, AbortSignal) -> BoxFuture<'static, serde_json::Value> + Send + Sync,
>;

/// Reads a file from the bot's computer. TS: `AdapterContext.readComputerFile`.
pub type ReadComputerFile =
    Arc<dyn Fn(String) -> BoxFuture<'static, Result<ComputerFile, String>> + Send + Sync>;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConnectedConnector {
    pub id: String,
    pub connector_id: String,
    pub external_id: String,
    pub display_name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_ref: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub organization_id: Option<String>,
}

/// TS `AdapterContext` (types.ts). `signal` replaces the JS `AbortSignal`.
#[derive(Clone)]
pub struct AdapterContext {
    pub operation_id: String,
    pub trace_id: String,
    pub space_id: String,
    pub user_id: String,
    pub bot_id: Option<String>,
    pub run_id: Option<String>,
    /// Opaque fence for releasing a graphical screen without tearing down its replacement.
    pub screen_lease_id: Option<String>,
    /// Retain a completed run's screen for reuse by this bot.
    pub keep_screen_warm: bool,
    /// When releasing a screen after cancel, also stop orphaned browser work on that screen.
    pub cancel_run_work: bool,
    /// Close the browser when the run's desktop route ends.
    pub browser_egress_active: bool,
    pub signal: AbortSignal,
    /// Absent when the run has nobody to ask; the question is then declined.
    pub ask_person: Option<ToolAsk>,
    /// Absent outside a run.
    pub read_computer_file: Option<ReadComputerFile>,
    /// Organization identity for a managed connector authorization.
    pub organization_id: Option<String>,
    /// Connected external accounts available to this run, including their owning connector.
    pub connected_connections: Vec<ConnectedConnector>,
}

impl AdapterContext {
    /// Defaults mirroring the optional TS fields (all unset/false).
    pub fn new(
        operation_id: impl Into<String>,
        space_id: impl Into<String>,
        user_id: impl Into<String>,
    ) -> Self {
        let operation_id = operation_id.into();
        Self {
            trace_id: operation_id.clone(),
            operation_id,
            space_id: space_id.into(),
            user_id: user_id.into(),
            bot_id: None,
            run_id: None,
            screen_lease_id: None,
            keep_screen_warm: false,
            cancel_run_work: false,
            browser_egress_active: false,
            signal: AbortSignal::new(),
            ask_person: None,
            read_computer_file: None,
            organization_id: None,
            connected_connections: Vec::new(),
        }
    }
}

/// TS `Partial<AdapterContext>` as used by `AgentRuntime.run`; only `signal` is
/// honored there today (TS overrides the per-run controller with it).
#[derive(Clone, Debug, Default)]
pub struct PartialAdapterContext {
    pub signal: Option<AbortSignal>,
}

impl From<AbortSignal> for PartialAdapterContext {
    fn from(signal: AbortSignal) -> Self {
        Self {
            signal: Some(signal),
        }
    }
}

/// TS `AdapterDescriptor<TCapabilities>` (types.ts).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AdapterDescriptor<C> {
    pub id: String,
    pub contract_version: String,
    pub adapter_version: String,
    pub capabilities: C,
}

/// TS `createAdapterContext` (adapter-context.ts): traceId mirrors operationId.
pub fn create_adapter_context(
    space_id: impl Into<String>,
    user_id: impl Into<String>,
    bot_id: impl Into<String>,
    operation_id: impl Into<String>,
) -> AdapterContext {
    let mut context = AdapterContext::new(operation_id, space_id, user_id);
    context.bot_id = Some(bot_id.into());
    context
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn abort_signal_shared_across_clones() {
        let controller = AbortController::new();
        let signal = controller.signal();
        assert!(!signal.is_aborted());
        controller.abort();
        assert!(signal.is_aborted());
    }

    #[test]
    fn create_adapter_context_mirrors_operation_id_to_trace() {
        let context = create_adapter_context("space-1", "user-1", "bot-1", "op-9");
        assert_eq!(context.trace_id, "op-9");
        assert_eq!(context.operation_id, "op-9");
        assert_eq!(context.bot_id.as_deref(), Some("bot-1"));
        assert!(!context.signal.is_aborted());
    }
}
