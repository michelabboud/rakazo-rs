//! Wallet rows (BIL-16): loading, the sign-in claim,
//! poll release, removal while the row still holds
//! the read value, and the connected update. Every
//! write that replaces a sealed value compares the
//! ciphertext that was read, so a newer connect
//! survives an older reader (W15).

use chrono::{DateTime, Utc};
use sqlx::{PgConnection, PgPool, Postgres, Row, Transaction};

use super::{POLL_CLAIM_MS, Result};

/// One `payment_wallets` row.
#[derive(Clone, Debug, PartialEq)]
pub struct WalletRow {
    pub id: String,
    pub user_id: String,
    pub provider: String,
    pub status: String,
    pub ciphertext: String,
    pub verification_url: Option<String>,
    pub user_code: Option<String>,
    pub expires_at: Option<DateTime<Utc>>,
    pub next_poll_at: Option<DateTime<Utc>>,
    pub poll_interval_ms: Option<i64>,
    pub refresh_at: Option<DateTime<Utc>>,
    pub connected_at: Option<DateTime<Utc>>,
}

fn naive(row: &sqlx::postgres::PgRow, col: &str) -> Option<DateTime<Utc>> {
    row.get::<Option<chrono::NaiveDateTime>, _>(col)
        .map(|value| value.and_utc())
}

fn from_row(row: sqlx::postgres::PgRow) -> WalletRow {
    WalletRow {
        id: row.get("id"),
        user_id: row.get("userId"),
        provider: row.get("provider"),
        status: row.get("status"),
        ciphertext: row.get("ciphertext"),
        verification_url: row.get("verificationUrl"),
        user_code: row.get("userCode"),
        expires_at: naive(&row, "expiresAt"),
        next_poll_at: naive(&row, "nextPollAt"),
        poll_interval_ms: row.get::<Option<i32>, _>("pollIntervalMs").map(i64::from),
        refresh_at: naive(&row, "refreshAt"),
        connected_at: naive(&row, "connectedAt"),
    }
}

const LOAD_WALLET_SQL: &str = r#"SELECT id, "userId", provider, status, ciphertext,
    "verificationUrl", "userCode", "expiresAt", "nextPollAt", "pollIntervalMs",
    "refreshAt", "connectedAt"
    FROM payment_wallets WHERE "userId" = $1"#;

/// The person's row, any provider.
pub async fn load_wallet(pool: &PgPool, user_id: &str) -> Result<Option<WalletRow>> {
    let row = sqlx::query(LOAD_WALLET_SQL)
        .bind(user_id)
        .fetch_optional(pool)
        .await?;
    Ok(row.map(from_row))
}

/// The person's row inside a transaction (after the
/// wallet lock).
pub async fn load_wallet_tx(
    tx: &mut PgConnection,
    user_id: &str,
) -> Result<Option<WalletRow>> {
    let row = sqlx::query(LOAD_WALLET_SQL)
        .bind(user_id)
        .fetch_optional(&mut *tx)
        .await?;
    Ok(row.map(from_row))
}

/// The fields of one wallet row write (W3).
pub struct WalletWrite<'a> {
    pub id: &'a str,
    pub user_id: &'a str,
    pub provider: &'a str,
    pub status: &'a str,
    pub ciphertext: &'a str,
    pub verification_url: Option<&'a str>,
    pub user_code: Option<&'a str>,
    pub expires_at: Option<DateTime<Utc>>,
    pub next_poll_at: Option<DateTime<Utc>>,
    pub poll_interval_ms: Option<i64>,
    pub refresh_at: Option<DateTime<Utc>>,
    pub connected_at: Option<DateTime<Utc>>,
}

/// Insert or replace the person's row inside the
/// caller's transaction (W3). The id survives a
/// replace, as in TS's upsert.
#[allow(clippy::too_many_arguments)]
pub async fn upsert_wallet_tx(
    tx: &mut Transaction<'_, Postgres>,
    write: &WalletWrite<'_>,
) -> Result<()> {
    let WalletWrite {
        id,
        user_id,
        provider,
        status,
        ciphertext,
        verification_url,
        user_code,
        expires_at,
        next_poll_at,
        poll_interval_ms,
        refresh_at,
        connected_at,
    } = write;
    sqlx::query(
        r#"INSERT INTO payment_wallets
             (id, "userId", provider, status, ciphertext, "verificationUrl", "userCode",
              "expiresAt", "nextPollAt", "pollIntervalMs", "refreshAt", "connectedAt", "updatedAt")
           VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, clock_timestamp())
           ON CONFLICT ("userId") DO UPDATE SET
             provider = EXCLUDED.provider, status = EXCLUDED.status,
             ciphertext = EXCLUDED.ciphertext,
             "verificationUrl" = EXCLUDED."verificationUrl",
             "userCode" = EXCLUDED."userCode", "expiresAt" = EXCLUDED."expiresAt",
             "nextPollAt" = EXCLUDED."nextPollAt",
             "pollIntervalMs" = EXCLUDED."pollIntervalMs",
             "refreshAt" = EXCLUDED."refreshAt",
             "connectedAt" = EXCLUDED."connectedAt",
             "updatedAt" = EXCLUDED."updatedAt""#,
    )
    .bind(id)
    .bind(user_id)
    .bind(provider)
    .bind(status)
    .bind(ciphertext)
    .bind(verification_url)
    .bind(user_code)
    .bind(expires_at.map(|at| at.naive_utc()))
    .bind(next_poll_at.map(|at| at.naive_utc()))
    .bind(poll_interval_ms.map(|v| v as i32))
    .bind(refresh_at.map(|at| at.naive_utc()))
    .bind(connected_at.map(|at| at.naive_utc()))
    .execute(&mut **tx)
    .await?;
    Ok(())
}

/// Claim one sign-in check (W7): move `nextPollAt`
/// past the provider timeout where the row still
/// matches the read id, sealed value, status and
/// next-check time (compared at millisecond
/// precision through the bound read value).
pub async fn claim_poll(pool: &PgPool, row: &WalletRow, now: DateTime<Utc>) -> Result<bool> {
    let claimed_at = now + chrono::Duration::milliseconds(POLL_CLAIM_MS);
    let updated = sqlx::query(
        r#"UPDATE payment_wallets SET "nextPollAt" = $4, "updatedAt" = clock_timestamp()
           WHERE id = $1 AND ciphertext = $2 AND status = 'connecting'
             AND "nextPollAt" IS NOT DISTINCT FROM $3::timestamp"#,
    )
    .bind(&row.id)
    .bind(&row.ciphertext)
    .bind(row.next_poll_at.map(|at| at.naive_utc()))
    .bind(claimed_at.naive_utc())
    .execute(pool)
    .await?;
    Ok(updated.rows_affected() > 0)
}

/// End a sign-in check: the next one may start after
/// `interval_ms`, and the interval is stored (W8).
pub async fn release_poll(pool: &PgPool, row: &WalletRow, interval_ms: i64) -> Result<()> {
    let next = Utc::now() + chrono::Duration::milliseconds(interval_ms);
    sqlx::query(
        r#"UPDATE payment_wallets
           SET "nextPollAt" = $3, "pollIntervalMs" = $4, "updatedAt" = clock_timestamp()
           WHERE id = $1 AND ciphertext = $2 AND status = 'connecting'"#,
    )
    .bind(&row.id)
    .bind(&row.ciphertext)
    .bind(next.naive_utc())
    .bind(interval_ms as i32)
    .execute(pool)
    .await?;
    Ok(())
}

/// Mark the row connected where it still holds the
/// sign-in's sealed value (W10). Returns whether the
/// row was updated.
pub async fn mark_connected_tx(
    tx: &mut PgConnection,
    row: &WalletRow,
    ciphertext: &str,
    refresh_at: Option<DateTime<Utc>>,
    connected_at: DateTime<Utc>,
) -> Result<bool> {
    let updated = sqlx::query(
        r#"UPDATE payment_wallets SET
             status = 'connected', ciphertext = $3, "verificationUrl" = NULL,
             "userCode" = NULL, "expiresAt" = NULL, "nextPollAt" = NULL,
             "refreshAt" = $4, "connectedAt" = $5, "updatedAt" = clock_timestamp()
           WHERE id = $1 AND ciphertext = $2"#,
    )
    .bind(&row.id)
    .bind(&row.ciphertext)
    .bind(ciphertext)
    .bind(refresh_at.map(|at| at.naive_utc()))
    .bind(connected_at.naive_utc())
    .execute(&mut *tx)
    .await?;
    Ok(updated.rows_affected() > 0)
}

/// Replace the stored credential under the wallet
/// lock (W14's write). The caller compares and locks.
pub async fn store_credential_tx(
    tx: &mut PgConnection,
    row_id: &str,
    ciphertext: &str,
    refresh_at: Option<DateTime<Utc>>,
) -> Result<()> {
    sqlx::query(
        r#"UPDATE payment_wallets
           SET ciphertext = $2, "refreshAt" = $3, "updatedAt" = clock_timestamp()
           WHERE id = $1"#,
    )
    .bind(row_id)
    .bind(ciphertext)
    .bind(refresh_at.map(|at| at.naive_utc()))
    .execute(&mut *tx)
    .await?;
    Ok(())
}
