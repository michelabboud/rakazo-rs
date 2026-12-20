use std::time::Duration;

use rakazo_adapters::{AbortSignal, AgentRuntimeError};
use rakazo_contracts::ids::RunStatus;
use rakazo_db::public_tasks::TASK_FAILURE_MESSAGE;
use rakazo_db::queue::LEASE_SECS;
use sqlx::{PgPool, QueryBuilder};

use crate::dispatch::RUN_CONTINUE_TASK;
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
        MODEL_CONTEXT_TOO_SMALL_ERROR, MODEL_REQUIRED_CONTEXT_ERROR,
        VERBATIM_TOOL_RESULT_TOO_LARGE_ERROR,
    };
    use rakazo_adapters::pi_runtime::{
        LOCAL_MODEL_BASE_URL_ERROR, LOCAL_MODEL_LIMIT_ERROR, MODEL_BASE_URL_ERROR,
        MODEL_CONNECTION_ERROR, MODEL_KEY_MISSING_ERROR, MODEL_OUTPUT_CUT_ERROR,
        MODEL_OUTPUT_LIMIT_ERROR, MODEL_PROVIDER_ERROR, classify_failure,
    };
    let AgentRuntimeError::Failed(message) = error;
    if matches!(
        message.as_str(),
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
        return message.clone();
    }
    if PiRunErrorKind::ALL
        .iter()
        .any(|kind| kind.user_message() == message)
    {
        return message.clone();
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
    let active = rakazo_core::runs::run_state::run_status_sources(RunStatus::Cancelled);
    let active: Vec<_> = active
        .iter()
        .map(|status| crate::run_store::status_str(*status))
        .collect();
    rakazo_db::run_cancellation::cancel_ineligible_attempt(
        pool,
        run_id,
        fence,
        reason.class(),
        thread_payload,
        &active,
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

pub async fn run_reconciliation_loop(
    pool: PgPool,
    ring: Option<std::sync::Arc<rakazo_auth::content_rows::ContentKeyRing>>,
    stopping: AbortSignal,
) {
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
            continue;
        }
        // TOOL-22: ended delegated runs whose outcome never
        // landed go back to their requesters in the same pass.
        if let Err(error) = crate::bot_outcomes::reconcile_bot_outcomes(&pool, ring.as_ref()).await
        {
            tracing::warn!(error = %error, "bot outcome sweep failed; retrying next tick");
        }
    }
}

async fn settle_pg_failures(
    pool: &PgPool,
    target: FailureTarget<'_>,
    message: &str,
) -> Result<usize, FailureStorageError> {
    // A system transaction: the sweep spans every space (S5 audit).
    let mut tx = rakazo_db::system_tx::begin(
        pool,
        "settle failed runs",
        rakazo_db::system_tx::Isolation::ReadCommitted,
    )
    .await?;
    let mut candidates =
        QueryBuilder::new("SELECT r.run_id, r.fence FROM public.rakazo_runs r WHERE ");
    match target {
        FailureTarget::Attempt { run_id, fence } => {
            candidates
                .push("r.status = 'running' AND r.run_id = ")
                .push_bind(run_id)
                .push(" AND r.fence = ")
                .push_bind(fence);
        }
        FailureTarget::Abandoned => {
            // Match the dispatched run ID, including jobs detached from their key.
            candidates
                .push("r.status IN ('queued', 'leased', 'running') AND r.updated_at <= statement_timestamp() - make_interval(secs => ")
                .push_bind(ABANDONED_RUN_GRACE_SECS)
                .push("::bigint) AND NOT EXISTS (SELECT FROM public.rakazo_jobs j WHERE j.task = ")
                .push_bind(RUN_CONTINUE_TASK)
                .push(" AND j.payload->'runId' = to_jsonb(r.run_id) AND (j.attempts < j.max_attempts OR j.locked_at > statement_timestamp() - make_interval(secs => ")
                .push_bind(LEASE_SECS)
                .push("::bigint))) ORDER BY r.updated_at, r.run_id LIMIT ")
                .push_bind(RECONCILE_BATCH_SIZE);
        }
    }
    candidates.push(" FOR UPDATE OF r SKIP LOCKED");
    let candidate_rows: Vec<(String, i64)> =
        candidates.build_query_as().fetch_all(&mut *tx).await?;

    // One savepoint per run (T5): a poison row (for example a paused
    // space refusing the canonical settle) rolls back only itself and
    // never blocks the rest of the sweep.
    let mut settled = 0usize;
    for (run_id, fence) in &candidate_rows {
        sqlx::query("SAVEPOINT settle_run")
            .execute(&mut *tx)
            .await?;
        let outcome = settle_one_failed_run(&mut tx, run_id, *fence, message).await;
        match outcome {
            Ok(true) => {
                sqlx::query("RELEASE SAVEPOINT settle_run")
                    .execute(&mut *tx)
                    .await?;
                settled += 1;
            }
            Ok(false) => {
                sqlx::query("RELEASE SAVEPOINT settle_run")
                    .execute(&mut *tx)
                    .await?;
            }
            Err(error) => {
                let _ = sqlx::query("ROLLBACK TO SAVEPOINT settle_run")
                    .execute(&mut *tx)
                    .await;
                let _ = sqlx::query("RELEASE SAVEPOINT settle_run")
                    .execute(&mut *tx)
                    .await;
                tracing::warn!(run_id = %run_id, error = %error, "settling one failed run failed; continuing the sweep");
            }
        }
    }
    tx.commit().await?;
    Ok(settled)
}

/// Settle one candidate failed, mirror it into the canonical tables,
/// and enqueue its drawn-out failure notice in the same transaction
/// (the reply job the sweep owes a finished run).
async fn settle_one_failed_run(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    run_id: &str,
    fence: i64,
    message: &str,
) -> Result<bool, FailureStorageError> {
    let updated = sqlx::query(
        "UPDATE public.rakazo_runs r
           SET status = 'failed', fence = r.fence + 1, updated_at = statement_timestamp(),
               status_history = r.status_history || '[\"failed\"]'::jsonb,
               events = r.events || jsonb_build_array(jsonb_build_object(
                   'seq', jsonb_array_length(r.events), 'kind', 'error',
                   'payload', jsonb_build_object('type', 'error', 'message', $3::text)))
         WHERE r.run_id = $1 AND r.fence = $2
           AND r.status IN ('queued', 'leased', 'running')",
    )
    .bind(run_id)
    .bind(fence)
    .bind(message)
    .execute(&mut **tx)
    .await?;
    if updated.rows_affected() == 0 {
        return Ok(false);
    }
    // MSG-7 R20: settle_canonical_run scheduled the reply job
    // in this same transaction (90 s out for a failure).
    rakazo_db::run_cancellation::settle_canonical_run(tx, run_id, "failed", Some(message)).await?;
    Ok(true)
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
