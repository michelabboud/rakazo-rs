//! MEM-19 joining (C1-C3): keep at most one unstarted catch-up run
//! per timer occurrence.
//! TS source: `findPendingRoutineTick` in `routine-coalescing.ts`,
//! called from the claim transaction in `run-routines.ts` while
//! holding the routine row lock.
//!
//! Lock order (C1): the thread row `FOR NO KEY UPDATE`, then the
//! run rows. Candidates are the pristine runs of C2 — queued timer
//! ticks of this routine, bot, owner and chat with this occurrence's
//! prompt and model pin, no attempt, effect, steering message or
//! live computer lease — paged oldest first by `(createdAt, id)`.
//! The oldest candidate is kept; the rest are cancelled under the
//! same conditions and their exact fence (C3).

use chrono::{DateTime, Utc};
use sqlx::PgConnection;

use super::RoutineRepository;
use crate::error::Result;
use crate::pg_row::column;

const PAGE: i64 = 100;

/// The pin a timer run was created with (TS `routineRunModelPin`
/// output matched against existing runs).
#[derive(Clone, Debug)]
pub struct RoutineModelPin {
    pub provider: Option<String>,
    pub model_id: Option<String>,
    pub thinking_level: Option<String>,
    pub pinned: bool,
}

/// What the claim needs to look for a pending tick to join.
pub struct CoalesceConfig<'a> {
    pub routine_id: &'a str,
    pub space_id: &'a str,
    pub bot_id: &'a str,
    pub user_id: &'a str,
    pub thread_id: &'a str,
    /// The expanded prompt this occurrence would run with.
    pub prompt: &'a str,
    pub pin: &'a RoutineModelPin,
}

/// The kept run and the thread signals its cancellations produced
/// (notified after the claim commits, P1 order step one).
#[derive(Clone, Debug)]
pub struct CoalescedTick {
    pub run_id: String,
    pub cancelled_events: Vec<(String, i32)>,
}

struct Candidate {
    id: String,
    task_id: String,
    lease_fence: i32,
    updated_at: DateTime<Utc>,
    created_at: DateTime<Utc>,
    stored_prompt: String,
}

impl RoutineRepository {
    /// TS `findPendingRoutineTick`: fold this occurrence into the
    /// oldest pristine waiting run, cancelling the redundant ones.
    /// `None` when no waiting run carries this occurrence's work.
    pub async fn find_pending_routine_tick(
        &self,
        tx: &mut PgConnection,
        config: &CoalesceConfig<'_>,
        now: DateTime<Utc>,
    ) -> Result<Option<CoalescedTick>> {
        // Cancellation records an event on the thread; take that
        // lock before any queued run rows (C1).
        sqlx::query("SELECT id FROM threads WHERE id = $1 FOR NO KEY UPDATE")
            .bind(config.thread_id)
            .execute(&mut *tx)
            .await?;
        let pin = &config.pin;
        let mut retained: Option<CoalescedTick> = None;
        let mut after: Option<(DateTime<Utc>, String)> = None;
        while retained.is_none() {
            let page = self
                .coalesce_candidates(tx, config, pin, after.as_ref())
                .await?;
            let page_len = page.len();
            let raw_last = page
                .last()
                .map(|candidate| (candidate.created_at, candidate.id.clone()));
            // Prompts are compared after decryption (C2).
            let mut candidates: Vec<Candidate> = Vec::new();
            for candidate in page {
                let opened = self
                    .open_task_prompt(
                        config.space_id,
                        &candidate.task_id,
                        config.thread_id,
                        &candidate.stored_prompt,
                    )
                    .await;
                if opened.as_deref() == Some(config.prompt) {
                    candidates.push(candidate);
                }
            }
            // A run holding a live computer execution lease is left
            // alone entirely (C2).
            let held: Vec<String> = if candidates.is_empty() {
                Vec::new()
            } else {
                let ids: Vec<&str> = candidates.iter().map(|c| c.id.as_str()).collect();
                sqlx::query_scalar(
                    r#"SELECT "runId" FROM computer_execution_leases
                       WHERE "runId" = ANY($1::text[]) AND "expiresAt" > $2"#,
                )
                .bind(&ids)
                .bind(now)
                .fetch_all(&mut *tx)
                .await?
            };
            for candidate in candidates {
                if held.contains(&candidate.id) {
                    continue;
                }
                // Lock and recheck, including the exact fence, so
                // work claimed since the selection is never folded
                // or cancelled (C3).
                let cancelled = retained.is_some();
                let touched = if cancelled {
                    let sql = format!(
                        r#"UPDATE runs r
                               SET status = 'cancelled', "completedAt" = $2, "wakeAt" = NULL,
                                   "leaseFence" = "leaseFence" + 1, "updatedAt" = $2
                               WHERE r.id = $1 AND r."leaseFence" = $3 AND {}"#,
                        pristine_predicate(4)
                    );
                    sqlx::query(sqlx::AssertSqlSafe(sql.as_str()))
                        .bind(&candidate.id)
                        .bind(now)
                        .bind(candidate.lease_fence)
                        .bind(config.routine_id)
                        .bind(config.space_id)
                        .bind(config.bot_id)
                        .bind(config.user_id)
                        .bind(config.thread_id)
                        .bind(timer_prefix(config.routine_id))
                        .bind(&pin.provider)
                        .bind(&pin.model_id)
                        .bind(&pin.thinking_level)
                        .bind(pin.pinned)
                        .execute(&mut *tx)
                        .await?
                        .rows_affected()
                        == 1
                } else {
                    // Keeping the first candidate: touch it under
                    // the same fence so a racing dispatch either
                    // landed first (recheck fails) or waits.
                    let sql = format!(
                        r#"UPDATE runs r
                               SET "updatedAt" = $2
                               WHERE r.id = $1 AND r."leaseFence" = $3 AND {}"#,
                        pristine_predicate(4)
                    );
                    sqlx::query(sqlx::AssertSqlSafe(sql.as_str()))
                        .bind(&candidate.id)
                        .bind(candidate.updated_at)
                        .bind(candidate.lease_fence)
                        .bind(config.routine_id)
                        .bind(config.space_id)
                        .bind(config.bot_id)
                        .bind(config.user_id)
                        .bind(config.thread_id)
                        .bind(timer_prefix(config.routine_id))
                        .bind(&pin.provider)
                        .bind(&pin.model_id)
                        .bind(&pin.thinking_level)
                        .bind(pin.pinned)
                        .execute(&mut *tx)
                        .await?
                        .rows_affected()
                        == 1
                };
                if !touched {
                    continue;
                }
                if !cancelled {
                    retained = Some(CoalescedTick {
                        run_id: candidate.id.clone(),
                        cancelled_events: Vec::new(),
                    });
                    continue;
                }
                let kept_id = retained
                    .as_ref()
                    .expect("retained set before cancelling")
                    .run_id
                    .clone();
                sqlx::query(
                    r#"UPDATE tasks
                       SET status = 'cancelled', "updatedAt" = $2
                       WHERE id = $1 AND status = 'queued'
                         AND NOT EXISTS (SELECT 1 FROM runs
                                         WHERE "taskId" = tasks.id AND status <> 'cancelled')"#,
                )
                .bind(&candidate.task_id)
                .bind(now)
                .execute(&mut *tx)
                .await?;
                let key = self.sealing_key(config.space_id).await?;
                let seq = crate::chat_blocks::append_event_with_run_in(
                    tx,
                    key.as_ref(),
                    config.space_id,
                    config.thread_id,
                    config.bot_id,
                    Some(&candidate.id),
                    "run.cancelled",
                    serde_json::json!({
                        "reason": "routine_coalesced",
                        "supersededByRunId": kept_id,
                    }),
                )
                .await?;
                retained
                    .as_mut()
                    .expect("retained set before cancelling")
                    .cancelled_events
                    .push((config.thread_id.to_owned(), seq));
            }
            if page_len < PAGE as usize {
                break;
            }
            // Keyset paging on the raw page's last row: a cursor
            // row claimed by dispatch between pages would make
            // offset paging drop a run.
            match raw_last {
                Some(last) => after = Some(last),
                None => break,
            }
        }
        Ok(retained)
    }

    async fn coalesce_candidates(
        &self,
        tx: &mut PgConnection,
        config: &CoalesceConfig<'_>,
        pin: &RoutineModelPin,
        after: Option<&(DateTime<Utc>, String)>,
    ) -> Result<Vec<Candidate>> {
        let cursor_clause = if after.is_some() {
            "AND (r.\"createdAt\" > $11 OR (r.\"createdAt\" = $11 AND r.id > $12))"
        } else {
            ""
        };
        let sql = format!(
            r#"SELECT r.id, r."taskId" AS task_id, r."leaseFence" AS lease_fence,
                      r."updatedAt" AS updated_at, r."createdAt" AS created_at,
                      t.prompt AS stored_prompt
               FROM runs r
               JOIN tasks t ON t.id = r."taskId" AND t.status = 'queued'
               WHERE {} {}
               ORDER BY r."createdAt" ASC, r.id ASC
               LIMIT {PAGE}"#,
            pristine_predicate(1),
            cursor_clause
        );
        let mut query = sqlx::query(sqlx::AssertSqlSafe(sql.as_str()))
            .bind(config.routine_id)
            .bind(config.space_id)
            .bind(config.bot_id)
            .bind(config.user_id)
            .bind(config.thread_id)
            .bind(timer_prefix(config.routine_id))
            .bind(&pin.provider)
            .bind(&pin.model_id)
            .bind(&pin.thinking_level)
            .bind(pin.pinned);
        if let Some((created, id)) = after {
            query = query.bind(*created).bind(id.clone());
        }
        let rows = query.fetch_all(&mut *tx).await?;
        let mut candidates = Vec::with_capacity(rows.len());
        for row in &rows {
            candidates.push(Candidate {
                id: column(row, "id")?,
                task_id: column(row, "task_id")?,
                lease_fence: column(row, "lease_fence")?,
                updated_at: crate::pg_timestamp::utc_timestamp(row, "updated_at")?,
                created_at: crate::pg_timestamp::utc_timestamp(row, "created_at")?,
                stored_prompt: column(row, "stored_prompt")?,
            });
        }
        Ok(candidates)
    }
}

/// The `routine-timer:<id>:` nonce prefix (TS
/// `routineTimerNonce(routineId, "")`).
pub(super) fn timer_prefix(routine_id: &str) -> String {
    format!("routine-timer:{routine_id}:")
}

/// C2's pristine conditions on a `runs r` row, binds $1..$10 in
/// order: routine, space, bot, owner, thread, nonce prefix,
/// provider, model, thinking level, pinned. The task side rides
/// the join (candidates) or an `EXISTS` (the fence recheck).
fn pristine_predicate(base: usize) -> String {
    let at = |n: usize| format!("${}", base + n - 1);
    format!(
        r#"r."routineId" = {0} AND r."clientNonce" LIKE ({5} || '%') ESCAPE '\'
       AND r."spaceId" = {1} AND r."botId" = {2} AND r."userId" = {3}
       AND r."threadId" = {4} AND r.trigger = 'routine' AND r.status = 'queued'
       AND r."retryOfRunId" IS NULL AND r."sourceMessageId" IS NULL
       AND r."leaseOwner" IS NULL AND r."leaseExpiresAt" IS NULL
       AND r."completedAt" IS NULL AND r."firstResponseAt" IS NULL
       AND r.checkpoint IS NULL AND r.error IS NULL
       AND r."modelProvider" IS NOT DISTINCT FROM {6}
       AND r."modelId" IS NOT DISTINCT FROM {7}
       AND r."thinkingLevel" IS NOT DISTINCT FROM {8}
       AND r."modelPinned" = {9}
       AND NOT EXISTS (SELECT 1 FROM attempts a WHERE a."runId" = r.id)
       AND NOT EXISTS (SELECT 1 FROM external_effects e WHERE e."runId" = r.id)
       AND NOT EXISTS (SELECT 1 FROM steering_messages s WHERE s."runId" = r.id)
       AND EXISTS (SELECT 1 FROM tasks t WHERE t.id = r."taskId" AND t.status = 'queued')"#,
        at(1),
        at(2),
        at(3),
        at(4),
        at(5),
        at(6),
        at(7),
        at(8),
        at(9),
        at(10),
    )
}
