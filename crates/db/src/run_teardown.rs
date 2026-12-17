//! Conversation teardown reads and clearing (ORG-34):
//! which runs are active in a conversation, cancelling
//! them through the shared settle, clearing what ended
//! runs kept for resuming, and expiring their computer
//! leases. TS sources: `conversationRunsWhere` /
//! `cancelRunsInTransaction` in
//! `packages/db/src/runs/cancel-runs.ts`,
//! `clearEndedRunState` in
//! `packages/db/src/runs/run-secrets.ts`, and the lease
//! expiry in `packages/db/src/computers/computers.ts`.
//!
//! Lock order everywhere: the conversation's thread
//! row(s) first (the caller locked the main thread;
//! helper threads lock here, by id), then mirror rows,
//! then canonical runs — the order the worker's claim
//! and settle paths take.

use rakazo_auth::content_crypto::ContentLocation;
use rakazo_auth::content_rows::{ContentKeyRing, MasterKey};
use sqlx::{PgConnection, PgPool, Row};

use crate::content_read::{ContentSource, open_json};
use crate::run_cancellation::cancel_locked_thread_run;

/// The statuses a stop cancels (TS `runStatusSources("cancelled")`).
const ACTIVE_RUN_STATUSES: &[&str] = &[
    "queued",
    "leased",
    "running",
    "waiting_input",
    "waiting_takeover",
];

/// One run a stop may cancel, with its coordinates.
#[derive(Clone, Debug)]
pub struct RunRef {
    pub id: String,
    pub bot_id: String,
    pub thread_id: String,
    pub space_id: String,
}

/// One cancelled run's computer use, read inside the
/// cancelling transaction so a computer taken between
/// the cancel and the read is never missed.
#[derive(Clone, Debug)]
pub struct ComputerUse {
    pub bot_id: String,
    pub computer_id: String,
    pub run_id: String,
    pub fence: i64,
    pub provider_ref: Option<String>,
    pub kind: String,
}

/// What a cancellation stopped (T2, T3).
#[derive(Clone, Debug, Default)]
pub struct StoppedWork {
    pub run_ids: Vec<String>,
    pub computers: Vec<ComputerUse>,
}

/// The active runs of one conversation (T1): its own
/// runs plus the background helpers it started (runs
/// whose source message is in this thread), ordered by
/// creation. The helpers' threads are row-locked here,
/// by id, before any run row is touched.
pub async fn active_conversation_runs(
    tx: &mut PgConnection,
    thread_id: &str,
    bots: Option<&[String]>,
) -> Result<Vec<RunRef>, sqlx::Error> {
    let helper_threads: Vec<String> = sqlx::query_scalar(
        r#"SELECT DISTINCT r2."threadId"
           FROM runs r2
           JOIN messages m ON m.id = r2."sourceMessageId"
           WHERE m."threadId" = $1 AND r2.trigger = $3
             AND r2.status = ANY($2) AND r2."threadId" <> $1
           ORDER BY r2."threadId""#,
    )
    .bind(thread_id)
    .bind(ACTIVE_RUN_STATUSES)
    .bind(rakazo_core::runs::run_state::BACKGROUND_HELPER_TRIGGER)
    .fetch_all(&mut *tx)
    .await?;
    if !helper_threads.is_empty() {
        sqlx::query(
            r#"SELECT id FROM threads WHERE id = ANY($1) ORDER BY id FOR UPDATE"#,
        )
        .bind(&helper_threads)
        .fetch_all(&mut *tx)
        .await?;
    }
    let rows = sqlx::query(
        r#"SELECT id, "botId", "threadId", "spaceId"
           FROM runs
           WHERE status = ANY($2)
             AND ($3::text[] IS NULL OR "botId" = ANY($3))
             AND ("threadId" = $1
                  OR (trigger = $4 AND "sourceMessageId" IN
                      (SELECT id FROM messages WHERE "threadId" = $1)))
           ORDER BY "createdAt" ASC, id ASC"#,
    )
    .bind(thread_id)
    .bind(ACTIVE_RUN_STATUSES)
    .bind(bots)
    .bind(rakazo_core::runs::run_state::BACKGROUND_HELPER_TRIGGER)
    .fetch_all(&mut *tx)
    .await?;
    let mut runs = Vec::with_capacity(rows.len());
    for row in rows {
        runs.push(RunRef {
            id: row.try_get("id")?,
            bot_id: row.try_get("botId")?,
            thread_id: row.try_get("threadId")?,
            space_id: row.try_get("spaceId")?,
        });
    }
    Ok(runs)
}

/// Cancel every run given (T2) through the shared
/// mirror-first settle, clear what the cancelled runs
/// kept for resuming, then read their computer leases
/// (T3) — inside the caller's transaction throughout.
/// `masters` opens sealed message blocks for the
/// approval denial; without keys that step is skipped
/// (checkpoints and secrets still clear) because the
/// cards cannot be read.
pub async fn cancel_runs(
    tx: &mut PgConnection,
    runs: &[RunRef],
    masters: Option<&[MasterKey]>,
) -> Result<StoppedWork, sqlx::Error> {
    let mut run_ids: Vec<String> = Vec::new();
    for run in runs {
        if cancel_locked_thread_run(tx, &run.id, &run.thread_id, &run.space_id, &run.bot_id)
            .await?
        {
            run_ids.push(run.id.clone());
        }
    }
    clear_ended_run_state(tx, &run_ids, masters).await?;
    let computers = if run_ids.is_empty() {
        Vec::new()
    } else {
        let rows = sqlx::query(
            r#"SELECT l."botId", l."computerId", l."runId", l.fence,
                      c."providerRef", c.kind
               FROM computer_execution_leases l
               JOIN computers c ON c.id = l."computerId"
               WHERE l."runId" = ANY($1)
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
    Ok(StoppedWork { run_ids, computers })
}

/// Clear what cancelled runs kept for resuming (S2):
/// their turn checkpoints, their one-time secrets, and
/// the effects behind their still-open approval cards.
async fn clear_ended_run_state(
    tx: &mut PgConnection,
    run_ids: &[String],
    masters: Option<&[MasterKey]>,
) -> Result<(), sqlx::Error> {
    if run_ids.is_empty() {
        return Ok(());
    }
    sqlx::query(
        r#"DELETE FROM external_effects
           WHERE "runId" = ANY($1) AND kind = 'runtime_checkpoint'
             AND status = 'runtime_checkpoint'"#,
    )
    .bind(run_ids)
    .execute(&mut *tx)
    .await?;
    {
        // Plaintext blocks open without keys; sealed ones
        // need the ring, and an unreadable message hides
        // only its own cards.
        let ring = masters.map(|masters| ContentKeyRing::new(masters.to_vec()));
        let rows = sqlx::query(
            r#"SELECT m.id, m.blocks, t."spaceId", m."threadId"
               FROM messages m
               JOIN threads t ON t.id = m."threadId"
               WHERE m."runId" = ANY($1) AND m.role = 'bot'"#,
        )
        .bind(run_ids)
        .fetch_all(&mut *tx)
        .await?;
        let mut open_cards: Vec<String> = Vec::new();
        for row in rows {
            let message_id: String = row.try_get("id")?;
            let space_id: String = row.try_get("spaceId")?;
            let thread_id: String = row.try_get("threadId")?;
            let blocks: serde_json::Value = row.try_get("blocks")?;
            let location = ContentLocation {
                table: "messages".to_string(),
                column: "blocks".to_string(),
                row_id: message_id,
                owner: thread_id,
            };
            // One unreadable message hides only its own
            // cards, as TS reads entry by entry.
            let Ok(opened) = open_json(
                ContentSource::Transaction(&mut *tx),
                ring.as_ref(),
                &space_id,
                &location,
                blocks,
            )
            .await
            else {
                continue;
            };
            let Some(blocks) = opened.as_array() else {
                continue;
            };
            for block in blocks {
                if block.get("kind").and_then(|k| k.as_str()) == Some("ask")
                    && block.get("status").and_then(|s| s.as_str()) != Some("answered")
                    && let Some(effect) = block.get("approvalEffectId").and_then(|e| e.as_str())
                {
                    open_cards.push(effect.to_string());
                }
            }
        }
        if !open_cards.is_empty() {
            sqlx::query(
                r#"UPDATE external_effects SET status = 'denied'
                   WHERE id = ANY($1) AND "runId" = ANY($2) AND status = 'intended'"#,
            )
            .bind(&open_cards)
            .bind(run_ids)
            .execute(&mut *tx)
            .await?;
        }
    }
    let runs = sqlx::query(
        r#"SELECT id, "userId", "spaceId" FROM runs WHERE id = ANY($1)"#,
    )
    .bind(run_ids)
    .fetch_all(&mut *tx)
    .await?;
    for row in runs {
        let run_id: String = row.try_get("id")?;
        let user_id: String = row.try_get("userId")?;
        let space_id: String = row.try_get("spaceId")?;
        let kinds = [
            format!("run-secret:{run_id}"),
            format!("run-code:{run_id}"),
            format!("run-code-spent:{run_id}"),
        ];
        sqlx::query(
            r#"DELETE FROM secrets
               WHERE "userId" = $1 AND "spaceId" = $2 AND kind = ANY($3)"#,
        )
        .bind(&user_id)
        .bind(&space_id)
        .bind(&kinds)
        .execute(&mut *tx)
        .await?;
        sqlx::query(
            r#"DELETE FROM secrets
               WHERE "userId" = $1 AND "spaceId" = $2 AND kind LIKE $3 || '%'"#,
        )
        .bind(&user_id)
        .bind(&space_id)
        .bind(format!("run-login:{run_id}:"))
        .execute(&mut *tx)
        .await?;
    }
    Ok(())
}

/// Delete the stopped runs' transient lifecycle events
/// (S7): progress chatter and thinking-state metas.
/// Unrelated thread metadata survives.
pub async fn delete_transient_events(
    tx: &mut PgConnection,
    run_ids: &[String],
) -> Result<(), sqlx::Error> {
    if run_ids.is_empty() {
        return Ok(());
    }
    sqlx::query(
        r#"DELETE FROM events
           WHERE "runId" = ANY($1)
             AND (type = 'thread.progress'
                  OR (type = 'thread.meta'
                      AND (payload = '{"activity":{"thinking":true}}'::jsonb
                           OR payload = '{"activity":{"thinking":false}}'::jsonb)))"#,
    )
    .bind(run_ids)
    .execute(&mut *tx)
    .await?;
    Ok(())
}

/// Expire the stopped runs' computer leases (T5): the
/// fence stays, the expiry goes to the epoch, so the
/// screens are claimable again at once.
pub async fn expire_leases(pool: &PgPool, run_ids: &[String]) -> Result<(), sqlx::Error> {
    if run_ids.is_empty() {
        return Ok(());
    }
    sqlx::query(
        r#"UPDATE computer_execution_leases
           SET "expiresAt" = '1970-01-01 00:00:00'::timestamp
           WHERE "runId" = ANY($1)"#,
    )
    .bind(run_ids)
    .execute(pool)
    .await?;
    Ok(())
}
