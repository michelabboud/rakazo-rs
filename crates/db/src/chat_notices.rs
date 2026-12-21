//! Chat notices (MSG-22): open-app alerts and phone pushes for
//! chat news, ported from TS `run-notifications.ts`
//! (`deliverChatNotice`, `publishChatAlert`), `expo-push.ts`
//! (`deliver`/`deliverTo` orchestration), `notification-identity.ts`
//! (name only; avatars wait on the PAG-5 image pipeline) and
//! `thread-reads.ts` (`membersSnoozing`).
//!
//! Alerts ride `pg_notify('rakazo_events', …)` on topic
//! `chat-alerts:<userId>` with the alert JSON as the payload
//! string, like `space_changes`. Pushes go through a
//! [`ChatNoticeSender`]; [`ExpoPushSender`] is the Expo-backed
//! one (worker TOOL-8 plugs in beside it later).

use std::collections::HashSet;
use std::sync::Arc;

use chrono::{DateTime, NaiveDateTime, Utc};
use rakazo_adapters::expo_push::{
    EXPO_RECEIPT_DELAY_MS, ExpoClient, ExpoDataInput, ExpoMessageInput, ExpoSend, PushSender,
    build_message, expo_push_data,
};
use rakazo_contracts::markdown_plain::plain_text_from_markdown;
use rakazo_contracts::threads::{ChatAlert, ChatAlertKind, chat_alert_needs_attention};
use rakazo_core::search_text::truncate_plain_text;
use serde_json::json;
use sqlx::{PgPool, Row};

use crate::error::Result;
use crate::organizations;
use crate::push_registrations::{self, PushDevice, token_digest};
use crate::queue::{Job, PgJobQueue};

/// TS `COMPLETION_NOTIFICATION_MAX_CHARS`.
pub const COMPLETION_NOTIFICATION_MAX_CHARS: usize = 180;
const NOTIFY_RECIPIENTS_AT_ONCE: usize = 5;
/// TS `notificationIdentity`'s name cap.
const MAX_SENDER_NAME_CHARS: usize = 100;

/// The notice one chat event raises (TS `NotificationMessage`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChatNotice {
    pub kind: ChatAlertKind,
    pub title: String,
    pub body: String,
    pub bot_id: String,
    pub thread_id: String,
    pub message_id: Option<String>,
    pub run_id: Option<String>,
}

/// The bot a notice speaks as: id and display name. TS also
/// renders an avatar thumbnail (sharp, PAG-5); until that helper
/// lands pushes carry no avatar (recorded MSG-22 deviation).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BotNoticeInfo {
    pub id: String,
    pub name: String,
}

/// TS `notificationIdentity` minus the avatar render.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SenderIdentity {
    pub bot_id: String,
    pub name: String,
}

/// TS `notificationIdentity`: trimmed name capped at 100
/// characters, falling back to "Bot" (TS slices UTF-16 units;
/// chars cannot split a scalar).
pub fn notification_identity_name(bot_id: &str, name: &str) -> SenderIdentity {
    let taken: String = name.trim().chars().take(MAX_SENDER_NAME_CHARS).collect();
    SenderIdentity {
        bot_id: bot_id.to_owned(),
        name: if taken.is_empty() {
            "Bot".to_owned()
        } else {
            taken
        },
    }
}

/// TS `completionNotificationPreview`: Markdown stripped, then
/// truncated so a cut cannot land inside a marker.
pub fn completion_notification_preview(text: &str) -> String {
    truncate_plain_text(
        &plain_text_from_markdown(text),
        COMPLETION_NOTIFICATION_MAX_CHARS,
    )
}

/// One device's push, fully resolved (TS `deliverTo`'s inputs).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PushMessage {
    pub user_id: String,
    pub token: String,
    pub android_sender: bool,
    pub kind: ChatAlertKind,
    pub title: String,
    pub body: String,
    pub badge: Option<i64>,
    pub urgent: bool,
    pub sound: bool,
    pub sender: Option<SenderIdentity>,
    pub bot_id: String,
    pub thread_id: String,
    pub message_id: Option<String>,
    pub run_id: Option<String>,
    pub space_id: String,
    pub group_id: Option<String>,
    /// TS `randomUUID()` per device send; distinguishes this send
    /// from another push for the same thread.
    pub delivery_id: String,
}

/// What one device send decided.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PushOutcome {
    Delivered,
    /// Expo said the device is gone; its token was dropped.
    DeviceGone,
    Failed(String),
}

/// Sends one device's push. Implementations own the transport
/// and any follow-up scheduling (Expo receipts).
pub trait ChatNoticeSender: Send + Sync {
    fn send<'a>(
        &'a self,
        message: &'a PushMessage,
    ) -> crate::account_import::BoxFuture<'a, PushOutcome>;
}

/// Whether any device accepted the push (TS `ExpoPushDelivery`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PushDelivery {
    Delivered,
    Undeliverable,
}

/// Inputs of [`deliver_chat_notice`] (TS `deliverChatNotice`).
#[derive(Debug, Clone)]
pub struct DeliverNoticeInput {
    pub space_id: String,
    pub recipients: Vec<String>,
    pub notice: ChatNotice,
    pub group_id: Option<String>,
    pub external_conversation_id: Option<String>,
    pub bot: Option<BotNoticeInfo>,
    /// TS `retryOnFailure`: a failed send fails the caller
    /// instead of only being logged.
    pub retry_on_failure: bool,
}

fn kind_wire(kind: ChatAlertKind) -> String {
    serde_json::to_value(kind)
        .ok()
        .and_then(|value| value.as_str().map(str::to_owned))
        .unwrap_or_else(|| "completion".to_owned())
}

/// Who among `user_ids` has the chat snoozed right now, so its
/// news can wait for them (TS `membersSnoozing`).
pub async fn members_snoozing(
    pool: &PgPool,
    thread_id: &str,
    user_ids: &[String],
) -> Result<HashSet<String>> {
    if user_ids.is_empty() {
        return Ok(HashSet::new());
    }
    let rows = sqlx::query(
        r#"SELECT "userId" AS user_id FROM thread_reads
           WHERE "threadId" = $1 AND "userId" = ANY($2)
             AND "snoozedUntil" > now()"#,
    )
    .bind(thread_id)
    .bind(user_ids)
    .fetch_all(pool)
    .await?;
    let mut out = HashSet::new();
    for row in rows {
        out.insert(row.try_get::<String, _>("user_id")?);
    }
    Ok(out)
}

/// Publish one open-app alert (TS `publishChatAlert` plus the
/// `chat-alerts:<userId>` topic): never fails the caller.
pub async fn publish_chat_alert(pool: &PgPool, user_id: &str, alert: &ChatAlert) {
    let payload = serde_json::to_string(alert).unwrap_or_default();
    let envelope = json!({
        "topic": format!("chat-alerts:{user_id}"),
        "payload": payload,
    })
    .to_string();
    let notify = sqlx::query("SELECT pg_notify('rakazo_events', $1)")
        .bind(envelope)
        .execute(pool);
    match tokio::time::timeout(crate::error::CHECKOUT_TIMEOUT, notify).await {
        Ok(Ok(_)) => {}
        Ok(Err(error)) => {
            tracing::warn!(class = "notification", error = %error, "chat alert publish failed");
        }
        Err(_elapsed) => {
            tracing::warn!(
                class = "notification",
                timeout_secs = crate::error::CHECKOUT_TIMEOUT.as_secs(),
                "chat alert publish timed out"
            );
        }
    }
}

/// The stored expiry of one session (TS `pushSessionExpiresAt`):
/// `None` means the row is gone, callers tell expiry from
/// deletion.
async fn session_expires_at(pool: &PgPool, session_id: &str) -> Result<Option<DateTime<Utc>>> {
    let row = sqlx::query(r#"SELECT "expiresAt" AS expires_at FROM "session" WHERE id = $1"#)
        .bind(session_id)
        .fetch_optional(pool)
        .await?;
    match row {
        Some(row) => {
            let expires_at: NaiveDateTime = row.try_get("expires_at")?;
            Ok(Some(expires_at.and_utc()))
        }
        None => Ok(None),
    }
}

/// Devices a push may still reach (TS `deliverableTokens`): a
/// token bound to a missing session waits for replacement, an
/// expired session's tokens are ended, and tokens read again so
/// a sign-out during the lookups is not sent to.
async fn deliverable_devices(
    pool: &PgPool,
    encryption_key: &str,
    user_id: &str,
) -> Result<Vec<PushDevice>> {
    let saved = push_registrations::list(pool, encryption_key, user_id).await?;
    let mut live: Vec<bool> = Vec::with_capacity(saved.len());
    for device in &saved {
        if device.session_id.is_empty() {
            live.push(true);
            continue;
        }
        match session_expires_at(pool, &device.session_id).await {
            Ok(Some(expires_at)) if expires_at > Utc::now() => live.push(true),
            Ok(Some(_)) => {
                if let Err(error) =
                    push_registrations::end_session(pool, user_id, &device.session_id, None).await
                {
                    tracing::warn!(class = "notification", error = %error, "push session end failed");
                }
                live.push(false);
            }
            Ok(None) => live.push(false),
            Err(error) => {
                tracing::error!(class = "notification", error = %error, "push session lookup failed");
                live.push(false);
            }
        }
    }
    let current = push_registrations::list(pool, encryption_key, user_id).await?;
    Ok(current
        .into_iter()
        .filter(|now| {
            saved.iter().zip(&live).any(|(row, is_live)| {
                *is_live && row.token == now.token && row.session_id == now.session_id
            })
        })
        .collect())
}

/// Push one notice to every deliverable device of one person
/// (TS `ExpoPushProvider.deliver`): delivered when any device
/// took it; the first failure when none did and one failed;
/// undeliverable when no device remains.
#[allow(clippy::too_many_arguments)]
pub async fn deliver_to_user<S: ChatNoticeSender>(
    pool: &PgPool,
    encryption_key: &str,
    sender: &S,
    user_id: &str,
    notice: &ChatNotice,
    space_id: &str,
    group_id: Option<&str>,
    identity: Option<&SenderIdentity>,
    badge: Option<i64>,
) -> std::result::Result<PushDelivery, String> {
    let devices = deliverable_devices(pool, encryption_key, user_id)
        .await
        .map_err(|error| error.to_string())?;
    let urgent = chat_alert_needs_attention(notice.kind);
    let sound = if urgent && !devices.is_empty() {
        match crate::account_preferences::load_account(pool, user_id).await {
            Ok(account) => account.is_some_and(|account| account.notification_sounds),
            Err(error) => {
                tracing::error!(class = "notification", error = %error, "read notification sound preference");
                false
            }
        }
    } else {
        false
    };
    let mut delivered = false;
    let mut first_failure: Option<String> = None;
    for device in &devices {
        let message = PushMessage {
            user_id: user_id.to_owned(),
            token: device.token.clone(),
            android_sender: device.android_sender,
            kind: notice.kind,
            title: notice.title.clone(),
            body: notice.body.clone(),
            badge,
            urgent,
            sound,
            sender: identity.cloned(),
            bot_id: notice.bot_id.clone(),
            thread_id: notice.thread_id.clone(),
            message_id: notice.message_id.clone(),
            run_id: notice.run_id.clone(),
            space_id: space_id.to_owned(),
            group_id: group_id.map(str::to_owned),
            delivery_id: new_uuid(),
        };
        match sender.send(&message).await {
            PushOutcome::Delivered => delivered = true,
            PushOutcome::DeviceGone => {
                if let Err(error) =
                    push_registrations::remove(pool, user_id, Some(&device.digest)).await
                {
                    tracing::warn!(class = "notification", error = %error, token_digest = %device.digest, "gone push token removal failed");
                }
            }
            PushOutcome::Failed(message) => match &first_failure {
                None => first_failure = Some(message),
                Some(_) => {
                    tracing::error!(class = "notification", error = %message, token_digest = %device.digest, "expo push device delivery failed")
                }
            },
        }
    }
    if delivered {
        return Ok(PushDelivery::Delivered);
    }
    match first_failure {
        Some(failure) => Err(failure),
        None => Ok(PushDelivery::Undeliverable),
    }
}

/// Alerts open apps and pushes to each recipient's devices, with
/// their own unread count (TS `deliverChatNotice`). News in a
/// chat waits for whoever snoozed it; questions, takeovers and
/// failures still reach their person. Recipients are handled a
/// few at a time so a large Space does not take the whole pool.
pub async fn deliver_chat_notice<S: ChatNoticeSender>(
    pool: &PgPool,
    encryption_key: &str,
    sender: Option<&S>,
    input: DeliverNoticeInput,
) -> std::result::Result<(), String> {
    let DeliverNoticeInput {
        space_id,
        recipients,
        mut notice,
        group_id,
        external_conversation_id,
        bot,
        retry_on_failure,
    } = input;
    // Team-chat runs live on an external conversation thread; the
    // mobile push route opens the bot's own chat, where this
    // message ID cannot be resolved.
    if external_conversation_id.is_some() {
        notice.message_id = None;
    }
    let snoozing = if notice.kind == ChatAlertKind::Completion {
        match members_snoozing(pool, &notice.thread_id, &recipients).await {
            Ok(snoozing) => snoozing,
            Err(error) => {
                // A retried delivery waits for the answer; otherwise
                // everyone hears, rather than no one.
                if retry_on_failure {
                    return Err(error.to_string());
                }
                tracing::error!(class = "notification", error = %error, "snoozed chat lookup");
                HashSet::new()
            }
        }
    } else {
        HashSet::new()
    };
    let recipients: Vec<String> = recipients
        .into_iter()
        .filter(|user_id| !snoozing.contains(user_id))
        .collect();
    for user_id in &recipients {
        let alert = ChatAlert {
            kind: notice.kind,
            title: truncate_plain_text(&notice.title, COMPLETION_NOTIFICATION_MAX_CHARS),
            body: truncate_plain_text(&notice.body, COMPLETION_NOTIFICATION_MAX_CHARS),
            space_id: space_id.clone(),
            bot_id: notice.bot_id.clone(),
            thread_id: notice.thread_id.clone(),
            group_id: group_id.clone(),
            // Only a question goes to that page: it answers asks,
            // and only the run's own person sees it.
            external_conversation_id: if external_conversation_id.is_some()
                && notice.kind == ChatAlertKind::Help
            {
                external_conversation_id.clone()
            } else {
                None
            },
        };
        publish_chat_alert(pool, user_id, &alert).await;
    }
    let Some(sender) = sender else {
        return Ok(());
    };
    if recipients.is_empty() {
        return Ok(());
    }
    let identity = bot
        .as_ref()
        .map(|bot| notification_identity_name(&bot.id, &bot.name));
    let mut first_error: Option<String> = None;
    for batch in recipients.chunks(NOTIFY_RECIPIENTS_AT_ONCE) {
        for user_id in batch {
            // The icon shows what the inbox shows: unread chats
            // across the user's Spaces. Without a count the push
            // leaves the badge as it is.
            let badge = match pool.acquire().await {
                Ok(mut conn) => {
                    match organizations::count_unread_inbox_chats(&mut conn, user_id, &space_id)
                        .await
                    {
                        Ok(count) => Some(count),
                        Err(error) => {
                            tracing::error!(class = "notification", ?error, "unread chat count");
                            None
                        }
                    }
                }
                Err(error) => {
                    tracing::error!(class = "notification", error = %error, "unread chat count");
                    None
                }
            };
            if let Err(error) = deliver_to_user(
                pool,
                encryption_key,
                sender,
                user_id,
                &notice,
                &space_id,
                group_id.as_deref(),
                identity.as_ref(),
                badge,
            )
            .await
            {
                tracing::error!(class = "notification", error = %error, "run notification");
                if first_error.is_none() {
                    first_error = Some(error);
                }
            }
        }
    }
    match (first_error, retry_on_failure) {
        (Some(error), true) => Err(error),
        _ => Ok(()),
    }
}

/// The Expo-backed sender (TS `ExpoPushProvider` over one
/// device): builds the wire payload, reads the ticket, and
/// schedules the receipt check 15 minutes out. A failed
/// schedule is logged, never failed to the caller.
pub struct ExpoPushSender {
    client: ExpoClient,
    queue: Arc<PgJobQueue>,
}

impl ExpoPushSender {
    pub fn new(client: ExpoClient, queue: Arc<PgJobQueue>) -> Self {
        Self { client, queue }
    }

    async fn schedule_receipt_check(&self, message: &PushMessage, ticket_id: &str) {
        let job = Job {
            name: "push.receipt".to_owned(),
            payload: json!({
                "userId": message.user_id,
                "ticketId": ticket_id,
                "tokenDigest": token_digest(&message.token),
            }),
            queue_name: None,
            available_at: Some(Utc::now() + chrono::Duration::milliseconds(EXPO_RECEIPT_DELAY_MS)),
            max_attempts: Some(8),
            replace_key: None,
        };
        if let Err(error) = self.queue.enqueue(&job).await {
            tracing::error!(class = "notification", error = %error, "expo push receipt enqueue");
        }
    }
}

impl ChatNoticeSender for ExpoPushSender {
    fn send<'a>(
        &'a self,
        message: &'a PushMessage,
    ) -> crate::account_import::BoxFuture<'a, PushOutcome> {
        Box::pin(async move {
            let data = expo_push_data(&ExpoDataInput {
                kind: kind_wire(message.kind),
                sender: message.sender.as_ref().map(|sender| PushSender {
                    bot_id: sender.bot_id.clone(),
                    name: sender.name.clone(),
                }),
                bot_id: message.bot_id.clone(),
                thread_id: message.thread_id.clone(),
                message_id: message.message_id.clone(),
                run_id: message.run_id.clone(),
                delivery_id: message.delivery_id.clone(),
                space_id: message.space_id.clone(),
                group_id: message.group_id.clone(),
            });
            let payload = build_message(&ExpoMessageInput {
                token: message.token.clone(),
                android_sender: message.android_sender,
                title: message.title.clone(),
                body: message.body.clone(),
                badge: message.badge,
                thread_id: message.thread_id.clone(),
                urgent: message.urgent,
                sound: message.sound,
                has_sender: message.sender.is_some(),
                data,
            });
            match self.client.send_one(&payload).await {
                ExpoSend::Delivered { ticket_id } => {
                    if let Some(ticket_id) = ticket_id {
                        self.schedule_receipt_check(message, &ticket_id).await;
                    }
                    PushOutcome::Delivered
                }
                ExpoSend::DeviceNotRegistered => PushOutcome::DeviceGone,
                ExpoSend::Failed(failure) => PushOutcome::Failed(failure),
            }
        })
    }
}

fn new_uuid() -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    static FALLBACK_COUNTER: AtomicU64 = AtomicU64::new(0);
    let mut bytes = [0u8; 16];
    if getrandom::fill(&mut bytes).is_err() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos() as u64)
            .unwrap_or(0);
        let tick = FALLBACK_COUNTER.fetch_add(0x9e37_79b9_7f4a_7c15, Ordering::Relaxed);
        bytes = (nanos ^ tick)
            .to_le_bytes()
            .repeat(2)
            .try_into()
            .unwrap_or([0u8; 16]);
    }
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    format!(
        "{:02x}{:02x}{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        bytes[0],
        bytes[1],
        bytes[2],
        bytes[3],
        bytes[4],
        bytes[5],
        bytes[6],
        bytes[7],
        bytes[8],
        bytes[9],
        bytes[10],
        bytes[11],
        bytes[12],
        bytes[13],
        bytes[14],
        bytes[15]
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identity_name_trims_caps_and_falls_back() {
        assert_eq!(
            notification_identity_name("b1", "  Helper  ").name,
            "Helper"
        );
        assert_eq!(notification_identity_name("b1", "   ").name, "Bot");
        assert_eq!(notification_identity_name("b1", "").bot_id, "b1");
        let long = "x".repeat(150);
        assert_eq!(
            notification_identity_name("b1", &long).name.chars().count(),
            100
        );
    }

    #[test]
    fn preview_strips_markdown_then_truncates() {
        assert_eq!(
            completion_notification_preview("**hello** world"),
            "hello world"
        );
        let long = format!("**{}**", "y".repeat(300));
        assert!(completion_notification_preview(&long).chars().count() <= 180);
    }

    #[test]
    fn kind_wire_names_match_the_alert_schema() {
        assert_eq!(kind_wire(ChatAlertKind::Completion), "completion");
        assert_eq!(kind_wire(ChatAlertKind::Failure), "failure");
        assert_eq!(kind_wire(ChatAlertKind::Help), "help");
        assert_eq!(kind_wire(ChatAlertKind::Takeover), "takeover");
    }
}
