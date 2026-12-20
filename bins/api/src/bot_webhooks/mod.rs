//! The bot webhook receivers (MEM-21): `POST
//! /webhooks/bots/:botId` and `POST /webhooks/github/:botId`,
//! unauthenticated by design — the sender proof is the auth.
//! TS `apps/api/src/webhooks/webhook.ts` over
//! `webhook-inbound.ts`; delivery itself is MSG-12's
//! `inbound_routines::deliver` in the db crate.
//!
//! Every refusal before a proof passes answers the same 401
//! body, so the routes never say whether a bot, a secret, or
//! a signature exists. Bodies are counted while read (64 KiB)
//! before any of that work starts.

pub mod github;
pub mod payload;
pub mod signature;
pub mod target;

use std::sync::Arc;

use axum::body::Bytes;
use axum::extract::{Path, Request, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use axum::{Json, Router};
use chrono::Utc;
use serde_json::{Value, json};
use sqlx::PgPool;

use rakazo_auth::content_rows::ContentKeyRing;
use rakazo_contracts::routines::{RoutineEventFilter, RoutineEventFilters};
use rakazo_core::routine_events::{
    INBOUND_ROUTINE_MAX, whole_fields,
};
use rakazo_db::inbound_routines::{
    DeliverError, DeliverInput, DeliverOutcome, DeliverRoutine, deliver,
    inbound_delivery_client_nonce,
};

use crate::http_body::read_bounded;
use target::{
    SecretCache, TargetError, WebhookCandidate, WebhookKind, WebhookTarget, linked_chat_thread,
    load_candidates, load_target, space_paused,
};

/// The most body a receiver reads (TS `WEBHOOK_MAX_BODY`).
const WEBHOOK_MAX_BODY: usize = 64 * 1024;

/// Receiver state: the pool, the content ring for sealing,
/// and the opened-secret cache.
#[derive(Clone)]
pub struct BotWebhooksState {
    pub pool: PgPool,
    pub ring: Option<Arc<ContentKeyRing>>,
    pub cache: Arc<SecretCache>,
}

fn state_for(pool: PgPool, ring: Option<Arc<ContentKeyRing>>) -> BotWebhooksState {
    BotWebhooksState {
        pool,
        ring,
        cache: Arc::new(SecretCache::default()),
    }
}

/// The receivers over real tables; memory mode mounts nothing.
pub fn router(pool: Option<PgPool>, ring: Option<Arc<ContentKeyRing>>) -> Router {
    match pool {
        Some(pool) => router_with_state(state_for(pool, ring)),
        None => Router::new(),
    }
}

/// The receivers with an explicit state (tests).
pub fn router_with_state(state: BotWebhooksState) -> Router {
    Router::new()
        .route("/webhooks/bots/{botId}", post(webhook_h))
        .route("/webhooks/github/{botId}", post(github_h))
        .with_state(state)
}

fn json_response(status: StatusCode, body: Value) -> Response {
    (status, Json(body)).into_response()
}

fn unauthorized() -> Response {
    json_response(StatusCode::UNAUTHORIZED, json!({ "error": "Unauthorized" }))
}

fn ignored() -> Response {
    json_response(StatusCode::OK, json!({ "ok": true, "ignored": true }))
}

fn internal(error: &str) -> Response {
    tracing::error!(error, "bot webhook failed");
    json_response(
        StatusCode::INTERNAL_SERVER_ERROR,
        json!({ "error": "Internal server error" }),
    )
}

/// Request header text, when present and valid UTF-8.
fn header<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers.get(name).and_then(|value| value.to_str().ok())
}

/// The conditions the candidates carry, newest first (TS
/// `storedRoutinesStartedBy` over `readJsonColumn`): a routine
/// whose stored condition cannot be read is skipped whole and
/// said so once.
fn started_routines<'a>(
    candidates: &'a [WebhookCandidate],
    kind: WebhookKind,
    event_text: &str,
    field: &dyn Fn(&str) -> Option<Value>,
) -> Vec<DeliverRoutine> {
    use std::collections::HashSet;
    use std::sync::{Mutex, OnceLock};
    static REPORTED: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();
    let trigger = kind.trigger_key();
    let mut items: Vec<(&WebhookCandidate, Option<RoutineEventFilter>)> = Vec::new();
    for candidate in candidates {
        match serde_json::from_value::<RoutineEventFilters>(candidate.event_filters.clone()) {
            Ok(filters) => items.push((candidate, filters.get(trigger).cloned())),
            Err(_) => {
                let reported = REPORTED.get_or_init(|| Mutex::new(HashSet::new()));
                let mut seen = reported.lock().expect("reported lock");
                if seen.insert(candidate.id.clone()) {
                    tracing::warn!(
                        routine_id = %candidate.id,
                        "stored routine condition was unreadable; the routine was skipped"
                    );
                }
            }
        }
    }
    let paired: Vec<(&WebhookCandidate, Option<RoutineEventFilter>)> = items;
    let mut reader = rakazo_core::routine_events::EventReader::new(event_text, field);
    let whole = whole_fields(trigger);
    let mut started = Vec::new();
    for (candidate, filter) in &paired {
        if reader.passes(filter.as_ref(), whole) {
            started.push(DeliverRoutine {
                member_user_id: candidate.member_user_id.clone(),
                name: candidate.name.clone(),
                prompt: candidate.prompt.clone(),
                model_provider: candidate.model_provider.clone(),
                model_id: candidate.model_id.clone(),
                thinking_level: candidate.thinking_level.clone(),
            });
        }
        if started.len() >= INBOUND_ROUTINE_MAX {
            break;
        }
    }
    started
}

/// Whether this delivery already landed in another of the
/// bot creator's chats (TS `landedInOtherChat`): the same
/// nonce in a different thread of the same bot.
async fn landed_in_other_chat(
    pool: &PgPool,
    target: &WebhookTarget,
    client_nonce: &str,
) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar::<_, bool>(
        r#"SELECT EXISTS (
             SELECT 1 FROM messages m
             JOIN threads t ON t.id = m."threadId"
             WHERE m."threadId" <> $1 AND m."clientNonce" = $2
               AND (t."botId" = $3 OR (t."memberBotId" = $3 AND t."memberUserId" = $4)))"#,
    )
    .bind(&target.thread_id)
    .bind(client_nonce)
    .bind(&target.bot_id)
    .bind(&target.user_id)
    .fetch_one(pool)
    .await
}

enum DeliverAttempt {
    Done(DeliverOutcome),
    Ignored,
    Moved,
    SpaceDeleting,
    Failed(String),
}

/// One delivery attempt against one chat (TS `send`).
#[allow(clippy::too_many_arguments)]
async fn attempt_deliver(
    state: &BotWebhooksState,
    target: &WebhookTarget,
    thread_id: &str,
    member_user_id: Option<&str>,
    source: &'static str,
    prompt: &str,
    routines: Vec<DeliverRoutine>,
    idempotency_key: Option<&str>,
) -> DeliverAttempt {
    match deliver(
        &state.pool,
        state.ring.as_ref(),
        DeliverInput {
            space_id: &target.space_id,
            bot_id: &target.bot_id,
            thread_id,
            user_id: &target.user_id,
            member_user_id,
            prompt,
            source,
            routines,
            idempotency_key,
            attachment_blocks: Vec::new(),
            allow_parallel_run: false,
            owner_chat: true,
            team_chat_claim: None,
        },
    )
    .await
    {
        Ok(Some(outcome)) => DeliverAttempt::Done(outcome),
        Ok(None) => DeliverAttempt::Ignored,
        Err(DeliverError::ChatMoved) => DeliverAttempt::Moved,
        Err(DeliverError::SpaceDeleting) => DeliverAttempt::SpaceDeleting,
        Err(DeliverError::ClaimLost) => DeliverAttempt::Ignored,
        Err(DeliverError::Db(error)) => DeliverAttempt::Failed(error.to_string()),
    }
}

/// Wake and notify one committed delivery (TS `wakeRun` plus
/// the send's realtime fan-out, after the commit).
async fn after_deliver(state: &BotWebhooksState, thread_id: &str, outcome: &DeliverOutcome) {
    if let Some(run_id) = &outcome.run_id {
        rakazo_db::chat_blocks::wake_run(&state.pool, run_id).await;
    }
    if let Some(seq) = outcome.event_seq {
        rakazo_db::chat_blocks::notify_thread(&state.pool, thread_id, seq).await;
    }
}

fn delivered_response(outcome: &DeliverOutcome) -> Response {
    json_response(
        StatusCode::OK,
        json!({
            "ok": true,
            "messageId": outcome.message_id,
            "runId": outcome.run_id,
            "seq": outcome.seq,
        }),
    )
}

/// The shared receive flow (TS `receiveBotWebhook` /
/// `receiveGithubWebhook`).
async fn handle(
    state: &BotWebhooksState,
    kind: WebhookKind,
    bot_id: &str,
    headers: &HeaderMap,
    raw: &Bytes,
) -> Response {
    let target = match load_target(&state.pool, &state.cache, kind, bot_id).await {
        Ok(Some(target)) => target,
        Ok(None) => return unauthorized(),
        Err(TargetError::Unavailable) => {
            return json_response(
                StatusCode::SERVICE_UNAVAILABLE,
                json!({ "error": "Service unavailable" }),
            );
        }
        Err(TargetError::Db(error)) => return internal(&error.to_string()),
    };
    // The signed header set (TS route): `webhook-*` when a
    // `webhook-signature` header is present, else `svix-*`.
    let signed_headers: (&'static str, &'static str, &'static str) =
        if headers.contains_key("webhook-signature") {
            ("webhook-id", "webhook-timestamp", "webhook-signature")
        } else {
            ("svix-id", "svix-timestamp", "svix-signature")
        };
    let signed = match kind {
        WebhookKind::Webhook => {
            if signature::has_valid_bearer_token(
                header(headers, "authorization"),
                &target.secret,
            ) {
                false
            } else if signature::has_valid_webhook_signature(
                header(headers, signed_headers.0),
                header(headers, signed_headers.1),
                header(headers, signed_headers.2),
                &target.secret,
                raw,
                Utc::now().timestamp(),
            ) {
                true
            } else {
                return unauthorized();
            }
        }
        WebhookKind::Github => {
            if !github::has_valid_github_signature(
                header(headers, "x-hub-signature-256"),
                &target.secret,
                raw,
            ) {
                return unauthorized();
            }
            true
        }
    };
    match space_paused(&state.pool, &target.space_id).await {
        Ok(true) => return ignored(),
        Ok(false) => {}
        Err(error) => return internal(&error.to_string()),
    }
    let candidates = match load_candidates(&state.pool, kind, &target).await {
        Ok(candidates) => candidates,
        Err(error) => return internal(&error.to_string()),
    };
    let body_text = String::from_utf8_lossy(raw).into_owned();
    let content_type = header(headers, "content-type");
    // GitHub's form posts carry the JSON in the `payload`
    // field; the extracted text is what gets read (TS route).
    let github_body: Option<String> = match kind {
        WebhookKind::Github => {
            Some(if payload::media_type(content_type).as_deref()
                == Some("application/x-www-form-urlencoded")
            {
                payload::parse_form_body(&body_text)
                    .get_all("payload")
                    .into_iter()
                    .next()
                    .unwrap_or_default()
            } else {
                body_text.clone()
            })
        }
        WebhookKind::Webhook => None,
    };
    let read_text: &str = github_body.as_deref().unwrap_or(&body_text);
    let parsed = payload::parse_webhook_payload(read_text, content_type);
    let form = match kind {
        WebhookKind::Webhook => payload::form_body(&body_text, content_type),
        WebhookKind::Github => None,
    };
    let github_event: Option<String> = match kind {
        WebhookKind::Github => Some(github::github_event_name(header(headers, "x-github-event"))),
        WebhookKind::Webhook => None,
    };
    type FieldFn<'a> = Box<dyn Fn(&str) -> Option<Value> + Send + 'a>;
    let (match_text, prompt, field_fn): (String, String, FieldFn<'_>) = match kind {
        WebhookKind::Webhook => (
            payload::webhook_match_text(&body_text, &parsed, form.as_ref()),
            payload::format_webhook_prompt(&parsed),
            Box::new(payload::webhook_routine_event(form.as_ref(), &parsed)),
        ),
        WebhookKind::Github => {
            let event_name = github_event.as_deref().unwrap_or_default();
            (
                payload::webhook_match_text(read_text, &parsed, None),
                github::format_github_event_prompt(event_name, &parsed),
                Box::new(github::github_routine_event(&parsed)),
            )
        }
    };
    let routines = started_routines(&candidates, kind, &match_text, &field_fn);
    if routines.is_empty() {
        return ignored();
    }
    // The idempotency key (TS routes): a signed delivery keys
    // on the id its signature covers; GitHub keys on the whole
    // body; everyday calls key on headers, then a payload id
    // over the raw bytes.
    let trimmed_header = |name: &str| -> Option<String> {
        header(headers, name)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_owned)
    };
    let payload_id_key: Option<String> =
        match (parsed.get("id"), parsed.get("event_id")) {
            (Some(Value::String(_)), _) | (_, Some(Value::String(_))) => Some(body_text.clone()),
            _ => None,
        };
    let idempotency_owned: Option<String> = match kind {
        WebhookKind::Github => Some(body_text.clone()),
        WebhookKind::Webhook => {
            let signed_id = if signed {
                header(headers, signed_headers.0).map(str::to_owned)
            } else {
                None
            };
            signed_id
                .or_else(|| trimmed_header("idempotency-key"))
                .or_else(|| trimmed_header("x-idempotency-key"))
                .or_else(|| trimmed_header("webhook-id"))
                .or_else(|| trimmed_header("svix-id"))
                .or(payload_id_key)
        }
    };
    let idempotency_key = idempotency_owned.as_deref();
    if let Some(key) = idempotency_key {
        let nonce = inbound_delivery_client_nonce(kind.source(), &target.bot_id, key);
        match landed_in_other_chat(&state.pool, &target, &nonce).await {
            Ok(true) => return ignored(),
            Ok(false) => {}
            Err(error) => return internal(&error.to_string()),
        }
    }
    let attempt = attempt_deliver(
        state,
        &target,
        &target.thread_id,
        target.member_user_id.as_deref(),
        kind.source(),
        &prompt,
        routines.clone(),
        idempotency_key,
    )
    .await;
    match attempt {
        DeliverAttempt::Done(outcome) => {
            after_deliver(state, &target.thread_id, &outcome).await;
            delivered_response(&outcome)
        }
        DeliverAttempt::Ignored => ignored(),
        DeliverAttempt::SpaceDeleting => json_response(
            StatusCode::CONFLICT,
            json!({ "error": "Space deletion in progress" }),
        ),
        DeliverAttempt::Failed(error) => internal(&error),
        DeliverAttempt::Moved => {
            // The chat moved: deliver once more to the owner's
            // current chat (no attachments ride these routes).
            let other = match linked_chat_thread(&state.pool, &target.bot_id).await {
                Ok(other) => other,
                Err(TargetError::Db(error)) => return internal(&error.to_string()),
                Err(TargetError::Unavailable) => {
                    return internal("owner chat lookup unavailable");
                }
            };
            let Some((other_thread, other_member)) = other else {
                return internal("owner chat is gone");
            };
            if other_thread == target.thread_id {
                return internal("delivery chat moved onto itself");
            }
            let retry = attempt_deliver(
                state,
                &target,
                &other_thread,
                other_member.as_deref(),
                kind.source(),
                &prompt,
                routines,
                idempotency_key,
            )
            .await;
            match retry {
                DeliverAttempt::Done(outcome) => {
                    after_deliver(state, &other_thread, &outcome).await;
                    delivered_response(&outcome)
                }
                DeliverAttempt::Ignored => ignored(),
                DeliverAttempt::SpaceDeleting => json_response(
                    StatusCode::CONFLICT,
                    json!({ "error": "Space deletion in progress" }),
                ),
                DeliverAttempt::Moved => internal("delivery chat moved again"),
                DeliverAttempt::Failed(error) => internal(&error),
            }
        }
    }
}

async fn receive(
    state: &BotWebhooksState,
    kind: WebhookKind,
    bot_id: String,
    headers: HeaderMap,
    request: Request,
) -> Response {
    let raw = match read_bounded(request.into_body(), WEBHOOK_MAX_BODY).await {
        Some(raw) => raw,
        None => {
            return json_response(
                StatusCode::PAYLOAD_TOO_LARGE,
                json!({ "error": "Webhook body too large" }),
            );
        }
    };
    handle(state, kind, &bot_id, &headers, &raw).await
}

async fn webhook_h(
    State(state): State<BotWebhooksState>,
    Path(bot_id): Path<String>,
    headers: HeaderMap,
    request: Request,
) -> Response {
    receive(&state, WebhookKind::Webhook, bot_id, headers, request).await
}

async fn github_h(
    State(state): State<BotWebhooksState>,
    Path(bot_id): Path<String>,
    headers: HeaderMap,
    request: Request,
) -> Response {
    receive(&state, WebhookKind::Github, bot_id, headers, request).await
}
