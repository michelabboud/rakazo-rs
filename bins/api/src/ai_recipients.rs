//! The consent recipient collector (ACC-7): which services may
//! receive this person's data, gathered source by source.
//! TS source: apps/api/src/account/ai-consent.ts (`aiConsentStatus`).
//!
//! Sources connect as their areas land on Postgres. The cloud
//! agents, image-connection and page-revision sources have no
//! Postgres rows yet, so they contribute nothing and `status` logs
//! their names once — an incomplete list stays visible, never
//! silent. Credit-funded deployment models need the billing area;
//! until it lands, hosted deployment models are not runnable here
//! and the speech allowance is unlimited, exactly the no-plan
//! answers.

use std::collections::HashMap;
use std::sync::Once;

use serde_json::Value;
use sqlx::PgConnection;

use rakazo_adapters::ai_recipient::ai_recipient;
use rakazo_contracts::account::{AiConsentQuery, AiDataUse, AiRecipient, VoiceOperation};
use rakazo_contracts::models::{canonical_pi_provider_id, stored_pi_provider_ids};
use rakazo_contracts::spaces::{SettingsScope, SpaceSetting};
use rakazo_db::ai_consent;
use rakazo_db::settings_scope::settings_target;

use crate::rpc::RpcError;

mod models;
mod voice_memory;

/// One found recipient mention, before consent state (K4).
pub(crate) struct Found {
    pub provider: String,
    pub data_use: &'static str,
    pub base_url: Option<String>,
    pub optional: bool,
}

/// What every source needs: the caller, the asked query, the
/// resolved thread target and the deployment readings.
pub(crate) struct ListContext {
    pub user_id: String,
    pub space_id: String,
    pub query: AiConsentQuery,
    pub uses: Vec<AiDataUse>,
    pub models_enabled: bool,
    pub target_bot_ids: Option<Vec<String>>,
    pub encryption_key: Option<String>,
}

/// One recipient source (plan step 3): models, voice, memory,
/// cloud agents, page.
pub(crate) trait RecipientSource: Send + Sync {
    fn name(&self) -> &'static str;
    fn recipients<'a>(
        &'a self,
        tx: &'a mut PgConnection,
        ctx: &'a ListContext,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = Result<Vec<Found>, RpcError>> + Send + 'a>,
    >;
}

fn storage_error(error: &str) -> RpcError {
    tracing::error!("ai consent recipients failed: {error}");
    RpcError {
        code: "INTERNAL_SERVER_ERROR",
        message: "Account storage failed".into(),
        status: 500,
    }
}

fn not_found() -> RpcError {
    RpcError {
        code: "NOT_FOUND",
        message: "Resource not found".into(),
        status: 404,
    }
}

fn log_missing_once() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        tracing::warn!(
            missing = "cloud agents, image connection, page revisions",
            "aiConsent status is incomplete: sources not connected yet"
        );
    });
}

pub(crate) fn env_trimmed(name: &str) -> Option<String> {
    std::env::var(name)
        .ok()
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
}

/// TS `usableModelId`: trimmed, empty/`null`/`undefined` unusable.
fn usable_model_id(value: Option<&str>) -> Option<String> {
    let trimmed = value?.trim();
    if trimmed.is_empty() || trimmed == "null" || trimmed == "undefined" {
        None
    } else {
        Some(trimmed.to_owned())
    }
}

/// Open one sealed secret with the deployment key; an unreadable
/// secret discloses its provider without an address, never an error.
async fn open_secret(ctx: &ListContext, secret_id: &str, ciphertext: &str) -> Option<String> {
    let key = ctx.encryption_key.clone()?;
    let id = secret_id.to_owned();
    let stored = ciphertext.to_owned();
    tokio::task::spawn_blocking(move || {
        rakazo_auth::secret_seal::open_secret(&key, &id, &stored).ok()
    })
    .await
    .ok()
    .flatten()
}

/// TS `baseUrlOf`: only an openai-compatible secret's parseable
/// base URL discloses an endpoint.
fn base_url_of(plaintext: &str) -> Option<String> {
    let secret: Value = serde_json::from_str(plaintext.trim()).ok()?;
    if secret.get("kind")?.as_str()? != "openai_compatible" {
        return None;
    }
    let url = secret.get("baseUrl")?.as_str()?;
    reqwest::Url::parse(url).ok()?;
    Some(url.to_owned())
}

async fn secret_plaintext(
    tx: &mut PgConnection,
    ctx: &ListContext,
    secret_id: &str,
    user_id: &str,
) -> Option<String> {
    let ciphertext: Option<String> = sqlx::query_scalar(
        r#"SELECT ciphertext FROM secrets
           WHERE id = $1 AND "userId" = $2 AND "spaceId" IS NULL"#,
    )
    .bind(secret_id)
    .bind(user_id)
    .fetch_optional(&mut *tx)
    .await
    .ok()?;
    open_secret(ctx, secret_id, &ciphertext?).await
}

/// Resolve the asked bot/group the way a conversation would (S4):
/// the bot itself with its thread, or the group's members with
/// theirs. Anything else is the conversation's 404.
async fn resolve_target(
    tx: &mut PgConnection,
    ctx: &ListContext,
) -> Result<Option<Vec<String>>, RpcError> {
    if let Some(bot_id) = &ctx.query.bot_id {
        let bot: Option<String> = sqlx::query_scalar(
            r#"SELECT id FROM bots
               WHERE id = $1 AND "spaceId" = $2 AND "archivedAt" IS NULL"#,
        )
        .bind(bot_id)
        .bind(&ctx.space_id)
        .fetch_optional(&mut *tx)
        .await
        .map_err(|e| storage_error(&e.to_string()))?;
        let thread: Option<String> = sqlx::query_scalar(
            r#"SELECT id FROM threads WHERE "botId" = $1 AND "spaceId" = $2 LIMIT 1"#,
        )
        .bind(bot_id)
        .bind(&ctx.space_id)
        .fetch_optional(&mut *tx)
        .await
        .map_err(|e| storage_error(&e.to_string()))?;
        if bot.is_none() || thread.is_none() {
            return Err(not_found());
        }
        return Ok(Some(vec![bot_id.clone()]));
    }
    if let Some(group_id) = &ctx.query.group_id {
        let group: Option<String> = sqlx::query_scalar(
            r#"SELECT id FROM chat_groups
               WHERE id = $1 AND "spaceId" = $2 AND "archivedAt" IS NULL"#,
        )
        .bind(group_id)
        .bind(&ctx.space_id)
        .fetch_optional(&mut *tx)
        .await
        .map_err(|e| storage_error(&e.to_string()))?;
        let thread: Option<String> = sqlx::query_scalar(
            r#"SELECT id FROM threads WHERE "groupId" = $1 AND "spaceId" = $2 LIMIT 1"#,
        )
        .bind(group_id)
        .bind(&ctx.space_id)
        .fetch_optional(&mut *tx)
        .await
        .map_err(|e| storage_error(&e.to_string()))?;
        if group.is_none() || thread.is_none() {
            return Err(not_found());
        }
        let members: Vec<String> = sqlx::query_scalar(
            r#"SELECT "botId" FROM chat_group_members
               WHERE "groupId" = $1 ORDER BY "createdAt" ASC, id ASC"#,
        )
        .bind(group_id)
        .fetch_all(&mut *tx)
        .await
        .map_err(|e| storage_error(&e.to_string()))?;
        return Ok(Some(members));
    }
    Ok(None)
}

/// Gather every recipient for one status answer (S3-S11, K4),
/// in first-mention order: models, voice, memory, cloud agents.
pub(crate) async fn collect(
    tx: &mut PgConnection,
    user_id: &str,
    space_id: &str,
    query: &AiConsentQuery,
) -> Result<Vec<AiRecipient>, RpcError> {
    log_missing_once();
    let uses = query
        .uses
        .clone()
        .unwrap_or_else(|| vec![AiDataUse::Model, AiDataUse::Memory, AiDataUse::Voice]);
    let models_enabled = uses.contains(&AiDataUse::Model)
        && std::env::var("AGENT_RUNTIME").as_deref() != Ok("scripted");
    let mut ctx = ListContext {
        user_id: user_id.to_owned(),
        space_id: space_id.to_owned(),
        query: query.clone(),
        uses,
        models_enabled,
        target_bot_ids: None,
        encryption_key: env_trimmed("ENCRYPTION_KEY"),
    };
    ctx.target_bot_ids = resolve_target(tx, &ctx).await?;
    let (allowed, declined) = ai_consent::rows(tx, user_id, space_id)
        .await
        .map_err(|e| storage_error(&e.to_string()))?;
    let sources: [&(dyn RecipientSource + Send + Sync); 5] = [
        &models::ModelsSource,
        &voice_memory::VoiceSource,
        &voice_memory::MemorySource,
        &CloudAgentsSource,
        &PageSource,
    ];
    let mut recipients: Vec<AiRecipient> = Vec::new();
    let mut positions: HashMap<String, usize> = HashMap::new();
    for source in sources {
        tracing::debug!(source = source.name(), "ai consent recipients");
        for found in source.recipients(tx, &ctx).await? {
            let Some(recipient) =
                ai_recipient(&found.provider, found.data_use, found.base_url.as_deref())
            else {
                continue;
            };
            let existing = positions
                .get(&recipient.key)
                .map(|index| recipients[*index].clone());
            // A recipient needed anywhere is required (K4).
            let required =
                !found.optional || matches!(&existing, Some(e) if e.optional != Some(true));
            let merged = AiRecipient {
                key: recipient.key.clone(),
                name: recipient.name,
                data_use: match found.data_use {
                    "voice" => AiDataUse::Voice,
                    "memory" => AiDataUse::Memory,
                    _ => AiDataUse::Model,
                },
                detail: recipient.detail,
                privacy_url: recipient.privacy_url,
                allowed: allowed.contains(&recipient.key),
                optional: (!required).then_some(true),
                declined: (!required).then_some(declined.contains(&recipient.key)),
            };
            match positions.get(&recipient.key) {
                Some(index) => recipients[*index] = merged,
                None => {
                    positions.insert(recipient.key.clone(), recipients.len());
                    recipients.push(merged);
                }
            }
        }
    }
    Ok(recipients)
}

// -- Sources not connected yet ----------------------------------------

struct CloudAgentsSource;
struct PageSource;

impl RecipientSource for CloudAgentsSource {
    fn name(&self) -> &'static str {
        "cloud agents"
    }
    fn recipients<'a>(
        &'a self,
        _tx: &'a mut PgConnection,
        _ctx: &'a ListContext,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = Result<Vec<Found>, RpcError>> + Send + 'a>,
    > {
        Box::pin(async { Ok(Vec::new()) })
    }
}

impl RecipientSource for PageSource {
    fn name(&self) -> &'static str {
        "page revisions"
    }
    fn recipients<'a>(
        &'a self,
        _tx: &'a mut PgConnection,
        ctx: &'a ListContext,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = Result<Vec<Found>, RpcError>> + Send + 'a>,
    > {
        let _ = ctx;
        Box::pin(async { Ok(Vec::new()) })
    }
}
