//! Team-chat tools (MSG-17): `broadcast_team_chat_reply`,
//! `get_team_chat_message_link` (read only) and
//! `delete_team_chat_message`. TS source:
//! `team-chat-tools.ts` and its tool definition. The
//! scope and post queries live in
//! `rakazo_db::team_chat_posts`.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use rakazo_adapters::messaging_rest::{PLATFORM_DESCRIPTORS, split_outbound_body};
use rakazo_adapters::messaging_send::{SendError, SendRequest};
use rakazo_core::runs::run_state::is_background_run_trigger;
use rakazo_core::secret_values::redact_secrets;
use rakazo_core::team_chat::resolve_messaging_thread_id;
use rakazo_db::team_chat_posts::{
    SentFilter, SentRow, TeamChatScope, broadcast_key_prefix, part_stem,
};
use serde_json::{Value, json};
use sqlx::PgConnection;

use super::context::RunToolContext;
use super::registry::{Offer, ToolRegistrar, ToolSpec};
use super::reply::{PrepareFn, PreparedCall, ToolCall, ToolError, ToolReply};

/// Bounds one broadcast send and link read (TS
/// `MESSAGING_SEND_TIMEOUT_MS` with the adapter signal).
const SEND_TIMEOUT: Duration = Duration::from_secs(10);
/// "Only a reply to a message in a team chat thread can
/// be shared." (TS `broadcastReply`).
const SHARE_ERROR: &str = "Only a reply to a message in a team chat thread can be shared.";
/// "Only the person this post was written for or the
/// bot's owner can delete it." (TS `NOT_YOURS`).
const NOT_YOURS: &str =
    "Only the person this post was written for or the bot's owner can delete it.";
const CANCELLED_ERROR: &str = "The run was cancelled.";
/// How many pages a search for the bot's latest eligible
/// post reads before giving up (TS `MAX_SENT_SCAN_PAGES`).
const MAX_SENT_SCAN_PAGES: usize = 20;

/// What the turn load knows for the team-chat offer
/// flags (TS `teamChatRunCapabilities`).
pub struct OfferInput<'a> {
    pub thread_id: &'a str,
    pub space_id: &'a str,
    pub bot_id: &'a str,
    pub run_id: &'a str,
}

/// The platform capabilities for a provider, from its
/// descriptor (TS `surface.platforms()` entry).
fn capabilities(provider: &str) -> Option<rakazo_adapters::messaging_rest::MessagingCapabilities> {
    PLATFORM_DESCRIPTORS
        .iter()
        .find(|descriptor| descriptor.id == provider)
        .map(|descriptor| descriptor.capabilities)
}

/// `(broadcast offered, links offered, delete offered)`,
/// computed at turn load (C2): a conversation scope must
/// exist through the run's own thread and bot, and the
/// platform must carry the capability — broadcast also
/// needs an addressed waking message with a reply
/// thread. Background hiding is the offer fn's.
pub async fn offer_flags(
    conn: &mut PgConnection,
    input: &OfferInput<'_>,
) -> Result<(bool, bool, bool), sqlx::Error> {
    let scope = rakazo_db::team_chat_posts::load_scope(
        conn,
        input.thread_id,
        input.space_id,
        input.bot_id,
        input.run_id,
    )
    .await
    .map_err(|error| match error {
        rakazo_db::error::DbError::Sqlx(inner) => inner,
        other => sqlx::Error::Protocol(other.to_string()),
    })?;
    let Some(scope) = scope else {
        return Ok((false, false, false));
    };
    let Some(caps) = capabilities(&scope.provider) else {
        return Ok((false, false, false));
    };
    let broadcast = caps.broadcast_reply
        && scope
            .waking
            .as_ref()
            .is_some_and(|waking| waking.addressed() && waking.reply_thread_id.is_some());
    Ok((broadcast, caps.message_links, caps.delete_own_message))
}

fn is_background(ctx: &RunToolContext) -> bool {
    is_background_run_trigger(Some(&ctx.run.trigger))
}

fn storage(error: rakazo_db::error::DbError) -> ToolError {
    tracing::warn!(error = %error, "team chat tool storage failed");
    ToolError::Storage
}

/// The run's team-chat scope, if this run answers in
/// one (TS `runScope`).
async fn load_scope(ctx: &RunToolContext) -> Result<Option<TeamChatScope>, ToolError> {
    let mut conn = ctx.deps.pool.acquire().await.map_err(|error| {
        tracing::warn!(error = %error, "team chat pool acquire failed");
        ToolError::Storage
    })?;
    rakazo_db::team_chat_posts::load_scope(
        &mut conn,
        &ctx.run.thread_id,
        &ctx.run.space_id,
        &ctx.run.bot_id,
        &ctx.run.run_id,
    )
    .await
    .map_err(storage)
}

fn error_reply(text: &str) -> ToolReply {
    ToolReply::new(json!({ "error": text }))
}

/// The parts one reply was split into: its first part's
/// key, then that key with each part number (TS
/// `replyParts`).
fn reply_parts(rows: &[SentRow], chosen: &SentRow) -> Vec<SentRow> {
    let stem = part_stem(&chosen.idempotency_key);
    let first = match &stem {
        Some(stem) if rows.iter().any(|row| &row.idempotency_key == stem) => stem.clone(),
        _ => chosen.idempotency_key.clone(),
    };
    rows.iter()
        .filter(|row| {
            row.thread_id == chosen.thread_id
                && (row.idempotency_key == first
                    || part_stem(&row.idempotency_key).as_deref() == Some(first.as_str()))
        })
        .cloned()
        .collect()
}

/// Who may delete what is decided against (TS `mine`):
/// any post for the owner path, else the waking sender.
#[derive(Clone)]
enum Mine {
    Any,
    Person(String),
}

async fn filter_mine(
    conn: &mut PgConnection,
    scope: &TeamChatScope,
    rows: &[SentRow],
    mine: &Mine,
) -> Result<Vec<SentRow>, ToolError> {
    match mine {
        Mine::Any => Ok(rows.to_vec()),
        Mine::Person(sender_id) => {
            let senders = rakazo_db::team_chat_posts::written_for(conn, scope, rows)
                .await
                .map_err(storage)?;
            Ok(rows
                .iter()
                .filter(|row| senders.get(&row.id) == Some(sender_id))
                .cloned()
                .collect())
        }
    }
}

/// Every part of the bot's newest reply here that the
/// mine filter keeps, paging back past newer posts it
/// does not, up to a bound (TS `latestReply`).
async fn latest_reply(
    conn: &mut PgConnection,
    scope: &TeamChatScope,
    filter: &SentFilter<'_>,
    mine: &Mine,
) -> Result<Vec<SentRow>, ToolError> {
    let mut before: Option<(chrono::NaiveDateTime, String)> = None;
    for _page in 0..MAX_SENT_SCAN_PAGES {
        let page = rakazo_db::team_chat_posts::sent_page(conn, scope, filter, before.as_ref())
            .await
            .map_err(storage)?;
        let eligible = filter_mine(conn, scope, &page.rows, mine).await?;
        if let Some(matched) = eligible.first() {
            // Its parts may straddle a page, so they are
            // read together.
            let stem = part_stem(&matched.idempotency_key)
                .unwrap_or_else(|| matched.idempotency_key.clone());
            let parts = rakazo_db::team_chat_posts::own_sent_messages(
                conn,
                scope,
                &SentFilter {
                    thread_id: Some(&matched.thread_id),
                    key_stem: Some(&stem),
                    ..SentFilter::default()
                },
            )
            .await
            .map_err(storage)?;
            return Ok(reply_parts(&parts, matched));
        }
        match page.next {
            Some(next) => before = Some(next),
            None => break,
        }
    }
    Ok(Vec::new())
}

/// Whether the run started from a channel message (TS
/// `messagingChannelRun`): a messaging run whose source
/// blocks carry the channel marker, or whose source
/// blocks could not be read as a list at all.
async fn messaging_channel_run(ctx: &RunToolContext) -> Result<bool, ToolError> {
    if ctx.run.trigger != "messaging" {
        return Ok(false);
    }
    let Some(source_id) = &ctx.run.source_message_id else {
        return Ok(false);
    };
    let blocks = rakazo_db::team_chat_posts::source_blocks(&ctx.deps.pool, source_id)
        .await
        .map_err(storage)?;
    let Some(blocks) = blocks else {
        return Ok(false);
    };
    match blocks.as_array() {
        None => Ok(true),
        Some(items) => Ok(items.iter().any(|block| {
            block.get("kind").and_then(Value::as_str) == Some("channel_message")
                && block
                    .get("channelId")
                    .and_then(Value::as_str)
                    .is_some_and(|id| !id.is_empty())
        })),
    }
}

/// The bot's creator or an owner of its space, asking
/// outside a channel run, may delete any post (TS
/// `deletesAnyPost`).
async fn deletes_any_post(ctx: &RunToolContext) -> Result<bool, ToolError> {
    if messaging_channel_run(ctx).await? {
        return Ok(false);
    }
    if ctx.run.bot_owner_id == ctx.run.user_id {
        return Ok(true);
    }
    let role = rakazo_db::team_chat_posts::space_member_role(
        &ctx.deps.pool,
        &ctx.run.space_id,
        &ctx.run.user_id,
    )
    .await
    .map_err(storage)?;
    Ok(role.as_deref() == Some("owner"))
}

/// The posts a delete call acts on (TS `C16`): with an
/// id, that one row or every part of the reply by its
/// chat message; without, the newest reply in the
/// answered thread, else the newest here. The inner
/// `Err` is the named-but-not-yours refusal.
async fn delete_targets(
    conn: &mut PgConnection,
    scope: &TeamChatScope,
    message_id: Option<&str>,
    mine: &Mine,
) -> Result<Result<Vec<SentRow>, ()>, ToolError> {
    if let Some(message_id) = message_id {
        let named = rakazo_db::team_chat_posts::own_sent_messages(
            conn,
            scope,
            &SentFilter {
                message_id: Some(message_id),
                ..SentFilter::default()
            },
        )
        .await
        .map_err(storage)?;
        let rows = filter_mine(conn, scope, &named, mine).await?;
        if !named.is_empty() && rows.is_empty() {
            return Ok(Err(()));
        }
        return Ok(Ok(match rows.iter().find(|row| row.id == message_id) {
            Some(exact) => vec![exact.clone()],
            None => match rows.first() {
                Some(first) => reply_parts(&rows, first),
                None => Vec::new(),
            },
        }));
    }
    let reply_thread = scope.waking.as_ref().and_then(|waking| {
        waking
            .reply_thread_id
            .as_ref()
            .map(|thread| resolve_messaging_thread_id(&scope.conversation_id, Some(thread)))
    });
    if let Some(thread_id) = &reply_thread {
        let in_thread = latest_reply(
            conn,
            scope,
            &SentFilter {
                thread_id: Some(thread_id),
                ..SentFilter::default()
            },
            mine,
        )
        .await?;
        if !in_thread.is_empty() {
            return Ok(Ok(in_thread));
        }
    }
    Ok(Ok(
        latest_reply(conn, scope, &SentFilter::default(), mine).await?
    ))
}

/// The optional `message_id` argument (TS
/// `teamChatMessageArgs`): trimmed, 1 to 128 chars.
/// `None` is an invalid argument.
fn parse_message_id(args: &Value) -> Option<Option<String>> {
    match args.get("message_id") {
        None | Some(Value::Null) => Some(None),
        Some(Value::String(raw)) => {
            let trimmed = raw.trim();
            if trimmed.is_empty() || trimmed.chars().count() > 128 {
                None
            } else {
                Some(Some(trimmed.to_owned()))
            }
        }
        Some(_) => None,
    }
}

/// Whether the approved replay queue's head is this
/// tool (the prepare skip of phone_calls fame).
fn replay_head_is(ctx: &RunToolContext, name: &str) -> bool {
    ctx.approved_replays_snapshot()
        .first()
        .is_some_and(|replay| replay.kind == name)
}

/// The broadcast text after secret removal (TS
/// `redactSecrets(...).trim()`); empty when the
/// argument is missing or not a string.
fn broadcast_text(ctx: &RunToolContext, args: &Value) -> String {
    match args.get("message").and_then(Value::as_str) {
        Some(raw) => redact_secrets(raw, &ctx.secret_values()).trim().to_owned(),
        None => String::new(),
    }
}

/// The broadcast pre-claim checks in order (TS `C4`):
/// text, scope and thread, source message. The inner
/// `Err` is the refusal text the model reads.
async fn broadcast_gate(
    ctx: &RunToolContext,
    args: &Value,
) -> Result<Result<(String, TeamChatScope, String), &'static str>, ToolError> {
    let message = broadcast_text(ctx, args);
    if message.is_empty() {
        return Ok(Err("message is required."));
    }
    let scope = load_scope(ctx).await?;
    let reply_thread = scope.as_ref().and_then(|scope| {
        let caps = capabilities(&scope.provider)?;
        if !caps.broadcast_reply {
            return None;
        }
        scope
            .waking
            .as_ref()
            .filter(|waking| waking.addressed())
            .and_then(|waking| waking.reply_thread_id.clone())
    });
    let Some((scope, reply_thread)) = scope.zip(reply_thread) else {
        return Ok(Err(SHARE_ERROR));
    };
    if ctx.run.source_message_id.is_none() {
        return Ok(Err("This run has no message to reply to."));
    }
    Ok(Ok((message, scope, reply_thread)))
}

fn prepare_broadcast() -> PrepareFn {
    Arc::new(|ctx: Arc<RunToolContext>, prepared: PreparedCall| {
        Box::pin(async move {
            if replay_head_is(&ctx, "broadcast_team_chat_reply") {
                return Ok(prepared);
            }
            match broadcast_gate(&ctx, &prepared.args).await? {
                Ok(_) => Ok(prepared),
                Err(text) => Err(ToolError::refused("broadcast_refused", text)),
            }
        })
    })
}

/// A broadcast that stopped early (TS `broadcastStopped`):
/// the stored failure when no part is out, else the
/// partial answer with the claim handed back so a repeat
/// sends only the missing parts.
async fn broadcast_stopped(
    ctx: &RunToolContext,
    call: &ToolCall,
    first: Option<rakazo_db::team_chat_posts::SentPart>,
    failure: Value,
) -> ToolReply {
    let Some(first) = first else {
        return ToolReply::new(failure);
    };
    let error_text = failure
        .get("error")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let mut partial = json!({
        "ok": true,
        "partial": true,
        "error": format!("Could not post every part of the reply. {error_text}"),
    });
    if let Some(id) = &first.id {
        partial["message_id"] = json!(id);
    }
    if let Some(uncertain) = failure.get("uncertain") {
        partial["uncertain"] = uncertain.clone();
    }
    if let Some(effect_id) = &call.effect_id {
        let to = if call.previously_started {
            "approved"
        } else {
            "intended"
        };
        match rakazo_db::team_chat_posts::release_effect(&ctx.deps.pool, effect_id, to).await {
            Ok(true) => {
                let mut reply = ToolReply::new(partial);
                reply.store_effect = false;
                return reply;
            }
            Ok(false) => {}
            Err(error) => {
                tracing::warn!(error = %error, "team chat broadcast release failed");
            }
        }
    }
    ToolReply::new(partial)
}

async fn broadcast_reply(ctx: Arc<RunToolContext>, call: ToolCall) -> Result<ToolReply, ToolError> {
    if ctx.is_subagent_execution(&call.execution_id) {
        return Err(ToolError::Failed(
            "broadcast_team_chat_reply is not available in this run.".to_owned(),
        ));
    }
    let (message, scope, reply_thread) = match broadcast_gate(&ctx, &call.args).await? {
        Ok(gate) => gate,
        Err(text) => return Ok(error_reply(text)),
    };
    let Some(sender) = ctx.deps.messaging_sender.clone() else {
        return Ok(error_reply(SHARE_ERROR));
    };
    let thread_id = resolve_messaging_thread_id(&scope.conversation_id, Some(&reply_thread));
    let prefix = format!(
        "{}{}:",
        broadcast_key_prefix(&scope.conversation_db_id),
        ctx.run.run_id
    );
    let key = format!("{prefix}{}", call.effect_key);
    let outbound = PLATFORM_DESCRIPTORS
        .iter()
        .find(|descriptor| descriptor.id == scope.provider)
        .and_then(|descriptor| descriptor.outbound);
    let parts = split_outbound_body(outbound.as_ref(), &message);
    let keys: Vec<String> = parts
        .iter()
        .enumerate()
        .map(|(index, _)| {
            if index == 0 {
                key.clone()
            } else {
                format!("{key}#{}", index + 1)
            }
        })
        .collect();
    let already = rakazo_db::team_chat_posts::sent_parts_by_keys(&ctx.deps.pool, &keys)
        .await
        .map_err(storage)?;
    let mut sent: HashMap<String, rakazo_db::team_chat_posts::SentPart> = already
        .into_iter()
        .map(|part| (part.idempotency_key.clone(), part))
        .collect();
    let source_message_id = ctx.run.source_message_id.clone().unwrap_or_default();
    for (index, body) in parts.iter().enumerate() {
        let idempotency_key = &keys[index];
        if sent.contains_key(idempotency_key) {
            continue;
        }
        if ctx.signal.is_aborted() {
            return Ok(broadcast_stopped(
                &ctx,
                &call,
                sent.get(&key).cloned(),
                json!({ "error": CANCELLED_ERROR }),
            )
            .await);
        }
        let request = SendRequest {
            thread_id: &thread_id,
            body,
            address: None,
            file: None,
            broadcast: index == 0,
            space_id: Some(&ctx.run.space_id),
            idempotency_key: Some(idempotency_key),
        };
        let outcome = tokio::time::timeout(SEND_TIMEOUT, sender.send(&request)).await;
        let result = match outcome {
            Ok(result) => result,
            Err(_) => Err(SendError::transient("send timed out")),
        };
        let handle = match result {
            Ok(sent_message) => sent_message.handle,
            Err(error) => {
                tracing::warn!(error = %error, "team chat broadcast not sent");
                let failure = if error.permanent {
                    json!({ "error": "The chat app rejected sharing that reply." })
                } else {
                    json!({
                        "uncertain": true,
                        "error": "Could not confirm whether the reply was shared to the channel. Check the channel before trying again.",
                    })
                };
                return Ok(broadcast_stopped(&ctx, &call, sent.get(&key).cloned(), failure).await);
            }
        };
        // The part is out, so a failed write must not
        // fail the call: it stays sent but unrecorded.
        let part = match rakazo_db::team_chat_posts::record_broadcast_part(
            &ctx.deps.pool,
            idempotency_key,
            &thread_id,
            body,
            &handle,
            &source_message_id,
        )
        .await
        {
            Ok(part) => part,
            Err(error) => {
                tracing::warn!(error = %error, "team chat broadcast record failed");
                rakazo_db::team_chat_posts::SentPart {
                    id: None,
                    idempotency_key: idempotency_key.clone(),
                    provider_handle: Some(handle),
                }
            }
        };
        sent.insert(idempotency_key.clone(), part);
    }
    let first = sent
        .get(&key)
        .cloned()
        .unwrap_or(rakazo_db::team_chat_posts::SentPart {
            id: None,
            idempotency_key: key.clone(),
            provider_handle: None,
        });
    let caps = capabilities(&scope.provider);
    let permalink = match (
        caps.is_some_and(|caps| caps.message_links),
        first.provider_handle.as_deref(),
    ) {
        (true, Some(handle)) if !handle.is_empty() && !ctx.signal.is_aborted() => {
            match tokio::time::timeout(
                SEND_TIMEOUT,
                sender.message_link(&thread_id, handle, Some(&ctx.run.space_id)),
            )
            .await
            {
                Ok(Ok(link)) => link,
                Ok(Err(error)) => {
                    tracing::warn!(error = %error, "team chat broadcast link failed");
                    None
                }
                Err(_) => None,
            }
        }
        _ => None,
    };
    let mut answer = json!({ "ok": true });
    if let Some(id) = &first.id {
        answer["message_id"] = json!(id);
    }
    if let Some(permalink) = permalink {
        answer["permalink"] = json!(permalink);
    }
    Ok(ToolReply::new(answer))
}

/// The message a link opens: one received in this
/// conversation, or one the bot sent there (TS
/// `linkTarget`). Returns the thread id and handle.
async fn link_target(
    ctx: &RunToolContext,
    scope: &TeamChatScope,
    message_id: Option<&str>,
) -> Result<Option<(String, String)>, ToolError> {
    let mut conn = ctx.deps.pool.acquire().await.map_err(|error| {
        tracing::warn!(error = %error, "team chat pool acquire failed");
        ToolError::Storage
    })?;
    let received = |reference: &rakazo_db::team_chat_posts::ReceivedRef| {
        (
            resolve_messaging_thread_id(
                &scope.conversation_id,
                reference.reply_thread_id.as_deref(),
            ),
            reference.provider_event_id.clone(),
        )
    };
    let Some(message_id) = message_id else {
        // A run the owner started in the app answers no
        // one message: the newest stands in.
        if let Some(waking) = &scope.waking {
            return Ok(Some(received(&rakazo_db::team_chat_posts::ReceivedRef {
                provider_event_id: waking.provider_event_id.clone(),
                reply_thread_id: waking.reply_thread_id.clone(),
            })));
        }
        let newest =
            rakazo_db::team_chat_posts::newest_external(&mut conn, &scope.conversation_db_id)
                .await
                .map_err(storage)?;
        return Ok(newest.as_ref().map(&received));
    };
    let external = rakazo_db::team_chat_posts::external_by_id_or_copy(
        &mut conn,
        &scope.conversation_db_id,
        message_id,
    )
    .await
    .map_err(storage)?;
    if let Some(reference) = &external {
        return Ok(Some(received(reference)));
    }
    let rows = rakazo_db::team_chat_posts::own_sent_messages(
        &mut conn,
        scope,
        &SentFilter {
            message_id: Some(message_id),
            ..SentFilter::default()
        },
    )
    .await
    .map_err(storage)?;
    // A reply named by its chat message opens at its
    // first part.
    let own = rows
        .iter()
        .find(|row| row.id == message_id)
        .or_else(|| rows.last());
    Ok(own.map(|row| (row.thread_id.clone(), row.provider_handle.clone())))
}

async fn message_link(ctx: Arc<RunToolContext>, call: ToolCall) -> Result<ToolReply, ToolError> {
    let Some(message_id) = parse_message_id(&call.args) else {
        return Ok(error_reply("message_id must be a message id."));
    };
    let scope = load_scope(&ctx).await?;
    let links = scope
        .as_ref()
        .is_some_and(|scope| capabilities(&scope.provider).is_some_and(|caps| caps.message_links));
    let (Some(scope), Some(sender)) = (scope, ctx.deps.messaging_sender.clone()) else {
        return Ok(error_reply(
            "Message links are unavailable in this conversation.",
        ));
    };
    if !links {
        return Ok(error_reply(
            "Message links are unavailable in this conversation.",
        ));
    }
    let Some((thread_id, handle)) = link_target(&ctx, &scope, message_id.as_deref()).await? else {
        return Ok(error_reply("No such message in this conversation."));
    };
    if ctx.signal.is_aborted() {
        return Ok(error_reply(CANCELLED_ERROR));
    }
    let outcome = tokio::time::timeout(
        SEND_TIMEOUT,
        sender.message_link(&thread_id, &handle, Some(&ctx.run.space_id)),
    )
    .await;
    match outcome {
        Ok(Ok(Some(permalink))) => Ok(ToolReply::new(json!({
            "ok": true,
            "permalink": permalink,
        }))),
        Ok(Ok(None)) => Ok(error_reply("The chat app has no link for that message.")),
        Ok(Err(error)) => {
            tracing::warn!(error = %error, "team chat message link failed");
            Ok(error_reply("The chat app could not link that message."))
        }
        Err(_) => Ok(error_reply("The chat app could not link that message.")),
    }
}

/// The delete pre-claim checks (TS `deleteMessage`
/// before `claimUnlessClaimed`): argument, scope and
/// platform, who may delete, and that a target exists.
/// The inner `Err` is the refusal text.
async fn delete_gate(
    ctx: &RunToolContext,
    args: &Value,
) -> Result<Result<(TeamChatScope, Option<String>, Mine), &'static str>, ToolError> {
    let Some(message_id) = parse_message_id(args) else {
        return Ok(Err("message_id must be a message id."));
    };
    let scope = load_scope(ctx).await?;
    let supported = scope.as_ref().is_some_and(|scope| {
        capabilities(&scope.provider).is_some_and(|caps| caps.delete_own_message)
    });
    if !supported || ctx.deps.messaging_sender.is_none() {
        return Ok(Err(
            "Deleting messages is unavailable in this conversation.",
        ));
    }
    let scope = scope.expect("supported implies a scope");
    let owner = deletes_any_post(ctx).await?;
    let mine = if owner {
        Mine::Any
    } else {
        let Some(waking) = &scope.waking else {
            return Ok(Err(NOT_YOURS));
        };
        if !waking.addressed() || waking.batch_context.is_some() {
            return Ok(Err(NOT_YOURS));
        }
        Mine::Person(waking.sender_id.clone())
    };
    let mut conn = ctx.deps.pool.acquire().await.map_err(|error| {
        tracing::warn!(error = %error, "team chat pool acquire failed");
        ToolError::Storage
    })?;
    let targets = match delete_targets(&mut conn, &scope, message_id.as_deref(), &mine).await? {
        Ok(targets) => targets,
        Err(()) => return Ok(Err(NOT_YOURS)),
    };
    if targets.is_empty() {
        return Ok(Err("No message you sent in this conversation matches."));
    }
    Ok(Ok((scope, message_id, mine)))
}

fn prepare_delete() -> PrepareFn {
    Arc::new(|ctx: Arc<RunToolContext>, prepared: PreparedCall| {
        Box::pin(async move {
            if replay_head_is(&ctx, "delete_team_chat_message") {
                return Ok(prepared);
            }
            match delete_gate(&ctx, &prepared.args).await? {
                Ok(_) => Ok(prepared),
                Err(text) => Err(ToolError::refused("delete_refused", text)),
            }
        })
    })
}

async fn delete_message(ctx: Arc<RunToolContext>, call: ToolCall) -> Result<ToolReply, ToolError> {
    if ctx.is_subagent_execution(&call.execution_id) {
        return Err(ToolError::Failed(
            "delete_team_chat_message is not available in this run.".to_owned(),
        ));
    }
    let (scope, message_id, mine) = match delete_gate(&ctx, &call.args).await? {
        Ok(gate) => gate,
        Err(text) => return Ok(error_reply(text)),
    };
    let Some(sender) = ctx.deps.messaging_sender.clone() else {
        return Ok(error_reply(
            "Deleting messages is unavailable in this conversation.",
        ));
    };
    let mut conn = ctx.deps.pool.acquire().await.map_err(|error| {
        tracing::warn!(error = %error, "team chat pool acquire failed");
        ToolError::Storage
    })?;
    let targets = match delete_targets(&mut conn, &scope, message_id.as_deref(), &mine).await? {
        Ok(targets) => targets,
        Err(()) => return Ok(error_reply(NOT_YOURS)),
    };
    if targets.is_empty() {
        return Ok(error_reply(
            "No message you sent in this conversation matches.",
        ));
    }
    let mut deleted = 0usize;
    let mut stopped = "Could not delete every part of that message.".to_owned();
    for row in &targets {
        if ctx.signal.is_aborted() {
            stopped = format!("{stopped} {CANCELLED_ERROR}");
            break;
        }
        let outcome = tokio::time::timeout(
            SEND_TIMEOUT,
            sender.delete_message(
                &row.thread_id,
                &row.provider_handle,
                Some(&ctx.run.space_id),
            ),
        )
        .await;
        let removed = match outcome {
            Ok(Ok(removed)) => removed,
            Ok(Err(error)) => {
                tracing::warn!(error = %error, "team chat message not deleted");
                break;
            }
            Err(_) => break,
        };
        if !removed {
            break;
        }
        rakazo_db::team_chat_posts::clear_provider_handle(
            &ctx.deps.pool,
            &row.id,
            &row.provider_handle,
        )
        .await
        .map_err(storage)?;
        deleted += 1;
    }
    if deleted == targets.len() {
        return Ok(ToolReply::new(json!({
            "ok": true,
            "deleted_count": deleted,
        })));
    }
    if deleted > 0 {
        return Ok(ToolReply::new(json!({
            "ok": true,
            "deleted_count": deleted,
            "partial": true,
            "error": stopped,
        })));
    }
    if ctx.signal.is_aborted() {
        return Ok(error_reply(CANCELLED_ERROR));
    }
    Ok(error_reply("The chat app could not delete that message."))
}

/// Register the three team-chat tools (MSG-17).
pub fn register(registrar: &mut ToolRegistrar, _deps: &super::context::ToolDeps) {
    let mut broadcast = ToolSpec::effect(
        "broadcast_team_chat_reply",
        "Post your reply in this thread and in its channel, only when asked to share it there. Then reply NO_RESPONSE unless more is needed.",
        Arc::new(|ctx, call| Box::pin(broadcast_reply(ctx, call))),
    );
    broadcast.input_schema = json!({
        "type": "object",
        "properties": {
            "message": { "type": "string", "minLength": 1, "maxLength": 12000 },
        },
        "required": ["message"],
    });
    broadcast.prepare = Some(prepare_broadcast());
    broadcast.offer = Arc::new(|ctx| {
        if ctx.team_chat_broadcast && !is_background(ctx) {
            Offer::Offered
        } else {
            Offer::Hidden
        }
    });
    registrar.tool(broadcast);

    let mut link = ToolSpec::read_only(
        "get_team_chat_message_link",
        "Link to a message in this conversation. Omit message_id for the one you are answering.",
        Arc::new(|ctx, call| Box::pin(message_link(ctx, call))),
    );
    link.input_schema = json!({
        "type": "object",
        "properties": {
            "message_id": { "type": "string", "minLength": 1, "maxLength": 128 },
        },
    });
    link.offer = Arc::new(|ctx| {
        if ctx.team_chat_links {
            Offer::Offered
        } else {
            Offer::Hidden
        }
    });
    registrar.tool(link);

    let mut delete = ToolSpec::effect(
        "delete_team_chat_message",
        "Delete a message you posted here when the person it was for or your owner asks. Omit message_id for your latest.",
        Arc::new(|ctx, call| Box::pin(delete_message(ctx, call))),
    );
    delete.input_schema = json!({
        "type": "object",
        "properties": {
            "message_id": { "type": "string", "minLength": 1, "maxLength": 128 },
        },
    });
    delete.prepare = Some(prepare_delete());
    delete.offer = Arc::new(|ctx| {
        if ctx.team_chat_delete && !is_background(ctx) {
            Offer::Offered
        } else {
            Offer::Hidden
        }
    });
    registrar.tool(delete);
}
