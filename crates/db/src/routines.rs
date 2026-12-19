//! Postgres routine persistence (H7 slice 1).
//! TS source: ~/projects/rakazo/apps/api/src/routes/routines.ts
//! TS source: ~/projects/rakazo/apps/api/src/routines/routines.ts
//! TS source: ~/projects/rakazo/packages/db/src/bots/member-threads.ts (`routineActorVisibleWhere`)
//!
//! The worker scheduler still claims due rows from its own seeded scan; this
//! repository is the durable store the API writes through, and the scheduler
//! claim swap onto the same table is H7 slice 2. Visibility mirrors TS:
//! the assigned member, or an unassigned routine on a shared-mode bot, owned
//! by the actor, or posted into a group chat.

use chrono::{DateTime, Utc};
use serde_json::Value as JsonValue;
use sqlx::{PgConnection, PgPool};
use sqlx::Row;

use crate::error::{DbError, Result};
use crate::pg_row::column;
use crate::pg_timestamp::{from_epoch_millis, optional_utc_timestamp, utc_timestamp};

mod claim;
mod coalesce;
mod fire;
mod skip;
mod watch_claim;

pub use claim::ClaimOutcome;
pub use watch_claim::{
    EndOutcome, FireOutcome, WatchComputerRow, WatchDue, WatchSlotLock,
};

fn dt_to_ts(dt: DateTime<Utc>) -> i64 {
    dt.timestamp_millis()
}

/// One `routines` row. Timestamps ride as epoch milliseconds, the shape the
/// contracts and the core scheduler already use.
#[derive(Clone, Debug, PartialEq)]
pub struct RoutineRecord {
    pub id: String,
    pub space_id: String,
    pub bot_id: String,
    pub user_id: String,
    pub thread_id: Option<String>,
    pub name: String,
    pub prompt: String,
    pub crons: Vec<String>,
    pub timezone: String,
    pub active: bool,
    pub notify: bool,
    pub in_chat: bool,
    pub remember_items: bool,
    pub computer_prompt_hash: Option<String>,
    pub webhook_enabled: bool,
    pub github_enabled: bool,
    pub message_provider: Option<String>,
    pub email_senders: Option<String>,
    pub event_filters: JsonValue,
    pub model_provider: Option<String>,
    pub model_id: Option<String>,
    pub thinking_level: Option<String>,
    pub watch: Option<JsonValue>,
    pub watch_state: Option<JsonValue>,
    pub last_run_at_ms: Option<i64>,
    pub next_run_at_ms: Option<i64>,
    pub ends_at_ms: Option<i64>,
    pub account_failures: i32,
    pub failure_paused_at_ms: Option<i64>,
    pub failure_paused: bool,
    pub resume_on_restore: bool,
    pub member_user_id: Option<String>,
    pub created_at_ms: i64,
    pub updated_at_ms: i64,
}

/// Fields an edit may change. `None` leaves the column alone; nullable
/// columns use `Some(None)` to clear.
#[derive(Clone, Debug, Default)]
pub struct RoutinePatch {
    pub name: Option<String>,
    pub prompt: Option<String>,
    pub crons: Option<Vec<String>>,
    pub timezone: Option<String>,
    pub active: Option<bool>,
    pub notify: Option<bool>,
    pub in_chat: Option<bool>,
    pub remember_items: Option<bool>,
    pub ends_at_ms: Option<Option<i64>>,
    pub last_run_at_ms: Option<Option<i64>>,
    pub next_run_at_ms: Option<Option<i64>>,
    pub model_provider: Option<Option<String>>,
    pub model_id: Option<Option<String>>,
    pub thinking_level: Option<Option<String>>,
    pub webhook_enabled: Option<bool>,
    pub github_enabled: Option<bool>,
    pub message_provider: Option<Option<String>>,
    pub email_senders: Option<Option<String>>,
    pub event_filters: Option<JsonValue>,
    pub watch: Option<Option<JsonValue>>,
    pub watch_state: Option<Option<JsonValue>>,
    pub member_user_id: Option<Option<String>>,
    pub thread_id: Option<Option<String>>,
}

/// TS `routineActorVisibleWhere`: member-assigned, or unassigned and
/// (shared-mode bot, actor-owned, or group-chat routine).
fn visible_where(actor_param: &str) -> String {
    format!(
        r#"(
    r."memberUserId" = {p}
    OR (
      r."memberUserId" IS NULL
      AND (
        EXISTS (SELECT 1 FROM bots b WHERE b.id = r."botId" AND b."spaceId" = r."spaceId"
                 AND b."conversationMode" = 'shared')
        OR r."userId" = {p}
        OR EXISTS (SELECT 1 FROM threads t WHERE t.id = r."threadId" AND t."spaceId" = r."spaceId"
                    AND t."groupId" IS NOT NULL AND t."externalConversationId" IS NULL)
      )
    )
  )"#,
        p = actor_param
    )
}

const ROUTINE_COLUMNS: &str = r#"
  r.id, r."spaceId", r."botId", r."userId", r."threadId", r.name, r.prompt,
  r.crons, r.timezone, r.active, r.notify, r."inChat", r."rememberItems",
  r."computerPromptHash", r."webhookEnabled", r."githubEnabled",
  r."messageProvider", r."emailSenders", r."eventFilters", r."modelProvider",
  r."modelId", r."thinkingLevel", r.watch, r."watchState", r."lastRunAt",
  r."nextRunAt", r."endsAt", r."accountFailures", r."failurePausedAt",
  r."failurePaused", r."resumeOnRestore", r."memberUserId", r."createdAt",
  r."updatedAt"
"#;

pub fn log_unreadable_routine(id: &str) {
    tracing::warn!(class = "unreadable_routine", routine_id = %id);
}

fn record_from_row(row: &sqlx::postgres::PgRow) -> Result<RoutineRecord> {
    Ok(RoutineRecord {
        id: column(row, "id")?,
        space_id: column(row, "spaceId")?,
        bot_id: column(row, "botId")?,
        user_id: column(row, "userId")?,
        thread_id: column(row, "threadId")?,
        name: column(row, "name")?,
        prompt: column(row, "prompt")?,
        crons: column(row, "crons")?,
        timezone: column(row, "timezone")?,
        active: column(row, "active")?,
        notify: column(row, "notify")?,
        in_chat: column(row, "inChat")?,
        remember_items: column(row, "rememberItems")?,
        computer_prompt_hash: column(row, "computerPromptHash")?,
        webhook_enabled: column(row, "webhookEnabled")?,
        github_enabled: column(row, "githubEnabled")?,
        message_provider: column(row, "messageProvider")?,
        email_senders: column(row, "emailSenders")?,
        event_filters: column(row, "eventFilters")?,
        model_provider: column(row, "modelProvider")?,
        model_id: column(row, "modelId")?,
        thinking_level: column(row, "thinkingLevel")?,
        watch: column(row, "watch")?,
        watch_state: column(row, "watchState")?,
        last_run_at_ms: optional_utc_timestamp(row, "lastRunAt")?.map(dt_to_ts),
        next_run_at_ms: optional_utc_timestamp(row, "nextRunAt")?.map(dt_to_ts),
        ends_at_ms: optional_utc_timestamp(row, "endsAt")?.map(dt_to_ts),
        account_failures: column(row, "accountFailures")?,
        failure_paused_at_ms: optional_utc_timestamp(row, "failurePausedAt")?.map(dt_to_ts),
        failure_paused: column(row, "failurePaused")?,
        resume_on_restore: column(row, "resumeOnRestore")?,
        member_user_id: column(row, "memberUserId")?,
        created_at_ms: utc_timestamp(row, "createdAt")?.timestamp_millis(),
        updated_at_ms: utc_timestamp(row, "updatedAt")?.timestamp_millis(),
    })
}

/// The zone offset (milliseconds) `timezone` shows at `instant_ms`, via jiff.
/// TS converts wall clocks through `Intl` zone offsets; the named-zone UTC
/// fallback matches the core scheduler's own `valid_timezone_or_utc`.
pub fn zone_offset_ms(timezone: &str, instant_ms: i64) -> i64 {
    i64::from(checked_zone_offset_seconds(timezone, instant_ms)
        .or_else(|| checked_zone_offset_seconds(timezone, 0))
        .unwrap_or(0)) * 1000
}

/// IANA offset at this instant, or none when the timezone or instant is unusable.
pub fn checked_zone_offset_seconds(timezone: &str, instant_ms: i64) -> Option<i32> {
    let zone = jiff::tz::TimeZone::get(timezone).ok()?;
    let stamp = jiff::Timestamp::from_millisecond(instant_ms).ok()?;
    Some(zone.to_offset(stamp).seconds())
}

/// TS `nextRoutineRunDateAcross` for a named zone; `None` for one-shot-only
/// schedules or when every cron is invalid.
pub fn next_run_at_ms(
    crons: &[String],
    timezone: &str,
    anchor_ms: i64,
    now_ms: i64,
) -> Option<i64> {
    let refs: Vec<&str> = crons.iter().map(String::as_str).collect();
    let offset = |ms: i64| zone_offset_ms(timezone, ms);
    rakazo_core::routines::next_routine_run_date_across_with_offset(
        &refs, anchor_ms, now_ms, &offset,
    )
}

/// Postgres-backed routines, shared by the API router (writes) today and the
/// worker scheduler (due claims) in H7 slice 2. With a key ring attached
/// (H1b), task prompts seal under the space key (TS `Task.prompt` spec)
/// and the `rakazo_runs` mirror prompt seals under the mirror scheme.
#[derive(Clone)]
pub struct RoutineRepository {
    pool: PgPool,
    ring: Option<crate::space_keys::SharedKeyRing>,
    runs_schema: std::sync::Arc<tokio::sync::OnceCell<()>>,
}

impl RoutineRepository {
    pub fn new(pool: PgPool) -> Self {
        Self {
            pool,
            ring: None,
            runs_schema: std::sync::Arc::default(),
        }
    }

    pub fn with_keyring(mut self, ring: crate::space_keys::SharedKeyRing) -> Self {
        self.ring = Some(ring);
        self
    }

    pub fn pool(&self) -> &PgPool {
        &self.pool
    }

    async fn ensure_runs_schema(&self) -> Result<()> {
        self.runs_schema
            .get_or_try_init(|| crate::public_tasks::ensure_run_schema(&self.pool))
            .await?;
        Ok(())
    }

    async fn insert_run_mirror(
        &self,
        conn: &mut sqlx::PgConnection,
        run_id: &str,
        prompt: &str,
    ) -> Result<()> {
        let row = sqlx::query(r#"SELECT "spaceId", "threadId" FROM runs WHERE id = $1"#)
            .bind(run_id)
            .fetch_one(&mut *conn)
            .await?;
        let space_id: String = row.try_get("spaceId")?;
        let thread_id: String = row.try_get("threadId")?;
        let prompt = match self.sealing_key(&space_id).await? {
            Some(key) => rakazo_auth::content_rows::seal_mirror_prompt(
                &key,
                &rakazo_auth::content_crypto::ContentLocation {
                    table: "rakazo_runs".to_owned(),
                    column: "prompt".to_owned(),
                    row_id: run_id.to_owned(),
                    owner: thread_id,
                },
                prompt,
            ),
            None => prompt.to_owned(),
        };
        sqlx::query(
            r#"INSERT INTO public.rakazo_runs
               (run_id, bot_id, thread_id, prompt, model_provider, model_id, status, status_history,
                task_id, space_id, user_id, created_at, updated_at, trigger)
               SELECT id, "botId", "threadId", $2, "modelProvider", "modelId", status,
                      jsonb_build_array(status), "taskId", "spaceId", "userId", "createdAt", "updatedAt", trigger
               FROM runs WHERE id = $1
               ON CONFLICT (run_id) DO NOTHING"#,
        )
        .bind(run_id)
        .bind(prompt)
        .execute(conn)
        .await?;
        Ok(())
    }

    /// Space key for sealing writes (loads/mints on demand); `None` in
    /// plaintext mode (no ring wired).
    async fn sealing_key(
        &self,
        space_id: &str,
    ) -> Result<Option<rakazo_auth::content_crypto::DataKey>> {
        match &self.ring {
            Some(ring) => crate::space_keys::ensure_current_key(&self.pool, ring, space_id).await,
            None => Ok(None),
        }
    }

    /// Seal one `tasks.prompt` value (TS Task spec location).
    async fn seal_task_prompt(
        &self,
        space_id: &str,
        task_id: &str,
        thread_id: &str,
        prompt: &str,
    ) -> Result<String> {
        Ok(match self.sealing_key(space_id).await? {
            Some(key) => rakazo_auth::content_crypto::seal_text(
                &key,
                &rakazo_auth::content_crypto::ContentLocation {
                    table: "tasks".to_string(),
                    column: "prompt".to_string(),
                    row_id: task_id.to_string(),
                    owner: thread_id.to_string(),
                },
                prompt,
            ),
            None => prompt.to_owned(),
        })
    }

    /// INSERT one routine row; the caller supplies ids and timestamps.
    pub async fn create(&self, rec: &RoutineRecord) -> Result<RoutineRecord> {
        let sql = format!(
            r#"INSERT INTO routines (
              id, "spaceId", "botId", "userId", "threadId", name, prompt, crons,
              timezone, active, notify, "inChat", "rememberItems",
              "computerPromptHash", "webhookEnabled", "githubEnabled",
              "messageProvider", "emailSenders", "eventFilters", "modelProvider",
              "modelId", "thinkingLevel", watch, "watchState", "lastRunAt",
              "nextRunAt", "endsAt", "accountFailures", "failurePausedAt",
              "failurePaused", "resumeOnRestore", "memberUserId", "createdAt",
              "updatedAt"
            ) VALUES (
              $1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12,$13,$14,$15,$16,$17,$18,
              $19,$20,$21,$22,$23,$24,$25,$26,$27,$28,$29,$30,$31,$32,$33,$34
            ) RETURNING {cols}"#,
            cols = ROUTINE_COLUMNS.replace("r.", "")
        );
        let mut tx = self.pool.begin().await?;
        let row = sqlx::query(sqlx::AssertSqlSafe(sql.as_str()))
            .bind(&rec.id)
            .bind(&rec.space_id)
            .bind(&rec.bot_id)
            .bind(&rec.user_id)
            .bind(&rec.thread_id)
            .bind(&rec.name)
            .bind(&rec.prompt)
            .bind(&rec.crons)
            .bind(&rec.timezone)
            .bind(rec.active)
            .bind(rec.notify)
            .bind(rec.in_chat)
            .bind(rec.remember_items)
            .bind(&rec.computer_prompt_hash)
            .bind(rec.webhook_enabled)
            .bind(rec.github_enabled)
            .bind(&rec.message_provider)
            .bind(&rec.email_senders)
            .bind(&rec.event_filters)
            .bind(&rec.model_provider)
            .bind(&rec.model_id)
            .bind(&rec.thinking_level)
            .bind(&rec.watch)
            .bind(&rec.watch_state)
            .bind(rec.last_run_at_ms.map(from_epoch_millis).transpose()?)
            .bind(rec.next_run_at_ms.map(from_epoch_millis).transpose()?)
            .bind(rec.ends_at_ms.map(from_epoch_millis).transpose()?)
            .bind(rec.account_failures)
            .bind(rec.failure_paused_at_ms.map(from_epoch_millis).transpose()?)
            .bind(rec.failure_paused)
            .bind(rec.resume_on_restore)
            .bind(&rec.member_user_id)
            .bind(from_epoch_millis(rec.created_at_ms)?)
            .bind(from_epoch_millis(rec.updated_at_ms)?)
            .fetch_one(&mut *tx)
            .await
            .map_err(DbError::from)?;
        let record = record_from_row(&row)?;
        tx.commit().await?;
        Ok(record)
    }

    /// The routine when it exists in this space and is visible to `actor`.
    pub async fn get_visible(
        &self,
        space_id: &str,
        routine_id: &str,
        actor_user_id: &str,
    ) -> Result<Option<RoutineRecord>> {
        let sql = format!(
            r#"SELECT {cols} FROM routines r WHERE r."spaceId" = $1 AND r.id = $2 AND {vis}"#,
            cols = ROUTINE_COLUMNS,
            vis = visible_where("$3")
        );
        let row = sqlx::query(sqlx::AssertSqlSafe(sql.as_str()))
            .bind(space_id)
            .bind(routine_id)
            .bind(actor_user_id)
            .fetch_optional(&self.pool)
            .await
            .map_err(DbError::from)?;
        row.as_ref().map(record_from_row).transpose()
    }

    /// Every routine visible to `actor` in the space, optionally one bot's,
    /// oldest first (TS lists by creation order).
    pub async fn list_visible(
        &self,
        space_id: &str,
        actor_user_id: &str,
        bot_id: Option<&str>,
    ) -> Result<Vec<RoutineRecord>> {
        let sql = format!(
            r#"SELECT {cols} FROM routines r
               WHERE r."spaceId" = $1 AND ($3::text IS NULL OR r."botId" = $3) AND {vis}
               ORDER BY r."createdAt" ASC, r.id ASC"#,
            cols = ROUTINE_COLUMNS,
            vis = visible_where("$2")
        );
        let rows = sqlx::query(sqlx::AssertSqlSafe(sql.as_str()))
            .bind(space_id)
            .bind(actor_user_id)
            .bind(bot_id)
            .fetch_all(&self.pool)
            .await
            .map_err(DbError::from)?;
        let mut routines = Vec::with_capacity(rows.len());
        for row in &rows {
            match record_from_row(row) {
                Ok(routine) => routines.push(routine),
                // One unreadable routine must not hide the others.
                Err(_) => log_unreadable_routine(&column::<String>(row, "id")?),
            }
        }
        Ok(routines)
    }

    /// Lock the active parent before the routine so archive and edits serialize.
    /// The caller keeps the actor's membership locked in this transaction.
    pub async fn lock_for_update(
        &self,
        conn: &mut PgConnection,
        space_id: &str,
        routine_id: &str,
        actor_user_id: &str,
    ) -> Result<Option<(RoutineRecord, String)>> {
        let sql = format!(
            r#"SELECT b.id, b."userId" FROM bots b
               JOIN routines r ON r."botId" = b.id AND r."spaceId" = b."spaceId"
               WHERE r."spaceId" = $1 AND r.id = $2 AND b."archivedAt" IS NULL AND {}
               FOR SHARE OF b"#,
            visible_where("$3")
        );
        let Some((bot_id, bot_creator)) =
            sqlx::query_as::<_, (String, String)>(sqlx::AssertSqlSafe(sql.as_str()))
                .bind(space_id)
                .bind(routine_id)
                .bind(actor_user_id)
                .fetch_optional(&mut *conn)
                .await?
        else {
            return Ok(None);
        };
        let sql = format!(
            r#"SELECT {ROUTINE_COLUMNS} FROM routines r
               WHERE r."spaceId" = $1 AND r.id = $2 AND r."botId" = $4 AND {}
               FOR UPDATE OF r"#,
            visible_where("$3")
        );
        let row = sqlx::query(sqlx::AssertSqlSafe(sql.as_str()))
            .bind(space_id)
            .bind(routine_id)
            .bind(actor_user_id)
            .bind(bot_id)
            .fetch_optional(conn)
            .await?;
        row.as_ref()
            .map(|row| Ok((record_from_row(row)?, bot_creator)))
            .transpose()
    }

    /// Edit a routine locked by `lock_for_update`. Only its owner can write
    /// configuration. Members use `set_active_visible` for the scheduling toggle.
    pub async fn update_visible(
        &self,
        conn: &mut PgConnection,
        current: &RoutineRecord,
        actor_user_id: &str,
        patch: &RoutinePatch,
        now_ms: i64,
    ) -> Result<Option<RoutineRecord>> {
        let mut next = current.clone();
        if let Some(v) = &patch.name {
            next.name = v.clone();
        }
        if let Some(v) = &patch.prompt {
            next.prompt = v.clone();
        }
        if let Some(v) = &patch.crons {
            next.crons = v.clone();
        }
        if let Some(v) = &patch.timezone {
            next.timezone = v.clone();
        }
        if let Some(v) = patch.active {
            next.active = v;
        }
        if let Some(v) = patch.notify {
            next.notify = v;
        }
        if let Some(v) = patch.in_chat {
            next.in_chat = v;
        }
        if let Some(v) = patch.remember_items {
            next.remember_items = v;
        }
        if let Some(v) = patch.ends_at_ms {
            next.ends_at_ms = v;
        }
        if let Some(v) = patch.last_run_at_ms {
            next.last_run_at_ms = v;
        }
        if let Some(v) = patch.next_run_at_ms {
            next.next_run_at_ms = v;
        }
        if let Some(v) = &patch.model_provider {
            next.model_provider = v.clone();
        }
        if let Some(v) = &patch.model_id {
            next.model_id = v.clone();
        }
        if let Some(v) = &patch.thinking_level {
            next.thinking_level = v.clone();
        }
        if let Some(v) = patch.webhook_enabled {
            next.webhook_enabled = v;
        }
        if let Some(v) = patch.github_enabled {
            next.github_enabled = v;
        }
        if let Some(v) = &patch.message_provider {
            next.message_provider = v.clone();
        }
        if let Some(v) = &patch.email_senders {
            next.email_senders = v.clone();
        }
        if let Some(v) = &patch.event_filters {
            next.event_filters = v.clone();
        }
        if let Some(v) = &patch.watch {
            next.watch = v.clone();
        }
        if let Some(v) = &patch.watch_state {
            next.watch_state = v.clone();
        }
        if let Some(v) = &patch.member_user_id {
            next.member_user_id = v.clone();
        }
        if let Some(v) = &patch.thread_id {
            next.thread_id = v.clone();
        }
        next.updated_at_ms = now_ms;
        // Legacy rows may store the same email sender as a JSON string.
        let sql = format!(
            r#"UPDATE routines r SET
              name = $4, prompt = $5, crons = $6, timezone = $7, active = $8,
              notify = $9, "inChat" = $10, "endsAt" = $11, "lastRunAt" = $12,
              "nextRunAt" = $13, "modelProvider" = $14, "modelId" = $15,
              "thinkingLevel" = $16, "webhookEnabled" = $17, "githubEnabled" = $18,
              watch = $19, "watchState" = $20, "memberUserId" = $21,
              "threadId" = $22, "updatedAt" = $23, "messageProvider" = $24,
              "emailSenders" = $25, "eventFilters" = $26, "rememberItems" = $27,
              "resumeOnRestore" = CASE WHEN $28 THEN false ELSE r."resumeOnRestore" END
              FROM bots b
              WHERE r."spaceId" = $1 AND r.id = $2 AND r."userId" = $3 AND {vis}
                AND b.id = r."botId" AND b."spaceId" = r."spaceId" AND b."archivedAt" IS NULL
                AND (b."userId" = $3 OR NOT (
                    ($17 AND NOT r."webhookEnabled") OR ($18 AND NOT r."githubEnabled")
                    OR ($25::text IS NOT NULL AND $25 IS DISTINCT FROM r."emailSenders"
                        AND to_json($25::text)::text IS DISTINCT FROM r."emailSenders")
                ))
              RETURNING {cols}"#,
            cols = ROUTINE_COLUMNS,
            vis = visible_where("$3")
        );
        let row = sqlx::query(sqlx::AssertSqlSafe(sql.as_str()))
            .bind(&current.space_id)
            .bind(&current.id)
            .bind(actor_user_id)
            .bind(&next.name)
            .bind(&next.prompt)
            .bind(&next.crons)
            .bind(&next.timezone)
            .bind(next.active)
            .bind(next.notify)
            .bind(next.in_chat)
            .bind(next.ends_at_ms.map(from_epoch_millis).transpose()?)
            .bind(next.last_run_at_ms.map(from_epoch_millis).transpose()?)
            .bind(next.next_run_at_ms.map(from_epoch_millis).transpose()?)
            .bind(&next.model_provider)
            .bind(&next.model_id)
            .bind(&next.thinking_level)
            .bind(next.webhook_enabled)
            .bind(next.github_enabled)
            .bind(&next.watch)
            .bind(&next.watch_state)
            .bind(&next.member_user_id)
            .bind(&next.thread_id)
            .bind(from_epoch_millis(now_ms)?)
            .bind(&next.message_provider)
            .bind(&next.email_senders)
            .bind(&next.event_filters)
            .bind(next.remember_items)
            .bind(patch.active.is_some())
            .fetch_optional(conn)
            .await
            .map_err(DbError::from)?;
        row.as_ref().map(record_from_row).transpose()
    }

    /// A visible member can change whether a routine runs and its next scheduled time.
    pub async fn set_active_visible(
        &self,
        conn: &mut PgConnection,
        current: &RoutineRecord,
        actor_user_id: &str,
        active: bool,
        next_run_at_ms: Option<i64>,
        now_ms: i64,
    ) -> Result<Option<RoutineRecord>> {
        let sql = format!(
            r#"UPDATE routines r SET active = $4, "nextRunAt" = $5, "updatedAt" = $6,
                 "resumeOnRestore" = false
               FROM bots b
               WHERE r."spaceId" = $1 AND r.id = $2 AND {}
                 AND b.id = r."botId" AND b."spaceId" = r."spaceId" AND b."archivedAt" IS NULL
               RETURNING {ROUTINE_COLUMNS}"#,
            visible_where("$3"),
        );
        let row = sqlx::query(sqlx::AssertSqlSafe(sql.as_str()))
            .bind(&current.space_id)
            .bind(&current.id)
            .bind(actor_user_id)
            .bind(active)
            .bind(next_run_at_ms.map(from_epoch_millis).transpose()?)
            .bind(from_epoch_millis(now_ms)?)
            .fetch_optional(conn)
            .await?;
        row.as_ref().map(record_from_row).transpose()
    }

    /// Delete a visible routine. Returns whether a row went away.
    pub async fn delete_visible(
        &self,
        conn: &mut PgConnection,
        space_id: &str,
        routine_id: &str,
        actor_user_id: &str,
    ) -> Result<bool> {
        let sql = format!(
            r#"DELETE FROM routines r WHERE r."spaceId" = $1 AND r.id = $2 AND {vis}"#,
            vis = visible_where("$3")
        );
        let done = sqlx::query(sqlx::AssertSqlSafe(sql.as_str()))
            .bind(space_id)
            .bind(routine_id)
            .bind(actor_user_id)
            .execute(conn)
            .await
            .map_err(DbError::from)?;
        Ok(done.rows_affected() > 0)
    }

    /// The test run a nonce already created: `(run id, group id)`. Never
    /// narrowed to a thread, so a retry finds the original run even after
    /// its group was archived (TS `findRoutineTestRun`).
    pub async fn find_test_run(
        &self,
        space_id: &str,
        user_id: &str,
        routine_id: &str,
        nonce_key: &str,
    ) -> Result<Option<(String, Option<String>)>> {
        let row = sqlx::query(
            r#"SELECT r.id AS run_id, t."groupId" AS group_id
               FROM runs r LEFT JOIN threads t ON t.id = r."threadId"
               WHERE r."spaceId" = $1 AND r."userId" = $2 AND r."routineId" = $3
                 AND r."clientNonce" = $4
               ORDER BY r."createdAt" ASC LIMIT 1"#,
        )
        .bind(space_id)
        .bind(user_id)
        .bind(routine_id)
        .bind(nonce_key)
        .fetch_optional(&self.pool)
        .await
        .map_err(DbError::from)?;
        row.map(|r| Ok((column(&r, "run_id")?, column(&r, "group_id")?)))
            .transpose()
    }

    /// Create the task + run of a manual test run in one transaction, so a
    /// nonce collision cannot leave an orphan queued task (TS
    /// `createRoutineTestRun`). Returns `(run id, group id, created)`; a
    /// concurrent winner under the same nonce returns `created = false`.
    #[allow(clippy::too_many_arguments)]
    pub async fn create_test_run(
        &self,
        space_id: &str,
        user_id: &str,
        routine_id: &str,
        bot_id: &str,
        thread_id: &str,
        prompt: &str,
        nonce_key: Option<&str>,
        task_id: &str,
        run_id: &str,
        model_provider: Option<&str>,
        model_id: Option<&str>,
        thinking_level: Option<&str>,
        now_ms: i64,
    ) -> Result<(String, Option<String>, bool)> {
        if let Some(key) = nonce_key
            && let Some((existing, group)) = self
                .find_test_run(space_id, user_id, routine_id, key)
                .await?
        {
            return Ok((existing, group, false));
        }
        self.ensure_runs_schema().await?;
        // Seal before the transaction (key minting commits independently).
        let sealed_prompt = self
            .seal_task_prompt(space_id, task_id, thread_id, prompt)
            .await?;
        let mut tx = self.pool.begin().await.map_err(DbError::from)?;
        sqlx::query(
            r#"INSERT INTO tasks (id, "spaceId", "botId", "threadId", "userId", prompt, status, "createdAt", "updatedAt")
               VALUES ($1,$2,$3,$4,$5,$6,'queued',$7,$8)"#,
        )
        .bind(task_id)
        .bind(space_id)
        .bind(bot_id)
        .bind(thread_id)
        .bind(user_id)
        .bind(&sealed_prompt)
        .bind(from_epoch_millis(now_ms)?)
        .bind(from_epoch_millis(now_ms)?)
        .execute(&mut *tx)
        .await
        .map_err(DbError::from)?;
        let inserted: Option<String> = sqlx::query_scalar(
            r#"INSERT INTO runs (id, "spaceId", "botId", "threadId", "taskId", "userId", status, trigger,
                 "modelProvider", "modelId", "thinkingLevel", "clientNonce", "routineId", "createdAt", "updatedAt")
               VALUES ($1,$2,$3,$4,$5,$6,'queued','routine',$7,$8,$9,$10,$11,$12,$13)
               ON CONFLICT ("spaceId", "clientNonce") DO NOTHING
               RETURNING id"#,
        )
        .bind(run_id)
        .bind(space_id)
        .bind(bot_id)
        .bind(thread_id)
        .bind(task_id)
        .bind(user_id)
        .bind(model_provider)
        .bind(model_id)
        .bind(thinking_level)
        .bind(nonce_key)
        .bind(routine_id)
        .bind(from_epoch_millis(now_ms)?)
        .bind(from_epoch_millis(now_ms)?)
        .fetch_optional(&mut *tx)
        .await
        .map_err(DbError::from)?;
        if inserted.is_none() {
            // A concurrent retry won the nonce; drop our task with the tx.
            tx.rollback().await.map_err(DbError::from)?;
            if let Some(key) = nonce_key
                && let Some((winner, group)) = self
                    .find_test_run(space_id, user_id, routine_id, key)
                    .await?
            {
                return Ok((winner, group, false));
            }
            return Err(DbError::from(sqlx::Error::RowNotFound));
        }
        self.insert_run_mirror(&mut tx, run_id, prompt).await?;
        let group = sqlx::query(r#"SELECT "groupId" FROM threads WHERE id = $1"#)
            .bind(thread_id)
            .fetch_optional(&mut *tx)
            .await?
            .map(|row| column::<Option<String>>(&row, "groupId"))
            .transpose()?
            .flatten();
        tx.commit().await?;
        Ok((run_id.to_string(), group, true))
    }

    /// Recent runs of one routine, newest first (the history view).
    pub async fn list_routine_runs(
        &self,
        space_id: &str,
        routine_id: &str,
        limit: i64,
    ) -> Result<Vec<RoutineRunRecord>> {
        self.list_routine_runs_before(space_id, routine_id, None, limit).await
    }

    /// Page by the stored timestamp and id so rows with equal times stay ordered.
    pub async fn list_routine_runs_before(
        &self,
        space_id: &str,
        routine_id: &str,
        before: Option<(DateTime<Utc>, &str)>,
        limit: i64,
    ) -> Result<Vec<RoutineRunRecord>> {
        let rows = sqlx::query(
            r#"SELECT r.id, r.status, r."threadId", r.error, r."createdAt", r."startedAt",
                 r."completedAt", r."lateSince", r."sourceMessageId", t."groupId"
               FROM runs r LEFT JOIN threads t ON t.id = r."threadId"
               WHERE r."spaceId" = $1 AND r."routineId" = $2
                 AND ($4::timestamptz IS NULL OR (r."createdAt", r.id) < ($4, $5::text))
               ORDER BY r."createdAt" DESC, r.id DESC LIMIT $3"#,
        )
        .bind(space_id)
        .bind(routine_id)
        .bind(limit)
        .bind(before.map(|(at, _)| at))
        .bind(before.map(|(_, id)| id))
        .fetch_all(&self.pool)
        .await?;
        rows.iter()
            .map(|r| Ok(RoutineRunRecord {
                id: column(r, "id")?,
                status: column(r, "status")?,
                thread_id: column(r, "threadId")?,
                error: column(r, "error")?,
                created_at: utc_timestamp(r, "createdAt")?,
                started_at_ms: optional_utc_timestamp(r, "startedAt")?.map(dt_to_ts),
                completed_at_ms: optional_utc_timestamp(r, "completedAt")?.map(dt_to_ts),
                late_since_ms: optional_utc_timestamp(r, "lateSince")?.map(dt_to_ts),
                message_id: column(r, "sourceMessageId")?,
                group_id: column(r, "groupId")?,
            }))
            .collect()
    }
}

/// TS `routineTestRunNonce`: the caller's id keeps another member from ever
/// taking the key; the previous release's bare prefix can never collide.
pub fn test_run_nonce(user_id: &str, client_nonce: &str) -> String {
    format!("routine-run:{user_id}:{client_nonce}")
}

/// TS `routineTimerNonce`: one scheduled occurrence, one run, however often
/// the wakeup fires. `scheduled_for_ms` renders as the slot's ISO instant.
pub fn timer_nonce(routine_id: &str, scheduled_for_ms: i64) -> Result<String> {
    let iso = from_epoch_millis(scheduled_for_ms)?
        .format("%Y-%m-%dT%H:%M:%S%.3fZ")
        .to_string();
    Ok(format!("routine-timer:{routine_id}:{iso}"))
}

/// One fired occurrence from [`RoutineRepository::claim_due`].
#[derive(Clone, Debug, PartialEq)]
pub struct DueFire {
    pub routine_id: String,
    pub space_id: String,
    pub thread_id: String,
    pub bot_id: String,
    pub run_id: String,
    pub scheduled_for_ms: i64,
    pub next_run_at_ms: Option<i64>,
    /// The occurrence joined a waiting run instead of creating one
    /// (C3): the run was woken without a new `routine.fired` event.
    pub coalesced: bool,
    /// Thread signals for the runs this claim cancelled while
    /// coalescing, notified after the commit (P1 step one).
    pub cancelled_events: Vec<(String, i32)>,
}

/// One occurrence that moved the schedule without firing (C4/C5
/// queued-tick skips and W4 owner skips).
#[derive(Clone, Debug, PartialEq)]
pub struct SkippedOccurrence {
    pub routine_id: String,
    pub space_id: String,
    pub user_id: String,
    pub next_run_at_ms: Option<i64>,
    pub ends_at_ms: Option<i64>,
}

/// What one claim pass did: the fires, plus rows skipped without firing.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct RoutineClaimOutcome {
    pub fires: Vec<DueFire>,
    pub skipped: Vec<SkippedOccurrence>,
    pub skipped_past_end: u32,
    pub skipped_no_thread: u32,
    /// Due in a paused or deleting space: nothing fired and nothing
    /// changed; the routine stays due for a later sweep.
    pub skipped_paused: u32,
    /// Routines of archived bots paused by this pass's own
    /// statement (W5).
    pub paused_archived: u32,
}

/// One `runs` row as the routine history view reads it.
#[derive(Clone, Debug, PartialEq)]
pub struct RoutineRunRecord {
    pub id: String,
    pub status: String,
    pub thread_id: String,
    pub error: Option<String>,
    pub created_at: DateTime<Utc>,
    pub started_at_ms: Option<i64>,
    pub completed_at_ms: Option<i64>,
    pub late_since_ms: Option<i64>,
    pub message_id: Option<String>,
    pub group_id: Option<String>,
}
