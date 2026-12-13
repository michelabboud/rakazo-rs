use std::time::Duration;

use chrono::{DateTime, Utc};
use rakazo_adapters::{AbortSignal, AgentRuntimeError};
use rakazo_contracts::ids::RunStatus;
use rakazo_core::runs::{WORKING_RUN_STATUSES, status_name};
use rakazo_db::public_tasks::TASK_FAILURE_MESSAGE;
use rakazo_db::queue::LEASE_SECS;
use rakazo_db::run_settlement::{
    MaintenanceRun, Release, lock_run_for_maintenance, lock_run_thread, lock_worker_run,
    maintenance_lock_busy, repair_terminal_runs as repair_terminal_batch,
};
use sqlx::{PgConnection, PgPool};

use crate::dispatch::{RUN_CONTINUE_TASK, messaging_reply_job};
use crate::run_context::{Cancellation, ContextError};
use crate::run_store::RunStore;

pub(crate) const PREMATURE_EOF_FAILURE: &str = "runtime stream ended without a terminal event";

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

/// Provider failures can quote the request or response. Persist only fixed messages.
pub(crate) fn runtime_failure_message(error: &AgentRuntimeError) -> String {
    let AgentRuntimeError::Failed(message) = error;
    safe_runtime_failure(message)
}

fn safe_runtime_failure(message: &str) -> String {
    use rakazo_adapters::PiRunErrorKind;
    use rakazo_adapters::context::{
        MODEL_CONTEXT_TOO_SMALL_ERROR, MODEL_REQUIRED_CONTEXT_ERROR,
        VERBATIM_TOOL_RESULT_TOO_LARGE_ERROR,
    };
    use rakazo_adapters::pi_runtime::{
        LOCAL_MODEL_BASE_URL_ERROR, LOCAL_MODEL_LIMIT_ERROR, MODEL_BASE_URL_ERROR,
        MODEL_CONNECTION_ERROR, MODEL_KEY_MISSING_ERROR, MODEL_OUTPUT_CUT_ERROR,
        MODEL_OUTPUT_LIMIT_ERROR, MODEL_PROVIDER_ERROR, classify_failure,
    };
    if matches!(
        message,
        MODEL_CONTEXT_TOO_SMALL_ERROR
            | MODEL_REQUIRED_CONTEXT_ERROR
            | VERBATIM_TOOL_RESULT_TOO_LARGE_ERROR
            | MODEL_OUTPUT_LIMIT_ERROR
            | MODEL_OUTPUT_CUT_ERROR
            | MODEL_BASE_URL_ERROR
            | LOCAL_MODEL_BASE_URL_ERROR
            | LOCAL_MODEL_LIMIT_ERROR
            | MODEL_KEY_MISSING_ERROR
            | MODEL_CONNECTION_ERROR
            | MODEL_PROVIDER_ERROR
    ) {
        return message.to_owned();
    }
    if PiRunErrorKind::ALL
        .iter()
        .any(|kind| kind.user_message() == message)
    {
        return message.to_owned();
    }

    // The scripted runtime can still emit status-prefixed provider errors.
    let status = message
        .split_once(": ")
        .map(|(code, _)| code)
        .or_else(|| {
            message
                .strip_prefix("The model provider returned HTTP ")?
                .strip_suffix('.')
        })
        .and_then(|code| code.parse::<u16>().ok())
        .filter(|code| (400..=599).contains(code));
    classify_failure(status, message).map_or_else(
        || {
            status.map_or_else(
                || TASK_FAILURE_MESSAGE.into(),
                |code| format!("The model provider returned HTTP {code}."),
            )
        },
        |kind| kind.user_message().into(),
    )
}

fn recorded_failure_message(message: &str) -> &str {
    use rakazo_db::content_read::ContentReadError;

    let context_failures = [
        ContextError::Scope,
        ContextError::Row,
        ContextError::ModelSettings,
        ContextError::Content(ContentReadError::MissingKeyRing),
        ContextError::Content(ContentReadError::Unreadable),
    ];
    if message == PREMATURE_EOF_FAILURE
        || context_failures
            .iter()
            .any(|error| error.to_string() == message)
        || safe_runtime_failure(message) == message
    {
        message
    } else {
        TASK_FAILURE_MESSAGE
    }
}

#[cfg(test)]
pub(crate) async fn repair_terminal_runs(pool: &PgPool) -> Result<usize, sqlx::Error> {
    repair_terminal_batch(pool, &mut None, recorded_failure_message).await
}

pub(crate) async fn settle_context_error(
    store: &RunStore,
    run_id: &str,
    fence: i64,
    error: &ContextError,
) -> Result<bool, String> {
    match (store, error) {
        (RunStore::Pg(store), ContextError::Cancelled(reason)) => {
            let settled = cancel_pg_run(store.pool(), run_id, fence, *reason)
                .await
                .map_err(|error| error.to_string())?;
            if !settled
                && store
                    .transition_fenced(run_id, RunStatus::Queued, fence)
                    .await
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
    rakazo_db::run_cancellation::cancel_ineligible_attempt(
        pool,
        run_id,
        fence,
        reason.class(),
        thread_payload,
    )
    .await
    .map_err(Into::into)
}

pub(crate) async fn fail_run(
    store: &RunStore,
    run_id: &str,
    fence: i64,
    message: &str,
) -> Result<bool, String> {
    match store {
        RunStore::Pg(store) => fail_pg_attempt(store.pool(), run_id, fence, message)
            .await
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

async fn fail_pg_attempt(
    pool: &PgPool,
    run_id: &str,
    fence: i64,
    message: &str,
) -> Result<bool, FailureStorageError> {
    let mut tx = pool.begin().await?;
    lock_run_thread(&mut tx, run_id).await?;
    let run = lock_worker_run(&mut tx, run_id, fence).await?;
    let settled = if let Some(run) = run
        && run.status()? == RunStatus::Running
    {
        run.release(&mut tx, Release::Failed { message }, None)
            .await?;
        enqueue_failure_reply(&mut tx, run_id).await?;
        true
    } else {
        false
    };
    tx.commit().await?;
    Ok(settled)
}

pub async fn reconcile_abandoned_runs(pool: &PgPool) -> Result<usize, FailureStorageError> {
    reconcile_abandoned_batch(pool, &mut None).await
}

async fn reconcile_abandoned_batch(
    pool: &PgPool,
    cursor: &mut Option<(DateTime<Utc>, String)>,
) -> Result<usize, FailureStorageError> {
    let mut conn = pool.acquire().await?;
    let candidates =
        abandoned_candidates(&mut conn, None, cursor.as_ref(), RECONCILE_BATCH_SIZE).await?;
    drop(conn);
    *cursor = candidates
        .last()
        .filter(|_| candidates.len() as i64 == RECONCILE_BATCH_SIZE)
        .map(|(id, _, at)| (*at, id.clone()));

    let mut settled = 0;
    for (run_id, fence, _) in candidates {
        match settle_abandoned_run(pool, &run_id, fence).await {
            Ok(changed) => settled += usize::from(changed),
            Err(error) if maintenance_lock_busy(&error) => {}
            Err(_) => tracing::warn!(
                run_id,
                reason = "sweep_storage_error",
                "could not settle abandoned run"
            ),
        }
    }
    Ok(settled)
}

pub(crate) async fn settle_abandoned_run(
    pool: &PgPool,
    run_id: &str,
    fence: i64,
) -> Result<bool, sqlx::Error> {
    let mut tx = pool.begin().await?;
    let result = settle_abandoned_locked(&mut tx, run_id, fence).await;
    match result {
        Ok((settled, reason)) => {
            tx.commit().await?;
            if let Some(reason) = reason {
                tracing::warn!(run_id, reason, "mismatched run copy marked failed");
            }
            Ok(settled)
        }
        Err(error) => {
            tx.rollback().await?;
            Err(error)
        }
    }
}

async fn settle_abandoned_locked(
    conn: &mut PgConnection,
    run_id: &str,
    fence: i64,
) -> Result<(bool, Option<&'static str>), sqlx::Error> {
    let candidate = lock_run_for_maintenance(conn, run_id, fence).await?;
    // A new delivery may have arrived since the batch was selected.
    if matches!(candidate, MaintenanceRun::Skipped)
        || abandoned_candidates(conn, Some(run_id), None, 1)
            .await?
            .is_empty()
    {
        return Ok((false, None));
    }
    match candidate {
        MaintenanceRun::Mismatched(run, reason) => {
            run.mark_mismatched(conn).await?;
            Ok((true, Some(reason)))
        }
        MaintenanceRun::Matched(run) if run.can_settle_abandoned(conn).await? => {
            run.release(
                conn,
                Release::Failed {
                    message: TASK_FAILURE_MESSAGE,
                },
                None,
            )
            .await?;
            enqueue_failure_reply(conn, run_id).await?;
            Ok((true, None))
        }
        _ => Ok((false, None)),
    }
}

async fn abandoned_candidates(
    conn: &mut PgConnection,
    run_id: Option<&str>,
    cursor: Option<&(DateTime<Utc>, String)>,
    limit: i64,
) -> Result<Vec<(String, i64, DateTime<Utc>)>, sqlx::Error> {
    let working: Vec<_> = WORKING_RUN_STATUSES
        .iter()
        .copied()
        .map(status_name)
        .collect();
    sqlx::query_as(
        "SELECT r.run_id, r.fence, r.updated_at FROM public.rakazo_runs r
         WHERE r.status = ANY($1) AND NOT r.settlement_mismatch
           AND ($2::text IS NULL OR r.run_id = $2)
           AND r.updated_at <= statement_timestamp() - make_interval(secs => $3::bigint)
           AND NOT EXISTS (
               SELECT FROM public.rakazo_jobs j WHERE j.task = $4
                 AND j.payload->'runId' = to_jsonb(r.run_id)
                 AND (j.attempts < j.max_attempts OR
                      j.locked_at > statement_timestamp() - make_interval(secs => $5::bigint)))
           AND ($6::timestamptz IS NULL OR (r.updated_at, r.run_id) > ($6, $7))
         ORDER BY r.updated_at, r.run_id LIMIT $8",
    )
    .bind(working)
    .bind(run_id)
    .bind(ABANDONED_RUN_GRACE_SECS)
    .bind(RUN_CONTINUE_TASK)
    .bind(LEASE_SECS)
    .bind(cursor.map(|(at, _)| *at))
    .bind(cursor.map(|(_, id)| id))
    .bind(limit)
    .fetch_all(conn)
    .await
}

async fn enqueue_failure_reply(conn: &mut PgConnection, run_id: &str) -> Result<(), sqlx::Error> {
    let reply = messaging_reply_job(run_id);
    sqlx::query(rakazo_db::ENQUEUE_JOB_SQL)
        .bind(reply.name)
        .bind(reply.payload)
        .bind(reply.queue_name)
        .bind(reply.available_at)
        .bind(reply.max_attempts)
        .bind(reply.replace_key)
        .execute(conn)
        .await?;
    Ok(())
}

pub async fn run_reconciliation_loop(pool: PgPool, stopping: AbortSignal) {
    let mut tick = tokio::time::interval(RECONCILE_INTERVAL);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let (mut repair_cursor, mut sweep_cursor) = (None, None);
    loop {
        tick.tick().await;
        if stopping.is_aborted() {
            break;
        }
        match repair_terminal_batch(&pool, &mut repair_cursor, recorded_failure_message).await {
            Ok(repaired) if repaired > 0 => tracing::info!(repaired, "settled historical runs"),
            Ok(_) => {}
            Err(error) => {
                let error = FailureStorageError::from(error);
                tracing::warn!(
                    error_class = error.class,
                    "terminal run repair failed; retrying next tick"
                );
            }
        }
        if let Err(error) = reconcile_abandoned_batch(&pool, &mut sweep_cursor).await {
            tracing::warn!(
                error_class = error.class,
                "abandoned run sweep failed; retrying next tick"
            );
        }
    }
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
            (
                "402: insufficient quota",
                "Add credits or update billing on the model provider, then retry.",
            ),
            (
                "429: insufficient_quota",
                "Add credits or update billing on the model provider, then retry.",
            ),
            (
                "401: invalid API key",
                "Update the model provider API key in Settings, then retry.",
            ),
            (
                "404: model_not_found",
                "Choose a model that is available on this connection, then retry.",
            ),
            (
                "400: context_length_exceeded",
                "Shorten the request or choose a model with a larger context window.",
            ),
            (
                "429: rate limit",
                "Wait for the model provider's rate limit to reset, then retry.",
            ),
            (
                "cut off by max output tokens",
                "Increase the model's output token limit or ask for a shorter answer.",
            ),
        ] {
            assert_eq!(
                runtime_failure_message(&AgentRuntimeError::Failed(provider_error.into())),
                expected
            );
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
