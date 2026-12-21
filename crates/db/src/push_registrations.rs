//! Per-account push registrations (MSG-21): the token
//! store every other area reads. TS source:
//! `packages/adapters/src/notifications/push-token-store.ts`.
//! Rows live under the system row-security policy and the
//! tokens are sealed with `push-token:<userId>` as the
//! record id. `call_push_devices` (MTG-15) does not exist
//! yet, so ending a session covers its rows from here.

use rakazo_auth::secret_seal::{open_secret, seal_secret};
use sqlx::{PgPool, Row};

use crate::error::{DbError, Result};
use crate::system_tx::{Isolation, begin, is_conflict, lock_name};

/// One registered device. The token is secret: `Debug`
/// shows only the digest (E3).
pub struct PushDevice {
    pub token: String,
    pub digest: String,
    pub session_id: String,
    pub android_sender: bool,
}

impl std::fmt::Debug for PushDevice {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("PushDevice")
            .field("digest", &self.digest)
            .field("session_id", &self.session_id)
            .field("android_sender", &self.android_sender)
            .finish_non_exhaustive()
    }
}

/// Why registering stopped (TS `PushSessionEndedError`).
#[derive(Debug)]
pub enum RegisterError {
    SessionEnded,
    Database(DbError),
}

impl From<DbError> for RegisterError {
    fn from(error: DbError) -> Self {
        Self::Database(error)
    }
}

impl From<sqlx::Error> for RegisterError {
    fn from(error: sqlx::Error) -> Self {
        Self::Database(DbError::Sqlx(error))
    }
}

/// The token digest (E3): lower-case hex SHA-256 of the
/// trimmed token (TS `credentialDigest`).
pub fn token_digest(token: &str) -> String {
    use sha2::{Digest, Sha256};
    format!("{:x}", Sha256::digest(token.trim().as_bytes()))
}

fn user_lock(user_id: &str) -> String {
    format!("push-user:{user_id}")
}

/// Registers one device token for a session (E3-E7):
/// seal, then in one transaction lock the token and the
/// account, prove the session is alive under lock, evict
/// the token's previous account and the session's previous
/// token, and upsert. Serialization failures retry the
/// whole transaction (at most 3 tries).
pub async fn register(
    pool: &PgPool,
    encryption_key: &str,
    user_id: &str,
    session_id: &str,
    token: &str,
    android_sender: bool,
) -> std::result::Result<(), RegisterError> {
    let value = token.trim();
    if value.is_empty() {
        return Err(RegisterError::Database(DbError::Message(
            "Push token is empty".to_owned(),
        )));
    }
    let digest = token_digest(value);
    let ciphertext = seal_secret(encryption_key, &format!("push-token:{user_id}"), value);
    let presentation: Option<&str> = android_sender.then_some("android_sender");
    let mut attempt = 0u32;
    loop {
        attempt += 1;
        match register_once(
            pool,
            user_id,
            session_id,
            &digest,
            &ciphertext,
            presentation,
        )
        .await
        {
            Ok(()) => return Ok(()),
            Err(RegisterError::SessionEnded) => return Err(RegisterError::SessionEnded),
            Err(RegisterError::Database(DbError::Sqlx(error))) if is_conflict(&error) => {
                if attempt >= 3 {
                    return Err(RegisterError::Database(DbError::Sqlx(error)));
                }
            }
            Err(error) => return Err(error),
        }
    }
}

async fn register_once(
    pool: &PgPool,
    user_id: &str,
    session_id: &str,
    digest: &str,
    ciphertext: &str,
    presentation: Option<&str>,
) -> std::result::Result<(), RegisterError> {
    let mut tx = begin(
        pool,
        "register a notification device",
        Isolation::ReadCommitted,
    )
    .await
    .map_err(RegisterError::from)?;
    lock_name(&mut tx, &format!("push-token:{digest}")).await?;
    lock_name(&mut tx, &user_lock(user_id)).await?;
    let session: Option<String> = sqlx::query_scalar(
        r#"SELECT id FROM "session"
           WHERE id = $1 AND "userId" = $2 AND "expiresAt" > CURRENT_TIMESTAMP FOR UPDATE"#,
    )
    .bind(session_id)
    .bind(user_id)
    .fetch_optional(&mut *tx)
    .await?;
    if session.is_none() {
        return Err(RegisterError::SessionEnded);
    }
    sqlx::query(
        r#"DELETE FROM push_registrations
           WHERE ("tokenDigest" = $1 AND "userId" <> $2)
              OR ("userId" = $2 AND "sessionId" = $3 AND "tokenDigest" <> $1)"#,
    )
    .bind(digest)
    .bind(user_id)
    .bind(session_id)
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        r#"INSERT INTO push_registrations
             ("userId", "tokenDigest", "sessionId", ciphertext, presentation, "updatedAt")
           VALUES ($1,$2,$3,$4,$5,now())
           ON CONFLICT ("userId", "tokenDigest") DO UPDATE
             SET ciphertext = EXCLUDED.ciphertext,
                 "sessionId" = EXCLUDED."sessionId",
                 presentation = EXCLUDED.presentation,
                 "updatedAt" = now()"#,
    )
    .bind(user_id)
    .bind(digest)
    .bind(session_id)
    .bind(ciphertext)
    .bind(presentation)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(())
}

/// Lists one account's devices, opening each token (E13).
/// A row that does not open is skipped with a warning
/// naming its digest (the stated deviation from TS, which
/// fails the whole call).
pub async fn list(pool: &PgPool, encryption_key: &str, user_id: &str) -> Result<Vec<PushDevice>> {
    let mut tx = begin(
        pool,
        "load an account's notification devices",
        Isolation::ReadCommitted,
    )
    .await?;
    let rows = sqlx::query(
        r#"SELECT "tokenDigest", "sessionId", ciphertext, presentation
           FROM push_registrations WHERE "userId" = $1"#,
    )
    .bind(user_id)
    .fetch_all(&mut *tx)
    .await?;
    tx.rollback().await?;
    let mut devices = Vec::with_capacity(rows.len());
    for row in &rows {
        let digest: String = row.try_get("tokenDigest").unwrap_or_default();
        let ciphertext: String = row.try_get("ciphertext").unwrap_or_default();
        match open_secret(
            encryption_key,
            &format!("push-token:{user_id}"),
            &ciphertext,
        ) {
            Ok(token) => devices.push(PushDevice {
                token,
                digest,
                session_id: row.try_get("sessionId").unwrap_or_default(),
                android_sender: row
                    .try_get::<Option<String>, _>("presentation")
                    .unwrap_or_default()
                    .as_deref()
                    == Some("android_sender"),
            }),
            Err(error) => {
                tracing::warn!(digest = %digest, error = %error, "push registration does not open; skipped");
            }
        }
    }
    Ok(devices)
}

/// Removes all of an account's registrations, or one
/// digest of theirs (E12).
pub async fn remove(pool: &PgPool, user_id: &str, digest: Option<&str>) -> Result<()> {
    let mut tx = begin(
        pool,
        "remove an account's notification devices",
        Isolation::ReadCommitted,
    )
    .await?;
    lock_name(&mut tx, &user_lock(user_id)).await?;
    sqlx::query(
        r#"DELETE FROM push_registrations
           WHERE "userId" = $1 AND ($2::text IS NULL OR "tokenDigest" = $2)"#,
    )
    .bind(user_id)
    .bind(digest)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(())
}

/// Ends a session's registrations (E10, E11): without a
/// next session both tables' rows go; with one they move
/// when it is alive for this account, and go when it is
/// not. `call_push_devices` rows ride along until MTG-15
/// owns that table.
pub async fn end_session(
    pool: &PgPool,
    user_id: &str,
    session_id: &str,
    next_session_id: Option<&str>,
) -> Result<()> {
    let mut tx = begin(
        pool,
        "revoke or retarget a session's notification registration",
        Isolation::ReadCommitted,
    )
    .await?;
    lock_name(&mut tx, &user_lock(user_id)).await?;
    match next_session_id {
        None => {
            sqlx::query(
                r#"DELETE FROM call_push_devices WHERE "userId" = $1 AND "sessionId" = $2"#,
            )
            .bind(user_id)
            .bind(session_id)
            .execute(&mut *tx)
            .await?;
            sqlx::query(
                r#"DELETE FROM push_registrations WHERE "userId" = $1 AND "sessionId" = $2"#,
            )
            .bind(user_id)
            .bind(session_id)
            .execute(&mut *tx)
            .await?;
        }
        Some(next) => {
            let alive: Option<String> = sqlx::query_scalar(
                r#"SELECT id FROM "session"
                   WHERE id = $1 AND "userId" = $2 AND "expiresAt" > $3"#,
            )
            .bind(next)
            .bind(user_id)
            .bind(chrono::Utc::now().naive_utc())
            .fetch_optional(&mut *tx)
            .await?;
            if alive.is_none() {
                sqlx::query(
                    r#"DELETE FROM call_push_devices WHERE "userId" = $1 AND "sessionId" = $2"#,
                )
                .bind(user_id)
                .bind(session_id)
                .execute(&mut *tx)
                .await?;
                sqlx::query(
                    r#"DELETE FROM push_registrations WHERE "userId" = $1 AND "sessionId" = $2"#,
                )
                .bind(user_id)
                .bind(session_id)
                .execute(&mut *tx)
                .await?;
            } else {
                sqlx::query(
                    r#"UPDATE call_push_devices SET "sessionId" = $3
                       WHERE "userId" = $1 AND "sessionId" = $2"#,
                )
                .bind(user_id)
                .bind(session_id)
                .bind(next)
                .execute(&mut *tx)
                .await?;
                sqlx::query(
                    r#"UPDATE push_registrations SET "sessionId" = $3, "updatedAt" = now()
                       WHERE "userId" = $1 AND "sessionId" = $2"#,
                )
                .bind(user_id)
                .bind(session_id)
                .bind(next)
                .execute(&mut *tx)
                .await?;
            }
        }
    }
    tx.commit().await?;
    Ok(())
}
