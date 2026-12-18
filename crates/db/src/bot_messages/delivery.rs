//! The delivery transaction body (MSG-27 B12-B20): one
//! attempt of `messageBot` inside the caller's retry loop.

use std::sync::Arc;

use rakazo_auth::content_rows::ContentKeyRing;
use rakazo_core::bot_messages::{BotAddress, is_quiet_peer_update};
use rakazo_contracts::threads_message_blocks::BotMessageIntent;
use serde_json::{Value, json};
use sqlx::{PgPool, Row};

use super::open_request;
use super::{
    BotMessageOutcome, BotMessagesError, BotRunRef, BotSender, CandidateBot, MessageAttempt,
    LoadedSourceContext, MessageBotInput, ReturnFrom, Route, from_reaction,
    post_message_in,
    quiet_reply_nonce, run_turned_to_user_in, space_key, space_takes_work,
};
use crate::system_tx::{Isolation, begin};

#[allow(clippy::too_many_arguments)]
pub(super) async fn message_bot_attempt(
    pool: &PgPool,
    ring: Option<&Arc<ContentKeyRing>>,
    run: &BotRunRef,
    sender: &BotSender,
    input: &MessageBotInput,
    message: &str,
    intent: BotMessageIntent,
    hop: i64,
    target: &CandidateBot,
    route: &Route,
    source_context: &Option<LoadedSourceContext>,
    return_from: Option<ReturnFrom>,
    force_unread: bool,
    lease: Option<(&str, i32)>,
    delivery_key: &Option<String>,
) -> Result<MessageAttempt, BotMessagesError> {
    let key = space_key(ring, &run.space_id);
    let mut tx = begin(pool, "bot message delivery", Isolation::ReadCommitted).await?;
    if !space_takes_work(&mut tx, &run.space_id).await? {
        return Ok(MessageAttempt::Done(BotMessageOutcome::refused(
            "this Space is being deleted",
        )));
    }
    let mut thread_ids = vec![run.thread_id.clone(), route.thread_id.clone()];
    thread_ids.sort();
    thread_ids.dedup();
    for thread_id in &thread_ids {
        sqlx::query("SELECT id FROM threads WHERE id = $1 FOR UPDATE")
            .bind(thread_id)
            .execute(&mut *tx)
            .await?;
    }
    if let Some(delivery_key) = delivery_key {
        let already: Option<String> = sqlx::query_scalar(
            r#"SELECT id FROM messages WHERE "threadId" = $1 AND "clientNonce" = $2"#,
        )
        .bind(&route.thread_id)
        .bind(delivery_key)
        .fetch_optional(&mut *tx)
        .await?;
        if already.is_some() {
            let mut outcome = BotMessageOutcome {
                ok: true,
                error: None,
                bot_id: None,
                name: None,
                delivered: None,
                note: None,
                replayed: true,
            };
            outcome.ok = true;
            return Ok(MessageAttempt::Done(outcome));
        }
    }
    let wanted_statuses: &[&str] = match return_from {
        Some(ReturnFrom::Ended) => &["completed", "failed", "cancelled"],
        Some(ReturnFrom::Waiting) => &["waiting_input"],
        _ => &["running"],
    };
    let still_running: Option<String> = sqlx::query_scalar(
        r#"SELECT id FROM runs
           WHERE id = $1 AND "spaceId" = $2 AND "threadId" = $3 AND "botId" = $4
             AND "userId" = $5 AND status = ANY($6::text[])"#,
    )
    .bind(&run.id)
    .bind(&run.space_id)
    .bind(&run.thread_id)
    .bind(&run.bot_id)
    .bind(&run.user_id)
    .bind(wanted_statuses)
    .fetch_optional(&mut *tx)
    .await?;
    if still_running.is_none() {
        return Ok(MessageAttempt::Done(BotMessageOutcome::refused(
            "source run is no longer active",
        )));
    }
    let still_addressable = sqlx::query(
        r#"SELECT "conversationMode" FROM bots
           WHERE id = $1 AND "spaceId" = $2 AND "archivedAt" IS NULL"#,
    )
    .bind(&target.address.id)
    .bind(&run.space_id)
    .fetch_optional(&mut *tx)
    .await?;
    let Some(still_addressable) = still_addressable else {
        return Ok(MessageAttempt::Done(BotMessageOutcome::refused(&format!(
            "{} is no longer available",
            target.address.name
        ))));
    };
    let still_private =
        still_addressable.try_get::<Option<String>, _>("conversationMode")?.as_deref()
            == Some("private");
    if still_private != route.member_user_id.is_some() {
        return Ok(MessageAttempt::Done(BotMessageOutcome::refused(&format!(
            "{} changed how it keeps chats; try again",
            target.address.name
        ))));
    }

    let has_files = !input.files.is_empty() || input.has_shared_files;
    let intent_wire = rakazo_core::bot_messages::intent_str(intent);
    let mut outbound_block = json!({
        "kind": "bot_message_sent",
        "toBotId": target.address.id,
        "toBotName": target.address.name,
        "text": message,
        "intent": intent_wire,
    });
    if force_unread {
        outbound_block["markUnread"] = json!(true);
    }
    let quiet_source =
        source_context.as_ref().is_some_and(|c| {
            is_quiet_peer_update(c.context.intent, c.replies_to_request)
        });
    let returning_update = return_from.is_none()
        && source_context
            .as_ref()
            .is_some_and(|c| c.context.from_bot_id == target.address.id)
        && source_context.as_ref().is_some_and(|c| c.replies_to_own_update)
        && quiet_source
        && is_quiet_peer_update(Some(intent), false);
    let returning_fyi = intent == BotMessageIntent::Fyi && returning_update;
    let proposed_reply_to = match source_context {
        Some(source)
            if source.context.from_bot_id == target.address.id
                && (intent != BotMessageIntent::Fyi || quiet_source) =>
        {
            source.context.return_to_message_id.clone()
        }
        _ => None,
    };
    let allow_cancelled = return_from == Some(ReturnFrom::Ended);
    let (outbound_id, outbound_seq) = post_message_in(
        &mut tx,
        key.as_ref(),
        &run.space_id,
        &run.thread_id,
        "bot",
        &Value::Array(vec![outbound_block.clone()]),
        Some(&run.bot_id),
        None,
        Some(&run.id),
        None,
        if return_from == Some(ReturnFrom::Running) {
            Some(quiet_reply_nonce(&run.id))
        } else {
            None
        }
        .as_deref(),
        force_unread,
        Some((lease, allow_cancelled)),
    )
    .await?;

    let peer_reply = match &proposed_reply_to {
        Some(reply_id) => {
            sqlx::query(r#"SELECT id, "runId" FROM messages WHERE id = $1 AND "threadId" = $2"#)
                .bind(reply_id)
                .bind(&route.thread_id)
                .fetch_optional(&mut *tx)
                .await?
        }
        None => None,
    };
    let reply_to_peer: Option<String> =
        peer_reply.as_ref().map(|row| row.try_get::<String, _>("id")).transpose()?;
    let peer_run_id: Option<String> = peer_reply
        .as_ref()
        .map(|row| row.try_get::<Option<String>, _>("runId"))
        .transpose()?
        .flatten();
    let peer_source = match (returning_update, &peer_run_id) {
        (true, Some(peer_run_id)) => {
            sqlx::query(
                r#"SELECT m.id, m.blocks, m."replyToMessageId" FROM runs r
                   JOIN messages m ON m.id = r."sourceMessageId"
                   WHERE r.id = $1 AND r."threadId" = $2 AND r."botId" = $3
                     AND r.trigger = 'bot_message' AND m."threadId" = $2"#,
            )
            .bind(peer_run_id)
            .bind(&route.thread_id)
            .bind(&target.address.id)
            .fetch_optional(&mut *tx)
            .await?
        }
        _ => None,
    };
    let request_id: Option<String> = match &peer_source {
        Some(source) => {
            let linked: Option<String> = source.try_get("replyToMessageId")?;
            match linked {
                Some(id) => Some(id),
                None => {
                    let source_id: String = source.try_get("id")?;
                    let stored: Value = source.try_get("blocks")?;
                    open_request::request_behind_initial_fyi_in(
                        &mut tx,
                        ring,
                        &run.space_id,
                        &source_id,
                        &stored,
                        &run.bot_id,
                        &run.thread_id,
                        &target.address.id,
                    )
                    .await?
                }
            }
        }
        None => None,
    };
    let replies_to_request = reply_to_peer.is_some()
        && matches!(
            source_context.as_ref().map(|c| c.context.intent),
            None | Some(None) | Some(Some(BotMessageIntent::Request | BotMessageIntent::Question))
        );
    let repeatable = if returning_update
        && !has_files
        && matches!(intent, BotMessageIntent::Fyi | BotMessageIntent::Status)
    {
        Some((intent, message))
    } else {
        None
    };
    let linked_request = match &request_id {
        Some(id) => {
            open_request::find_open_request_to_in(
                &mut tx,
                ring,
                &run.space_id,
                &route.thread_id,
                &sender.id,
                None,
                Some(id),
                repeatable,
            )
            .await?
        }
        None => open_request::OpenRequest::Unrelated,
    };
    let open_request = if linked_request.is_unrelated()
        && !replies_to_request
        && matches!(intent, BotMessageIntent::Result | BotMessageIntent::Status)
    {
        open_request::find_open_request_to_in(
            &mut tx,
            ring,
            &run.space_id,
            &route.thread_id,
            &sender.id,
            None,
            None,
            None,
        )
        .await?
    } else {
        linked_request
    };
    let inferred_request_id = open_request.found_id().map(str::to_owned);
    let reply_to_message_id = inferred_request_id.clone().or_else(|| reply_to_peer.clone());
    let stop_update_loop = returning_update
        && !has_files
        && inferred_request_id.is_none()
        && !run_turned_to_user_in(
            &mut tx,
            ring,
            &run.space_id,
            run,
            None,
            false,
            Some(100),
        )
        .await?;
    let mark_unread = force_unread || (open_request.is_unknown() && (stop_update_loop || returning_fyi));
    let mut inbound_block = json!({
        "kind": "bot_message_received",
        "fromBotId": sender.id,
        "fromBotName": sender.name,
        "text": message,
        "hop": hop,
        "intent": intent_wire,
        "returnToMessageId": outbound_id,
    });
    if input.has_shared_files {
        inbound_block["hasSharedFiles"] = json!(true);
    }
    if mark_unread {
        inbound_block["markUnread"] = json!(true);
    }
    let mut inbound_blocks: Vec<Value> = vec![inbound_block.clone()];
    inbound_blocks.extend(input.files.iter().cloned());
    let (inbound_id, inbound_seq) = post_message_in(
        &mut tx,
        key.as_ref(),
        &run.space_id,
        &route.thread_id,
        "user",
        &Value::Array(inbound_blocks.clone()),
        None,
        None,
        None,
        reply_to_message_id.as_deref(),
        delivery_key.as_deref(),
        mark_unread,
        None,
    )
    .await?;
    let mut next_run_id: Option<String> = None;
    if !stop_update_loop {
        let in_reply_to = if replies_to_request || inferred_request_id.is_some() {
            Some(rakazo_core::bot_messages::InReplyTo::Request)
        } else if reply_to_peer.is_some() {
            Some(rakazo_core::bot_messages::InReplyTo::Message)
        } else {
            None
        };
        let prompt = rakazo_core::bot_messages::build_bot_message_wake_prompt(
            &BotAddress {
                id: sender.id.clone(),
                name: sender.name.clone(),
                description: None,
            },
            message,
            Some(intent),
            in_reply_to,
            open_request.is_unknown(),
        );
        let created = crate::reactions::create_task_run(
            &mut tx,
            ring,
            &run.space_id,
            &target.address.id,
            &route.thread_id,
            &run.user_id,
            &prompt,
            "bot_message",
            &inbound_id,
            None,
            None,
        )
        .await
        .map_err(from_reaction)?;
        next_run_id = Some(created.clone());
        sqlx::query(r#"UPDATE messages SET "runId" = $1 WHERE id = $2"#)
            .bind(&created)
            .bind(&inbound_id)
            .execute(&mut *tx)
            .await?;
    }
    let target_event_seq = crate::chat_blocks::append_event_with_run_in(
        &mut tx,
        key.as_ref(),
        &run.space_id,
        &route.thread_id,
        &target.address.id,
        next_run_id.as_deref(),
        "thread.message.created",
        json!({
            "messageId": inbound_id,
            "seq": inbound_seq,
            "role": "user",
            "blocks": inbound_blocks,
            "replyToMessageId": reply_to_message_id,
        }),
    )
    .await
    .map_err(BotMessagesError::from)?;
    let mut outbound_payload = json!({
        "messageId": outbound_id,
        "role": "bot",
        "blocks": [outbound_block],
    });
    if force_unread {
        outbound_payload["seq"] = json!(outbound_seq);
    }
    let sender_event_seq = crate::chat_blocks::append_event_with_run_in(
        &mut tx,
        key.as_ref(),
        &run.space_id,
        &run.thread_id,
        &run.bot_id,
        Some(&run.id),
        "thread.message.created",
        outbound_payload,
    )
    .await
    .map_err(BotMessagesError::from)?;
    tx.commit().await?;
    Ok(MessageAttempt::Committed {
        run_id: next_run_id,
        target_event_seq,
        sender_event_seq,
    })
}
