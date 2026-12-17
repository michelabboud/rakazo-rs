//! `bot webhook-key <bot-id> [--rotate]` (OPS-3, W1–W4):
//! issue the bot's webhook key when it has none, or replace
//! it on rotate; never print a key it already has. TS
//! sources: `cli/admin/bot-webhook-key.ts` and
//! `storeBotWebhookKey` in
//! `packages/adapters/src/routines/routine-triggers.ts`.
//! The key appears on stdout only (OPS-3 trap).

use serde_json::json;
use sqlx::Row;

use rakazo_db::security_events::{Caller, SecurityEvent};
use rakazo_db::system_tx::{self, Isolation};

use super::{AdminContext, AdminError, AdminOutcome, AdminResult};

struct BotRef {
    space_id: String,
    user_id: String,
}

pub async fn run(
    ctx: &AdminContext,
    bot_id: &str,
    rotate: bool,
) -> Result<AdminOutcome, AdminError> {
    let bot = read_bot(ctx, bot_id).await?;
    let origin = ctx
        .inbound_origin
        .as_deref()
        .or(ctx.api_url.as_deref())
        .unwrap_or("");
    let url = rakazo_contracts::routines::bot_inbound_url(origin, bot_id, "webhook");

    let stored = store(ctx, bot_id, &bot, rotate).await?;
    let Some(key) = stored else {
        if rotate {
            return Err(AdminError::Refused("No bot has that id".to_owned()));
        }
        return Ok(AdminOutcome {
            result: AdminResult {
                text: format!(
                    "{url}\nThis bot already has a webhook key. --rotate replaces it."
                ),
                json: json!({ "botId": bot_id, "url": url, "created": false }),
            },
            then_error: None,
        });
    };

    // The event after the commit: if it cannot be written
    // the key is still printed and the failure goes to
    // stderr with exit 1 (the old key is gone already).
    let then_error = match record_event(ctx, bot_id, &bot).await {
        Ok(()) => None,
        Err(error) => Some(error.redacted_text()),
    };
    Ok(AdminOutcome {
        result: AdminResult {
            text: format!("{url}\n{key}"),
            json: json!({ "botId": bot_id, "url": url, "key": key, "created": true }),
        },
        then_error,
    })
}

async fn read_bot(ctx: &AdminContext, bot_id: &str) -> Result<BotRef, AdminError> {
    let mut tx = system_tx::begin(&ctx.pool, super::RUN_REASON, Isolation::ReadCommitted)
        .await
        .map_err(|error| ctx.other(&error))?;
    let row = sqlx::query(
        r#"SELECT "spaceId", "userId", "archivedAt" FROM bots WHERE id = $1"#,
    )
    .bind(bot_id)
    .fetch_optional(&mut *tx)
    .await
    .map_err(|error| ctx.other(&error))?;
    let bot = match row {
        None => {
            tx.rollback().await.map_err(|error| ctx.other(&error))?;
            return Err(AdminError::Refused("No bot has that id".to_owned()));
        }
        Some(row) => {
            let archived_at: Option<chrono::NaiveDateTime> = row
                .try_get("archivedAt")
                .map_err(|error| ctx.other(&error))?;
            if archived_at.is_some() {
                tx.rollback().await.map_err(|error| ctx.other(&error))?;
                return Err(AdminError::Refused(
                    "That bot is archived; restore it first".to_owned(),
                ));
            }
            BotRef {
                space_id: row
                    .try_get("spaceId")
                    .map_err(|error| ctx.other(&error))?,
                user_id: row
                    .try_get("userId")
                    .map_err(|error| ctx.other(&error))?,
            }
        }
    };
    tx.commit().await.map_err(|error| ctx.other(&error))?;
    Ok(bot)
}

/// The TS `storeBotWebhookKey` transaction: prepare the
/// sealed secret outside, then lock the bot row, check the
/// replace rule, write the secret row with its pointer, and
/// delete the replaced secret. Returns the plaintext key
/// only when this call stored it.
async fn store(
    ctx: &AdminContext,
    bot_id: &str,
    bot: &BotRef,
    rotate: bool,
) -> Result<Option<String>, AdminError> {
    let key = new_webhook_key(ctx)?;
    let secret_id = crate::store_pg::unique_id("secret");
    let ciphertext = match &ctx.encryption_key {
        Some(encryption_key) => {
            rakazo_auth::secret_seal::seal_secret(encryption_key, &secret_id, &key)
        }
        None => key.clone(),
    };
    let now = chrono::Utc::now().naive_utc();

    let mut tx = system_tx::begin(&ctx.pool, super::RUN_REASON, Isolation::ReadCommitted)
        .await
        .map_err(|error| ctx.other(&error))?;
    let row = sqlx::query(r#"SELECT "webhookSecretId" FROM bots WHERE id = $1 FOR UPDATE"#)
        .bind(bot_id)
        .fetch_optional(&mut *tx)
        .await
        .map_err(|error| ctx.other(&error))?;
    let Some(row) = row else {
        tx.rollback().await.map_err(|error| ctx.other(&error))?;
        return Ok(None);
    };
    let previous: Option<String> = row
        .try_get("webhookSecretId")
        .map_err(|error| ctx.other(&error))?;
    if previous.is_some() && !rotate {
        tx.rollback().await.map_err(|error| ctx.other(&error))?;
        return Ok(None);
    }
    sqlx::query(
        r#"INSERT INTO secrets (id, "userId", "spaceId", kind, ciphertext, "createdAt")
           VALUES ($1, $2, $3, 'webhook', $4, $5)"#,
    )
    .bind(&secret_id)
    .bind(&bot.user_id)
    .bind(&bot.space_id)
    .bind(&ciphertext)
    .bind(now)
    .execute(&mut *tx)
    .await
    .map_err(|error| ctx.other(&error))?;
    sqlx::query(
        r#"UPDATE bots SET "webhookSecretId" = $3, "updatedAt" = $4 WHERE id = $1"#,
    )
    .bind(bot_id)
    .bind(&bot.space_id)
    .bind(&secret_id)
    .bind(now)
    .execute(&mut *tx)
    .await
    .map_err(|error| ctx.other(&error))?;
    if let Some(previous_id) = &previous {
        sqlx::query(
            r#"DELETE FROM secrets WHERE id = $1 AND "spaceId" = $2
               AND "userId" = $3 AND kind = 'webhook'"#,
        )
        .bind(previous_id)
        .bind(&bot.space_id)
        .bind(&bot.user_id)
        .execute(&mut *tx)
        .await
        .map_err(|error| ctx.other(&error))?;
    }
    tx.commit().await.map_err(|error| ctx.other(&error))?;
    Ok(Some(key))
}

async fn record_event(
    ctx: &AdminContext,
    bot_id: &str,
    bot: &BotRef,
) -> Result<(), AdminError> {
    let metadata = json!({
        "procedure": "admin.bot.webhookKey",
        "kind": "webhook",
        "botId": bot_id,
        "by": "operator",
    });
    let metadata = metadata.as_object().cloned().unwrap_or_default();
    let caller = Caller::default();
    let mut tx = system_tx::begin(&ctx.pool, super::RUN_REASON, Isolation::ReadCommitted)
        .await
        .map_err(|error| ctx.other(&error))?;
    rakazo_db::security_events::record_in(
        &mut tx,
        &SecurityEvent::new("credential.changed", &caller, &metadata)
            .with_user_space(Some(&bot.user_id), Some(&bot.space_id)),
    )
    .await
    .map_err(|error| ctx.other(&error))?;
    tx.commit().await.map_err(|error| ctx.other(&error))?;
    Ok(())
}

/// Same minting as the bots RPC store (`rpc_bots2`).
fn new_webhook_key(ctx: &AdminContext) -> Result<String, AdminError> {
    rakazo_auth::generate_session_token()
        .map(|token| format!("whsec_{token}"))
        .map_err(|error| ctx.other(&error))
}
