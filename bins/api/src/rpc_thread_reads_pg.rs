//! threads/head, threads/get (the snapshot) and
//! threads/exportMarkdown over Postgres (ORG-31):
//! target resolution and the message page reuse the
//! shipped stores; the snapshot's runs, live projection,
//! failure and retry picks read in `rakazo_db`.

use std::sync::Arc;

use axum::body::Bytes;
use axum::extract::{Extension, State};
use axum::middleware;
use axum::response::Response;
use axum::routing::post;
use axum::Router;
use chrono::{DateTime, Utc};
use rakazo_contracts::ids::Id;
use rakazo_contracts::runs::{Run, RunStatus, RunTrigger};
use rakazo_contracts::spaces::GroupMember;
use rakazo_contracts::threads::{ThreadMessage, ThreadSnapshot, ThreadTarget};
use rakazo_contracts::threads_message_blocks::MessageBlock;
use rakazo_contracts::threads_rpc::{ThreadHeadOutput, ThreadMessagesInput};
use rakazo_core::messages::live::{LiveEvent, RunSample, project_live};
use rakazo_db::thread_snapshot::{
    self, RunRow, SnapshotError,
};
use serde_json::{Value, json};
use sqlx::PgPool;

use crate::auth_guard::{ActorContext, SignedInGuard, signed_in_guard};
use crate::conversation_scope::{Chat, resolve_chat};
use crate::rpc::RpcError;
use crate::rpc_orgs::bad_request;
use crate::rpc_orgs_pg::run_pg;
use crate::store_pg::{PgStore, PgStoreError};

/// One PG thread-reads mount: just the pool; the page
/// reads go through the shipped store over it.
#[derive(Clone)]
pub struct ThreadReadsPgState {
    pub pool: PgPool,
}

impl ThreadReadsPgState {
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }
}

/// The unguarded mount (the app's own guard layer applies).
pub fn router(pool: PgPool) -> Router {
    build_router(ThreadReadsPgState::new(pool), None)
}

/// The mount with the signed-in guard, for tests.
pub fn router_with_guard(state: ThreadReadsPgState, guard: SignedInGuard) -> Router {
    build_router(state, Some(guard))
}

fn build_router(state: ThreadReadsPgState, guard: Option<SignedInGuard>) -> Router {
    let router = Router::new()
        .route("/rpc/threads/head", post(head_h))
        .route("/rpc/threads/get", post(get_h))
        .route("/rpc/threads/exportMarkdown", post(export_h))
        .with_state(state);
    match guard {
        Some(guard) => router.layer(middleware::from_fn_with_state(guard, signed_in_guard)),
        None => router,
    }
}

/// The app mount: Postgres swaps the memory threads
/// router's get/head for these handlers and its
/// stop/stopHelper/retry for the thread-runs mount's
/// (ORG-15); memory mode keeps the seeded router whole.
pub fn mount(pool: Option<PgPool>, store: Arc<crate::rpc_threads2::Threads2Store>) -> Router {
    match pool {
        Some(pool) => crate::rpc_threads2::router_without_reads_runs_reactions(store).merge(router(pool)),
        None => crate::rpc_threads2::router(store),
    }
}

fn snapshot_error(error: SnapshotError) -> RpcError {
    match error {
        SnapshotError::NotFound => RpcError {
            code: "NOT_FOUND",
            message: "Resource not found".to_string(),
            status: 404,
        },
        SnapshotError::Message(message) => {
            tracing::error!(message, "thread snapshot failed");
            RpcError {
                code: "INTERNAL",
                message: "Internal server error".to_string(),
                status: 500,
            }
        }
        SnapshotError::Database(error) => {
            tracing::error!(error = %error, "thread snapshot failed");
            RpcError {
                code: "INTERNAL",
                message: "Internal server error".to_string(),
                status: 500,
            }
        }
    }
}

fn not_found() -> RpcError {
    snapshot_error(SnapshotError::NotFound)
}

fn pg_store_error(error: PgStoreError) -> RpcError {
    match error {
        PgStoreError::NotFound => not_found(),
        PgStoreError::Conflict(message) => RpcError {
            code: "CONFLICT",
            message,
            status: 409,
        },
        PgStoreError::BadRequest(message) => RpcError::bad_request(message),
        PgStoreError::Forbidden(message) => RpcError::forbidden(message),
        PgStoreError::ChatMoved => RpcError {
            code: "CHAT_MOVED",
            message: "This chat moved. Refresh and try again.".into(),
            status: 409,
        },
        PgStoreError::Db(detail) => {
            tracing::warn!(error = %detail, "postgres store error");
            RpcError {
                code: "INTERNAL_SERVER_ERROR",
                message: "Internal Server Error".into(),
                status: 500,
            }
        }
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
    actor: &rakazo_contracts::ids::Actor,
    bot_id: Option<&str>,
    group_id: Option<&str>,
    include_archived: bool,
) -> Result<Chat, RpcError> {
    resolve_chat(pool, actor, bot_id, group_id, None, include_archived)
        .await
        .map_err(|error| snapshot_error(SnapshotError::Database(error)))?
        .ok_or_else(not_found)
}

fn iso_of(value: DateTime<Utc>) -> String {
    value.format("%Y-%m-%dT%H:%M:%S%.3fZ").to_string()
}

fn enum_from_text<T: serde::de::DeserializeOwned>(text: &str) -> Result<T, RpcError> {
    serde_json::from_value(Value::String(text.to_owned())).map_err(|_| {
        snapshot_error(SnapshotError::Message(format!(
            "stored run value is invalid: {text}"
        )))
    })
}

fn stored_id(value: &str) -> Result<Id, RpcError> {
    Id::new(value.to_owned()).map_err(|_| {
        snapshot_error(SnapshotError::Message(
            "stored identifier is invalid".to_owned(),
        ))
    })
}

/// TS `mapRun` plus the retry marker (B3).
fn map_run(row: &RunRow, retryable: bool) -> Result<Run, RpcError> {
    Ok(Run {
        id: row.id.clone(),
        user_id: Some(row.user_id.clone()),
        bot_id: row.bot_id.clone(),
        thread_id: row.thread_id.clone(),
        task_id: row.task_id.clone(),
        status: enum_from_text::<RunStatus>(&row.status)?,
        trigger: enum_from_text::<RunTrigger>(&row.trigger)?,
        routine_id: row.routine_id.clone(),
        routine_name: Some(row.routine_name.clone()),
        model_provider: row.model_provider.clone(),
        model_id: row.model_id.clone(),
        error: thread_snapshot::run_error(row),
        retryable: retryable.then_some(true),
        started_at: row.started_at.map(iso_of),
        completed_at: row.completed_at.map(iso_of),
        created_at: iso_of(row.created_at),
    })
}

fn samples(runs: &[RunRow]) -> Vec<RunSample> {
    runs.iter()
        .map(|run| RunSample {
            id: run.id.clone(),
            status: run.status.clone(),
        })
        .collect()
}

/// TS `messagesWithLiveEvents`: the page first, then the
/// live projection (progress/steps always kept, subagent
/// chips only when not already persisted), sliced to the
/// newest page.
fn merge_live(persisted: Vec<ThreadMessage>, events: &[LiveEvent], runs: &[RunSample]) -> Vec<ThreadMessage> {
    let persisted_subagents: Vec<String> = persisted
        .iter()
        .flat_map(|row| row.blocks.iter())
        .filter_map(|block| match block {
            MessageBlock::Subagent { agent_id, .. } => Some(agent_id.clone()),
            _ => None,
        })
        .collect();
    let live: Vec<ThreadMessage> = project_live(events, runs)
        .into_iter()
        .filter(|message| {
            if message.blocks.iter().any(|block| {
                matches!(block, MessageBlock::Progress { .. } | MessageBlock::Steps { .. })
            }) {
                return true;
            }
            match message.id.strip_prefix("subagent:") {
                Some(agent_id) => !persisted_subagents.iter().any(|id| id == agent_id),
                None => false,
            }
        })
        .collect();
    let mut all = persisted;
    all.extend(live);
    if all.len() > 100 {
        all.drain(..all.len() - 100);
    }
    all
}

async fn message_page(
    pool: &PgPool,
    actor: &rakazo_contracts::ids::Actor,
    bot_id: Option<&str>,
    group_id: Option<&str>,
    before: Option<i64>,
    include_peer_runs: Option<bool>,
) -> Result<rakazo_contracts::threads::ThreadMessagePage, RpcError> {
    let store = PgStore::new(pool.clone());
    store
        .thread_messages(
            actor,
            &ThreadMessagesInput {
                target: ThreadTarget {
                    bot_id: bot_id.map(str::to_owned),
                    group_id: group_id.map(str::to_owned),
                },
                before,
                include_peer_runs,
                include_peer_receipts: None,
                around: None,
            },
        )
        .await
        .map_err(pg_store_error)
}

async fn head_h(
    State(state): State<ThreadReadsPgState>,
    actor: Option<Extension<ActorContext>>,
    body: Bytes,
) -> Response {
    run_pg(&actor, &body, |actor, input| async move {
        let parsed: ThreadTarget = parse(&input, "threads.head")?;
        let (bot_id, group_id) = target_ids(&parsed)?;
        let chat = resolve(
            &state.pool,
            &actor,
            bot_id.as_deref(),
            group_id.as_deref(),
            false,
        )
        .await?;
        let mut conn = state
            .pool
            .acquire()
            .await
            .map_err(SnapshotError::Database)
            .map_err(snapshot_error)?;
        let cursor = thread_snapshot::thread_cursor(&mut conn, &chat.thread_id)
            .await
            .map_err(snapshot_error)?;
        let output = ThreadHeadOutput {
            thread_id: chat.thread_id,
            cursor,
        };
        Ok(serde_json::to_value(output).unwrap_or(Value::Null))
    })
    .await
}

async fn get_h(
    State(state): State<ThreadReadsPgState>,
    actor: Option<Extension<ActorContext>>,
    body: Bytes,
) -> Response {
    run_pg(&actor, &body, |actor, input| async move {
        let parsed: ThreadTarget = parse(&input, "threads.get")?;
        let (bot_id, group_id) = target_ids(&parsed)?;
        snapshot_value(&state, &actor, bot_id, group_id).await
    })
    .await
}

/// A snapshot load failure, classified for ACC-26 B8: a
/// serialization failure (SQLSTATE 40001) at the transaction
/// boundary is worth one retry with the next bot; everything
/// else is the plain RPC error.
pub(crate) enum SnapshotLoadError {
    Isolation,
    Rpc(RpcError),
}

fn load_error(error: SnapshotError) -> SnapshotLoadError {
    if let SnapshotError::Database(sqlx::Error::Database(db)) = &error
        && db.code().as_deref() == Some("40001")
    {
        return SnapshotLoadError::Isolation;
    }
    SnapshotLoadError::Rpc(snapshot_error(error))
}

/// The snapshot value for a bot or group target (ORG-31 core),
/// classified (ACC-26): resolve the chat, then read the
/// snapshot in one repeatable-read transaction.
pub(crate) async fn snapshot_value_classified(
    state: &ThreadReadsPgState,
    actor: &rakazo_contracts::ids::Actor,
    bot_id: Option<String>,
    group_id: Option<String>,
) -> Result<Value, SnapshotLoadError> {
        let space_id = actor.space_id.as_str().to_owned();
        let user_id = actor.user_id.as_str().to_owned();
        let chat = resolve(
            &state.pool,
            actor,
            bot_id.as_deref(),
            group_id.as_deref(),
            true,
        )
        .await
        .map_err(SnapshotLoadError::Rpc)?;
        let mut conn = state
            .pool
            .acquire()
            .await
            .map_err(SnapshotError::Database)
            .map_err(load_error)?;
        let kind_row: Option<(Option<String>, Option<String>)> = sqlx::query_as(
            r#"SELECT "groupId", "memberBotId" FROM threads WHERE id = $1"#,
        )
        .bind(&chat.thread_id)
        .fetch_optional(&mut *conn)
        .await
        .map_err(SnapshotError::Database)
        .map_err(load_error)?;
        let (thread_group, _member_bot) =
            kind_row.ok_or_else(not_found).map_err(SnapshotLoadError::Rpc)?;

        let mut tx = thread_snapshot::begin_snapshot(&state.pool)
            .await
            .map_err(load_error)?;
        thread_snapshot::lock_thread_share(&mut tx, &chat.thread_id)
            .await
            .map_err(load_error)?;

        let snapshot = if let Some(group_id) = thread_group {
            group_snapshot(
                state,
                actor,
                &mut tx,
                &space_id,
                &user_id,
                &chat,
                &group_id,
                group_id.clone(),
            )
            .await
            .map_err(SnapshotLoadError::Rpc)?
        } else {
            bot_snapshot(state, actor, &mut tx, &space_id, &user_id, &chat, bot_id.clone())
                .await
                .map_err(SnapshotLoadError::Rpc)?
        };
        tx.commit()
            .await
            .map_err(SnapshotError::Database)
            .map_err(load_error)?;
        let _ = conn;
        Ok(serde_json::to_value(snapshot).unwrap_or(Value::Null))
}

/// The plain-`RpcError` snapshot value for a bot or group
/// target (ORG-31 `threads/get`); an isolation failure reads
/// as the same internal error `snapshot_error` always gave it.
pub(crate) async fn snapshot_value(
    state: &ThreadReadsPgState,
    actor: &rakazo_contracts::ids::Actor,
    bot_id: Option<String>,
    group_id: Option<String>,
) -> Result<Value, RpcError> {
    snapshot_value_classified(state, actor, bot_id, group_id)
        .await
        .map_err(|error| match error {
            SnapshotLoadError::Rpc(rpc) => rpc,
            SnapshotLoadError::Isolation => RpcError {
                code: "INTERNAL",
                message: "Internal server error".to_string(),
                status: 500,
            },
        })
}

#[allow(clippy::too_many_arguments)]
async fn bot_snapshot(
    state: &ThreadReadsPgState,
    actor: &rakazo_contracts::ids::Actor,
    tx: &mut sqlx::PgConnection,
    space_id: &str,
    user_id: &str,
    chat: &Chat,
    bot_input: Option<String>,
) -> Result<ThreadSnapshot, RpcError> {
    let bot = thread_snapshot::bot_row(tx, space_id, &chat.bot_id)
        .await
        .map_err(snapshot_error)?
        .ok_or_else(not_found)?;
    let active = thread_snapshot::bot_active_runs(tx, &chat.bot_id, &chat.thread_id)
        .await
        .map_err(snapshot_error)?;
    let core = thread_snapshot::pick_primary_private_active(&active).cloned();
    let run_row = match core {
        Some(run) => Some(run),
        None => {
            let busy = thread_snapshot::bot_busy_or_failed(tx, &chat.bot_id, &chat.thread_id)
                .await
                .map_err(snapshot_error)?;
            let newest = thread_snapshot::bot_newest_terminal_id(tx, &chat.bot_id, &chat.thread_id)
                .await
                .map_err(snapshot_error)?;
            busy.filter(|run| newest.as_deref() == Some(run.id.as_str()))
        }
    };
    let retryable = match &run_row {
        Some(run) if run.status == "failed" => {
            thread_snapshot::find_retryable_reply_source(
                tx,
                space_id,
                run,
                Some(user_id),
            )
            .await
            .map_err(snapshot_error)?
            .is_some()
        }
        _ => false,
    };
    let cursor = thread_snapshot::thread_cursor(tx, &chat.thread_id)
        .await
        .map_err(snapshot_error)?;
    let live_ids: Vec<String> = active
        .iter()
        .filter(|run| run.trigger != "bot_message")
        .map(|run| run.id.clone())
        .collect();
    let events = thread_snapshot::live_events(tx, space_id, &chat.thread_id, &live_ids)
        .await
        .map_err(snapshot_error)?;
    let computer = thread_snapshot::bot_computer_status(tx, user_id, &bot)
        .await
        .map_err(snapshot_error)?;
    let page = message_page(&state.pool, actor, bot_input.as_deref(), None, None, None).await?;
    let messages = merge_live(page.messages.clone(), &events, &samples(&active));
    Ok(ThreadSnapshot {
        thread_id: chat.thread_id.clone(),
        space_id: Some(space_id.to_owned()),
        cursor,
        older_cursor: page.older_cursor,
        messages,
        bot_id: Some(chat.bot_id.clone()),
        group_id: None,
        group_name: None,
        members: None,
        run: run_row.as_ref().map(|run| map_run(run, retryable)).transpose()?,
        active_runs: Some(
            active
                .iter()
                .map(|run| map_run(run, false))
                .collect::<Result<Vec<_>, _>>()?,
        ),
        computer: Some(serde_json::to_value(computer).unwrap_or(Value::Null)),
    })
}

#[allow(clippy::too_many_arguments)]
async fn group_snapshot(
    state: &ThreadReadsPgState,
    actor: &rakazo_contracts::ids::Actor,
    tx: &mut sqlx::PgConnection,
    space_id: &str,
    user_id: &str,
    chat: &Chat,
    group_id: &str,
    group_input: String,
) -> Result<ThreadSnapshot, RpcError> {
    let group = thread_snapshot::group_snapshot_row(tx, space_id, group_id, true)
        .await
        .map_err(snapshot_error)?
        .ok_or_else(not_found)?;
    let active = thread_snapshot::group_active_runs(tx, &chat.thread_id)
        .await
        .map_err(snapshot_error)?;
    let terminals = thread_snapshot::group_recent_terminals(tx, &chat.thread_id)
        .await
        .map_err(snapshot_error)?;
    let latest = thread_snapshot::pick_latest_terminal(&terminals).cloned();
    let failed = latest
        .filter(|run| {
            run.status == "failed"
                && !active
                    .iter()
                    .any(|candidate| candidate.retry_of_run_id.as_deref() == Some(run.id.as_str()))
        });
    let run_row = failed
        .clone()
        .or_else(|| thread_snapshot::pick_primary_active(&active).cloned());
    let member_bot_ids: Vec<String> = group.members.iter().map(|m| m.bot_id.clone()).collect();
    let retryable = match &run_row {
        Some(run) if run.status == "failed" => {
            let viewer = if member_bot_ids.contains(&run.bot_id) {
                Some(user_id)
            } else {
                None
            };
            thread_snapshot::find_retryable_reply_source(tx, space_id, run, viewer)
                .await
                .map_err(snapshot_error)?
                .is_some()
        }
        _ => false,
    };
    let statuses = thread_snapshot::bot_run_statuses(tx, &member_bot_ids)
        .await
        .map_err(snapshot_error)?;
    let members: Vec<Value> = group
        .members
        .iter()
        .map(|member| {
            serde_json::to_value(GroupMember {
                bot_id: stored_id(&member.bot_id).unwrap_or_else(|_| {
                    Id::new("invalid").expect("invalid id")
                }),
                name: member.name.clone(),
                color: member.color.clone(),
                avatar_set: member.avatar_set.clone(),
                status: statuses.get(&member.bot_id).cloned(),
            })
            .unwrap_or(Value::Null)
        })
        .collect();
    let cursor = thread_snapshot::thread_cursor(tx, &chat.thread_id)
        .await
        .map_err(snapshot_error)?;
    let live_ids: Vec<String> = active.iter().map(|run| run.id.clone()).collect();
    let events = thread_snapshot::live_events(tx, space_id, &chat.thread_id, &live_ids)
        .await
        .map_err(snapshot_error)?;
    let page = message_page(
        &state.pool,
        actor,
        None,
        Some(group_input.as_str()),
        None,
        None,
    )
    .await?;
    let messages = merge_live(page.messages.clone(), &events, &samples(&active));
    Ok(ThreadSnapshot {
        thread_id: chat.thread_id.clone(),
        space_id: Some(space_id.to_owned()),
        cursor,
        older_cursor: page.older_cursor,
        messages,
        bot_id: None,
        group_id: Some(group_id.to_owned()),
        group_name: Some(group.name.clone()),
        members: Some(members),
        run: run_row.as_ref().map(|run| map_run(run, retryable)).transpose()?,
        active_runs: Some(
            active
                .iter()
                .map(|run| map_run(run, false))
                .collect::<Result<Vec<_>, _>>()?,
        ),
        computer: None,
    })
}

fn too_long() -> RpcError {
    RpcError {
        code: "UNPROCESSABLE_CONTENT",
        message: "This chat is too long to export".to_string(),
        status: 422,
    }
}

async fn export_h(
    State(state): State<ThreadReadsPgState>,
    actor: Option<Extension<ActorContext>>,
    body: Bytes,
) -> Response {
    run_pg(&actor, &body, |actor, input| async move {
        let parsed: ThreadTarget = parse(&input, "threads.exportMarkdown")?;
        let (bot_id, group_id) = target_ids(&parsed)?;
        let space_id = actor.space_id.as_str().to_owned();
        let chat = resolve(
            &state.pool,
            &actor,
            bot_id.as_deref(),
            group_id.as_deref(),
            true,
        )
        .await?;
        let count = thread_snapshot::thread_message_count(&state.pool, &chat.thread_id)
            .await
            .map_err(snapshot_error)?;
        if count > rakazo_auth::chat_export::EXPORT_MAX_MESSAGES as i64 {
            return Err(too_long());
        }
        let mut conn = state
            .pool
            .acquire()
            .await
            .map_err(SnapshotError::Database)
            .map_err(snapshot_error)?;
        let (title, group_name): (String, Option<String>) = match &group_id {
            Some(gid) => {
                let row = thread_snapshot::group_snapshot_row(&mut conn, &space_id, gid, true)
                    .await
                    .map_err(snapshot_error)?
                    .ok_or_else(not_found)?;
                (row.name.clone(), Some(row.name))
            }
            None => {
                let row = thread_snapshot::bot_row(&mut conn, &space_id, &chat.bot_id)
                    .await
                    .map_err(snapshot_error)?
                    .ok_or_else(not_found)?;
                (row.name.clone(), None)
            }
        };
        drop(conn);
        let mut pages: Vec<Vec<ThreadMessage>> = Vec::new();
        let mut before: Option<i64> = None;
        loop {
            let page = message_page(
                &state.pool,
                &actor,
                bot_id.as_deref(),
                group_id.as_deref(),
                before,
                Some(false),
            )
            .await?;
            let exhausted = page.messages.len() < 100;
            before = page.older_cursor;
            pages.push(page.messages);
            if exhausted || before.is_none() {
                break;
            }
        }
        pages.reverse();
        let messages: Vec<ThreadMessage> = pages.into_iter().flatten().collect();
        let mut needed: Vec<String> = Vec::new();
        for message in &messages {
            if let Some(bot) = &message.bot_id
                && !needed.contains(bot)
            {
                needed.push(bot.clone());
            }
        }
        let mut names: std::collections::HashMap<String, String> = std::collections::HashMap::new();
        if !needed.is_empty() {
            let rows: Vec<(String, String)> = sqlx::query_as(
                r#"SELECT id, name FROM bots WHERE "spaceId" = $1 AND id = ANY($2)"#,
            )
            .bind(&space_id)
            .bind(&needed)
            .fetch_all(&state.pool)
            .await
            .map_err(SnapshotError::Database)
            .map_err(snapshot_error)?;
            names.extend(rows);
        }
        let title_for_bot = group_name.is_none();
        let markdown = rakazo_auth::chat_export::chat_markdown(&title, &messages, &|bot_id| {
            bot_id
                .and_then(|id| names.get(id).cloned())
                .or_else(|| title_for_bot.then(|| title.clone()))
        });
        let file = json!({
            "fileName": rakazo_auth::chat_export::chat_export_file_name(&title),
            "markdown": markdown,
        });
        let envelope = serde_json::to_vec(&json!({"json": file})).unwrap_or_default();
        if envelope.len() > 16 * 1024 * 1024 {
            return Err(too_long());
        }
        Ok(file)
    })
    .await
}
