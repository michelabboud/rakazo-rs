//! Cancellation shared by the worker and callers that already hold the thread lock.

use rakazo_core::runs::run_state::{RunStatus, is_active, is_terminal};
use serde_json::{Value, json};
use sqlx::{PgConnection, PgPool};

use super::{
    LockedRun, MirrorEvent, Release, clock, lock_canonical, lock_mirror, lock_run_thread,
    lock_worker_run, repair::repair_locked, status, utc_writes, write_canonical_release,
};

pub(super) fn mirror_cancellation(mut payload: Value) -> MirrorEvent {
    payload["type"] = json!("cancelled");
    MirrorEvent {
        kind: "cancelled",
        payload,
    }
}

/// The caller authorizes the run and holds its thread. Commit even when false:
/// either representation may have already reached its final outcome.
pub async fn cancel_locked_thread_run(
    conn: &mut PgConnection,
    run_id: &str,
    thread_id: &str,
    space_id: &str,
    bot_id: &str,
) -> Result<bool, sqlx::Error> {
    let mirror = lock_mirror(conn, run_id, None, false).await?;
    let scoped: Option<(String, i32)> = sqlx::query_as(
        r#"SELECT status, "leaseFence" FROM runs
           WHERE id = $1 AND "threadId" = $2 AND "spaceId" = $3 AND "botId" = $4 FOR UPDATE"#,
    )
    .bind(run_id)
    .bind(thread_id)
    .bind(space_id)
    .bind(bot_id)
    .fetch_optional(&mut *conn)
    .await?;
    let Some((canonical_status, fence)) = scoped else {
        return Ok(false);
    };
    let Some(mirror) = mirror else {
        if !is_active(status(&canonical_status)?) {
            return Ok(false);
        }
        let now = clock(conn).await?;
        write_canonical_release(conn, run_id, fence, &Release::Cancelled, now).await?;
        return Ok(true);
    };

    let canonical = lock_canonical(conn, &mirror, false).await?;
    let run = LockedRun { mirror, canonical };
    if run.follow_canonical_result(conn).await? {
        return Ok(false);
    }
    if is_terminal(run.status()?) {
        repair_locked(conn, &run).await?;
        return Ok(false);
    }
    run.release(
        conn,
        Release::Cancelled,
        Some(mirror_cancellation(json!({}))),
    )
    .await?;
    Ok(true)
}

/// Cancel only the attempt whose copy fence and ineligibility still hold.
pub async fn cancel_ineligible_attempt(
    pool: &PgPool,
    run_id: &str,
    fence: i64,
    reason: &str,
    thread_payload: Value,
) -> Result<bool, sqlx::Error> {
    let mut tx = pool.begin().await?;
    let thread = lock_run_thread(&mut tx, run_id).await?;
    let Some(run) = lock_worker_run(&mut tx, run_id, fence).await? else {
        tx.commit().await?;
        return Ok(false);
    };
    if run.status()? != RunStatus::Running {
        return Ok(false);
    }
    let ineligible: bool = sqlx::query_scalar(
        r#"SELECT CASE $2::text
               WHEN 'space_paused' THEN s."pausedAt" IS NOT NULL
               WHEN 'space_deleted' THEN s.id IS NULL OR s."deletingAt" IS NOT NULL
               WHEN 'account_deactivated' THEN u."deactivatedAt" IS NOT NULL
               WHEN 'former_member' THEN NOT EXISTS (
                   SELECT FROM space_members m WHERE m."spaceId" = s.id AND m."userId" = u.id)
               ELSE false END
           FROM public.rakazo_runs w
           LEFT JOIN runs r ON r.id = w.run_id
           LEFT JOIN spaces s ON s.id = COALESCE(w.space_id, r."spaceId")
           LEFT JOIN "user" u ON u.id = COALESCE(w.user_id, r."userId")
           WHERE w.run_id = $1"#,
    )
    .bind(run_id)
    .bind(reason)
    .fetch_one(&mut *tx)
    .await?;
    if !ineligible {
        return Ok(false);
    }
    let bot_id = run.mirror.bot_id.clone();
    run.release(
        &mut tx,
        Release::Cancelled,
        Some(mirror_cancellation(thread_payload.clone())),
    )
    .await?;
    let event = if let Some(thread_id) = thread {
        let seq =
            append_cancellation_event(&mut tx, &thread_id, &bot_id, run_id, thread_payload).await?;
        Some((thread_id, seq))
    } else {
        None
    };
    tx.commit().await?;
    if let Some((thread_id, seq)) = event {
        notify_cancellation_event(pool, &thread_id, run_id, seq).await;
    }
    Ok(true)
}

/// Allocate and write the terminal event while the caller holds the thread.
pub async fn append_cancellation_event(
    conn: &mut PgConnection,
    thread_id: &str,
    bot_id: &str,
    run_id: &str,
    payload: Value,
) -> Result<i32, sqlx::Error> {
    utc_writes(conn).await?;
    sqlx::query_scalar(
        r#"WITH numbered AS (
               UPDATE threads t
               SET "nextEventSeq" = GREATEST(t."nextEventSeq",
                   COALESCE((SELECT MAX(e.seq) + 1 FROM events e WHERE e."threadId" = t.id), 0)) + 1
               WHERE t.id = $1
               RETURNING t."spaceId", t."nextEventSeq" - 1 AS seq
           )
           INSERT INTO events (id, "spaceId", "threadId", "botId", seq, type, payload, "runId")
           SELECT 'evt_' || gen_random_uuid(), "spaceId", $1, $2, seq, 'run.cancelled', $3, $4
           FROM numbered RETURNING seq"#,
    )
    .bind(thread_id)
    .bind(bot_id)
    .bind(payload)
    .bind(run_id)
    .fetch_one(conn)
    .await
}

/// Wake followers only after the durable event has committed.
pub async fn notify_cancellation_event(pool: &PgPool, thread_id: &str, run_id: &str, seq: i32) {
    let notification = json!({
        "topic": format!("thread:{thread_id}"),
        "payload": json!({"cursor": seq}).to_string(),
    })
    .to_string();
    let notify = sqlx::query("SELECT pg_notify('rakazo_events', $1)")
        .bind(notification)
        .execute(pool);
    if !matches!(
        tokio::time::timeout(crate::error::CHECKOUT_TIMEOUT, notify).await,
        Ok(Ok(_))
    ) {
        tracing::warn!(run_id, "cancellation event notification failed");
    }
}
