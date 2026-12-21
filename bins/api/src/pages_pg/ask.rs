//! A page asks its bot (PAG-10): the question is sent into
//! the page's chat as its owner — naming the page, under
//! the `page-ask:<nonce>` key — and the answer is followed
//! on the conversation's events until the task settles.
//! TS `apps/api/src/content/page-ask.ts`, served both as
//! the `pages.ask` RPC stream and the app route's NDJSON.

use std::collections::VecDeque;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use axum::body::Bytes;
use axum::extract::{Extension, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Json, Response};
use futures_util::StreamExt;
use rakazo_contracts::account::{AI_CONSENT_REQUIRED, AiConsentQuery, AiDataUse};
use rakazo_contracts::artifacts::{PAGE_ASK_MAX_LENGTH, PageAskEvent, PageAskRpcInput};
use rakazo_contracts::ids::Actor;
use rakazo_contracts::threads::{
    StructuredMentionTarget, ThreadSendInput, ThreadSendMention, ThreadTarget,
};
use rakazo_contracts::threads_events::{ProductEvent, ProductEventType};
use rakazo_db::pages::require_page;
use rakazo_db::public_tasks::read_owned_task;
use serde_json::json;
use sqlx::Row;
use tokio::sync::mpsc;

use super::PagesPgState;
use super::app_routes::AppError;
use crate::ai_recipients;
use crate::auth_guard::ActorContext;
use crate::public_api::{PublicTask, task_answer, task_settled};
use crate::rpc::RpcError;
use crate::rpc_orgs::{envelope_input, require_actor};
use crate::store_pg::PgStoreError;
use crate::threads_stream::{EventBatch, SubscribeFeed};

/// Re-checks the caller while a stream waits (TS
/// `stillAuthorized`): the session for the RPC form, the
/// app token for the app route.
pub(crate) type Authorized =
    Arc<dyn Fn() -> Pin<Box<dyn Future<Output = bool> + Send>> + Send + Sync>;

pub(crate) fn authorized_from<F, Fut>(work: F) -> Authorized
where
    F: Fn() -> Fut + Send + Sync + 'static,
    Fut: Future<Output = bool> + Send + 'static,
{
    Arc::new(move || Box::pin(work()))
}

/// Why an ask stopped before its first event, in both
/// wire shapes (TS the thrown errors of `askFromPage`).
pub(crate) enum AskRefusal {
    /// Another owner's page reads as gone.
    Isolation,
    /// No chat, or the current version lacks `ask`.
    NotAllowed,
    /// A model or memory recipient is not allowed.
    Consent,
    /// The page's private chat moved.
    ChatMoved,
    /// A send refusal with its own status and code.
    Denied {
        status: u16,
        message: String,
        code: &'static str,
    },
    Storage,
}

impl AskRefusal {
    pub(crate) fn into_rpc(self) -> RpcError {
        match self {
            AskRefusal::Isolation => super::isolation_not_found(),
            AskRefusal::NotAllowed => RpcError {
                code: "PAGE_ASK_NOT_ALLOWED",
                message: "This page can't ask its bot.".to_string(),
                status: 403,
            },
            AskRefusal::Consent => RpcError {
                code: "AI_CONSENT_REQUIRED",
                message: AI_CONSENT_REQUIRED.to_string(),
                status: 403,
            },
            AskRefusal::ChatMoved => RpcError {
                code: "CHAT_MOVED",
                message: "This chat changed. Open it again to send.".to_string(),
                status: 409,
            },
            AskRefusal::Denied {
                status,
                message,
                code,
            } => RpcError {
                code,
                message,
                status,
            },
            AskRefusal::Storage => super::storage_error(),
        }
    }

    pub(crate) fn into_app(self) -> AppError {
        match self {
            AskRefusal::Isolation => AppError::NotFound,
            AskRefusal::NotAllowed => AppError::Client {
                status: 403,
                error: "This page can't ask its bot.".to_string(),
                code: "PAGE_ASK_NOT_ALLOWED".to_string(),
            },
            AskRefusal::Consent => AppError::Client {
                status: 403,
                error: AI_CONSENT_REQUIRED.to_string(),
                code: "AI_CONSENT_REQUIRED".to_string(),
            },
            AskRefusal::ChatMoved => AppError::Client {
                status: 409,
                error: "This chat changed. Open it again to send.".to_string(),
                code: "CHAT_MOVED".to_string(),
            },
            AskRefusal::Denied {
                status,
                message,
                code,
            } => AppError::Client {
                status,
                error: message,
                code: code.to_string(),
            },
            AskRefusal::Storage => AppError::Internal,
        }
    }
}

/// The events after which a task may read differently
/// (TS `TASK_EVENTS`).
fn task_event(kind: &ProductEventType) -> bool {
    matches!(
        kind,
        ProductEventType::ThreadMessageCreated
            | ProductEventType::ThreadMessageUpdated
            | ProductEventType::ThreadAsk
            | ProductEventType::ThreadChoice
            | ProductEventType::RunStarted
            | ProductEventType::RunWaitingInput
            | ProductEventType::ComputerTakeoverRequested
            | ProductEventType::RunCompleted
            | ProductEventType::RunFailed
            | ProductEventType::RunCancelled
    )
}

/// Truncate to at most `max_units` UTF-16 units, at a
/// character boundary (TS `text.slice(0, 20_000)`).
fn utf16_truncate(text: &str, max_units: usize) -> String {
    let mut units = 0usize;
    let mut end = text.len();
    for (index, ch) in text.char_indices() {
        units += ch.len_utf16();
        if units > max_units {
            end = index;
            break;
        }
    }
    text[..end].to_string()
}

/// The last event of an ask (TS `pageAskOutcome`): the
/// answer, or why there is none.
pub(crate) fn outcome(task: Option<&PublicTask>, earlier_output: &str) -> PageAskEvent {
    let Some(task) = task else {
        return PageAskEvent::Failed {
            message: "The bot is still working. Its answer will be in the chat.".to_string(),
        };
    };
    if !task_settled(task.status) {
        return PageAskEvent::Failed {
            message: "The bot is still working. Its answer will be in the chat.".to_string(),
        };
    }
    if matches!(
        task.status,
        crate::public_api::TaskStatus::Failed | crate::public_api::TaskStatus::Cancelled
    ) {
        return PageAskEvent::Failed {
            message: "The bot couldn't answer.".to_string(),
        };
    }
    let text = task_answer(task, earlier_output).trim().to_string();
    if text.is_empty() {
        PageAskEvent::Failed {
            message: "The bot didn't reply.".to_string(),
        }
    } else {
        PageAskEvent::Answer {
            text: utf16_truncate(&text, 20_000),
        }
    }
}

/// The card link naming the page, title escaped (TS
/// `pageLink` with the `page:` href).
fn page_question_text(title: &str, page_id: &str, text: &str) -> String {
    let mut escaped = String::with_capacity(title.len());
    for ch in title.chars() {
        if matches!(ch, '\\' | '[' | ']') {
            escaped.push('\\');
        }
        escaped.push(ch);
    }
    format!("[{escaped}](page:{page_id})\n{text}")
}

/// Whether any recipient still needs consent (TS the
/// `consent.recipients.some(!allowed)` gate, A4).
fn consent_refused(recipients: &[rakazo_contracts::account::AiRecipient]) -> bool {
    recipients.iter().any(|recipient| !recipient.allowed)
}

async fn read_task(state: &PagesPgState, actor: &Actor, task_id: &str) -> Option<PublicTask> {
    // The owner-scoped read (TS `readPublicTask`): the
    // caller's own task in their space, group chats
    // included — the public-API grants scope to shared
    // bot chats only.
    match read_owned_task(
        &state.pool,
        task_id,
        actor.user_id.as_str(),
        actor.space_id.as_str(),
    )
    .await
    {
        Ok(Some(snapshot)) => Some(PublicTask::from(snapshot)),
        _ => None,
    }
}

/// The sent message's run link: its run id and seq once
/// the send (bot chats) or the worker's claim (group
/// chats) has stamped them.
async fn sent_message_link(
    state: &PagesPgState,
    thread_id: &str,
    nonce_key: &str,
) -> Option<(Option<String>, Option<i64>)> {
    let row = sqlx::query(
        r#"SELECT "runId", seq FROM messages
           WHERE "threadId" = $1 AND "clientNonce" = $2
           ORDER BY seq DESC LIMIT 1"#,
    )
    .bind(thread_id)
    .bind(nonce_key)
    .fetch_optional(&state.pool)
    .await
    .ok()
    .flatten()?;
    Some((
        row.try_get::<Option<String>, _>("runId").ok().flatten(),
        row.try_get::<Option<i64>, _>("seq").ok().flatten(),
    ))
}

/// The task a sent message belongs to, when it is the
/// caller's (TS `ownSentTask`, E2): its run's task when
/// the run is theirs, else the receipt's task when that
/// one is. None when the message joined someone else's
/// turn.
async fn own_sent_task(
    state: &PagesPgState,
    actor: &Actor,
    run_id: Option<&str>,
    seq: Option<i64>,
    sent_task_id: &str,
) -> Option<(String, Option<i64>)> {
    if let Some(run_id) = run_id {
        let owned =
            sqlx::query("SELECT task_id FROM rakazo_runs WHERE run_id = $1 AND user_id = $2")
                .bind(run_id)
                .bind(actor.user_id.as_str())
                .fetch_optional(&state.pool)
                .await
                .ok()
                .flatten();
        if let Some(task_id) =
            owned.and_then(|row| row.try_get::<Option<String>, _>("task_id").ok().flatten())
        {
            return Some((task_id, seq));
        }
    }
    let named =
        sqlx::query("SELECT task_id FROM rakazo_runs WHERE task_id = $1 AND user_id = $2 LIMIT 1")
            .bind(sent_task_id)
            .bind(actor.user_id.as_str())
            .fetch_optional(&state.pool)
            .await
            .ok()
            .flatten();
    named.map(|_| (sent_task_id.to_string(), seq))
}

fn send_denied(error: PgStoreError) -> AskRefusal {
    match error {
        PgStoreError::ChatMoved => AskRefusal::ChatMoved,
        PgStoreError::NotFound => AskRefusal::Isolation,
        PgStoreError::Forbidden(message) => AskRefusal::Denied {
            status: 403,
            message: message.to_string(),
            code: "FORBIDDEN",
        },
        PgStoreError::BadRequest(message) => AskRefusal::Denied {
            status: 400,
            message,
            code: "BAD_REQUEST",
        },
        PgStoreError::Conflict(message) => AskRefusal::Denied {
            status: 409,
            message,
            code: "CONFLICT",
        },
        PgStoreError::Db(_) => AskRefusal::Storage,
    }
}

/// Set up and send the question, then stream its answer
/// (TS `askFromPage`): A2 to A8 run before the first
/// event, so a refusal still answers as an HTTP error;
/// the `working` event follows the send (E1).
pub(crate) async fn ask_events(
    state: &PagesPgState,
    actor: &Actor,
    page_id: &str,
    text: &str,
    client_nonce: &str,
    authorized: Authorized,
) -> Result<mpsc::Receiver<Result<PageAskEvent, RpcError>>, AskRefusal> {
    let summary = require_page(
        &state.pool,
        actor.space_id.as_str(),
        actor.user_id.as_str(),
        page_id,
    )
    .await
    .map_err(|err| {
        tracing::warn!(error = %err, "ask require_page failed");
        AskRefusal::Storage
    })?
    .ok_or(AskRefusal::Isolation)?;
    let bot_id = summary.bot_id.clone();
    let group_id = summary.group_id.clone();
    let chat = if group_id.is_some() {
        Some((None, group_id.clone()))
    } else if bot_id.is_some() {
        Some((bot_id.clone(), None))
    } else {
        None
    };
    let Some((chat_bot, chat_group)) = chat else {
        return Err(AskRefusal::NotAllowed);
    };
    let used: Vec<String> =
        sqlx::query("SELECT abilities FROM page_versions WHERE \"pageId\" = $1 AND version = $2")
            .bind(page_id)
            .bind(summary.current_version)
            .fetch_optional(&state.pool)
            .await
            .map_err(|err| {
                tracing::warn!(error = %err, "ask versions read failed");
                AskRefusal::Storage
            })?
            .and_then(|row| row.try_get("abilities").ok())
            .unwrap_or_default();
    if !used.iter().any(|word| word == "ask") {
        return Err(AskRefusal::NotAllowed);
    }
    {
        let mut conn = state.pool.acquire().await.map_err(|err| {
            tracing::warn!(error = %err, "ask acquire failed");
            AskRefusal::Storage
        })?;
        let query = AiConsentQuery {
            bot_id: chat_bot.clone(),
            group_id: chat_group.clone(),
            uses: Some(vec![AiDataUse::Model, AiDataUse::Memory]),
            ..Default::default()
        };
        let recipients = ai_recipients::collect(
            &mut conn,
            actor.user_id.as_str(),
            actor.space_id.as_str(),
            &query,
        )
        .await
        .map_err(|err| {
            tracing::warn!(error = %err.message, "ask consent collect failed");
            AskRefusal::Storage
        })?;
        if consent_refused(&recipients) {
            return Err(AskRefusal::Consent);
        }
    }
    let thread_id = state
        .store
        .resolve_thread_id(actor, chat_bot.as_deref(), chat_group.as_deref(), false)
        .await
        .map_err(|error| {
            tracing::warn!(error = ?error, "ask resolve failed");
            match error {
                PgStoreError::NotFound => AskRefusal::Isolation,
                other => send_denied(other),
            }
        })?;
    if let Some(member) = &summary.member_user_id {
        let shown: Option<String> =
            sqlx::query_scalar("SELECT \"memberUserId\" FROM threads WHERE id = $1")
                .bind(&thread_id)
                .fetch_optional(&state.pool)
                .await
                .map_err(|_| AskRefusal::Storage)?
                .flatten();
        if shown.as_deref() != Some(member.as_str()) {
            return Err(AskRefusal::ChatMoved);
        }
    }
    let cursor: i64 = sqlx::query_scalar(
        "SELECT COALESCE(MAX(seq), -1)::bigint FROM events WHERE \"threadId\" = $1",
    )
    .bind(&thread_id)
    .fetch_one(&state.pool)
    .await
    .map_err(|err| {
        tracing::warn!(error = %err, "ask cursor failed");
        AskRefusal::Storage
    })?;
    let subscribed = state
        .events
        .subscribe(Some(actor), &thread_id, cursor)
        .await
        .map_err(|err| {
            tracing::warn!(error = ?err, "ask subscribe failed");
            AskRefusal::Storage
        })?;
    let nonce_key = format!("page-ask:{client_nonce}");
    let mentions = match (&group_id, &bot_id) {
        (Some(_), Some(bot)) => Some(vec![ThreadSendMention::Structured(
            StructuredMentionTarget::Bot { id: bot.clone() },
        )]),
        _ => None,
    };
    let sent = state
        .store
        .send_message_detailed(
            actor,
            &ThreadSendInput {
                target: ThreadTarget {
                    bot_id: chat_bot,
                    group_id: chat_group,
                },
                image_handling: None,
                text: Some(page_question_text(&summary.title, page_id, text)),
                artifact_ids: None,
                mentions,
                reply_to_message_id: None,
                reply_quote: None,
                reply_quotes: None,
                native_calendar_device_key: None,
                from_page: None,
                client_nonce: Some(nonce_key.clone()),
                expected_thread_id: Some(thread_id.clone()),
            },
        )
        .await
        .map_err(|err| {
            tracing::warn!(error = ?err, "ask send failed");
            send_denied(err)
        })?;
    let (sender, receiver) = mpsc::channel(16);
    let task_state = state.clone();
    let task_actor = actor.clone();
    tokio::spawn(async move {
        follow_task(
            task_state,
            task_actor,
            thread_id,
            nonce_key,
            sent.0.task_id,
            subscribed,
            authorized,
            sender,
        )
        .await;
    });
    Ok(receiver)
}

/// The follow half of an ask (TS the generator body after
/// the send): `working` first, the busy refusal when the
/// task is not the caller's, then a settled answer.
#[allow(clippy::too_many_arguments)]
async fn follow_task(
    state: PagesPgState,
    actor: Actor,
    thread_id: String,
    nonce_key: String,
    sent_task_id: String,
    subscribed: (EventBatch, SubscribeFeed),
    authorized: Authorized,
    sender: mpsc::Sender<Result<PageAskEvent, RpcError>>,
) {
    let send = |event: PageAskEvent| {
        let sender = sender.clone();
        async move { sender.send(Ok(event)).await.is_ok() }
    };
    if !send(PageAskEvent::Working).await {
        return;
    }
    // Group sends stamp no run synchronously (the worker
    // claims the message and links its run), so resolution
    // polls briefly while the link or its run row is
    // missing; a stamped foreign run refuses at once.
    let poll_until = tokio::time::Instant::now() + Duration::from_secs(2).min(state.ask_wait);
    let mut resolved = None;
    let mut decided = false;
    while !decided {
        let link = sent_message_link(&state, &thread_id, &nonce_key).await;
        if let Some((Some(run_id), seq)) = &link {
            let run_row = sqlx::query("SELECT user_id, task_id FROM rakazo_runs WHERE run_id = $1")
                .bind(run_id)
                .fetch_optional(&state.pool)
                .await
                .ok()
                .flatten();
            if let Some(row) = run_row {
                decided = true;
                let owner = row.try_get::<Option<String>, _>("user_id").ok().flatten();
                let owned_task = row.try_get::<Option<String>, _>("task_id").ok().flatten();
                if owner.as_deref() == Some(actor.user_id.as_str())
                    && let Some(task_id) = owned_task
                {
                    resolved = Some((task_id, *seq));
                }
                if resolved.is_none() {
                    resolved =
                        own_sent_task(&state, &actor, Some(run_id), *seq, &sent_task_id).await;
                }
            }
        }
        if decided || tokio::time::Instant::now() >= poll_until {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let Some((task_id, message_seq)) = resolved else {
        let _ = send(PageAskEvent::Failed {
            message: "The bot is busy with someone else's request.".to_string(),
        })
        .await;
        return;
    };
    let mut task = read_task(&state, &actor, &task_id).await;
    // What the task said before this question joined it,
    // when it did (E3). A task already settled at the read
    // holds no earlier text to strip.
    let earlier_output = match (&task, message_seq) {
        (Some(current), Some(_)) if !task_settled(current.status) => current.output.clone(),
        _ => String::new(),
    };
    if task
        .as_ref()
        .is_some_and(|current| task_settled(current.status))
    {
        let _ = send(outcome(task.as_ref(), &earlier_output)).await;
        return;
    }
    let (batch, feed) = subscribed;
    let mut cursor = batch.scanned_through;
    let mut pending: VecDeque<ProductEvent> = batch.events.into_iter().collect();
    let deadline = tokio::time::Instant::now() + state.ask_wait;
    let mut authorized_at = tokio::time::Instant::now();
    let mut feed = feed;
    loop {
        if tokio::time::Instant::now() >= deadline {
            let _ = send(outcome(None, &earlier_output)).await;
            return;
        }
        if let Some(event) = pending.front().filter(|event| task_event(&event.type_)) {
            cursor = event.seq;
            pending.pop_front();
            if tokio::time::Instant::now() - authorized_at >= state.ask_recheck {
                authorized_at = tokio::time::Instant::now();
                if !authorized().await {
                    let _ = sender
                        .send(Err(RpcError {
                            code: "UNAUTHORIZED",
                            message: "Unauthorized".to_string(),
                            status: 401,
                        }))
                        .await;
                    return;
                }
            }
            task = read_task(&state, &actor, &task_id).await;
            if task
                .as_ref()
                .is_none_or(|current| task_settled(current.status))
            {
                let _ = send(outcome(task.as_ref(), &earlier_output)).await;
                return;
            }
            continue;
        }
        // Drain irrelevant replay rows silently.
        while pending.front().is_some() {
            if let Some(event) = pending.pop_front() {
                cursor = event.seq;
            }
        }
        let heartbeat_left = state.ask_heartbeat;
        let waited = match &mut feed {
            SubscribeFeed::Broadcast(receiver) => {
                match tokio::time::timeout(heartbeat_left, receiver.recv()).await {
                    Ok(Ok(event)) => {
                        cursor = event.seq;
                        if task_event(&event.type_) {
                            pending.push_back(event);
                        }
                        false
                    }
                    Ok(Err(_)) => {
                        // Lagged or closed: re-read from the cursor.
                        match state
                            .events
                            .events_after(Some(&actor), &thread_id, cursor)
                            .await
                        {
                            Ok(replayed) => {
                                cursor = replayed.scanned_through;
                                pending.extend(replayed.events);
                            }
                            Err(_) => return,
                        }
                        false
                    }
                    Err(_) => true,
                }
            }
            SubscribeFeed::Wake(receiver) => {
                match tokio::time::timeout(heartbeat_left, receiver.recv()).await {
                    Ok(Ok(())) | Ok(Err(tokio::sync::broadcast::error::RecvError::Lagged(_))) => {
                        match state
                            .events
                            .events_after(Some(&actor), &thread_id, cursor)
                            .await
                        {
                            Ok(replayed) => {
                                cursor = replayed.scanned_through;
                                pending.extend(replayed.events);
                            }
                            Err(_) => return,
                        }
                        false
                    }
                    Ok(Err(tokio::sync::broadcast::error::RecvError::Closed)) => return,
                    Err(_) => true,
                }
            }
            SubscribeFeed::Realtime(subscription) => {
                match tokio::time::timeout(heartbeat_left, subscription.recv()).await {
                    Ok(Some(_)) => {
                        match state
                            .events
                            .events_after(Some(&actor), &thread_id, cursor)
                            .await
                        {
                            Ok(replayed) => {
                                cursor = replayed.scanned_through;
                                pending.extend(replayed.events);
                            }
                            Err(_) => return,
                        }
                        false
                    }
                    Ok(None) => return,
                    Err(_) => true,
                }
            }
        };
        if waited {
            if tokio::time::Instant::now() - authorized_at >= state.ask_recheck {
                authorized_at = tokio::time::Instant::now();
                if !authorized().await {
                    let _ = sender
                        .send(Err(RpcError {
                            code: "UNAUTHORIZED",
                            message: "Unauthorized".to_string(),
                            status: 401,
                        }))
                        .await;
                    return;
                }
            }
            if !send(PageAskEvent::Working).await {
                return;
            }
        }
    }
}

/// The ask input rule (TS `PageAskInputSchema`, A1): the
/// trimmed text is 1 to 2,000 UTF-16 units and the nonce
/// 8 to 100. Returns the trimmed text.
pub(crate) fn ask_text(raw: &str, nonce: &str) -> Option<String> {
    let text = raw.trim();
    let units = |value: &str| value.encode_utf16().count();
    if text.is_empty() || units(text) > PAGE_ASK_MAX_LENGTH || !(8..=100).contains(&units(nonce)) {
        return None;
    }
    Some(text.to_string())
}

fn error_response(err: RpcError) -> Response {
    let status = StatusCode::from_u16(err.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    (
        status,
        Json(json!({
            "code": err.code,
            "message": err.message,
            "status": err.status,
        })),
    )
        .into_response()
}

/// The RPC re-check (E6): the caller is still an active
/// member of the space while the stream waits.
fn rpc_authorized(state: PagesPgState, actor: Actor) -> Authorized {
    let pool = state.pool.clone();
    authorized_from(move || {
        let pool = pool.clone();
        let actor = actor.clone();
        async move {
            let member = sqlx::query(
                r#"SELECT 1 FROM space_members sm
                   JOIN "user" u ON u.id = sm."userId"
                   WHERE sm."userId" = $1 AND sm."spaceId" = $2
                     AND u."deactivatedAt" IS NULL"#,
            )
            .bind(actor.user_id.as_str())
            .bind(actor.space_id.as_str())
            .fetch_optional(&pool)
            .await
            .ok();
            member.is_some()
        }
    })
}

/// `POST /rpc/pages/ask` (TS `pages.ask`): the owner's
/// question, streamed as SSE frames in the oRPC envelope.
pub(crate) async fn ask_rpc_h(
    State(state): State<PagesPgState>,
    actor: Option<Extension<ActorContext>>,
    body: Bytes,
) -> Response {
    let setup = async {
        let actor = require_actor(&actor)?;
        let input = envelope_input(&body)?;
        let parsed: PageAskRpcInput = super::parse(&input, "pages.ask")?;
        let Some(text) = ask_text(&parsed.ask.text, &parsed.ask.client_nonce) else {
            return Err(RpcError::bad_request("Invalid page ask input"));
        };
        let authorized = rpc_authorized(state.clone(), actor.clone());
        let receiver = ask_events(
            &state,
            &actor,
            parsed.page_id.as_str(),
            &text,
            &parsed.ask.client_nonce,
            authorized,
        )
        .await
        .map_err(AskRefusal::into_rpc)?;
        Ok::<_, RpcError>(receiver)
    }
    .await;
    let receiver = match setup {
        Ok(receiver) => receiver,
        Err(err) => return error_response(err),
    };
    let stream = futures_util::stream::unfold(receiver, |mut receiver| async move {
        match receiver.recv().await {
            Some(Ok(event)) => {
                let frame = format!("data: {}\n\n", json!({ "json": event }));
                Some((Ok::<String, std::io::Error>(frame), receiver))
            }
            _ => None,
        }
    });
    let mut response = Body::from_stream(stream.map(|item| item)).into_response();
    response.headers_mut().insert(
        "content-type",
        axum::http::HeaderValue::from_static("text/event-stream"),
    );
    response
}

#[cfg(test)]
mod tests {
    use super::*;

    fn task(status: crate::public_api::TaskStatus, output: &str) -> PublicTask {
        PublicTask {
            id: "task_1".to_string(),
            object: "task".to_string(),
            bot_id: "bot_1".to_string(),
            status,
            output: output.to_string(),
            question: None,
            error: None,
            created_at: "2026-01-01T00:00:00.000Z".to_string(),
            updated_at: "2026-01-01T00:00:00.000Z".to_string(),
        }
    }

    #[test]
    fn outcome_texts() {
        use crate::public_api::TaskStatus;
        assert_eq!(
            outcome(None, ""),
            PageAskEvent::Failed {
                message: "The bot is still working. Its answer will be in the chat.".to_string()
            }
        );
        assert_eq!(
            outcome(Some(&task(TaskStatus::Working, "part")), ""),
            PageAskEvent::Failed {
                message: "The bot is still working. Its answer will be in the chat.".to_string()
            }
        );
        assert_eq!(
            outcome(Some(&task(TaskStatus::Failed, "")), ""),
            PageAskEvent::Failed {
                message: "The bot couldn't answer.".to_string()
            }
        );
        assert_eq!(
            outcome(Some(&task(TaskStatus::Cancelled, "")), ""),
            PageAskEvent::Failed {
                message: "The bot couldn't answer.".to_string()
            }
        );
        assert_eq!(
            outcome(Some(&task(TaskStatus::Completed, "  ")), ""),
            PageAskEvent::Failed {
                message: "The bot didn't reply.".to_string()
            }
        );
        assert_eq!(
            outcome(
                Some(&task(TaskStatus::Completed, "earlier\n\nalpha\n\nbeta")),
                "earlier"
            ),
            PageAskEvent::Answer {
                text: "alpha\n\nbeta".to_string()
            }
        );
        let mut asking = task(TaskStatus::NeedsInput, "the reply");
        asking.question = Some("which one?".to_string());
        assert_eq!(
            outcome(Some(&asking), ""),
            PageAskEvent::Answer {
                text: "the reply\n\nwhich one?".to_string()
            }
        );
    }

    #[test]
    fn ask_input_bounds() {
        assert_eq!(ask_text("  hi  ", "12345678"), Some("hi".to_string()));
        assert_eq!(ask_text("   ", "12345678"), None);
        assert_eq!(ask_text("hi", "1234567"), None);
        assert_eq!(ask_text("hi", &"n".repeat(101)), None);
        assert_eq!(ask_text(&"x".repeat(2001), "12345678"), None);
        assert!(ask_text(&"x".repeat(2000), "12345678").is_some());
    }

    #[test]
    fn question_text_escapes_title() {
        assert_eq!(
            page_question_text("a [b] \\c", "page_1", "why?"),
            "[a \\[b\\] \\\\c](page:page_1)\nwhy?"
        );
    }
}
