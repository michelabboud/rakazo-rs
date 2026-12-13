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

use chrono::{DateTime, TimeZone, Utc};
use serde_json::Value as JsonValue;
use sqlx::PgPool;
use sqlx::Row;

use crate::error::{DbError, Result};

fn ts_to_dt(ms: i64) -> DateTime<Utc> {
    Utc.timestamp_millis_opt(ms).single().unwrap_or_default()
}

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
        EXISTS (SELECT 1 FROM bots b WHERE b.id = r."botId" AND b."conversationMode" = 'shared')
        OR r."userId" = {p}
        OR EXISTS (SELECT 1 FROM threads t WHERE t.id = r."threadId" AND t."groupId" IS NOT NULL)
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

fn opt_ts(row: &sqlx::postgres::PgRow, col: &str) -> Option<i64> {
    row.try_get::<Option<DateTime<Utc>>, _>(col)
        .ok()
        .flatten()
        .map(dt_to_ts)
}

fn record_from_row(row: &sqlx::postgres::PgRow) -> RoutineRecord {
    RoutineRecord {
        id: row.try_get("id").unwrap_or_default(),
        space_id: row.try_get("spaceId").unwrap_or_default(),
        bot_id: row.try_get("botId").unwrap_or_default(),
        user_id: row.try_get("userId").unwrap_or_default(),
        thread_id: row.try_get("threadId").ok().flatten(),
        name: row.try_get("name").unwrap_or_default(),
        prompt: row.try_get("prompt").unwrap_or_default(),
        crons: row.try_get("crons").unwrap_or_default(),
        timezone: row.try_get("timezone").unwrap_or_default(),
        active: row.try_get("active").unwrap_or_default(),
        notify: row.try_get("notify").unwrap_or_default(),
        in_chat: row.try_get("inChat").unwrap_or_default(),
        remember_items: row.try_get("rememberItems").unwrap_or_default(),
        computer_prompt_hash: row.try_get("computerPromptHash").ok().flatten(),
        webhook_enabled: row.try_get("webhookEnabled").unwrap_or_default(),
        github_enabled: row.try_get("githubEnabled").unwrap_or_default(),
        message_provider: row.try_get("messageProvider").ok().flatten(),
        email_senders: row.try_get("emailSenders").ok().flatten(),
        event_filters: row
            .try_get("eventFilters")
            .unwrap_or(JsonValue::Object(Default::default())),
        model_provider: row.try_get("modelProvider").ok().flatten(),
        model_id: row.try_get("modelId").ok().flatten(),
        thinking_level: row.try_get("thinkingLevel").ok().flatten(),
        watch: row.try_get("watch").ok().flatten(),
        watch_state: row.try_get("watchState").ok().flatten(),
        last_run_at_ms: opt_ts(row, "lastRunAt"),
        next_run_at_ms: opt_ts(row, "nextRunAt"),
        ends_at_ms: opt_ts(row, "endsAt"),
        account_failures: row.try_get("accountFailures").unwrap_or_default(),
        failure_paused_at_ms: opt_ts(row, "failurePausedAt"),
        failure_paused: row.try_get("failurePaused").unwrap_or_default(),
        resume_on_restore: row.try_get("resumeOnRestore").unwrap_or_default(),
        member_user_id: row.try_get("memberUserId").ok().flatten(),
        created_at_ms: opt_ts(row, "createdAt").unwrap_or_default(),
        updated_at_ms: opt_ts(row, "updatedAt").unwrap_or_default(),
    }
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
            .bind(rec.last_run_at_ms.map(ts_to_dt))
            .bind(rec.next_run_at_ms.map(ts_to_dt))
            .bind(rec.ends_at_ms.map(ts_to_dt))
            .bind(rec.account_failures)
            .bind(rec.failure_paused_at_ms.map(ts_to_dt))
            .bind(rec.failure_paused)
            .bind(rec.resume_on_restore)
            .bind(&rec.member_user_id)
            .bind(ts_to_dt(rec.created_at_ms))
            .bind(ts_to_dt(rec.updated_at_ms))
            .fetch_one(&self.pool)
            .await
            .map_err(DbError::from)?;
        Ok(record_from_row(&row))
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
        Ok(row.map(|r| record_from_row(&r)))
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
        Ok(rows.iter().map(record_from_row).collect())
    }

    /// Apply `patch` to a visible routine and stamp `updatedAt`. The
    /// read-merge-write keeps one UPDATE per edit; the visibility predicate
    /// still gates the write itself.
    pub async fn update_visible(
        &self,
        space_id: &str,
        routine_id: &str,
        actor_user_id: &str,
        patch: &RoutinePatch,
        now_ms: i64,
    ) -> Result<Option<RoutineRecord>> {
        let Some(current) = self
            .get_visible(space_id, routine_id, actor_user_id)
            .await?
        else {
            return Ok(None);
        };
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
        let sql = format!(
            r#"UPDATE routines r SET
              name = $4, prompt = $5, crons = $6, timezone = $7, active = $8,
              notify = $9, "inChat" = $10, "endsAt" = $11, "lastRunAt" = $12,
              "nextRunAt" = $13, "modelProvider" = $14, "modelId" = $15,
              "thinkingLevel" = $16, "webhookEnabled" = $17, "githubEnabled" = $18,
              watch = $19, "watchState" = $20, "memberUserId" = $21,
              "threadId" = $22, "updatedAt" = $23, "messageProvider" = $24,
              "emailSenders" = $25, "eventFilters" = $26, "rememberItems" = $27
              WHERE r."spaceId" = $1 AND r.id = $2 AND {vis}
              RETURNING {cols}"#,
            cols = ROUTINE_COLUMNS,
            vis = visible_where("$3")
        );
        let row = sqlx::query(sqlx::AssertSqlSafe(sql.as_str()))
            .bind(space_id)
            .bind(routine_id)
            .bind(actor_user_id)
            .bind(&next.name)
            .bind(&next.prompt)
            .bind(&next.crons)
            .bind(&next.timezone)
            .bind(next.active)
            .bind(next.notify)
            .bind(next.in_chat)
            .bind(next.ends_at_ms.map(ts_to_dt))
            .bind(next.last_run_at_ms.map(ts_to_dt))
            .bind(next.next_run_at_ms.map(ts_to_dt))
            .bind(&next.model_provider)
            .bind(&next.model_id)
            .bind(&next.thinking_level)
            .bind(next.webhook_enabled)
            .bind(next.github_enabled)
            .bind(&next.watch)
            .bind(&next.watch_state)
            .bind(&next.member_user_id)
            .bind(&next.thread_id)
            .bind(ts_to_dt(now_ms))
            .bind(&next.message_provider)
            .bind(&next.email_senders)
            .bind(&next.event_filters)
            .bind(next.remember_items)
            .fetch_optional(&self.pool)
            .await
            .map_err(DbError::from)?;
        Ok(row.map(|r| record_from_row(&r)))
    }

    /// Delete a visible routine. Returns whether a row went away.
    pub async fn delete_visible(
        &self,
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
            .execute(&self.pool)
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
        Ok(row.map(|r| {
            (
                r.try_get("run_id").unwrap_or_default(),
                r.try_get("group_id").ok().flatten(),
            )
        }))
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
        .bind(ts_to_dt(now_ms))
        .bind(ts_to_dt(now_ms))
        .execute(&mut *tx)
        .await
        .map_err(DbError::from)?;
        let inserted = sqlx::query(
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
        .bind(ts_to_dt(now_ms))
        .bind(ts_to_dt(now_ms))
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
        tx.commit().await.map_err(DbError::from)?;
        let group = sqlx::query(r#"SELECT "groupId" FROM threads WHERE id = $1"#)
            .bind(thread_id)
            .fetch_optional(&self.pool)
            .await
            .map_err(DbError::from)?
            .and_then(|r| r.try_get::<Option<String>, _>("groupId").ok().flatten());
        Ok((run_id.to_string(), group, true))
    }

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
        self.ensure_runs_schema().await?;
        let mut tx = self.pool.begin().await.map_err(DbError::from)?;
        let rows = sqlx::query(include_str!("routine_claim.sql"))
        .bind(ts_to_dt(now_ms))
        .bind(limit)
        .fetch_all(&mut *tx)
        .await
        .map_err(DbError::from)?;
        let mut outcome = RoutineClaimOutcome::default();
        let now_dt = ts_to_dt(now_ms);
        for row in &rows {
            let routine_id: String = row.try_get("id").unwrap_or_default();
            let space_id: String = row.try_get("spaceId").unwrap_or_default();
            let bot_id: String = row.try_get("botId").unwrap_or_default();
            let scheduled_ms = opt_ts(row, "nextRunAt").unwrap_or_default();
            let ends_ms = opt_ts(row, "endsAt");
            if ends_ms.is_some_and(|ends| scheduled_ms > ends) {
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
            let user_id: String = row.try_get("userId").map_err(DbError::from)?;
            let mut thread_id: Option<String> = row.try_get("thread_id").map_err(DbError::from)?;
            if thread_id.is_none() && row.try_get::<bool, _>("member_home").map_err(DbError::from)? {
                thread_id = ensure_routine_member_thread(&mut tx, &space_id, &bot_id, &user_id).await?;
            }
            let Some(thread_id) = thread_id else {
                outcome.skipped_no_thread += 1;
                continue;
            };
            let crons: Vec<String> = row.try_get("crons").unwrap_or_default();
            let timezone: String = row.try_get("timezone").unwrap_or_default();
            let cron_refs: Vec<&str> = crons.iter().map(String::as_str).collect();
            let one_shot_only = rakazo_core::routines::is_one_shot_routine_crons(&cron_refs);
            let raw_next = next_run_at_ms(&crons, &timezone, scheduled_ms, now_ms);
            let successor = raw_next.filter(|next| ends_ms.is_none_or(|ends| *next <= ends));
            let last_run_before_end =
                ends_ms.is_some() && raw_next.is_some() && successor.is_none() && !one_shot_only;
            let active_next = successor.is_some() || last_run_before_end;
            sqlx::query(
                r#"UPDATE routines
                   SET "lastRunAt" = $2, "nextRunAt" = $3, active = $4, "updatedAt" = $5
                   WHERE id = $1 AND "nextRunAt" = $6"#,
            )
            .bind(&routine_id)
            .bind(now_dt)
            .bind(successor.map(ts_to_dt))
            .bind(active_next)
            .bind(now_dt)
            .bind(ts_to_dt(scheduled_ms))
            .execute(&mut *tx)
            .await
            .map_err(DbError::from)?;
            let has_watch = row.try_get::<Option<JsonValue>, _>("watch").ok().flatten().is_some();
            let nonce = if !has_watch && !one_shot_only {
                Some(timer_nonce(&routine_id, scheduled_ms))
            } else {
                None
            };
            let run_id = format!("run-routine-{routine_id}-{scheduled_ms}");
            let task_id = format!("task-{run_id}");
            let prompt: String = row.try_get("prompt").unwrap_or_default();
            let sealed_task_prompt = self
                .seal_task_prompt(&space_id, &task_id, &thread_id, &prompt)
                .await?;
            let model_provider: Option<String> = row.try_get("modelProvider").ok().flatten();
            let model_id: Option<String> = row.try_get("modelId").ok().flatten();
            let thinking_level: Option<String> = row.try_get("thinkingLevel").ok().flatten();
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
            let inserted = sqlx::query(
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
            .await
            .map_err(DbError::from)?;
            // Nonce replay (a racing claim already fired this slot):
            // resolve the winner so the caller wakes that run.
            let fired_run_id = if inserted.is_some() {
                run_id.clone()
            } else {
                sqlx::query(r#"SELECT id FROM runs WHERE "spaceId" = $1 AND "clientNonce" = $2"#)
                    .bind(&space_id)
                    .bind(&nonce)
                    .fetch_optional(&mut *tx)
                    .await
                    .map_err(DbError::from)?
                    .and_then(|r| r.try_get::<String, _>("id").ok())
                    .unwrap_or(run_id.clone())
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

    /// Recent runs of one routine, newest first (the history view).
    pub async fn list_routine_runs(
        &self,
        space_id: &str,
        routine_id: &str,
        limit: i64,
    ) -> Result<Vec<RoutineRunRecord>> {
        let rows = sqlx::query(
            r#"SELECT r.id, r.status, r."threadId", r.error, r."createdAt", r."startedAt",
                 r."completedAt", r."lateSince", r."sourceMessageId", t."groupId"
               FROM runs r LEFT JOIN threads t ON t.id = r."threadId"
               WHERE r."spaceId" = $1 AND r."routineId" = $2
               ORDER BY r."createdAt" DESC, r.id DESC LIMIT $3"#,
        )
        .bind(space_id)
        .bind(routine_id)
        .bind(limit)
        .fetch_all(&self.pool)
        .await
        .map_err(DbError::from)?;
        Ok(rows
            .iter()
            .map(|r| RoutineRunRecord {
                id: r.try_get("id").unwrap_or_default(),
                status: r.try_get("status").unwrap_or_default(),
                thread_id: r.try_get("threadId").unwrap_or_default(),
                error: r.try_get("error").ok().flatten(),
                created_at_ms: opt_ts(r, "createdAt").unwrap_or_default(),
                started_at_ms: opt_ts(r, "startedAt"),
                completed_at_ms: opt_ts(r, "completedAt"),
                late_since_ms: opt_ts(r, "lateSince"),
                message_id: r.try_get("sourceMessageId").ok().flatten(),
                group_id: r.try_get("groupId").ok().flatten(),
            })
            .collect())
    }
}

async fn ensure_routine_member_thread(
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
    .bind(space_id).bind(bot_id).bind(user_id)
    .execute(&mut *conn).await.map_err(DbError::from)?;
    // A send or another routine may have created the chat first.
    sqlx::query_scalar(
        r#"SELECT id FROM threads WHERE "spaceId" = $1 AND "memberBotId" = $2
             AND "memberUserId" = $3 AND "botId" IS NULL AND "groupId" IS NULL
             AND "externalConversationId" IS NULL"#,
    )
    .bind(space_id).bind(bot_id).bind(user_id)
    .fetch_optional(conn).await.map_err(DbError::from)
}

/// TS `routineTestRunNonce`: the caller's id keeps another member from ever
/// taking the key; the previous release's bare prefix can never collide.
pub fn test_run_nonce(user_id: &str, client_nonce: &str) -> String {
    format!("routine-run:{user_id}:{client_nonce}")
}

/// TS `routineTimerNonce`: one scheduled occurrence, one run, however often
/// the wakeup fires. `scheduled_for_ms` renders as the slot's ISO instant.
pub fn timer_nonce(routine_id: &str, scheduled_for_ms: i64) -> String {
    let iso = ts_to_dt(scheduled_for_ms)
        .format("%Y-%m-%dT%H:%M:%S%.3fZ")
        .to_string();
    format!("routine-timer:{routine_id}:{iso}")
}

/// One fired occurrence from [`RoutineRepository::claim_due`].
#[derive(Clone, Debug, PartialEq)]
pub struct DueFire {
    pub routine_id: String,
    pub run_id: String,
    pub scheduled_for_ms: i64,
    pub next_run_at_ms: Option<i64>,
}

/// What one claim pass did: the fires, plus rows skipped without firing.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct RoutineClaimOutcome {
    pub fires: Vec<DueFire>,
    pub skipped_past_end: u32,
    pub skipped_no_thread: u32,
}

/// One `runs` row as the routine history view reads it.
#[derive(Clone, Debug, PartialEq)]
pub struct RoutineRunRecord {
    pub id: String,
    pub status: String,
    pub thread_id: String,
    pub error: Option<String>,
    pub created_at_ms: i64,
    pub started_at_ms: Option<i64>,
    pub completed_at_ms: Option<i64>,
    pub late_since_ms: Option<i64>,
    pub message_id: Option<String>,
    pub group_id: Option<String>,
}
