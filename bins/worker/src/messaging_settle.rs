//! MSG-11 F14: the backup settle job for a direct
//! message whose files were still downloading when its
//! process stopped (TS `settleInboundMessage` in
//! adapters `messaging/intake/settle-inbound.ts`, wired
//! in `background-job-handlers.ts`): posts the message
//! with the files that were stored, marks every other
//! one with why it is missing, wakes the bot unless a
//! stop quieted it, tells the sender once, then makes
//! the sender's waiting followers due. While the Space
//! is paused the job is put back without using an
//! attempt (F13).

use std::collections::HashMap;
use std::sync::Arc;

use sha2::{Digest, Sha256};
use sqlx::{PgPool, Row};

use rakazo_auth::content_rows::ContentKeyRing;
use rakazo_contracts::threads::{SendArtifactRef, attachment_block, prompt_text_for_attachments};
use rakazo_contracts::threads_attachments::ATTACHMENT_MAX_COUNT;
use rakazo_core::inbound_files::{
    FILES_NOT_RECEIVED_BODY, files_not_received_key, inbound_attachment_refusal,
    messaging_attachment_nonce, messaging_message_nonce, settle_job_key, settle_queue,
    unavailable_file_line,
};
use rakazo_db::Job;
use rakazo_db::chat_blocks;
use rakazo_db::messaging_accounts::linked_chat_thread;
use rakazo_db::messaging_outbound::{Lane, MessagingOutboundRepository, NewOutboundRow};
use rakazo_db::messaging_turns::{TurnError, TurnInput, append_turn};
use rakazo_db::queue_order::{open_settle_text, release_followers_in, stopped_since};
use rakazo_db::space_hold;

use crate::dispatch::{HandlerOutcome, JobHandler};

/// The backup settle task (TS `messaging.inbound_settle`).
pub const SETTLE_TASK: &str = "messaging.inbound_settle";

/// One file of a settle payload (TS `attachments` items;
/// mirrors `rakazo_api::messaging_intake::SettleAttachment`).
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct SettleAttachment {
    pub name: String,
    #[serde(rename = "mimeType")]
    pub mime_type: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub size: Option<i64>,
}

/// The backup settle job's payload (TS
/// `messaging.inbound_settle`; mirrors
/// `rakazo_api::messaging_intake::SettlePayload`).
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct SettlePayload {
    pub provider: String,
    pub handle: String,
    #[serde(rename = "identityId")]
    pub identity_id: String,
    #[serde(rename = "spaceId")]
    pub space_id: String,
    #[serde(rename = "botId")]
    pub bot_id: String,
    #[serde(rename = "receivedAt")]
    pub received_at: i64,
    pub text: String,
    #[serde(default)]
    pub attachments: Vec<SettleAttachment>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub follower: Option<bool>,
}

/// The job handler: a paused Space holds the job (F13);
/// a settled message releases its followers (F10's
/// other half); failures retry by the job's attempts.
pub fn settle_handler(pool: PgPool, ring: Option<Arc<ContentKeyRing>>) -> JobHandler {
    Arc::new(move |_ctx, job| {
        let pool = pool.clone();
        let ring = ring.clone();
        Box::pin(async move {
            let raw = if job.payload.get("provider").is_some() {
                &job.payload
            } else {
                job.payload.get("json").unwrap_or(&job.payload)
            };
            let payload: SettlePayload = match serde_json::from_value(raw.clone()) {
                Ok(payload) => payload,
                Err(_) => return Ok(HandlerOutcome::Ack),
            };
            if let Some(delay) = space_hold::paused_hold_secs(&pool, Some(&payload.space_id))
                .await
                .map_err(|error| error.to_string())?
            {
                return Ok(HandlerOutcome::Hold { delay_secs: delay });
            }
            settle_message(&pool, ring.as_ref(), &payload).await?;
            // The sender's jobs that waited only for this
            // one are due now.
            let mut tx = pool.begin().await.map_err(|error| error.to_string())?;
            release_followers_in(
                &mut tx,
                &settle_queue(&payload.identity_id),
                Some(&settle_job_key(&payload.provider, &payload.handle)),
            )
            .await
            .map_err(|error| error.to_string())?;
            tx.commit().await.map_err(|error| error.to_string())?;
            Ok(HandlerOutcome::Ack)
        })
    })
}

struct IdentityBits {
    user_id: String,
    space_id: String,
    bot_id: String,
}

struct ThreadBits {
    id: String,
    member_user_id: Option<String>,
}

#[derive(sqlx::FromRow)]
struct StoredArtifact {
    id: String,
    name: String,
    #[sqlx(rename = "mimeType")]
    mime_type: String,
    size: i32,
    #[sqlx(rename = "clientNonce")]
    client_nonce: Option<String>,
    #[sqlx(rename = "memberUserId")]
    member_user_id: Option<String>,
}

/// The routine delivery nonce for this message (TS
/// `inboundDeliveryClientNonce("messaging", botId,
/// "<provider>:<handle>")`): a hash, so the key's shape
/// never leaks into the nonce.
fn routine_delivery_nonce(bot_id: &str, provider: &str, handle: &str) -> String {
    let key = format!("{provider}:{handle}");
    let digest = Sha256::digest(key.as_bytes());
    format!(
        "messaging:{bot_id}:{}",
        rakazo_adapters::messaging_rest::base64url_encode(&digest)
    )
}

async fn settle_message(
    pool: &PgPool,
    ring: Option<&Arc<ContentKeyRing>>,
    payload: &SettlePayload,
) -> Result<(), String> {
    let identity_row = sqlx::query(
        r#"SELECT "userId", "spaceId", "botId" FROM messaging_identities WHERE id = $1"#,
    )
    .bind(&payload.identity_id)
    .fetch_optional(pool)
    .await
    .map_err(|error| error.to_string())?;
    let identity = identity_row.map(|row| IdentityBits {
        user_id: row.try_get("userId").unwrap_or_default(),
        space_id: row.try_get("spaceId").unwrap_or_default(),
        bot_id: row.try_get("botId").unwrap_or_default(),
    });
    let Some(identity) = identity else {
        // Unlinked since: nobody to deliver to.
        return Ok(());
    };
    let deactivated: bool = sqlx::query_scalar(
        r#"SELECT EXISTS (SELECT 1 FROM "user" WHERE id = $1 AND "deactivatedAt" IS NOT NULL)"#,
    )
    .bind(&identity.user_id)
    .fetch_one(pool)
    .await
    .map_err(|error| error.to_string())?;
    if deactivated {
        return Ok(());
    }
    // Re-linked to another bot since it arrived: it was
    // not written to this one.
    if identity.space_id != payload.space_id || identity.bot_id != payload.bot_id {
        tracing::info!(reason = "sender re-linked", "messaging inbound dropped");
        return Ok(());
    }
    let Some(thread_id) = linked_chat_thread(
        pool,
        &identity.space_id,
        &identity.user_id,
        &identity.bot_id,
    )
    .await
    .map_err(|error| error.to_string())?
    else {
        return Ok(());
    };
    let text = open_settle_text(
        ring,
        &identity.space_id,
        &payload.provider,
        &payload.handle,
        &payload.identity_id,
        &payload.text,
    )
    .map_err(|error| error.to_string())?;
    let initial = thread_bits(pool, &thread_id).await?;
    deliver(pool, ring, payload, &identity, &initial, &text, true).await
}

async fn thread_bits(pool: &PgPool, thread_id: &str) -> Result<ThreadBits, String> {
    let row = sqlx::query(r#"SELECT "memberUserId" FROM threads WHERE id = $1"#)
        .bind(thread_id)
        .fetch_optional(pool)
        .await
        .map_err(|error| error.to_string())?;
    Ok(ThreadBits {
        id: thread_id.to_owned(),
        member_user_id: row.and_then(|row| {
            row.try_get::<Option<String>, _>("memberUserId")
                .ok()
                .flatten()
        }),
    })
}

fn deliver<'a>(
    pool: &'a PgPool,
    ring: Option<&'a Arc<ContentKeyRing>>,
    payload: &'a SettlePayload,
    identity: &'a IdentityBits,
    thread: &'a ThreadBits,
    text: &'a str,
    allow_retry: bool,
) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), String>> + Send + 'a>> {
    Box::pin(async move {
        let provider = &payload.provider;
        let handle = &payload.handle;
        // Files past the cap were never downloaded, so only
        // those before it can have been stored.
        let nonces: Vec<String> = (0..payload.attachments.len().min(ATTACHMENT_MAX_COUNT))
            .map(|index| messaging_attachment_nonce(provider, handle, index))
            .collect();
        let stored_rows: Vec<StoredArtifact> = sqlx::query_as(
            r#"SELECT id, name, "mimeType", size, "clientNonce", "memberUserId" FROM artifacts
           WHERE "spaceId" = $1 AND "userId" = $2 AND "botId" = $3 AND "groupId" IS NULL
             AND "clientNonce" = ANY($4)"#,
        )
        .bind(&identity.space_id)
        .bind(&identity.user_id)
        .bind(&identity.bot_id)
        .bind(&nonces)
        .fetch_all(pool)
        .await
        .map_err(|error| error.to_string())?;
        let by_nonce: HashMap<String, &StoredArtifact> = stored_rows
            .iter()
            .filter_map(|row| row.client_nonce.as_deref().map(|n| (n.to_owned(), row)))
            .collect();
        // A file stored before the bot switched chats keeps
        // its first audience, as an upload does.
        let fits = |artifact: Option<&StoredArtifact>| {
            artifact.is_some_and(|a| a.member_user_id == thread.member_user_id)
        };
        let mut refs: Vec<SendArtifactRef> = Vec::new();
        for nonce in &nonces {
            if let Some(row) = by_nonce.get(nonce)
                && row.member_user_id == thread.member_user_id
            {
                refs.push(SendArtifactRef {
                    id: row.id.clone(),
                    name: row.name.clone(),
                    mime_type: row.mime_type.clone(),
                    size: i64::from(row.size),
                    transcript: None,
                });
            }
        }
        let max_bytes = upload_limit();
        let mut missing: Vec<String> = Vec::new();
        for (index, attachment) in payload.attachments.iter().enumerate() {
            let nonce = nonces.get(index);
            let artifact = nonce.and_then(|n| by_nonce.get(n).copied());
            if fits(artifact) {
                continue;
            }
            let reason: &str = if artifact.is_some() {
                "chat changed"
            } else if nonce.is_some() {
                inbound_attachment_refusal(
                    &attachment.name,
                    &attachment.mime_type,
                    attachment.size,
                    max_bytes,
                )
                .unwrap_or("not received")
            } else {
                "not received"
            };
            missing.push(unavailable_file_line(&attachment.name, Some(reason)));
        }

        // Already landed, from a message routine under its
        // own nonce or an earlier delivery in the chat that
        // was current then: a mode switch since moves the
        // chat, not the message.
        let message_nonce = messaging_message_nonce(provider, handle);
        let routine_nonce = routine_delivery_nonce(&identity.bot_id, provider, handle);
        let landed: bool = sqlx::query_scalar(
            r#"SELECT EXISTS (
             SELECT 1 FROM messages m JOIN threads t ON t.id = m."threadId"
             WHERE m."clientNonce" = ANY($1)
               AND (t."botId" = $2 OR (t."memberBotId" = $2 AND t."memberUserId" = $3))
               AND NOT (m."threadId" = $4 AND m."clientNonce" = $5))"#,
        )
        .bind(&[message_nonce.clone(), routine_nonce])
        .bind(&identity.bot_id)
        .bind(&identity.user_id)
        .bind(&thread.id)
        .bind(&message_nonce)
        .fetch_one(pool)
        .await
        .map_err(|error| error.to_string())?;
        if !landed {
            let quiet = stopped_since(pool, &payload.identity_id, payload.received_at)
                .await
                .map_err(|error| error.to_string())?;
            let body = std::iter::once(text.to_owned())
                .chain(missing.iter().cloned())
                .filter(|part| !part.is_empty())
                .collect::<Vec<_>>()
                .join("\n");
            let mut blocks: Vec<serde_json::Value> = Vec::new();
            if !body.is_empty() {
                blocks.push(serde_json::json!({ "kind": "text", "text": body }));
            }
            for reference in &refs {
                blocks.push(serde_json::to_value(attachment_block(reference)).unwrap_or_default());
            }
            let prompt = prompt_text_for_attachments(Some(&body), &refs);
            let turn = append_turn(
                pool,
                ring,
                TurnInput {
                    space_id: &identity.space_id,
                    thread_id: &thread.id,
                    bot_id: &identity.bot_id,
                    user_id: &identity.user_id,
                    blocks: serde_json::Value::Array(blocks),
                    prompt: &prompt,
                    trigger: "messaging",
                    client_nonce: Some(&message_nonce),
                    create_run: !quiet,
                    allow_parallel_run: false,
                    link_message_to_run: false,
                    model_pin: None,
                    from_group: false,
                    channel_id: None,
                    linked_chat_claim: true,
                    cross_space_sender_bot_id: None,
                    team_chat_claim: None,
                },
            )
            .await;
            match turn {
                Ok(turn) => {
                    if let Some(seq) = turn.event_seq {
                        chat_blocks::notify_thread(pool, &thread.id, seq).await;
                    }
                    if let Some(run_id) = &turn.run_id
                        && !quiet
                    {
                        chat_blocks::wake_run(pool, run_id).await;
                    }
                }
                Err(TurnError::ChatMoved) if allow_retry => {
                    // Moved chat: once more, in the current chat.
                    let moved = linked_chat_thread(
                        pool,
                        &identity.space_id,
                        &identity.user_id,
                        &identity.bot_id,
                    )
                    .await
                    .map_err(|error| error.to_string())?;
                    if let Some(moved_id) = moved.filter(|moved| *moved != thread.id) {
                        let moved_thread = thread_bits(pool, &moved_id).await?;
                        return deliver(pool, ring, payload, identity, &moved_thread, text, false)
                            .await;
                    }
                    return Err("owner chat moved".into());
                }
                Err(TurnError::SpaceDeleting) => {
                    // A Space being deleted takes no messages;
                    // retrying would only fail again.
                    tracing::info!(reason = "space being deleted", "messaging inbound dropped");
                    return Ok(());
                }
                Err(error) => return Err(format!("{error:?}")),
            }
        }
        if !missing.is_empty() {
            record_files_not_received(pool, identity, payload).await?;
        }
        Ok(())
    })
}

/// The one files-not-received reply, recorded with its
/// backup send jobs (TS `delivery.record`).
async fn record_files_not_received(
    pool: &PgPool,
    identity: &IdentityBits,
    payload: &SettlePayload,
) -> Result<(), String> {
    let repo = MessagingOutboundRepository::new(pool.clone());
    let mut tx = pool.begin().await.map_err(|error| error.to_string())?;
    let created = repo
        .record_in(
            &mut tx,
            &Lane::Dm(payload.identity_id.clone()),
            &[NewOutboundRow {
                id: chat_blocks::new_id("outbound"),
                idempotency_key: files_not_received_key(&payload.provider, &payload.handle),
                kind: "dm".to_owned(),
                identity_id: Some(payload.identity_id.clone()),
                thread_id: None,
                body: FILES_NOT_RECEIVED_BODY.to_owned(),
                source_message_id: None,
            }],
            false,
        )
        .await
        .map_err(|error| error.to_string())?;
    for id in &created {
        rakazo_db::PgJobQueue::enqueue_in(
            &mut tx,
            &Job {
                name: "messaging.send".to_owned(),
                payload: serde_json::json!({ "outboundId": id }),
                queue_name: None,
                available_at: None,
                max_attempts: Some(rakazo_db::messaging_outbound::SEND_MAX_ATTEMPTS),
                replace_key: Some(rakazo_db::messaging_outbound::send_job_key(id)),
            },
        )
        .await
        .map_err(|error| error.to_string())?;
    }
    tx.commit().await.map_err(|error| error.to_string())?;
    let _ = identity;
    Ok(())
}

fn upload_limit() -> usize {
    rakazo_core::attachments::upload_limit_from_env(
        std::env::var("MAX_UPLOAD_SIZE_MB").ok().as_deref(),
    )
    .unwrap_or(rakazo_contracts::threads_attachments::ATTACHMENT_MAX_BYTES)
}
