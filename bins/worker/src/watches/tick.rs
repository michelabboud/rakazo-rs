//! One scheduled check of watch routines (MEM-20 T1–T12): claim
//! due slots under a per-routine advisory lock, run the check
//! outside any transaction, then write the outcome under the slot
//! predicate — reschedule, record a retry, pause with a bot
//! message, end past the end, or fire the run. TS source:
//! `tickRoutineWatch` in `routine-watch.ts`, the firing claim in
//! `run-routines.ts`, and `endWatchPastItsEnd` in `routine-end.ts`.

use std::sync::Arc;

use serde_json::{Value, json};

use rakazo_contracts::routines::{
    RoutineEventFilters, RoutineWatchKind, RoutineWatchOutcome, RoutineWatchState,
    StoredRoutineWatchState,
};
use rakazo_core::routines::schedule::is_one_shot_routine_crons;
use rakazo_core::routines::watch::{
    describe_routine_watch, parse_routine_watch, parse_routine_watch_state,
    parse_stored_watch_state, routine_mcp_event_note, routine_restock_note, routine_watch_note,
    utf16_slice,
};
use rakazo_db::{EndOutcome, FireOutcome, RoutineRepository, WatchDue};

use crate::queue::WorkerQueue;
use crate::routines::{format_iso_ms, routine_wakeup_job};

use super::{WatchError, WatchKinds, WatchOutcome, WatchTarget, check_watch};

/// `PRIVATE_CHAT_COMPUTER_OFF` (`packages/db/src/bots/member-threads.ts`).
pub const PRIVATE_CHAT_COMPUTER_OFF: &str = "This bot's computer is off in private chats.";

const RETRY_AFTER_MS: i64 = 60_000;
/// At most this many checks at once per worker (MEM-20 order):
/// a slow check must not hold back timer routines.
const MAX_CONCURRENT_CHECKS: usize = 8;

#[derive(Default, Clone, Copy, Debug, PartialEq, Eq)]
pub struct WatchTickStats {
    pub checked: usize,
    pub fired: usize,
    pub paused: usize,
    pub retried: usize,
    pub no_thread: usize,
    pub locked_out: usize,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum TickOutcome {
    Fired,
    Paused,
    Retried,
    Quiet,
    Skipped,
}

/// One Postgres watch tick: claim every due watch routine once
/// (advisory-locked per slot), check it, and settle the outcome.
pub async fn tick_watches_pg(
    repo: &RoutineRepository,
    queue: &WorkerQueue,
    kinds: &WatchKinds,
    now_ms: i64,
    limit: i64,
) -> WatchTickStats {
    let due = match repo.due_watches(now_ms, limit).await {
        Ok(due) => due,
        Err(error) => {
            tracing::warn!(error = %error, class = "watch_claim_storage", "PG watch claim failed; retrying next tick");
            return WatchTickStats::default();
        }
    };
    let semaphore = Arc::new(tokio::sync::Semaphore::new(MAX_CONCURRENT_CHECKS));
    let mut handles = Vec::new();
    let mut no_thread = 0usize;
    for watch_due in due {
        if watch_due.thread_id.is_none() {
            no_thread += 1;
            continue;
        }
        let repo = repo.clone();
        let queue = queue.clone();
        let kinds = kinds.clone();
        let permit = semaphore.clone().acquire_owned();
        handles.push(tokio::spawn(async move {
            let _permit = permit.await;
            process_one(&repo, &queue, &kinds, watch_due, now_ms).await
        }));
    }
    let mut stats = WatchTickStats {
        no_thread,
        ..WatchTickStats::default()
    };
    for handle in handles {
        match handle.await {
            Ok(TickOutcome::Fired) => {
                stats.checked += 1;
                stats.fired += 1;
            }
            Ok(TickOutcome::Paused) => {
                stats.checked += 1;
                stats.paused += 1;
            }
            Ok(TickOutcome::Retried) => {
                stats.checked += 1;
                stats.retried += 1;
            }
            Ok(TickOutcome::Quiet) => {
                stats.checked += 1;
            }
            Ok(TickOutcome::Skipped) => {
                stats.locked_out += 1;
            }
            Err(error) => {
                tracing::warn!(error = %error, class = "watch_check_task", "watch check task failed");
            }
        }
    }
    if stats.no_thread > 0 {
        tracing::warn!(
            skipped_no_thread = stats.no_thread,
            class = "watch_destination_unavailable",
            "leaving watch occurrences without an eligible conversation unclaimed"
        );
    }
    stats
}

async fn process_one(
    repo: &RoutineRepository,
    queue: &WorkerQueue,
    kinds: &WatchKinds,
    due: WatchDue,
    now_ms: i64,
) -> TickOutcome {
    let routine = &due.routine;
    let lock = match repo.try_lock_watch_slot(&routine.id).await {
        Ok(Some(lock)) => lock,
        Ok(None) => return TickOutcome::Skipped,
        Err(error) => {
            tracing::warn!(routine_id = %routine.id, error = %error, class = "watch_lock", "watch slot lock failed; leaving due");
            return TickOutcome::Skipped;
        }
    };
    let outcome = run_check(repo, queue, kinds, &due, now_ms).await;
    if let Err(error) = lock.unlock().await {
        tracing::warn!(routine_id = %routine.id, error = %error, class = "watch_unlock", "watch slot unlock failed");
    }
    outcome
}

async fn run_check(
    repo: &RoutineRepository,
    queue: &WorkerQueue,
    kinds: &WatchKinds,
    due: &WatchDue,
    now_ms: i64,
) -> TickOutcome {
    let routine = &due.routine;
    let thread_id = due.thread_id.clone().expect("tick filters threadless rows");
    let now_iso = format_iso_ms(now_ms);
    let previous = routine
        .watch_state
        .as_ref()
        .and_then(parse_routine_watch_state);
    let watch = routine.watch.as_ref().and_then(parse_routine_watch);
    let Some(watch) = watch else {
        return pause(
            repo,
            queue,
            due,
            &thread_id,
            previous.as_ref(),
            "The change trigger's settings are not valid.",
            false,
            &now_iso,
        )
        .await;
    };
    if due.shared_computer_off
        && matches!(watch.kind, RoutineWatchKind::Files | RoutineWatchKind::Command)
    {
        return pause(
            repo,
            queue,
            due,
            &thread_id,
            previous.as_ref(),
            PRIVATE_CHAT_COMPUTER_OFF,
            false,
            &now_iso,
        )
        .await;
    }
    let event_filter = match parse_watch_filter(&routine.event_filters) {
        Ok(filter) => filter,
        Err(()) => {
            return pause(
                repo,
                queue,
                due,
                &thread_id,
                previous.as_ref(),
                "The routine's conditions cannot be read.",
                false,
                &now_iso,
            )
            .await;
        }
    };
    let target = WatchTarget {
        id: routine.id.clone(),
        space_id: routine.space_id.clone(),
        user_id: routine.user_id.clone(),
        bot_id: routine.bot_id.clone(),
        timezone: Some(routine.timezone.clone()).filter(|zone| !zone.is_empty()),
        member_user_id: routine.member_user_id.clone(),
        watch: watch.clone(),
        watch_state: previous.clone(),
        watch_state_json: routine.watch_state.clone().unwrap_or(Value::Null),
        event_filter,
    };
    match check_watch(kinds, &target, &now_iso).await {
        Err(error) => {
            handle_error(repo, queue, kinds, due, &target, previous.as_ref(), error, now_ms)
                .await
        }
        Ok(outcome) => {
            handle_outcome(repo, queue, kinds, due, &target, outcome, now_ms).await
        }
    }
}

/// The stored conditions for the watch trigger; an unreadable
/// stored condition pauses rather than being skipped (TS
/// `storedRoutineFilter` under `watchFilter`).
fn parse_watch_filter(stored: &Value) -> Result<Option<rakazo_contracts::routines::RoutineEventFilter>, ()> {
    if stored.is_null() {
        return Ok(None);
    }
    let filters: RoutineEventFilters =
        serde_json::from_value(stored.clone()).map_err(|_| ())?;
    Ok(filters.get("watch").cloned())
}

/// The state a failed check records (T5/T6): the last good
/// fingerprint kept, the MCP part and restock observation kept,
/// entries kept where the rule cited keeps them.
fn failed_state(
    due: &WatchDue,
    previous: Option<&RoutineWatchState>,
    now_iso: &str,
    detail: &str,
    retrying: bool,
    corrupt: bool,
    keep_entries: bool,
) -> Value {
    let routine = &due.routine;
    let kind = routine.watch.as_ref().and_then(parse_routine_watch).map(|watch| watch.kind);
    let mcp = if !corrupt && kind == Some(RoutineWatchKind::Mcp) {
        routine
            .watch_state
            .as_ref()
            .and_then(|stored| parse_stored_watch_state(stored).ok().flatten())
            .and_then(|stored| stored.mcp)
    } else {
        None
    };
    let state = StoredRoutineWatchState {
        base: RoutineWatchState {
            checked_at: now_iso.to_owned(),
            outcome: RoutineWatchOutcome::Failed,
            retrying: retrying.then_some(true),
            fingerprint: if corrupt {
                None
            } else {
                previous.and_then(|state| state.fingerprint.clone())
            },
            entries: if corrupt || !keep_entries {
                None
            } else {
                previous.and_then(|state| state.entries.clone())
            },
            detail: Some(detail.to_owned()),
            restock: previous.and_then(|state| state.restock.clone()),
        },
        mcp,
    };
    serde_json::to_value(&state).unwrap_or(Value::Null)
}

#[allow(clippy::too_many_arguments)]
async fn handle_error(
    repo: &RoutineRepository,
    queue: &WorkerQueue,
    _kinds: &WatchKinds,
    due: &WatchDue,
    target: &WatchTarget,
    previous: Option<&RoutineWatchState>,
    error: WatchError,
    now_ms: i64,
) -> TickOutcome {
    let routine = &due.routine;
    let thread_id = due.thread_id.clone().expect("tick filters threadless rows");
    let now_iso = format_iso_ms(now_ms);
    // T8: an unexpected MCP check error is not a pause; the slot stays due.
    if target.watch.kind == RoutineWatchKind::Mcp && matches!(error, WatchError::Other) {
        tracing::warn!(routine_id = %routine.id, class = "watch_mcp_check", "watch MCP check failed unexpectedly; slot stays due");
        return TickOutcome::Skipped;
    }
    let retrying_before = previous.and_then(|state| state.retrying) == Some(true);
    let one_more_check =
        matches!(error, WatchError::ToolFailed(_)) && !retrying_before;
    let retry_text: Option<String> = match &error {
        WatchError::Retry(text) => text.clone(),
        WatchError::ToolFailed(text) if one_more_check => Some(text.clone()),
        WatchError::KeysUnavailable => Some(String::new()),
        _ => None,
    };
    if one_more_check
        || matches!(error, WatchError::Retry(_) | WatchError::KeysUnavailable)
    {
        // T5: remote kinds and a first tool failure wait a full
        // interval and record the failure; the rest wait 60 s with
        // the state unchanged.
        let remote_check = matches!(
            target.watch.kind,
            RoutineWatchKind::Http | RoutineWatchKind::Mcp | RoutineWatchKind::Restock
        );
        let recorded = remote_check || one_more_check;
        let interval_ms = target.watch.every_minutes * 60_000;
        let retry_at = if recorded {
            now_ms + interval_ms
        } else {
            now_ms + RETRY_AFTER_MS
        };
        let state = recorded.then(|| {
            failed_state(
                due,
                previous,
                &now_iso,
                retry_text.as_deref().unwrap_or_default(),
                true,
                false,
                one_more_check,
            )
        });
        return match repo
            .apply_watch_retry(
                &routine.id,
                &routine.user_id,
                due.scheduled_at_ms,
                retry_at,
                state.as_ref(),
            )
            .await
        {
            Ok(true) => {
                let _ = queue.enqueue(&routine_wakeup_job(&routine.id, retry_at)).await;
                if remote_check && !retrying_before {
                    let label = match target.watch.kind {
                        RoutineWatchKind::Http => "HTTPS",
                        RoutineWatchKind::Restock => "restock",
                        _ => "MCP event",
                    };
                    let _ = repo
                        .post_watch_line(
                            &routine.space_id,
                            &thread_id,
                            &routine.bot_id,
                            "system",
                            &json!([{ "kind": "meta", "text": format!(
                                "The **{}** routine's {} check failed: {} I'll keep checking.",
                                routine.name,
                                label,
                                retry_text.as_deref().unwrap_or_default()
                            ) }]),
                        )
                        .await;
                }
                TickOutcome::Retried
            }
            Ok(false) => TickOutcome::Skipped,
            Err(error) => {
                tracing::warn!(routine_id = %routine.id, error = %error, class = "watch_retry_write", "watch retry write failed");
                TickOutcome::Skipped
            }
        };
    }
    let (reason, corrupt) = match &error {
        WatchError::Permanent(text) => (text.clone(), false),
        WatchError::ToolFailed(text) => (text.clone(), false),
        WatchError::CorruptMcpState => {
            ("The saved MCP event cursor is invalid.".to_owned(), true)
        }
        // The plan's open point: never pause with a raw internal error.
        _ => ("The check could not be completed.".to_owned(), false),
    };
    pause(repo, queue, due, &thread_id, previous, &reason, corrupt, &now_iso).await
}

#[allow(clippy::too_many_arguments)]
async fn pause(
    repo: &RoutineRepository,
    queue: &WorkerQueue,
    due: &WatchDue,
    thread_id: &str,
    previous: Option<&RoutineWatchState>,
    reason: &str,
    corrupt: bool,
    now_iso: &str,
) -> TickOutcome {
    let routine = &due.routine;
    let state = failed_state(due, previous, now_iso, reason, false, corrupt, true);
    match repo
        .apply_watch_pause(&routine.id, &routine.user_id, due.scheduled_at_ms, &state)
        .await
    {
        Ok(true) => {
            let _ = queue.cancel(&format!("routine:{}", routine.id)).await;
            let _ = repo
                .post_watch_line(
                    &routine.space_id,
                    thread_id,
                    &routine.bot_id,
                    "bot",
                    &json!([{ "kind": "text", "text": format!(
                        "I paused the **{}** routine because its change check failed: {}\n\nReply here and I'll help fix it.",
                        routine.name, reason
                    ) }]),
                )
                .await;
            TickOutcome::Paused
        }
        Ok(false) => TickOutcome::Skipped,
        Err(error) => {
            tracing::warn!(routine_id = %routine.id, error = %error, class = "watch_pause_write", "watch pause write failed");
            TickOutcome::Skipped
        }
    }
}

async fn handle_outcome(
    repo: &RoutineRepository,
    queue: &WorkerQueue,
    kinds: &WatchKinds,
    due: &WatchDue,
    target: &WatchTarget,
    outcome: WatchOutcome,
    now_ms: i64,
) -> TickOutcome {
    let routine = &due.routine;
    let thread_id = due.thread_id.clone().expect("tick filters threadless rows");
    let interval_ms = target.watch.every_minutes * 60_000;
    // T9: the next check is max(now, slot) + max(interval, delay).
    let base = now_ms.max(due.scheduled_at_ms);
    let delay = interval_ms.max(outcome.delay_ms as i64);
    let next_ms = base + delay;
    let state_value = serde_json::to_value(&outcome.state).unwrap_or(Value::Null);
    if outcome.changed {
        let note = match &outcome.batch {
            Some(batch) => routine_mcp_event_note(batch),
            None if target.watch.kind == RoutineWatchKind::Restock => {
                routine_restock_note(
                    target.watch.variant.as_deref(),
                    outcome.state.base.detail.as_deref(),
                )
            }
            None => routine_watch_note(
                &describe_routine_watch(&target.watch),
                outcome.state.base.detail.as_deref(),
                target.watch.kind == RoutineWatchKind::Tool,
            ),
        };
        let ends_ms = routine.ends_at_ms;
        let next_clamped = match ends_ms {
            Some(ends) if next_ms > ends => None,
            _ => Some(next_ms),
        };
        let cron_refs: Vec<&str> = routine.crons.iter().map(String::as_str).collect();
        let last_before_end = ends_ms.is_some()
            && next_clamped.is_none()
            && !is_one_shot_routine_crons(&cron_refs);
        let active_next = next_clamped.is_some() || last_before_end;
        let mcp_authorized = match (&outcome.state.mcp, &target.watch.mcp_event) {
            (Some(mcp_state), Some(event)) => Some(match kinds.mcp_port() {
                Some(port) => {
                    port.still_authorized(
                        target,
                        &event.server_id.to_string(),
                        mcp_state.revision,
                    )
                    .await
                }
                None => false,
            }),
            _ => None,
        };
        return match repo
            .fire_watch_change(
                &routine.id,
                &routine.user_id,
                &thread_id,
                due.scheduled_at_ms,
                ends_ms,
                next_clamped,
                active_next,
                &state_value,
                &note,
                mcp_authorized,
            )
            .await
        {
            Ok(FireOutcome::Fired(_run_id)) => {
                if let Some(next) = next_clamped {
                    let _ = queue.enqueue(&routine_wakeup_job(&routine.id, next)).await;
                }
                TickOutcome::Fired
            }
            Ok(FireOutcome::Missed) => TickOutcome::Skipped,
            Ok(FireOutcome::Unauthorized) => {
                tracing::warn!(routine_id = %routine.id, class = "watch_mcp_unauthorized", "watch MCP access changed during the check; slot stays due");
                TickOutcome::Skipped
            }
            Err(error) => {
                tracing::warn!(routine_id = %routine.id, error = %error, class = "watch_fire", "watch fire failed");
                TickOutcome::Skipped
            }
        };
    }
    // Unchanged: a next check past the end ends the routine instead
    // of claiming that check (T10, MEM-19 F1).
    if let Some(ends_ms) = routine.ends_at_ms
        && next_ms > ends_ms
    {
            return match repo
                .end_watch_past_end(&routine.id, &routine.user_id, due.scheduled_at_ms, ends_ms)
                .await
            {
                Ok(EndOutcome::Deleted) => {
                    let _ = repo
                        .post_watch_line(
                            &routine.space_id,
                            &thread_id,
                            &routine.bot_id,
                            "system",
                            &json!([{ "kind": "routine_event", "change": "ended", "name": utf16_slice(&routine.name, 200) }]),
                        )
                        .await;
                    TickOutcome::Quiet
                }
                Ok(_) => TickOutcome::Quiet,
                Err(error) => {
                    tracing::warn!(routine_id = %routine.id, error = %error, class = "watch_end", "watch end write failed");
                    TickOutcome::Skipped
                }
            };
    }
    match repo
        .apply_watch_unchanged(
            &routine.id,
            &routine.user_id,
            due.scheduled_at_ms,
            next_ms,
            &state_value,
        )
        .await
    {
        Ok(true) => {
            let _ = queue.enqueue(&routine_wakeup_job(&routine.id, next_ms)).await;
            if target.watch.loud {
                let text = if outcome.state.base.outcome == RoutineWatchOutcome::Baseline {
                    format!("{} routine: watching for changes", routine.name)
                } else {
                    format!("{} routine: no changes", routine.name)
                };
                let _ = repo
                    .post_watch_line(
                        &routine.space_id,
                        &thread_id,
                        &routine.bot_id,
                        "system",
                        &json!([{ "kind": "meta", "text": text }]),
                    )
                    .await;
            }
            TickOutcome::Quiet
        }
        Ok(false) => TickOutcome::Skipped,
        Err(error) => {
            tracing::warn!(routine_id = %routine.id, error = %error, class = "watch_unchanged_write", "watch unchanged write failed");
            TickOutcome::Skipped
        }
    }
}
