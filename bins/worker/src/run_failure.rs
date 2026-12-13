use std::time::Duration;

use rakazo_adapters::{AbortSignal, AgentRuntimeError};
use rakazo_contracts::ids::RunStatus;
use rakazo_db::public_tasks::TASK_FAILURE_MESSAGE;
use rakazo_db::queue::LEASE_SECS;
use sqlx::{PgPool, QueryBuilder};

use crate::dispatch::{RUN_CONTINUE_TASK, messaging_reply_job};
use crate::run_context::{Cancellation, ContextError};
use crate::run_store::RunStore;

const RECONCILE_INTERVAL: Duration = Duration::from_secs(30);
const RECONCILE_BATCH_SIZE: i64 = 100;
// Legacy and worker enqueues can commit the run before the job.
const ABANDONED_RUN_GRACE_SECS: i64 = LEASE_SECS;

#[derive(Debug, thiserror::Error)]
#[error("run failure storage error ({class})")]
pub struct FailureStorageError {
    class: &'static str,
}

impl From<sqlx::Error> for FailureStorageError {
    fn from(error: sqlx::Error) -> Self {
        let class = match error {
            sqlx::Error::Database(_) => "database",
            sqlx::Error::PoolTimedOut => "pool_timeout",
            sqlx::Error::PoolClosed => "pool_closed",
            sqlx::Error::Io(_) | sqlx::Error::Tls(_) | sqlx::Error::Protocol(_) => "connection",
            _ => "storage",
        };
        Self { class }
    }
}

enum FailureTarget<'a> {
    Attempt { run_id: &'a str, fence: i64 },
    Abandoned,
}

/// Provider failures can quote the request or response. Persist only fixed messages.
pub(crate) fn runtime_failure_message(error: &AgentRuntimeError) -> String {
    use rakazo_adapters::PiRunErrorKind;
    use rakazo_adapters::context::{
        MODEL_CONTEXT_TOO_SMALL_ERROR, MODEL_REQUIRED_CONTEXT_ERROR, VERBATIM_TOOL_RESULT_TOO_LARGE_ERROR,
    };
    use rakazo_adapters::pi_runtime::{
        LOCAL_MODEL_BASE_URL_ERROR, LOCAL_MODEL_LIMIT_ERROR, MODEL_BASE_URL_ERROR,
        MODEL_CONNECTION_ERROR, MODEL_KEY_MISSING_ERROR, MODEL_OUTPUT_CUT_ERROR,
        MODEL_OUTPUT_LIMIT_ERROR, MODEL_PROVIDER_ERROR, classify_failure,
    };
    let AgentRuntimeError::Failed(message) = error;
    if matches!(
        message.as_str(),
        MODEL_CONTEXT_TOO_SMALL_ERROR | MODEL_REQUIRED_CONTEXT_ERROR
        | VERBATIM_TOOL_RESULT_TOO_LARGE_ERROR | MODEL_OUTPUT_LIMIT_ERROR | MODEL_OUTPUT_CUT_ERROR
        | MODEL_BASE_URL_ERROR | LOCAL_MODEL_BASE_URL_ERROR | LOCAL_MODEL_LIMIT_ERROR
        | MODEL_KEY_MISSING_ERROR | MODEL_CONNECTION_ERROR | MODEL_PROVIDER_ERROR
    ) {
        return message.clone();
    }
    if PiRunErrorKind::ALL.iter().any(|kind| kind.user_message() == message) {
        return message.clone();
    }

    // The scripted runtime can still emit status-prefixed provider errors.
    let status = message.split_once(": ").map(|(code, _)| code)
        .or_else(|| message.strip_prefix("The model provider returned HTTP ")?.strip_suffix('.'))
        .and_then(|code| code.parse::<u16>().ok())
        .filter(|code| (400..=599).contains(code));
    classify_failure(status, message).map_or_else(
        || status.map_or_else(|| TASK_FAILURE_MESSAGE.into(),
            |code| format!("The model provider returned HTTP {code}.")),
        |kind| kind.user_message().into(),
    )
}

pub(crate) async fn settle_context_error(
    store: &RunStore,
    run_id: &str,
    fence: i64,
    error: &ContextError,
) -> Result<bool, String> {
    match (store, error) {
        (RunStore::Pg(store), ContextError::Cancelled(reason)) => {
            let settled = cancel_pg_run(store.pool(), run_id, fence, *reason).await
                .map_err(|error| error.to_string())?;
            if !settled && store.transition_fenced(run_id, RunStatus::Queued, fence).await
                .map_err(|error| error.to_string())?
            {
                return Err("conversation eligibility changed; retrying".into());
            }
            Ok(settled)
        }
        _ => fail_run(store, run_id, fence, &error.to_string()).await,
    }
}

async fn cancel_pg_run(
    pool: &PgPool,
    run_id: &str,
    fence: i64,
    reason: Cancellation,
) -> Result<bool, FailureStorageError> {
    let mut thread_payload = serde_json::json!({});
    if !matches!(reason, Cancellation::FormerMember) {
        thread_payload["reason"] = serde_json::json!(reason.class());
    }
    let mut payload = thread_payload.clone();
    payload["type"] = serde_json::json!("cancelled");
    let active = rakazo_core::runs::run_state::run_status_sources(RunStatus::Cancelled);
    let active: Vec<_> = active.iter().map(|status| crate::run_store::status_str(*status)).collect();
    let mut tx = pool.begin().await?;
    // Send and cancel take the thread lock before touching run rows.
    let locked_thread: Option<String> = sqlx::query_scalar(
        r#"SELECT t.id FROM public.rakazo_runs w
           LEFT JOIN runs r ON r.id = w.run_id
           JOIN threads t ON t.id = w.thread_id AND t."spaceId" = COALESCE(w.space_id, r."spaceId")
           WHERE w.run_id = $1 AND w.status = 'running' AND w.fence = $2
           FOR UPDATE OF t"#,
    )
    .bind(run_id).bind(fence).fetch_optional(&mut *tx).await?;
    // Resolve the attempt, its canonical run, and the task together under the mirror fence.
    let stopped: Option<(String, String, bool)> = sqlx::query_as(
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
               SET status = 'cancelled', fence = fence + 1, updated_at = statement_timestamp(),
                   status_history = status_history || '["cancelled"]'::jsonb,
                   events = events || jsonb_build_array(jsonb_build_object(
                       'seq', jsonb_array_length(events), 'kind', 'cancelled', 'payload', $3::jsonb))
               WHERE run_id = $1 AND status = 'running' AND fence = $2
                 AND EXISTS (SELECT FROM eligibility WHERE ineligible)
               RETURNING run_id, thread_id, bot_id, user_id, space_id
           ), canonical AS (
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
           )
           SELECT s.thread_id, s.bot_id,
                  EXISTS (SELECT FROM canonical c WHERE c.id = s.run_id)
                  OR NOT EXISTS (SELECT FROM runs r WHERE r.id = s.run_id)
           FROM stopped s"#,
    )
    .bind(run_id).bind(fence).bind(payload).bind(active).bind(reason.class())
    .fetch_optional(&mut *tx).await?;
    let Some((thread_id, bot_id, can_append)) = stopped else {
        tx.rollback().await?;
        return Ok(false);
    };
    let event_seq: Option<i32> = if can_append && locked_thread.as_deref() == Some(thread_id.as_str()) {
        Some(sqlx::query_scalar(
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
        .bind(&thread_id).bind(&bot_id).bind(thread_payload).bind(run_id)
        .fetch_one(&mut *tx).await?)
    } else {
        None
    };
    tx.commit().await?;
    if let Some(seq) = event_seq {
        let notification = serde_json::json!({
            "topic": format!("thread:{thread_id}"),
            "payload": serde_json::json!({"cursor": seq}).to_string(),
        }).to_string();
        let notify = sqlx::query("SELECT pg_notify('rakazo_events', $1)").bind(notification).execute(pool);
        if !matches!(tokio::time::timeout(rakazo_db::error::CHECKOUT_TIMEOUT, notify).await, Ok(Ok(_))) {
            tracing::warn!(run_id, "cancellation event notification failed");
        }
    }
    Ok(true)
}

pub(crate) async fn fail_run(
    store: &RunStore,
    run_id: &str,
    fence: i64,
    message: &str,
) -> Result<bool, String> {
    match store {
        RunStore::Pg(store) => settle_pg_failures(
            store.pool(),
            FailureTarget::Attempt { run_id, fence },
            message,
        )
        .await
        .map(|settled| settled != 0)
        .map_err(|error| error.to_string()),
        RunStore::Memory(store) => {
            if !store
                .record_error_fenced(run_id, message, fence)
                .map_err(|error| error.to_string())?
            {
                return Ok(false);
            }
            store
                .transition_fenced(run_id, RunStatus::Failed, fence)
                .map_err(|error| error.to_string())
        }
    }
}

pub async fn reconcile_abandoned_runs(pool: &PgPool) -> Result<usize, FailureStorageError> {
    settle_pg_failures(pool, FailureTarget::Abandoned, TASK_FAILURE_MESSAGE).await
}

pub async fn run_reconciliation_loop(pool: PgPool, stopping: AbortSignal) {
    let mut tick = tokio::time::interval(RECONCILE_INTERVAL);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        tick.tick().await;
        if stopping.is_aborted() {
            break;
        }
        if let Err(error) = reconcile_abandoned_runs(&pool).await {
            tracing::warn!(
                error_class = error.class,
                "abandoned run sweep failed; retrying next tick"
            );
        }
    }
}

async fn settle_pg_failures(
    pool: &PgPool,
    target: FailureTarget<'_>,
    message: &str,
) -> Result<usize, FailureStorageError> {
    let mut query = QueryBuilder::new("WITH candidates AS (");
    match target {
        FailureTarget::Attempt { run_id, fence } => {
            query
                .push("SELECT run_id, fence FROM public.rakazo_runs WHERE status = 'running' AND run_id = ")
                .push_bind(run_id)
                .push(" AND fence = ")
                .push_bind(fence);
        }
        FailureTarget::Abandoned => {
            // Match the dispatched run ID, including jobs detached from their key.
            query
                .push(
                    "SELECT r.run_id, r.fence FROM public.rakazo_runs r
                       WHERE r.status IN ('queued', 'leased', 'running')
                         AND r.updated_at <= statement_timestamp() - make_interval(secs => ",
                )
                .push_bind(ABANDONED_RUN_GRACE_SECS)
                .push(
                    "::bigint) AND NOT EXISTS (
                           SELECT FROM public.rakazo_jobs j WHERE j.task = ",
                )
                .push_bind(RUN_CONTINUE_TASK)
                .push(
                    " AND j.payload->'runId' = to_jsonb(r.run_id)
                           AND (j.attempts < j.max_attempts OR
                                j.locked_at > statement_timestamp() - make_interval(secs => ",
                )
                .push_bind(LEASE_SECS)
                .push("::bigint))) ORDER BY r.updated_at, r.run_id LIMIT ")
                .push_bind(RECONCILE_BATCH_SIZE)
                .push(" FOR UPDATE OF r SKIP LOCKED");
        }
    }
    query
        .push(
            ") UPDATE public.rakazo_runs r
               SET status = 'failed', fence = r.fence + 1, updated_at = statement_timestamp(),
                   status_history = r.status_history || '[\"failed\"]'::jsonb,
                   events = r.events || jsonb_build_array(jsonb_build_object(
                       'seq', jsonb_array_length(r.events), 'kind', 'error',
                       'payload', jsonb_build_object('type', 'error', 'message', ",
        )
        .push_bind(message)
        .push(
            "::text)))
               FROM candidates c
               WHERE r.run_id = c.run_id AND r.fence = c.fence
                 AND r.status IN ('queued', 'leased', 'running')
               RETURNING r.run_id",
        );

    // Commit the terminal event and its delivery job together, even if the worker stops.
    let mut tx = pool.begin().await?;
    let failed = query
        .build_query_scalar::<String>()
        .fetch_all(&mut *tx)
        .await?;
    for run_id in &failed {
        let reply = messaging_reply_job(run_id);
        sqlx::query(rakazo_db::ENQUEUE_JOB_SQL)
            .bind(reply.name)
            .bind(reply.payload)
            .bind(reply.queue_name)
            .bind(reply.available_at)
            .bind(reply.max_attempts)
            .bind(reply.replace_key)
            .execute(&mut *tx)
            .await?;
    }
    tx.commit().await?;
    Ok(failed.len())
}

#[cfg(test)]
mod tests {
    use super::*;
    use sqlx::postgres::{PgConnectOptions, PgPoolOptions};

    #[test]
    fn runtime_errors_keep_the_status_without_the_provider_body() {
        let error = AgentRuntimeError::Failed("500: provider diagnostics".into());
        assert_eq!(
            runtime_failure_message(&error),
            "The model provider returned HTTP 500."
        );
    }

    #[test]
    fn runtime_errors_give_actionable_fixed_sentences() {
        for (provider_error, expected) in [
            ("402: insufficient quota", "Add credits or update billing on the model provider, then retry."),
            ("429: insufficient_quota", "Add credits or update billing on the model provider, then retry."),
            ("401: invalid API key", "Update the model provider API key in Settings, then retry."),
            ("404: model_not_found", "Choose a model that is available on this connection, then retry."),
            ("400: context_length_exceeded", "Shorten the request or choose a model with a larger context window."),
            ("429: rate limit", "Wait for the model provider's rate limit to reset, then retry."),
            ("cut off by max output tokens", "Increase the model's output token limit or ask for a shorter answer."),
        ] {
            assert_eq!(runtime_failure_message(&AgentRuntimeError::Failed(provider_error.into())), expected);
        }
    }

    #[tokio::test]
    async fn sweep_reports_storage_failure_by_class() {
        let pool = PgPoolOptions::new().connect_lazy_with(PgConnectOptions::new());
        pool.close().await;
        let error = reconcile_abandoned_runs(&pool).await.unwrap_err();
        assert_eq!(error.class, "pool_closed");
    }
}
