//! threads/stop, threads/stopHelper and threads/retry
//! over Postgres (ORG-15): target resolution through
//! the shipped conversation scope, the stop through
//! ORG-34's `thread_stop` + `finish_stop`, the retry
//! through `rakazo_db::run_retry`. TS sources:
//! `apps/api/src/routes/threads.ts`,
//! `apps/api/src/threads/thread-stop.ts`,
//! `apps/api/src/threads/thread-retry.ts`.

use std::sync::Arc;

use axum::body::Bytes;
use axum::extract::{Extension, State};
use axum::middleware;
use axum::response::Response;
use axum::routing::post;
use axum::Router;
use serde_json::{Value, json};
use sqlx::PgPool;

use rakazo_contracts::ids::Actor;
use rakazo_contracts::spaces::SpaceChangeKind;
use rakazo_contracts::threads::ThreadTarget;
use rakazo_contracts::threads_rpc::{RetryInput, StopHelperInput};
use rakazo_db::queue::{ENQUEUE_JOB_SQL, Job};
use rakazo_db::run_cancellation::notify_cancellation_event;
use rakazo_db::run_retry::{RetryError, RetryOutcome, RetryTarget, retry_run};
use rakazo_db::thread_stop::{StopScope, StopTarget, cancel_thread_runs};

use crate::auth_guard::{ActorContext, SignedInGuard, signed_in_guard};
use crate::conversation_scope::resolve_chat;
use crate::rpc::RpcError;
use crate::rpc_orgs::bad_request;
use crate::rpc_orgs_pg::run_pg;
use crate::run_stop::{StopDeps, finish_stop};

/// One PG thread-runs mount: the pool and the shared
/// computer supervisor the stop teardown runs through.
#[derive(Clone)]
pub struct ThreadRunsPgState {
    pub pool: PgPool,
    pub supervisor: Arc<dyn crate::rpc_computer2::ComputerSupervisor>,
}

/// The unguarded mount (the app's own guard layer applies).
pub fn router(
    pool: PgPool,
    supervisor: Arc<dyn crate::rpc_computer2::ComputerSupervisor>,
) -> Router {
    build_router(ThreadRunsPgState { pool, supervisor }, None)
}

/// The mount with the signed-in guard, for tests.
pub fn router_with_guard(state: ThreadRunsPgState, guard: SignedInGuard) -> Router {
    build_router(state, Some(guard))
}

fn build_router(state: ThreadRunsPgState, guard: Option<SignedInGuard>) -> Router {
    let router = Router::new()
        .route("/rpc/threads/stop", post(stop_h))
        .route("/rpc/threads/stopHelper", post(stop_helper_h))
        .route("/rpc/threads/retry", post(retry_h))
        .with_state(state);
    match guard {
        Some(guard) => router.layer(middleware::from_fn_with_state(guard, signed_in_guard)),
        None => router,
    }
}

/// The app mount: Postgres serves the three procedures
/// here (the memory router excludes them there);
/// memory mode mounts nothing.
pub fn mount(
    pool: Option<PgPool>,
    supervisor: Arc<dyn crate::rpc_computer2::ComputerSupervisor>,
) -> Router {
    match pool {
        Some(pool) => router(pool, supervisor),
        None => Router::new(),
    }
}

fn db_error(error: sqlx::Error) -> RpcError {
    tracing::error!(error = %error, "thread runs failed");
    RpcError {
        code: "INTERNAL",
        message: "Internal server error".to_string(),
        status: 500,
    }
}

fn not_found() -> RpcError {
    RpcError {
        code: "NOT_FOUND",
        message: "Resource not found".to_string(),
        status: 404,
    }
}

fn parse<T: serde::de::DeserializeOwned>(input: &Value, procedure: &str) -> Result<T, RpcError> {
    serde_json::from_value(input.clone())
        .map_err(|error| bad_request(format!("{procedure} input is invalid: {error}")))
}

/// The target names exactly one chat (TS `threadTarget`).
fn target_ids(input: &ThreadTarget) -> Result<(Option<String>, Option<String>), RpcError> {
    match (&input.bot_id, &input.group_id) {
        (Some(bot), None) => Ok((Some(bot.clone()), None)),
        (None, Some(group)) => Ok((None, Some(group.clone()))),
        _ => Err(bad_request("Input validation failed")),
    }
}

async fn resolve(
    pool: &PgPool,
    actor: &Actor,
    bot_id: Option<&str>,
    group_id: Option<&str>,
) -> Result<crate::conversation_scope::Chat, RpcError> {
    resolve_chat(pool, actor, bot_id, group_id, None, false)
        .await
        .map_err(db_error)?
        .ok_or_else(not_found)
}

/// The bots a stop scopes to: the chat's bot, or a
/// group's active members in join order.
async fn target_bots(
    pool: &PgPool,
    actor: &Actor,
    group_id: Option<&str>,
    chat_bot_id: &str,
) -> Result<Vec<String>, RpcError> {
    match group_id {
        None => Ok(vec![chat_bot_id.to_owned()]),
        Some(group_id) => {
            let members: Vec<String> = sqlx::query_scalar(
                r#"SELECT m."botId" FROM chat_group_members m
                   JOIN bots b ON b.id = m."botId" AND b."archivedAt" IS NULL
                   WHERE m."groupId" = $1 AND b."spaceId" = $2
                   ORDER BY m."createdAt" ASC, m."botId" ASC"#,
            )
            .bind(group_id)
            .bind(actor.space_id.as_str())
            .fetch_all(pool)
            .await
            .map_err(db_error)?;
            Ok(members)
        }
    }
}

async fn stop_with_scope(
    state: &ThreadRunsPgState,
    actor: &Actor,
    input: &ThreadTarget,
    helper_of: Option<&str>,
) -> Result<Value, RpcError> {
    let (bot_id, group_id) = target_ids(input)?;
    let chat = resolve(
        &state.pool,
        actor,
        bot_id.as_deref(),
        group_id.as_deref(),
    )
    .await?;
    let bot_ids = target_bots(&state.pool, actor, group_id.as_deref(), &chat.bot_id).await?;
    let scope = helper_of.map_or(StopScope::All, StopScope::HelperOf);
    let space_id = actor.space_id.as_str().to_owned();
    let user_id = actor.user_id.as_str().to_owned();
    let thread_id = chat.thread_id.clone();
    let mut tx = rakazo_db::system_tx::begin(
        &state.pool,
        "stop a conversation",
        rakazo_db::system_tx::Isolation::ReadCommitted,
    )
    .await
    .map_err(db_error)?;
    let target = StopTarget {
        space_id: &space_id,
        thread_id: &thread_id,
        bot_ids: &bot_ids,
    };
    let stop = cancel_thread_runs(&mut tx, &target, scope, None, None)
        .await
        .map_err(db_error)?;
    tx.commit().await.map_err(db_error)?;
    let deps = StopDeps {
        pool: &state.pool,
        supervisor: state.supervisor.as_ref(),
        helper: None,
    };
    finish_stop(&deps, &space_id, &user_id, &thread_id, stop).await;
    Ok(json!({ "ok": true }))
}

async fn stop_h(
    State(state): State<ThreadRunsPgState>,
    actor: Option<Extension<ActorContext>>,
    body: Bytes,
) -> Response {
    run_pg(&actor, &body, |actor, input| async move {
        let parsed: ThreadTarget = parse(&input, "threads.stop")?;
        stop_with_scope(&state, &actor, &parsed, None).await
    })
    .await
}

async fn stop_helper_h(
    State(state): State<ThreadRunsPgState>,
    actor: Option<Extension<ActorContext>>,
    body: Bytes,
) -> Response {
    run_pg(&actor, &body, |actor, input| async move {
        let parsed: StopHelperInput = parse(&input, "threads.stopHelper")?;
        let message_id = parsed.message_id.clone();
        stop_with_scope(&state, &actor, &parsed.target, Some(&message_id)).await
    })
    .await
}

fn retry_error(error: RetryError) -> RpcError {
    match error {
        RetryError::Isolation => not_found(),
        RetryError::Stale => RpcError {
            code: "CONFLICT",
            message: "This reply can no longer be retried.".to_string(),
            status: 409,
        },
        RetryError::Teaching => RpcError {
            code: "CONFLICT",
            message: "Stop teaching first".to_string(),
            status: 409,
        },
        RetryError::SpaceBusy => RpcError {
            code: "CONFLICT",
            message: "Space deletion is already in progress".to_string(),
            status: 409,
        },
        RetryError::Database(error) => db_error(error),
    }
}

/// TS `wakeRun`: the continue job under the run's own
/// replace key, best effort after the commit.
async fn wake_run(pool: &PgPool, run_id: &str) {
    let job = Job {
        name: "run.continue".to_owned(),
        payload: json!({ "runId": run_id }),
        queue_name: None,
        available_at: None,
        max_attempts: None,
        replace_key: Some(format!("run:{run_id}")),
    };
    if let Err(error) = sqlx::query(ENQUEUE_JOB_SQL)
        .bind(&job.name)
        .bind(&job.payload)
        .bind(&job.queue_name)
        .bind(job.available_at)
        .bind(job.max_attempts)
        .bind(&job.replace_key)
        .execute(pool)
        .await
    {
        tracing::warn!(run_id, error = %error, "run wake failed");
    }
}

async fn retry_h(
    State(state): State<ThreadRunsPgState>,
    actor: Option<Extension<ActorContext>>,
    body: Bytes,
) -> Response {
    run_pg(&actor, &body, |actor, input| async move {
        let parsed: RetryInput = parse(&input, "threads.retry")?;
        let (bot_id, group_id) = target_ids(&parsed.target)?;
        let chat = resolve(
            &state.pool,
            &actor,
            bot_id.as_deref(),
            group_id.as_deref(),
        )
        .await?;
        let space_id = actor.space_id.as_str().to_owned();
        let user_id = actor.user_id.as_str().to_owned();
        let outcome = if let Some(group_id) = &group_id {
            retry_run(
                &state.pool,
                &space_id,
                &user_id,
                &RetryTarget::Group {
                    group_id,
                    thread_id: &chat.thread_id,
                },
                &parsed.run_id,
            )
            .await
        } else {
            retry_run(
                &state.pool,
                &space_id,
                &user_id,
                &RetryTarget::Bot {
                    bot_id: &chat.bot_id,
                    thread_id: &chat.thread_id,
                },
                &parsed.run_id,
            )
            .await
        }
        .map_err(retry_error)?;
        let run_id = match &outcome {
            RetryOutcome::Created { run_id, seq } => {
                wake_run(&state.pool, run_id).await;
                notify_cancellation_event(&state.pool, &chat.thread_id, run_id, *seq).await;
                rakazo_db::space_changes::publish(
                    &state.pool,
                    &space_id,
                    SpaceChangeKind::Runs,
                )
                .await;
                run_id.clone()
            }
            RetryOutcome::Existing { run_id, status } => {
                if status == "queued" || status == "waiting_takeover" {
                    wake_run(&state.pool, run_id).await;
                }
                run_id.clone()
            }
        };
        Ok(json!({ "runId": run_id }))
    })
    .await
}
