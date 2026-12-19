//! MEM-19 claim: one transaction per routine occurrence, shared
//! by the periodic scan and the `routine.wakeup` handler.
//! TS source: `wakeRoutine` in `run-routines.ts` (pre-claim gates,
//! the fenced `updateMany` claim advancing the schedule, the
//! coalescing and queued-tick checks, task + run creation).
//!
//! Lock order inside the claim transaction: space share, bot
//! share, routine row, thread row (in coalescing), runs. Skills
//! are read before the transaction, as in TS; the prompt and
//! model are re-read under the routine row lock.

use sqlx::{PgConnection, Row};

use super::coalesce::{CoalesceConfig, RoutineModelPin};
use super::fire::routine_model_pin;
use super::watch_claim::{ACTIVE_RUN_STATUS_TEXTS, EndOutcome};
use super::{
    DueFire, RoutineClaimOutcome, RoutineRecord, RoutineRepository, SkippedOccurrence,
    log_unreadable_routine, next_run_at_ms, record_from_row, timer_nonce,
};
use crate::error::{DbError, Result};
use crate::pg_row::column;
use crate::pg_timestamp::{from_epoch_millis, utc_timestamp};

/// What one occurrence claim did (TS `wakeRoutine` outcomes).
#[derive(Clone, Debug)]
pub enum ClaimOutcome {
    /// The occurrence fired (or joined a waiting run when
    /// `DueFire.coalesced` is set).
    Fired(DueFire),
    /// C4/C5: a queued tick already owns this work; the schedule
    /// still moved.
    SkippedTick(SkippedOccurrence),
    /// W4: deactivated owner or no home chat; the occurrence was
    /// skipped and the schedule moved (or the routine went
    /// inactive when no successor remains).
    SkippedOwner(SkippedOccurrence),
    /// W2: the space is paused or being deleted; nothing changed.
    Paused,
    /// The slot predicate no longer matched: another writer moved
    /// first, or the routine is gone, inactive or unreadable.
    Missed,
    /// W9: a watch routine never goes through this path; MEM-20
    /// drives watches. Left due.
    Watch,
    /// F1 ran: the occurrence was past the routine's end.
    Ended(EndOutcome),
    /// W5 ran: the bot is archived; the routine is paused.
    Archived,
    /// The bot row is gone; the occurrence stays due (TS returns
    /// when the bot has no thread to run in).
    NoThread,
    /// The slot is still in the future (wakeup tolerance); the
    /// caller re-enqueues the wakeup at its time.
    Future,
    /// The bot's chat moved since the home chat was read; the
    /// whole claim rolled back and the slot stays due.
    ChatMoved,
}

/// TS `nextScheduledRunAt`: the occurrence after `slot_ms` for a
/// timed routine; `None` for a one-time routine or when no cron
/// reads.
fn next_scheduled_run_at_ms(
    crons: &[String],
    timezone: &str,
    slot_ms: i64,
    now_ms: i64,
) -> Option<i64> {
    let refs: Vec<&str> = crons.iter().map(String::as_str).collect();
    if rakazo_core::routines::is_one_shot_routine_crons(&refs) {
        return None;
    }
    next_run_at_ms(crons, timezone, slot_ms, now_ms)
}

/// TS `runBeforeEnd`: a successor past the end date does not exist.
fn run_before_end(next_ms: Option<i64>, ends_ms: Option<i64>) -> Option<i64> {
    if let (Some(next), Some(ends)) = (next_ms, ends_ms)
        && next > ends
    {
        return None;
    }
    next_ms
}

fn watch_present(routine: &RoutineRecord) -> bool {
    routine.watch.as_ref().is_some_and(|watch| !watch.is_null())
}

impl RoutineRepository {
    /// Claim one named occurrence of one routine (TS
    /// `wakeRoutine`): the `routine.wakeup` handler's entry point.
    /// `scheduled_for_ms` must still be the routine's `nextRunAt`
    /// (millisecond equality) or nothing happens.
    pub async fn claim_routine_by_id(
        &self,
        routine_id: &str,
        scheduled_for_ms: i64,
        now_ms: i64,
    ) -> Result<ClaimOutcome> {
        self.claim_routine_occurrence(routine_id, scheduled_for_ms, now_ms)
            .await
    }

    /// The periodic scan (W1): claim every due routine once per
    /// tick in batches of `limit`, again at once while a full batch
    /// was found. Batches exclude ids already attempted this tick,
    /// so rows that stay due (paused space, moved chat) cannot
    /// spin the loop. Each routine claims in its own transaction:
    /// a routine that fails does not undo the others.
    pub async fn claim_due(&self, now_ms: i64, limit: i64) -> Result<RoutineClaimOutcome> {
        let now_dt = from_epoch_millis(now_ms)?;
        self.ensure_runs_schema().await?;
        let mut outcome = RoutineClaimOutcome::default();
        let mut seen: Vec<String> = Vec::new();
        loop {
            let rows = sqlx::query(include_str!("../routine_claim.sql"))
                .bind(now_dt)
                .bind(limit)
                .bind(&seen)
                .fetch_all(&self.pool)
                .await?;
            let fetched = rows.len() as i64;
            if rows.is_empty() {
                break;
            }
            for row in &rows {
                let id: String = match column(row, "id") {
                    Ok(id) => id,
                    Err(_) => continue,
                };
                seen.push(id.clone());
                let slot_ms = match utc_timestamp(row, "nextRunAt") {
                    Ok(slot) => slot.timestamp_millis(),
                    Err(_) => {
                        log_unreadable_routine(&id);
                        continue;
                    }
                };
                match self.claim_routine_occurrence(&id, slot_ms, now_ms).await? {
                    ClaimOutcome::Fired(fire) => outcome.fires.push(fire),
                    ClaimOutcome::SkippedTick(skipped) | ClaimOutcome::SkippedOwner(skipped) => {
                        outcome.skipped.push(skipped);
                    }
                    ClaimOutcome::Ended(EndOutcome::Deleted | EndOutcome::Stopped) => {
                        outcome.skipped_past_end += 1;
                    }
                    ClaimOutcome::Ended(EndOutcome::Missed) => {}
                    ClaimOutcome::Paused => outcome.skipped_paused += 1,
                    ClaimOutcome::NoThread => outcome.skipped_no_thread += 1,
                    ClaimOutcome::ChatMoved => {
                        tracing::warn!(
                            routine_id = %id,
                            "routine claim rolled back: bot chat moved; slot stays due"
                        );
                    }
                    ClaimOutcome::Missed
                    | ClaimOutcome::Watch
                    | ClaimOutcome::Future
                    | ClaimOutcome::Archived => {}
                }
            }
            if fetched < limit {
                break;
            }
        }
        // W5 needs its own statement per tick: the claim scan
        // excludes archived bots.
        outcome.paused_archived = self.pause_archived_bot_routines(25).await?;
        outcome.fires.sort_by(|a, b| {
            (a.scheduled_for_ms, &a.routine_id).cmp(&(b.scheduled_for_ms, &b.routine_id))
        });
        Ok(outcome)
    }

    /// One occurrence, end to end (TS `wakeRoutine`).
    async fn claim_routine_occurrence(
        &self,
        routine_id: &str,
        scheduled_for_ms: i64,
        now_ms: i64,
    ) -> Result<ClaimOutcome> {
        self.ensure_runs_schema().await?;
        let scheduled_at = from_epoch_millis(scheduled_for_ms)?;
        let now_dt = from_epoch_millis(now_ms)?;
        // Pre-claim reads (TS reads these before the transaction):
        // the routine, its space flags and its bot.
        let row = sqlx::query(
            r#"SELECT r.*, s."pausedAt" AS space_paused, s."deletingAt" AS space_deleting,
                      b."archivedAt" AS bot_archived, b.id IS NOT NULL AS bot_exists
               FROM routines r
               LEFT JOIN spaces s ON s.id = r."spaceId"
               LEFT JOIN bots b ON b.id = r."botId" AND b."spaceId" = r."spaceId"
               WHERE r.id = $1"#,
        )
        .bind(routine_id)
        .fetch_optional(&self.pool)
        .await?;
        let Some(row) = row else {
            return Ok(ClaimOutcome::Missed);
        };
        let routine = match record_from_row(&row) {
            Ok(routine) => routine,
            Err(_) => {
                log_unreadable_routine(routine_id);
                return Ok(ClaimOutcome::Missed);
            }
        };
        // A space being deleted or paused runs nothing and its
        // routines keep their schedule as it was (W2).
        if !routine.active || routine.next_run_at_ms != Some(scheduled_for_ms) {
            return Ok(ClaimOutcome::Missed);
        }
        let space_paused: Option<chrono::NaiveDateTime> = column(&row, "space_paused")?;
        let space_deleting: Option<chrono::NaiveDateTime> = column(&row, "space_deleting")?;
        if space_paused.is_some() || space_deleting.is_some() {
            return Ok(ClaimOutcome::Paused);
        }
        if watch_present(&routine) {
            return Ok(ClaimOutcome::Watch);
        }
        if scheduled_for_ms > now_ms + 1_000 {
            return Ok(ClaimOutcome::Future);
        }
        if routine
            .ends_at_ms
            .is_some_and(|ends| scheduled_for_ms > ends)
        {
            let outcome = self
                .end_routine_past_end(
                    routine_id,
                    &routine.user_id,
                    scheduled_for_ms,
                    routine.ends_at_ms.expect("ends checked above"),
                )
                .await?;
            return Ok(ClaimOutcome::Ended(outcome));
        }
        let skip_owner = |next: Option<i64>| {
            ClaimOutcome::SkippedOwner(SkippedOccurrence {
                routine_id: routine_id.to_owned(),
                space_id: routine.space_id.clone(),
                user_id: routine.user_id.clone(),
                next_run_at_ms: next,
                ends_at_ms: routine.ends_at_ms,
            })
        };
        if self.owner_deactivated(&routine.user_id).await? {
            let next = next_scheduled_run_at_ms(
                &routine.crons,
                &routine.timezone,
                scheduled_for_ms,
                now_ms,
            );
            self.skip_occurrence(routine_id, &routine.user_id, scheduled_for_ms, next)
                .await?;
            return Ok(skip_owner(next));
        }
        let bot_archived: Option<chrono::NaiveDateTime> = column(&row, "bot_archived")?;
        let bot_exists: bool = column(&row, "bot_exists")?;
        if bot_archived.is_some() {
            sqlx::query(
                r#"UPDATE routines
                   SET active = false, "nextRunAt" = NULL, "resumeOnRestore" = true,
                       "updatedAt" = now()
                   WHERE id = $1 AND "userId" = $2 AND active"#,
            )
            .bind(routine_id)
            .bind(&routine.user_id)
            .execute(&self.pool)
            .await?;
            return Ok(ClaimOutcome::Archived);
        }
        if !bot_exists {
            return Ok(ClaimOutcome::NoThread);
        }
        // Home chat (created for an eligible member routine).
        let thread_id = {
            let mut conn = self.pool.acquire().await?;
            home_thread_for_named(
                &mut conn,
                &routine.space_id,
                &routine.bot_id,
                &routine.user_id,
                routine.member_user_id.as_deref(),
                routine.thread_id.as_deref(),
            )
            .await?
        };
        let Some(thread_id) = thread_id else {
            let next = next_scheduled_run_at_ms(
                &routine.crons,
                &routine.timezone,
                scheduled_for_ms,
                now_ms,
            );
            self.skip_occurrence(routine_id, &routine.user_id, scheduled_for_ms, next)
                .await?;
            return Ok(skip_owner(next));
        };
        // Skills are read before the transaction, as in TS.
        let skill_records = self
            .list_visible_skill_records(&routine.space_id, &routine.user_id)
            .await?;
        let one_shot_only = {
            let refs: Vec<&str> = routine.crons.iter().map(String::as_str).collect();
            rakazo_core::routines::is_one_shot_routine_crons(&refs)
        };
        let raw_next =
            next_scheduled_run_at_ms(&routine.crons, &routine.timezone, scheduled_for_ms, now_ms);
        let successor = run_before_end(raw_next, routine.ends_at_ms);
        let last_run_before_end = routine.ends_at_ms.is_some()
            && raw_next.is_some()
            && successor.is_none()
            && !one_shot_only;
        let active_next = successor.is_some() || last_run_before_end;
        let timer_nonce = if one_shot_only {
            None
        } else {
            Some(timer_nonce(routine_id, scheduled_for_ms)?)
        };
        let ends_dt = routine.ends_at_ms.map(from_epoch_millis).transpose()?;
        let mut tx = crate::system_tx::begin(
            &self.pool,
            "claim routine occurrence",
            crate::system_tx::Isolation::ReadCommitted,
        )
        .await?;
        if !space_takes_work(&mut tx, &routine.space_id).await? {
            tx.rollback().await?;
            return Ok(ClaimOutcome::Paused);
        }
        // Bot share lock, then the routine row lock.
        let bot_row = sqlx::query(
            r#"SELECT "archivedAt" FROM bots
               WHERE id = $1 AND "spaceId" = $2 FOR SHARE"#,
        )
        .bind(&routine.bot_id)
        .bind(&routine.space_id)
        .fetch_optional(&mut *tx)
        .await?;
        let Some(bot_row) = bot_row else {
            tx.rollback().await?;
            return Ok(ClaimOutcome::NoThread);
        };
        let bot_archived_now: Option<chrono::NaiveDateTime> = bot_row.try_get("archivedAt")?;
        if bot_archived_now.is_some() {
            tx.rollback().await?;
            return Ok(ClaimOutcome::Missed);
        }
        let current = sqlx::query(
            r#"SELECT prompt, "modelProvider", "modelId", "thinkingLevel"
               FROM routines WHERE id = $1 FOR UPDATE"#,
        )
        .bind(routine_id)
        .fetch_optional(&mut *tx)
        .await?;
        let Some(current) = current else {
            tx.rollback().await?;
            return Ok(ClaimOutcome::Missed);
        };
        let current_prompt: String = column(&current, "prompt")?;
        let cur_provider: Option<String> = column(&current, "modelProvider")?;
        let cur_model: Option<String> = column(&current, "modelId")?;
        let cur_thinking: Option<String> = column(&current, "thinkingLevel")?;
        // The fenced claim (TS `updateMany` predicate): same owner,
        // still active, the slot and the end unchanged.
        let advanced = sqlx::query(
            r#"UPDATE routines
               SET "lastRunAt" = $5, "nextRunAt" = $6, active = $7, "updatedAt" = $5
               WHERE id = $1 AND "userId" = $2 AND active AND "nextRunAt" = $3
                 AND "endsAt" IS NOT DISTINCT FROM $4"#,
        )
        .bind(routine_id)
        .bind(&routine.user_id)
        .bind(scheduled_at)
        .bind(ends_dt)
        .bind(now_dt)
        .bind(successor.map(from_epoch_millis).transpose()?)
        .bind(active_next)
        .execute(&mut *tx)
        .await?
        .rows_affected()
            == 1;
        if !advanced {
            tx.rollback().await?;
            return Ok(ClaimOutcome::Missed);
        }
        // Prompt and model as committed when it fired (W8).
        let expanded_prompt = rakazo_core::skill_expand::expand_skill_references_in_prompt(
            &current_prompt,
            &skill_records,
        );
        let (pin_provider, pin_model, pin_thinking, pin_pinned) = routine_model_pin(
            cur_provider.as_deref(),
            cur_model.as_deref(),
            cur_thinking.as_deref(),
        );
        let pin = RoutineModelPin {
            provider: pin_provider.clone(),
            model_id: pin_model.clone(),
            thinking_level: pin_thinking.clone(),
            pinned: pin_pinned,
        };
        if let Some(nonce) = &timer_nonce {
            let config = CoalesceConfig {
                routine_id,
                space_id: &routine.space_id,
                bot_id: &routine.bot_id,
                user_id: &routine.user_id,
                thread_id: &thread_id,
                prompt: &expanded_prompt,
                pin: &pin,
            };
            if let Some(kept) = self
                .find_pending_routine_tick(&mut tx, &config, now_dt)
                .await?
            {
                tx.commit().await?;
                return Ok(ClaimOutcome::Fired(DueFire {
                    routine_id: routine_id.to_owned(),
                    space_id: routine.space_id.clone(),
                    thread_id: thread_id.clone(),
                    bot_id: routine.bot_id.clone(),
                    run_id: kept.run_id,
                    scheduled_for_ms,
                    next_run_at_ms: successor,
                    coalesced: true,
                    cancelled_events: kept.cancelled_events,
                }));
            }
            // C4: an active tick of this routine in this chat owns
            // the work until it finishes or is answered.
            let active_tick: Option<String> = sqlx::query_scalar(
                r#"SELECT id FROM runs
                   WHERE "routineId" = $1 AND "userId" = $2 AND "threadId" = $3
                     AND trigger = 'routine' AND status = ANY($4::text[])
                     AND "clientNonce" LIKE ($5 || '%') ESCAPE '\'
                   LIMIT 1"#,
            )
            .bind(routine_id)
            .bind(&routine.user_id)
            .bind(&thread_id)
            .bind(ACTIVE_RUN_STATUS_TEXTS)
            .bind(super::coalesce::timer_prefix(routine_id))
            .fetch_optional(&mut *tx)
            .await?;
            // C5: this very occurrence already ran (an edit rewound
            // the schedule onto a spent slot).
            let already_fired: Option<String> = sqlx::query_scalar(
                r#"SELECT id FROM runs WHERE "spaceId" = $1 AND "clientNonce" = $2"#,
            )
            .bind(&routine.space_id)
            .bind(nonce)
            .fetch_optional(&mut *tx)
            .await?;
            if active_tick.is_some() || already_fired.is_some() {
                tx.commit().await?;
                let skipped = SkippedOccurrence {
                    routine_id: routine_id.to_owned(),
                    space_id: routine.space_id.clone(),
                    user_id: routine.user_id.clone(),
                    next_run_at_ms: successor,
                    ends_at_ms: routine.ends_at_ms,
                };
                // C6/F2: on the last occurrence before the end, the
                // spent routine is deleted.
                if successor.is_none()
                    && routine.ends_at_ms.is_some()
                    && let Err(error) = self
                        .delete_spent_routine(&routine.space_id, routine_id, &routine.user_id, true)
                        .await
                {
                    tracing::warn!(%error, routine_id = %routine_id, "spent routine delete failed");
                }
                return Ok(ClaimOutcome::SkippedTick(skipped));
            }
        }
        let run_id = format!("run-routine-{routine_id}-{scheduled_for_ms}");
        let task_id = format!("task-{run_id}");
        let sealed_task_prompt = self
            .seal_task_prompt(&routine.space_id, &task_id, &thread_id, &expanded_prompt)
            .await?;
        sqlx::query(
            r#"INSERT INTO tasks (id, "spaceId", "botId", "threadId", "userId", prompt, status, "createdAt", "updatedAt")
               VALUES ($1,$2,$3,$4,$5,$6,'queued',$7,$8)
               ON CONFLICT (id) DO NOTHING"#,
        )
        .bind(&task_id)
        .bind(&routine.space_id)
        .bind(&routine.bot_id)
        .bind(&thread_id)
        .bind(&routine.user_id)
        .bind(&sealed_task_prompt)
        .bind(now_dt)
        .bind(now_dt)
        .execute(&mut *tx)
        .await?;
        // The bot may have switched chats since its home chat was
        // read; the retried claim reads it again.
        if !bot_chat_open(&mut tx, &thread_id).await? {
            tx.rollback().await?;
            return Ok(ClaimOutcome::ChatMoved);
        }
        let inserted = sqlx::query_scalar::<_, String>(
            r#"INSERT INTO runs (id, "spaceId", "botId", "threadId", "taskId", "userId", status, trigger,
                 "modelProvider", "modelId", "thinkingLevel", "modelPinned", "clientNonce", "routineId",
                 "createdAt", "updatedAt")
               VALUES ($1,$2,$3,$4,$5,$6,'queued','routine',$7,$8,$9,$10,$11,$12,$13,$14)
               ON CONFLICT ("spaceId", "clientNonce") DO NOTHING
               RETURNING id"#,
        )
        .bind(&run_id)
        .bind(&routine.space_id)
        .bind(&routine.bot_id)
        .bind(&thread_id)
        .bind(&task_id)
        .bind(&routine.user_id)
        .bind(&pin_provider)
        .bind(&pin_model)
        .bind(&pin_thinking)
        .bind(pin_pinned)
        .bind(&timer_nonce)
        .bind(routine_id)
        .bind(now_dt)
        .bind(now_dt)
        .fetch_optional(&mut *tx)
        .await?;
        let Some(fired_run_id) = inserted else {
            // A racing writer outside this claim took the nonce;
            // roll back so the next pass smooshes onto it via C5.
            tx.rollback().await?;
            return Ok(ClaimOutcome::Missed);
        };
        self.insert_run_mirror(&mut tx, &fired_run_id, &expanded_prompt)
            .await?;
        crate::PgJobQueue::enqueue_in(
            &mut tx,
            &crate::Job {
                name: "run.continue".to_owned(),
                payload: serde_json::json!({ "runId": fired_run_id }),
                queue_name: None,
                available_at: None,
                max_attempts: None,
                replace_key: Some(format!("run:{fired_run_id}")),
            },
        )
        .await?;
        tx.commit().await?;
        Ok(ClaimOutcome::Fired(DueFire {
            routine_id: routine_id.to_owned(),
            space_id: routine.space_id.clone(),
            thread_id: thread_id.clone(),
            bot_id: routine.bot_id.clone(),
            run_id: fired_run_id,
            scheduled_for_ms,
            next_run_at_ms: successor,
            coalesced: false,
            cancelled_events: Vec::new(),
        }))
    }
}

/// TS `spaceTakesWork`: the space lock shared until the transaction
/// ends, then the deletion/pause reading.
async fn space_takes_work(tx: &mut PgConnection, space_id: &str) -> Result<bool> {
    crate::system_tx::lock_name_shared(tx, space_id)
        .await
        .map_err(DbError::from)?;
    let row = sqlx::query(r#"SELECT "deletingAt", "pausedAt" FROM spaces WHERE id = $1"#)
        .bind(space_id)
        .fetch_optional(&mut *tx)
        .await?;
    let Some(row) = row else {
        return Ok(true);
    };
    let deleting_at: Option<chrono::NaiveDateTime> = row.try_get("deletingAt")?;
    let paused_at: Option<chrono::NaiveDateTime> = row.try_get("pausedAt")?;
    Ok(deleting_at.is_none() && paused_at.is_none())
}

/// TS `assertBotChatOpen`: refuses a chat its bot's mode now hides
/// from everyone — the shared chat of a private bot, or a member's
/// chat of a shared one.
async fn bot_chat_open(tx: &mut PgConnection, thread_id: &str) -> Result<bool> {
    let row = sqlx::query(
        r#"SELECT b.id IS NOT NULL AS has_shared, b."conversationMode" AS shared_mode,
                  mb.id IS NOT NULL AS has_member, mb."conversationMode" AS member_mode
           FROM threads t
           LEFT JOIN bots b ON b.id = t."botId"
           LEFT JOIN bots mb ON mb.id = t."memberBotId"
           WHERE t.id = $1"#,
    )
    .bind(thread_id)
    .fetch_optional(&mut *tx)
    .await?;
    let Some(row) = row else {
        return Ok(false);
    };
    let shared_mode: Option<String> = row.try_get("shared_mode")?;
    let member_mode: Option<String> = row.try_get("member_mode")?;
    let has_shared: bool = row.try_get("has_shared")?;
    let has_member: bool = row.try_get("has_member")?;
    if has_shared && shared_mode.as_deref() == Some("private") {
        return Ok(false);
    }
    if has_member && member_mode.as_deref() == Some("shared") {
        return Ok(false);
    }
    Ok(true)
}

/// Resolve a routine's home chat (TS `routineHomeThreadId`), with
/// the routine's thread included, creating an eligible member
/// thread when none exists (TS `ensureMemberThread`).
pub(super) async fn home_thread_for_routine(
    conn: &mut PgConnection,
    routine: &RoutineRecord,
) -> Result<Option<String>> {
    home_thread_for_named(
        conn,
        &routine.space_id,
        &routine.bot_id,
        &routine.user_id,
        routine.member_user_id.as_deref(),
        routine.thread_id.as_deref(),
    )
    .await
}

/// The named form of [`home_thread_for_routine`] (TS reads the
/// routine's fields piecemeal at each call site).
pub(super) async fn home_thread_for_named(
    conn: &mut PgConnection,
    space_id: &str,
    bot_id: &str,
    user_id: &str,
    member_user_id: Option<&str>,
    thread_id: Option<&str>,
) -> Result<Option<String>> {
    let row = sqlx::query(
        r#"SELECT b."conversationMode" AS mode,
                  EXISTS (
                      SELECT FROM space_members m JOIN "user" u ON u.id = m."userId"
                      WHERE m."spaceId" = $1 AND u.id = $3 AND u."deactivatedAt" IS NULL
                  ) AS member_exists
           FROM bots b WHERE b.id = $2 AND b."spaceId" = $1"#,
    )
    .bind(space_id)
    .bind(bot_id)
    .bind(user_id)
    .fetch_optional(&mut *conn)
    .await?;
    let Some(row) = row else {
        return Ok(None);
    };
    let mode: String = column(&row, "mode")?;
    let member_exists: bool = column(&row, "member_exists")?;
    let member_home =
        mode == "private" && member_user_id.is_none_or(|member| member == user_id) && member_exists;
    let mut home: Option<String> = sqlx::query_scalar(
        r#"SELECT t.id FROM threads t
           WHERE t."spaceId" = $1 AND t."externalConversationId" IS NULL AND (
               (t.id = $4 AND $6::text IS NULL
                 AND t."botId" IS NULL AND t."memberBotId" IS NULL AND t."memberUserId" IS NULL
                 AND EXISTS (
                     SELECT FROM chat_groups g JOIN chat_group_members gm ON gm."groupId" = g.id
                     WHERE g.id = t."groupId" AND g."spaceId" = $1
                       AND g."archivedAt" IS NULL AND gm."botId" = $2
                 ))
               OR (t."groupId" IS NULL AND (
                   ($5 = 'shared' AND $6::text IS NULL
                     AND t."botId" = $2 AND t."memberBotId" IS NULL AND t."memberUserId" IS NULL)
                   OR ($5 = 'private' AND t."botId" IS NULL
                       AND t."memberBotId" = $2 AND t."memberUserId" = $3
                       AND ($6::text IS NULL OR $6 = $3))
               ))
           )
           ORDER BY (t.id = $4) DESC NULLS LAST, t.id LIMIT 1"#,
    )
    .bind(space_id)
    .bind(bot_id)
    .bind(user_id)
    .bind(thread_id)
    .bind(&mode)
    .bind(member_user_id)
    .fetch_optional(&mut *conn)
    .await?;
    if home.is_none() && member_home {
        home = ensure_routine_member_thread(conn, space_id, bot_id, user_id).await?;
    }
    Ok(home)
}

pub(super) async fn ensure_routine_member_thread(
    conn: &mut PgConnection,
    space_id: &str,
    bot_id: &str,
    user_id: &str,
) -> Result<Option<String>> {
    sqlx::query(
        r#"INSERT INTO threads (id, "spaceId", "memberBotId", "memberUserId", "userId")
           SELECT 'thread-' || gen_random_uuid(), $1, $2, $3, $3
           WHERE EXISTS (
               SELECT FROM space_members m JOIN "user" u ON u.id = m."userId"
               WHERE m."spaceId" = $1 AND u.id = $3 AND u."deactivatedAt" IS NULL
           )
           ON CONFLICT ("memberBotId", "memberUserId") DO NOTHING"#,
    )
    .bind(space_id)
    .bind(bot_id)
    .bind(user_id)
    .execute(&mut *conn)
    .await
    .map_err(DbError::from)?;
    // A send or another routine may have created the chat first.
    sqlx::query_scalar(
        r#"SELECT id FROM threads WHERE "spaceId" = $1 AND "memberBotId" = $2
             AND "memberUserId" = $3 AND "botId" IS NULL AND "groupId" IS NULL
             AND "externalConversationId" IS NULL"#,
    )
    .bind(space_id)
    .bind(bot_id)
    .bind(user_id)
    .fetch_optional(conn)
    .await
    .map_err(DbError::from)
}
