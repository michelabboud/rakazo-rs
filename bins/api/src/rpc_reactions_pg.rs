//! threads/react, threads/skipImage and threads/followUp over
//! Postgres (TOOL-35): target resolution through the shipped
//! conversation scope, the writes through
//! `rakazo_db::reactions`, the bot follow-up through the PG
//! store's send. TS sources: `apps/api/src/routes/threads.ts`
//! (the three handlers), `apps/api/src/threads/thread-reactions.ts`,
//! `apps/api/src/threads/thread-images.ts`,
//! `apps/api/src/threads/thread-takeover.ts`.

use std::sync::Arc;

use axum::body::Bytes;
use axum::extract::{Extension, State};
use axum::middleware;
use axum::response::Response;
use axum::routing::post;
use axum::Router;
use serde_json::{Value, json};
use sqlx::{PgPool, Row};

use rakazo_auth::content_rows::ContentKeyRing;
use rakazo_contracts::ids::Actor;
use rakazo_contracts::threads::ThreadTarget;
use rakazo_contracts::threads_rpc::{FollowUpInput, MessageReaction, ReactInput, SkipImageInput};
use rakazo_db::reactions::{
    ReactionError, ResolvedTarget, answer_takeover_done, follow_up_group, react, skip_image,
};

use crate::auth_guard::{ActorContext, SignedInGuard, signed_in_guard};
use crate::conversation_scope::resolve_chat;
use crate::rpc::RpcError;
use crate::rpc_me_pg::{EnvModelSummary, ModelSummary};
use crate::rpc_orgs::bad_request;
use crate::rpc_orgs_pg::run_pg;
use crate::store_pg::{PgStore, PgStoreError};

/// One PG reactions mount: the pool, the content ring for
/// sealing, the PG store the bot follow-up sends through, and
/// the model summary `mayStartTurn` reads.
#[derive(Clone)]
pub struct ReactionsPgState {
    pub pool: PgPool,
    pub ring: Option<Arc<ContentKeyRing>>,
    pub store: PgStore,
    pub model: Arc<dyn ModelSummary + Send + Sync>,
}

/// The mount state for one pool and ring (the app mount and
/// tests share it).
pub fn state_for(pool: PgPool, ring: Option<Arc<ContentKeyRing>>) -> ReactionsPgState {
    ReactionsPgState {
        store: PgStore::new(pool.clone()),
        pool,
        ring,
        model: Arc::new(EnvModelSummary),
    }
}

/// The unguarded mount (the app's own guard layer applies).
pub fn router(pool: PgPool, ring: Option<Arc<ContentKeyRing>>) -> Router {
    build_router(state_for(pool, ring), None)
}

/// The mount with the signed-in guard, for tests.
pub fn router_with_guard(state: ReactionsPgState, guard: SignedInGuard) -> Router {
    build_router(state, Some(guard))
}

fn build_router(state: ReactionsPgState, guard: Option<SignedInGuard>) -> Router {
    let router = Router::new()
        .route("/rpc/threads/react", post(react_h))
        .route("/rpc/threads/skipImage", post(skip_image_h))
        .route("/rpc/threads/followUp", post(follow_up_h))
        .with_state(state);
    match guard {
        Some(guard) => router.layer(middleware::from_fn_with_state(guard, signed_in_guard)),
        None => router,
    }
}

/// The app mount: Postgres serves the three procedures here
/// (the memory router excludes them there); memory mode
/// mounts nothing.
pub fn mount(pool: Option<PgPool>, ring: Option<Arc<ContentKeyRing>>) -> Router {
    match pool {
        Some(pool) => router(pool, ring),
        None => Router::new(),
    }
}

fn db_error(error: sqlx::Error) -> RpcError {
    tracing::error!(error = %error, "thread reactions failed");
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

fn reaction_error(error: ReactionError) -> RpcError {
    match error {
        ReactionError::Isolation => not_found(),
        ReactionError::NotFound(message) => RpcError {
            code: "NOT_FOUND",
            message,
            status: 404,
        },
        ReactionError::Db(error) => {
            tracing::error!(error = %error, "thread reaction failed");
            RpcError {
                code: "INTERNAL",
                message: "Internal server error".to_string(),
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

/// The group's active members in join order (the resolve-time
/// read TS `resolveThreadTarget` makes).
async fn group_member_bots(
    pool: &PgPool,
    actor: &Actor,
    group_id: &str,
) -> Result<Vec<String>, RpcError> {
    sqlx::query_scalar(
        r#"SELECT m."botId" FROM chat_group_members m
           JOIN bots b ON b.id = m."botId" AND b."archivedAt" IS NULL
           WHERE m."groupId" = $1 AND b."spaceId" = $2
           ORDER BY m."createdAt" ASC, m."botId" ASC"#,
    )
    .bind(group_id)
    .bind(actor.space_id.as_str())
    .fetch_all(pool)
    .await
    .map_err(db_error)
}

/// Resolve the procedure target plus, for a group, its member
/// bots at resolve time.
async fn resolve_target(
    pool: &PgPool,
    actor: &Actor,
    target: &ThreadTarget,
) -> Result<ResolvedTarget, RpcError> {
    let (bot_id, group_id) = target_ids(target)?;
    let chat = resolve_chat(pool, actor, bot_id.as_deref(), group_id.as_deref(), None, false)
        .await
        .map_err(db_error)?
        .ok_or_else(not_found)?;
    Ok(match (&bot_id, &group_id) {
        (Some(bot), None) => ResolvedTarget::bot_chat(bot, &chat.thread_id),
        (None, Some(group)) => {
            let members = group_member_bots(pool, actor, group).await?;
            ResolvedTarget::group_chat(group, &chat.thread_id, members)
        }
        _ => return Err(bad_request("Input validation failed")),
    })
}

/// TS `teachingHoldsChat`: a recording taught skill for this
/// bot holds the chat for the teacher, or for anyone when the
/// bot is not in private mode.
async fn teaching_holds_chat(
    pool: &PgPool,
    actor: &Actor,
    bot_id: &str,
) -> Result<bool, RpcError> {
    sqlx::query_scalar(
        r#"SELECT EXISTS (
             SELECT 1 FROM taught_skills ts
             JOIN bots b ON b.id = ts."botId"
             WHERE ts."spaceId" = $1 AND ts."botId" = $2 AND ts.status = 'recording'
               AND (ts."userId" = $3 OR b."conversationMode" <> 'private'))"#,
    )
    .bind(actor.space_id.as_str())
    .bind(bot_id)
    .bind(actor.user_id.as_str())
    .fetch_one(pool)
    .await
    .map_err(db_error)
}

/// TS `botsRunOwnModels` for one bot: its own provider and
/// model run on a connected credential — the preferred one, a
/// credential for the provider, or the organization's model
/// connection. A missing bot row reads as runnable, as the TS
/// `every` over an empty set does.
async fn bot_runs_own_model(
    pool: &PgPool,
    actor: &Actor,
    bot_id: &str,
) -> Result<bool, RpcError> {
    let row = sqlx::query(
        r#"SELECT "modelProvider", "modelId", "modelCredentialId" FROM bots
           WHERE id = $1 AND "spaceId" = $2"#,
    )
    .bind(bot_id)
    .bind(actor.space_id.as_str())
    .fetch_optional(pool)
    .await
    .map_err(db_error)?;
    let Some(row) = row else {
        return Ok(true);
    };
    let provider: Option<String> = row.get("modelProvider");
    let model_id: Option<String> = row.get("modelId");
    let preferred: Option<String> = row.get("modelCredentialId");
    let (Some(provider), Some(model_id)) = (&provider, &model_id) else {
        return Ok(false);
    };
    if model_id.trim().is_empty() {
        return Ok(false);
    }
    let connected: bool = sqlx::query_scalar(
        r#"SELECT EXISTS (
             SELECT 1 FROM user_model_credentials
             WHERE "userId" = $1 AND (id = $2 OR provider = $3))
           OR EXISTS (
             SELECT 1 FROM organization_model_connections c
             JOIN spaces s ON s."organizationId" = c."organizationId"
             WHERE s.id = $4)"#,
    )
    .bind(actor.user_id.as_str())
    .bind(preferred.as_deref())
    .bind(provider.as_str())
    .bind(actor.space_id.as_str())
    .fetch_one(pool)
    .await
    .map_err(db_error)?;
    Ok(connected)
}

/// The emoji text a reaction message carries (TS
/// `MessageReaction` values).
fn reaction_text(reaction: &MessageReaction) -> &'static str {
    match reaction {
        MessageReaction::ThumbsUp => "👍",
        MessageReaction::ThumbsDown => "👎",
        MessageReaction::Heart => "❤️",
        MessageReaction::Laugh => "😂",
        MessageReaction::Party => "🎉",
        MessageReaction::Wow => "😮",
    }
}

async fn react_with(
    state: &ReactionsPgState,
    actor: &Actor,
    input: &ReactInput,
) -> Result<Value, RpcError> {
    // The contract's clientNonce bounds (1..=200).
    if input.client_nonce.is_empty() || input.client_nonce.chars().count() > 200 {
        return Err(bad_request("threads.react input is invalid: clientNonce"));
    }
    let target = resolve_target(&state.pool, actor, &input.target).await?;
    // TS `mayStartTurn`: a model is set up for the member or
    // the reacted bot runs its own, and teaching does not hold
    // a bot chat. The reacted bot is the chat's bot, or in a
    // group the message's bot (else the first member).
    let reacted_bot_id = match &target.bot_id {
        Some(bot) => Some(bot.clone()),
        None => {
            let from_message: Option<Option<String>> = sqlx::query_scalar(
                r#"SELECT "botId" FROM messages WHERE id = $1 AND "threadId" = $2"#,
            )
            .bind(&input.message_id)
            .bind(&target.thread_id)
            .fetch_optional(&state.pool)
            .await
            .map_err(db_error)?;
            from_message
                .flatten()
                .or_else(|| target.member_bot_ids.first().cloned())
        }
    };
    let model_ready = !state.model.of(actor).needs_model
        || match &reacted_bot_id {
            Some(bot) => bot_runs_own_model(&state.pool, actor, bot).await?,
            None => false,
        };
    let may_start_turn = model_ready
        && match &target.bot_id {
            Some(bot) => !teaching_holds_chat(&state.pool, actor, bot).await?,
            None => true,
        };
    let outcome = react(
        &state.pool,
        state.ring.as_ref(),
        actor.space_id.as_str(),
        actor.user_id.as_str(),
        &target,
        &input.message_id,
        reaction_text(&input.reaction),
        &input.client_nonce,
        may_start_turn,
        true,
    )
    .await
    .map_err(reaction_error)?;
    // Hand the screen back after the commit (TS
    // `takeoverReleaser`): a refusal the caller may not give
    // is silent; a storage failure surfaces and no wake follows.
    for run in &outcome.runs {
        if run.status != "waiting_takeover" {
            continue;
        }
        let run_bot = match &target.bot_id {
            Some(bot) => Some(bot.clone()),
            None => sqlx::query_scalar(
                r#"SELECT "botId" FROM runs WHERE id = $1 AND "spaceId" = $2"#,
            )
            .bind(&run.id)
            .bind(actor.space_id.as_str())
            .fetch_optional(&state.pool)
            .await
            .map_err(db_error)?,
        };
        if let Some(bot) = run_bot {
            answer_takeover_done(
                &state.pool,
                state.ring.as_ref(),
                actor.space_id.as_str(),
                &bot,
                &run.id,
            )
            .await
            .map_err(reaction_error)?;
        }
    }
    for run in &outcome.runs {
        if run.status == "queued" || run.status == "waiting_takeover" {
            rakazo_db::chat_blocks::wake_run(&state.pool, &run.id).await;
        }
    }
    if let Some(seq) = outcome.event_seq {
        rakazo_db::chat_blocks::notify_thread(&state.pool, &target.thread_id, seq).await;
    }
    Ok(json!({
        "ok": true,
        "runIds": outcome.runs.iter().map(|run| run.id.clone()).collect::<Vec<_>>(),
    }))
}

async fn react_h(
    State(state): State<ReactionsPgState>,
    actor: Option<Extension<ActorContext>>,
    body: Bytes,
) -> Response {
    run_pg(&actor, &body, |actor, input| async move {
        let parsed: ReactInput = parse(&input, "threads.react")?;
        react_with(&state, &actor, &parsed).await
    })
    .await
}

async fn skip_image_h(
    State(state): State<ReactionsPgState>,
    actor: Option<Extension<ActorContext>>,
    body: Bytes,
) -> Response {
    run_pg(&actor, &body, |actor, input| async move {
        let parsed: SkipImageInput = parse(&input, "threads.skipImage")?;
        let target = resolve_target(&state.pool, &actor, &parsed.target).await?;
        let seq = skip_image(
            &state.pool,
            state.ring.as_ref(),
            actor.space_id.as_str(),
            actor.user_id.as_str(),
            &target,
            &parsed.message_id,
            &parsed.artifact_id,
        )
        .await
        .map_err(reaction_error)?;
        if let Some(seq) = seq {
            rakazo_db::chat_blocks::notify_thread(&state.pool, &target.thread_id, seq).await;
        }
        Ok(json!({ "ok": true }))
    })
    .await
}

/// TS `assertShownThread`: the chat shown is the chat resolved.
fn chat_moved() -> RpcError {
    RpcError {
        code: "CHAT_MOVED",
        message: "This chat moved. Refresh and try again.".to_string(),
        status: 409,
    }
}

/// The PG store's send failures as this mount answers them.
fn send_error(error: PgStoreError) -> RpcError {
    match error {
        PgStoreError::NotFound => not_found(),
        PgStoreError::ChatMoved => chat_moved(),
        PgStoreError::Forbidden(message) => RpcError {
            code: "FORBIDDEN",
            message: message.to_string(),
            status: 403,
        },
        PgStoreError::BadRequest(message) => bad_request(message),
        PgStoreError::Conflict(message) => RpcError {
            code: "CONFLICT",
            message,
            status: 409,
        },
        PgStoreError::Db(message) => {
            tracing::error!(error = %message, "follow-up send failed");
            RpcError {
                code: "INTERNAL",
                message: "Internal server error".to_string(),
                status: 500,
            }
        }
    }
}

async fn follow_up_with(
    state: &ReactionsPgState,
    actor: &Actor,
    input: &FollowUpInput,
) -> Result<Value, RpcError> {
    // The contract's bounds: text at least one char, nonce 1..=200.
    if input.text.is_empty()
        || input
            .client_nonce
            .as_ref()
            .is_some_and(|nonce| nonce.is_empty() || nonce.chars().count() > 200)
    {
        return Err(bad_request("threads.followUp input is invalid"));
    }
    let (bot_id, group_id) = target_ids(&input.target)?;
    let chat = resolve_chat(
        &state.pool,
        actor,
        bot_id.as_deref(),
        group_id.as_deref(),
        None,
        false,
    )
    .await
    .map_err(db_error)?
    .ok_or_else(not_found)?;
    if let Some(expected) = &input.expected_thread_id
        && expected != &chat.thread_id
    {
        return Err(chat_moved());
    }
    if let Some(bot) = &bot_id {
        // TS `assertTeachingSendAllowed`, then the normal send
        // with trigger `follow_up`.
        if teaching_holds_chat(&state.pool, actor, bot).await? {
            return Err(RpcError {
                code: "CONFLICT",
                message: "Stop teaching first".to_string(),
                status: 409,
            });
        }
        let send_input: rakazo_contracts::threads::ThreadSendInput =
            serde_json::from_value(json!({
                "botId": bot,
                "text": input.text,
                "clientNonce": input.client_nonce,
            }))
            .map_err(|error| bad_request(format!("threads.followUp input is invalid: {error}")))?;
        let receipt = state
            .store
            .send_follow_up_message(actor, &send_input)
            .await
            .map_err(send_error)?;
        if !receipt.task_id.is_empty() && !receipt.run_id.is_empty() {
            rakazo_db::chat_blocks::wake_run(&state.pool, &receipt.run_id).await;
        }
        return Ok(json!({ "ok": true }));
    }
    let group = group_id.ok_or_else(not_found)?;
    let outcome = follow_up_group(
        &state.pool,
        state.ring.as_ref(),
        actor.space_id.as_str(),
        actor.user_id.as_str(),
        &group,
        &chat.thread_id,
        &input.text,
        input.client_nonce.as_deref(),
    )
    .await
    .map_err(reaction_error)?;
    if let Some(outcome) = outcome {
        rakazo_db::chat_blocks::notify_thread(&state.pool, &chat.thread_id, outcome.event_seq)
            .await;
        if let Some(run_id) = &outcome.new_run_id {
            rakazo_db::chat_blocks::wake_run(&state.pool, run_id).await;
        }
    }
    Ok(json!({ "ok": true }))
}

async fn follow_up_h(
    State(state): State<ReactionsPgState>,
    actor: Option<Extension<ActorContext>>,
    body: Bytes,
) -> Response {
    run_pg(&actor, &body, |actor, input| async move {
        let parsed: FollowUpInput = parse(&input, "threads.followUp")?;
        follow_up_with(&state, &actor, &parsed).await
    })
    .await
}

