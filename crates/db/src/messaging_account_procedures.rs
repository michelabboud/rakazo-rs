//! MSG-3's procedure repository half (TS
//! `apps/api/src/routes/messaging.ts` data half): status
//! assembly rows, link-code issuance, setBot/unlink and
//! channel memberships. Identity loading and redemption
//! stay in `messaging_accounts`.

use chrono::{DateTime, Utc};
use sqlx::PgPool;

use crate::chat_blocks;
use crate::error::{DbError, Result};
use crate::messaging_accounts::{
    IDENTITY_COLUMNS, MessagingIdentity, identity_from, is_unique_violation, lock_linkable_bot,
};
use crate::pg_row::column;
use crate::system_tx::{Isolation, begin as begin_tx};

// ---------------------------------------------------------------------------
// MSG-3 procedures' repository half (TS routes/messaging.ts):
// status assembly data, link-code issuance, setBot/unlink,
// channel memberships. Agent connections live in
// `messaging_connections_agents`.
// ---------------------------------------------------------------------------

/// The unbiased-code alphabet (no ambiguous glyphs; TS
/// `LINK_CODE_ALPHABET`, 30 symbols).
pub const LINK_CODE_ALPHABET: &[u8] = b"ABCDEFGHJKMNPQRSTVWXYZ23456789";
/// Link code lifetime (TS `MESSAGING_LINK_CODE_TTL_MS`).
pub const LINK_CODE_TTL_SECS: i64 = 600;

/// TS `formatMessagingLinkCode`: `XXXX-XXXX`.
pub fn format_link_code(code: &str) -> String {
    if code.len() <= 4 {
        code.to_owned()
    } else {
        format!("{}-{}", &code[..4], &code[4..])
    }
}

fn random_link_code() -> String {
    let mut code = Vec::with_capacity(8);
    while code.len() < 8 {
        let mut buf = [0u8; 16];
        if getrandom::fill(&mut buf).is_err() {
            // Entropy failure: fall back to time-mixed bytes
            // rather than issuing a guessable code path.
            let nanos = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0);
            for (i, byte) in buf.iter_mut().enumerate() {
                *byte = ((nanos >> ((i % 8) * 8)) & 0xff) as u8 ^ (i as u8).wrapping_mul(31);
            }
        }
        for byte in buf {
            // 240 = 8*30: rejection keeps the draw unbiased.
            if byte < 240 && code.len() < 8 {
                code.push(LINK_CODE_ALPHABET[(byte % 30) as usize]);
            }
        }
    }
    String::from_utf8(code).expect("alphabet is ASCII")
}

/// Issues the person's single active link code (TS
/// `issueMessagingLinkCode`, A9): under the per-person
/// advisory lock the earlier codes are deleted first.
pub async fn issue_link_code(
    pool: &PgPool,
    user_id: &str,
    space_id: &str,
    bot_id: &str,
) -> Result<(String, DateTime<Utc>)> {
    let code = random_link_code();
    let expires_at = Utc::now() + chrono::Duration::seconds(LINK_CODE_TTL_SECS);
    let mut tx = begin_tx(pool, "issue messaging link code", Isolation::ReadCommitted).await?;
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
        .bind(format!("messaging-link-code:{user_id}"))
        .execute(&mut *tx)
        .await?;
    sqlx::query(r#"DELETE FROM messaging_link_codes WHERE "userId" = $1"#)
        .bind(user_id)
        .execute(&mut *tx)
        .await?;
    sqlx::query(
        r#"INSERT INTO messaging_link_codes
             (id, code, "userId", "spaceId", "botId", "expiresAt", "createdAt")
           VALUES ($1,$2,$3,$4,$5,$6,now())"#,
    )
    .bind(chat_blocks::new_id("linkcode"))
    .bind(&code)
    .bind(user_id)
    .bind(space_id)
    .bind(bot_id)
    .bind(expires_at.naive_utc())
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok((code, expires_at))
}

/// One identity as `messaging/status` lists it (A1).
#[derive(Clone, Debug)]
pub struct IdentitySummary {
    pub id: String,
    pub provider: String,
    pub address: String,
    pub display_name: Option<String>,
    pub bot_id: String,
    pub bot_name: String,
    pub installation_id: Option<String>,
    pub space_id: String,
}

/// The caller's identities in all spaces, oldest first (A1).
pub async fn list_identities_for_user(
    pool: &PgPool,
    user_id: &str,
) -> Result<Vec<IdentitySummary>> {
    let rows = sqlx::query(
        r#"SELECT i.id, i.provider, i.address, i."displayName", i."botId",
                  COALESCE(b.name, '') AS bot_name, i."installationId", i."spaceId"
           FROM messaging_identities i LEFT JOIN bots b ON b.id = i."botId"
           WHERE i."userId" = $1 ORDER BY i."createdAt" ASC, i.id ASC"#,
    )
    .bind(user_id)
    .fetch_all(pool)
    .await?;
    rows.iter()
        .map(|row| {
            Ok(IdentitySummary {
                id: column(row, "id")?,
                provider: column(row, "provider")?,
                address: column(row, "address")?,
                display_name: column(row, "displayName")?,
                bot_id: column(row, "botId")?,
                bot_name: column(row, "bot_name")?,
                installation_id: column(row, "installationId")?,
                space_id: column(row, "spaceId")?,
            })
        })
        .collect()
}

/// A bot the caller may link a chat app to (A2).
#[derive(Clone, Debug)]
pub struct LinkableBot {
    pub id: String,
    pub name: String,
    pub space_id: String,
    pub space_name: String,
    pub user_id: String,
}

fn linkable_where(user_param: &str) -> String {
    format!(
        r#"b."archivedAt" IS NULL
    AND EXISTS (SELECT 1 FROM space_members sm
                WHERE sm."spaceId" = b."spaceId" AND sm."userId" = {user_param})
    AND (b."userId" = {user_param} OR b."conversationMode" = 'private')"#
    )
}

/// Every linkable bot of the caller, by name then id (A2/A3).
pub async fn list_linkable_bots(pool: &PgPool, user_id: &str) -> Result<Vec<LinkableBot>> {
    let sql = format!(
        r#"SELECT b.id, b.name, b."spaceId", s.name AS space_name, b."userId"
           FROM bots b JOIN spaces s ON s.id = b."spaceId"
           WHERE {}
           ORDER BY b.name ASC, b.id ASC"#,
        linkable_where("$1")
    );
    let rows = sqlx::query(sqlx::AssertSqlSafe(sql.as_str()))
        .bind(user_id)
        .fetch_all(pool)
        .await?;
    rows.iter()
        .map(|row| {
            Ok(LinkableBot {
                id: column(row, "id")?,
                name: column(row, "name")?,
                space_id: column(row, "spaceId")?,
                space_name: column(row, "space_name")?,
                user_id: column(row, "userId")?,
            })
        })
        .collect()
}

/// One linkable bot by id, in any of the caller's spaces
/// (A7): its space and conversation mode answer.
pub async fn find_linkable_bot(
    pool: &PgPool,
    bot_id: &str,
    user_id: &str,
) -> Result<Option<(String, String)>> {
    let sql = format!(
        r#"SELECT b."spaceId", b."conversationMode" FROM bots b
           WHERE b.id = $1 AND {}"#,
        linkable_where("$2")
    );
    sqlx::query_as(sqlx::AssertSqlSafe(sql.as_str()))
        .bind(bot_id)
        .bind(user_id)
        .fetch_optional(pool)
        .await
        .map_err(DbError::from)
}

/// Whether the bot is linkable by the caller in this space
/// (A15's pre-check).
pub async fn bot_linkable_in_space(
    pool: &PgPool,
    bot_id: &str,
    space_id: &str,
    user_id: &str,
) -> Result<bool> {
    let sql = format!(
        r#"SELECT EXISTS(SELECT 1 FROM bots b WHERE b.id = $1 AND b."spaceId" = $2 AND {})"#,
        linkable_where("$3")
    );
    let found: bool = sqlx::query_scalar(sqlx::AssertSqlSafe(sql.as_str()))
        .bind(bot_id)
        .bind(space_id)
        .bind(user_id)
        .fetch_one(pool)
        .await?;
    Ok(found)
}

/// Whether a bot already has a chat identity (A8): any
/// identity for a shared bot, the caller's own for a
/// private one.
pub async fn bot_has_identity(
    pool: &PgPool,
    bot_id: &str,
    only_user_id: Option<&str>,
) -> Result<bool> {
    let found: bool = match only_user_id {
        Some(user_id) => {
            sqlx::query_scalar(
                r#"SELECT EXISTS(SELECT 1 FROM messaging_identities
               WHERE "botId" = $1 AND "userId" = $2)"#,
            )
            .bind(bot_id)
            .bind(user_id)
            .fetch_one(pool)
            .await?
        }
        None => {
            sqlx::query_scalar(
                r#"SELECT EXISTS(SELECT 1 FROM messaging_identities WHERE "botId" = $1)"#,
            )
            .bind(bot_id)
            .fetch_one(pool)
            .await?
        }
    };
    Ok(found)
}

/// Whether other people belong to the space (TS
/// `spaceIsShared`, A10).
pub async fn space_is_shared(pool: &PgPool, space_id: &str) -> Result<bool> {
    let count: i64 = sqlx::query_scalar(
        r#"SELECT COUNT(*) FROM (SELECT 1 FROM space_members WHERE "spaceId" = $1 LIMIT 2) s"#,
    )
    .bind(space_id)
    .fetch_one(pool)
    .await?;
    Ok(count > 1)
}

/// How a setBot transaction ended (A15).
pub enum SetBotOutcome {
    Updated(Box<MessagingIdentity>),
    /// The bot is no longer linkable by the caller here.
    NotLinkable,
    /// The bot already has this person's identity.
    AlreadyLinked,
}

/// Moves the identity onto the bot in its space (A15):
/// the bot row is share-locked and rechecked first, then
/// the identity takes the bot and its space.
pub async fn link_identity_to_bot(
    pool: &PgPool,
    identity_id: &str,
    bot_id: &str,
    space_id: &str,
    user_id: &str,
) -> Result<SetBotOutcome> {
    let mut tx = begin_tx(pool, "link identity to bot", Isolation::ReadCommitted).await?;
    if !lock_linkable_bot(&mut tx, bot_id, space_id, user_id).await? {
        tx.rollback().await.ok();
        return Ok(SetBotOutcome::NotLinkable);
    }
    let updated = sqlx::query(
        r#"UPDATE messaging_identities
           SET "botId" = $1, "spaceId" = $2, "updatedAt" = now()
           WHERE id = $3 AND "userId" = $4"#,
    )
    .bind(bot_id)
    .bind(space_id)
    .bind(identity_id)
    .bind(user_id)
    .execute(&mut *tx)
    .await;
    match updated {
        Ok(result) if result.rows_affected() == 0 => {
            // Unlinked (or handed over) after the handler's
            // pre-read: the identity is no longer theirs.
            tx.rollback().await.ok();
            return Ok(SetBotOutcome::NotLinkable);
        }
        Ok(_) => {}
        Err(error) => {
            tx.rollback().await.ok();
            let db_error = DbError::from(error);
            if is_unique_violation(&db_error) {
                return Ok(SetBotOutcome::AlreadyLinked);
            }
            return Err(db_error);
        }
    }
    let row = sqlx::query(sqlx::AssertSqlSafe(
        format!(r#"SELECT {IDENTITY_COLUMNS} FROM messaging_identities WHERE id = $1"#).as_str(),
    ))
    .bind(identity_id)
    .fetch_one(&mut *tx)
    .await?;
    let identity = identity_from(&row)?;
    tx.commit().await?;
    Ok(SetBotOutcome::Updated(Box::new(identity)))
}

/// Deletes the caller's own identity (A16); `false` when
/// it is not theirs.
pub async fn unlink_identity(pool: &PgPool, identity_id: &str, user_id: &str) -> Result<bool> {
    let deleted =
        sqlx::query(r#"DELETE FROM messaging_identities WHERE id = $1 AND "userId" = $2"#)
            .bind(identity_id)
            .bind(user_id)
            .execute(pool)
            .await?;
    Ok(deleted.rows_affected() > 0)
}

/// One identity of the caller by id (A15's ownership read).
pub async fn load_own_identity(
    pool: &PgPool,
    identity_id: &str,
    user_id: &str,
) -> Result<Option<MessagingIdentity>> {
    let row = sqlx::query(sqlx::AssertSqlSafe(
        format!(
            r#"SELECT {IDENTITY_COLUMNS} FROM messaging_identities
               WHERE id = $1 AND "userId" = $2 ORDER BY "createdAt" ASC LIMIT 1"#
        )
        .as_str(),
    ))
    .bind(identity_id)
    .bind(user_id)
    .fetch_optional(pool)
    .await?;
    row.as_ref().map(identity_from).transpose()
}

/// One channel membership as the DTO carries it (A17).
#[derive(Clone, Debug)]
pub struct ChannelMembershipRow {
    pub id: String,
    pub channel_id: String,
    pub identity_id: String,
    pub provider: String,
    pub name: Option<String>,
    pub status: String,
    pub member_count: i64,
}

fn channel_row(row: &sqlx::postgres::PgRow) -> Result<ChannelMembershipRow> {
    Ok(ChannelMembershipRow {
        id: column(row, "id")?,
        channel_id: column(row, "channelId")?,
        identity_id: column(row, "identityId")?,
        provider: column(row, "provider")?,
        name: column(row, "name")?,
        status: column(row, "status")?,
        member_count: column(row, "member_count")?,
    })
}

const CHANNEL_DTO_SQL: &str = r#"SELECT m.id, m."channelId", m."identityId", c.provider, c.name,
       m.status,
       (SELECT COUNT(*) FROM messaging_channel_members am
        WHERE am."channelId" = m."channelId"
          AND am.status IN ('invited', 'approved')) AS member_count
FROM messaging_channel_members m
JOIN messaging_channels c ON c.id = m."channelId""#;

/// The caller's channel memberships, newest change first
/// (A17).
pub async fn list_channel_memberships(
    pool: &PgPool,
    user_id: &str,
) -> Result<Vec<ChannelMembershipRow>> {
    let mine: Vec<String> =
        sqlx::query_scalar(r#"SELECT id FROM messaging_identities WHERE "userId" = $1"#)
            .bind(user_id)
            .fetch_all(pool)
            .await?;
    if mine.is_empty() {
        return Ok(Vec::new());
    }
    let sql = format!(
        "{CHANNEL_DTO_SQL} WHERE m.\"identityId\" = ANY($1) ORDER BY m.\"updatedAt\" DESC, m.id DESC"
    );
    let rows = sqlx::query(sqlx::AssertSqlSafe(sql.as_str()))
        .bind(&mine)
        .fetch_all(pool)
        .await?;
    rows.iter().map(channel_row).collect()
}

async fn own_membership(
    pool: &PgPool,
    membership_id: &str,
    identity_ids: &[String],
) -> Result<Option<ChannelMembershipRow>> {
    if identity_ids.is_empty() {
        return Ok(None);
    }
    let sql = format!("{CHANNEL_DTO_SQL} WHERE m.id = $1 AND m.\"identityId\" = ANY($2)");
    let row = sqlx::query(sqlx::AssertSqlSafe(sql.as_str()))
        .bind(membership_id)
        .bind(identity_ids)
        .fetch_optional(pool)
        .await?;
    row.as_ref().map(channel_row).transpose()
}

/// Answers an invitation (A18): only from `invited`, by
/// conditional update, so a raced leave or sweep wins.
pub async fn respond_channel(
    pool: &PgPool,
    membership_id: &str,
    identity_ids: &[String],
    accept: bool,
) -> Result<Option<ChannelMembershipRow>> {
    let Some(found) = own_membership(pool, membership_id, identity_ids).await? else {
        return Ok(None);
    };
    if found.status != "invited" {
        return Ok(None);
    }
    let updated = sqlx::query(
        r#"UPDATE messaging_channel_members SET status = $1, "updatedAt" = now()
           WHERE id = $2 AND status = 'invited'"#,
    )
    .bind(if accept { "approved" } else { "declined" })
    .bind(membership_id)
    .execute(pool)
    .await?;
    if updated.rows_affected() == 0 {
        return Ok(None);
    }
    own_membership(pool, membership_id, identity_ids).await
}

/// Leaves a channel membership (A18, TS route): the
/// caller's membership moves to `left`.
pub async fn leave_channel(
    pool: &PgPool,
    membership_id: &str,
    identity_ids: &[String],
) -> Result<bool> {
    let Some(_) = own_membership(pool, membership_id, identity_ids).await? else {
        return Ok(false);
    };
    sqlx::query(
        r#"UPDATE messaging_channel_members SET status = 'left', "updatedAt" = now()
           WHERE id = $1"#,
    )
    .bind(membership_id)
    .execute(pool)
    .await?;
    Ok(true)
}
