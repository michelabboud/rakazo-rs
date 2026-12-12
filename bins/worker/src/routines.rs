//! TS source: ~/projects/rakazo/packages/adapters/src/runs/wakeups/background-job-handlers.ts
//! (`routine.wakeup` handler -> `executor.wakeRoutine`)
//! TS source: ~/projects/rakazo/packages/adapters/src/runs/assembly/run-routines.ts
//! (`wakeRoutine`: exact `nextRunAt === scheduledFor` gate, `deferFutureRoutine`
//! 1 s tolerance, ends-at handling, fenced claim `updateMany` advancing
//! `nextRunAt` + `lastRunAt`, then `wakeRun` = `run.continue` enqueue and the
//! next `routine.wakeup` enqueue)
//! TS source: ~/projects/rakazo/packages/adapter-kit/src/background-jobs.ts
//! (`routineWakeupJob`: payload `{routineId, scheduledFor}`, availableAt =
//! scheduledFor, replaceKey `routine:<id>`)
//! Sister template: hermes-agent-rs `crates/hermes-cron/src/store.rs`
//! (`claim_job_for_fire` CAS semantics: runnable + due + no live claim wins,
//! claim token fences settlement, lease expiry reclaims) adapted to this
//! in-memory store; the schedule math itself is the exact core port
//! (`next_routine_run_date_across`, crates/core routines::schedule).
//!
//! Tick model: [`tick_routines`] claims every due routine once (fenced by
//! claim token + the advanced `nextRunAt`), creates its run, enqueues
//! `run.continue`, enqueues the next wakeup, and settles the claim. On the
//! Postgres queue kind [`tick_routines_pg`] instead claims due rows from
//! the shared `routines` table via `RoutineRepository::claim_due` (H7
//! slice 2: one transaction fences, advances, and creates the occurrence). The
//! `routine.wakeup` handler is the TS job-shaped twin of the same wake:
//! a stale `scheduledFor` (no longer the routine's `nextRunAt`) is acked
//! as a no-op, so a duplicated wakeup can never fire the same occurrence
//! twice. Watch/webhook/git/email triggers are out of scope here (TS
//! `tickRoutineWatch` and the inbound sinks); cron routines only.

use std::collections::HashMap;
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicU64, Ordering},
};

use chrono::{DateTime, SecondsFormat, Utc};
use rakazo_core::routines::next_routine_run_date_across;
use rakazo_db::Job;
use serde::{Deserialize, Serialize};

use crate::dispatch::{HandlerOutcome, JobHandler, enqueue_run, err_string};
use crate::health::now_ms;
use crate::queue::WorkerQueue;
use crate::run_store::{RunRecord, RunStore};

/// Graphile task identifier for routine wakes (unchanged wire name).
pub const ROUTINE_WAKEUP_TASK: &str = "routine.wakeup";
/// Hermès fire-claim lease (`DEFAULT_CLAIM_TTL_SECONDS` = 300): a live
/// claim blocks re-claim until it expires or settles.
pub const ROUTINE_CLAIM_TTL_MS: i64 = 300_000;
/// TS `deferFutureRoutine` tolerance: a wakeup more than 1 s early is
/// re-enqueued at its scheduled time instead of firing now.
pub const ROUTINE_DEFER_TOLERANCE_MS: i64 = 1_000;

/// `routine.wakeup` payload (TS `BackgroundJobPayloads["routine.wakeup"]`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RoutineWakeupPayload {
    pub routine_id: String,
    pub scheduled_for: String,
}

/// TS `routineWakeupJob` + `routineJobKey`.
pub fn routine_wakeup_job(routine_id: &str, scheduled_for_ms: i64) -> Job {
    let payload = RoutineWakeupPayload {
        routine_id: routine_id.to_string(),
        scheduled_for: format_iso_ms(scheduled_for_ms),
    };
    Job {
        name: ROUTINE_WAKEUP_TASK.to_string(),
        payload: serde_json::to_value(payload).expect("payload serializes"),
        queue_name: None,
        available_at: DateTime::<Utc>::from_timestamp_millis(scheduled_for_ms),
        max_attempts: None,
        replace_key: Some(format!("routine:{routine_id}")),
    }
}

pub fn format_iso_ms(ms: i64) -> String {
    match DateTime::<Utc>::from_timestamp_millis(ms) {
        Some(dt) => dt.to_rfc3339_opts(SecondsFormat::Millis, true),
        None => String::new(),
    }
}

pub fn parse_iso_ms(value: &str) -> Option<i64> {
    DateTime::parse_from_rfc3339(value)
        .ok()
        .map(|dt| dt.timestamp_millis())
}

/// One cron routine as the tick/handler sees it (the schedule fields of
/// the contracts `Routine`; watch/webhook triggers land with their sinks).
#[derive(Clone, Debug, PartialEq)]
pub struct RoutineRecord {
    pub routine_id: String,
    pub bot_id: String,
    pub thread_id: String,
    pub prompt: String,
    pub crons: Vec<String>,
    pub timezone: String,
    pub active: bool,
    pub next_run_at_ms: Option<i64>,
    pub ends_at_ms: Option<i64>,
    pub last_run_at_ms: Option<i64>,
    pub active_run_id: Option<String>,
    pub model_provider: Option<String>,
    pub model_id: Option<String>,
}

impl RoutineRecord {
    pub fn new(
        routine_id: impl Into<String>,
        bot_id: impl Into<String>,
        thread_id: impl Into<String>,
        prompt: impl Into<String>,
        crons: Vec<String>,
        next_run_at_ms: i64,
    ) -> Self {
        Self {
            routine_id: routine_id.into(),
            bot_id: bot_id.into(),
            thread_id: thread_id.into(),
            prompt: prompt.into(),
            crons,
            timezone: "UTC".to_string(),
            active: true,
            next_run_at_ms: Some(next_run_at_ms),
            ends_at_ms: None,
            last_run_at_ms: None,
            active_run_id: None,
            model_provider: None,
            model_id: None,
        }
    }
}

/// A won claim: the occurrence fired, its schedule already advanced,
/// and the token fencing settlement (hermes `ClaimedJob` shape).
#[derive(Clone, Debug, PartialEq)]
pub struct ClaimedRoutine {
    pub routine_id: String,
    pub bot_id: String,
    pub thread_id: String,
    pub prompt: String,
    pub model_provider: Option<String>,
    pub model_id: Option<String>,
    /// The slot this fire covers (the stored `nextRunAt` at claim).
    pub scheduled_for_ms: i64,
    /// Occurrence after this one; `None` ends the routine (one-shot spent).
    pub next_run_at_ms: Option<i64>,
    pub claim_token: String,
}

#[derive(Debug)]
struct Entry {
    record: RoutineRecord,
    claim_token: Option<String>,
    claim_expires_ms: i64,
}

/// In-memory routine store with hermes-cron claim semantics.
#[derive(Debug, Default)]
pub struct RoutineStore {
    entries: Mutex<HashMap<String, Entry>>,
    counter: AtomicU64,
}

impl RoutineStore {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn create(&self, record: RoutineRecord) {
        let id = record.routine_id.clone();
        self.entries
            .lock()
            .expect("routine store lock poisoned")
            .insert(
                id,
                Entry {
                    record,
                    claim_token: None,
                    claim_expires_ms: 0,
                },
            );
    }

    pub fn get(&self, routine_id: &str) -> Option<RoutineRecord> {
        self.entries
            .lock()
            .expect("routine store lock poisoned")
            .get(routine_id)
            .map(|e| e.record.clone())
    }

    pub fn len(&self) -> usize {
        self.entries
            .lock()
            .expect("routine store lock poisoned")
            .len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Deactivate without firing (TS `endRoutinePastItsEnd` when the
    /// occurrence is past `endsAt`): only while `nextRunAt` still names
    /// the slot the caller saw.
    pub fn deactivate_if(&self, routine_id: &str, scheduled_for_ms: i64) -> bool {
        let mut entries = self.entries.lock().expect("routine store lock poisoned");
        let Some(entry) = entries.get_mut(routine_id) else {
            return false;
        };
        if entry.record.next_run_at_ms != Some(scheduled_for_ms) {
            return false;
        }
        entry.record.active = false;
        entry.record.next_run_at_ms = None;
        entry.claim_token = None;
        true
    }

    /// Claim every due routine (hermes `claim_due`): active, `nextRunAt
    /// <= now`, and no live claim. Winning advances `nextRunAt` to the
    /// occurrence after the claimed slot (core schedule math, anchored
    /// at the slot), stamps `lastRunAt`, and deactivates when no future
    /// occurrence remains (one-shot spent, or `runBeforeEnd` capping at
    /// `endsAt`). A slot past `endsAt` deactivates without claiming.
    pub fn claim_due(&self, owner: &str, now: i64) -> Vec<ClaimedRoutine> {
        let mut entries = self.entries.lock().expect("routine store lock poisoned");
        let mut claimed = Vec::new();
        let mut ids: Vec<String> = entries.keys().cloned().collect();
        ids.sort();
        for id in ids {
            let entry = entries.get_mut(&id).expect("id listed above");
            if !entry.record.active {
                continue;
            }
            let Some(scheduled) = entry.record.next_run_at_ms else {
                continue;
            };
            if scheduled > now {
                continue;
            }
            if entry.claim_token.is_some() && entry.claim_expires_ms > now {
                continue;
            }
            if entry.record.ends_at_ms.is_some_and(|ends| scheduled > ends) {
                entry.record.active = false;
                entry.record.next_run_at_ms = None;
                entry.claim_token = None;
                continue;
            }
            let cron_refs: Vec<&str> = entry.record.crons.iter().map(String::as_str).collect();
            let mut next =
                next_routine_run_date_across(&cron_refs, scheduled, now, &entry.record.timezone);
            if next.is_some_and(|n| entry.record.ends_at_ms.is_some_and(|ends| n > ends)) {
                next = None;
            }
            let seq = self.counter.fetch_add(1, Ordering::SeqCst);
            let token = format!("{owner}:{now}:{seq}");
            entry.claim_token = Some(token.clone());
            entry.claim_expires_ms = now + ROUTINE_CLAIM_TTL_MS;
            entry.record.last_run_at_ms = Some(now);
            entry.record.next_run_at_ms = next;
            if next.is_none() {
                entry.record.active = false;
            }
            claimed.push(ClaimedRoutine {
                routine_id: entry.record.routine_id.clone(),
                bot_id: entry.record.bot_id.clone(),
                thread_id: entry.record.thread_id.clone(),
                prompt: entry.record.prompt.clone(),
                model_provider: entry.record.model_provider.clone(),
                model_id: entry.record.model_id.clone(),
                scheduled_for_ms: scheduled,
                next_run_at_ms: next,
                claim_token: token,
            });
        }
        claimed.sort_by_key(|c| (c.scheduled_for_ms, c.routine_id.clone()));
        claimed
    }

    /// Settle a claim under its token fence (hermes `finish_claim`):
    /// a stale token settles nothing.
    pub fn finish_claim(&self, routine_id: &str, token: &str) -> bool {
        let mut entries = self.entries.lock().expect("routine store lock poisoned");
        let Some(entry) = entries.get_mut(routine_id) else {
            return false;
        };
        if entry.claim_token.as_deref() != Some(token) {
            return false;
        }
        entry.claim_token = None;
        entry.claim_expires_ms = 0;
        true
    }

    pub fn set_active_run(&self, routine_id: &str, run_id: &str) {
        let mut entries = self.entries.lock().expect("routine store lock poisoned");
        if let Some(entry) = entries.get_mut(routine_id) {
            entry.record.active_run_id = Some(run_id.to_string());
        }
    }
}

/// Deterministic run id for one routine occurrence (the in-memory twin
/// of TS's timer nonce: one occurrence, one run, however often woken).
pub fn routine_run_id(routine_id: &str, scheduled_for_ms: i64) -> String {
    format!("run-routine-{routine_id}-{scheduled_for_ms}")
}

/// Fire one claimed occurrence: create (or coalesce onto) its run,
/// enqueue `run.continue`, enqueue the next wakeup, settle the claim.
/// Returns the run id.
pub async fn wake_claimed(
    queue: &WorkerQueue,
    run_store: &RunStore,
    routine_store: &RoutineStore,
    claimed: &ClaimedRoutine,
) -> Result<String, String> {
    let run_id = routine_run_id(&claimed.routine_id, claimed.scheduled_for_ms);
    if run_store.get(&run_id).await.map_err(err_string)?.is_some() {
        // Coalesced duplicate wake for this slot: re-wake the same run
        // (TS `wakeRun(..., { keepExisting: true })`), never a second run.
        queue
            .enqueue(&Job {
                name: crate::dispatch::RUN_CONTINUE_TASK.to_string(),
                payload: serde_json::json!({"runId": run_id}),
                queue_name: None,
                available_at: None,
                max_attempts: None,
                replace_key: Some(format!("run:{run_id}")),
            })
            .await
            .map_err(err_string)?;
    } else {
        let mut record = RunRecord::new(
            run_id.clone(),
            claimed.bot_id.clone(),
            claimed.thread_id.clone(),
            claimed.prompt.clone(),
        );
        if let (Some(provider), Some(model)) = (&claimed.model_provider, &claimed.model_id) {
            record = record.with_model(provider.clone(), model.clone());
        }
        enqueue_run(queue, run_store, record)
            .await
            .map_err(err_string)?;
    }
    routine_store.set_active_run(&claimed.routine_id, &run_id);
    if let Some(next) = claimed.next_run_at_ms {
        queue
            .enqueue(&routine_wakeup_job(&claimed.routine_id, next))
            .await
            .map_err(err_string)?;
    }
    // Settle under the claim fence; a lost fence means another worker
    // owns settlement now (the enqueues above are keyed replace-by-key,
    // so its duplicate wake lands on the same rows).
    if !routine_store.finish_claim(&claimed.routine_id, &claimed.claim_token) {
        tracing::warn!(
            routine_id = %claimed.routine_id,
            "routine claim fence moved before settlement; duplicate wake coalesced by key"
        );
    }
    Ok(run_id)
}

/// One Postgres scheduler tick (H7 slice 2): the repository claims due
/// rows under `FOR UPDATE SKIP LOCKED` and commits each occurrence's
/// task+run with its schedule advance in one transaction; this tick only
/// enqueues the wakeups (`run.continue` keyed by run, `routine.wakeup`
/// for the successor). The enqueued `routine.wakeup` still lands on the
/// in-memory handler, which acks it as unknown — the PG scan, not the
/// wakeup job, is the durable driver here (the PG wakeup-handler twin is
/// deferred). Returns the run ids fired.
pub async fn tick_routines_pg(
    queue: &WorkerQueue,
    repo: &rakazo_db::RoutineRepository,
    now: i64,
    limit: i64,
) -> Vec<String> {
    let outcome = match repo.claim_due(now, limit).await {
        Ok(outcome) => outcome,
        Err(error) => {
            tracing::warn!(%error, "PG routine claim failed; retrying next tick");
            return Vec::new();
        }
    };
    if outcome.skipped_past_end > 0 || outcome.skipped_no_thread > 0 {
        tracing::warn!(
            skipped_past_end = outcome.skipped_past_end,
            skipped_no_thread = outcome.skipped_no_thread,
            "routine claim skipped rows without firing"
        );
    }
    let mut fired = Vec::new();
    for fire in &outcome.fires {
        let enqueued = queue
            .enqueue(&Job {
                name: crate::dispatch::RUN_CONTINUE_TASK.to_string(),
                payload: serde_json::json!({"runId": fire.run_id}),
                queue_name: None,
                available_at: None,
                max_attempts: None,
                replace_key: Some(format!("run:{}", fire.run_id)),
            })
            .await;
        if let Err(error) = enqueued {
            // The occurrence is committed; the run row stays queued and a
            // later manual wake or rescan of queued runs can still fire it.
            tracing::error!(
                routine_id = %fire.routine_id, run_id = %fire.run_id, %error,
                "run.continue enqueue failed after PG routine claim commit"
            );
            continue;
        }
        if let Some(next) = fire.next_run_at_ms
            && let Err(error) = queue.enqueue(&routine_wakeup_job(&fire.routine_id, next)).await
        {
            tracing::warn!(
                routine_id = %fire.routine_id, %error,
                "successor routine.wakeup enqueue failed; PG tick scan will still claim it"
            );
        }
        fired.push(fire.run_id.clone());
    }
    fired
}

/// One scheduler tick: claim all due routines and fire each once.
/// Returns the run ids fired. Per-routine failures are logged and do
/// not stop the rest of the tick (their claims expire for reclaim).
pub async fn tick_routines(
    queue: &WorkerQueue,
    run_store: &RunStore,
    routine_store: &RoutineStore,
    owner: &str,
    now: i64,
) -> Vec<String> {
    let claimed = routine_store.claim_due(owner, now);
    let mut fired = Vec::new();
    for claim in &claimed {
        match wake_claimed(queue, run_store, routine_store, claim).await {
            Ok(run_id) => fired.push(run_id),
            Err(error) => {
                tracing::warn!(
                    routine_id = %claim.routine_id,
                    %error,
                    "routine tick wake failed; claim lease will expire for reclaim"
                );
            }
        }
    }
    fired
}

/// The `routine.wakeup` job handler (TS `wakeRoutine` gates, adapted;
/// see module docs). Acknowledges stale/duplicate wakes as no-ops.
pub fn routine_wakeup_handler(
    queue: Arc<WorkerQueue>,
    run_store: Arc<RunStore>,
    routine_store: Arc<RoutineStore>,
) -> JobHandler {
    Arc::new(move |ctx, job| {
        let queue = Arc::clone(&queue);
        let run_store = Arc::clone(&run_store);
        let routine_store = Arc::clone(&routine_store);
        Box::pin(async move {
            let payload: RoutineWakeupPayload = match serde_json::from_value(job.payload.clone()) {
                Ok(payload) => payload,
                Err(error) => {
                    tracing::warn!(%error, task = %job.name, "routine.wakeup malformed payload; dropping");
                    return Ok(HandlerOutcome::Ack);
                }
            };
            let Some(scheduled) = parse_iso_ms(&payload.scheduled_for) else {
                tracing::warn!(routine_id = %payload.routine_id, "routine.wakeup unparsable scheduledFor; dropping");
                return Ok(HandlerOutcome::Ack);
            };
            let Some(record) = routine_store.get(&payload.routine_id) else {
                tracing::warn!(routine_id = %payload.routine_id, "routine.wakeup for unknown routine; dropping");
                return Ok(HandlerOutcome::Ack);
            };
            // TS: inactive routine, or this wakeup no longer names the
            // scheduled occurrence => nothing to do (already fired).
            if !record.active || record.next_run_at_ms != Some(scheduled) {
                tracing::debug!(
                    routine_id = %payload.routine_id,
                    "routine.wakeup stale or inactive; no-op"
                );
                return Ok(HandlerOutcome::Ack);
            }
            let now = now_ms();
            if scheduled > now + ROUTINE_DEFER_TOLERANCE_MS {
                // `deferFutureRoutine`: hand the job back at its time.
                queue
                    .enqueue(&routine_wakeup_job(&payload.routine_id, scheduled))
                    .await
                    .map_err(err_string)?;
                return Ok(HandlerOutcome::Ack);
            }
            if record.ends_at_ms.is_some_and(|ends| scheduled > ends) {
                routine_store.deactivate_if(&payload.routine_id, scheduled);
                return Ok(HandlerOutcome::Ack);
            }
            // Fenced claim: tick/another worker may own this slot already.
            let claimed = routine_store.claim_due(&ctx.worker_id, now);
            let Some(claim) = claimed
                .iter()
                .find(|c| c.routine_id == payload.routine_id && c.scheduled_for_ms == scheduled)
            else {
                tracing::debug!(
                    routine_id = %payload.routine_id,
                    "routine.wakeup slot already claimed; no-op"
                );
                return Ok(HandlerOutcome::Ack);
            };
            wake_claimed(&queue, &run_store, &routine_store, claim)
                .await
                .map_err(err_string)?;
            Ok(HandlerOutcome::Ack)
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use rakazo_contracts::ids::RunStatus;

    /// 2026-01-01T00:00:00Z.
    const T0: i64 = 1_767_225_600_000;

    fn routine(id: &str, next: i64) -> RoutineRecord {
        RoutineRecord::new(
            id,
            "bot-1",
            "thread-1",
            "morning brief",
            vec!["*/5 * * * *".to_string()],
            next,
        )
    }

    #[test]
    fn due_claim_fires_once_and_is_fenced() {
        let store = RoutineStore::new();
        store.create(routine("r-1", T0));
        store.create(routine("r-future", T0 + 3_600_000));

        let claimed = store.claim_due("worker-a", T0);
        assert_eq!(claimed.len(), 1, "only the due routine claims");
        let claim = &claimed[0];
        assert_eq!(claim.routine_id, "r-1");
        assert_eq!(claim.scheduled_for_ms, T0);
        assert_eq!(claim.next_run_at_ms, Some(T0 + 300_000), "*/5 next slot");
        assert_eq!(store.get("r-1").unwrap().next_run_at_ms, Some(T0 + 300_000));
        assert_eq!(store.get("r-1").unwrap().last_run_at_ms, Some(T0));

        // Not twice: same instant, same or other owner — the slot is
        // claimed and `nextRunAt` has already advanced.
        assert!(store.claim_due("worker-a", T0).is_empty());
        assert!(store.claim_due("worker-b", T0).is_empty());

        // Fence: a stale token settles nothing; the claim token does.
        assert!(!store.finish_claim("r-1", "worker-a:0:999"));
        assert!(store.finish_claim("r-1", &claim.claim_token));

        // The next slot claims at its time, once.
        let again = store.claim_due("worker-b", T0 + 300_000);
        assert_eq!(again.len(), 1);
        assert_eq!(again[0].scheduled_for_ms, T0 + 300_000);
        assert!(store.claim_due("worker-b", T0 + 300_000).is_empty());
    }

    #[test]
    fn one_shot_routine_deactivates_after_claim() {
        let store = RoutineStore::new();
        let mut record = routine("r-once", T0);
        record.crons = vec!["@once".to_string()];
        store.create(record);

        let claimed = store.claim_due("worker-a", T0);
        assert_eq!(claimed.len(), 1);
        assert_eq!(claimed[0].next_run_at_ms, None);
        let after = store.get("r-once").unwrap();
        assert!(!after.active, "spent one-shot deactivates");
        assert_eq!(after.next_run_at_ms, None);
    }

    #[tokio::test]
    async fn tick_enqueues_one_run_continue_per_due_routine() {
        let queue = Arc::new(WorkerQueue::memory());
        let run_store = Arc::new(RunStore::new());
        let routine_store = Arc::new(RoutineStore::new());
        routine_store.create(routine("r-1", T0));

        let fired = tick_routines(&queue, &run_store, &routine_store, "worker-a", T0).await;
        assert_eq!(fired, vec![routine_run_id("r-1", T0)]);
        let run_id = &fired[0];
        assert_eq!(
            run_store.status(run_id).await.unwrap(),
            Some(RunStatus::Queued)
        );
        assert_eq!(
            run_store.get(run_id).await.unwrap().unwrap().prompt,
            "morning brief"
        );
        assert_eq!(
            routine_store.get("r-1").unwrap().active_run_id.as_deref(),
            Some(run_id.as_str())
        );
        // run.continue (due now) + next routine.wakeup (future slot).
        assert_eq!(queue.memory_len(), Some(2));

        // A second tick at the same instant fires nothing new.
        let fired2 = tick_routines(&queue, &run_store, &routine_store, "worker-a", T0).await;
        assert!(fired2.is_empty());
        assert_eq!(run_store.len().await.unwrap(), 1);
    }

    #[tokio::test]
    async fn wakeup_handler_stale_slot_is_noop() {
        let queue = Arc::new(WorkerQueue::memory());
        let run_store = Arc::new(RunStore::new());
        let routine_store = Arc::new(RoutineStore::new());
        routine_store.create(routine("r-1", T0 + 3_600_000));
        let handler = routine_wakeup_handler(
            Arc::clone(&queue),
            Arc::clone(&run_store),
            Arc::clone(&routine_store),
        );

        let ctx = crate::dispatch::JobContext {
            worker_id: "worker-a".to_string(),
            stopping: rakazo_adapters::AbortSignal::new(),
            drain: rakazo_adapters::AbortSignal::new(),
            queue: Arc::clone(&queue),
        };
        let claimed_job = rakazo_db::ClaimedJob {
            id: 1,
            name: ROUTINE_WAKEUP_TASK.to_string(),
            payload: serde_json::to_value(RoutineWakeupPayload {
                routine_id: "r-1".to_string(),
                scheduled_for: format_iso_ms(T0),
            })
            .unwrap(),
            queue_name: None,
            attempts: 1,
            max_attempts: 25,
            replace_key: Some("routine:r-1".to_string()),
            locked_by: "worker-a".to_string(),
        };
        // scheduledFor (T0) != nextRunAt (T0+1h): stale wake, acked no-op.
        let outcome = handler(ctx, claimed_job).await.unwrap();
        assert_eq!(outcome, HandlerOutcome::Ack);
        assert!(
            run_store.is_empty().await.unwrap(),
            "stale wakeup fired no run"
        );
    }

    #[test]
    fn wakeup_job_shape_matches_ts_builder() {
        let job = routine_wakeup_job("r-1", T0);
        assert_eq!(job.name, "routine.wakeup");
        assert_eq!(job.payload["routineId"], "r-1");
        assert_eq!(job.payload["scheduledFor"], "2026-01-01T00:00:00.000Z");
        assert_eq!(job.replace_key.as_deref(), Some("routine:r-1"));
        assert_eq!(job.available_at.map(|dt| dt.timestamp_millis()), Some(T0));
        assert_eq!(
            parse_iso_ms(job.payload["scheduledFor"].as_str().unwrap()),
            Some(T0)
        );
    }
}
