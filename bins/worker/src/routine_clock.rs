//! MEM-19: the Postgres routine clock's job side.
//! TS sources: `wakeRoutine`'s post-commit steps and
//! `deferFutureRoutine` in `run-routines.ts`, `routineWakeupJob`
//! and `routineJobKey` in `background-jobs.ts` (replace key
//! `routine:<id>`).
//!
//! The scan over `routines` is the clock (W1): the tick claims due
//! rows through [`rakazo_db::RoutineRepository::claim_due`]. A
//! `routine.wakeup` job only makes the claim run earlier for one
//! id: the handler checks nothing itself beyond parsing — the
//! repository claim re-checks `nextRunAt` against `scheduledFor`
//! in milliseconds — so a missing, late or doubled job changes
//! nothing.

use std::collections::HashSet;
use std::sync::{Arc, Mutex, OnceLock};

use rakazo_db::{ClaimOutcome, DueFire, RoutineRepository, SkippedOccurrence};

use crate::dispatch::{HandlerOutcome, JobHandler, err_string};
use crate::health::now_ms;
use crate::queue::WorkerQueue;
use crate::routines::{RoutineWakeupPayload, parse_iso_ms, routine_wakeup_job};

/// Schedule (or reschedule, by replace key) the wakeup job for one
/// occurrence (TS `routineWakeupJob` enqueue).
pub async fn schedule_wakeup(
    queue: &WorkerQueue,
    routine_id: &str,
    at_ms: i64,
) -> Result<(), String> {
    queue
        .enqueue(&routine_wakeup_job(routine_id, at_ms))
        .await
        .map_err(err_string)
}

/// Cancel the pending wakeup job for a routine (TS
/// `jobs.cancel(routineJobKey(routineId))`).
pub async fn cancel_wakeup(queue: &WorkerQueue, routine_id: &str) -> Result<bool, String> {
    queue
        .cancel(&format!("routine:{routine_id}"))
        .await
        .map_err(err_string)
}

/// P1 after a firing: thread signals of the coalescing
/// cancellations, the `routine.fired` event (not for a kept run),
/// then the next wakeup or its cancellation. The run job itself
/// committed inside the claim transaction. Every step is best
/// effort after the first: an event failure is logged and does
/// not stop the rest.
pub async fn after_fire(queue: &WorkerQueue, repo: &RoutineRepository, fire: &DueFire) {
    for (thread_id, seq) in &fire.cancelled_events {
        rakazo_db::chat_blocks::notify_thread(repo.pool(), thread_id, *seq).await;
    }
    if !fire.coalesced
        && let Err(error) = repo
            .append_routine_fired(
                &fire.space_id,
                &fire.thread_id,
                &fire.bot_id,
                &fire.run_id,
                &fire.routine_id,
                fire.scheduled_for_ms,
            )
            .await
    {
        tracing::warn!(
            %error,
            routine_id = %fire.routine_id,
            "routine.fired event append failed; run already queued"
        );
    }
    match fire.next_run_at_ms {
        Some(next) => {
            if let Err(error) = schedule_wakeup(queue, &fire.routine_id, next).await {
                tracing::warn!(
                    %error,
                    routine_id = %fire.routine_id,
                    "successor routine.wakeup enqueue failed; PG tick scan will still claim it"
                );
            }
        }
        None => {
            if let Err(error) = cancel_wakeup(queue, &fire.routine_id).await {
                tracing::warn!(
                    %error,
                    routine_id = %fire.routine_id,
                    "routine.wakeup cancel failed; stale wake is a no-op"
                );
            }
        }
    }
}

/// P1's skipped-occurrence step (C6): the successor wakeup when
/// one remains. The spent-routine delete for a last occurrence
/// already ran inside the claim.
pub async fn after_skip(queue: &WorkerQueue, skipped: &SkippedOccurrence) {
    if let Some(next) = skipped.next_run_at_ms
        && let Err(error) = schedule_wakeup(queue, &skipped.routine_id, next).await
    {
        tracing::warn!(
            %error,
            routine_id = %skipped.routine_id,
            "successor routine.wakeup enqueue failed; PG tick scan will still claim it"
        );
    }
}

fn watch_logged_once(routine_id: &str) -> bool {
    static SEEN: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();
    let seen = SEEN.get_or_init(|| Mutex::new(HashSet::new()));
    seen.lock()
        .map(|mut guard| guard.insert(routine_id.to_owned()))
        .unwrap_or(false)
}

/// The Postgres `routine.wakeup` handler: claim the named
/// occurrence through the same code the scan uses, then run the
/// P1 steps. Stale, doubled or future wakes are acknowledged —
/// a future slot is handed back at its time (`deferFutureRoutine`).
pub fn routine_wakeup_handler_pg(queue: Arc<WorkerQueue>, repo: RoutineRepository) -> JobHandler {
    Arc::new(move |_ctx, job| {
        let queue = Arc::clone(&queue);
        let repo = repo.clone();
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
            let outcome = match repo
                .claim_routine_by_id(&payload.routine_id, scheduled, now_ms())
                .await
            {
                Ok(outcome) => outcome,
                Err(error) => {
                    tracing::warn!(%error, routine_id = %payload.routine_id, "routine claim failed; retrying wakeup");
                    return Ok(HandlerOutcome::Retry { delay_secs: 5 });
                }
            };
            match outcome {
                ClaimOutcome::Fired(fire) => after_fire(&queue, &repo, &fire).await,
                ClaimOutcome::SkippedTick(skipped) | ClaimOutcome::SkippedOwner(skipped) => {
                    after_skip(&queue, &skipped).await;
                }
                ClaimOutcome::Future => {
                    if let Err(error) =
                        schedule_wakeup(&queue, &payload.routine_id, scheduled).await
                    {
                        tracing::warn!(%error, routine_id = %payload.routine_id, "deferred routine.wakeup enqueue failed");
                    }
                }
                ClaimOutcome::Watch => {
                    // W9: watches are driven by MEM-20's tick; this
                    // clock only keeps them from firing as plain runs.
                    if watch_logged_once(&payload.routine_id) {
                        tracing::info!(routine_id = %payload.routine_id, "watch routine reached the cron clock; left to the watch tick");
                    }
                }
                ClaimOutcome::ChatMoved => {
                    return Ok(HandlerOutcome::Retry { delay_secs: 5 });
                }
                ClaimOutcome::Paused
                | ClaimOutcome::Missed
                | ClaimOutcome::Ended(_)
                | ClaimOutcome::Archived
                | ClaimOutcome::NoThread => {}
            }
            Ok(HandlerOutcome::Ack)
        })
    })
}
