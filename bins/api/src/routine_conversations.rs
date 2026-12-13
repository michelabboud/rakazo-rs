use chrono::{DateTime, Utc};
use rakazo_auth::{content_crypto::ContentLocation, content_rows::seal_mirror_prompt};
use rakazo_contracts::ids::Actor;
use rakazo_db::RoutineRecord;
use sqlx::{PgConnection, PgPool, Row};

use crate::{
    conversation_scope::{
        conversation_visible_sql, lock_chat, lock_membership, resolve_chat, space_member_sql,
        thread_history_sql,
    },
    store_pg::{PgStore, PgStoreError, PgStoreResult, unique_id},
};

/// A routine is visible independently of the current chat shown for its bot.
macro_rules! routine_visible_sql {
    ($user:literal) => {
        concat!(
            r#"(rt."memberUserId" = "#,
            $user,
            r#" OR (rt."memberUserId" IS NULL AND
             (b."conversationMode" = 'shared' OR rt."userId" = "#,
            $user,
            r#" OR EXISTS (
                 SELECT 1 FROM threads gt WHERE gt.id = rt."threadId"
                   AND gt."spaceId" = rt."spaceId" AND gt."groupId" IS NOT NULL
                   AND gt."externalConversationId" IS NULL
             ))))"#,
        )
    };
}
pub(crate) use routine_visible_sql;

pub(crate) const INBOUND_ROUTINE_CREATOR_REQUIRED: &str =
    "Only the bot's creator can add a webhook, GitHub, or email trigger to its routines.";

pub(crate) async fn create(
    pool: &PgPool,
    actor: &Actor,
    routine: &RoutineRecord,
) -> PgStoreResult<Option<String>> {
    let chat = resolve_chat(pool, actor, Some(&routine.bot_id), None, None, false)
        .await?
        .ok_or(PgStoreError::NotFound)?;
    let timestamp = |millis| {
        DateTime::from_timestamp_millis(millis)
            .ok_or_else(|| PgStoreError::BadRequest("Invalid routine timestamp".into()))
    };
    let now = timestamp(routine.created_at_ms)?;
    let next = routine.next_run_at_ms.map(timestamp).transpose()?;
    let ends = routine.ends_at_ms.map(timestamp).transpose()?;
    let mut tx = pool.begin().await?;
    if lock_membership(&mut tx, actor).await?.is_none()
        || !lock_chat(&mut tx, actor, &chat.thread_id, false).await?
    {
        return Err(PgStoreError::NotFound);
    }
    if routine.webhook_enabled || routine.github_enabled || routine.email_senders.is_some() {
        let creator: String =
            sqlx::query_scalar(r#"SELECT "userId" FROM bots WHERE id = $1 AND "spaceId" = $2"#)
                .bind(&routine.bot_id)
                .bind(actor.space_id.as_str())
                .fetch_one(&mut *tx)
                .await?;
        if creator != actor.user_id.as_str() {
            return Err(PgStoreError::Forbidden(INBOUND_ROUTINE_CREATOR_REQUIRED));
        }
    }
    let member = sqlx::query_scalar::<_, Option<String>>(concat!(
        r#"INSERT INTO routines (
               id, "spaceId", "botId", "userId", name, prompt, crons, timezone, active, notify,
               "inChat", "rememberItems", "webhookEnabled", "githubEnabled", "messageProvider",
               "emailSenders", "eventFilters", "modelProvider", "modelId", "thinkingLevel", watch,
               "nextRunAt", "endsAt", "createdAt", "updatedAt", "memberUserId"
           )
           SELECT $5, $1, $4, $2, $6, $7, $8, $9, $10, $11,
                  $12, $13, $14, $15, $16, $17, $18, $19, $20, $21, $22, $23, $24, $25, $25,
                  t."memberUserId"
           FROM threads t WHERE t.id = $3 AND COALESCE(t."botId", t."memberBotId") = $4 AND "#,
        conversation_visible_sql!("$1", "$2", "FALSE"),
        r#" RETURNING "memberUserId""#,
    ))
    .bind(actor.space_id.as_str())
    .bind(actor.user_id.as_str())
    .bind(&chat.thread_id)
    .bind(&routine.bot_id)
    .bind(&routine.id)
    .bind(&routine.name)
    .bind(&routine.prompt)
    .bind(&routine.crons)
    .bind(&routine.timezone)
    .bind(routine.active)
    .bind(routine.notify)
    .bind(routine.in_chat)
    .bind(routine.remember_items)
    .bind(routine.webhook_enabled)
    .bind(routine.github_enabled)
    .bind(&routine.message_provider)
    .bind(&routine.email_senders)
    .bind(&routine.event_filters)
    .bind(&routine.model_provider)
    .bind(&routine.model_id)
    .bind(&routine.thinking_level)
    .bind(&routine.watch)
    .bind(next)
    .bind(ends)
    .bind(now)
    .fetch_optional(&mut *tx)
    .await?
    .ok_or(PgStoreError::NotFound)?;
    tx.commit().await?;
    Ok(member)
}

pub(crate) struct RoutineReceipt {
    pub run_id: String,
    pub group_id: Option<String>,
}

async fn replay(
    conn: &mut PgConnection,
    actor: &Actor,
    routine: &RoutineRecord,
    nonce: &str,
) -> PgStoreResult<Option<RoutineReceipt>> {
    let row = sqlx::query(concat!(
        r#"SELECT r.id, t."groupId" FROM runs r
           JOIN threads t ON t.id = r."threadId" AND t."spaceId" = r."spaceId"
           WHERE r."routineId" = $3 AND r."clientNonce" = $4
             AND r."botId" = $5 AND r."userId" = $2 AND "#,
        thread_history_sql!("$1", "$2"),
    ))
    .bind(actor.space_id.as_str())
    .bind(actor.user_id.as_str())
    .bind(&routine.id)
    .bind(nonce)
    .bind(&routine.bot_id)
    .fetch_optional(conn)
    .await?;
    row.map(|row| {
        Ok(RoutineReceipt {
            run_id: row.try_get("id")?,
            group_id: row.try_get("groupId")?,
        })
    })
    .transpose()
}

pub(crate) async fn test_run(
    store: &PgStore,
    actor: &Actor,
    routine: &RoutineRecord,
    nonce: Option<&str>,
) -> PgStoreResult<RoutineReceipt> {
    let pool = store.pool();
    let chat = resolve_chat(pool, actor, Some(&routine.bot_id), None, None, false)
        .await?
        .ok_or(PgStoreError::NotFound)?;
    let group_chat: Option<(String, String)> = if let Some(thread_id) = &routine.thread_id {
        sqlx::query_as(concat!(
            r#"SELECT t.id, t."groupId" FROM threads t WHERE t.id = $3
               AND EXISTS (SELECT 1 FROM chat_group_members gm
                           WHERE gm."groupId" = t."groupId" AND gm."botId" = $4)
               AND "#,
            conversation_visible_sql!("$1", "$2", "FALSE"),
        ))
        .bind(actor.space_id.as_str())
        .bind(actor.user_id.as_str())
        .bind(thread_id)
        .bind(&routine.bot_id)
        .fetch_optional(pool)
        .await?
    } else {
        None
    };
    let (thread_id, group_id) = match group_chat {
        Some((thread_id, group_id)) => (thread_id, Some(group_id)),
        None => (chat.thread_id, None),
    };
    store.ensure_runs_schema().await?;
    store.ensure_queue_schema().await?;
    let data_key = store.ensure_current_key(actor.space_id.as_str()).await?;
    let mut tx = pool.begin().await?;
    if lock_membership(&mut tx, actor).await?.is_none() {
        return Err(PgStoreError::NotFound);
    }
    let bot: Option<String> = sqlx::query_scalar(
        r#"SELECT id FROM bots WHERE id = $1 AND "spaceId" = $2 AND "archivedAt" IS NULL FOR SHARE"#,
    )
    .bind(&routine.bot_id).bind(actor.space_id.as_str())
    .fetch_optional(&mut *tx).await?;
    if bot.is_none() || !lock_chat(&mut tx, actor, &thread_id, false).await? {
        return Err(PgStoreError::NotFound);
    }

    let row = sqlx::query(concat!(
        r#"SELECT rt.prompt, rt."modelProvider", rt."modelId", rt."thinkingLevel"
           FROM routines rt JOIN bots b ON b.id = rt."botId" AND b."spaceId" = rt."spaceId"
           WHERE rt.id = $3 AND rt."spaceId" = $1 AND rt."botId" = $4
             AND (rt."memberUserId" IS NULL OR b."conversationMode" = 'private')
             AND ($5::text IS NULL OR (rt."threadId" = $6 AND EXISTS (
                 SELECT 1 FROM chat_group_members gm WHERE gm."groupId" = $5 AND gm."botId" = b.id
             ))) AND "#,
        routine_visible_sql!("$2"),
        " FOR SHARE OF rt",
    ))
    .bind(actor.space_id.as_str())
    .bind(actor.user_id.as_str())
    .bind(&routine.id)
    .bind(&routine.bot_id)
    .bind(group_id.as_deref())
    .bind(&thread_id)
    .fetch_optional(&mut *tx)
    .await?
    .ok_or(PgStoreError::NotFound)?;

    if let Some(nonce) = nonce
        && let Some(receipt) = replay(&mut tx, actor, routine, nonce).await?
    {
        tx.commit().await?;
        return Ok(receipt);
    }

    let now = Utc::now();
    let task_id = unique_id("task");
    let run_id = unique_id("run");
    let prompt: String = row.try_get("prompt")?;
    let model_provider: Option<String> = row.try_get("modelProvider")?;
    let model_id: Option<String> = row.try_get("modelId")?;
    let thinking_level: Option<String> = row.try_get("thinkingLevel")?;
    let location = |table: &str, row: &str| ContentLocation {
        table: table.to_owned(),
        column: "prompt".into(),
        row_id: row.to_owned(),
        owner: thread_id.clone(),
    };
    let task_prompt = match &data_key {
        Some(key) => {
            rakazo_auth::content_crypto::seal_text(key, &location("tasks", &task_id), &prompt)
        }
        None => prompt.clone(),
    };
    let mirror_prompt = match &data_key {
        Some(key) => seal_mirror_prompt(key, &location("rakazo_runs", &run_id), &prompt),
        None => prompt,
    };
    sqlx::query(
        r#"INSERT INTO tasks (id, "spaceId", "botId", "threadId", "userId", prompt, status, "createdAt", "updatedAt")
           VALUES ($1, $2, $3, $4, $5, $6, 'queued', $7, $7)"#,
    )
    .bind(&task_id).bind(actor.space_id.as_str()).bind(&routine.bot_id).bind(&thread_id)
    .bind(actor.user_id.as_str()).bind(task_prompt).bind(now)
    .execute(&mut *tx).await?;
    let inserted = sqlx::query(
        r#"INSERT INTO runs (id, "spaceId", "botId", "threadId", "taskId", "userId", status, trigger,
             "modelProvider", "modelId", "thinkingLevel", "clientNonce", "routineId", "createdAt", "updatedAt")
           VALUES ($1, $2, $3, $4, $5, $6, 'queued', 'routine', $7, $8, $9, $10, $11, $12, $12)
           ON CONFLICT ("spaceId", "clientNonce") DO NOTHING"#,
    )
    .bind(&run_id).bind(actor.space_id.as_str()).bind(&routine.bot_id).bind(&thread_id)
    .bind(&task_id).bind(actor.user_id.as_str()).bind(&model_provider).bind(&model_id)
    .bind(thinking_level).bind(nonce).bind(&routine.id).bind(now)
    .execute(&mut *tx).await?;
    if inserted.rows_affected() == 0 {
        tx.rollback().await?;
        let mut conn = pool.acquire().await?;
        return match nonce {
            Some(nonce) => replay(&mut conn, actor, routine, nonce)
                .await?
                .ok_or(PgStoreError::NotFound),
            None => Err(PgStoreError::Db(
                "Routine run insertion did not return a row".into(),
            )),
        };
    }
    sqlx::query(
        "INSERT INTO public.rakazo_runs
         (run_id, bot_id, thread_id, prompt, model_provider, model_id, status, status_history,
          task_id, space_id, user_id, created_at, updated_at, trigger)
         VALUES ($1,$2,$3,$4,$5,$6,'queued','[\"queued\"]'::jsonb,$7,$8,$9,$10,$10,'routine')",
    )
    .bind(&run_id)
    .bind(&routine.bot_id)
    .bind(&thread_id)
    .bind(mirror_prompt)
    .bind(model_provider)
    .bind(model_id)
    .bind(&task_id)
    .bind(actor.space_id.as_str())
    .bind(actor.user_id.as_str())
    .bind(now)
    .execute(&mut *tx)
    .await?;
    sqlx::query(rakazo_db::ENQUEUE_JOB_SQL)
        .bind("run.continue")
        .bind(serde_json::json!({"runId": run_id}))
        .bind(None::<String>)
        .bind(now)
        .bind(None::<i32>)
        .bind(Some(format!("run:{run_id}")))
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(RoutineReceipt { run_id, group_id })
}

pub(crate) async fn history(
    pool: &sqlx::PgPool,
    space_id: &str,
    user_id: &str,
    input: &rakazo_contracts::routines::RoutineHistoryInput,
    limit: i64,
) -> PgStoreResult<rakazo_contracts::routines::RoutineHistory> {
    use rakazo_contracts::{
        ids::{Id, IsoDate, RunStatus},
        routines::{RoutineHistory, RoutineRun, RoutineRunCursor},
    };
    let before = input
        .before
        .as_ref()
        .map(|cursor| cursor.created_at.to_chrono().to_utc());
    let rows = sqlx::query(concat!(
        r#"SELECT page.*, b.id AS bot_id
           FROM routines rt JOIN bots b ON b.id = rt."botId" AND b."spaceId" = rt."spaceId"
           LEFT JOIN LATERAL (
             SELECT r.id AS run_id, r.status, r."createdAt", r."startedAt", r."lateSince", r."completedAt",
                    t."groupId", m.id AS message_id
             FROM runs r JOIN threads t ON t.id = r."threadId" AND t."spaceId" = r."spaceId"
             LEFT JOIN LATERAL (
               SELECT id FROM messages
               WHERE "threadId" = t.id AND "runId" = r.id AND role = 'bot'
               ORDER BY seq LIMIT 1
             ) m ON true
             WHERE r."routineId" = rt.id AND r."botId" = b.id
               AND ($4::timestamptz IS NULL OR (r."createdAt", r.id) < ($4, $5))
               AND "#, thread_history_sql!("$1", "$2"), r#"
             ORDER BY r."createdAt" DESC, r.id DESC LIMIT $6
           ) page ON true
           WHERE rt.id = $3 AND rt."spaceId" = $1 AND b."archivedAt" IS NULL AND "#,
        space_member_sql!("$1", "$2"), " AND ", routine_visible_sql!("$2"),
        r#" ORDER BY page."createdAt" DESC, page.run_id DESC"#,
    ))
    .bind(space_id).bind(user_id).bind(input.routine_id.as_str()).bind(before)
    .bind(input.before.as_ref().map(|cursor| cursor.id.as_str())).bind(limit + 1)
    .fetch_all(pool).await?;
    if rows.is_empty() {
        return Err(PgStoreError::NotFound);
    }
    let has_more = rows.len() > limit as usize;
    let mut runs = Vec::new();
    fn id(value: String) -> PgStoreResult<Id> {
        Id::new(value).map_err(|_| PgStoreError::Db("Invalid stored identifier".into()))
    }
    for row in rows.iter().take(limit as usize) {
        let Some(run_id) = row.try_get::<Option<String>, _>("run_id")? else {
            break;
        };
        let status: RunStatus =
            serde_json::from_value(serde_json::Value::String(row.try_get("status")?))
                .map_err(|_| PgStoreError::Db("Invalid routine run status".into()))?;
        let timestamp = |column| -> PgStoreResult<Option<IsoDate>> {
            crate::pg_timestamp::optional_utc_timestamp(row, column)?
                .map(|date| {
                    let precision = if date.timestamp_subsec_micros().is_multiple_of(1_000) {
                        chrono::SecondsFormat::Millis
                    } else {
                        chrono::SecondsFormat::Micros
                    };
                    IsoDate::new(date.to_rfc3339_opts(precision, true))
                })
                .transpose()
                .map_err(|_| PgStoreError::Db("Invalid stored run timestamp".into()))
        };
        runs.push(RoutineRun {
            id: id(run_id)?,
            bot_id: id(row.try_get("bot_id")?)?,
            group_id: row
                .try_get::<Option<String>, _>("groupId")?
                .map(id)
                .transpose()?,
            status,
            error: (status == RunStatus::Failed)
                .then(|| "The bot could not finish this run.".to_owned()),
            created_at: timestamp("createdAt")?
                .ok_or_else(|| PgStoreError::Db("Missing run creation time".into()))?,
            started_at: timestamp("startedAt")?,
            late_since: timestamp("lateSince")?,
            completed_at: timestamp("completedAt")?,
            message_id: row
                .try_get::<Option<String>, _>("message_id")?
                .map(id)
                .transpose()?,
        });
    }
    let next_cursor = runs
        .last()
        .filter(|_| has_more)
        .map(|run| RoutineRunCursor {
            id: run.id.clone(),
            created_at: run.created_at.clone(),
        });
    Ok(RoutineHistory { runs, next_cursor })
}

pub(crate) async fn stop_run(
    store: &PgStore,
    actor: &Actor,
    input: &rakazo_contracts::routines::StopRunInput,
) -> PgStoreResult<()> {
    store.ensure_runs_schema().await?;
    use rakazo_db::run_cancellation::{
        append_cancellation_event, cancel_locked_thread_run, notify_cancellation_event,
    };

    let pool = store.pool();
    let space_id = actor.space_id.as_str();
    let bot_id = input.bot_id.as_str();
    let run_id = input.run_id.as_str();
    let mut tx = pool.begin().await?;
    if lock_membership(&mut tx, actor).await?.is_none() {
        return Err(PgStoreError::NotFound);
    }
    let bot: Option<String> = sqlx::query_scalar(
        r#"SELECT id FROM bots WHERE id = $1 AND "spaceId" = $2 AND "archivedAt" IS NULL FOR SHARE"#,
    )
    .bind(bot_id)
    .bind(space_id)
    .fetch_optional(&mut *tx)
    .await?;
    if bot.is_none() {
        return Err(PgStoreError::NotFound);
    }

    // Lock the historical conversation before either run table, as the worker does.
    let thread_id: Option<String> = sqlx::query_scalar(concat!(
        r#"SELECT t.id
           FROM runs r
           JOIN threads t ON t.id = r."threadId" AND t."spaceId" = r."spaceId"
           JOIN routines rt ON rt.id = r."routineId" AND rt."spaceId" = r."spaceId"
                  AND rt."botId" = r."botId"
           JOIN bots b ON b.id = r."botId" AND b."spaceId" = r."spaceId"
           WHERE r.id = $3 AND r."routineId" = $4 AND r."botId" = $5 AND "#,
        thread_history_sql!("$1", "$2"),
        " AND ",
        routine_visible_sql!("$2"),
        " FOR UPDATE OF t",
    ))
    .bind(space_id)
    .bind(actor.user_id.as_str())
    .bind(run_id)
    .bind(input.routine_id.as_str())
    .bind(bot_id)
    .fetch_optional(&mut *tx)
    .await?;
    let Some(thread_id) = thread_id else {
        return Ok(());
    };

    if !cancel_locked_thread_run(&mut tx, run_id, &thread_id, space_id, bot_id).await? {
        tx.commit().await?;
        return Ok(());
    }
    let seq = append_cancellation_event(&mut tx, &thread_id, bot_id, run_id, serde_json::json!({}))
        .await?;
    tx.commit().await?;
    notify_cancellation_event(pool, &thread_id, run_id, seq).await;
    Ok(())
}
