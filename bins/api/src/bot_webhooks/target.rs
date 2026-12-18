//! The bot a webhook addresses (MEM-21 W3/W4): bot and secret
//! read, the creator's liveness, the chat it reaches, and the
//! routines that may start from it. TS
//! `webhook-inbound.ts` loaders (`loadWebhookBot`,
//! `loadGithubWebhookBot`, `webhookBotChat`,
//! `webhookCandidateRoutines`) over the shared secret store.
//!
//! Opened secrets cache per bot for 30 s (1,000 bots, LRU),
//! keyed by the secret id and its stored ciphertext, so a
//! rotation is visible on the very next request while steady
//! traffic decrypts once.

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use base64::Engine;
use serde_json::Value;
use sqlx::{PgPool, Row};

use crate::conversation_scope::ensure_member_threads;

/// Which receiver a delivery arrived on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WebhookKind {
    /// `POST /webhooks/bots/:botId` (bearer or signed).
    Webhook,
    /// `POST /webhooks/github/:botId` (signed only).
    Github,
}

impl WebhookKind {
    /// The delivery's source name (nonce and heading).
    pub fn source(self) -> &'static str {
        match self {
            Self::Webhook => "webhook",
            Self::Github => "github",
        }
    }

    /// The condition key this receiver's routines carry.
    pub fn trigger_key(self) -> &'static str {
        match self {
            Self::Webhook => "webhook",
            Self::Github => "git",
        }
    }
}

/// The secret store cannot be reached (TS
/// `SecretStoreUnavailableError`): the route answers 503 and
/// the next request tries again. Nothing is cached.
#[derive(Debug)]
pub struct SecretUnavailable;

/// How long an opened secret stays cached (TS
/// `WEBHOOK_SECRET_CACHE_TTL_MS`).
const SECRET_CACHE_TTL: Duration = Duration::from_secs(30);
/// The most bots whose secrets stay cached (TS
/// `WEBHOOK_SECRET_CACHE_MAX_BOTS`).
const SECRET_CACHE_MAX_BOTS: usize = 1_000;

struct CacheEntry {
    secret_id: String,
    ciphertext: String,
    plain: String,
    expires: Instant,
}

#[derive(Default)]
struct CacheInner {
    entries: HashMap<String, CacheEntry>,
    /// Least-recently-used first.
    order: Vec<String>,
}

/// The opened-secret cache (see the module docs).
#[derive(Default)]
pub struct SecretCache {
    inner: Mutex<CacheInner>,
}

impl SecretCache {
    fn touch(inner: &mut CacheInner, bot_id: &str) {
        inner.order.retain(|id| id != bot_id);
        inner.order.push(bot_id.to_owned());
    }

    /// Drop one bot's cached secret (a rotation seen mid-read).
    pub fn evict(&self, bot_id: &str) {
        let mut inner = self.inner.lock().expect("secret cache lock");
        inner.entries.remove(bot_id);
        inner.order.retain(|id| id != bot_id);
    }

    /// Open one stored secret through the cache.
    pub fn open(
        &self,
        bot_id: &str,
        secret_id: &str,
        ciphertext: &str,
    ) -> Result<Option<String>, SecretUnavailable> {
        {
            let mut inner = self.inner.lock().expect("secret cache lock");
            if let Some(entry) = inner.entries.get(bot_id)
                && entry.secret_id == secret_id
                && entry.ciphertext == ciphertext
                && entry.expires > Instant::now()
            {
                let plain = entry.plain.clone();
                Self::touch(&mut inner, bot_id);
                return Ok(Some(plain));
            }
        }
        let plain = open_stored_secret(secret_id, ciphertext)?;
        let mut inner = self.inner.lock().expect("secret cache lock");
        match &plain {
            Some(secret) => {
                inner.entries.insert(
                    bot_id.to_owned(),
                    CacheEntry {
                        secret_id: secret_id.to_owned(),
                        ciphertext: ciphertext.to_owned(),
                        plain: secret.clone(),
                        expires: Instant::now() + SECRET_CACHE_TTL,
                    },
                );
                Self::touch(&mut inner, bot_id);
                while inner.order.len() > SECRET_CACHE_MAX_BOTS {
                    let oldest = inner.order.remove(0);
                    inner.entries.remove(&oldest);
                }
            }
            None => {
                inner.entries.remove(bot_id);
                inner.order.retain(|id| id != bot_id);
            }
        }
        Ok(plain)
    }
}

/// Open one stored secret (TS `SecretStore.load` over the
/// shipped formats): the development plaintext shapes pass
/// through, sealed values open with the deployment key, a
/// remote reference is unavailable, and anything else that
/// will not open is permanently unreadable (`Ok(None)`).
fn open_stored_secret(secret_id: &str, stored: &str) -> Result<Option<String>, SecretUnavailable> {
    if stored.starts_with("infisical:") {
        return Err(SecretUnavailable);
    }
    let plaintext = stored
        .strip_prefix("whsec_")
        .is_some_and(|suffix| !suffix.is_empty())
        || base64::engine::general_purpose::URL_SAFE_NO_PAD
            .decode(stored)
            .is_ok_and(|buffer| buffer.len() == rakazo_auth::sessions::SESSION_TOKEN_BYTES);
    if plaintext {
        return Ok(Some(stored.to_owned()));
    }
    let Some(key) = std::env::var("ENCRYPTION_KEY")
        .ok()
        .filter(|value| !value.trim().is_empty())
    else {
        return Ok(None);
    };
    match rakazo_auth::secret_seal::open_secret(&key, secret_id, stored) {
        Ok(plain) => Ok(Some(plain)),
        Err(rakazo_auth::secret_seal::SecretSealError::RemoteReference) => {
            Err(SecretUnavailable)
        }
        Err(_) => Ok(None),
    }
}

/// Why a target load stopped.
#[derive(Debug)]
pub enum TargetError {
    /// The secret store is unavailable: answer 503.
    Unavailable,
    /// Storage failed: answer 500.
    Db(sqlx::Error),
}

impl From<sqlx::Error> for TargetError {
    fn from(error: sqlx::Error) -> Self {
        Self::Db(error)
    }
}

/// The bot, its creator, its opened secret, and the chat a
/// delivery reaches.
#[derive(Clone, Debug)]
pub struct WebhookTarget {
    pub bot_id: String,
    pub space_id: String,
    pub user_id: String,
    pub secret: String,
    pub thread_id: String,
    pub member_user_id: Option<String>,
}

/// The bot row the chat resolution reads.
struct BotRow {
    space_id: String,
    user_id: String,
    private: bool,
}

/// The chat this bot's deliveries reach (TS `webhookBotChat`):
/// a shared bot's own thread, or the creator's member thread
/// for a private bot. Returns the thread id and, for a member
/// chat, its member.
async fn bot_chat(
    pool: &PgPool,
    bot_id: &str,
    bot: &BotRow,
) -> Result<Option<(String, Option<String>)>, sqlx::Error> {
    if bot.private {
        ensure_member_threads(pool, &bot.space_id, &bot.user_id, Some(bot_id), false).await?;
        let thread: Option<String> = sqlx::query_scalar(
            r#"SELECT id FROM threads
               WHERE "memberBotId" = $1 AND "memberUserId" = $2
               ORDER BY "createdAt" ASC, id ASC LIMIT 1"#,
        )
        .bind(bot_id)
        .bind(&bot.user_id)
        .fetch_optional(pool)
        .await?;
        return Ok(thread.map(|id| (id, Some(bot.user_id.clone()))));
    }
    let thread: Option<String> = sqlx::query_scalar(
        r#"SELECT id FROM threads
           WHERE "botId" = $1
           ORDER BY "createdAt" ASC, id ASC LIMIT 1"#,
    )
    .bind(bot_id)
    .fetch_optional(pool)
    .await?;
    Ok(thread.map(|id| (id, None)))
}

/// The owner's current chat for a moved-chat retry (TS
/// `linkedChatThread` over the owner's own threads).
pub async fn linked_chat_thread(
    pool: &PgPool,
    bot_id: &str,
) -> Result<Option<(String, Option<String>)>, TargetError> {
    let row = sqlx::query(
        r#"SELECT "spaceId", "userId", "conversationMode" FROM bots WHERE id = $1"#,
    )
    .bind(bot_id)
    .fetch_optional(pool)
    .await?;
    let Some(row) = row else {
        return Ok(None);
    };
    let bot = BotRow {
        space_id: row.get("spaceId"),
        user_id: row.get("userId"),
        private: row.get::<Option<String>, _>("conversationMode").as_deref() == Some("private"),
    };
    Ok(bot_chat(pool, bot_id, &bot).await?)
}

/// Load the receiver's target bot (TS `loadWebhookBot` /
/// `loadGithubWebhookBot`): archived bot, missing secret,
/// unreadable secret, a deactivated creator, or no chat all
/// read as no target. The GitHub loader re-reads the secret
/// id after opening and refuses when it rotated mid-read.
pub async fn load_target(
    pool: &PgPool,
    cache: &SecretCache,
    kind: WebhookKind,
    bot_id: &str,
) -> Result<Option<WebhookTarget>, TargetError> {
    // Both receivers guard on the bot's one webhook secret
    // (TS `Bot.webhookSecretId`).
    let row = sqlx::query(
        r#"SELECT b."spaceId", b."userId", b."conversationMode", b."archivedAt",
                  b."webhookSecretId" AS secret_id, s.ciphertext
           FROM bots b LEFT JOIN secrets s ON s.id = b."webhookSecretId"
           WHERE b.id = $1"#,
    )
    .bind(bot_id)
    .fetch_optional(pool)
    .await?;
    let Some(row) = row else {
        return Ok(None);
    };
    if row.get::<Option<chrono::NaiveDateTime>, _>("archivedAt").is_some() {
        return Ok(None);
    }
    let Some(secret_id) = row.get::<Option<String>, _>("secret_id") else {
        return Ok(None);
    };
    let Some(ciphertext) = row.get::<Option<String>, _>("ciphertext") else {
        return Ok(None);
    };
    let bot = BotRow {
        space_id: row.get("spaceId"),
        user_id: row.get("userId"),
        private: row.get::<Option<String>, _>("conversationMode").as_deref() == Some("private"),
    };
    let secret = match cache.open(bot_id, &secret_id, &ciphertext) {
        Ok(Some(secret)) => secret,
        Ok(None) => return Ok(None),
        Err(SecretUnavailable) => return Err(TargetError::Unavailable),
    };
    if kind == WebhookKind::Github {
        // The rotation guard (TS `loadGithubWebhookBot`): the
        // secret id read again must still be the opened one.
        let current: Option<String> = sqlx::query_scalar(
            r#"SELECT "webhookSecretId" FROM bots WHERE id = $1"#,
        )
        .bind(bot_id)
        .fetch_optional(pool)
        .await?;
        if current.as_deref() != Some(secret_id.as_str()) {
            cache.evict(bot_id);
            return Ok(None);
        }
    }
    let deactivated: bool = sqlx::query_scalar(
        r#"SELECT EXISTS (SELECT 1 FROM "user" WHERE id = $1 AND "deactivatedAt" IS NOT NULL)"#,
    )
    .bind(&bot.user_id)
    .fetch_one(pool)
    .await?;
    if deactivated {
        return Ok(None);
    }
    let Some((thread_id, member_user_id)) = bot_chat(pool, bot_id, &bot).await? else {
        return Ok(None);
    };
    Ok(Some(WebhookTarget {
        bot_id: bot_id.to_owned(),
        space_id: bot.space_id,
        user_id: bot.user_id,
        secret,
        thread_id,
        member_user_id,
    }))
}

/// Whether the space is paused (TS `spacePaused`).
pub async fn space_paused(pool: &PgPool, space_id: &str) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar(
        r#"SELECT EXISTS (SELECT 1 FROM "spaces" WHERE "id" = $1 AND "pausedAt" IS NOT NULL)"#,
    )
    .bind(space_id)
    .fetch_one(pool)
    .await
}

/// One candidate routine row, newest first.
#[derive(Clone, Debug)]
pub struct WebhookCandidate {
    pub id: String,
    pub name: String,
    pub prompt: String,
    pub model_provider: Option<String>,
    pub model_id: Option<String>,
    pub thinking_level: Option<String>,
    /// The stored condition JSON, parsed by the caller so an
    /// unreadable row is skipped there (TS
    /// `readJsonColumn`).
    pub event_filters: Value,
    pub member_user_id: Option<String>,
}

fn candidate_from_row(row: &sqlx::postgres::PgRow) -> WebhookCandidate {
    WebhookCandidate {
        id: row.get("id"),
        name: row.get("name"),
        prompt: row.get("prompt"),
        model_provider: row.get("modelProvider"),
        model_id: row.get("modelId"),
        thinking_level: row.get("thinkingLevel"),
        event_filters: row.get("eventFilters"),
        member_user_id: row.get("memberUserId"),
    }
}

/// The bot's enabled routines that belong to this chat (TS
/// `webhookCandidateRoutines`): the creator's global routines,
/// plus any member's routine for the creator's private chat.
pub async fn load_candidates(
    pool: &PgPool,
    kind: WebhookKind,
    target: &WebhookTarget,
) -> Result<Vec<WebhookCandidate>, sqlx::Error> {
    // One query per kind so the flag column stays a literal.
    let rows = match kind {
        WebhookKind::Webhook => sqlx::query(
            r#"SELECT id, name, prompt, "modelProvider", "modelId", "thinkingLevel",
                      "eventFilters", "memberUserId"
               FROM routines
               WHERE "botId" = $1 AND "spaceId" = $2 AND active AND "webhookEnabled"
                 AND "userId" = $3
                 AND ("memberUserId" IS NULL
                      OR ("memberUserId" = $3
                          AND EXISTS (SELECT 1 FROM bots b WHERE b.id = $1 AND b."conversationMode" = 'private')
                          AND EXISTS (SELECT 1 FROM threads t WHERE t.id = $4 AND t."memberUserId" = $3)))
               ORDER BY "updatedAt" DESC, id ASC"#,
        ),
        WebhookKind::Github => sqlx::query(
            r#"SELECT id, name, prompt, "modelProvider", "modelId", "thinkingLevel",
                      "eventFilters", "memberUserId"
               FROM routines
               WHERE "botId" = $1 AND "spaceId" = $2 AND active AND "githubEnabled"
                 AND "userId" = $3
                 AND ("memberUserId" IS NULL
                      OR ("memberUserId" = $3
                          AND EXISTS (SELECT 1 FROM bots b WHERE b.id = $1 AND b."conversationMode" = 'private')
                          AND EXISTS (SELECT 1 FROM threads t WHERE t.id = $4 AND t."memberUserId" = $3)))
               ORDER BY "updatedAt" DESC, id ASC"#,
        ),
    }
    .bind(&target.bot_id)
    .bind(&target.space_id)
    .bind(&target.user_id)
    .bind(&target.thread_id)
    .fetch_all(pool)
    .await?;
    Ok(rows.iter().map(candidate_from_row).collect())
}
