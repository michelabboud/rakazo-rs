//! MEM-19 skip and end paths (W4, W5, F1, F2, F4).
//! TS sources: `skipOccurrence` and the archived-bot pause in
//! `run-routines.ts`, `endRoutinePastItsEnd` and
//! `deleteSpentRoutine` in `routine-end.ts`, and the `ended`
//! notice from `routine-notice.ts`.
//!
//! Every write repeats the slot predicate — same id, same owner,
//! active, `nextRunAt` still the slot — so a result whose slot
//! moved meanwhile is thrown away.

use serde_json::Value as JsonValue;

use super::claim::{home_thread_for_named, home_thread_for_routine};
use super::watch_claim::EndOutcome;
use super::{RoutineRepository, record_from_row};
use crate::error::Result;
use crate::pg_row::column;
use crate::pg_timestamp::from_epoch_millis;

/// TS `routineRepeats`: a watch repeats, or a cron schedule that is
/// not one-shot-only.
fn routine_repeats(crons: &[String], watching: bool) -> bool {
    if watching {
        return true;
    }
    if crons.is_empty() {
        return false;
    }
    let refs: Vec<&str> = crons.iter().map(String::as_str).collect();
    !rakazo_core::routines::is_one_shot_routine_crons(&refs)
}

struct SpentRoutineRow {
    active: bool,
    next_run_at_ms: Option<i64>,
    ends_at_ms: Option<i64>,
    crons: Vec<String>,
    watch: Option<JsonValue>,
    last_run_at_ms: Option<i64>,
    webhook_enabled: bool,
    github_enabled: bool,
    message_provider: Option<String>,
    email_senders: Option<String>,
    space_id: String,
    bot_id: String,
    thread_id: Option<String>,
    member_user_id: Option<String>,
    name: String,
}

impl RoutineRepository {
    /// W4: skip one occurrence of a routine whose owner is
    /// deactivated or which has no home chat. The schedule moves to
    /// `next_ms` (computed by the caller); with no successor the
    /// routine goes inactive. Returns whether the slot still
    /// matched (TS `skipOccurrence`).
    pub async fn skip_occurrence(
        &self,
        routine_id: &str,
        user_id: &str,
        slot_ms: i64,
        next_ms: Option<i64>,
    ) -> Result<bool> {
        let slot = from_epoch_millis(slot_ms)?;
        let next = next_ms.map(from_epoch_millis).transpose()?;
        let mut tx = crate::system_tx::begin(
            &self.pool,
            "skip routine occurrence",
            crate::system_tx::Isolation::ReadCommitted,
        )
        .await?;
        let applied = sqlx::query(
            r#"UPDATE routines
               SET "nextRunAt" = $4, active = active AND $4::timestamp(3) IS NOT NULL,
                   "updatedAt" = now()
               WHERE id = $1 AND "userId" = $2 AND active AND "nextRunAt" = $3"#,
        )
        .bind(routine_id)
        .bind(user_id)
        .bind(slot)
        .bind(next)
        .execute(&mut *tx)
        .await?
        .rows_affected()
            == 1;
        tx.commit().await?;
        Ok(applied)
    }

    /// W5: archiving a bot pauses its still-active routines
    /// (`active` false, no next date, `"resumeOnRestore"` true). The
    /// claim scan excludes archived bots, so this runs as its own
    /// statement per tick (TS `wakeRoutine`'s archived branch).
    /// Returns how many routines were paused.
    pub async fn pause_archived_bot_routines(&self, limit: i64) -> Result<u32> {
        let mut tx = crate::system_tx::begin(
            &self.pool,
            "pause routines of archived bots",
            crate::system_tx::Isolation::ReadCommitted,
        )
        .await?;
        let ids: Vec<String> = sqlx::query_scalar(
            r#"SELECT r.id FROM routines r
               JOIN bots b ON b.id = r."botId" AND b."spaceId" = r."spaceId"
               WHERE r.active AND b."archivedAt" IS NOT NULL
               ORDER BY r.id
               LIMIT $1"#,
        )
        .bind(limit)
        .fetch_all(&mut *tx)
        .await?;
        let mut paused = 0u32;
        for id in &ids {
            let done = sqlx::query(
                r#"UPDATE routines r
                   SET active = false, "nextRunAt" = NULL, "resumeOnRestore" = true,
                       "updatedAt" = now()
                   WHERE r.id = $1 AND r.active
                     AND EXISTS (SELECT 1 FROM bots b
                                 WHERE b.id = r."botId" AND b."spaceId" = r."spaceId"
                                   AND b."archivedAt" IS NOT NULL)"#,
            )
            .bind(id)
            .execute(&mut *tx)
            .await?
            .rows_affected();
            paused += done as u32;
        }
        tx.commit().await?;
        Ok(paused)
    }

    /// F1 (`endRoutinePastItsEnd`): a routine whose due occurrence
    /// lies past its end is deleted when no run of it is active,
    /// else only its next date is cleared. Deleted routines get
    /// the `routines` space signal and the `ended` notice; a merely
    /// stopped one gets the signal.
    pub async fn end_routine_past_end(
        &self,
        routine_id: &str,
        user_id: &str,
        slot_ms: i64,
        ends_ms: i64,
    ) -> Result<EndOutcome> {
        let slot = from_epoch_millis(slot_ms)?;
        let ends = from_epoch_millis(ends_ms)?;
        let mut tx = crate::system_tx::begin(
            &self.pool,
            "end routine past its end",
            crate::system_tx::Isolation::ReadCommitted,
        )
        .await?;
        // Read the row first: the announcement after a delete needs
        // its space, bot, name and home chat (TS announces from the
        // routine it already read).
        let row = sqlx::query(
            r#"SELECT r.*, b."webhookSecretId" AS webhook_secret_id
               FROM routines r
               LEFT JOIN bots b ON b.id = r."botId" AND b."spaceId" = r."spaceId"
               WHERE r.id = $1"#,
        )
        .bind(routine_id)
        .fetch_optional(&mut *tx)
        .await?;
        let Some(row) = row else {
            tx.commit().await?;
            return Ok(EndOutcome::Missed);
        };
        let routine = record_from_row(&row)?;
        let webhook_secret_id: Option<String> = column(&row, "webhook_secret_id")?;
        let home_thread_id = home_thread_for_routine(&mut tx, &routine).await?;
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
        .bind(super::watch_claim::ACTIVE_RUN_STATUS_TEXTS)
        .execute(&mut *tx)
        .await?
        .rows_affected()
            == 1;
        if !deleted {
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
            if stopped {
                self.publish_routines_changed(&routine.space_id).await;
                return Ok(EndOutcome::Stopped);
            }
            return Ok(EndOutcome::Missed);
        }
        tx.commit().await?;
        self.publish_routines_changed(&routine.space_id).await;
        self.post_ended_notice(
            &routine.space_id,
            &routine.bot_id,
            home_thread_id.as_deref(),
            &routine.name,
            routine.webhook_enabled && webhook_secret_id.is_some(),
        )
        .await;
        Ok(EndOutcome::Deleted)
    }

    /// F2 (`deleteSpentRoutine`): delete a routine with no next
    /// date that is either ended (an end date, still active, a
    /// repeating schedule) or, when `one_shots` is set, an inactive
    /// one-time routine that has run and carries no webhook,
    /// GitHub, chat or email trigger. Same owner and no active run
    /// required, the conditions repeated in the `DELETE`. Ended
    /// routines also get the notice; one-time ones only the signal.
    pub async fn delete_spent_routine(
        &self,
        space_id: &str,
        routine_id: &str,
        user_id: &str,
        one_shots: bool,
    ) -> Result<bool> {
        let mut tx = crate::system_tx::begin(
            &self.pool,
            "delete spent routine",
            crate::system_tx::Isolation::ReadCommitted,
        )
        .await?;
        let row = sqlx::query(
            r#"SELECT r.active, r."nextRunAt", r."endsAt", r.crons, r.watch,
                      r."lastRunAt", r."webhookEnabled", r."githubEnabled",
                      r."messageProvider", r."emailSenders", r."spaceId", r."botId",
                      r."threadId", r."memberUserId", r.name,
                      b."webhookSecretId" AS webhook_secret_id
               FROM routines r
               LEFT JOIN bots b ON b.id = r."botId" AND b."spaceId" = r."spaceId"
               WHERE r.id = $1"#,
        )
        .bind(routine_id)
        .fetch_optional(&mut *tx)
        .await?;
        let Some(row) = row else {
            tx.commit().await?;
            return Ok(false);
        };
        let webhook_secret_id: Option<String> = column(&row, "webhook_secret_id")?;
        let spent = SpentRoutineRow {
            active: column(&row, "active")?,
            next_run_at_ms: crate::pg_timestamp::optional_utc_timestamp(&row, "nextRunAt")?
                .map(|dt| dt.timestamp_millis()),
            ends_at_ms: crate::pg_timestamp::optional_utc_timestamp(&row, "endsAt")?
                .map(|dt| dt.timestamp_millis()),
            crons: column(&row, "crons")?,
            watch: column(&row, "watch")?,
            last_run_at_ms: crate::pg_timestamp::optional_utc_timestamp(&row, "lastRunAt")?
                .map(|dt| dt.timestamp_millis()),
            webhook_enabled: column(&row, "webhookEnabled")?,
            github_enabled: column(&row, "githubEnabled")?,
            message_provider: column(&row, "messageProvider")?,
            email_senders: column(&row, "emailSenders")?,
            space_id: column(&row, "spaceId")?,
            bot_id: column(&row, "botId")?,
            thread_id: column(&row, "threadId")?,
            member_user_id: column(&row, "memberUserId")?,
            name: column(&row, "name")?,
        };
        let owner_matches = {
            let owner: String =
                sqlx::query_scalar(r#"SELECT "userId" FROM routines WHERE id = $1"#)
                    .bind(routine_id)
                    .fetch_one(&mut *tx)
                    .await?;
            owner == user_id
        };
        if !owner_matches || spent.next_run_at_ms.is_some() {
            tx.commit().await?;
            return Ok(false);
        }
        let refs: Vec<&str> = spent.crons.iter().map(String::as_str).collect();
        let one_shot = one_shots
            && !spent.active
            && rakazo_core::routines::is_one_shot_routine_crons(&refs)
            && spent.last_run_at_ms.is_some()
            && !spent.webhook_enabled
            && !spent.github_enabled
            && spent.message_provider.is_none()
            && spent.email_senders.is_none();
        let ended = spent.ends_at_ms.is_some()
            && spent.active
            && routine_repeats(&spent.crons, spent.watch.is_some());
        if !one_shot && !ended {
            tx.commit().await?;
            return Ok(false);
        }
        let home_thread_id = if ended {
            match home_thread_for_named(
                &mut tx,
                &spent.space_id,
                &spent.bot_id,
                user_id,
                spent.member_user_id.as_deref(),
                spent.thread_id.as_deref(),
            )
            .await?
            {
                Some(id) => Some(id),
                None => spent.thread_id.clone(),
            }
        } else {
            None
        };
        let ends = spent.ends_at_ms.map(from_epoch_millis).transpose()?;
        let deleted = sqlx::query(
            r#"DELETE FROM routines r
               WHERE r.id = $1 AND r."userId" = $2 AND r.active = $3
                 AND r."nextRunAt" IS NULL AND r.crons = $4::text[]
                 AND r."endsAt" IS NOT DISTINCT FROM $5
                 AND (NOT $6 OR (r."lastRunAt" IS NOT NULL AND r."webhookEnabled" = false
                             AND r."githubEnabled" = false
                             AND r."messageProvider" IS NULL
                             AND r."emailSenders" IS NULL))
                 AND NOT EXISTS (
                     SELECT 1 FROM runs run
                     WHERE run."routineId" = r.id
                       AND run.status = ANY($7::text[])
                 )"#,
        )
        .bind(routine_id)
        .bind(user_id)
        .bind(spent.active)
        .bind(&spent.crons)
        .bind(ends)
        .bind(one_shot)
        .bind(super::watch_claim::ACTIVE_RUN_STATUS_TEXTS)
        .execute(&mut *tx)
        .await?
        .rows_affected()
            == 1;
        tx.commit().await?;
        if !deleted {
            return Ok(false);
        }
        self.publish_routines_changed(space_id).await;
        if ended {
            self.post_ended_notice(
                space_id,
                &spent.bot_id,
                home_thread_id.as_deref(),
                &spent.name,
                spent.webhook_enabled && webhook_secret_id.is_some(),
            )
            .await;
        }
        Ok(true)
    }

    /// F4 (`deleteEndedRoutine`): F2 without one-time routines.
    /// MEM-32 calls it after a routine's last run finishes.
    pub async fn delete_ended_routine(
        &self,
        space_id: &str,
        routine_id: &str,
        user_id: &str,
    ) -> Result<bool> {
        self.delete_spent_routine(space_id, routine_id, user_id, false)
            .await
    }

    async fn publish_routines_changed(&self, space_id: &str) {
        crate::space_changes::publish(
            &self.pool,
            space_id,
            rakazo_contracts::spaces::SpaceChangeKind::Routines,
        )
        .await;
    }

    /// The `ended` routine notice (MEM-18 N1 shape): one system
    /// line in the routine's home chat. Best effort, like TS.
    async fn post_ended_notice(
        &self,
        space_id: &str,
        bot_id: &str,
        thread_id: Option<&str>,
        name: &str,
        shows_webhook: bool,
    ) {
        let Some(thread_id) = thread_id else {
            return;
        };
        let mut blocks = serde_json::json!([{
            "kind": "routine_event",
            "change": "ended",
            "name": name.chars().take(200).collect::<String>(),
        }]);
        if shows_webhook {
            blocks[0]["webhook"] = JsonValue::Bool(true);
        }
        if let Err(error) = self
            .post_watch_line(space_id, thread_id, bot_id, "system", &blocks)
            .await
        {
            tracing::warn!(%error, "ended routine notice not posted");
        }
    }
}
