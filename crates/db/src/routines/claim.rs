use chrono::{DateTime, Utc};
use sqlx::{PgConnection, postgres::PgRow};

use super::{
    DueFire, RoutineClaimOutcome, RoutineRecord, RoutineRepository, log_unreadable_routine,
    next_run_at_ms, record_from_row, timer_nonce,
};
use crate::error::{DbError, Result};
use crate::pg_row::column;
use crate::pg_timestamp::{from_epoch_millis, optional_utc_timestamp, utc_timestamp};

struct DueRoutine {
    routine: RoutineRecord,
    scheduled_at: DateTime<Utc>,
    ends_at: Option<DateTime<Utc>>,
    member_home: bool,
    thread_id: Option<String>,
}

impl DueRoutine {
    fn decode(row: &PgRow) -> Result<Self> {
        Ok(Self {
            routine: record_from_row(row)?,
            scheduled_at: utc_timestamp(row, "nextRunAt")?,
            ends_at: optional_utc_timestamp(row, "endsAt")?,
            member_home: column(row, "member_home")?,
            thread_id: column(row, "thread_id")?,
        })
    }
}

async fn read_due_routines(
    conn: &mut PgConnection,
    now_dt: DateTime<Utc>,
    limit: i64,
) -> Result<Vec<DueRoutine>> {
    let mut selected = Vec::new();
    let mut seen = Vec::new();
    let mut remaining = limit;
    loop {
        let rows = sqlx::query(include_str!("../routine_claim.sql"))
            .bind(now_dt)
            .bind(remaining)
            .bind(&seen)
            .fetch_all(&mut *conn)
            .await?;
        let fetched = rows.len() as i64;
        for row in rows {
            let id: String = column(&row, "id")?;
            match DueRoutine::decode(&row) {
                Ok(due) => selected.push(due),
                Err(_) => log_unreadable_routine(&id),
            }
            seen.push(id);
        }
        if fetched < remaining || selected.len() as i64 >= limit {
            break;
        }
        remaining = limit - selected.len() as i64;
    }
    // Lock member homes in the same order even when unreadable rows required another batch.
    selected.sort_by(|a, b| {
        (
            &a.routine.bot_id,
            &a.routine.user_id,
            a.scheduled_at,
            &a.routine.id,
        )
            .cmp(&(
                &b.routine.bot_id,
                &b.routine.user_id,
                b.scheduled_at,
                &b.routine.id,
            ))
    });
    Ok(selected)
}

impl RoutineRepository {
    /// Claim every due routine once (H7 slice 2; TS `wakeRoutine` fenced
    /// claim in `run-routines.ts`): in one transaction, lock due active rows
    /// `FOR UPDATE SKIP LOCKED` (due first, then id), advance each schedule
    /// to its successor occurrence, stamp `lastRunAt`, and commit the
    /// occurrence's task + run (timer nonce `routine-timer:<id>:<slot>`)
    /// plus the worker's `rakazo_runs` mirror and queue wake. The
    /// row lock is the fence TS gets from its `updateMany` predicate
    /// (active + `nextRunAt` still naming the slot + ends unchanged),
    /// extended with its bot-not-archived and space-not-paused guards.
    /// A slot past `endsAt` deactivates without firing; a successor past
    /// `endsAt` (`runBeforeEnd`) leaves a recurring routine active with no
    /// next fire (TS `routineEnded` terminal shape), while a spent
    /// one-shot deactivates. Rows without any thread are skipped in place.
    pub async fn claim_due(&self, now_ms: i64, limit: i64) -> Result<RoutineClaimOutcome> {
        let now_dt = from_epoch_millis(now_ms)?;
        self.ensure_runs_schema().await?;
        // S5: the claim reads RLS tables (routines, spaces) and writes
        // the rakazo_runs mirror; as the runtime login a bare
        // transaction sees nothing, so the claim runs as a system
        // transaction (every query still names its space/user).
        let mut tx = crate::system_tx::begin(
            &self.pool,
            "claim due routine fires",
            crate::system_tx::Isolation::ReadCommitted,
        )
        .await?;
        let rows = read_due_routines(&mut tx, now_dt, limit).await?;
        let mut outcome = RoutineClaimOutcome::default();
        for due in rows {
            let DueRoutine {
                routine,
                scheduled_at,
                ends_at,
                member_home,
                mut thread_id,
            } = due;
            let RoutineRecord {
                id: routine_id,
                space_id,
                bot_id,
                user_id,
                crons,
                timezone,
                ends_at_ms: ends_ms,
                prompt,
                model_provider,
                model_id,
                thinking_level,
                watch,
                ..
            } = routine;
            let scheduled_ms = scheduled_at.timestamp_millis();
            if ends_at.is_some_and(|ends| scheduled_at > ends) {
                sqlx::query(
                    r#"UPDATE routines SET active = false, "nextRunAt" = NULL, "updatedAt" = $2 WHERE id = $1"#,
                )
                .bind(&routine_id)
                .bind(now_dt)
                .execute(&mut *tx)
                .await
                .map_err(DbError::from)?;
                outcome.skipped_past_end += 1;
                continue;
            }
            if thread_id.is_none() && member_home {
                thread_id =
                    ensure_routine_member_thread(&mut tx, &space_id, &bot_id, &user_id).await?;
            }
            let Some(thread_id) = thread_id else {
                outcome.skipped_no_thread += 1;
                continue;
            };
            let cron_refs: Vec<&str> = crons.iter().map(String::as_str).collect();
            let one_shot_only = rakazo_core::routines::is_one_shot_routine_crons(&cron_refs);
            let raw_next = next_run_at_ms(&crons, &timezone, scheduled_ms, now_ms);
            let successor = raw_next.filter(|next| ends_ms.is_none_or(|ends| *next <= ends));
            let last_run_before_end =
                ends_ms.is_some() && raw_next.is_some() && successor.is_none() && !one_shot_only;
            let active_next = successor.is_some() || last_run_before_end;
            // Per-fire savepoint: a space paused after selection makes
            // the runs insert raise RKZ01; rolling back to here undoes
            // the schedule advance too, so the routine stays due and
            // no attempt is consumed.
            sqlx::query("SAVEPOINT claim_fire")
                .execute(&mut *tx)
                .await
                .map_err(DbError::from)?;
            let advanced = sqlx::query(
                r#"UPDATE routines
                   SET "lastRunAt" = $2, "nextRunAt" = $3, active = $4, "updatedAt" = $5
                   WHERE id = $1 AND "nextRunAt" = $6"#,
            )
            .bind(&routine_id)
            .bind(now_dt)
            .bind(successor.map(from_epoch_millis).transpose()?)
            .bind(active_next)
            .bind(now_dt)
            .bind(scheduled_at)
            .execute(&mut *tx)
            .await?;
            if advanced.rows_affected() != 1 {
                return Err(
                    sqlx::Error::Protocol("locked routine did not advance".to_owned()).into(),
                );
            }
            let nonce = if watch.as_ref().is_none_or(serde_json::Value::is_null) && !one_shot_only {
                Some(timer_nonce(&routine_id, scheduled_ms)?)
            } else {
                None
            };
            let run_id = format!("run-routine-{routine_id}-{scheduled_ms}");
            let task_id = format!("task-{run_id}");
            let sealed_task_prompt = self
                .seal_task_prompt(&space_id, &task_id, &thread_id, &prompt)
                .await?;
            sqlx::query(
                r#"INSERT INTO tasks (id, "spaceId", "botId", "threadId", "userId", prompt, status, "createdAt", "updatedAt")
                   VALUES ($1,$2,$3,$4,$5,$6,'queued',$7,$8)
                   ON CONFLICT (id) DO NOTHING"#,
            )
            .bind(&task_id)
            .bind(&space_id)
            .bind(&bot_id)
            .bind(&thread_id)
            .bind(&user_id)
            .bind(&sealed_task_prompt)
            .bind(now_dt)
            .bind(now_dt)
            .execute(&mut *tx)
            .await
            .map_err(DbError::from)?;
            let inserted = sqlx::query_scalar::<_, String>(
                r#"INSERT INTO runs (id, "spaceId", "botId", "threadId", "taskId", "userId", status, trigger,
                     "modelProvider", "modelId", "thinkingLevel", "clientNonce", "routineId", "createdAt", "updatedAt")
                   VALUES ($1,$2,$3,$4,$5,$6,'queued','routine',$7,$8,$9,$10,$11,$12,$13)
                   ON CONFLICT ("spaceId", "clientNonce") DO NOTHING
                   RETURNING id"#,
            )
            .bind(&run_id)
            .bind(&space_id)
            .bind(&bot_id)
            .bind(&thread_id)
            .bind(&task_id)
            .bind(&user_id)
            .bind(&model_provider)
            .bind(&model_id)
            .bind(&thinking_level)
            .bind(&nonce)
            .bind(&routine_id)
            .bind(now_dt)
            .bind(now_dt)
            .fetch_optional(&mut *tx)
            .await;
            let inserted = match inserted {
                Ok(inserted) => inserted,
                Err(error) if crate::error::is_space_paused(&error) => {
                    sqlx::query("ROLLBACK TO SAVEPOINT claim_fire")
                        .execute(&mut *tx)
                        .await
                        .map_err(DbError::from)?;
                    sqlx::query("RELEASE SAVEPOINT claim_fire")
                        .execute(&mut *tx)
                        .await
                        .map_err(DbError::from)?;
                    outcome.skipped_paused += 1;
                    continue;
                }
                Err(error) => return Err(error.into()),
            };
            // Nonce replay (a racing claim already fired this slot):
            // resolve the winner so the caller wakes that run.
            let fired_run_id = match inserted {
                Some(id) => id,
                None => {
                    sqlx::query_scalar::<_, String>(
                        r#"SELECT id FROM runs WHERE "spaceId" = $1 AND "clientNonce" = $2"#,
                    )
                    .bind(&space_id)
                    .bind(&nonce)
                    .fetch_one(&mut *tx)
                    .await?
                }
            };
            self.insert_run_mirror(&mut tx, &fired_run_id, &prompt)
                .await?;
            crate::PgJobQueue::enqueue_in(
                &mut tx,
                &crate::Job {
                    name: "run.continue".to_owned(),
                    payload: serde_json::json!({"runId": fired_run_id}),
                    queue_name: None,
                    available_at: None,
                    max_attempts: None,
                    replace_key: Some(format!("run:{fired_run_id}")),
                },
            )
            .await?;
            sqlx::query("RELEASE SAVEPOINT claim_fire")
                .execute(&mut *tx)
                .await
                .map_err(DbError::from)?;
            outcome.fires.push(DueFire {
                routine_id,
                run_id: fired_run_id,
                scheduled_for_ms: scheduled_ms,
                next_run_at_ms: successor,
            });
        }
        outcome.fires.sort_by(|a, b| {
            (a.scheduled_for_ms, &a.routine_id).cmp(&(b.scheduled_for_ms, &b.routine_id))
        });
        tx.commit().await.map_err(DbError::from)?;
        Ok(outcome)
    }
}

pub(super) async fn ensure_routine_member_thread(
    conn: &mut sqlx::PgConnection,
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
