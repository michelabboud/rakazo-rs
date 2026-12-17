//! `bot email-policy …` (OPS-3, E1–E5): the account's bot
//! email sending policy. TS source:
//! `apps/api/src/cli/bot-email-policy.ts` (there a separate
//! program; unified here). One system transaction: find the
//! account, lock its row, re-read, apply, record the event.

use serde_json::{Map, Value, json};
use sqlx::Row;

use rakazo_db::security_events::{Caller, SecurityEvent};
use rakazo_db::system_tx::{self, Isolation};

use super::args::{EmailPolicyAction, EmailPolicyValue};
use super::{AdminContext, AdminError, AdminOutcome, AdminResult, account};

struct Policy {
    daily_limit: i32,
    replies_enabled: bool,
    recipients: Vec<String>,
}

pub async fn run(
    ctx: &AdminContext,
    action: EmailPolicyAction,
    email: &str,
    value: Option<&EmailPolicyValue>,
) -> Result<AdminOutcome, AdminError> {
    let result = {
        let mut tx = system_tx::begin(&ctx.pool, super::RUN_REASON, Isolation::ReadCommitted)
            .await
            .map_err(|error| ctx.other(&error))?;
        let applied = apply(&mut tx, ctx, action, email, value).await;
        match &applied {
            Ok(_) => {
                tx.commit().await.map_err(|error| ctx.other(&error))?;
                applied
            }
            Err(_) => {
                // Roll back the refused change; a rollback
                // failure replaces the refusal (the error the
                // operator must see and act on first).
                tx.rollback().await.map_err(|error| ctx.other(&error))?;
                applied
            }
        }
    };
    let policy = result?;
    Ok(AdminOutcome {
        result: report(action, policy),
        then_error: None,
    })
}

/// Runs inside the caller's transaction; on success returns
/// the policy to report.
async fn apply(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    ctx: &AdminContext,
    action: EmailPolicyAction,
    email: &str,
    value: Option<&EmailPolicyValue>,
) -> Result<Policy, AdminError> {
    let (user_id, _) = account::by_email(ctx, &mut *tx, email).await?;
    sqlx::query(r#"SELECT id FROM "user" WHERE id = $1 FOR NO KEY UPDATE"#)
        .bind(&user_id)
        .fetch_one(&mut **tx)
        .await
        .map_err(|error| ctx.other(&error))?;
    let row = sqlx::query(
        r#"SELECT email, "botEmailDailyLimit", "botEmailRepliesEnabled",
                  "botEmailAllowedRecipients" FROM "user" WHERE id = $1"#,
    )
    .bind(&user_id)
    .fetch_one(&mut **tx)
    .await
    .map_err(|error| ctx.other(&error))?;
    let stored_email: String = row
        .try_get("email")
        .map_err(|error| ctx.other(&error))?;
    if stored_email.to_lowercase() != email.trim().to_lowercase() {
        return Err(AdminError::Refused(
            "Account email changed while waiting; no policy change was applied".to_owned(),
        ));
    }
    let previous = Policy {
        daily_limit: row
            .try_get("botEmailDailyLimit")
            .map_err(|error| ctx.other(&error))?,
        replies_enabled: row
            .try_get("botEmailRepliesEnabled")
            .map_err(|error| ctx.other(&error))?,
        recipients: row
            .try_get("botEmailAllowedRecipients")
            .map_err(|error| ctx.other(&error))?,
    };

    let mut next_limit = previous.daily_limit;
    let mut next_replies = previous.replies_enabled;
    let mut next_recipients = previous.recipients.clone();
    match (action, value) {
        (EmailPolicyAction::Status, _) => {}
        (EmailPolicyAction::Limit, Some(EmailPolicyValue::Limit(limit))) => {
            next_limit = i32::try_from(*limit).unwrap_or(i32::MAX);
            sqlx::query(r#"UPDATE "user" SET "botEmailDailyLimit" = $2 WHERE id = $1"#)
                .bind(&user_id)
                .bind(next_limit)
                .execute(&mut **tx)
                .await
                .map_err(|error| ctx.other(&error))?;
        }
        (EmailPolicyAction::Replies, Some(EmailPolicyValue::Replies(on))) => {
            next_replies = *on;
            sqlx::query(r#"UPDATE "user" SET "botEmailRepliesEnabled" = $2 WHERE id = $1"#)
                .bind(&user_id)
                .bind(next_replies)
                .execute(&mut **tx)
                .await
                .map_err(|error| ctx.other(&error))?;
        }
        (EmailPolicyAction::Allow, Some(EmailPolicyValue::Recipient(recipient))) => {
            if !next_recipients.contains(recipient) {
                next_recipients.push(recipient.clone());
            }
            sqlx::query(r#"UPDATE "user" SET "botEmailAllowedRecipients" = $2 WHERE id = $1"#)
                .bind(&user_id)
                .bind(&next_recipients)
                .execute(&mut **tx)
                .await
                .map_err(|error| ctx.other(&error))?;
        }
        (EmailPolicyAction::Deny, Some(EmailPolicyValue::Recipient(recipient))) => {
            next_recipients.retain(|existing| existing != recipient);
            sqlx::query(r#"UPDATE "user" SET "botEmailAllowedRecipients" = $2 WHERE id = $1"#)
                .bind(&user_id)
                .bind(&next_recipients)
                .execute(&mut **tx)
                .await
                .map_err(|error| ctx.other(&error))?;
        }
        _ => {
            return Err(AdminError::Refused("missing policy value".to_owned()));
        }
    }
    let policy = Policy {
        daily_limit: next_limit,
        replies_enabled: next_replies,
        recipients: next_recipients,
    };

    if action != EmailPolicyAction::Status {
        let changed = previous.daily_limit != policy.daily_limit
            || previous.replies_enabled != policy.replies_enabled
            || previous.recipients.len() != policy.recipients.len();
        let mut metadata = json!({
            "by": "operator",
            "previousLimit": previous.daily_limit,
            "previousReplies": previous.replies_enabled,
            "limit": policy.daily_limit,
            "replies": policy.replies_enabled,
            "recipientCount": policy.recipients.len(),
            "previousRecipientCount": previous.recipients.len(),
            "change": action.word(),
            "changed": changed,
        });
        if let Some(EmailPolicyValue::Recipient(recipient)) = value {
            metadata["recipient"] = Value::String(recipient.clone());
        }
        let metadata: Map<String, Value> =
            metadata.as_object().cloned().unwrap_or_default();
        let caller = Caller::default();
        rakazo_db::security_events::record_in(
            tx,
            &SecurityEvent::new("bot_email.policy.changed", &caller, &metadata)
                .with_user_space(Some(&user_id), None),
        )
        .await
        .map_err(|error| ctx.other(&error))?;
    }
    Ok(policy)
}

fn report(action: EmailPolicyAction, policy: Policy) -> AdminResult {
    let mut text = format!(
        "Daily recipient allowance: {}\nExternal replies: {}\nApproved recipients: {}",
        policy.daily_limit,
        if policy.replies_enabled { "on" } else { "off" },
        policy.recipients.len(),
    );
    let json = if action == EmailPolicyAction::Status {
        for recipient in &policy.recipients {
            text.push('\n');
            text.push_str(recipient);
        }
        json!({
            "dailyLimit": policy.daily_limit,
            "replies": policy.replies_enabled,
            "recipients": policy.recipients,
        })
    } else {
        json!({
            "dailyLimit": policy.daily_limit,
            "replies": policy.replies_enabled,
            "recipientCount": policy.recipients.len(),
        })
    };
    AdminResult { text, json }
}
