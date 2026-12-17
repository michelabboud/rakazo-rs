//! Group archive, restore and remove (ORG-10).
//! TS source: `packages/db/src/spaces/groups.ts`
//! (`archiveGroup`, `restoreGroup`, `removeGroup`,
//! `lockSpaceGroup`) and `packages/db/src/computers/
//! computers.ts` (`restoreBotUnderComputerQuota`).

use chrono::{DateTime, NaiveDateTime, Utc};
use serde_json::json;
use sqlx::{PgConnection, PgPool, Row};

use crate::queue::{Job, PgJobQueue};
use crate::row_cascade::{self, PageShareSecret, WorkerRows};
use crate::run_teardown::{
    ComputerUse, StoppedWork, active_conversation_runs, cancel_runs, delete_transient_events,
};
use crate::space_changes;
use crate::system_tx::{self, Isolation};

/// The refusals of the group procedures. The handler maps
/// each variant to its TS code and text.
#[derive(Debug, thiserror::Error)]
pub enum GroupError {
    /// TS `IsolationError` ("Resource not found").
    #[error("Resource not found")]
    NotFound,
    /// TS `ComputerLimitError`: a restore would re-link a
    /// computer over its owner's limit.
    #[error("User computer limit ({0}) reached")]
    ComputerLimit(i64),
    #[error("{0}")]
    Message(String),
    #[error(transparent)]
    Database(#[from] sqlx::Error),
}

pub type GroupResult<T> = Result<T, GroupError>;

impl From<crate::error::DbError> for GroupError {
    fn from(error: crate::error::DbError) -> Self {
        match error {
            crate::error::DbError::Sqlx(inner) => GroupError::Database(inner),
            other => GroupError::Message(other.to_string()),
        }
    }
}

/// What a remove hands the route after commit (R4, R5):
/// the stopped work, the memory target read before the
/// delete, the stored-file keys and the share secrets.
#[derive(Clone, Debug)]
pub struct RemovedGroup {
    pub work: StoppedWork,
    pub memory: Option<MemoryTarget>,
    pub artifact_keys: Vec<String>,
    pub share_secrets: Vec<PageShareSecret>,
}

/// R5's purge target, read before the delete.
#[derive(Clone, Debug)]
pub struct MemoryTarget {
    pub thread_id: String,
    pub generation: i32,
    pub bot_ids: Vec<String>,
}

/// Lock the group row in this space (TS `lockSpaceGroup`):
/// `FOR NO KEY UPDATE`, or `FOR UPDATE` when deleting.
/// A missing or foreign group is the 404.
async fn lock_group(
    tx: &mut PgConnection,
    space_id: &str,
    group_id: &str,
    for_delete: bool,
) -> GroupResult<()> {
    let locked: Vec<String> = if for_delete {
        sqlx::query_scalar(
            r#"SELECT id FROM chat_groups WHERE id = $1 AND "spaceId" = $2 FOR UPDATE"#,
        )
        .bind(group_id)
        .bind(space_id)
        .fetch_all(&mut *tx)
        .await?
    } else {
        sqlx::query_scalar(
            r#"SELECT id FROM chat_groups WHERE id = $1 AND "spaceId" = $2 FOR NO KEY UPDATE"#,
        )
        .bind(group_id)
        .bind(space_id)
        .fetch_all(&mut *tx)
        .await?
    };
    if locked.len() != 1 {
        return Err(GroupError::NotFound);
    }
    Ok(())
}

/// The conversation runs snapshot of the resume path
/// (A2): cancelled runs of the conversation that still
/// hold a lease later than the epoch, with their
/// computer uses. None left is the 404.
async fn resume_teardown(
    tx: &mut PgConnection,
    thread_id: &str,
) -> GroupResult<StoppedWork> {
    let run_ids: Vec<String> = sqlx::query_scalar(
        r#"SELECT id FROM runs
           WHERE status = 'cancelled'
             AND ("threadId" = $1
                  OR (trigger = $2 AND "sourceMessageId" IN
                      (SELECT id FROM messages WHERE "threadId" = $1)))"#,
    )
    .bind(thread_id)
    .bind(rakazo_core::runs::run_state::BACKGROUND_HELPER_TRIGGER)
    .fetch_all(&mut *tx)
    .await?;
    let computers: Vec<ComputerUse> = if run_ids.is_empty() {
        Vec::new()
    } else {
        let rows = sqlx::query(
            r#"SELECT l."botId", l."computerId", l."runId", l.fence,
                      c."providerRef", c.kind
               FROM computer_execution_leases l
               JOIN computers c ON c.id = l."computerId"
               WHERE l."runId" = ANY($1)
                 AND l."expiresAt" > '1970-01-01 00:00:00'::timestamp
               ORDER BY l."runId" ASC, l.id ASC"#,
        )
        .bind(&run_ids)
        .fetch_all(&mut *tx)
        .await?;
        let mut uses = Vec::with_capacity(rows.len());
        for row in rows {
            uses.push(ComputerUse {
                bot_id: row.try_get("botId")?,
                computer_id: row.try_get("computerId")?,
                run_id: row.try_get("runId")?,
                fence: i64::from(row.try_get::<i32, _>("fence")?),
                provider_ref: row.try_get("providerRef")?,
                kind: row.try_get("kind")?,
            });
        }
        uses
    };
    if computers.is_empty() {
        return Err(GroupError::NotFound);
    }
    let mut leased: Vec<String> = Vec::new();
    for computer in &computers {
        if !leased.contains(&computer.run_id) {
            leased.push(computer.run_id.clone());
        }
    }
    Ok(StoppedWork {
        run_ids: leased,
        computers,
    })
}

/// Archive a group (A1, A2): cancel the conversation's
/// active runs, delete their transient events, stamp
/// `archivedAt` and unpin. An already-archived group
/// resumes the teardown of its cancelled runs instead.
pub async fn archive(
    pool: &PgPool,
    space_id: &str,
    group_id: &str,
) -> GroupResult<StoppedWork> {
    let mut tx = system_tx::begin(pool, "archive a group", Isolation::ReadCommitted).await?;
    lock_group(&mut tx, space_id, group_id, false).await?;
    let current = sqlx::query(
        r#"SELECT g."archivedAt" AS archived_at, t.id AS thread_id
           FROM chat_groups g
           LEFT JOIN threads t ON t."groupId" = g.id
           WHERE g.id = $1 AND g."spaceId" = $2"#,
    )
    .bind(group_id)
    .bind(space_id)
    .fetch_optional(&mut *tx)
    .await?;
    let Some(current) = current else {
        return Err(GroupError::NotFound);
    };
    let thread_id: Option<String> = current.try_get("thread_id")?;
    let Some(thread_id) = thread_id else {
        return Err(GroupError::NotFound);
    };
    sqlx::query(r#"SELECT id FROM threads WHERE id = $1 FOR UPDATE"#)
        .bind(&thread_id)
        .execute(&mut *tx)
        .await?;
    let archived_at: Option<NaiveDateTime> = current.try_get("archived_at")?;
    if archived_at.is_some() {
        let work = resume_teardown(&mut tx, &thread_id).await?;
        tx.commit().await?;
        return Ok(work);
    }
    let runs = active_conversation_runs(&mut tx, &thread_id, None).await?;
    let work = cancel_runs(&mut tx, &runs, None).await?;
    if !work.run_ids.is_empty() {
        delete_transient_events(&mut tx, &work.run_ids).await?;
    }
    sqlx::query(
        r#"UPDATE chat_groups SET "archivedAt" = now(), pinned = false, "updatedAt" = now()
           WHERE id = $1"#,
    )
    .bind(group_id)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(work)
}

/// The per-user computer cap (TS
/// `resolveMaxComputersPerUser`): 0 means no configured
/// cap; anything else must be a positive integer.
pub fn resolve_max_computers_per_user() -> GroupResult<i64> {
    let raw = std::env::var("SANDBOX_MAX_COMPUTERS_PER_USER").ok();
    let Some(raw) = raw else { return Ok(0) };
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed == "0" {
        return Ok(0);
    }
    let value: f64 = trimmed.parse().map_err(|_| {
        GroupError::Message(
            "SANDBOX_MAX_COMPUTERS_PER_USER must be a positive integer, or 0 for no configured cap"
                .to_owned(),
        )
    })?;
    if !value.is_finite() || value.fract() != 0.0 || value < 1.0 || value > i64::MAX as f64 {
        return Err(GroupError::Message(
            "SANDBOX_MAX_COMPUTERS_PER_USER must be a positive integer, or 0 for no configured cap"
                .to_owned(),
        ));
    }
    Ok(value as i64)
}

/// Computers counting against the owner's limit (TS
/// `countInUseComputersForUser`, restore form): rows with
/// a live bot, plus member-scope computers whose private
/// member bot is live.
async fn count_in_use_computers(
    tx: &mut PgConnection,
    user_id: &str,
) -> GroupResult<i64> {
    let count: i64 = sqlx::query_scalar(
        r#"SELECT count(*) FROM computers c
           WHERE c."userId" = $1
             AND (EXISTS (SELECT 1 FROM bots b
                          WHERE b."computerId" = c.id AND b."archivedAt" IS NULL)
                  OR (c.scope = 'member'
                      AND EXISTS (SELECT 1 FROM bots b
                                  WHERE b.id = c."memberBotId"
                                    AND b."archivedAt" IS NULL
                                    AND b."conversationMode" = 'private')))"#,
    )
    .bind(user_id)
    .fetch_one(&mut *tx)
    .await?;
    Ok(count)
}

/// Unarchive one bot under its computer owner's quota
/// (TS `restoreBotUnderComputerQuota`): the per-user
/// advisory lock (seed 1), the count, then the row.
/// ORG-22 reuses this.
pub async fn restore_bot(
    tx: &mut PgConnection,
    user_id: &str,
    bot_id: &str,
    computer_id: &str,
) -> GroupResult<()> {
    let limit = resolve_max_computers_per_user()?;
    if limit > 0 {
        sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 1))")
            .bind(user_id)
            .execute(&mut *tx)
            .await?;
        // A computer another live bot already references
        // adds nothing to the count when re-linked.
        let already_live: bool = sqlx::query_scalar(
            r#"SELECT EXISTS(SELECT 1 FROM bots
                            WHERE "computerId" = $1 AND "archivedAt" IS NULL)"#,
        )
        .bind(computer_id)
        .fetch_one(&mut *tx)
        .await?;
        if !already_live && count_in_use_computers(tx, user_id).await? >= limit {
            return Err(GroupError::ComputerLimit(limit));
        }
    }
    sqlx::query(r#"UPDATE bots SET "archivedAt" = NULL, "updatedAt" = now() WHERE id = $1"#)
        .bind(bot_id)
        .execute(&mut *tx)
        .await?;
    Ok(())
}

/// Restore a group (A3): every archived member bot comes
/// back in member order, each within its computer
/// owner's quota, all in one transaction — one that does
/// not fit leaves everything archived. Returns the
/// member bot ids in member order.
pub async fn restore(
    pool: &PgPool,
    space_id: &str,
    group_id: &str,
) -> GroupResult<Vec<String>> {
    let mut tx = system_tx::begin(pool, "restore a group", Isolation::ReadCommitted).await?;
    lock_group(&mut tx, space_id, group_id, false).await?;
    let rows = sqlx::query(
        r#"SELECT b.id AS bot_id, b."computerId" AS computer_id, c."userId" AS owner_id
           FROM chat_group_members m
           JOIN bots b ON b.id = m."botId"
           LEFT JOIN computers c ON c.id = b."computerId"
           WHERE m."groupId" = $1 AND b."archivedAt" IS NOT NULL
           ORDER BY m."createdAt" ASC, m."botId" ASC"#,
    )
    .bind(group_id)
    .fetch_all(&mut *tx)
    .await?;
    for row in &rows {
        let bot_id: String = row.try_get("bot_id")?;
        let computer_id: Option<String> = row.try_get("computer_id")?;
        let owner_id: Option<String> = row.try_get("owner_id")?;
        match (computer_id.as_deref(), owner_id.as_deref()) {
            (Some(computer_id), Some(owner_id)) => {
                restore_bot(&mut tx, owner_id, &bot_id, computer_id).await?;
            }
            _ => {
                sqlx::query(
                    r#"UPDATE bots SET "archivedAt" = NULL, "updatedAt" = now() WHERE id = $1"#,
                )
                .bind(&bot_id)
                .execute(&mut *tx)
                .await?;
            }
        }
    }
    sqlx::query(
        r#"UPDATE chat_groups SET "archivedAt" = NULL, "updatedAt" = now() WHERE id = $1"#,
    )
    .bind(group_id)
    .execute(&mut *tx)
    .await?;
    let members: Vec<String> = sqlx::query_scalar(
        r#"SELECT "botId" FROM chat_group_members
           WHERE "groupId" = $1 ORDER BY "createdAt" ASC, "botId" ASC"#,
    )
    .bind(group_id)
    .fetch_all(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(members)
}

/// Remove a group (R1-R3): cancel the thread's active runs
/// first so their leases can be released, read what the
/// database does not remove (worker rows, share secrets,
/// file keys), delete the group row, and let the foreign
/// keys take the rest. A group without members is the 404.
pub async fn remove(
    pool: &PgPool,
    space_id: &str,
    group_id: &str,
) -> GroupResult<RemovedGroup> {
    let mut tx = system_tx::begin(pool, "remove a group", Isolation::ReadCommitted).await?;
    lock_group(&mut tx, space_id, group_id, false).await?;
    let thread_row = sqlx::query(
        r#"SELECT id, "historyCompactionGeneration" AS generation
           FROM threads WHERE "groupId" = $1"#,
    )
    .bind(group_id)
    .fetch_optional(&mut *tx)
    .await?;
    // Wait out the thread's writers before the exclusive lock.
    if let Some(row) = &thread_row {
        let thread_id: String = row.try_get("id")?;
        sqlx::query(r#"SELECT id FROM threads WHERE id = $1 FOR UPDATE"#)
            .bind(&thread_id)
            .execute(&mut *tx)
            .await?;
    }
    lock_group(&mut tx, space_id, group_id, true).await?;
    let members: Vec<String> = sqlx::query_scalar(
        r#"SELECT "botId" FROM chat_group_members
           WHERE "groupId" = $1 ORDER BY "createdAt" ASC, "botId" ASC"#,
    )
    .bind(group_id)
    .fetch_all(&mut *tx)
    .await?;
    if members.is_empty() {
        return Err(GroupError::NotFound);
    }
    let thread: Option<(String, i32)> = match &thread_row {
        Some(row) => Some((row.try_get("id")?, row.try_get("generation")?)),
        None => None,
    };
    let runs = match &thread {
        Some((thread_id, _)) => {
            active_conversation_runs(&mut tx, thread_id, None).await?
        }
        None => Vec::new(),
    };
    let work = cancel_runs(&mut tx, &runs, None).await?;
    let learned: Vec<String> = match &thread {
        Some((thread_id, _)) => {
            sqlx::query_scalar(
                r#"SELECT DISTINCT "botId" FROM runs WHERE "threadId" = $1"#,
            )
            .bind(thread_id)
            .fetch_all(&mut *tx)
            .await?
        }
        None => Vec::new(),
    };
    if let Some((thread_id, _)) = &thread {
        row_cascade::delete_worker_rows(&mut tx, WorkerRows::Threads(std::slice::from_ref(thread_id)))
            .await?;
    }
    let remains = row_cascade::delete_groups(&mut tx, &[group_id.to_owned()]).await?;
    tx.commit().await?;

    let mut artifact_keys = remains.artifact_keys;
    artifact_keys.extend(remains.pages.image_keys.iter().cloned());
    let memory = thread.map(|(thread_id, generation)| {
        let mut bot_ids: Vec<String> = Vec::new();
        for bot in members.iter().chain(learned.iter()) {
            if !bot_ids.contains(bot) {
                bot_ids.push(bot.clone());
            }
        }
        MemoryTarget {
            thread_id,
            generation,
            bot_ids,
        }
    });
    Ok(RemovedGroup {
        work,
        memory,
        artifact_keys,
        share_secrets: remains.pages.share_secrets,
    })
}

/// Turn back on the routines archiving turned off (A4,
/// TS `resumeRoutinesAfterRestore`): the restoring
/// member's own marked routines whose bots are live
/// again, each under its row lock with its wakeup in the
/// same transaction. A one-time routine stays off; an
/// already-active one only loses its mark. Spaces of the
/// initially marked routines get the `routines` signal.
pub async fn resume_routines_after_restore(
    pool: &PgPool,
    user_id: &str,
    bot_ids: &[String],
) -> GroupResult<()> {
    if bot_ids.is_empty() {
        return Ok(());
    }
    let marked_rows = sqlx::query(
        r#"SELECT r.id, r."spaceId"
           FROM routines r
           JOIN bots b ON b.id = r."botId"
           WHERE r."botId" = ANY($1) AND r."userId" = $2
             AND r."resumeOnRestore" AND b."archivedAt" IS NULL"#,
    )
    .bind(bot_ids)
    .bind(user_id)
    .fetch_all(pool)
    .await?;
    let mut routine_ids: Vec<String> = Vec::new();
    let mut spaces: Vec<String> = Vec::new();
    for row in &marked_rows {
        routine_ids.push(row.try_get("id")?);
        let space_id: String = row.try_get("spaceId")?;
        if !spaces.contains(&space_id) {
            spaces.push(space_id);
        }
    }
    for routine_id in &routine_ids {
        let mut tx = system_tx::begin(
            pool,
            "resume routines after restore",
            Isolation::ReadCommitted,
        )
        .await?;
        sqlx::query(r#"SELECT id FROM routines WHERE id = $1 FOR UPDATE"#)
            .bind(routine_id)
            .execute(&mut *tx)
            .await?;
        let routine = sqlx::query(
            r#"SELECT r.active, r.crons, r.timezone, r.watch
               FROM routines r
               JOIN bots b ON b.id = r."botId"
               WHERE r.id = $1 AND r."botId" = ANY($2) AND r."userId" = $3
                 AND r."resumeOnRestore" AND b."archivedAt" IS NULL"#,
        )
        .bind(routine_id)
        .bind(bot_ids)
        .bind(user_id)
        .fetch_optional(&mut *tx)
        .await?;
        let Some(routine) = routine else {
            tx.commit().await?;
            continue;
        };
        let active: bool = routine.try_get("active")?;
        let crons: Vec<String> = routine.try_get("crons")?;
        let cron_refs: Vec<&str> = crons.iter().map(String::as_str).collect();
        if active || rakazo_core::routines::schedule::is_one_shot_routine_crons(&cron_refs) {
            sqlx::query(
                r#"UPDATE routines SET "resumeOnRestore" = false, "updatedAt" = now() WHERE id = $1"#,
            )
            .bind(routine_id)
            .execute(&mut *tx)
            .await?;
            tx.commit().await?;
            continue;
        }
        let timezone: String = routine.try_get("timezone")?;
        let watch: Option<serde_json::Value> = routine.try_get("watch")?;
        let now_ms = Utc::now().timestamp_millis();
        // TS `firstWatchCheck`: a watch's first check is
        // two seconds out.
        let next_ms = if watch.is_some() {
            Some(now_ms + 2_000)
        } else {
            rakazo_core::routines::schedule::next_cron_date_across(
                &cron_refs,
                now_ms,
                &timezone,
            )
        };
        let next_run_at: Option<DateTime<Utc>> =
            next_ms.and_then(DateTime::<Utc>::from_timestamp_millis);
        sqlx::query(
            r#"UPDATE routines
               SET active = true, "nextRunAt" = $2, "resumeOnRestore" = false, "updatedAt" = now()
               WHERE id = $1"#,
        )
        .bind(routine_id)
        .bind(next_run_at)
        .execute(&mut *tx)
        .await?;
        if let Some(scheduled_for) = next_run_at {
            let job = Job {
                name: "routine.wakeup".to_owned(),
                payload: json!({
                    "routineId": routine_id,
                    "scheduledFor": scheduled_for.format("%Y-%m-%dT%H:%M:%S%.3fZ").to_string(),
                }),
                queue_name: None,
                available_at: Some(scheduled_for),
                max_attempts: None,
                replace_key: Some(format!("routine:{routine_id}")),
            };
            PgJobQueue::enqueue_in(&mut tx, &job).await?;
        }
        tx.commit().await?;
    }
    for space_id in &spaces {
        space_changes::publish(
            pool,
            space_id,
            rakazo_contracts::spaces::SpaceChangeKind::Routines,
        )
        .await;
    }
    Ok(())
}

/// Whether any of the bots is shared as a template (A5).
pub async fn any_shared_as_template(
    pool: &PgPool,
    bot_ids: &[String],
) -> GroupResult<bool> {
    if bot_ids.is_empty() {
        return Ok(false);
    }
    let shared: bool = sqlx::query_scalar(
        r#"SELECT EXISTS(SELECT 1 FROM bot_template_shares WHERE "botId" = ANY($1))"#,
    )
    .bind(bot_ids)
    .fetch_one(pool)
    .await?;
    Ok(shared)
}
