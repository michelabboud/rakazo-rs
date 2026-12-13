//! TS source: ~/projects/rakazo/packages/core/src/runs/run-state.ts (transition table, `nextFence`)
//! TS source: ~/projects/rakazo/packages/adapters/src/runs/wakeups/background-job-handlers.ts (`run.continue` handler)
//!
//! Run store behind the dispatch handler: the in-memory twin
//! ([`MemoryRunStore`]) for `WAKEUP_DRIVER=memory` / no-database boots,
//! and the Postgres twin ([`PgRunStore`], table `rakazo_runs`) the
//! binary selects when `DATABASE_URL` is set — mirroring the queue
//! selection in `queue.rs` (Postgres when configured, memory with a
//! warning otherwise). [`RunStore`] is the async facade both share:
//! each transition is validated against the exact core table
//! (`assert_transition`), the fence advances per move (`next_fence`),
//! and every runtime event the `run.continue` handler consumes is
//! recorded with its wire kind and JSON payload. The Postgres twin
//! keeps the whole record (status history + events) in `jsonb`
//! columns, so read-modify-write stays one row per run; the lease
//! queue (5-minute claim) is what fences concurrent workers, as in
//! the TS executor.

use std::collections::HashMap;
use std::sync::Mutex;

use rakazo_adapters::{AgentRuntimeEvent, ScriptedTurn};
use rakazo_contracts::ids::RunStatus;
use rakazo_core::runs::{IllegalRunTransition, assert_transition, next_fence};
use serde_json::Value;
use sqlx::PgPool;

pub use rakazo_db::public_tasks::CREATE_RUNS_TABLE_SQL;

/// One recorded runtime event (TS executor persists ProductEvents; here
/// the twin keeps the wire payload verbatim).
#[derive(Debug, Clone, PartialEq)]
pub struct RecordedRunEvent {
    pub seq: u64,
    pub kind: String,
    pub payload: Value,
}

/// One run as the dispatch loop sees it. `prompt`/`script` are the inputs
/// the scripted runtime replays; a live run loads them from its thread.
#[derive(Debug, Clone)]
pub struct RunRecord {
    pub run_id: String,
    pub bot_id: String,
    pub thread_id: String,
    pub prompt: String,
    /// Pinned model connection (`provider`, `id`) for the Pi runtime;
    /// absent = runtime default model resolution (scripted ignores it).
    pub model_provider: Option<String>,
    pub model_id: Option<String>,
    pub script: Option<Vec<ScriptedTurn>>,
    pub status: RunStatus,
    pub status_history: Vec<RunStatus>,
    pub fence: i64,
    pub events: Vec<RecordedRunEvent>,
    /// Turn checkpoint (TS `runs.checkpoint`): written on approval pause
    /// with the pending call + effect key; `None` until a pause persists one.
    pub checkpoint: Option<Value>,
}

impl RunRecord {
    pub fn new(
        run_id: impl Into<String>,
        bot_id: impl Into<String>,
        thread_id: impl Into<String>,
        prompt: impl Into<String>,
    ) -> Self {
        Self {
            run_id: run_id.into(),
            bot_id: bot_id.into(),
            thread_id: thread_id.into(),
            prompt: prompt.into(),
            model_provider: None,
            model_id: None,
            script: None,
            status: RunStatus::Queued,
            status_history: vec![RunStatus::Queued],
            fence: 0,
            events: Vec::new(),
            checkpoint: None,
        }
    }

    pub fn with_model(mut self, provider: impl Into<String>, model_id: impl Into<String>) -> Self {
        self.model_provider = Some(provider.into());
        self.model_id = Some(model_id.into());
        self
    }

    pub fn with_script(mut self, script: Vec<ScriptedTurn>) -> Self {
        self.script = Some(script);
        self
    }
}

#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    #[error("unknown run {0}")]
    UnknownRun(String),
    #[error(transparent)]
    Illegal(#[from] IllegalRunTransition),
    #[error("run store database error: {0}")]
    Db(String),
    #[error("run changed during transition")]
    ConcurrentTransition,
}

pub type StoreResult<T> = Result<T, StoreError>;

fn db_err(error: sqlx::Error) -> StoreError {
    match error {
        sqlx::Error::ColumnDecode { index, .. } | sqlx::Error::ColumnNotFound(index) => {
            StoreError::Db(format!("could not read run column {index}"))
        }
        sqlx::Error::Database(error) => {
            StoreError::Db(format!("PostgreSQL statement failed ({})", error.code().as_deref().unwrap_or("unknown")))
        }
        _ => StoreError::Db("PostgreSQL run storage failed".to_owned()),
    }
}

fn encode(value: &impl serde::Serialize) -> StoreResult<Value> {
    serde_json::to_value(value).map_err(|_| StoreError::Db("could not encode run data".to_owned()))
}

/// Wire kind of a runtime event, matching the TS `type` tag.
pub fn event_kind(event: &AgentRuntimeEvent) -> &'static str {
    match event {
        AgentRuntimeEvent::Text { .. } => "text",
        AgentRuntimeEvent::Thinking { .. } => "thinking",
        AgentRuntimeEvent::Turn => "turn",
        AgentRuntimeEvent::Steered { .. } => "steered",
        AgentRuntimeEvent::Progress { .. } => "progress",
        AgentRuntimeEvent::Tool { .. } => "tool",
        AgentRuntimeEvent::Ask { .. } => "ask",
        AgentRuntimeEvent::Takeover { .. } => "takeover",
        AgentRuntimeEvent::Usage { .. } => "usage",
        AgentRuntimeEvent::Checkpoint { .. } => "checkpoint",
        AgentRuntimeEvent::ApprovalPause { .. } => "approval_pause",
        AgentRuntimeEvent::Yielded { .. } => "yielded",
        AgentRuntimeEvent::Subagent { .. } => "subagent",
        AgentRuntimeEvent::Done { .. } => "done",
    }
}

/// `RunStatus` as its snake_case wire string (the `status` column).
pub fn status_str(status: RunStatus) -> &'static str {
    match status {
        RunStatus::Queued => "queued",
        RunStatus::Leased => "leased",
        RunStatus::Running => "running",
        RunStatus::WaitingInput => "waiting_input",
        RunStatus::WaitingTakeover => "waiting_takeover",
        RunStatus::Completed => "completed",
        RunStatus::Failed => "failed",
        RunStatus::Cancelled => "cancelled",
    }
}

pub fn status_parse(text: &str) -> StoreResult<RunStatus> {
    Ok(match text {
        "queued" => RunStatus::Queued,
        "leased" => RunStatus::Leased,
        "running" => RunStatus::Running,
        "waiting_input" => RunStatus::WaitingInput,
        "waiting_takeover" => RunStatus::WaitingTakeover,
        "completed" => RunStatus::Completed,
        "failed" => RunStatus::Failed,
        "cancelled" => RunStatus::Cancelled,
        _ => return Err(StoreError::Db("invalid stored run status".to_owned())),
    })
}

// ---------------------------------------------------------------------------
// In-memory twin.

#[derive(Debug, Default)]
pub struct MemoryRunStore {
    runs: Mutex<HashMap<String, RunRecord>>,
}

impl MemoryRunStore {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn create(&self, record: RunRecord) {
        let run_id = record.run_id.clone();
        self.runs
            .lock()
            .expect("run store lock poisoned")
            .insert(run_id, record);
    }

    pub fn get(&self, run_id: &str) -> Option<RunRecord> {
        self.runs
            .lock()
            .expect("run store lock poisoned")
            .get(run_id)
            .cloned()
    }

    pub fn status(&self, run_id: &str) -> Option<RunStatus> {
        self.runs
            .lock()
            .expect("run store lock poisoned")
            .get(run_id)
            .map(|r| r.status)
    }

    pub fn status_history(&self, run_id: &str) -> Option<Vec<RunStatus>> {
        self.runs
            .lock()
            .expect("run store lock poisoned")
            .get(run_id)
            .map(|r| r.status_history.clone())
    }

    pub fn events(&self, run_id: &str) -> Option<Vec<RecordedRunEvent>> {
        self.runs
            .lock()
            .expect("run store lock poisoned")
            .get(run_id)
            .map(|r| r.events.clone())
    }

    pub fn len(&self) -> usize {
        self.runs.lock().expect("run store lock poisoned").len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn transition(&self, run_id: &str, to: RunStatus) -> StoreResult<()> {
        let mut runs = self.runs.lock().expect("run store lock poisoned");
        let record = runs
            .get_mut(run_id)
            .ok_or_else(|| StoreError::UnknownRun(run_id.to_string()))?;
        assert_transition(record.status, to)?;
        record.status = to;
        record.status_history.push(to);
        record.fence = next_fence(record.fence);
        Ok(())
    }

    pub fn record_event(&self, run_id: &str, event: &AgentRuntimeEvent) -> StoreResult<()> {
        let payload = encode(event)?;
        self.record_raw(run_id, event_kind(event), payload)
    }

    pub fn record_error(&self, run_id: &str, message: &str) -> StoreResult<()> {
        self.record_raw(
            run_id,
            "error",
            serde_json::json!({"type": "error", "message": message}),
        )
    }

    fn record_raw(&self, run_id: &str, kind: &str, payload: Value) -> StoreResult<()> {
        let mut runs = self.runs.lock().expect("run store lock poisoned");
        let record = runs
            .get_mut(run_id)
            .ok_or_else(|| StoreError::UnknownRun(run_id.to_string()))?;
        let seq = record.events.len() as u64;
        record.events.push(RecordedRunEvent {
            seq,
            kind: kind.to_string(),
            payload,
        });
        Ok(())
    }

    // -- Fenced variants (`H4`): refuse once the row's fence has moved past
    // the caller's lease. False = lease lost; the caller must stop.

    pub fn transition_fenced(
        &self,
        run_id: &str,
        to: RunStatus,
        expected_fence: i64,
    ) -> StoreResult<bool> {
        let mut runs = self.runs.lock().expect("run store lock poisoned");
        let record = runs
            .get_mut(run_id)
            .ok_or_else(|| StoreError::UnknownRun(run_id.to_string()))?;
        if record.fence != expected_fence {
            return Ok(false);
        }
        assert_transition(record.status, to)?;
        record.status = to;
        record.status_history.push(to);
        record.fence = next_fence(record.fence);
        Ok(true)
    }

    /// Approval pause (H5-rest step 2): fenced move to `waiting_input`
    /// with the pending-call checkpoint written atomically, so a resumed
    /// turn replays from durable state, never from process memory.
    pub fn pause_for_approval_fenced(
        &self,
        run_id: &str,
        expected_fence: i64,
        checkpoint: Value,
    ) -> StoreResult<bool> {
        let mut runs = self.runs.lock().expect("run store lock poisoned");
        let record = runs
            .get_mut(run_id)
            .ok_or_else(|| StoreError::UnknownRun(run_id.to_string()))?;
        if record.fence != expected_fence {
            return Ok(false);
        }
        assert_transition(record.status, RunStatus::WaitingInput)?;
        record.status = RunStatus::WaitingInput;
        record.status_history.push(RunStatus::WaitingInput);
        record.checkpoint = Some(checkpoint);
        record.fence = next_fence(record.fence);
        Ok(true)
    }

    pub fn record_event_fenced(
        &self,
        run_id: &str,
        event: &AgentRuntimeEvent,
        expected_fence: i64,
    ) -> StoreResult<bool> {
        let payload = encode(event)?;
        self.record_raw_fenced(run_id, event_kind(event), payload, expected_fence)
    }

    pub fn record_error_fenced(
        &self,
        run_id: &str,
        message: &str,
        expected_fence: i64,
    ) -> StoreResult<bool> {
        self.record_raw_fenced(
            run_id,
            "error",
            serde_json::json!({"type": "error", "message": message}),
            expected_fence,
        )
    }

    fn record_raw_fenced(
        &self,
        run_id: &str,
        kind: &str,
        payload: Value,
        expected_fence: i64,
    ) -> StoreResult<bool> {
        let mut runs = self.runs.lock().expect("run store lock poisoned");
        let record = runs
            .get_mut(run_id)
            .ok_or_else(|| StoreError::UnknownRun(run_id.to_string()))?;
        if record.fence != expected_fence {
            return Ok(false);
        }
        let seq = record.events.len() as u64;
        record.events.push(RecordedRunEvent {
            seq,
            kind: kind.to_string(),
            payload,
        });
        Ok(true)
    }

    /// Heartbeat probe: true while the caller's fence is still current.
    pub fn touch_fenced(&self, run_id: &str, expected_fence: i64) -> StoreResult<bool> {
        let runs = self.runs.lock().expect("run store lock poisoned");
        Ok(runs.get(run_id).is_some_and(|r| r.fence == expected_fence))
    }

    /// Advance the fence for a reclaiming lease. The new fence is the
    /// attempt fence; None when `expected` is already stale.
    pub fn bump_fence(&self, run_id: &str, expected_fence: i64) -> StoreResult<Option<i64>> {
        let mut runs = self.runs.lock().expect("run store lock poisoned");
        let record = runs
            .get_mut(run_id)
            .ok_or_else(|| StoreError::UnknownRun(run_id.to_string()))?;
        if record.fence != expected_fence {
            return Ok(None);
        }
        record.fence = next_fence(record.fence);
        Ok(Some(record.fence))
    }
}

mod pg;

pub(crate) use pg::decode_status_history;
pub use pg::{PgRunStore, ensure_run_schema};

// ---------------------------------------------------------------------------
// Async facade shared by dispatch/routines/cleanup.

/// The run store the handler talks to: in-memory by default, Postgres
/// (`rakazo_runs`) when the binary is configured with a database URL.
/// Shared behind one `Arc` (never cloned), as before.
#[derive(Debug)]
pub enum RunStore {
    Memory(MemoryRunStore),
    Pg(PgRunStore),
}

impl Default for RunStore {
    fn default() -> Self {
        Self::new()
    }
}

impl RunStore {
    pub fn new() -> Self {
        Self::Memory(MemoryRunStore::new())
    }

    pub fn pg(pool: PgPool) -> Self {
        Self::Pg(PgRunStore::new(pool))
    }

    pub fn is_pg(&self) -> bool {
        matches!(self, Self::Pg(_))
    }

    pub fn kind_id(&self) -> &'static str {
        match self {
            Self::Memory(_) => "memory",
            Self::Pg(_) => "postgres",
        }
    }

    pub async fn create(&self, record: RunRecord) -> StoreResult<()> {
        match self {
            Self::Memory(store) => {
                store.create(record);
                Ok(())
            }
            Self::Pg(store) => store.create(record).await,
        }
    }

    pub async fn get(&self, run_id: &str) -> StoreResult<Option<RunRecord>> {
        match self {
            Self::Memory(store) => Ok(store.get(run_id)),
            Self::Pg(store) => store.get(run_id).await,
        }
    }

    pub async fn status(&self, run_id: &str) -> StoreResult<Option<RunStatus>> {
        match self {
            Self::Memory(store) => Ok(store.status(run_id)),
            Self::Pg(store) => store.status(run_id).await,
        }
    }

    pub async fn status_history(&self, run_id: &str) -> StoreResult<Option<Vec<RunStatus>>> {
        match self {
            Self::Memory(store) => Ok(store.status_history(run_id)),
            Self::Pg(store) => Ok(store.get(run_id).await?.map(|r| r.status_history)),
        }
    }

    pub async fn events(&self, run_id: &str) -> StoreResult<Option<Vec<RecordedRunEvent>>> {
        match self {
            Self::Memory(store) => Ok(store.events(run_id)),
            Self::Pg(store) => Ok(store.get(run_id).await?.map(|r| r.events)),
        }
    }

    pub async fn len(&self) -> StoreResult<usize> {
        match self {
            Self::Memory(store) => Ok(store.len()),
            Self::Pg(store) => store.len().await,
        }
    }

    pub async fn is_empty(&self) -> StoreResult<bool> {
        Ok(self.len().await? == 0)
    }

    pub async fn transition(&self, run_id: &str, to: RunStatus) -> StoreResult<()> {
        match self {
            Self::Memory(store) => store.transition(run_id, to),
            Self::Pg(store) => store.transition(run_id, to).await,
        }
    }

    pub async fn record_event(&self, run_id: &str, event: &AgentRuntimeEvent) -> StoreResult<()> {
        match self {
            Self::Memory(store) => store.record_event(run_id, event),
            Self::Pg(store) => store.record_event(run_id, event).await,
        }
    }

    pub async fn record_error(&self, run_id: &str, message: &str) -> StoreResult<()> {
        match self {
            Self::Memory(store) => store.record_error(run_id, message),
            Self::Pg(store) => store.record_error(run_id, message).await,
        }
    }

    // -- Fenced variants (`H4`): false = the lease's fence is stale.

    pub async fn transition_fenced(
        &self,
        run_id: &str,
        to: RunStatus,
        expected_fence: i64,
    ) -> StoreResult<bool> {
        match self {
            Self::Memory(store) => store.transition_fenced(run_id, to, expected_fence),
            Self::Pg(store) => {
                store
                    .transition_fenced(run_id, to, expected_fence)
                    .await
            }
        }
    }

    /// Approval pause (H5-rest step 2): see the store twins.
    pub async fn pause_for_approval_fenced(
        &self,
        run_id: &str,
        expected_fence: i64,
        checkpoint: Value,
    ) -> StoreResult<bool> {
        match self {
            Self::Memory(store) => {
                store.pause_for_approval_fenced(run_id, expected_fence, checkpoint)
            }
            Self::Pg(store) => {
                store
                    .pause_for_approval_fenced(run_id, expected_fence, checkpoint)
                    .await
            }
        }
    }

    pub async fn record_event_fenced(
        &self,
        run_id: &str,
        event: &AgentRuntimeEvent,
        expected_fence: i64,
    ) -> StoreResult<bool> {
        match self {
            Self::Memory(store) => store.record_event_fenced(run_id, event, expected_fence),
            Self::Pg(store) => {
                store
                    .record_event_fenced(run_id, event, expected_fence)
                    .await
            }
        }
    }

    pub async fn record_error_fenced(
        &self,
        run_id: &str,
        message: &str,
        expected_fence: i64,
    ) -> StoreResult<bool> {
        match self {
            Self::Memory(store) => store.record_error_fenced(run_id, message, expected_fence),
            Self::Pg(store) => {
                store
                    .record_error_fenced(run_id, message, expected_fence)
                    .await
            }
        }
    }

    pub async fn touch_fenced(&self, run_id: &str, expected_fence: i64) -> StoreResult<bool> {
        match self {
            Self::Memory(store) => store.touch_fenced(run_id, expected_fence),
            Self::Pg(store) => store.touch_fenced(run_id, expected_fence).await,
        }
    }

    pub async fn bump_fence(
        &self,
        run_id: &str,
        expected_fence: i64,
    ) -> StoreResult<Option<i64>> {
        match self {
            Self::Memory(store) => store.bump_fence(run_id, expected_fence),
            Self::Pg(store) => store.bump_fence(run_id, expected_fence).await,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn seed(store: &RunStore) {
        store
            .create(RunRecord::new("run-1", "bot-1", "thread-1", "hello"))
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn lifecycle_transitions_and_fence_advance() {
        let store = RunStore::new();
        seed(&store).await;
        store.transition("run-1", RunStatus::Leased).await.unwrap();
        store.transition("run-1", RunStatus::Running).await.unwrap();
        store
            .transition("run-1", RunStatus::Completed)
            .await
            .unwrap();
        assert_eq!(
            store.status_history("run-1").await.unwrap().unwrap(),
            vec![
                RunStatus::Queued,
                RunStatus::Leased,
                RunStatus::Running,
                RunStatus::Completed
            ]
        );
        assert_eq!(store.get("run-1").await.unwrap().unwrap().fence, 3);
    }

    #[tokio::test]
    async fn fenced_writes_reject_a_stale_lease() {
        let store = RunStore::new();
        seed(&store).await;
        store.transition("run-1", RunStatus::Leased).await.unwrap();
        store.transition("run-1", RunStatus::Running).await.unwrap();
        let fence = store.get("run-1").await.unwrap().unwrap().fence;
        assert!(fence > 0);
        // The current lease may write and touch.
        let event = AgentRuntimeEvent::Text {
            text: "hi".into(),
        };
        assert!(
            store
                .record_event_fenced("run-1", &event, fence)
                .await
                .unwrap()
        );
        assert!(store.touch_fenced("run-1", fence).await.unwrap());
        // A reclaim bumps the fence (next_fence advances by one); the
        // superseded lease can no longer write anything.
        let new_fence = store.bump_fence("run-1", fence).await.unwrap().unwrap();
        assert_eq!(new_fence, fence + 1);
        assert!(
            !store
                .record_event_fenced("run-1", &event, fence)
                .await
                .unwrap()
        );
        assert!(!store.touch_fenced("run-1", fence).await.unwrap());
        assert!(
            !store
                .record_error_fenced("run-1", "late", fence)
                .await
                .unwrap()
        );
        assert!(
            !store
                .transition_fenced("run-1", RunStatus::Completed, fence)
                .await
                .unwrap()
        );
        assert_eq!(store.bump_fence("run-1", fence).await.unwrap(), None);
        let record = store.get("run-1").await.unwrap().unwrap();
        assert_eq!(record.events.len(), 1);
        assert_eq!(record.status, RunStatus::Running);
        // The new lease transitions with its fence.
        assert!(
            store
                .transition_fenced("run-1", RunStatus::Completed, new_fence)
                .await
                .unwrap()
        );
    }

    #[tokio::test]
    async fn illegal_transition_keeps_ts_message() {
        let store = RunStore::new();
        seed(&store).await;
        let err = store
            .transition("run-1", RunStatus::Running)
            .await
            .unwrap_err();
        assert_eq!(err.to_string(), "Illegal run transition queued -> running");
        assert_eq!(
            store.status("run-1").await.unwrap(),
            Some(RunStatus::Queued)
        );
    }

    #[tokio::test]
    async fn events_record_kind_and_wire_payload() {
        let store = RunStore::new();
        seed(&store).await;
        store
            .record_event("run-1", &AgentRuntimeEvent::text("hi"))
            .await
            .unwrap();
        store
            .record_event("run-1", &AgentRuntimeEvent::done(Some("hi".to_string())))
            .await
            .unwrap();
        let events = store.events("run-1").await.unwrap().unwrap();
        assert_eq!(events.len(), 2);
        assert_eq!(events[0].kind, "text");
        assert_eq!(events[0].seq, 0);
        assert_eq!(events[0].payload["text"], "hi");
        assert_eq!(events[1].kind, "done");
        assert_eq!(events[1].payload["type"], "done");
    }

    #[tokio::test]
    async fn unknown_run_errors() {
        let store = RunStore::new();
        assert!(matches!(
            store.transition("gone", RunStatus::Leased).await,
            Err(StoreError::UnknownRun(_))
        ));
        assert_eq!(store.status("gone").await.unwrap(), None);
    }

    #[test]
    fn status_str_roundtrips() {
        for status in [
            RunStatus::Queued,
            RunStatus::Leased,
            RunStatus::Running,
            RunStatus::WaitingInput,
            RunStatus::WaitingTakeover,
            RunStatus::Completed,
            RunStatus::Failed,
            RunStatus::Cancelled,
        ] {
            assert_eq!(status_parse(status_str(status)).unwrap(), status);
        }
        assert!(CREATE_RUNS_TABLE_SQL.contains("rakazo_runs"));
    }
}
