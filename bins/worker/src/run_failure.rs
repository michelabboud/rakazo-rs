use std::time::Duration;

use rakazo_adapters::{AbortSignal, AgentRuntimeError};
use rakazo_contracts::ids::RunStatus;
use rakazo_db::public_tasks::TASK_FAILURE_MESSAGE;
use rakazo_db::queue::LEASE_SECS;
use sqlx::{PgPool, QueryBuilder};

use crate::dispatch::{RUN_CONTINUE_TASK, messaging_reply_job};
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
    use rakazo_adapters::context::{MODEL_CONTEXT_TOO_SMALL_ERROR, MODEL_REQUIRED_CONTEXT_ERROR};
    use rakazo_adapters::pi_runtime::MODEL_OUTPUT_LIMIT_ERROR;
    let AgentRuntimeError::Failed(message) = error;
    match message.as_str() {
        MODEL_CONTEXT_TOO_SMALL_ERROR | MODEL_REQUIRED_CONTEXT_ERROR | MODEL_OUTPUT_LIMIT_ERROR => {
            message.clone()
        }
        _ if message.starts_with("no API key for provider ") => {
            "No API key is configured for this model.".into()
        }
        other => match other
            .split_once(": ")
            .and_then(|(code, _)| code.parse::<u16>().ok())
        {
            Some(status @ 400..=599) => format!("The model provider returned HTTP {status}."),
            _ => TASK_FAILURE_MESSAGE.into(),
        },
    }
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

    #[tokio::test]
    async fn sweep_reports_storage_failure_by_class() {
        let pool = PgPoolOptions::new().connect_lazy_with(PgConnectOptions::new());
        pool.close().await;
        let error = reconcile_abandoned_runs(&pool).await.unwrap_err();
        assert_eq!(error.class, "pool_closed");
    }
}
