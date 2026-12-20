//! Transactional cancellation shared by routine stops and the worker.

use serde_json::{Value, json};
use sqlx::{PgConnection, PgPool};

// Wire names of the core run state's cancellation sources.
const CANCELLABLE_STATUSES: &[&str] = &[
    "queued",
    "leased",
    "running",
    "waiting_input",
    "waiting_takeover",
];

const FINAL_STATUSES: &[&str] = &["completed", "failed", "cancelled"];

macro_rules! cancel_mirror_fields {
    () => {
        r#"SET status = 'cancelled', fence = fence + 1, updated_at = statement_timestamp(),
                   status_history = status_history || '["cancelled"]'::jsonb,
                   events = events || jsonb_build_array(jsonb_build_object(
                       'seq', jsonb_array_length(events), 'kind', 'cancelled', 'payload', $3::jsonb))"#
    };
}

// Both callers supply the run coordinates in a stopped CTE.
macro_rules! settle_stopped_runs {
    () => {
        r#", canonical AS (
               UPDATE runs r
               SET status = 'cancelled', "completedAt" = statement_timestamp(),
                   "updatedAt" = statement_timestamp(), "leaseOwner" = NULL, "leaseExpiresAt" = NULL
               FROM stopped s
               WHERE r.id = s.run_id AND r."threadId" = s.thread_id AND r."botId" = s.bot_id
                 AND (s.user_id IS NULL OR r."userId" = s.user_id)
                 AND (s.space_id IS NULL OR r."spaceId" = s.space_id)
                 AND r.status = ANY($4)
               RETURNING r.id, r."taskId"
           ), attempts_stopped AS (
               UPDATE attempts a SET status = 'cancelled', "finishedAt" = statement_timestamp()
               FROM canonical c WHERE a."runId" = c.id AND a.status = 'running'
           ), tasks_stopped AS (
               UPDATE tasks t SET status = 'cancelled', "updatedAt" = statement_timestamp()
               FROM canonical c WHERE t.id = c."taskId"
           )"#
    };
}

/// Record one terminal outcome in the canonical `runs`, `attempts`
/// and `tasks` rows (the TS `finalizeRun` terminal update): status,
/// error (failed only), `completedAt`, and the lease fields cleared.
/// Returns `false` when the run has no canonical row or already
/// finished, so legacy mirror-only runs settle unchanged. The caller
/// holds the mirror fence (the `rakazo_runs` row lock or its fence
/// predicate in the same transaction), which is the foreign-lease
/// guard: a superseded worker never reaches this write.
pub async fn settle_canonical_run(
    conn: &mut PgConnection,
    run_id: &str,
    outcome: &str,
    error: Option<&str>,
) -> Result<bool, sqlx::Error> {
    debug_assert!(FINAL_STATUSES.contains(&outcome));
    let settled: bool = sqlx::query_scalar(
        r#"WITH canonical AS (
               UPDATE runs r
               SET status = $2, error = $3, "completedAt" = statement_timestamp(),
                   "updatedAt" = statement_timestamp(), "leaseOwner" = NULL, "leaseExpiresAt" = NULL
               WHERE r.id = $1
                 AND r.status NOT IN ('completed', 'failed', 'cancelled')
               RETURNING r.id, r."taskId"
           ), attempts_settled AS (
               UPDATE attempts a SET status = $2, error = $3, "finishedAt" = statement_timestamp()
               FROM canonical c WHERE a."runId" = c.id AND a.status = 'running'
           ), tasks_settled AS (
               UPDATE tasks t SET status = $2, "updatedAt" = statement_timestamp()
               FROM canonical c WHERE t.id = c."taskId"
           )
           SELECT EXISTS (SELECT FROM canonical)"#,
    )
    .bind(run_id)
    .bind(outcome)
    .bind(error)
    .fetch_one(&mut *conn)
    .await?;
    if settled {
        schedule_reply_job(conn, run_id, outcome).await?;
    }
    Ok(settled)
}

/// MSG-7 R20: a terminal transition schedules the messaging
/// reply delivery in the same transaction (the TS DB function's
/// replacement): only the three chat triggers, 90 s out for
/// completed/failed and due now for cancelled, under the
/// per-run replace key the direct delivery cancels (R17).
pub(crate) async fn schedule_reply_job(
    conn: &mut PgConnection,
    run_id: &str,
    outcome: &str,
) -> Result<(), sqlx::Error> {
    let trigger: Option<String> = sqlx::query_scalar(r#"SELECT trigger FROM runs WHERE id = $1"#)
        .bind(run_id)
        .fetch_optional(&mut *conn)
        .await?;
    if !matches!(
        trigger.as_deref(),
        Some("messaging" | "bot_message" | "helper_result")
    ) {
        return Ok(());
    }
    let now = chrono::Utc::now();
    let available_at = if outcome == "cancelled" {
        now
    } else {
        now + chrono::Duration::seconds(90)
    };
    sqlx::query(crate::queue::ENQUEUE_JOB_SQL)
        .bind("messaging.reply")
        .bind(serde_json::json!({ "runId": run_id }))
        .bind(None::<&str>)
        .bind(available_at)
        .bind(None::<i32>)
        .bind(format!("messaging.reply:{run_id}"))
        .execute(&mut *conn)
        .await?;
    Ok(())
}

/// The caller has already authorized the run and locked its thread. A run the worker
/// already finished keeps that result, and `false` means there is nothing to announce.
/// Commit in both cases.
pub async fn cancel_locked_thread_run(
    conn: &mut PgConnection,
    run_id: &str,
    thread_id: &str,
    space_id: &str,
    bot_id: &str,
) -> Result<bool, sqlx::Error> {
    // A worker holding the mirror must settle before we lock the canonical run.
    sqlx::query("SELECT run_id FROM public.rakazo_runs WHERE run_id = $1 FOR UPDATE")
        .bind(run_id)
        .fetch_optional(&mut *conn)
        .await?;
    let cancelled: bool = sqlx::query_scalar(concat!(
        r#"WITH candidate AS (
               SELECT r.id AS run_id, r."threadId" AS thread_id, r."botId" AS bot_id,
                      r."userId" AS user_id, r."spaceId" AS space_id
               FROM runs r
               WHERE r.id = $1 AND r."threadId" = $2 AND r."spaceId" = $5
                 AND r."botId" = $6 AND r.status = ANY($4)
               FOR UPDATE OF r
           ), mirror AS (
               UPDATE public.rakazo_runs w "#,
        cancel_mirror_fields!(),
        r#" FROM candidate s
               WHERE w.run_id = s.run_id AND w.thread_id = s.thread_id AND w.bot_id = s.bot_id
                 AND (w.space_id IS NULL OR w.space_id = s.space_id)
                 AND (w.user_id IS NULL OR w.user_id = s.user_id)
                 AND w.status = ANY($4)
               RETURNING w.run_id, w.thread_id, w.bot_id, w.user_id, w.space_id
           ), stopped AS (
               SELECT run_id, thread_id, bot_id, user_id, space_id FROM mirror
               UNION ALL
               SELECT run_id, thread_id, bot_id, user_id, space_id FROM candidate
               WHERE NOT EXISTS (SELECT FROM public.rakazo_runs w WHERE w.run_id = $1)
           )"#,
        settle_stopped_runs!(),
        " SELECT EXISTS (SELECT FROM canonical)",
    ))
    .bind(run_id)
    .bind(thread_id)
    .bind(json!({"type": "cancelled"}))
    .bind(CANCELLABLE_STATUSES)
    .bind(space_id)
    .bind(bot_id)
    .fetch_one(&mut *conn)
    .await?;
    if !cancelled {
        sqlx::query(
            r#"WITH finished AS (
                   UPDATE runs r
                   SET status = w.status, "completedAt" = w.updated_at,
                       "updatedAt" = statement_timestamp(),
                       "leaseOwner" = NULL, "leaseExpiresAt" = NULL
                   FROM public.rakazo_runs w
                   WHERE r.id = $1 AND w.run_id = r.id AND w.thread_id = r."threadId"
                     AND w.bot_id = r."botId" AND r."spaceId" = $4
                     AND w.status = ANY($2) AND r.status = ANY($3)
                   RETURNING r.status, r."taskId"
               )
               UPDATE tasks t SET status = f.status, "updatedAt" = statement_timestamp()
               FROM finished f WHERE t.id = f."taskId""#,
        )
        .bind(run_id)
        .bind(FINAL_STATUSES)
        .bind(CANCELLABLE_STATUSES)
        .bind(space_id)
        .execute(conn)
        .await?;
    } else {
        schedule_reply_job(conn, run_id, "cancelled").await?;
    }
    Ok(cancelled)
}

/// Cancel only the worker attempt whose fence and ineligibility still hold.
pub async fn cancel_ineligible_attempt(
    pool: &PgPool,
    run_id: &str,
    fence: i64,
    reason: &str,
    thread_payload: Value,
    active: &[&str],
) -> Result<bool, sqlx::Error> {
    let mut payload = thread_payload.clone();
    payload["type"] = serde_json::json!("cancelled");
    // The eligibility read spans runs/spaces/user of any space; as
    // the runtime login a bare transaction sees nothing (S5 audit).
    let mut tx = crate::system_tx::begin(
        pool,
        "cancel an ineligible run attempt",
        crate::system_tx::Isolation::ReadCommitted,
    )
    .await?;
    // Send and cancel take the thread lock before touching run rows.
    let locked_thread: Option<String> = sqlx::query_scalar(
        r#"SELECT t.id FROM public.rakazo_runs w
           LEFT JOIN runs r ON r.id = w.run_id
           JOIN threads t ON t.id = w.thread_id AND t."spaceId" = COALESCE(w.space_id, r."spaceId")
           WHERE w.run_id = $1 AND w.status = 'running' AND w.fence = $2
           FOR UPDATE OF t"#,
    )
    .bind(run_id)
    .bind(fence)
    .fetch_optional(&mut *tx)
    .await?;
    // Resolve the attempt, its canonical run, and the task together under the mirror fence.
    let stopped: Option<(String, String, bool)> = sqlx::query_as(concat!(
        r#"WITH eligibility AS (
               SELECT CASE $5::text
                   WHEN 'space_paused' THEN s."pausedAt" IS NOT NULL
                   WHEN 'space_deleted' THEN s.id IS NULL OR s."deletingAt" IS NOT NULL
                   WHEN 'account_deactivated' THEN u."deactivatedAt" IS NOT NULL
                   WHEN 'former_member' THEN NOT EXISTS (
                       SELECT FROM space_members m WHERE m."spaceId" = s.id AND m."userId" = u.id)
                   ELSE false END AS ineligible
               FROM public.rakazo_runs w
               LEFT JOIN runs r ON r.id = w.run_id
               LEFT JOIN spaces s ON s.id = COALESCE(w.space_id, r."spaceId")
               LEFT JOIN "user" u ON u.id = COALESCE(w.user_id, r."userId")
               WHERE w.run_id = $1
           ), stopped AS (
               UPDATE public.rakazo_runs
               "#,
        cancel_mirror_fields!(),
        r#"
               WHERE run_id = $1 AND status = 'running' AND fence = $2
                 AND EXISTS (SELECT FROM eligibility WHERE ineligible)
               RETURNING run_id, thread_id, bot_id, user_id, space_id
           )"#,
        settle_stopped_runs!(),
        r#"
           SELECT s.thread_id, s.bot_id,
                  EXISTS (SELECT FROM canonical c WHERE c.id = s.run_id)
                  OR NOT EXISTS (SELECT FROM runs r WHERE r.id = s.run_id)
           FROM stopped s"#,
    ))
    .bind(run_id)
    .bind(fence)
    .bind(payload)
    .bind(active)
    .bind(reason)
    .fetch_optional(&mut *tx)
    .await?;
    let Some((thread_id, bot_id, can_append)) = stopped else {
        tx.rollback().await?;
        return Ok(false);
    };
    let event_seq: Option<i32> = if can_append
        && locked_thread.as_deref() == Some(thread_id.as_str())
    {
        Some(append_cancellation_event(&mut tx, &thread_id, &bot_id, run_id, thread_payload).await?)
    } else {
        None
    };
    tx.commit().await?;
    if let Some(seq) = event_seq {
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
