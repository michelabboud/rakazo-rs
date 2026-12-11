//! TS source: ~/projects/rakazo/packages/core/src/runs/run-state.ts (transition table, `nextFence`)
//! TS source: ~/projects/rakazo/packages/adapters/src/runs/wakeups/background-job-handlers.ts (`run.continue` handler)
//!
//! In-memory run store standing in for the durable `runs` rows the TS
//! executor loads and transitions. Each transition is validated against
//! the exact core table (`assert_transition`), the fence advances per
//! move (`next_fence`), and every runtime event the `run.continue`
//! handler consumes is recorded with its wire kind and JSON payload.
//! A Postgres-backed store over the exported schema replaces this in a
//! later wave; the handler only ever touches records through here.

use std::collections::HashMap;
use std::sync::Mutex;

use rakazo_adapters::{AgentRuntimeEvent, ScriptedTurn};
use rakazo_contracts::ids::RunStatus;
use rakazo_core::runs::{IllegalRunTransition, assert_transition, next_fence};
use serde_json::Value;

/// One recorded runtime event (TS executor persists ProductEvents; here
/// the in-memory twin keeps the wire payload verbatim).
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
}

pub type StoreResult<T> = Result<T, StoreError>;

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
        AgentRuntimeEvent::Yielded { .. } => "yielded",
        AgentRuntimeEvent::Subagent { .. } => "subagent",
        AgentRuntimeEvent::Done { .. } => "done",
    }
}

#[derive(Debug, Default)]
pub struct RunStore {
    runs: Mutex<HashMap<String, RunRecord>>,
}

impl RunStore {
    pub fn new() -> Self {
        Self::default()
    }

    /// Insert (or replace) a run record, as seeded by `enqueue_run`.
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

    /// Move a run, enforcing the exact core transition table and
    /// advancing the lease fence (TS `nextFence`).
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

    /// Append one runtime event with its serialized wire payload.
    pub fn record_event(&self, run_id: &str, event: &AgentRuntimeEvent) -> StoreResult<()> {
        let payload = serde_json::to_value(event).unwrap_or(Value::Null);
        self.record_raw(run_id, event_kind(event), payload)
    }

    /// Append a handler-level error record (kind `error`) beside events.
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
}

#[cfg(test)]
mod tests {
    use super::*;

    fn seed(store: &RunStore) {
        store.create(RunRecord::new("run-1", "bot-1", "thread-1", "hello"));
    }

    #[test]
    fn lifecycle_transitions_and_fence_advance() {
        let store = RunStore::new();
        seed(&store);
        store.transition("run-1", RunStatus::Leased).unwrap();
        store.transition("run-1", RunStatus::Running).unwrap();
        store.transition("run-1", RunStatus::Completed).unwrap();
        assert_eq!(
            store.status_history("run-1").unwrap(),
            vec![
                RunStatus::Queued,
                RunStatus::Leased,
                RunStatus::Running,
                RunStatus::Completed
            ]
        );
        assert_eq!(store.get("run-1").unwrap().fence, 3);
    }

    #[test]
    fn illegal_transition_keeps_ts_message() {
        let store = RunStore::new();
        seed(&store);
        let err = store.transition("run-1", RunStatus::Running).unwrap_err();
        assert_eq!(err.to_string(), "Illegal run transition queued -> running");
        assert_eq!(store.status("run-1"), Some(RunStatus::Queued));
    }

    #[test]
    fn events_record_kind_and_wire_payload() {
        let store = RunStore::new();
        seed(&store);
        store
            .record_event("run-1", &AgentRuntimeEvent::text("hi"))
            .unwrap();
        store
            .record_event("run-1", &AgentRuntimeEvent::done(Some("hi".to_string())))
            .unwrap();
        let events = store.events("run-1").unwrap();
        assert_eq!(events.len(), 2);
        assert_eq!(events[0].kind, "text");
        assert_eq!(events[0].seq, 0);
        assert_eq!(events[0].payload["text"], "hi");
        assert_eq!(events[1].kind, "done");
        assert_eq!(events[1].payload["type"], "done");
    }

    #[test]
    fn unknown_run_errors() {
        let store = RunStore::new();
        assert!(matches!(
            store.transition("gone", RunStatus::Leased),
            Err(StoreError::UnknownRun(_))
        ));
        assert_eq!(store.status("gone"), None);
    }
}
