//! Member-message notices (MSG-22): another member's message in
//! a chat is news to everyone else in the Space, as a reply
//! would be. TS source: `run-notifications.ts`
//! `notifyMemberMessage`, called fire-and-forget from
//! `thread-target.ts` after a send the
//! `memberMessageAlerts` gate lets through. Nothing goes to the
//! person who wrote it, and a private chat (one member, who
//! wrote it) tells nobody.

use rakazo_contracts::threads::ChatAlertKind;
use rakazo_core::search_text::display_name;
use rakazo_db::chat_notices::{
    BotNoticeInfo, ChatNotice, ChatNoticeSender, DeliverNoticeInput,
    completion_notification_preview, deliver_chat_notice,
};
use sqlx::{PgPool, Row};

/// TS `notifyMemberMessage`: every other Space member hears
/// about the message unless the chat is muted for them. The
/// sender is the caller's Expo sender; the caller decides the
/// gate (`member_message_alerts`) and does not await this.
#[allow(clippy::too_many_arguments)]
pub async fn notify_member_message<S: ChatNoticeSender>(
    pool: &PgPool,
    encryption_key: &str,
    sender: &S,
    space_id: &str,
    thread_id: &str,
    author_user_id: &str,
    text: &str,
    message_id: Option<&str>,
) -> Result<(), String> {
    let member_rows =
        sqlx::query(r#"SELECT "userId" AS user_id FROM space_members WHERE "spaceId" = $1"#)
            .bind(space_id)
            .fetch_all(pool)
            .await
            .map_err(|error| error.to_string())?;
    let recipients: Vec<String> = member_rows
        .iter()
        .map(|row| row.try_get::<String, _>("user_id").unwrap_or_default())
        .filter(|user_id| user_id != author_user_id)
        .collect();
    if recipients.is_empty() {
        return Ok(());
    }
    // A private chat has one member, who wrote the message:
    // nobody else is told.
    let thread = sqlx::query(
        r#"SELECT b.id AS bot_id, b.name AS bot_name, b."notifyOnFinish" AS notify_on_finish,
                  g.name AS group_name, t."groupId" AS group_id
           FROM threads t
           LEFT JOIN bots b ON b.id = t."botId"
           LEFT JOIN chat_groups g ON g.id = t."groupId"
           WHERE t.id = $1 AND t."spaceId" = $2
             AND t."externalConversationId" IS NULL
             AND t."memberUserId" IS NULL"#,
    )
    .bind(thread_id)
    .bind(space_id)
    .fetch_optional(pool)
    .await
    .map_err(|error| error.to_string())?;
    let Some(thread) = thread else {
        return Ok(());
    };
    let group_id: Option<String> = thread.try_get("group_id").unwrap_or_default();
    let bot_id_from_row: Option<String> = thread.try_get("bot_id").unwrap_or_default();
    let bot_name: Option<String> = thread.try_get("bot_name").unwrap_or_default();
    let notify_on_finish: Option<bool> = thread.try_get("notify_on_finish").unwrap_or_default();
    let group_name: Option<String> = thread.try_get("group_name").unwrap_or_default();
    let group_first_bot = match &group_id {
        Some(group_id) => {
            let row = sqlx::query(
                r#"SELECT "botId" AS bot_id FROM chat_group_members
                   WHERE "groupId" = $1
                   ORDER BY "createdAt" ASC, "botId" ASC LIMIT 1"#,
            )
            .bind(group_id)
            .fetch_optional(pool)
            .await
            .map_err(|error| error.to_string())?;
            row.and_then(|row| row.try_get::<String, _>("bot_id").ok())
        }
        None => None,
    };
    let bot_id = bot_id_from_row.or(group_first_bot);
    let Some(bot_id) = bot_id else {
        return Ok(());
    };
    if group_id.is_none() && !notify_on_finish.unwrap_or(false) {
        return Ok(());
    }
    let chat_name = group_name
        .clone()
        .or_else(|| bot_name.clone())
        .unwrap_or_default();
    let author_name = {
        let row = sqlx::query(r#"SELECT name FROM "user" WHERE id = $1"#)
            .bind(author_user_id)
            .fetch_optional(pool)
            .await
            .map_err(|error| error.to_string())?;
        let name = row
            .and_then(|row| row.try_get::<String, _>("name").ok())
            .unwrap_or_default();
        display_name(&name, "Someone")
    };
    let bot = if group_id.is_some() {
        None
    } else {
        bot_name.map(|name| BotNoticeInfo {
            id: bot_id.clone(),
            name,
        })
    };
    deliver_chat_notice(
        pool,
        encryption_key,
        Some(sender),
        DeliverNoticeInput {
            space_id: space_id.to_owned(),
            recipients,
            notice: ChatNotice {
                // Reads like a reply: new in the chat, nothing
                // to act on.
                kind: ChatAlertKind::Completion,
                title: display_name(&chat_name, "Chat"),
                body: completion_notification_preview(&format!("{author_name}: {text}")),
                bot_id,
                thread_id: thread_id.to_owned(),
                message_id: message_id.map(str::to_owned),
                run_id: None,
            },
            group_id,
            external_conversation_id: None,
            bot,
            retry_on_failure: false,
        },
    )
    .await
}
