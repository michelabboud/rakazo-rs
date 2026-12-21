//! threads/answer over Postgres (TOOL-11 step 5):
//! target resolution through the shipped conversation
//! scope, then the db answer commit (`answer_run_input`
//! with the approval branch, TOOL-5; secret branch lands
//! with CON), thread notify and run wake after commit,
//! and the `approval.decided` audit after an approval
//! answer. TS sources:
//! `apps/api/src/routes/threads.ts` (`answerCard`),
//! `packages/db/src/threads/thread-ask.ts`.

use std::sync::Arc;

use axum::Router;
use axum::body::Bytes;
use axum::extract::{Extension, State};
use axum::middleware;
use axum::response::Response;
use axum::routing::post;
use serde_json::{Value, json};
use sqlx::PgPool;

use rakazo_auth::content_rows::ContentKeyRing;
use rakazo_contracts::ids::Actor;
use rakazo_contracts::threads::ThreadTarget;
use rakazo_contracts::threads_rpc::{
    CARD_ANSWER_FIELDS_MAX, CardAnswer, ThreadAnswerInput, card_answer_answers_or_dismisses,
    card_answer_saves_login,
};
use rakazo_db::approval_settings::ApprovalSettingsError;
use rakazo_db::run_input::RunInputError;
use rakazo_db::run_input::answer::{AnswerInput, answer_run_input};
use rakazo_db::run_input::approval_answers::ApprovalAnswers;
use rakazo_db::security_events::{Caller, SecurityEvent};

use crate::auth_guard::{ActorContext, SignedInGuard, signed_in_guard};
use crate::conversation_scope::resolve_chat;
use crate::rpc::RpcError;
use crate::rpc_orgs::bad_request;
use crate::rpc_orgs_pg::run_pg;

/// One PG thread-answer mount: the pool and the content
/// ring for sealed event payloads.
#[derive(Clone)]
pub struct ThreadAnswersPgState {
    pub pool: PgPool,
    pub ring: Option<Arc<ContentKeyRing>>,
}

/// The unguarded mount (the app's own guard layer applies).
pub fn router(pool: PgPool, ring: Option<Arc<ContentKeyRing>>) -> Router {
    build_router(ThreadAnswersPgState { pool, ring }, None)
}

/// The mount with the signed-in guard, for tests.
pub fn router_with_guard(state: ThreadAnswersPgState, guard: SignedInGuard) -> Router {
    build_router(state, Some(guard))
}

fn build_router(state: ThreadAnswersPgState, guard: Option<SignedInGuard>) -> Router {
    let router = Router::new()
        .route("/rpc/threads/answer", post(answer_h))
        .with_state(state);
    match guard {
        Some(guard) => router.layer(middleware::from_fn_with_state(guard, signed_in_guard)),
        None => router,
    }
}

/// The app mount: Postgres serves the procedure here
/// (the memory router excludes it there); memory mode
/// mounts nothing.
pub fn mount(pool: Option<PgPool>, ring: Option<Arc<ContentKeyRing>>) -> Router {
    match pool {
        Some(pool) => router(pool, ring),
        None => Router::new(),
    }
}

fn db_error(error: sqlx::Error) -> RpcError {
    tracing::error!(error = %error, "thread answer failed");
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

fn conflict() -> RpcError {
    RpcError {
        code: "CONFLICT",
        message: "This prompt is no longer awaiting an answer".to_string(),
        status: 409,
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

fn len_ok(value: &str, min: usize, max: usize) -> bool {
    let len = value.chars().count();
    (min..=max).contains(&len)
}

/// The `CardAnswer` checks the memory handler runs
/// (contracts `Validate` derives, mirrored in
/// `rpc_threads2.rs`).
fn validate_card_answer(answer: &CardAnswer) -> Result<(), RpcError> {
    let bad = |problem: &str| bad_request(format!("threads.answer input is invalid: {problem}"));
    if let Some(nonce) = &answer.client_nonce
        && !len_ok(nonce, 1, 200)
    {
        return Err(bad("clientNonce length"));
    }
    if let Some(fields) = &answer.fields
        && (fields.is_empty() || fields.len() > CARD_ANSWER_FIELDS_MAX)
    {
        return Err(bad("fields length"));
    }
    if let Some(username) = &answer.username
        && !len_ok(username, 1, 512)
    {
        return Err(bad("username length"));
    }
    if answer.remember == Some(true) || answer.dismiss == Some(false) {
        return Err(bad("remember/dismiss literal"));
    }
    if !card_answer_saves_login(answer) {
        return Err(bad("Only a website login can be used without saving it"));
    }
    if !card_answer_answers_or_dismisses(answer) {
        return Err(bad("Send either an answer or a dismissal"));
    }
    Ok(())
}

async fn answer_with(
    state: &ThreadAnswersPgState,
    actor: &Actor,
    input: &ThreadAnswerInput,
) -> Result<Value, RpcError> {
    validate_card_answer(&input.answer)?;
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
        return Err(RpcError {
            code: "CHAT_MOVED",
            message: "This chat moved. Refresh and try again.".to_string(),
            status: 409,
        });
    }
    answer_card(state, actor, &chat.thread_id, &input.answer).await
}

/// The card answer commit at a known thread (TS `answerCard`);
/// the caller has already validated the card.
pub(crate) async fn answer_card(
    state: &ThreadAnswersPgState,
    actor: &Actor,
    thread_id: &str,
    card: &CardAnswer,
) -> Result<Value, RpcError> {
    let approval_branch = ApprovalAnswers;
    let approval_branches: [&dyn rakazo_db::run_input::answer::CardBranch; 1] = [&approval_branch];
    let answered = answer_run_input(
        &state.pool,
        state.ring.as_ref(),
        &approval_branches,
        &AnswerInput {
            answer_message_id: None,
            space_id: actor.space_id.as_str(),
            thread_id,
            run_id: &card.run_id,
            message_id: &card.message_id,
            answered_by: actor.user_id.as_str().to_owned(),
            answer: card.answer.clone(),
            client_nonce: card.client_nonce.as_deref(),
            login_fields: card.fields.clone(),
            username: card.username.clone(),
            remember: card.remember,
            dismiss: card.dismiss.unwrap_or(false),
            expired: false,
        },
    )
    .await
    .map_err(|error| match error {
        RunInputError::AnswerTooLong => RpcError::bad_request(error.to_string()),
        RunInputError::Conflict(message) => RpcError {
            code: "CONFLICT",
            message,
            status: 409,
        },
        RunInputError::ApprovalSettings(ApprovalSettingsError::Changed) => RpcError {
            code: "CONFLICT",
            message: "Approval rules changed. Try again.".to_string(),
            status: 409,
        },
        RunInputError::ApprovalSettings(ApprovalSettingsError::AsksEveryTime) => {
            RpcError::bad_request("This tool requires approval each time".to_string())
        }
        RunInputError::ApprovalSettings(ApprovalSettingsError::AsksAboutEverySite) => RpcError {
            code: "CONFLICT",
            message: "Approval settings ask about every site".to_string(),
            status: 409,
        },
        RunInputError::ApprovalSettings(ApprovalSettingsError::Storage(
            rakazo_db::error::DbError::Sqlx(sql_error),
        )) => db_error(sql_error),
        RunInputError::ApprovalSettings(ApprovalSettingsError::Storage(other)) => {
            tracing::error!(error = %other, "thread answer failed");
            RpcError {
                code: "INTERNAL",
                message: "Internal server error".to_string(),
                status: 500,
            }
        }
        RunInputError::ApprovalSettings(ApprovalSettingsError::NotMember) => RpcError {
            code: "UNAUTHORIZED",
            message: "Space membership not found".to_string(),
            status: 401,
        },
        RunInputError::Storage(sql_error) => db_error(sql_error),
        other => {
            tracing::error!(error = %other, "thread answer failed");
            RpcError {
                code: "INTERNAL",
                message: "Internal server error".to_string(),
                status: 500,
            }
        }
    })?;
    let Some(answered) = answered else {
        return Err(conflict());
    };
    if let Some(audit) = &answered.audit {
        let mut metadata = serde_json::Map::new();
        metadata.insert("decision".to_owned(), Value::String(audit.decision.clone()));
        metadata.insert(
            "effectKind".to_owned(),
            Value::String(audit.effect_kind.clone()),
        );
        metadata.insert(
            "effectId".to_owned(),
            Value::String(audit.effect_id.clone()),
        );
        metadata.insert("runId".to_owned(), Value::String(answered.run_id.clone()));
        let caller = Caller {
            ip: None,
            user_agent: None,
        };
        let event = SecurityEvent::new("approval.decided", &caller, &metadata)
            .with_user_space(Some(actor.user_id.as_str()), Some(actor.space_id.as_str()));
        rakazo_db::security_events::record(&state.pool, &event).await;
    }
    rakazo_db::chat_blocks::notify_thread(&state.pool, &answered.thread_id, answered.seq).await;
    rakazo_db::chat_blocks::wake_run(&state.pool, &answered.run_id).await;
    Ok(json!({ "ok": true }))
}

async fn answer_h(
    State(state): State<ThreadAnswersPgState>,
    actor: Option<Extension<ActorContext>>,
    body: Bytes,
) -> Response {
    run_pg(&actor, &body, |actor, input| async move {
        let parsed: ThreadAnswerInput = parse(&input, "threads.answer")?;
        answer_with(&state, &actor, &parsed).await
    })
    .await
}
