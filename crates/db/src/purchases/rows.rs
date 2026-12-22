//! Purchase rows (BIL-17): loads scoped to a bot or
//! an operation key, the create upsert, the seen-status
//! transition, the settle update, and the sweep's due
//! list. `updatedAt` is written by hand in every
//! update and compared at milliseconds.

use chrono::{DateTime, Utc};
use sqlx::{PgConnection, PgPool, Row};

use super::{PurchaseRow, Result};

pub(crate) fn purchase_row_from(row: sqlx::postgres::PgRow) -> PurchaseRow {
    let naive = |col: &str| -> Option<DateTime<Utc>> {
        row.get::<Option<chrono::NaiveDateTime>, _>(col)
            .map(|value| value.and_utc())
    };
    PurchaseRow {
        id: row.get("id"),
        operation_key: row.get("operationKey"),
        space_id: row.get("spaceId"),
        user_id: row.get("userId"),
        bot_id: row.get("botId"),
        thread_id: row.get("threadId"),
        thread_generation: row.get("threadGeneration"),
        provider: row.get("provider"),
        remote_id: row.get("remoteId"),
        merchant_name: row.get("merchantName"),
        merchant_url: row.get("merchantUrl"),
        amount: row.get::<i32, _>("amount") as i64,
        currency: row.get("currency"),
        status: row.get("status"),
        approval_url: row.get("approvalUrl"),
        next_poll_at: naive("nextPollAt"),
        woken_status: row.get("wokenStatus"),
        credential_type: row.get("credentialType"),
        merchant_account_id: row.get("merchantAccountId"),
        payment_challenge: row.get("paymentChallenge"),
        request_ciphertext: row.get("requestCiphertext"),
        card_ciphertext: row.get("cardCiphertext"),
        token_ciphertext: row.get("tokenCiphertext"),
        created_at: naive("createdAt").unwrap_or_default(),
        updated_at: naive("updatedAt").unwrap_or_default(),
    }
}

const LOAD_BY_KEY_SQL: &str = "SELECT id, \"operationKey\", \"spaceId\", \"userId\", \"botId\", \"threadId\", \"threadGeneration\", provider, \"remoteId\", \"merchantName\", \"merchantUrl\", amount, currency, status, \"approvalUrl\", \"nextPollAt\", \"wokenStatus\", \"credentialType\", \"merchantAccountId\", \"paymentChallenge\", \"requestCiphertext\", \"cardCiphertext\", \"tokenCiphertext\", \"createdAt\", \"updatedAt\" FROM purchases WHERE \"operationKey\" = $1";
const LOAD_BOT_SQL: &str = "SELECT id, \"operationKey\", \"spaceId\", \"userId\", \"botId\", \"threadId\", \"threadGeneration\", provider, \"remoteId\", \"merchantName\", \"merchantUrl\", amount, currency, status, \"approvalUrl\", \"nextPollAt\", \"wokenStatus\", \"credentialType\", \"merchantAccountId\", \"paymentChallenge\", \"requestCiphertext\", \"cardCiphertext\", \"tokenCiphertext\", \"createdAt\", \"updatedAt\" FROM purchases WHERE id = $1 AND \"spaceId\" = $2 AND \"userId\" = $3 AND \"botId\" = $4";
const LOAD_BY_ID_SQL: &str = "SELECT id, \"operationKey\", \"spaceId\", \"userId\", \"botId\", \"threadId\", \"threadGeneration\", provider, \"remoteId\", \"merchantName\", \"merchantUrl\", amount, currency, status, \"approvalUrl\", \"nextPollAt\", \"wokenStatus\", \"credentialType\", \"merchantAccountId\", \"paymentChallenge\", \"requestCiphertext\", \"cardCiphertext\", \"tokenCiphertext\", \"createdAt\", \"updatedAt\" FROM purchases WHERE id = $1";

/// A purchase by its operation key (C1).
pub async fn load_by_operation_key(
    pool: &PgPool,
    operation_key: &str,
) -> Result<Option<PurchaseRow>> {
    let row = sqlx::query(LOAD_BY_KEY_SQL)
        .bind(operation_key)
        .fetch_optional(pool)
        .await?;
    Ok(row.map(purchase_row_from))
}

/// The bot's own purchase (S1/F1): space, user and
/// bot must all match.
pub async fn find_bot_purchase(
    pool: &PgPool,
    space_id: &str,
    user_id: &str,
    bot_id: &str,
    id: &str,
) -> Result<Option<PurchaseRow>> {
    let row = sqlx::query(LOAD_BOT_SQL)
    .bind(id)
    .bind(space_id)
    .bind(user_id)
    .bind(bot_id)
    .fetch_optional(pool)
    .await?;
    Ok(row.map(purchase_row_from))
}

/// A purchase by operation key inside a transaction.
pub async fn load_by_operation_key_tx(
    tx: &mut PgConnection,
    operation_key: &str,
) -> Result<Option<PurchaseRow>> {
    let row = sqlx::query(LOAD_BY_KEY_SQL)
        .bind(operation_key)
        .fetch_optional(&mut *tx)
        .await?;
    Ok(row.map(purchase_row_from))
}

/// A purchase by id inside a transaction (settle).
pub async fn load_by_id_tx(
    tx: &mut PgConnection,
    id: &str,
) -> Result<Option<PurchaseRow>> {
    let row = sqlx::query(LOAD_BY_ID_SQL)
        .bind(id)
        .fetch_optional(&mut *tx)
        .await?;
    Ok(row.map(purchase_row_from))
}

/// Fields of the create upsert (C5).
pub struct PurchaseInsert<'a> {
    pub id: &'a str,
    pub operation_key: &'a str,
    pub space_id: &'a str,
    pub user_id: &'a str,
    pub bot_id: &'a str,
    pub thread_id: &'a str,
    pub thread_generation: i32,
    pub provider: &'a str,
    pub remote_id: &'a str,
    pub credential_type: &'a str,
    pub merchant_name: &'a str,
    pub merchant_url: &'a str,
    pub merchant_account_id: Option<&'a str>,
    pub payment_challenge: Option<&'a str>,
    pub request_ciphertext: Option<&'a str>,
    pub amount: i64,
    pub currency: &'a str,
    pub status: &'a str,
    pub approval_url: Option<&'a str>,
    pub next_poll_at: Option<DateTime<Utc>>,
    pub woken_status: &'a str,
}

/// Insert, or keep the row that already holds the
/// operation key (C5's `ON CONFLICT DO NOTHING`); the
/// caller reads the existing row back.
pub async fn insert_purchase(
    conn: &mut PgConnection,
    insert: &PurchaseInsert<'_>,
) -> Result<()> {
    sqlx::query(
        r#"INSERT INTO purchases
             (id, "operationKey", "spaceId", "userId", "botId", "threadId", "threadGeneration",
              provider, "remoteId", "merchantName", "merchantUrl", amount, currency, status,
              "approvalUrl", "nextPollAt", "wokenStatus", "credentialType", "merchantAccountId",
              "paymentChallenge", "requestCiphertext", "createdAt", "updatedAt")
           VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, $16, $17, $18, $19, $20, $21, clock_timestamp(), clock_timestamp())
           ON CONFLICT ("operationKey") DO NOTHING"#,
    )
    .bind(insert.id)
    .bind(insert.operation_key)
    .bind(insert.space_id)
    .bind(insert.user_id)
    .bind(insert.bot_id)
    .bind(insert.thread_id)
    .bind(insert.thread_generation)
    .bind(insert.provider)
    .bind(insert.remote_id)
    .bind(insert.merchant_name)
    .bind(insert.merchant_url)
    .bind(insert.amount as i32)
    .bind(insert.currency)
    .bind(insert.status)
    .bind(insert.approval_url)
    .bind(insert.next_poll_at.map(|at| at.naive_utc()))
    .bind(insert.woken_status)
    .bind(insert.credential_type)
    .bind(insert.merchant_account_id)
    .bind(insert.payment_challenge)
    .bind(insert.request_ciphertext)
    .execute(&mut *conn)
    .await?;
    Ok(())
}

/// The seen-status write (S3): only from an allowed
/// earlier status. Returns whether the row changed.
pub async fn record_seen_status_row(
    pool: &PgPool,
    id: &str,
    allowed_prior: &[&str],
    status: &str,
    approval_url: Option<&str>,
    next_poll_at: Option<DateTime<Utc>>,
) -> Result<bool> {
    let updated = sqlx::query(
        r#"UPDATE purchases SET status = $3, "approvalUrl" = $4, "wokenStatus" = $3,
             "nextPollAt" = $5, "updatedAt" = clock_timestamp()
           WHERE id = $1 AND status = ANY($2)"#,
    )
    .bind(id)
    .bind(allowed_prior)
    .bind(status)
    .bind(approval_url)
    .bind(next_poll_at.map(|at| at.naive_utc()))
    .execute(pool)
    .await?;
    Ok(updated.rows_affected() > 0)
}

/// The settle write (J6): only where `updatedAt` is
/// unchanged. `approval_url` of `Some(None)` clears
/// it; `None` leaves it. Returns whether it wrote.
pub async fn settle_row_tx(
    tx: &mut PgConnection,
    row: &PurchaseRow,
    status: &str,
    approval_url: Option<Option<&str>>,
    next_poll_at: Option<DateTime<Utc>>,
    woken_status: Option<&str>,
) -> Result<bool> {
    let updated_at = row.updated_at.naive_utc();
    let result = match approval_url {
        Some(Some(url)) => {
            sqlx::query(
                r#"UPDATE purchases SET status = $3, "approvalUrl" = $4, "nextPollAt" = $5,
                     "wokenStatus" = COALESCE($6, "wokenStatus"), "updatedAt" = clock_timestamp()
                   WHERE id = $1 AND "updatedAt" = $2::timestamp"#,
            )
            .bind(&row.id)
            .bind(updated_at)
            .bind(status)
            .bind(url)
            .bind(next_poll_at.map(|at| at.naive_utc()))
            .bind(woken_status)
            .execute(&mut *tx)
            .await?
        }
        Some(None) => {
            sqlx::query(
                r#"UPDATE purchases SET status = $3, "approvalUrl" = NULL, "nextPollAt" = $4,
                     "wokenStatus" = COALESCE($5, "wokenStatus"), "updatedAt" = clock_timestamp()
                   WHERE id = $1 AND "updatedAt" = $2::timestamp"#,
            )
            .bind(&row.id)
            .bind(updated_at)
            .bind(status)
            .bind(next_poll_at.map(|at| at.naive_utc()))
            .bind(woken_status)
            .execute(&mut *tx)
            .await?
        }
        None => {
            sqlx::query(
                r#"UPDATE purchases SET status = $3, "nextPollAt" = $4,
                     "wokenStatus" = COALESCE($5, "wokenStatus"), "updatedAt" = clock_timestamp()
                   WHERE id = $1 AND "updatedAt" = $2::timestamp"#,
            )
            .bind(&row.id)
            .bind(updated_at)
            .bind(status)
            .bind(next_poll_at.map(|at| at.naive_utc()))
            .bind(woken_status)
            .execute(&mut *tx)
            .await?
        }
    };
    Ok(result.rows_affected() > 0)
}

/// Defer a poll after a failed check (J4): only where
/// `updatedAt` is unchanged. Returns whether it wrote.
pub async fn defer_poll_row(
    pool: &PgPool,
    row: &PurchaseRow,
    next_poll_at: DateTime<Utc>,
) -> Result<bool> {
    let updated = sqlx::query(
        r#"UPDATE purchases SET "nextPollAt" = $3, "updatedAt" = clock_timestamp()
           WHERE id = $1 AND "updatedAt" = $2::timestamp"#,
    )
    .bind(&row.id)
    .bind(row.updated_at.naive_utc())
    .bind(next_poll_at.naive_utc())
    .execute(pool)
    .await?;
    Ok(updated.rows_affected() > 0)
}

/// Seal a card or token value once, only while the
/// column is still NULL (F5). Returns whether this
/// call stored it.
pub async fn seal_once_row(
    pool: &PgPool,
    purchase_id: &str,
    column_is_card: bool,
    ciphertext: &str,
) -> Result<bool> {
    let sql = if column_is_card {
        r#"UPDATE purchases SET "cardCiphertext" = $2, "updatedAt" = clock_timestamp()
           WHERE id = $1 AND "cardCiphertext" IS NULL"#
    } else {
        r#"UPDATE purchases SET "tokenCiphertext" = $2, "updatedAt" = clock_timestamp()
           WHERE id = $1 AND "tokenCiphertext" IS NULL"#
    };
    let updated = sqlx::query(sql)
        .bind(purchase_id)
        .bind(ciphertext)
        .execute(pool)
        .await?;
    Ok(updated.rows_affected() > 0)
}

/// Recent sealed purchases of one bot, for redaction
/// loading (F6).
pub async fn load_redaction_rows(
    pool: &PgPool,
    space_id: &str,
    user_id: &str,
    bot_id: &str,
    since: DateTime<Utc>,
) -> Result<Vec<(String, Option<String>, Option<String>)>> {
    let rows = sqlx::query(
        r#"SELECT id, "cardCiphertext", "tokenCiphertext" FROM purchases
           WHERE "spaceId" = $1 AND "userId" = $2 AND "botId" = $3
             AND ("cardCiphertext" IS NOT NULL OR "tokenCiphertext" IS NOT NULL)
             AND "createdAt" >= $4"#,
    )
    .bind(space_id)
    .bind(user_id)
    .bind(bot_id)
    .bind(since.naive_utc())
    .fetch_all(pool)
    .await?;
    Ok(rows
        .into_iter()
        .map(|row| (row.get("id"), row.get("cardCiphertext"), row.get("tokenCiphertext")))
        .collect())
}

/// Purchases whose poll is due, oldest first (J9).
pub async fn load_due_purchases(
    pool: &PgPool,
    provider_id: &str,
    now: DateTime<Utc>,
    limit: i64,
) -> Result<Vec<String>> {
    let rows = sqlx::query_scalar::<_, String>(
        r#"SELECT id FROM purchases
           WHERE provider = $1 AND "nextPollAt" <= $2
           ORDER BY "nextPollAt" ASC, id ASC LIMIT $3"#,
    )
    .bind(provider_id)
    .bind(now.naive_utc())
    .bind(limit as i32)
    .fetch_all(pool)
    .await?;
    Ok(rows)
}
