//! Destroying one bot of a claimed space (ORG-7 D6):
//! the row transaction behind TS `destroyBot` in
//! `packages/adapters/src/bots/child-bots.ts`. The
//! caller destroys the dedicated sandbox first (strict
//! teardown) and runs the after-effects (memory purge,
//! meeting retirements, screen releases) afterwards.

use sqlx::{PgConnection, PgPool, Row};

use super::{ClaimedBot, SpaceDeletionError, SpaceDeletionResult};
use crate::groups::MemoryTarget;
use crate::queue::Job;
use crate::row_cascade::{self, PageFilter, PageShareSecret};
use crate::run_teardown::{RunRef, StoppedWork, active_conversation_runs, cancel_runs};
use crate::system_tx::{Isolation, begin, is_conflict};

/// What destroying one bot left for after-effects:
/// stored files, share secrets, dissolved groups, the
/// cancelled runs' computer uses, and the conversations
/// whose memory a purge targets (the MEM-8 seam).
#[derive(Clone, Debug, Default)]
pub struct DestroyedBot {
    pub artifact_keys: Vec<String>,
    pub page_share_secrets: Vec<PageShareSecret>,
    pub removed_group_ids: Vec<String>,
    pub stopped: StoppedWork,
    pub memories: Vec<MemoryTarget>,
    pub already_removed: bool,
}

/// The statuses a destroy cancels (TS
/// `ACTIVE_RUN_STATUSES` through `cancelRunsInTransaction`).
const ACTIVE_RUN_STATUSES: &[&str] = &[
    "queued",
    "leased",
    "running",
    "waiting_input",
    "waiting_takeover",
];

/// Destroy one bot's rows under its lock (TS
/// `destroyBot`'s transaction): cancel its active runs,
/// take its files and pages, detach it from groups
/// (dissolving those left too small), release computer
/// control, retire member computers, tombstone, delete.
/// The caller destroys the dedicated sandbox first
/// (strict teardown) and runs the after-effects after.
/// A bot another removal already took is
/// `already_removed`, never an error.
pub async fn destroy_bot(
    pool: &PgPool,
    bot: &ClaimedBot,
    actor_user_id: &str,
    delete_memories: bool,
) -> SpaceDeletionResult<DestroyedBot> {
    let mut attempt = 0;
    loop {
        attempt += 1;
        let mut tx = begin(
            pool,
            "destroy a bot of a claimed space",
            Isolation::Serializable,
        )
        .await?;
        match destroy_bot_once(&mut tx, bot, actor_user_id, delete_memories).await {
            Ok(destroyed) => {
                tx.commit().await?;
                return Ok(destroyed);
            }
            Err(SpaceDeletionError::Database(error)) if is_conflict(&error) && attempt < 3 => {
                continue;
            }
            Err(error) => return Err(error),
        }
    }
}

async fn destroy_bot_once(
    tx: &mut PgConnection,
    bot: &ClaimedBot,
    actor_user_id: &str,
    delete_memories: bool,
) -> SpaceDeletionResult<DestroyedBot> {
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

    retire_member_computers_of_bot(tx, &bot.id).await?;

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
    bot: &ClaimedBot,
    delete_memories: bool,
    out: &mut DestroyedBot,
) -> SpaceDeletionResult<()> {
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

/// Member computers of this bot leave its reach and
/// record a backup cleanup job, in this transaction
/// (TS `retireMemberComputers` under the bot's lock).
async fn retire_member_computers_of_bot(
    tx: &mut PgConnection,
    bot_id: &str,
) -> SpaceDeletionResult<()> {
    let rows = sqlx::query(
        r#"SELECT id, "spaceId", "userId" FROM computers
           WHERE "memberBotId" = $1 ORDER BY id"#,
    )
    .bind(bot_id)
    .fetch_all(&mut *tx)
    .await?;
    for row in &rows {
        let id: String = row.try_get("id")?;
        let space_id: String = row.try_get("spaceId")?;
        let user_id: String = row.try_get("userId")?;
        sqlx::query(
            r#"UPDATE computers
                SET "scopeKey" = 'retired:' || id, "memberBotId" = NULL
                WHERE id = $1"#,
        )
        .bind(&id)
        .execute(&mut *tx)
        .await?;
        let job = Job {
            name: "computer.member-cleanup".to_owned(),
            payload: serde_json::json!({
                "spaceId": space_id,
                "userId": user_id,
                "computerId": id,
            }),
            queue_name: None,
            available_at: Some(chrono::Utc::now() + chrono::Duration::minutes(10)),
            max_attempts: Some(20),
            replace_key: Some(format!("computer.member-cleanup:{id}")),
        };
        sqlx::query(crate::queue::ENQUEUE_JOB_SQL)
            .bind(&job.name)
            .bind(&job.payload)
            .bind(&job.queue_name)
            .bind(job.available_at)
            .bind(job.max_attempts)
            .bind(&job.replace_key)
            .execute(&mut *tx)
            .await?;
    }
    Ok(())
}

