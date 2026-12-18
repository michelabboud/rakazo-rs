//! A bot's lifecycle rows (ORG-22): archive (B1),
//! restore under the computer owner's quota (B4), and
//! the destroy transaction shared with space deletion
//! (D4-D8). TS source:
//! `packages/adapters/src/bots/child-bots.ts`
//! (`archiveBot`, `destroyBot`) and
//! `apps/api/src/routines/routine-resume.ts`.
//!
//! The caller runs the after-effects (signals, job
//! cancels, screen releases, machine stops) after the
//! commit; nothing here reaches a machine or a disk.

use chrono::NaiveDateTime;
use sqlx::{PgConnection, PgPool, Row};

use crate::groups::{self, GroupError, MemoryTarget};
use crate::row_cascade::{self, PageFilter};
use crate::run_teardown::{RunRef, StoppedWork, active_conversation_runs, cancel_runs};
use crate::space_deletion::DestroyedBot;
use crate::system_tx::{Isolation, begin, is_conflict};

/// The statuses an archive or destroy cancels (TS
/// `ACTIVE_RUN_STATUSES` through `cancelRunsInTransaction`).
const ACTIVE_RUN_STATUSES: &[&str] = &[
    "queued",
    "leased",
    "running",
    "waiting_input",
    "waiting_takeover",
];

/// The refusals of the lifecycle writes, in TS terms;
/// the RPC layer maps codes.
#[derive(Debug, thiserror::Error)]
pub enum LifecycleError {
    #[error(transparent)]
    Database(#[from] sqlx::Error),
    /// TS `ComputerLimitError` on restore (B4).
    #[error("Computer limit reached ({0})")]
    ComputerLimit(i64),
}

pub type LifecycleResult<T> = Result<T, LifecycleError>;

impl From<GroupError> for LifecycleError {
    fn from(error: GroupError) -> Self {
        match error {
            GroupError::ComputerLimit(limit) => LifecycleError::ComputerLimit(limit),
            GroupError::Database(inner) => LifecycleError::Database(inner),
            other => LifecycleError::Database(sqlx::Error::Configuration(Box::new(
                std::io::Error::other(other.to_string()),
            ))),
        }
    }
}

/// One bot as the lifecycle writes read it.
#[derive(Clone, Debug)]
pub struct LifecycleBot {
    pub id: String,
    pub space_id: String,
    pub user_id: String,
    pub name: String,
    pub archived_at: Option<NaiveDateTime>,
    pub computer_id: Option<String>,
    pub webhook_secret_id: Option<String>,
}

/// A provisioned computer the after-effects stop or
/// destroy (B2, D3): its identity for the supervisor.
#[derive(Clone, Debug)]
pub struct ComputerRefRow {
    pub id: String,
    pub space_id: String,
    pub user_id: String,
    pub kind: String,
    pub provider_ref: String,
    pub home_key: String,
}

/// What an archive committed, for its after-effects
/// (B2): the cancelled work, the routines it paused,
/// and the running machines that stop with the bot.
#[derive(Clone, Debug, Default)]
pub struct Archived {
    pub stopped: StoppedWork,
    pub routine_ids: Vec<String>,
    pub dedicated: Option<ComputerRefRow>,
    pub running_member_computers: Vec<ComputerRefRow>,
}

async fn computer_ref_row(row: &sqlx::postgres::PgRow) -> LifecycleResult<ComputerRefRow> {
    Ok(ComputerRefRow {
        id: row.try_get("id")?,
        space_id: row.try_get("spaceId")?,
        user_id: row.try_get("userId")?,
        kind: row.try_get("kind")?,
        provider_ref: row.try_get::<Option<String>, _>("providerRef")?.unwrap_or_default(),
        home_key: row.try_get("homeKey")?,
    })
}

const COMPUTER_REF_SELECT: &str = r#"SELECT id, "spaceId", "userId", kind, "providerRef", "homeKey"
   FROM computers"#;

/// Archive one bot (B1): its active runs end cancelled
/// (the asking run's lease stays when `keep_run` names
/// it), its routines mark for restore then pause,
/// computer leases expire, screen control through the
/// bot releases (drafting its recordings), a resting
/// dedicated computer stops, and `archivedAt` keeps an
/// earlier value. Archiving again repeats it (B3).
pub async fn archive(
    pool: &PgPool,
    bot: &LifecycleBot,
    keep_run: Option<&str>,
) -> LifecycleResult<Archived> {
    // Reads first (TS Promise.all): the dedicated
    // computer, the active runs to cancel, the active
    // routines to mark and later cancel jobs for.
    let dedicated_row = sqlx::query(sqlx::AssertSqlSafe(format!(
        "{COMPUTER_REF_SELECT} WHERE scope = 'dedicated' AND \"scopeKey\" = $1"
    )))
    .bind(format!("bot:{}", bot.id))
    .fetch_optional(pool)
    .await?;
    let dedicated = match &dedicated_row {
        Some(row) => Some(computer_ref_row(row).await?),
        None => None,
    };
    let run_rows = sqlx::query(
        r#"SELECT id, "botId", "threadId", "spaceId" FROM runs
           WHERE "botId" = $1 AND status = ANY($2) AND ($3::text IS NULL OR id <> $3)
           ORDER BY "createdAt" ASC, id ASC"#,
    )
    .bind(&bot.id)
    .bind(ACTIVE_RUN_STATUSES)
    .bind(keep_run)
    .fetch_all(pool)
    .await?;
    let mut active_runs: Vec<RunRef> = Vec::with_capacity(run_rows.len());
    for row in &run_rows {
        active_runs.push(RunRef {
            id: row.try_get("id")?,
            bot_id: row.try_get("botId")?,
            thread_id: row.try_get("threadId")?,
            space_id: row.try_get("spaceId")?,
        });
    }
    let routine_ids: Vec<String> = sqlx::query_scalar(
        r#"SELECT id FROM routines WHERE "botId" = $1 AND active ORDER BY id"#,
    )
    .bind(&bot.id)
    .fetch_all(pool)
    .await?;

    let mut attempt = 0;
    let stopped = loop {
        attempt += 1;
        let mut tx = begin(pool, "archive a bot", Isolation::Serializable).await?;
        match archive_once(
            &mut tx,
            bot,
            keep_run,
            &active_runs,
            dedicated.as_ref().map(|d| d.id.as_str()),
        )
        .await
        {
            Ok(stopped) => {
                tx.commit().await?;
                break stopped;
            }
            Err(LifecycleError::Database(ref error)) if is_conflict(error) && attempt < 3 => {
                continue;
            }
            Err(error) => return Err(error),
        }
    };

    let member_rows = sqlx::query(sqlx::AssertSqlSafe(format!(
        "{COMPUTER_REF_SELECT} WHERE scope = 'member' AND \"memberBotId\" = $1 \
         AND state = 'running' AND \"providerRef\" IS NOT NULL ORDER BY id"
    )))
    .bind(&bot.id)
    .fetch_all(pool)
    .await?;
    let mut running_member_computers: Vec<ComputerRefRow> = Vec::with_capacity(member_rows.len());
    for row in &member_rows {
        running_member_computers.push(computer_ref_row(row).await?);
    }
    Ok(Archived {
        stopped,
        routine_ids,
        dedicated,
        running_member_computers,
    })
}

async fn archive_once(
    tx: &mut PgConnection,
    bot: &LifecycleBot,
    keep_run: Option<&str>,
    active_runs: &[RunRef],
    dedicated_id: Option<&str>,
) -> LifecycleResult<StoppedWork> {
    let stopped = cancel_runs(tx, active_runs, None).await?;
    // The routines that were on are marked, so restoring
    // the bot turns the same ones back on; all pause.
    sqlx::query(
        r#"UPDATE routines SET "resumeOnRestore" = true
           WHERE "botId" = $1 AND active"#,
    )
    .bind(&bot.id)
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        r#"UPDATE routines SET active = false, "nextRunAt" = NULL WHERE "botId" = $1"#,
    )
    .bind(&bot.id)
    .execute(&mut *tx)
    .await?;
    // Leases expire at the epoch; the asking run keeps
    // its lease until it ends (its heartbeat).
    sqlx::query(
        r#"UPDATE computer_execution_leases
            SET "expiresAt" = '1970-01-01 00:00:00'::timestamp
            WHERE "botId" = $1 AND ($2::text IS NULL OR "runId" <> $2)"#,
    )
    .bind(&bot.id)
    .bind(keep_run)
    .execute(&mut *tx)
    .await?;
    // Screen control through this bot ends, and the
    // recordings made under those leases draft. (The
    // stopped event on the recording's thread is
    // TOOL-area work; the row state lands here.)
    let held: Vec<(String, Option<String>)> = {
        let rows = sqlx::query(
            r#"SELECT "spaceId", "controlLeaseId" FROM computers
               WHERE "controlBotId" = $1 AND "controlLeaseId" IS NOT NULL"#,
        )
        .bind(&bot.id)
        .fetch_all(&mut *tx)
        .await?;
        let mut held = Vec::with_capacity(rows.len());
        for row in &rows {
            held.push((row.try_get("spaceId")?, row.try_get("controlLeaseId")?));
        }
        held
    };
    sqlx::query(
        r#"UPDATE computers
            SET "controlHolder" = 'none', "controlLeaseId" = NULL,
                "controlUserId" = NULL, "controlLeaseExpiresAt" = NULL,
                "controlBotId" = NULL
            WHERE "controlBotId" = $1"#,
    )
    .bind(&bot.id)
    .execute(&mut *tx)
    .await?;
    for (_space_id, lease_id) in &held {
        let Some(lease_id) = lease_id else { continue };
        sqlx::query(
            r#"UPDATE taught_skills SET status = 'draft'
               WHERE status = 'recording' AND recording->>'controlLeaseId' = $1"#,
        )
        .bind(lease_id)
        .execute(&mut *tx)
        .await?;
    }
    if let Some(dedicated_id) = dedicated_id {
        sqlx::query(
            r#"UPDATE computers
                SET state = 'stopped', "runningSince" = NULL
                WHERE id = $1 AND state NOT IN ('running', 'quarantined')"#,
        )
        .bind(dedicated_id)
        .execute(&mut *tx)
        .await?;
    }
    sqlx::query(
        r#"UPDATE bots
            SET "archivedAt" = COALESCE("archivedAt", CURRENT_TIMESTAMP), pinned = false,
                "updatedAt" = CURRENT_TIMESTAMP
            WHERE id = $1"#,
    )
    .bind(&bot.id)
    .execute(&mut *tx)
    .await?;
    Ok(stopped)
}

/// Restore one bot (B4): its computer must fit the
/// computer owner's limit (ORG-10's quota, in the
/// transaction), then the caller's marked routines
/// resume with their wakeups.
pub async fn restore(pool: &PgPool, bot: &LifecycleBot, actor_user_id: &str) -> LifecycleResult<()> {
    let mut tx = begin(pool, "restore a bot", Isolation::Serializable).await?;
    match bot.computer_id.as_deref() {
        Some(computer_id) => {
            let owner: Option<String> = sqlx::query_scalar(
                r#"SELECT "userId" FROM computers WHERE id = $1"#,
            )
            .bind(computer_id)
            .fetch_optional(&mut *tx)
            .await?;
            match owner {
                Some(owner) => {
                    groups::restore_bot(&mut tx, &owner, &bot.id, computer_id).await?;
                }
                None => {
                    sqlx::query(
                        r#"UPDATE bots SET "archivedAt" = NULL, "updatedAt" = CURRENT_TIMESTAMP
                           WHERE id = $1"#,
                    )
                    .bind(&bot.id)
                    .execute(&mut *tx)
                    .await?;
                }
            }
        }
        None => {
            sqlx::query(
                r#"UPDATE bots SET "archivedAt" = NULL, "updatedAt" = CURRENT_TIMESTAMP
                   WHERE id = $1"#,
            )
            .bind(&bot.id)
            .execute(&mut *tx)
            .await?;
        }
    }
    tx.commit().await?;
    groups::resume_routines_after_restore(pool, actor_user_id, std::slice::from_ref(&bot.id))
        .await?;
    Ok(())
}

/// Destroy one bot's rows (D4-D8): its active runs,
/// files and pages, groups left too small, member
/// computers retired, memory rehomed or its own chat's
/// purge target recorded, tombstone, the bot row, the
/// webhook secret, the dedicated computer row. The
/// caller destroyed the dedicated sandbox first
/// (strict teardown, D3) and runs the after-effects
/// after. No row: `already_removed`, never an error.
pub async fn destroy_bot_rows(
    pool: &PgPool,
    bot: &LifecycleBot,
    actor_user_id: &str,
    delete_memories: bool,
) -> LifecycleResult<DestroyedBot> {
    let mut attempt = 0;
    loop {
        attempt += 1;
        let mut tx = begin(
            pool,
            "destroy a bot",
            Isolation::Serializable,
        )
        .await?;
        match destroy_bot_rows_once(&mut tx, bot, actor_user_id, delete_memories).await {
            Ok(destroyed) => {
                tx.commit().await?;
                return Ok(destroyed);
            }
            Err(LifecycleError::Database(ref error)) if is_conflict(error) && attempt < 3 => {
                continue;
            }
            Err(error) => return Err(error),
        }
    }
}

async fn destroy_bot_rows_once(
    tx: &mut PgConnection,
    bot: &LifecycleBot,
    actor_user_id: &str,
    delete_memories: bool,
) -> LifecycleResult<DestroyedBot> {
    let locked = sqlx::query(
        r#"SELECT id, "webhookSecretId" FROM bots
           WHERE id = $1 AND "spaceId" = $2 FOR UPDATE"#,
    )
    .bind(&bot.id)
    .bind(&bot.space_id)
    .fetch_optional(&mut *tx)
    .await?;
    let Some(locked) = locked else {
        return Ok(DestroyedBot {
            already_removed: true,
            ..Default::default()
        });
    };
    let webhook_secret_id: Option<String> = locked.try_get("webhookSecretId")?;
    let webhook_secret_id = webhook_secret_id.or_else(|| bot.webhook_secret_id.clone());

    // MSG-2 (I23): free the deleted bot's workspaces in
    // this transaction, before the bot row goes — the
    // ones it answers are removed, the rest move their
    // channels to the installation's current bot.
    crate::messaging_installations::remove_for_bot(
        &mut *tx,
        &bot.id,
        &bot.space_id,
        &bot.user_id,
    )
    .await
    .map_err(|error| match error {
        crate::error::DbError::Sqlx(sqlx_error) => LifecycleError::Database(sqlx_error),
        other => LifecycleError::Database(sqlx::Error::Io(std::io::Error::other(other))),
    })?;

    let mut out = DestroyedBot::default();
    // The bot's active runs go first, settled inside
    // this transaction so a failed write leaves them
    // active for the retry.
    let run_rows = sqlx::query(
        r#"SELECT id, "botId", "threadId", "spaceId" FROM runs
           WHERE "botId" = $1 AND status = ANY($2)
           ORDER BY "createdAt" ASC, id ASC"#,
    )
    .bind(&bot.id)
    .bind(ACTIVE_RUN_STATUSES)
    .fetch_all(&mut *tx)
    .await?;
    let mut runs: Vec<RunRef> = Vec::with_capacity(run_rows.len());
    for row in &run_rows {
        runs.push(RunRef {
            id: row.try_get("id")?,
            bot_id: row.try_get("botId")?,
            thread_id: row.try_get("threadId")?,
            space_id: row.try_get("spaceId")?,
        });
    }
    let stopped = cancel_runs(tx, &runs, None).await?;
    out.stopped.run_ids.extend(stopped.run_ids);
    out.stopped.computers.extend(stopped.computers);

    // The bot's own files and pages go with it; group
    // pages stay (their groups are handled below).
    let artifact_rows = sqlx::query(
        r#"SELECT "storageKey" FROM artifacts
           WHERE "botId" = $1 AND "groupId" IS NULL AND "spaceId" = $2 ORDER BY id"#,
    )
    .bind(&bot.id)
    .bind(&bot.space_id)
    .fetch_all(&mut *tx)
    .await?;
    for row in &artifact_rows {
        out.artifact_keys.push(row.try_get("storageKey")?);
    }
    sqlx::query(
        r#"DELETE FROM artifacts
           WHERE "botId" = $1 AND "groupId" IS NULL AND "spaceId" = $2"#,
    )
    .bind(&bot.id)
    .bind(&bot.space_id)
    .execute(&mut *tx)
    .await?;
    let bot_pages = row_cascade::end_page_links(tx, PageFilter::Bot(&bot.id)).await?;
    out.artifact_keys.extend(bot_pages.image_keys.iter().cloned());
    out.page_share_secrets.extend(bot_pages.share_secrets);
    sqlx::query(
        r#"DELETE FROM pages
           WHERE "botId" = $1 AND "groupId" IS NULL AND "spaceId" = $2"#,
    )
    .bind(&bot.id)
    .bind(&bot.space_id)
    .execute(&mut *tx)
    .await?;

    detach_from_groups(tx, bot, delete_memories, &mut out).await?;

    sqlx::query(r#"DELETE FROM computer_execution_leases WHERE "botId" = $1"#)
        .bind(&bot.id)
        .execute(&mut *tx)
        .await?;
    let dedicated_id: Option<String> = sqlx::query_scalar(
        r#"SELECT id FROM computers
           WHERE scope = 'dedicated' AND "scopeKey" = $1"#,
    )
    .bind(format!("bot:{}", bot.id))
    .fetch_optional(&mut *tx)
    .await?;
    sqlx::query(
        r#"UPDATE computers
            SET "controlHolder" = 'none', "controlLeaseId" = NULL,
                "controlUserId" = NULL, "controlLeaseExpiresAt" = NULL,
                "controlBotId" = NULL
            WHERE "controlBotId" = $1 AND ($2::text IS NULL OR id <> $2)"#,
    )
    .bind(&bot.id)
    .bind(dedicated_id.clone())
    .execute(&mut *tx)
    .await?;

    if delete_memories {
        let thread_row = sqlx::query(
            r#"SELECT id, "historyCompactionGeneration" AS generation
               FROM threads WHERE "botId" = $1"#,
        )
        .bind(&bot.id)
        .fetch_optional(&mut *tx)
        .await?;
        if let Some(thread_row) = thread_row {
            out.memories.push(MemoryTarget {
                thread_id: thread_row.try_get("id")?,
                generation: thread_row.try_get("generation")?,
                bot_ids: vec![bot.id.clone()],
            });
        }
    }

    if !delete_memories {
        let sanitized: String = bot
            .name
            .chars()
            .map(|c| if c == '/' || c == '\\' { '-' } else { c })
            .collect();
        let folder = if sanitized.is_empty() {
            "Bot".to_owned()
        } else {
            sanitized
        };
        let prefix = format!("Archived bots/{folder} ({})", bot.id);
        sqlx::query(
            r#"UPDATE memory_documents
                SET "botId" = NULL, scope = 'user', path = $3 || '/' || path
                WHERE "botId" = $1 AND "spaceId" = $2"#,
        )
        .bind(&bot.id)
        .bind(&bot.space_id)
        .bind(prefix)
        .execute(&mut *tx)
        .await?;
    }

    sqlx::query(
        r#"INSERT INTO bot_deletions
             ("id", "spaceId", name, "deletedByUserId", "memoriesPreserved", "deletedAt")
           VALUES ($1, $2, $3, $4, $5, CURRENT_TIMESTAMP)
           ON CONFLICT (id) DO NOTHING"#,
    )
    .bind(&bot.id)
    .bind(&bot.space_id)
    .bind(&bot.name)
    .bind(actor_user_id)
    .bind(!delete_memories)
    .execute(&mut *tx)
    .await?;

    out.retired_computers =
        crate::member_computers::retire(tx, &crate::member_computers::MemberComputers::OfBot(&bot.id)).await?;

    sqlx::query(r#"DELETE FROM bots WHERE id = $1"#)
        .bind(&bot.id)
        .execute(&mut *tx)
        .await?;
    if let Some(secret_id) = webhook_secret_id {
        sqlx::query(
            r#"DELETE FROM secrets
               WHERE id = $1 AND kind = 'webhook' AND "spaceId" = $2"#,
        )
        .bind(&secret_id)
        .bind(&bot.space_id)
        .execute(&mut *tx)
        .await?;
    }
    if let Some(id) = dedicated_id {
        sqlx::query(r#"DELETE FROM computers WHERE id = $1"#)
            .bind(&id)
            .execute(&mut *tx)
            .await?;
    }
    Ok(out)
}

/// Detach the bot from its groups, dissolving those
/// left with fewer than two active bots (TS
/// `detachBotFromGroups`): their runs cancel, their
/// files and page links collect, their memory targets
/// are recorded for the purge seam.
async fn detach_from_groups(
    tx: &mut PgConnection,
    bot: &LifecycleBot,
    delete_memories: bool,
    out: &mut DestroyedBot,
) -> LifecycleResult<()> {
    let group_rows = sqlx::query(
        r#"SELECT g.id FROM chat_groups g
           JOIN chat_group_members m ON m."groupId" = g.id
           WHERE m."botId" = $1
           ORDER BY g.id
           FOR UPDATE OF g"#,
    )
    .bind(&bot.id)
    .fetch_all(&mut *tx)
    .await?;
    if group_rows.is_empty() {
        return Ok(());
    }
    let mut group_ids: Vec<String> = Vec::with_capacity(group_rows.len());
    for row in &group_rows {
        group_ids.push(row.try_get("id")?);
    }
    let mut dissolved: Vec<String> = Vec::new();
    for group_id in &group_ids {
        let active_others: i64 = sqlx::query_scalar(
            r#"SELECT count(*) FROM chat_group_members m
               JOIN bots b ON b.id = m."botId"
               WHERE m."groupId" = $1 AND b.id <> $2 AND b."archivedAt" IS NULL"#,
        )
        .bind(group_id)
        .bind(&bot.id)
        .fetch_one(&mut *tx)
        .await?;
        if active_others < rakazo_contracts::spaces::GROUP_MEMBER_MIN as i64 {
            dissolved.push(group_id.clone());
        }
    }
    // Dissolved groups: cancel their runs and take
    // their files, pages and worker rows with them.
    for group_id in &dissolved {
        let thread_row = sqlx::query(
            r#"SELECT id, "historyCompactionGeneration" AS generation
               FROM threads WHERE "groupId" = $1"#,
        )
        .bind(group_id)
        .fetch_optional(&mut *tx)
        .await?;
        if let Some(thread_row) = thread_row {
            let thread_id: String = thread_row.try_get("id")?;
            let generation: i32 = thread_row.try_get("generation")?;
            let mut bot_ids: Vec<String> = sqlx::query_scalar(
                r#"SELECT DISTINCT "botId" FROM chat_group_members
                   WHERE "groupId" = $1 ORDER BY "botId""#,
            )
            .bind(group_id)
            .fetch_all(&mut *tx)
            .await?;
            let learners: Vec<String> = sqlx::query_scalar(
                r#"SELECT DISTINCT "botId" FROM runs WHERE "threadId" = $1"#,
            )
            .bind(&thread_id)
            .fetch_all(&mut *tx)
            .await?;
            for learner in learners {
                if !bot_ids.contains(&learner) {
                    bot_ids.push(learner);
                }
            }
            if delete_memories {
                out.memories.push(MemoryTarget {
                    thread_id: thread_id.clone(),
                    generation,
                    bot_ids,
                });
            }
            let runs = active_conversation_runs(tx, &thread_id, None).await?;
            let stopped = cancel_runs(tx, &runs, None).await?;
            out.stopped.run_ids.extend(stopped.run_ids);
            out.stopped.computers.extend(stopped.computers);
            row_cascade::delete_worker_rows(
                tx,
                row_cascade::WorkerRows::Threads(std::slice::from_ref(&thread_id)),
            )
            .await?;
        }
    }
    sqlx::query(r#"DELETE FROM chat_group_members WHERE "botId" = $1"#)
        .bind(&bot.id)
        .execute(&mut *tx)
        .await?;
    if !dissolved.is_empty() {
        let remains = row_cascade::delete_groups(tx, &dissolved).await?;
        out.artifact_keys.extend(remains.artifact_keys);
        out.artifact_keys.extend(remains.pages.image_keys.iter().cloned());
        out.page_share_secrets.extend(remains.pages.share_secrets);
        out.removed_group_ids.extend(dissolved.clone());
    }
    Ok(())
}

