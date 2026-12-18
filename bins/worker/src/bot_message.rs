//! H8 remainder: worker-originated bot message persistence.
//! TS source: adapters runs/assembly/run-messages.ts
//! (`persistMessageInTransaction`) + db threads/messages.ts
//! (`createThreadMessageInTransaction`): on turn completion the bot's
//! final text becomes a `bot` message (seq allocated under the thread
//! row lock, members marked unread) plus a `thread.message.created`
//! event, in the same transaction that settles the run completed
//! under its lease fence. Subscribers are notified after commit.

use std::sync::Arc;

use rakazo_auth::content_rows::ContentKeyRing;
use rakazo_contracts::ids::RunStatus;
use rakazo_contracts::threads_message_blocks::MessageBlock;
use rakazo_core::runs::{assert_transition, next_fence};

use crate::run_store::{status_parse, status_str};
use sqlx::{PgPool, Row};

/// Persists the bot's final text and settles the run completed in one
/// fenced transaction. Returns `Ok(false)` when the fence no longer
/// matches (a replacement lease owns the run; nothing was written).
/// Mirrors `transition_fenced(Completed)` semantics on that path.
#[allow(clippy::too_many_arguments)]
pub async fn persist_bot_completion(
    pool: &PgPool,
    ring: Option<&Arc<ContentKeyRing>>,
    run_id: &str,
    bot_id: &str,
    thread_id: &str,
    expected_fence: i64,
    text: &str,
    peer_inline: Option<bool>,
) -> Result<bool, String> {
    // The completion reads threads/runs/messages across the run's
    // space; as the runtime login a bare transaction sees nothing
    // (S5 audit, T5).
    let mut tx = rakazo_db::system_tx::begin(
        pool,
        "persist a bot completion message",
        rakazo_db::system_tx::Isolation::ReadCommitted,
    )
    .await
    .map_err(|e| e.to_string())?;
    // Lock order mirrors TS createThreadMessageInTransaction: the
    // thread row first (seq allocation), then the run row (lease
    // assert) — the same order the API send path takes.
    let thread = sqlx::query(
        r#"SELECT "spaceId" FROM "threads" WHERE "id" = $1 FOR UPDATE"#,
    )
    .bind(thread_id)
    .fetch_optional(&mut *tx)
    .await
    .map_err(|e| e.to_string())?;
    let Some(thread) = thread else {
        tx.rollback().await.map_err(|e| e.to_string())?;
        return Err(format!("thread {thread_id} not found for bot message"));
    };
    let space_id: String = thread.try_get("spaceId").map_err(|e| e.to_string())?;

    let run = sqlx::query(
        r#"SELECT "fence", "status", "status_history" FROM public.rakazo_runs
           WHERE run_id = $1 FOR UPDATE"#,
    )
    .bind(run_id)
    .fetch_optional(&mut *tx)
    .await
    .map_err(|e| e.to_string())?;
    let Some(run) = run else {
        tx.rollback().await.map_err(|e| e.to_string())?;
        return Ok(false);
    };
    let fence: i64 = run.try_get("fence").map_err(|e| e.to_string())?;
    if fence != expected_fence {
        tx.rollback().await.map_err(|e| e.to_string())?;
        return Ok(false);
    }
    let status_text: String = run.try_get("status").map_err(|e| e.to_string())?;
    let current = status_parse(&status_text).map_err(|e| e.to_string())?;
    assert_transition(current, RunStatus::Completed)
        .map_err(|e| format!("run {run_id} cannot complete from {status_text}: {e}"))?;
    let history = crate::run_store::decode_status_history(
        run.try_get("status_history").map_err(|e| e.to_string())?,
    ).map_err(|e| e.to_string())?;

    // Message + event + unread through the shared run-history
    // writers (TOOL-2); the fence assert above already read
    // the mirror row under the thread lock.
    let blocks = vec![MessageBlock::Text {
        text: text.to_owned(),
        peer_inline,
    }];
    let blocks_value =
        serde_json::to_value(&blocks).map_err(|e| format!("bot blocks: {e}"))?;
    let written = rakazo_db::run_history::add_message_in(
        &mut tx,
        ring,
        &rakazo_db::run_history::RunWrite {
            run_id,
            space_id: &space_id,
            thread_id,
            bot_id,
            lease: None,
        },
        &rakazo_db::run_history::NewMessage {
            role: rakazo_db::run_history::Role::Bot,
            blocks: blocks_value
                .as_array()
                .cloned()
                .unwrap_or_default(),
            tool_history: None,
            mark_unread: None,
            client_nonce: None,
        },
    )
    .await
    .map_err(|e| e.to_string())?;
    let event_seq = written.event_seq.unwrap_or(0);

    // Settle the run completed under the fence (same write as
    // PgRunStore::transition_fenced).
    let mut new_history = history;
    new_history.push(RunStatus::Completed);
    let history_json = serde_json::json!(
        new_history.iter().map(|s| status_str(*s)).collect::<Vec<_>>()
    );
    let settled = sqlx::query(
        r#"UPDATE public.rakazo_runs
           SET status = 'completed', status_history = $2, fence = $3, updated_at = now()
           WHERE run_id = $1 AND fence = $4"#,
    )
    .bind(run_id)
    .bind(&history_json)
    .bind(next_fence(fence))
    .bind(expected_fence)
    .execute(&mut *tx)
    .await
    .map_err(|e| e.to_string())?;
    if settled.rows_affected() != 1 {
        tx.rollback().await.map_err(|e| e.to_string())?;
        return Ok(false);
    }
    // T5: the canonical runs row settles in the same transaction.
    rakazo_db::run_cancellation::settle_canonical_run(&mut tx, run_id, "completed", None)
        .await
        .map_err(|e| e.to_string())?;
    tx.commit().await.map_err(|e| e.to_string())?;

    rakazo_db::run_history::notify_thread(pool, thread_id, event_seq).await;
    Ok(true)
}
