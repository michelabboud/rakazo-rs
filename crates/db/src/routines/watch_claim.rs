//! MEM-20: the conditional writes behind one watch check and the
//! scan that hands due watch routines to the worker. TS sources:
//! `tickRoutineWatch`'s updateMany predicates in
//! `routine-watch.ts`, the claim/firing transaction in
//! `run-routines.ts`, `endWatchPastItsEnd` in `routine-end.ts`,
//! and `postRoutineWatchMessage` / `postRoutineNotice`.
//!
//! The check itself runs outside any transaction (worker side);
//! every write here repeats the slot predicate — same id, same
//! owner, active, `nextRunAt` still the slot — so a result whose
//! slot moved during the check is thrown away.

use chrono::Utc;
use serde_json::Value as JsonValue;

use super::{RoutineRecord, RoutineRepository, record_from_row};
use crate::error::Result;
use crate::pg_row::column;
use crate::pg_timestamp::from_epoch_millis;

/// One due watch routine, with its home chat resolved the way the
/// cron claim resolves it.
#[derive(Clone, Debug)]
pub struct WatchDue {
    pub routine: RoutineRecord,
    pub scheduled_at_ms: i64,
    pub thread_id: Option<String>,
    /// T2: files/command checks are off for a private bot's shared
    /// computer (every chat of a private bot, and member chats of a
    /// shared bot) — the check pauses without starting anything.
    pub shared_computer_off: bool,
}

/// One computer row as a files/command check sees it (MEM-26 C1).
#[derive(Clone, Debug, PartialEq)]
pub struct WatchComputerRow {
    pub bot_id: String,
    pub computer_id: String,
    pub kind: String,
    pub scope: String,
    pub provider_ref: Option<String>,
    pub home_key: Option<String>,
    pub state: String,
    pub conversation_mode: String,
}

/// The outcome of ending a watch past its end (F1): deleted when no
/// run of it is active, else only its next date cleared.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EndOutcome {
    Deleted,
    Stopped,
    Missed,
}

/// The outcome of firing a changed watch.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FireOutcome {
    Fired(String),
    /// The slot predicate no longer matched: another writer moved first.
    Missed,
    /// A changed MCP state whose server the owner no longer
    /// authorizes: the whole claim rolls back, the slot stays due.
    Unauthorized,
}

/// A session advisory lock on one routine's watch slot (MEM-20
/// T4): two workers never check the same slot at once. The holder
/// must call [`WatchSlotLock::unlock`] or the lock rides the
/// connection back into the pool still held.
pub struct WatchSlotLock {
    conn: sqlx::pool::PoolConnection<sqlx::Postgres>,
    routine_id: String,
}

impl WatchSlotLock {
    pub async fn unlock(self) -> Result<()> {
        let mut conn = self.conn;
        sqlx::query("SELECT pg_advisory_unlock(hashtext('rakazo-watch'), hashtext($1))")
            .bind(&self.routine_id)
            .execute(&mut *conn)
            .await?;
        Ok(())
    }
}

const DUE_WATCH_SQL: &str = r#"
SELECT r.*,
       own.eligible AS member_home,
       home.id AS thread_id,
       COALESCE(b."conversationMode" <> 'private' AND home."memberUserId" IS NOT NULL, false) AS member_chat,
       COALESCE(b."conversationMode" = 'private' AND r."memberUserId" IS NULL, false) AS private_no_member
FROM routines r
JOIN bots b ON b.id = r."botId" AND b."spaceId" = r."spaceId" AND b."archivedAt" IS NULL
JOIN spaces s ON s.id = r."spaceId" AND s."pausedAt" IS NULL AND s."deletingAt" IS NULL
CROSS JOIN LATERAL (
    SELECT b."conversationMode" = 'private'
        AND (r."memberUserId" IS NULL OR r."memberUserId" = r."userId")
        AND EXISTS (
            SELECT FROM space_members m JOIN "user" u ON u.id = m."userId"
            WHERE m."spaceId" = r."spaceId" AND u.id = r."userId" AND u."deactivatedAt" IS NULL
        ) AS eligible
) own
LEFT JOIN LATERAL (
    SELECT t.id, t."memberUserId" FROM threads t
    WHERE t."spaceId" = r."spaceId" AND t."externalConversationId" IS NULL AND (
        (t.id = r."threadId" AND r."memberUserId" IS NULL
          AND t."botId" IS NULL AND t."memberBotId" IS NULL AND t."memberUserId" IS NULL
          AND EXISTS (
              SELECT FROM chat_groups g JOIN chat_group_members gm ON gm."groupId" = g.id
              WHERE g.id = t."groupId" AND g."spaceId" = r."spaceId"
                AND g."archivedAt" IS NULL AND gm."botId" = b.id
          ))
        OR (t."groupId" IS NULL AND (
            (b."conversationMode" = 'shared' AND r."memberUserId" IS NULL
                AND t."botId" = b.id AND t."memberBotId" IS NULL AND t."memberUserId" IS NULL)
            OR (b."conversationMode" = 'private' AND t."botId" IS NULL
                AND t."memberBotId" = b.id AND t."memberUserId" = r."userId"
                AND (r."memberUserId" IS NULL OR r."memberUserId" = r."userId"))
        ))
    )
    ORDER BY (t.id = r."threadId") DESC NULLS LAST, t.id LIMIT 1
) home ON true
WHERE r.active AND r.watch IS NOT NULL AND r."nextRunAt" IS NOT NULL AND r."nextRunAt" <= $1
ORDER BY r."nextRunAt" ASC, r.id ASC
LIMIT $2
"#;

impl RoutineRepository {
    /// Try to take one routine's watch-slot lock without blocking.
    pub async fn try_lock_watch_slot(&self, routine_id: &str) -> Result<Option<WatchSlotLock>> {
        let mut conn = self.pool.acquire().await?;
        let locked: bool =
            sqlx::query_scalar("SELECT pg_try_advisory_lock(hashtext('rakazo-watch'), hashtext($1))")
                .bind(routine_id)
                .fetch_one(&mut *conn)
                .await?;
        if locked {
            Ok(Some(WatchSlotLock {
                conn,
                routine_id: routine_id.to_owned(),
            }))
        } else {
            Ok(None)
        }
    }

    /// Due watch routines for one tick, home chats resolved (and a
    /// missing member home created, as the cron claim does).
    pub async fn due_watches(&self, now_ms: i64, limit: i64) -> Result<Vec<WatchDue>> {
        let now_dt = from_epoch_millis(now_ms)?;
        let mut tx = crate::system_tx::begin(
            &self.pool,
            "claim due watch routines",
            crate::system_tx::Isolation::ReadCommitted,
        )
        .await?;
        let rows = sqlx::query(DUE_WATCH_SQL)
            .bind(now_dt)
            .bind(limit)
            .fetch_all(&mut *tx)
            .await?;
        let mut due = Vec::new();
        for row in rows {
            let routine = record_from_row(&row)?;
            let scheduled_at_ms = crate::pg_timestamp::utc_timestamp(&row, "nextRunAt")?
                .timestamp_millis();
            let member_home: bool = column(&row, "member_home")?;
            let member_chat: bool = column(&row, "member_chat")?;
            let private_no_member: bool = column(&row, "private_no_member")?;
            let mut thread_id: Option<String> = column(&row, "thread_id")?;
            if thread_id.is_none() && member_home {
                thread_id = super::claim::ensure_routine_member_thread(
                    &mut tx,
                    &routine.space_id,
                    &routine.bot_id,
                    &routine.user_id,
                )
                .await?;
            }
            due.push(WatchDue {
                // TS run-routines: a private bot's shared computer is
                // off exactly when the routine has no member; a
                // shared bot's is off in member chats.
                shared_computer_off: private_no_member || member_chat,
                routine,
                scheduled_at_ms,
                thread_id,
            });
        }
        tx.commit().await?;
        Ok(due)
    }

    /// The bot's own computer row with the bot's conversation mode
    /// (MEM-26 C1's shared side).
    pub async fn watch_bot_computer(
        &self,
        bot_id: &str,
    ) -> Result<Option<WatchComputerRow>> {
        let row = sqlx::query(
            r#"SELECT b."conversationMode" AS mode, c.id AS computer_id, c.kind, c.scope,
                      c."providerRef" AS provider_ref, c."homeKey" AS home_key, c.state
               FROM bots b JOIN computers c ON c.id = b."computerId"
               WHERE b.id = $1"#,
        )
        .bind(bot_id)
        .fetch_optional(&self.pool)
        .await?;
        Ok(match row {
            Some(row) => Some(watch_computer_row(&row, bot_id)?),
            None => None,
        })
    }

    /// The member's own computer for a private bot (scope key
    /// `member:<bot>:<user>`), when one was made. Creation on first
    /// use is TOOL-20's ensure path; until it lands a routine whose
    /// member has none reads as no computer (recorded seam).
    pub async fn watch_member_computer(
        &self,
        bot_id: &str,
        user_id: &str,
    ) -> Result<Option<WatchComputerRow>> {
        let row = sqlx::query(
            r#"SELECT 'private' AS mode, id AS computer_id, kind, scope,
                      "providerRef" AS provider_ref, "homeKey" AS home_key, state
               FROM computers WHERE "scopeKey" = $1"#,
        )
        .bind(format!("member:{bot_id}:{user_id}"))
        .fetch_optional(&self.pool)
        .await?;
        Ok(match row {
            Some(row) => Some(watch_computer_row(&row, bot_id)?),
            None => None,
        })
    }

    /// T5 retry write: move the next check, and record the failure
    /// where the kind records retries (state `Some`).
    pub async fn apply_watch_retry(
        &self,
        routine_id: &str,
        user_id: &str,
        slot_ms: i64,
        retry_at_ms: i64,
        state: Option<&JsonValue>,
    ) -> Result<bool> {
        let slot = from_epoch_millis(slot_ms)?;
        let retry_at = from_epoch_millis(retry_at_ms)?;
        let mut tx = crate::system_tx::begin(&self.pool, "watch retry", crate::system_tx::Isolation::ReadCommitted).await?;
        let applied = sqlx::query(
            r#"UPDATE routines
               SET "nextRunAt" = $4,
                   "watchState" = COALESCE($5::jsonb, "watchState"),
                   "updatedAt" = now()
               WHERE id = $1 AND "userId" = $2 AND active AND "nextRunAt" = $3"#,
        )
        .bind(routine_id)
        .bind(user_id)
        .bind(slot)
        .bind(retry_at)
        .bind(state.map(|state| state.to_string()))
        .execute(&mut *tx)
        .await?
        .rows_affected()
        == 1;
        tx.commit().await?;
        Ok(applied)
    }

    /// T6 pause write: deactivate, clear the next check, record the
    /// failed state.
    pub async fn apply_watch_pause(
        &self,
        routine_id: &str,
        user_id: &str,
        slot_ms: i64,
        state: &JsonValue,
    ) -> Result<bool> {
        let slot = from_epoch_millis(slot_ms)?;
        let mut tx = crate::system_tx::begin(&self.pool, "watch pause", crate::system_tx::Isolation::ReadCommitted).await?;
        let applied = sqlx::query(
            r#"UPDATE routines
               SET active = false, "nextRunAt" = NULL, "watchState" = $4::jsonb, "updatedAt" = now()
               WHERE id = $1 AND "userId" = $2 AND active AND "nextRunAt" = $3"#,
        )
        .bind(routine_id)
        .bind(user_id)
        .bind(slot)
        .bind(state.to_string())
        .execute(&mut *tx)
        .await?
        .rows_affected()
        == 1;
        tx.commit().await?;
        Ok(applied)
    }

    /// T10 quiet write: the next check date and the new state.
    pub async fn apply_watch_unchanged(
        &self,
        routine_id: &str,
        user_id: &str,
        slot_ms: i64,
        next_ms: i64,
        state: &JsonValue,
    ) -> Result<bool> {
        let slot = from_epoch_millis(slot_ms)?;
        let next = from_epoch_millis(next_ms)?;
        let mut tx = crate::system_tx::begin(&self.pool, "watch unchanged", crate::system_tx::Isolation::ReadCommitted).await?;
        let applied = sqlx::query(
            r#"UPDATE routines
               SET "nextRunAt" = $4, "watchState" = $5::jsonb, "updatedAt" = now()
               WHERE id = $1 AND "userId" = $2 AND active AND "nextRunAt" = $3"#,
        )
        .bind(routine_id)
        .bind(user_id)
        .bind(slot)
        .bind(next)
        .bind(state.to_string())
        .execute(&mut *tx)
        .await?
        .rows_affected()
        == 1;
        tx.commit().await?;
        Ok(applied)
    }

    /// F1 for watches: delete the routine past its end when no run
    /// of it is active, else only clear its next date.
    pub async fn end_watch_past_end(
        &self,
        routine_id: &str,
        user_id: &str,
        slot_ms: i64,
        ends_ms: i64,
    ) -> Result<EndOutcome> {
        let slot = from_epoch_millis(slot_ms)?;
        let ends = from_epoch_millis(ends_ms)?;
        let mut tx = crate::system_tx::begin(&self.pool, "watch end", crate::system_tx::Isolation::ReadCommitted).await?;
        let deleted = sqlx::query(
            r#"DELETE FROM routines r
               WHERE r.id = $1 AND r."userId" = $2 AND r.active AND r."nextRunAt" = $3
                 AND r."endsAt" = $4
                 AND NOT EXISTS (
                     SELECT 1 FROM runs run
                     WHERE run."routineId" = r.id
                       AND run.status = ANY($5::text[])
                 )"#,
        )
        .bind(routine_id)
        .bind(user_id)
        .bind(slot)
        .bind(ends)
        .bind(ACTIVE_RUN_STATUS_TEXTS)
        .execute(&mut *tx)
        .await?
        .rows_affected()
            == 1;
        if deleted {
            tx.commit().await?;
            return Ok(EndOutcome::Deleted);
        }
        let stopped = sqlx::query(
            r#"UPDATE routines
               SET "nextRunAt" = NULL, "updatedAt" = now()
               WHERE id = $1 AND "userId" = $2 AND active AND "nextRunAt" = $3 AND "endsAt" = $4"#,
        )
        .bind(routine_id)
        .bind(user_id)
        .bind(slot)
        .bind(ends)
        .execute(&mut *tx)
        .await?
        .rows_affected()
            == 1;
        tx.commit().await?;
        Ok(if stopped {
            EndOutcome::Stopped
        } else {
            EndOutcome::Missed
        })
    }

    /// T11 changed firing: advance the schedule and write the state
    /// in the same statement, then commit the occurrence's task and
    /// run (prompt plus the change note, no nonce) and its
    /// `run.continue` wake in one transaction — the cron claim's
    /// shape with the watch's state and note.
    #[allow(clippy::too_many_arguments)]
    pub async fn fire_watch_change(
        &self,
        routine_id: &str,
        user_id: &str,
        thread_id: &str,
        slot_ms: i64,
        ends_ms: Option<i64>,
        next_ms: Option<i64>,
        active_next: bool,
        state: &JsonValue,
        note: &str,
        mcp_authorized: Option<bool>,
    ) -> Result<FireOutcome> {
        let slot = from_epoch_millis(slot_ms)?;
        let ends = ends_ms.map(from_epoch_millis).transpose()?;
        let next = next_ms.map(from_epoch_millis).transpose()?;
        let now = Utc::now();
        let mut tx = crate::system_tx::begin(&self.pool, "watch fire", crate::system_tx::Isolation::ReadCommitted).await?;
        let advanced = sqlx::query(
            r#"UPDATE routines
               SET "lastRunAt" = $5, "nextRunAt" = $6, active = $7, "watchState" = $8::jsonb,
                   "updatedAt" = $5
               WHERE id = $1 AND "userId" = $2 AND active AND "nextRunAt" = $3
                 AND "endsAt" IS NOT DISTINCT FROM $4"#,
        )
        .bind(routine_id)
        .bind(user_id)
        .bind(slot)
        .bind(ends)
        .bind(now)
        .bind(next)
        .bind(active_next)
        .bind(state.to_string())
        .execute(&mut *tx)
        .await?
        .rows_affected()
            == 1;
        if !advanced {
            tx.commit().await?;
            return Ok(FireOutcome::Missed);
        }
        if mcp_authorized == Some(false) {
            tx.rollback().await?;
            return Ok(FireOutcome::Unauthorized);
        }
        // Prompt and model as committed when it fired (TS re-reads
        // under the claim; an edit mid-check must not pair with the
        // newer model).
        let current = sqlx::query(
            r#"SELECT prompt, "spaceId", "botId", "modelProvider", "modelId", "thinkingLevel"
               FROM routines WHERE id = $1"#,
        )
        .bind(routine_id)
        .fetch_one(&mut *tx)
        .await?;
        let prompt: String = column(&current, "prompt")?;
        let space_id: String = column(&current, "spaceId")?;
        let bot_id: String = column(&current, "botId")?;
        let model_provider: Option<String> = column(&current, "modelProvider")?;
        let model_id: Option<String> = column(&current, "modelId")?;
        let thinking_level: Option<String> = column(&current, "thinkingLevel")?;
        let run_id = format!("run-routine-{routine_id}-{slot_ms}");
        let task_id = format!("task-{run_id}");
        let full_prompt = format!("{prompt}{note}");
        let sealed_task_prompt = self
            .seal_task_prompt(&space_id, &task_id, thread_id, &full_prompt)
            .await?;
        sqlx::query(
            r#"INSERT INTO tasks (id, "spaceId", "botId", "threadId", "userId", prompt, status, "createdAt", "updatedAt")
               VALUES ($1,$2,$3,$4,$5,$6,'queued',$7,$8)
               ON CONFLICT (id) DO NOTHING"#,
        )
        .bind(&task_id)
        .bind(&space_id)
        .bind(&bot_id)
        .bind(thread_id)
        .bind(user_id)
        .bind(&sealed_task_prompt)
        .bind(now)
        .bind(now)
        .execute(&mut *tx)
        .await?;
        let inserted = sqlx::query_scalar::<_, String>(
            r#"INSERT INTO runs (id, "spaceId", "botId", "threadId", "taskId", "userId", status, trigger,
                 "modelProvider", "modelId", "thinkingLevel", "clientNonce", "routineId", "createdAt", "updatedAt")
               VALUES ($1,$2,$3,$4,$5,$6,'queued','routine',$7,$8,$9,NULL,$10,$11,$12)
               ON CONFLICT (id) DO NOTHING
               RETURNING id"#,
        )
        .bind(&run_id)
        .bind(&space_id)
        .bind(&bot_id)
        .bind(thread_id)
        .bind(&task_id)
        .bind(user_id)
        .bind(&model_provider)
        .bind(&model_id)
        .bind(&thinking_level)
        .bind(routine_id)
        .bind(now)
        .bind(now)
        .fetch_optional(&mut *tx)
        .await?;
        let fired_run_id = match inserted {
            Some(id) => id,
            None => {
                sqlx::query_scalar::<_, String>("SELECT id FROM runs WHERE id = $1")
                    .bind(&run_id)
                    .fetch_one(&mut *tx)
                    .await?
            }
        };
        self.insert_run_mirror(&mut tx, &fired_run_id, &full_prompt)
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
        Ok(FireOutcome::Fired(fired_run_id))
    }

    /// One line in the routine's thread without a model run
    /// (TS `postRoutineWatchMessage` / `postRoutineNotice`): the
    /// message and its event commit together under the thread lock,
    /// the realtime signal rides after. Best effort is the caller's
    /// (`let _ =`); failures never throw into the tick.
    pub async fn post_watch_line(
        &self,
        space_id: &str,
        thread_id: &str,
        bot_id: &str,
        role: &str,
        blocks: &JsonValue,
    ) -> Result<()> {
        let mut tx = crate::system_tx::begin(
            &self.pool,
            "post watch line",
            crate::system_tx::Isolation::ReadCommitted,
        )
        .await?;
        sqlx::query("SELECT 1 FROM threads WHERE id = $1 FOR NO KEY UPDATE")
            .bind(thread_id)
            .execute(&mut *tx)
            .await?;
        let message_id: String = sqlx::query_scalar(
            "SELECT 'msg-' || gen_random_uuid()::text",
        )
        .fetch_one(&mut *tx)
        .await?;
        let key = self.sealing_key(space_id).await?;
        let stored_blocks = match &key {
            Some(key) => rakazo_auth::content_rows::seal_message_blocks(
                key,
                &rakazo_auth::content_crypto::ContentLocation {
                    table: "messages".to_owned(),
                    column: "blocks".to_string(),
                    row_id: message_id.clone(),
                    owner: thread_id.to_owned(),
                },
                blocks,
            ),
            None => blocks.clone(),
        };
        sqlx::query(
            r#"INSERT INTO messages (id, "threadId", seq, role, blocks, "botId", "createdAt")
               SELECT $1, $2,
                      (SELECT COALESCE(MAX(seq), 0) + 1 FROM messages WHERE "threadId" = $2),
                      $3, $4::jsonb, $5, statement_timestamp()"#,
        )
        .bind(&message_id)
        .bind(thread_id)
        .bind(role)
        .bind(stored_blocks.to_string())
        .bind(bot_id)
        .execute(&mut *tx)
        .await?;
        let event_seq = crate::chat_blocks::append_event_in(
            &mut tx,
            key.as_ref(),
            space_id,
            thread_id,
            bot_id,
            "thread.message.created",
            serde_json::json!({
                "messageId": message_id,
                "role": role,
                "blocks": blocks,
            }),
        )
        .await?;
        tx.commit().await?;
        crate::chat_blocks::notify_thread(&self.pool, thread_id, event_seq).await;
        Ok(())
    }
}

fn watch_computer_row(row: &sqlx::postgres::PgRow, bot_id: &str) -> Result<WatchComputerRow> {
    Ok(WatchComputerRow {
        bot_id: bot_id.to_owned(),
        computer_id: column(row, "computer_id")?,
        kind: column(row, "kind")?,
        scope: column(row, "scope")?,
        provider_ref: column(row, "provider_ref")?,
        home_key: column(row, "home_key")?,
        state: column(row, "state")?,
        conversation_mode: column(row, "mode")?,
    })
}

pub(super) const ACTIVE_RUN_STATUS_TEXTS: &[&str] = &[
    "queued",
    "leased",
    "running",
    "waiting_input",
    "waiting_takeover",
];
