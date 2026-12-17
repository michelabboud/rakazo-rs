//! Trying a failed reply again (ORG-15): `threads/retry`'s
//! transaction. TS source:
//! `apps/api/src/threads/thread-retry.ts`
//! (`retryThreadRun`, `findRetryableReplySource` — the
//! source question already ported in `thread_snapshot`).
//!
//! Order (Y1): the shared space lock (`spaceTakesWork`)
//! -> a group's row and active members -> the thread
//! row `FOR UPDATE` -> the runs. A retry is made once:
//! a repeat answers the run the first attempt made.

use chrono::{DateTime, NaiveDateTime, Utc};
use sqlx::{PgConnection, PgPool, Row};

use crate::chat_blocks::new_id;
use crate::system_tx::{Isolation, begin, is_conflict};
use crate::thread_snapshot::{RunRow, SnapshotError, find_retryable_reply_source};

/// The refusals of the retry (Y2-Y5), in TS terms; the
/// RPC layer maps codes.
#[derive(Debug, thiserror::Error)]
pub enum RetryError {
    /// TS `IsolationError`: not this thread's run, or
    /// another thread's or person's retry.
    #[error("Resource not found")]
    Isolation,
    /// A retry that can no longer be made (Y5).
    #[error("This reply can no longer be retried.")]
    Stale,
    #[error("Stop teaching first")]
    Teaching,
    /// The space is being deleted or paused (Y1).
    #[error("Space deletion is already in progress")]
    SpaceBusy,
    #[error(transparent)]
    Database(#[from] sqlx::Error),
}

pub type RetryResult<T> = Result<T, RetryError>;

/// The conversation a retry acts on, already resolved
/// and access-checked by the caller.
#[derive(Clone, Copy, Debug)]
pub enum RetryTarget<'a> {
    Bot { bot_id: &'a str, thread_id: &'a str },
    Group { group_id: &'a str, thread_id: &'a str },
}

impl RetryTarget<'_> {
    pub fn thread_id(&self) -> &str {
        match self {
            RetryTarget::Bot { thread_id, .. } | RetryTarget::Group { thread_id, .. } => thread_id,
        }
    }
}

/// What a retry answered: the run it made (with the
/// meta event's sequence, for the wake-up), or the run
/// an earlier attempt already made (woken again).
#[derive(Clone, Debug)]
pub enum RetryOutcome {
    Created { run_id: String, seq: i32 },
    Existing { run_id: String, status: String },
}

/// TS `spaceTakesWork`: the space lock shared until the
/// transaction ends, so a deletion claim or a pause
/// either committed first and is seen here or waits.
async fn space_takes_work(tx: &mut PgConnection, space_id: &str) -> RetryResult<bool> {
    crate::system_tx::lock_name_shared(tx, space_id).await?;
    let row = sqlx::query(
        r#"SELECT "deletingAt", "pausedAt" FROM spaces WHERE id = $1"#,
    )
    .bind(space_id)
    .fetch_optional(&mut *tx)
    .await?;
    let Some(row) = row else {
        return Ok(true);
    };
    let deleting_at: Option<NaiveDateTime> = row.try_get("deletingAt")?;
    let paused_at: Option<NaiveDateTime> = row.try_get("pausedAt")?;
    Ok(deleting_at.is_none() && paused_at.is_none())
}

/// TS `lockAndLoadGroupMembers`: the group row locked,
/// its active members; fewer than two is the 404.
async fn lock_group_members(
    tx: &mut PgConnection,
    space_id: &str,
    group_id: &str,
    thread_id: &str,
) -> RetryResult<Vec<String>> {
    let locked: Vec<String> = sqlx::query_scalar(
        r#"SELECT id FROM chat_groups
           WHERE id = $1 AND "spaceId" = $2 AND "archivedAt" IS NULL
             AND EXISTS (SELECT 1 FROM threads t WHERE t.id = $3 AND t."groupId" = $1)
           FOR NO KEY UPDATE"#,
    )
    .bind(group_id)
    .bind(space_id)
    .bind(thread_id)
    .fetch_all(&mut *tx)
    .await?;
    if locked.len() != 1 {
        return Err(RetryError::Isolation);
    }
    let members: Vec<String> = sqlx::query_scalar(
        r#"SELECT m."botId" FROM chat_group_members m
           JOIN bots b ON b.id = m."botId" AND b."archivedAt" IS NULL
           WHERE m."groupId" = $1 AND b."spaceId" = $2
           ORDER BY m."createdAt" ASC, m."botId" ASC"#,
    )
    .bind(group_id)
    .bind(space_id)
    .fetch_all(&mut *tx)
    .await?;
    if (members.len() as i64) < rakazo_contracts::spaces::GROUP_MEMBER_MIN as i64 {
        return Err(RetryError::Isolation);
    }
    Ok(members)
}

/// TS `teachingHoldsChat` for the bot kind (Y4's
/// teaching guard): a recording lesson holds the chat
/// for the teacher, and for everyone on a shared bot.
async fn teaching_holds_chat(
    tx: &mut PgConnection,
    space_id: &str,
    user_id: &str,
    bot_id: &str,
) -> RetryResult<bool> {
    let held: bool = sqlx::query_scalar(
        r#"SELECT EXISTS (
             SELECT 1 FROM taught_skills ts
             JOIN bots b ON b.id = ts."botId"
             WHERE ts."spaceId" = $1 AND ts."botId" = $2 AND ts.status = 'recording'
               AND (ts."userId" = $3 OR b."conversationMode" <> 'private'))"#,
    )
    .bind(space_id)
    .bind(bot_id)
    .bind(user_id)
    .fetch_one(&mut *tx)
    .await?;
    Ok(held)
}

fn naive(value: NaiveDateTime) -> DateTime<Utc> {
    value.and_utc()
}

fn naive_opt(value: Option<NaiveDateTime>) -> Option<DateTime<Utc>> {
    value.map(naive)
}

/// Retry a failed run (Y1-Y7), three attempts.
pub async fn retry_run(
    pool: &PgPool,
    space_id: &str,
    user_id: &str,
    target: &RetryTarget<'_>,
    failed_run_id: &str,
) -> RetryResult<RetryOutcome> {
    let mut attempt = 0;
    loop {
        attempt += 1;
        let mut tx = begin(
            pool,
            "retry a failed run",
            Isolation::Serializable,
        )
        .await?;
        match retry_once(&mut tx, space_id, user_id, target, failed_run_id).await {
            Ok(outcome) => {
                tx.commit().await?;
                return Ok(outcome);
            }
            Err(RetryError::Database(ref error))
                if attempt < 3 && (is_conflict(error) || is_unique(error)) =>
            {
                continue;
            }
            Err(error) => return Err(error),
        }
    }
}

fn is_unique(error: &sqlx::Error) -> bool {
    error
        .as_database_error()
        .and_then(|db| db.code())
        .map(|code| code == "23505")
        .unwrap_or(false)
}

async fn retry_once(
    tx: &mut PgConnection,
    space_id: &str,
    user_id: &str,
    target: &RetryTarget<'_>,
    failed_run_id: &str,
) -> RetryResult<RetryOutcome> {
    if !space_takes_work(tx, space_id).await? {
        return Err(RetryError::SpaceBusy);
    }
    let group_id = match target {
        RetryTarget::Group { group_id, .. } => Some(*group_id),
        RetryTarget::Bot { .. } => None,
    };
    let members: Option<Vec<String>> = match group_id {
        Some(group_id) => Some(
            lock_group_members(tx, space_id, group_id, target.thread_id()).await?,
        ),
        None => None,
    };
    let locked: Option<String> = sqlx::query_scalar(
        r#"SELECT id FROM threads WHERE id = $1 FOR UPDATE"#,
    )
    .bind(target.thread_id())
    .fetch_optional(&mut *tx)
    .await?;
    if locked.is_none() {
        return Err(RetryError::Isolation);
    }

    // Y2: a retry already made answers again — unless it
    // is another thread's or person's (404), cancelled,
    // or its bot left the group (409).
    let existing = sqlx::query(
        r#"SELECT id, status, "threadId", "userId", "botId" FROM runs
           WHERE "retryOfRunId" = $1"#,
    )
    .bind(failed_run_id)
    .fetch_optional(&mut *tx)
    .await?;
    if let Some(existing) = existing {
        let existing_thread: String = existing.try_get("threadId")?;
        let existing_user: String = existing.try_get("userId")?;
        if existing_thread != target.thread_id() || existing_user != user_id {
            return Err(RetryError::Isolation);
        }
        let status: String = existing.try_get("status")?;
        let bot_id: String = existing.try_get("botId")?;
        let bot_gone = members
            .as_ref()
            .map(|members| !members.iter().any(|member| member == &bot_id))
            .unwrap_or(false);
        if status == "cancelled" || bot_gone {
            return Err(RetryError::Stale);
        }
        return Ok(RetryOutcome::Existing {
            run_id: existing.try_get("id")?,
            status,
        });
    }

    // Y3/Y4: the failed run itself, in this space and
    // thread, still retryable from its source message.
    let failed = sqlx::query(
        r#"SELECT r.id, r."userId", r."botId", r."threadId", r."taskId",
                  r.status, r.trigger, r."routineId", NULL::text AS routine_name,
                  r."modelProvider", r."modelId", r.error, r."sourceMessageId",
                  r."retryOfRunId", r."startedAt", r."completedAt",
                  r."createdAt", r."updatedAt",
                  r."groupReplyOptional", r."modelPinned", r."thinkingLevel",
                  t.prompt AS task_prompt
           FROM runs r
           JOIN tasks t ON t.id = r."taskId"
           WHERE r.id = $1 AND r."spaceId" = $2 AND r."threadId" = $3"#,
    )
    .bind(failed_run_id)
    .bind(space_id)
    .bind(target.thread_id())
    .fetch_optional(&mut *tx)
    .await?;
    let Some(failed) = failed else {
        return Err(RetryError::Isolation);
    };
    let bot_id: String = failed.try_get("botId")?;
    if let Some(members) = &members
        && !members.iter().any(|member| member == &bot_id)
    {
        return Err(RetryError::Stale);
    }
    let run_row = RunRow {
        id: failed.try_get("id")?,
        user_id: failed.try_get("userId")?,
        bot_id: bot_id.clone(),
        thread_id: failed.try_get("threadId")?,
        task_id: failed.try_get("taskId")?,
        status: failed.try_get("status")?,
        trigger: failed.try_get("trigger")?,
        routine_id: failed.try_get("routineId")?,
        routine_name: None,
        model_provider: failed.try_get("modelProvider")?,
        model_id: failed.try_get("modelId")?,
        error: failed.try_get("error")?,
        source_message_id: failed.try_get("sourceMessageId")?,
        retry_of_run_id: failed.try_get("retryOfRunId")?,
        started_at: naive_opt(failed.try_get("startedAt")?),
        completed_at: naive_opt(failed.try_get("completedAt")?),
        created_at: naive(failed.try_get("createdAt")?),
        updated_at: naive(failed.try_get("updatedAt")?),
    };
    let source_id = find_retryable_reply_source(tx, space_id, &run_row, Some(user_id))
        .await
        .map_err(|error| match error {
            SnapshotError::Database(inner) => RetryError::Database(inner),
            other => RetryError::Database(sqlx::Error::Configuration(Box::new(
                std::io::Error::other(other.to_string()),
            ))),
        })?;
    let Some(source_id) = source_id else {
        return Err(RetryError::Stale);
    };
    if matches!(target, RetryTarget::Bot { .. })
        && teaching_holds_chat(tx, space_id, user_id, &bot_id).await?
    {
        return Err(RetryError::Teaching);
    }

    // Y6: the new run, from the failed run's task prompt,
    // trigger and pin; the source message repoints to it
    // when it pointed at the failed run.
    let task_prompt: String = failed.try_get("task_prompt")?;
    let trigger: String = failed.try_get("trigger")?;
    let group_reply_optional: bool = failed.try_get("groupReplyOptional")?;
    let model_pinned: bool = failed.try_get("modelPinned")?;
    let pin_provider: Option<String> = failed.try_get("modelProvider")?;
    let pin_model: Option<String> = failed.try_get("modelId")?;
    let pin_thinking: Option<String> = failed.try_get("thinkingLevel")?;
    let task_id = new_id("task");
    sqlx::query(
        r#"INSERT INTO tasks (id, "spaceId", "botId", "threadId", "userId", prompt, status, "createdAt", "updatedAt")
           VALUES ($1, $2, $3, $4, $5, $6, 'queued', now(), now())"#,
    )
    .bind(&task_id)
    .bind(space_id)
    .bind(&bot_id)
    .bind(target.thread_id())
    .bind(user_id)
    .bind(&task_prompt)
    .execute(&mut *tx)
    .await?;
    let run_id = new_id("run");
    sqlx::query(
        r#"INSERT INTO runs (id, "spaceId", "botId", "threadId", "taskId", "userId", status, trigger,
                             "groupReplyOptional", "sourceMessageId", "retryOfRunId",
                             "modelProvider", "modelId", "thinkingLevel", "modelPinned",
                             "createdAt", "updatedAt")
           VALUES ($1, $2, $3, $4, $5, $6, 'queued', $7, $8, $9, $10, $11, $12, $13, $14, now(), now())"#,
    )
    .bind(&run_id)
    .bind(space_id)
    .bind(&bot_id)
    .bind(target.thread_id())
    .bind(&task_id)
    .bind(user_id)
    .bind(&trigger)
    .bind(group_reply_optional)
    .bind(&source_id)
    .bind(failed_run_id)
    .bind(if model_pinned { &pin_provider } else { &None })
    .bind(if model_pinned { &pin_model } else { &None })
    .bind(if model_pinned { &pin_thinking } else { &None })
    .bind(model_pinned)
    .execute(&mut *tx)
    .await?;

    let source_run: Option<Option<String>> = sqlx::query_scalar(
        r#"SELECT "runId" FROM messages WHERE id = $1"#,
    )
    .bind(&source_id)
    .fetch_optional(&mut *tx)
    .await?;
    if source_run.flatten().as_deref() == Some(failed_run_id) {
        sqlx::query(r#"UPDATE messages SET "runId" = $2 WHERE id = $1"#)
            .bind(&source_id)
            .bind(&run_id)
            .execute(&mut *tx)
            .await?;
    }
    if let Some(group_id) = group_id {
        sqlx::query(
            r#"UPDATE chat_groups SET "updatedAt" = now() WHERE id = $1"#,
        )
        .bind(group_id)
        .execute(&mut *tx)
        .await?;
    }
    // Y7: the meta event in this transaction.
    let seq: i32 = sqlx::query_scalar(
        r#"WITH numbered AS (
               UPDATE threads t
               SET "nextEventSeq" = GREATEST(t."nextEventSeq",
                   COALESCE((SELECT MAX(e.seq) + 1 FROM events e WHERE e."threadId" = t.id), 0)) + 1
               WHERE t.id = $1
               RETURNING t."spaceId", t."nextEventSeq" - 1 AS seq
           )
           INSERT INTO events (id, "spaceId", "threadId", "botId", seq, type, payload, "runId")
           SELECT 'evt_' || gen_random_uuid(), "spaceId", $1, $2, seq, 'thread.meta', $3, $4
           FROM numbered RETURNING seq"#,
    )
    .bind(target.thread_id())
    .bind(&bot_id)
    .bind(serde_json::json!({ "retryQueued": true }))
    .bind(&run_id)
    .fetch_one(&mut *tx)
    .await?;
    Ok(RetryOutcome::Created { run_id, seq })
}
