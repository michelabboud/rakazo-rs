//! A person's limit on what their bots may pay to
//! shops, and the payments counted against it
//! (BIL-15). TS roots: `packages/db/src/billing/
//! spending.ts` (limit, verdicts, recording, status)
//! and `spending-gate.ts` (which wallet statuses stop
//! counting). One transaction-wide advisory lock per
//! person serializes counting and limit changes; the
//! clock is read after the lock, so a payment that
//! waited past a reset belongs to the new period.

use chrono::{DateTime, Utc};
use sqlx::{PgConnection, PgPool, Row};

use rakazo_contracts::billing::{
    MAX_SPENDING_LIMIT, SpendingCurrency, SpendingLimit, SpendingPayment, SpendingPeriod,
    SpendingStatus,
};
use rakazo_contracts::ids::IsoDate;
use rakazo_core::billing::spending_period_start;

use crate::error::Result;

/// A stored limit with the moment its current
/// never-resetting count began.
#[derive(Clone, Debug, PartialEq)]
pub struct StoredSpendingLimit {
    pub limit: SpendingLimit,
    pub starts_at: DateTime<Utc>,
}

/// A payment about to go through. `amount` and
/// `currency` are `None` when the page's total could
/// not be read.
#[derive(Clone, Debug)]
pub struct PaymentInput {
    pub operation_key: String,
    pub user_id: String,
    pub space_id: String,
    pub bot_id: String,
    pub thread_id: String,
    /// The checkout's host.
    pub site: String,
    pub amount: Option<i64>,
    pub currency: Option<String>,
}

/// Why a payment may not go through.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RefusalKind {
    OverLimit,
    Unchecked,
}

#[derive(Clone, Debug, PartialEq)]
pub struct PaymentRefusal {
    pub kind: RefusalKind,
    pub limit: SpendingLimit,
    pub spent: i64,
}

fn currency_str(currency: SpendingCurrency) -> &'static str {
    match currency {
        SpendingCurrency::Usd => "usd",
        SpendingCurrency::Eur => "eur",
        SpendingCurrency::Gbp => "gbp",
        SpendingCurrency::Ils => "ils",
    }
}

fn parse_currency(text: &str) -> Option<SpendingCurrency> {
    match text {
        "usd" => Some(SpendingCurrency::Usd),
        "eur" => Some(SpendingCurrency::Eur),
        "gbp" => Some(SpendingCurrency::Gbp),
        "ils" => Some(SpendingCurrency::Ils),
        _ => None,
    }
}

fn parse_period(text: &str) -> Option<SpendingPeriod> {
    match text {
        "day" => Some(SpendingPeriod::Day),
        "week" => Some(SpendingPeriod::Week),
        "month" => Some(SpendingPeriod::Month),
        "none" => Some(SpendingPeriod::None_),
        _ => None,
    }
}

/// The person's stored limit, or `None`. A row this
/// release cannot read still limits: each unreadable
/// part becomes the strictest valid one (L2).
pub async fn load_spending_limit(
    pool: &PgPool,
    user_id: &str,
) -> Result<Option<StoredSpendingLimit>> {
    let mut conn = pool.acquire().await?;
    load_spending_limit_conn(&mut conn, user_id).await
}

async fn load_spending_limit_conn(
    conn: &mut PgConnection,
    user_id: &str,
) -> Result<Option<StoredSpendingLimit>> {
    let row = sqlx::query(
        r#"SELECT amount, currency, period, "startsAt" FROM spending_limits WHERE "userId" = $1"#,
    )
    .bind(user_id)
    .fetch_optional(&mut *conn)
    .await?;
    let Some(row) = row else {
        return Ok(None);
    };
    let amount: i32 = row.get("amount");
    let currency: String = row.get("currency");
    let period: String = row.get("period");
    let starts_at: chrono::NaiveDateTime = row.get("startsAt");
    let valid = (1..=MAX_SPENDING_LIMIT).contains(&(amount as i64))
        && parse_currency(&currency).is_some()
        && parse_period(&period).is_some();
    let limit = if valid {
        SpendingLimit {
            amount: amount as i64,
            currency: parse_currency(&currency).unwrap(),
            period: parse_period(&period).unwrap(),
        }
    } else {
        tracing::warn!("stored spending limit is invalid; enforcing the strictest reading");
        SpendingLimit {
            amount: (amount as i64).clamp(1, MAX_SPENDING_LIMIT),
            currency: parse_currency(&currency).unwrap_or(SpendingCurrency::Usd),
            period: parse_period(&period).unwrap_or(SpendingPeriod::None_),
        }
    };
    Ok(Some(StoredSpendingLimit {
        limit,
        starts_at: starts_at.and_utc(),
    }))
}

/// What was spent in the limit's currency in its
/// current period, across every space and bot (L4).
async fn spent_in_conn(
    conn: &mut PgConnection,
    user_id: &str,
    stored: &StoredSpendingLimit,
    now: DateTime<Utc>,
) -> Result<i64> {
    let timezone: Option<Option<String>> =
        sqlx::query_scalar(r#"SELECT timezone FROM "user" WHERE id = $1"#)
            .bind(user_id)
            .fetch_optional(&mut *conn)
            .await?;
    let since = spending_period_start(
        stored.limit.period,
        stored.starts_at,
        timezone.flatten().as_deref(),
        now,
    );
    let spent: Option<i64> = sqlx::query_scalar(
        r#"SELECT SUM(amount)::bigint FROM payments
           WHERE "userId" = $1 AND currency = $2 AND "releasedAt" IS NULL AND "createdAt" >= $3"#,
    )
    .bind(user_id)
    .bind(currency_str(stored.limit.currency))
    .bind(since.naive_utc())
    .fetch_one(&mut *conn)
    .await?;
    Ok(spent.unwrap_or(0))
}

/// The verdict (L5): no limit allows; an unknown
/// amount or another currency is `unchecked`;
/// `spent + amount > limit` is `over_limit` (equal
/// is allowed).
fn judge(
    stored: Option<&StoredSpendingLimit>,
    spent: i64,
    amount: Option<i64>,
    currency: Option<&str>,
) -> Option<PaymentRefusal> {
    let stored = stored?;
    let limit = stored.limit.clone();
    if amount.is_none() || currency != Some(currency_str(limit.currency)) {
        return Some(PaymentRefusal {
            kind: RefusalKind::Unchecked,
            limit,
            spent,
        });
    }
    (spent + amount.unwrap() > limit.amount).then_some(PaymentRefusal {
        kind: RefusalKind::OverLimit,
        limit,
        spent,
    })
}

/// Whether a payment would be refused now. Nothing
/// is recorded (C1).
pub async fn check_payment(
    pool: &PgPool,
    user_id: &str,
    amount: Option<i64>,
    currency: Option<&str>,
    now: DateTime<Utc>,
) -> Result<Option<PaymentRefusal>> {
    let stored = load_spending_limit(pool, user_id).await?;
    let spent = match &stored {
        Some(stored) => {
            let mut conn = pool.acquire().await?;
            spent_in_conn(&mut conn, user_id, stored, now).await?
        }
        None => 0,
    };
    Ok(judge(stored.as_ref(), spent, amount, currency))
}

async fn lock_spending(conn: &mut PgConnection, user_id: &str) -> Result<()> {
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended('spending:' || $1::text, 0))")
        .bind(user_id)
        .execute(conn)
        .await?;
    Ok(())
}

/// Count a payment that is about to go through, or
/// refuse it (C2/C3). One person's payments are
/// counted one at a time under the lock, so two that
/// each fit cannot both pass; the same operation is
/// counted once. Allowed with an unknown amount or
/// currency (only without a limit) writes nothing.
pub async fn record_payment(
    pool: &PgPool,
    input: &PaymentInput,
    at: Option<DateTime<Utc>>,
) -> Result<Option<PaymentRefusal>> {
    let mut tx = pool.begin().await?;
    lock_spending(&mut tx, &input.user_id).await?;
    // Read once the lock is held: a payment that waited
    // past a reset belongs to the new period.
    let now = match at {
        Some(at) => at,
        None => sqlx::query_scalar("SELECT clock_timestamp()::timestamp")
            .fetch_one(&mut *tx)
            .await
            .map(|naive: chrono::NaiveDateTime| naive.and_utc())?,
    };
    let existing: Option<Option<chrono::NaiveDateTime>> = sqlx::query_scalar(
        r#"SELECT "releasedAt" FROM payments WHERE "operationKey" = $1"#,
    )
    .bind(&input.operation_key)
    .fetch_optional(&mut *tx)
    .await?;
    if matches!(existing, Some(None)) {
        return Ok(None);
    }
    let stored = load_spending_limit_conn(&mut tx, &input.user_id).await?;
    let spent = match &stored {
        Some(stored) => spent_in_conn(&mut tx, &input.user_id, stored, now).await?,
        None => 0,
    };
    let refusal = judge(
        stored.as_ref(),
        spent,
        input.amount,
        input.currency.as_deref(),
    );
    if refusal.is_some() || input.amount.is_none() || input.currency.is_none() {
        return Ok(refusal);
    }
    let site: String = input.site.chars().take(253).collect();
    let new_id = rakazo_auth::generate_session_token()
        .map_err(|_| crate::error::DbError::Message("could not generate a payment id".into()))?;
    sqlx::query(
        r#"INSERT INTO payments
             (id, "operationKey", "userId", "spaceId", "botId", "threadId", site, amount, currency, "createdAt")
           VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10)
           ON CONFLICT ("operationKey") DO UPDATE SET
             "userId" = EXCLUDED."userId", "spaceId" = EXCLUDED."spaceId",
             "botId" = EXCLUDED."botId", "threadId" = EXCLUDED."threadId",
             site = EXCLUDED.site, amount = EXCLUDED.amount,
             currency = EXCLUDED.currency, "releasedAt" = NULL,
             "createdAt" = EXCLUDED."createdAt""#,
    )
    .bind(&new_id)
    .bind(&input.operation_key)
    .bind(&input.user_id)
    .bind(&input.space_id)
    .bind(&input.bot_id)
    .bind(&input.thread_id)
    .bind(&site)
    .bind(input.amount)
    .bind(input.currency.as_deref())
    .bind(now.naive_utc())
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(None)
}

/// Stop counting a payment that did not go through
/// (C4). Repeats change nothing.
pub async fn release_payment(pool: &PgPool, operation_key: &str) -> Result<()> {
    sqlx::query(
        r#"UPDATE payments SET "releasedAt" = clock_timestamp()
           WHERE "operationKey" = $1 AND "releasedAt" IS NULL"#,
    )
    .bind(operation_key)
    .execute(pool)
    .await?;
    Ok(())
}

/// Wallet statuses where no money moved (C6).
pub async fn release_unpaid(pool: &PgPool, operation_key: &str, status: &str) -> Result<()> {
    if matches!(status, "denied" | "expired" | "canceled" | "failed") {
        release_payment(pool, operation_key).await?;
    }
    Ok(())
}

/// [`release_unpaid`] inside the caller's transaction
/// (the purchase settle).
pub async fn release_unpaid_tx(
    conn: &mut PgConnection,
    operation_key: &str,
    status: &str,
) -> Result<()> {
    if matches!(status, "denied" | "expired" | "canceled" | "failed") {
        sqlx::query(
            r#"UPDATE payments SET "releasedAt" = clock_timestamp()
               WHERE "operationKey" = $1 AND "releasedAt" IS NULL"#,
        )
        .bind(operation_key)
        .execute(&mut *conn)
        .await?;
    }
    Ok(())
}

/// Stop counting the space's wallet purchases still
/// waiting on the wallet owner (C5). Approved ones
/// keep counting. Runs inside the space deletion's
/// transaction, before its purchases go.
pub async fn release_pending_space_payments(
    tx: &mut PgConnection,
    space_id: &str,
) -> Result<()> {
    sqlx::query(
        r#"UPDATE payments SET "releasedAt" = clock_timestamp()
           WHERE "releasedAt" IS NULL AND "operationKey" IN (
             SELECT "operationKey" FROM purchases
             WHERE "spaceId" = $1 AND status IN ('pending_approval', 'needs_action'))"#,
    )
    .bind(space_id)
    .execute(&mut *tx)
    .await?;
    Ok(())
}

/// Whether the limit matters yet: a limit exists, a
/// saved card or a connected wallet waits, or a
/// payment still counts (G1's `shown`).
async fn can_pay(conn: &mut PgConnection, user_id: &str) -> Result<bool> {
    let card: Option<String> = sqlx::query_scalar(
        r#"SELECT id FROM vault_credentials
           WHERE "userId" = $1 AND auth->>'type' = 'card' LIMIT 1"#,
    )
    .bind(user_id)
    .fetch_optional(&mut *conn)
    .await?;
    if card.is_some() {
        return Ok(true);
    }
    let wallet: Option<String> = sqlx::query_scalar(
        r#"SELECT id FROM payment_wallets WHERE "userId" = $1 AND status = 'connected' LIMIT 1"#,
    )
    .bind(user_id)
    .fetch_optional(&mut *conn)
    .await?;
    if wallet.is_some() {
        return Ok(true);
    }
    let paid: Option<String> = sqlx::query_scalar(
        r#"SELECT id FROM payments WHERE "userId" = $1 AND "releasedAt" IS NULL LIMIT 1"#,
    )
    .bind(user_id)
    .fetch_optional(&mut *conn)
    .await?;
    Ok(paid.is_some())
}

/// The limit and what counts against it now (G1).
pub async fn spending_status(
    pool: &PgPool,
    user_id: &str,
    now: DateTime<Utc>,
) -> Result<SpendingStatus> {
    let mut conn = pool.acquire().await?;
    let stored = load_spending_limit_conn(&mut conn, user_id).await?;
    let (limit, spent) = match &stored {
        Some(stored) => (
            Some(stored.limit.clone()),
            spent_in_conn(&mut conn, user_id, stored, now).await?,
        ),
        None => (None, 0),
    };
    let shown = stored.is_some() || can_pay(&mut conn, user_id).await?;
    Ok(SpendingStatus {
        limit,
        spent,
        shown,
    })
}

/// The latest payments that still count, newest first
/// (G2), each with its bot's name while the bot is in
/// a space the person belongs to now.
pub async fn recent_payments(pool: &PgPool, user_id: &str) -> Result<Vec<SpendingPayment>> {
    let rows = sqlx::query(
        r#"SELECT id, site, amount, currency, "botId", "createdAt" FROM payments
           WHERE "userId" = $1 AND "releasedAt" IS NULL
           ORDER BY "createdAt" DESC, id DESC LIMIT 50"#,
    )
    .bind(user_id)
    .fetch_all(pool)
    .await?;
    if rows.is_empty() {
        return Ok(Vec::new());
    }
    let bot_ids: Vec<String> = rows.iter().map(|row| row.get("botId")).collect();
    let names: std::collections::HashMap<String, String> = sqlx::query(
        r#"SELECT b.id, b.name FROM bots b
           JOIN space_members sm ON sm."spaceId" = b."spaceId"
           WHERE b.id = ANY($1) AND sm."userId" = $2"#,
    )
    .bind(&bot_ids)
    .bind(user_id)
    .fetch_all(pool)
    .await?
    .into_iter()
    .map(|row| (row.get::<String, _>("id"), row.get::<String, _>("name")))
    .collect();
    Ok(rows
        .into_iter()
        .map(|row| {
            let created: chrono::NaiveDateTime = row.get("createdAt");
            SpendingPayment {
                id: row.get("id"),
                site: row.get("site"),
                amount: row.get::<i32, _>("amount") as i64,
                currency: row.get("currency"),
                bot_name: names.get(&row.get::<String, _>("botId")).cloned(),
                created_at: IsoDate::new(
                    created
                        .and_utc()
                        .to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
                )
                .unwrap_or_else(|_| IsoDate::new("1970-01-01T00:00:00.000Z").unwrap()),
            }
        })
        .collect())
}

/// Set or remove the limit (G3), under the payments'
/// lock. Changing the amount keeps what was spent; a
/// limit that never resets starts counting again when
/// it is set, or switched to from one that resets.
pub async fn save_spending_limit(
    pool: &PgPool,
    user_id: &str,
    limit: Option<SpendingLimit>,
) -> Result<()> {
    let mut tx = pool.begin().await?;
    lock_spending(&mut tx, user_id).await?;
    let Some(limit) = limit else {
        sqlx::query(r#"DELETE FROM spending_limits WHERE "userId" = $1"#)
            .bind(user_id)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        return Ok(());
    };
    let now: chrono::NaiveDateTime = sqlx::query_scalar("SELECT clock_timestamp()::timestamp")
        .fetch_one(&mut *tx)
        .await?;
    let current_period: Option<String> =
        sqlx::query_scalar(r#"SELECT period FROM spending_limits WHERE "userId" = $1"#)
            .bind(user_id)
            .fetch_optional(&mut *tx)
            .await?;
    let restart = limit.period == SpendingPeriod::None_
        && current_period.as_deref() != Some("none");
    sqlx::query(
        r#"INSERT INTO spending_limits ("userId", amount, currency, period, "startsAt", "updatedAt")
           VALUES ($1, $2, $3, $4, $5, $5)
           ON CONFLICT ("userId") DO UPDATE SET
             amount = EXCLUDED.amount, currency = EXCLUDED.currency,
             period = EXCLUDED.period, "updatedAt" = EXCLUDED."updatedAt"
             "#,
    )
    .bind(user_id)
    .bind(limit.amount as i32)
    .bind(currency_str(limit.currency))
    .bind(currency_str_period(limit.period))
    .bind(now)
    .execute(&mut *tx)
    .await?;
    if restart {
        sqlx::query(r#"UPDATE spending_limits SET "startsAt" = $2 WHERE "userId" = $1"#)
            .bind(user_id)
            .bind(now)
            .execute(&mut *tx)
            .await?;
    }
    tx.commit().await?;
    Ok(())
}

fn currency_str_period(period: SpendingPeriod) -> &'static str {
    match period {
        SpendingPeriod::Day => "day",
        SpendingPeriod::Week => "week",
        SpendingPeriod::Month => "month",
        SpendingPeriod::None_ => "none",
    }
}
