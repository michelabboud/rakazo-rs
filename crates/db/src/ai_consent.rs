//! AI data-sharing consent rows (ACC-7): what this person allowed
//! or declined, in this space, at the present disclosure version.
//! TS source: apps/api/src/account/ai-consent.ts (writes),
//! packages/adapters/src/models/model-ai-recipient.ts (readers).
//!
//! Every function runs on the caller's connection/transaction and
//! names the user and space itself; rows of an older version count
//! as neither allowed nor declined.

use std::collections::HashSet;

use sqlx::PgConnection;

use rakazo_contracts::account::AI_DISCLOSURE_VERSION;

use crate::error::Result;

/// The keys this person allowed and declined in this space at the
/// present version.
pub async fn rows(
    conn: &mut PgConnection,
    user_id: &str,
    space_id: &str,
) -> Result<(HashSet<String>, HashSet<String>)> {
    let allowed: Vec<String> = sqlx::query_scalar(
        r#"SELECT "recipientKey" FROM ai_data_consents
           WHERE "userId" = $1 AND "spaceId" = $2 AND version = $3"#,
    )
    .bind(user_id)
    .bind(space_id)
    .bind(AI_DISCLOSURE_VERSION)
    .fetch_all(&mut *conn)
    .await?;
    let declined: Vec<String> = sqlx::query_scalar(
        r#"SELECT "recipientKey" FROM ai_data_declines
           WHERE "userId" = $1 AND "spaceId" = $2 AND version = $3"#,
    )
    .bind(user_id)
    .bind(space_id)
    .bind(AI_DISCLOSURE_VERSION)
    .fetch_all(&mut *conn)
    .await?;
    Ok((
        allowed.into_iter().collect(),
        declined.into_iter().collect(),
    ))
}

/// Whether this recipient is allowed for this person in this space
/// at the present version (the apps ask before sending).
pub async fn is_allowed(
    conn: &mut PgConnection,
    user_id: &str,
    space_id: &str,
    key: &str,
) -> Result<bool> {
    let found: Option<String> = sqlx::query_scalar(
        r#"SELECT "recipientKey" FROM ai_data_consents
           WHERE "userId" = $1 AND "spaceId" = $2 AND "recipientKey" = $3 AND version = $4"#,
    )
    .bind(user_id)
    .bind(space_id)
    .bind(key)
    .bind(AI_DISCLOSURE_VERSION)
    .fetch_optional(&mut *conn)
    .await?;
    Ok(found.is_some())
}

/// The keys this person declined ("not now") in this space at the
/// present version; helpers and backups skip them.
pub async fn declined_keys(
    conn: &mut PgConnection,
    user_id: &str,
    space_id: &str,
) -> Result<HashSet<String>> {
    Ok(rows(conn, user_id, space_id).await?.1)
}

/// Allow keys (W2): their declines go, each key gets a consent row
/// of the present version in the caller's transaction.
pub async fn allow(
    conn: &mut PgConnection,
    user_id: &str,
    space_id: &str,
    keys: &[String],
) -> Result<()> {
    sqlx::query(
        r#"DELETE FROM ai_data_declines
           WHERE "userId" = $1 AND "spaceId" = $2 AND "recipientKey" = ANY($3)"#,
    )
    .bind(user_id)
    .bind(space_id)
    .bind(keys)
    .execute(&mut *conn)
    .await?;
    for key in keys {
        sqlx::query(
            r#"INSERT INTO ai_data_consents ("userId", "spaceId", "recipientKey", version, "grantedAt")
               VALUES ($1, $2, $3, $4, now())
               ON CONFLICT ("userId", "spaceId", "recipientKey")
               DO UPDATE SET version = EXCLUDED.version, "grantedAt" = now()"#,
        )
        .bind(user_id)
        .bind(space_id)
        .bind(key)
        .bind(AI_DISCLOSURE_VERSION)
        .execute(&mut *conn)
        .await?;
    }
    Ok(())
}

/// Decline keys (W3): upserted decline rows; an existing consent
/// row stays.
pub async fn decline(
    conn: &mut PgConnection,
    user_id: &str,
    space_id: &str,
    keys: &[String],
) -> Result<()> {
    for key in keys {
        sqlx::query(
            r#"INSERT INTO ai_data_declines ("userId", "spaceId", "recipientKey", version, "declinedAt")
               VALUES ($1, $2, $3, $4, now())
               ON CONFLICT ("userId", "spaceId", "recipientKey")
               DO UPDATE SET version = EXCLUDED.version, "declinedAt" = now()"#,
        )
        .bind(user_id)
        .bind(space_id)
        .bind(key)
        .bind(AI_DISCLOSURE_VERSION)
        .execute(&mut *conn)
        .await?;
    }
    Ok(())
}

/// Withdraw consent and declines (W4): one key, or all when `key`
/// is `None`. Unknown keys are not an error.
pub async fn revoke(
    conn: &mut PgConnection,
    user_id: &str,
    space_id: &str,
    key: Option<&str>,
) -> Result<()> {
    sqlx::query(
        r#"DELETE FROM ai_data_consents
           WHERE "userId" = $1 AND "spaceId" = $2 AND ($3::text IS NULL OR "recipientKey" = $3)"#,
    )
    .bind(user_id)
    .bind(space_id)
    .bind(key)
    .execute(&mut *conn)
    .await?;
    sqlx::query(
        r#"DELETE FROM ai_data_declines
           WHERE "userId" = $1 AND "spaceId" = $2 AND ($3::text IS NULL OR "recipientKey" = $3)"#,
    )
    .bind(user_id)
    .bind(space_id)
    .bind(key)
    .execute(&mut *conn)
    .await?;
    Ok(())
}
