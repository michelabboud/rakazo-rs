//! TS source: ~/projects/rakazo/packages/adapters/src/secrets/secret-cleanup.ts
//! (`retrySecretCleanup` / `deleteUnreferencedSecret`: delete a store entry
//! only when no record holds its ref; a held ref finishes the job without
//! deleting; `STORE_WRITE_MS` 30 s + `SAVE_MARGIN_MS` 5 min = the 5.5 min
//! orphan guard before a write-ahead backup may delete)
//! TS source: ~/projects/rakazo/packages/adapters/src/approvals/approval-expiry.ts
//! (`expireApprovalCard`: only a still-`waiting_input` run with an
//! unanswered card is answered deny-expired, then `wakeRun` re-queues it)
//! TS source: ~/projects/rakazo/packages/adapters/src/runs/wakeups/job-give-up.ts
//! (`createDeadJobPruner`: exhausted, unlocked, untouched for
//! `DEAD_JOB_RETENTION_DAYS` = 7, excluding `routine.retry` notice rows,
//! batched 1,000 x 50)
//! TS source: ~/packages/adapter-kit/src/background-jobs.ts
//! (`approvalExpireJob` replace key `approval.expire:<effectId>`; the
//! `secret.cleanup` payload kinds)
//!
//! Non-run background handlers over in-memory stores (the Postgres twins
//! land with the durable stores). All three are no-op-safe: unknown ids,
//! already-settled records, and empty stores ack without error, matching
//! the TS handlers' early returns. `jobs.prune` is the in-memory twin of
//! the reconciler's dead-job pruner (a loop in TS, a queued handler here
//! so the dispatch loop can drive it); its name is worker-local.

use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex};

use chrono::{DateTime, Utc};
use rakazo_contracts::ids::RunStatus;
use rakazo_core::approvals::UNATTENDED_APPROVAL_EXPIRE_AFTER_MS;
use rakazo_db::Job;
use serde::{Deserialize, Serialize};

use crate::dispatch::{HandlerOutcome, JobHandler, err_string};
use crate::health::now_ms;
use crate::queue::WorkerQueue;
use crate::run_store::RunStore;

// ---------------------------------------------------------------- secret

/// Graphile task identifier (unchanged wire name).
pub const SECRET_CLEANUP_TASK: &str = "secret.cleanup";
/// TS `STORE_WRITE_MS` (30 s): how long a store write may take.
pub const SECRET_STORE_WRITE_MS: i64 = 30_000;
/// TS `SAVE_MARGIN_MS` (5 min): a written entry's backup runs this long
/// after the write's own deadline, so a save still in flight (provider
/// call + transaction) has landed before anything may delete the entry.
pub const SECRET_SAVE_MARGIN_MS: i64 = 5 * 60_000;
/// The 5.5-minute orphan guard: `STORE_WRITE_MS + SAVE_MARGIN_MS`.
pub const SECRET_CLEANUP_ORPHAN_GUARD_MS: i64 = SECRET_STORE_WRITE_MS + SECRET_SAVE_MARGIN_MS;

/// TS `secret.cleanup` kind enum (`background-jobs.ts` payload schema).
pub const SECRET_CLEANUP_KINDS: [&str; 10] = [
    "secret_row",
    "secret_tables",
    "messaging_installation",
    "deployment_computer_provider",
    "deployment_model",
    "purchase_request",
    "purchase_card",
    "purchase_token",
    "payment_wallet",
    "store_write",
];

/// `secret.cleanup` payload. `ref` is the store reference, never a value.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SecretCleanupPayload {
    pub kind: String,
    pub record_id: String,
    #[serde(rename = "ref")]
    pub ref_: String,
}

/// One remote-store entry as the cleanup handler sees it. `held` is the
/// in-memory twin of TS `secretIsHeld` (some record's column still
/// equals the ref); a held entry is never deleted.
#[derive(Clone, Debug, PartialEq)]
pub struct SecretEntry {
    pub kind: String,
    pub record_id: String,
    pub written_ms: i64,
    pub held: bool,
}

#[derive(Debug, Default)]
pub struct SecretStore {
    entries: Mutex<HashMap<String, SecretEntry>>,
}

impl SecretStore {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn put(&self, ref_: &str, entry: SecretEntry) {
        self.entries
            .lock()
            .expect("secret store lock poisoned")
            .insert(ref_.to_string(), entry);
    }

    pub fn get(&self, ref_: &str) -> Option<SecretEntry> {
        self.entries
            .lock()
            .expect("secret store lock poisoned")
            .get(ref_)
            .cloned()
    }

    pub fn mark_held(&self, ref_: &str, held: bool) {
        let mut entries = self.entries.lock().expect("secret store lock poisoned");
        if let Some(entry) = entries.get_mut(ref_) {
            entry.held = held;
        }
    }

    pub fn delete(&self, ref_: &str) -> bool {
        self.entries
            .lock()
            .expect("secret store lock poisoned")
            .remove(ref_)
            .is_some()
    }

    pub fn len(&self) -> usize {
        self.entries
            .lock()
            .expect("secret store lock poisoned")
            .len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

/// The `secret.cleanup` handler (`retrySecretCleanup`): delete the
/// entry unless a record holds it again; inside the 5.5-minute orphan
/// guard the job retries at the guard boundary instead of deleting a
/// possibly-still-saving reference. Missing entries ack as done.
pub fn secret_cleanup_handler(store: Arc<SecretStore>) -> JobHandler {
    Arc::new(move |_ctx, job| {
        let store = Arc::clone(&store);
        Box::pin(async move {
            let payload: SecretCleanupPayload = match serde_json::from_value(job.payload.clone()) {
                Ok(payload) => payload,
                Err(error) => {
                    tracing::warn!(%error, task = %job.name, "secret.cleanup malformed payload; dropping");
                    return Ok(HandlerOutcome::Ack);
                }
            };
            if !SECRET_CLEANUP_KINDS.contains(&payload.kind.as_str())
                || payload.record_id.trim().is_empty()
                || payload.ref_.trim().is_empty()
            {
                tracing::warn!(kind = %payload.kind, "secret.cleanup invalid payload; dropping");
                return Ok(HandlerOutcome::Ack);
            }
            let Some(entry) = store.get(&payload.ref_) else {
                // Already gone (direct attempt or an earlier delivery):
                // TS treats SecretNotFound as done.
                return Ok(HandlerOutcome::Ack);
            };
            if entry.held {
                tracing::debug!(
                    kind = %payload.kind,
                    "secret.cleanup ref held again by a record; keeping entry"
                );
                return Ok(HandlerOutcome::Ack);
            }
            let remaining = SECRET_CLEANUP_ORPHAN_GUARD_MS - (now_ms() - entry.written_ms);
            if remaining > 0 {
                let delay_secs = ((remaining + 999) / 1_000).max(1);
                tracing::debug!(
                    kind = %payload.kind,
                    retry_after_secs = delay_secs,
                    "secret.cleanup inside orphan guard; deferring"
                );
                return Ok(HandlerOutcome::Retry { delay_secs });
            }
            store.delete(&payload.ref_);
            Ok(HandlerOutcome::Ack)
        })
    })
}

// -------------------------------------------------------------- approval

/// Graphile task identifier (unchanged wire name).
pub const APPROVAL_EXPIRE_TASK: &str = "approval.expire";

/// `approval.expire` payload.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ApprovalExpirePayload {
    pub run_id: String,
    pub effect_id: String,
}

/// When an unattended approval card posted at `created_ms` expires
/// (TS `scheduleApprovalExpiry`: created + `UNATTENDED_APPROVAL_EXPIRE_AFTER_MS`).
pub fn approval_expire_available_at_ms(created_ms: i64) -> i64 {
    created_ms + UNATTENDED_APPROVAL_EXPIRE_AFTER_MS
}

/// TS `approvalExpireJob`.
pub fn approval_expire_job(run_id: &str, effect_id: &str, available_at_ms: i64) -> Job {
    let payload = ApprovalExpirePayload {
        run_id: run_id.to_string(),
        effect_id: effect_id.to_string(),
    };
    Job {
        name: APPROVAL_EXPIRE_TASK.to_string(),
        payload: serde_json::to_value(payload).expect("payload serializes"),
        queue_name: None,
        available_at: DateTime::<Utc>::from_timestamp_millis(available_at_ms),
        max_attempts: None,
        replace_key: Some(format!("approval.expire:{effect_id}")),
    }
}

/// One approval card as the expire handler sees it.
#[derive(Clone, Debug, PartialEq)]
pub struct ApprovalRecord {
    pub run_id: String,
    pub effect_id: String,
    pub created_ms: i64,
    pub answered: bool,
}

#[derive(Debug, Default)]
pub struct ApprovalStore {
    records: Mutex<HashMap<String, ApprovalRecord>>,
}

impl ApprovalStore {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn put(&self, record: ApprovalRecord) {
        let effect = record.effect_id.clone();
        self.records
            .lock()
            .expect("approval store lock poisoned")
            .insert(effect, record);
    }

    pub fn get(&self, effect_id: &str) -> Option<ApprovalRecord> {
        self.records
            .lock()
            .expect("approval store lock poisoned")
            .get(effect_id)
            .cloned()
    }

    /// Mark answered; reports whether this call settled it.
    pub fn mark_answered(&self, effect_id: &str) -> bool {
        let mut records = self.records.lock().expect("approval store lock poisoned");
        match records.get_mut(effect_id) {
            Some(record) if !record.answered => {
                record.answered = true;
                true
            }
            _ => false,
        }
    }

    pub fn set_answered(&self, effect_id: &str, answered: bool) {
        let mut records = self.records.lock().expect("approval store lock poisoned");
        if let Some(record) = records.get_mut(effect_id) {
            record.answered = answered;
        }
    }
}

/// The `approval.expire` handler (`expireApprovalCard`): a run still
/// `waiting_input` on this unanswered card is answered (deny-expired)
/// and re-woken with `run.continue`; anything else acks as a no-op.
pub fn approval_expire_handler(
    approvals: Arc<ApprovalStore>,
    runs: Arc<RunStore>,
    queue: Arc<WorkerQueue>,
) -> JobHandler {
    Arc::new(move |_ctx, job| {
        let approvals = Arc::clone(&approvals);
        let runs = Arc::clone(&runs);
        let queue = Arc::clone(&queue);
        Box::pin(async move {
            let payload: ApprovalExpirePayload = match serde_json::from_value(job.payload.clone()) {
                Ok(payload) => payload,
                Err(error) => {
                    tracing::warn!(%error, task = %job.name, "approval.expire malformed payload; dropping");
                    return Ok(HandlerOutcome::Ack);
                }
            };
            let Some(record) = approvals.get(&payload.effect_id) else {
                return Ok(HandlerOutcome::Ack);
            };
            if record.answered || record.run_id != payload.run_id {
                return Ok(HandlerOutcome::Ack);
            }
            if runs.status(&payload.run_id).await.map_err(err_string)? != Some(RunStatus::WaitingInput) {
                return Ok(HandlerOutcome::Ack);
            }
            if !approvals.mark_answered(&payload.effect_id) {
                return Ok(HandlerOutcome::Ack);
            }
            let job = Job {
                name: crate::dispatch::RUN_CONTINUE_TASK.to_string(),
                payload: serde_json::json!({"runId": payload.run_id}),
                queue_name: None,
                available_at: None,
                max_attempts: None,
                replace_key: Some(format!("run:{}", payload.run_id)),
            };
            // `wakeRun` twin. On enqueue failure un-answer so the
            // nacked retry can settle it again.
            if let Err(error) = queue.enqueue(&job).await {
                approvals.set_answered(&payload.effect_id, false);
                return Err(err_string(error));
            }
            Ok(HandlerOutcome::Ack)
        })
    })
}

/// The Postgres `approval.expire` handler (TOOL-5
/// step 7): ends the still-open card deny-expired in
/// the database and wakes the run; anything else acks
/// as a no-op. Registered over the in-memory twin on
/// the Postgres queue kind.
pub fn approval_expire_handler_pg(
    pool: sqlx::PgPool,
    ring: Option<Arc<rakazo_auth::content_rows::ContentKeyRing>>,
) -> JobHandler {
    Arc::new(move |_ctx, job| {
        let pool = pool.clone();
        let ring = ring.clone();
        Box::pin(async move {
            let payload: ApprovalExpirePayload = match serde_json::from_value(job.payload.clone())
            {
                Ok(payload) => payload,
                Err(error) => {
                    tracing::warn!(%error, task = %job.name, "approval.expire malformed payload; dropping");
                    return Ok(HandlerOutcome::Ack);
                }
            };
            let answered = rakazo_db::run_input::approval_answers::expire_approval_card(
                &pool,
                ring.as_ref(),
                &payload.run_id,
                &payload.effect_id,
            )
            .await
            .map_err(err_string)?;
            if answered {
                rakazo_db::chat_blocks::wake_run(&pool, &payload.run_id).await;
            }
            Ok(HandlerOutcome::Ack)
        })
    })
}

// -------------------------------------------------------------- job prune

/// Worker-local handler name for the dead-job pruner twin (TS drives
/// `createDeadJobPruner` from the reconciler loop, not a job).
pub const JOBS_PRUNE_TASK: &str = "jobs.prune";
/// TS `DEAD_JOB_RETENTION_DAYS`.
pub const DEAD_JOB_RETENTION_DAYS: i64 = 7;
/// TS `DEAD_JOB_PRUNE_BATCH`.
pub const DEAD_JOB_PRUNE_BATCH: usize = 1_000;
/// TS `DEAD_JOB_PRUNE_MAX_BATCHES`.
pub const DEAD_JOB_PRUNE_MAX_BATCHES: usize = 50;

/// The notice jobs the pruner must never delete (their reconciler owns
/// them): TS excludes `routine.retry` identifiers.
pub const PRUNE_EXEMPT_TASK: &str = "routine.retry";

/// One exhausted job row as the pruner sees it.
#[derive(Clone, Debug, PartialEq)]
pub struct DeadJobRecord {
    pub id: i64,
    pub name: String,
    pub attempts: i32,
    pub max_attempts: i32,
    pub locked: bool,
    /// Last touch (TS `updated_at` later-of with the enqueue time).
    pub updated_ms: i64,
    /// Earliest run time (TS `run_at`): a future-due row never prunes.
    pub available_ms: i64,
}

/// What one prune pass removed, by task type (TS `jobs.dead_pruned` log).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PruneReport {
    pub removed: usize,
    pub by_type: BTreeMap<String, usize>,
}

#[derive(Debug, Default)]
pub struct DeadJobStore {
    jobs: Mutex<Vec<DeadJobRecord>>,
}

impl DeadJobStore {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn put(&self, record: DeadJobRecord) {
        self.jobs
            .lock()
            .expect("dead job store lock poisoned")
            .push(record);
    }

    pub fn len(&self) -> usize {
        self.jobs
            .lock()
            .expect("dead job store lock poisoned")
            .len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Delete exhausted, unlocked rows untouched for `retention_days`
    /// (both timestamps older than the cutoff), exempting `routine.retry`,
    /// in TS batch shape. No-op on an empty store.
    pub fn prune(&self, now: i64, retention_days: i64) -> PruneReport {
        let cutoff = now - retention_days * 86_400_000;
        let mut report = PruneReport::default();
        let mut jobs = self.jobs.lock().expect("dead job store lock poisoned");
        for _batch in 0..DEAD_JOB_PRUNE_MAX_BATCHES {
            let mut doomed: Vec<i64> = Vec::new();
            for record in jobs.iter() {
                if doomed.len() >= DEAD_JOB_PRUNE_BATCH {
                    break;
                }
                if record.attempts >= record.max_attempts
                    && !record.locked
                    && record.updated_ms < cutoff
                    && record.available_ms < cutoff
                    && record.name != PRUNE_EXEMPT_TASK
                {
                    doomed.push(record.id);
                }
            }
            if doomed.is_empty() {
                break;
            }
            for record in jobs.iter() {
                if doomed.contains(&record.id) {
                    *report.by_type.entry(record.name.clone()).or_insert(0) += 1;
                }
            }
            let before = jobs.len();
            jobs.retain(|record| !doomed.contains(&record.id));
            let taken = before - jobs.len();
            report.removed += taken;
            if taken < DEAD_JOB_PRUNE_BATCH {
                break;
            }
        }
        report
    }
}

/// The `jobs.prune` handler: one prune pass at the TS default retention.
pub fn jobs_prune_handler(store: Arc<DeadJobStore>) -> JobHandler {
    Arc::new(move |_ctx, _job| {
        let store = Arc::clone(&store);
        Box::pin(async move {
            let now = now_ms();
            let report = store.prune(now, DEAD_JOB_RETENTION_DAYS);
            if report.removed > 0 {
                tracing::info!(removed = report.removed, "jobs.dead_pruned");
            }
            Ok(HandlerOutcome::Ack)
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dispatch::JobContext;
    use crate::run_store::RunRecord;
    use rakazo_adapters::AbortSignal;
    use rakazo_db::ClaimedJob;

    fn ctx() -> JobContext {
        JobContext {
            worker_id: "worker-a".to_string(),
            stopping: AbortSignal::new(),
            drain: AbortSignal::new(),
            queue: Arc::new(crate::queue::WorkerQueue::memory()),
        }
    }

    fn claimed(name: &str, payload: serde_json::Value) -> ClaimedJob {
        ClaimedJob {
            id: 1,
            name: name.to_string(),
            payload,
            queue_name: None,
            attempts: 1,
            max_attempts: 25,
            replace_key: None,
            locked_by: "worker-a".to_string(),
        }
    }

    fn cleanup_payload() -> serde_json::Value {
        serde_json::to_value(SecretCleanupPayload {
            kind: "store_write".to_string(),
            record_id: "rec-1".to_string(),
            ref_: "rkz1:entry-1".to_string(),
        })
        .unwrap()
    }

    #[tokio::test]
    async fn secret_cleanup_deletes_only_past_orphan_guard_when_unheld() {
        assert_eq!(SECRET_CLEANUP_ORPHAN_GUARD_MS, 330_000, "5.5 minutes");
        let store = Arc::new(SecretStore::new());
        let handler = secret_cleanup_handler(Arc::clone(&store));
        let now = now_ms();

        // Young entry: inside the guard, deferred not deleted.
        store.put(
            "rkz1:entry-1",
            SecretEntry {
                kind: "store_write".to_string(),
                record_id: "rec-1".to_string(),
                written_ms: now,
                held: false,
            },
        );
        let outcome = handler(ctx(), claimed(SECRET_CLEANUP_TASK, cleanup_payload()))
            .await
            .unwrap();
        assert!(
            matches!(outcome, HandlerOutcome::Retry { delay_secs } if (329..=330).contains(&delay_secs)),
            "{outcome:?}"
        );
        assert_eq!(store.len(), 1, "guard keeps the possibly-saving entry");

        // Held entry: never deleted, however old.
        store.mark_held("rkz1:entry-1", true);
        if let Some(mut e) = store.get("rkz1:entry-1") {
            e.written_ms = now - SECRET_CLEANUP_ORPHAN_GUARD_MS - 60_000;
            store.put("rkz1:entry-1", e);
        }
        let outcome = handler(ctx(), claimed(SECRET_CLEANUP_TASK, cleanup_payload()))
            .await
            .unwrap();
        assert_eq!(outcome, HandlerOutcome::Ack);
        assert_eq!(store.len(), 1, "held ref survives cleanup");

        // Released and past the guard: deleted.
        store.mark_held("rkz1:entry-1", false);
        let outcome = handler(ctx(), claimed(SECRET_CLEANUP_TASK, cleanup_payload()))
            .await
            .unwrap();
        assert_eq!(outcome, HandlerOutcome::Ack);
        assert!(store.is_empty(), "unreferenced entry past guard deleted");

        // Missing entry: no-op-safe ack.
        let outcome = handler(ctx(), claimed(SECRET_CLEANUP_TASK, cleanup_payload()))
            .await
            .unwrap();
        assert_eq!(outcome, HandlerOutcome::Ack);
    }

    #[tokio::test]
    async fn approval_expire_answers_waiting_run_and_rewakes_once() {
        let approvals = Arc::new(ApprovalStore::new());
        let runs = Arc::new(RunStore::new());
        let queue = Arc::new(WorkerQueue::memory());
        runs.create(RunRecord::new("run-1", "bot-1", "thread-1", "hi"))
            .await
            .unwrap();
        runs.transition("run-1", RunStatus::Leased).await.unwrap();
        runs.transition("run-1", RunStatus::Running).await.unwrap();
        runs.transition("run-1", RunStatus::WaitingInput)
            .await
            .unwrap();
        let created = now_ms();
        approvals.put(ApprovalRecord {
            run_id: "run-1".to_string(),
            effect_id: "eff-1".to_string(),
            created_ms: created,
            answered: false,
        });
        assert_eq!(
            approval_expire_available_at_ms(created),
            created + 30 * 60_000,
            "TS 30-minute unattended expiry"
        );

        let handler = approval_expire_handler(
            Arc::clone(&approvals),
            Arc::clone(&runs),
            Arc::clone(&queue),
        );
        let payload = serde_json::to_value(ApprovalExpirePayload {
            run_id: "run-1".to_string(),
            effect_id: "eff-1".to_string(),
        })
        .unwrap();
        let outcome = handler(ctx(), claimed(APPROVAL_EXPIRE_TASK, payload.clone()))
            .await
            .unwrap();
        assert_eq!(outcome, HandlerOutcome::Ack);
        assert!(
            approvals.get("eff-1").unwrap().answered,
            "expired card answered"
        );
        assert_eq!(queue.memory_len(), Some(1), "run re-woken once");

        // Second delivery: already answered, no double wake.
        let outcome = handler(ctx(), claimed(APPROVAL_EXPIRE_TASK, payload))
            .await
            .unwrap();
        assert_eq!(outcome, HandlerOutcome::Ack);
        assert_eq!(queue.memory_len(), Some(1));
    }

    #[tokio::test]
    async fn approval_expire_noops_when_run_not_waiting() {
        let approvals = Arc::new(ApprovalStore::new());
        let runs = Arc::new(RunStore::new());
        let queue = Arc::new(WorkerQueue::memory());
        runs.create(RunRecord::new("run-1", "bot-1", "thread-1", "hi"))
            .await
            .unwrap(); // queued
        approvals.put(ApprovalRecord {
            run_id: "run-1".to_string(),
            effect_id: "eff-1".to_string(),
            created_ms: now_ms(),
            answered: false,
        });
        let handler = approval_expire_handler(
            Arc::clone(&approvals),
            Arc::clone(&runs),
            Arc::clone(&queue),
        );
        let payload = serde_json::json!({"runId": "run-1", "effectId": "eff-1"});
        let outcome = handler(ctx(), claimed(APPROVAL_EXPIRE_TASK, payload))
            .await
            .unwrap();
        assert_eq!(outcome, HandlerOutcome::Ack);
        assert!(!approvals.get("eff-1").unwrap().answered);
        assert_eq!(queue.memory_len(), Some(0));
    }

    #[tokio::test]
    async fn dead_job_prune_obeys_ts_retention_and_exemptions() {
        let now = 1_767_225_600_000;
        let old = now - (DEAD_JOB_RETENTION_DAYS + 1) * 86_400_000;
        let store = DeadJobStore::new();
        let dead = |id: i64, name: &str, updated: i64, locked: bool, attempts: i32| DeadJobRecord {
            id,
            name: name.to_string(),
            attempts,
            max_attempts: 25,
            locked,
            updated_ms: updated,
            available_ms: updated,
        };
        store.put(dead(1, "run.continue", old, false, 25)); // prunes
        store.put(dead(2, "routine.retry", old, false, 25)); // exempt notice
        store.put(dead(3, "run.continue", now, false, 25)); // too young
        store.put(dead(4, "run.continue", old, true, 25)); // locked
        store.put(dead(5, "run.continue", old, false, 3)); // not exhausted

        let report = store.prune(now, DEAD_JOB_RETENTION_DAYS);
        assert_eq!(report.removed, 1);
        assert_eq!(report.by_type.get("run.continue"), Some(&1));
        assert_eq!(store.len(), 4);

        // Empty store: no-op-safe.
        let empty = DeadJobStore::new();
        assert_eq!(empty.prune(now, DEAD_JOB_RETENTION_DAYS).removed, 0);
        let handler = jobs_prune_handler(Arc::new(DeadJobStore::new()));
        let outcome = handler(ctx(), claimed(JOBS_PRUNE_TASK, serde_json::json!({})))
            .await
            .unwrap();
        assert_eq!(outcome, HandlerOutcome::Ack);
    }
}
