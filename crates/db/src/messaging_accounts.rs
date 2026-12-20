//! MSG-3's repository half the direct intake calls
//! (TS `packages/db/src/messaging/messaging.ts`): the full
//! identity row, the monotonic `lastInboundAt` advance,
//! link-code normalization and redemption. The ten
//! account procedures land with MSG-3 itself.

use chrono::{DateTime, Utc};
use sqlx::{PgConnection, PgPool, Transaction};

use crate::chat_blocks;
use crate::error::{DbError, Result};
use crate::messaging_outbound::{Lane, MessagingOutboundRepository, NewOutboundRow};
use crate::pg_row::column;
use crate::system_tx::{Isolation, begin as begin_tx};

/// Consecutive outbound DMs held at this count cap the
/// streak instead of sending (TS
/// `MESSAGING_DM_OUTBOUND_CAP`).
pub const DM_OUTBOUND_CAP: i64 = 140;

/// One `messaging_identities` row, whole (the outbound
/// lane reads a subset; intake needs the rest).
#[derive(Clone, Debug)]
pub struct MessagingIdentity {
    pub id: String,
    pub provider: String,
    pub address: String,
    pub display_name: Option<String>,
    pub dm_thread_id: Option<String>,
    pub last_inbound_at: Option<DateTime<Utc>>,
    pub outbound_since_inbound: i32,
    pub cap_release_handle: Option<String>,
    pub installation_id: Option<String>,
    pub user_id: String,
    pub space_id: String,
    pub bot_id: String,
}

pub(crate) fn identity_from(row: &sqlx::postgres::PgRow) -> Result<MessagingIdentity> {
    Ok(MessagingIdentity {
        id: column(row, "id")?,
        provider: column(row, "provider")?,
        address: column(row, "address")?,
        display_name: column(row, "displayName")?,
        dm_thread_id: column(row, "dmThreadId")?,
        last_inbound_at: crate::pg_timestamp::optional_utc_timestamp(row, "lastInboundAt")?,
        outbound_since_inbound: column(row, "outboundSinceInbound")?,
        cap_release_handle: column(row, "capReleaseHandle")?,
        installation_id: column(row, "installationId")?,
        user_id: column(row, "userId")?,
        space_id: column(row, "spaceId")?,
        bot_id: column(row, "botId")?,
    })
}

pub(crate) const IDENTITY_COLUMNS: &str = r#"id, provider, address, "displayName", "dmThreadId",
    "lastInboundAt", "outboundSinceInbound", "capReleaseHandle", "installationId",
    "userId", "spaceId", "botId""#;

/// The identity for one (provider, address) (TS
/// `messagingIdentity.findUnique` by `provider_address`).
pub async fn load_identity(
    pool: &PgPool,
    provider: &str,
    address: &str,
) -> Result<Option<MessagingIdentity>> {
    let row = sqlx::query(sqlx::AssertSqlSafe(
        format!(
            r#"SELECT {IDENTITY_COLUMNS} FROM messaging_identities
           WHERE provider = $1 AND address = $2"#
        )
        .as_str(),
    ))
    .bind(provider)
    .bind(address)
    .fetch_optional(pool)
    .await?;
    row.as_ref().map(identity_from).transpose()
}

async fn load_identity_in(
    tx: &mut PgConnection,
    provider: &str,
    address: &str,
) -> Result<Option<MessagingIdentity>> {
    let row = sqlx::query(sqlx::AssertSqlSafe(
        format!(
            r#"SELECT {IDENTITY_COLUMNS} FROM messaging_identities
           WHERE provider = $1 AND address = $2"#
        )
        .as_str(),
    ))
    .bind(provider)
    .bind(address)
    .fetch_optional(&mut *tx)
    .await?;
    row.as_ref().map(identity_from).transpose()
}

/// The requester's shared-chat identity for a bot (TS
/// `sharedBotMessagingIdentity`): the bot owner's identity,
/// unless the bot is private (each member has their own).
pub async fn shared_bot_messaging_identity(
    pool: &PgPool,
    bot_id: &str,
) -> Result<Option<MessagingIdentity>> {
    let bot: Option<(String, String)> =
        sqlx::query_as(r#"SELECT "userId", "conversationMode" FROM bots WHERE id = $1"#)
            .bind(bot_id)
            .fetch_optional(pool)
            .await?;
    let Some((owner_user_id, mode)) = bot else {
        return Ok(None);
    };
    if mode == "private" {
        return Ok(None);
    }
    let row = sqlx::query(sqlx::AssertSqlSafe(
        format!(
            r#"SELECT {IDENTITY_COLUMNS} FROM messaging_identities
           WHERE "botId" = $1 AND "userId" = $2"#
        )
        .as_str(),
    ))
    .bind(bot_id)
    .bind(&owner_user_id)
    .fetch_optional(pool)
    .await?;
    row.as_ref().map(identity_from).transpose()
}

/// Whether a person may link a chat app to a bot now,
/// holding the bot row `FOR SHARE` (TS `lockLinkableBot`).
pub async fn lock_linkable_bot(
    tx: &mut PgConnection,
    bot_id: &str,
    space_id: &str,
    user_id: &str,
) -> Result<bool> {
    let row: Option<(String, String)> = sqlx::query_as(
        r#"SELECT "userId", "conversationMode" FROM bots
           WHERE id = $1 AND "spaceId" = $2 AND "archivedAt" IS NULL FOR SHARE"#,
    )
    .bind(bot_id)
    .bind(space_id)
    .fetch_optional(&mut *tx)
    .await?;
    let Some((bot_user_id, mode)) = row else {
        return Ok(false);
    };
    if bot_user_id == user_id {
        return Ok(true);
    }
    if mode != "private" {
        return Ok(false);
    }
    let member: Option<String> = sqlx::query_scalar(
        r#"SELECT id FROM space_members WHERE "spaceId" = $1 AND "userId" = $2 LIMIT 1"#,
    )
    .bind(space_id)
    .bind(user_id)
    .fetch_optional(&mut *tx)
    .await?;
    Ok(member.is_some())
}

/// `shared_bot_messaging_identity` inside a caller's
/// transaction (the connection-accept write, A22).
pub async fn shared_bot_messaging_identity_in(
    tx: &mut PgConnection,
    bot_id: &str,
) -> Result<Option<MessagingIdentity>> {
    let bot: Option<(String, String)> =
        sqlx::query_as(r#"SELECT "userId", "conversationMode" FROM bots WHERE id = $1"#)
            .bind(bot_id)
            .fetch_optional(&mut *tx)
            .await?;
    let Some((owner_user_id, mode)) = bot else {
        return Ok(None);
    };
    if mode == "private" {
        return Ok(None);
    }
    let row = sqlx::query(sqlx::AssertSqlSafe(
        format!(
            r#"SELECT {IDENTITY_COLUMNS} FROM messaging_identities
           WHERE "botId" = $1 AND "userId" = $2"#
        )
        .as_str(),
    ))
    .bind(bot_id)
    .bind(&owner_user_id)
    .fetch_optional(&mut *tx)
    .await?;
    row.as_ref().map(identity_from).transpose()
}

/// Advances `lastInboundAt` monotonically (TS
/// `advanceLastInboundAt`): a conditional write, so
/// concurrent callbacks and delayed replays never regress it.
pub async fn advance_last_inbound_at(
    tx: &mut PgConnection,
    identity_id: &str,
    inbound_at: DateTime<Utc>,
) -> Result<()> {
    sqlx::query(
        r#"UPDATE messaging_identities SET "lastInboundAt" = $1, "updatedAt" = now()
           WHERE id = $2 AND ("lastInboundAt" IS NULL OR "lastInboundAt" < $1)"#,
    )
    .bind(inbound_at)
    .bind(identity_id)
    .execute(&mut *tx)
    .await?;
    Ok(())
}

/// What one inbound touch decided (D4/D5).
pub struct InboundTouch {
    /// The held-reply streak was at the cap: the caller
    /// sends the waiting rows now.
    pub releases_held: bool,
}

/// Records one inbound on the identity (D4, D5): the
/// outbound streak resets, the DM thread refreshes only
/// when the message is not older than the last one, the
/// display name follows the sender, `lastInboundAt`
/// advances monotonically, and a streak at the cap marks
/// this message as the release.
pub async fn record_inbound_touch(
    pool: &PgPool,
    identity: &MessagingIdentity,
    observed_at: DateTime<Utc>,
    dm_thread_id: &str,
    display_name: Option<&str>,
    handle: &str,
) -> Result<InboundTouch> {
    let releases_held = identity.outbound_since_inbound as i64 >= DM_OUTBOUND_CAP;
    let is_not_older = identity
        .last_inbound_at
        .map(|last| observed_at >= last)
        .unwrap_or(true);
    sqlx::query(
        r#"UPDATE messaging_identities
           SET "outboundSinceInbound" = 0,
               "dmThreadId" = CASE WHEN $2 THEN $3 ELSE "dmThreadId" END,
               "displayName" = COALESCE($4, "displayName"),
               "capReleaseHandle" = CASE WHEN $5 THEN $6 ELSE "capReleaseHandle" END,
               "updatedAt" = now()
           WHERE id = $1"#,
    )
    .bind(&identity.id)
    .bind(is_not_older)
    .bind(dm_thread_id)
    .bind(display_name)
    .bind(releases_held)
    .bind(handle)
    .execute(pool)
    .await?;
    let mut tx = begin_tx(pool, "advance identity inbound", Isolation::ReadCommitted).await?;
    advance_last_inbound_at(&mut tx, &identity.id, observed_at).await?;
    tx.commit().await?;
    Ok(InboundTouch { releases_held })
}

/// A message that is exactly one code (dashes and spaces
/// ignored, a Telegram `/start <code>` unwrapped) is a
/// link attempt; anything else is ordinary (TS
/// `normalizeMessagingLinkCode`).
pub fn normalize_link_code(text: &str) -> Option<String> {
    let rest = strip_start_command(text).unwrap_or(text);
    let normalized: String = rest
        .chars()
        .filter(|ch| !ch.is_whitespace() && *ch != '-')
        .map(|ch| ch.to_ascii_uppercase())
        .collect();
    if normalized.len() == 8 && normalized.bytes().all(|b| b.is_ascii_alphanumeric()) {
        Some(normalized)
    } else {
        None
    }
}

fn strip_start_command(text: &str) -> Option<&str> {
    let lower = text.to_ascii_lowercase();
    lower.strip_prefix("/start")?;
    let mut rest = &text["/start".len()..];
    if let Some(stripped) = rest.strip_prefix('@') {
        let word_len = stripped
            .find(|ch: char| !(ch.is_ascii_alphanumeric() || ch == '_'))
            .unwrap_or(stripped.len());
        if word_len == 0 {
            return None;
        }
        rest = &stripped[word_len..];
    }
    let trimmed = rest.trim_start();
    if trimmed.len() == rest.len() {
        return None;
    }
    Some(trimmed)
}

/// One redemption's result (TS `RedeemedMessagingLink`).
#[derive(Debug)]
pub struct RedeemedLink {
    pub identity_id: String,
    pub user_id: String,
    pub space_id: String,
    pub bot_id: String,
    /// Stable per-redemption key for the confirmation row.
    pub confirmation_key: String,
}

/// How a presented code ended (TS returns the link, the
/// string `"refused"`, or `null`).
#[derive(Debug)]
pub enum RedeemOutcome {
    Linked(RedeemedLink),
    /// A real code that could not link now: a link attempt
    /// still, never an ordinary message.
    Refused,
    /// Not a live code for this sender: no answer either way.
    NotACode,
}

/// What one redemption needs (TS request shape).
pub struct RedeemRequest<'a> {
    pub code: &'a str,
    pub provider: &'a str,
    pub address: &'a str,
    pub display_name: Option<&'a str>,
    pub dm_thread_id: Option<&'a str>,
    pub inbound_at: DateTime<Utc>,
    pub space_id: Option<&'a str>,
    pub installation_id: Option<&'a str>,
}

/// Binds the sending address to the code's user and bot
/// (TS `redeemMessagingLinkCode`): the code is single-use
/// (its delete is the claim), the bot row is locked first,
/// and the confirmation DM is recorded in the same
/// transaction. A code of another person's address, an
/// expired or paused-space code, or a space mismatch is
/// `NotACode`; a real code that cannot link (bot gone or
/// not linkable, a lost uniqueness race) is `Refused`.
pub async fn redeem_link_code(pool: &PgPool, request: RedeemRequest<'_>) -> Result<RedeemOutcome> {
    let row: Option<(String, String, String, String, chrono::NaiveDateTime)> = sqlx::query_as(
        r#"SELECT id, "userId", "spaceId", "botId", "expiresAt"
           FROM messaging_link_codes WHERE code = $1"#,
    )
    .bind(request.code)
    .fetch_optional(pool)
    .await?;
    let Some((code_id, user_id, code_space_id, bot_id, expires_at)) = row else {
        return Ok(RedeemOutcome::NotACode);
    };
    if expires_at.and_utc() < Utc::now() {
        return Ok(RedeemOutcome::NotACode);
    }
    if let Some(request_space_id) = request.space_id
        && request_space_id != code_space_id.as_str()
    {
        return Ok(RedeemOutcome::NotACode);
    }
    let outbound = MessagingOutboundRepository::new(pool.clone());
    if outbound.space_paused(&code_space_id).await? {
        return Ok(RedeemOutcome::NotACode);
    }
    let mut tx = begin_tx(pool, "redeem messaging link code", Isolation::ReadCommitted).await?;
    let outcome = redeem_in_tx(
        &mut tx,
        &outbound,
        &request,
        &code_id,
        &user_id,
        &code_space_id,
        &bot_id,
    )
    .await;
    match outcome {
        Ok(RedeemOutcome::Linked(_)) => {
            tx.commit().await?;
        }
        Ok(RedeemOutcome::Refused) => {
            tx.rollback().await.ok();
        }
        Ok(RedeemOutcome::NotACode) => {
            // After the claim delete, TS commits (the delete
            // is the claim) even when nothing links.
            tx.commit().await?;
        }
        Err(error) => {
            tx.rollback().await.ok();
            if is_unique_violation(&error) {
                return Ok(RedeemOutcome::Refused);
            }
            return Err(error);
        }
    }
    outcome
}

pub(crate) fn is_unique_violation(error: &DbError) -> bool {
    match error {
        DbError::Sqlx(sqlx_error) => sqlx_error
            .as_database_error()
            .and_then(|db| db.code())
            .map(|code| code.as_ref() == "23505")
            .unwrap_or(false),
        _ => false,
    }
}

#[allow(clippy::too_many_arguments)]
async fn redeem_in_tx(
    tx: &mut Transaction<'_, sqlx::Postgres>,
    outbound: &MessagingOutboundRepository,
    request: &RedeemRequest<'_>,
    code_id: &str,
    user_id: &str,
    space_id: &str,
    bot_id: &str,
) -> Result<RedeemOutcome> {
    if !lock_linkable_bot(tx, bot_id, space_id, user_id).await? {
        return Ok(RedeemOutcome::Refused);
    }
    let deleted = sqlx::query(r#"DELETE FROM messaging_link_codes WHERE id = $1"#)
        .bind(code_id)
        .execute(&mut **tx)
        .await?;
    if deleted.rows_affected() == 0 {
        return Ok(RedeemOutcome::NotACode);
    }
    let existing = load_identity_in(tx, request.provider, request.address).await?;
    let identity_id = match existing {
        Some(identity) => {
            if identity.user_id != user_id {
                return Ok(RedeemOutcome::NotACode);
            }
            sqlx::query(
                r#"UPDATE messaging_identities
                   SET "botId" = $1, "spaceId" = $2, "dmThreadId" = $3,
                       "installationId" = $4,
                       "displayName" = COALESCE($5, "displayName"),
                       "updatedAt" = now()
                   WHERE id = $6"#,
            )
            .bind(bot_id)
            .bind(space_id)
            .bind(request.dm_thread_id)
            .bind(request.installation_id)
            .bind(request.display_name)
            .bind(&identity.id)
            .execute(&mut **tx)
            .await?;
            advance_last_inbound_at(tx, &identity.id, request.inbound_at).await?;
            identity.id
        }
        None => {
            let identity_id = chat_blocks::new_id("identity");
            sqlx::query(
                r#"INSERT INTO messaging_identities
                     (id, provider, address, "displayName", "dmThreadId",
                      "lastInboundAt", "installationId", "userId", "spaceId",
                      "botId", "outboundSinceInbound", "createdAt", "updatedAt")
                   VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, 0, now(), now())"#,
            )
            .bind(&identity_id)
            .bind(request.provider)
            .bind(request.address)
            .bind(request.display_name)
            .bind(request.dm_thread_id)
            .bind(request.inbound_at)
            .bind(request.installation_id)
            .bind(user_id)
            .bind(space_id)
            .bind(bot_id)
            .execute(&mut **tx)
            .await?;
            identity_id
        }
    };
    let bot_name: Option<String> = sqlx::query_scalar(r#"SELECT name FROM bots WHERE id = $1"#)
        .bind(bot_id)
        .fetch_optional(&mut **tx)
        .await?;
    let redeemed = RedeemedLink {
        identity_id: identity_id.clone(),
        user_id: user_id.to_owned(),
        space_id: space_id.to_owned(),
        bot_id: bot_id.to_owned(),
        confirmation_key: format!("link:{code_id}"),
    };
    outbound
        .record_in(
            tx,
            &Lane::Dm(identity_id.clone()),
            &[NewOutboundRow {
                id: chat_blocks::new_id("out"),
                idempotency_key: redeemed.confirmation_key.clone(),
                kind: "dm".to_owned(),
                identity_id: Some(identity_id),
                thread_id: None,
                body: format!(
                    "Linked. Messages here now reach \"{}\".",
                    bot_name.as_deref().unwrap_or("your agent")
                ),
                source_message_id: None,
            }],
            true,
        )
        .await?;
    Ok(RedeemOutcome::Linked(redeemed))
}

/// The chat a person's own outside messages reach on their
/// bot (TS `linkedChatThread`): the shared chat, or their
/// own member thread when the bot is private (created if
/// missing). `None` when the bot has no shared thread.
pub async fn linked_chat_thread(
    pool: &PgPool,
    space_id: &str,
    user_id: &str,
    bot_id: &str,
) -> Result<Option<String>> {
    let shared: Option<(String, String)> = sqlx::query_as(
        r#"SELECT t.id, b."conversationMode"
           FROM threads t JOIN bots b ON b.id = t."botId"
           WHERE t."botId" = $1
           ORDER BY t."createdAt" ASC, t.id ASC LIMIT 1"#,
    )
    .bind(bot_id)
    .fetch_optional(pool)
    .await?;
    let Some((shared_thread_id, mode)) = shared else {
        return Ok(None);
    };
    if mode != "private" {
        return Ok(Some(shared_thread_id));
    }
    let mut conn = pool.acquire().await?;
    let thread_id = crate::bot_messages::ensure_member_thread(&mut conn, space_id, user_id, bot_id)
        .await
        .map_err(|error| match error {
            crate::bot_messages::BotMessagesError::Storage(sqlx_error) => DbError::Sqlx(sqlx_error),
            crate::bot_messages::BotMessagesError::HistoryWrite => {
                DbError::Message("member chat was not created".to_owned())
            }
        })?;
    Ok(Some(thread_id))
}
