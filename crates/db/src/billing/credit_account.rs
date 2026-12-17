//! Credit accounts (BIL-2, L1–L3, E3, C1): read-or-create,
//! the unexpired-balance read, the current monthly period's
//! usage, expiry as its own entry point, and account
//! removal. TS root:
//! `packages/db/src/billing/model-credits.ts` (reserve and
//! settle live in BIL-3).

use chrono::{DateTime, Utc};
use sqlx::{PgConnection, PgPool, Row};

use crate::pg_timestamp::{optional_utc_timestamp, utc_timestamp};
use crate::system_tx::Isolation;

use super::credit_lots::{expire_credit_lots, prepare_credit_lots};
use super::{LedgerError, checked_add, checked_sub, millis, positive, transact};

/// One free own-key tier grant on the account (the
/// `freeByokTiers` select of TS `unexpiredCreditAccount`).
#[derive(Clone, Debug, PartialEq)]
pub struct FreeByokTier {
    pub tier: String,
    pub expires_at: DateTime<Utc>,
}

/// The `model_credit_accounts` row.
#[derive(Clone, Debug, PartialEq)]
pub struct CreditAccount {
    pub organization_id: String,
    pub mode: Option<String>,
    pub balance_micros: i64,
    pub pending_credit_checkout: bool,
    pub byok_free_until: Option<DateTime<Utc>>,
    pub grant_spent_at: Option<DateTime<Utc>>,
    pub purchase_reads_started: i64,
    pub purchase_read_applied: i64,
    pub audited_micros: i64,
    pub audited_before: Option<DateTime<Utc>>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    pub free_byok_tiers: Vec<FreeByokTier>,
}

const ACCOUNT_COLUMNS: &str = r#""organizationId", mode, "balanceMicros", "pendingCreditCheckout",
    "byokFreeUntil", "grantSpentAt", "purchaseReadsStarted", "purchaseReadApplied",
    "auditedMicros", "auditedBefore", "createdAt", "updatedAt""#;

fn account_from_row(
    row: &sqlx::postgres::PgRow,
    free_byok_tiers: Vec<FreeByokTier>,
) -> Result<CreditAccount, LedgerError> {
    Ok(CreditAccount {
        organization_id: row.try_get("organizationId")?,
        mode: row.try_get("mode")?,
        balance_micros: row.try_get("balanceMicros")?,
        pending_credit_checkout: row.try_get("pendingCreditCheckout")?,
        byok_free_until: optional_utc_timestamp(row, "byokFreeUntil")?,
        grant_spent_at: optional_utc_timestamp(row, "grantSpentAt")?,
        purchase_reads_started: row.try_get("purchaseReadsStarted")?,
        purchase_read_applied: row.try_get("purchaseReadApplied")?,
        audited_micros: row.try_get("auditedMicros")?,
        audited_before: optional_utc_timestamp(row, "auditedBefore")?,
        created_at: utc_timestamp(row, "createdAt")?,
        updated_at: utc_timestamp(row, "updatedAt")?,
        free_byok_tiers,
    })
}

async fn free_byok_tiers(
    conn: &mut PgConnection,
    organization_id: &str,
) -> Result<Vec<FreeByokTier>, LedgerError> {
    let rows = sqlx::query(
        r#"SELECT tier, "expiresAt" FROM free_byok_tiers WHERE "organizationId" = $1"#,
    )
    .bind(organization_id)
    .fetch_all(&mut *conn)
    .await?;
    let mut tiers = Vec::with_capacity(rows.len());
    for row in &rows {
        tiers.push(FreeByokTier {
            tier: row.try_get("tier")?,
            expires_at: utc_timestamp(row, "expiresAt")?,
        });
    }
    Ok(tiers)
}

async fn fetch_account(
    conn: &mut PgConnection,
    organization_id: &str,
) -> Result<CreditAccount, LedgerError> {
    let row = sqlx::query(sqlx::AssertSqlSafe(format!(
        "SELECT {ACCOUNT_COLUMNS} FROM model_credit_accounts WHERE \"organizationId\" = $1"
    )))
    .bind(organization_id)
    .fetch_one(&mut *conn)
    .await
    .map_err(|error| match error {
        sqlx::Error::RowNotFound => {
            LedgerError::AccountMissing(organization_id.to_owned())
        }
        other => LedgerError::Db(other),
    })?;
    let tiers = free_byok_tiers(conn, organization_id).await?;
    account_from_row(&row, tiers)
}

/// L1: the account row, created when missing. Two callers
/// at once get the same row.
pub async fn credit_account(
    pool: &PgPool,
    organization_id: &str,
) -> Result<CreditAccount, LedgerError> {
    sqlx::query(
        r#"INSERT INTO model_credit_accounts ("organizationId", "updatedAt")
           VALUES ($1, CURRENT_TIMESTAMP)
           ON CONFLICT ("organizationId") DO NOTHING"#,
    )
    .bind(organization_id)
    .execute(pool)
    .await?;
    let mut conn = pool.acquire().await?;
    fetch_account(&mut conn, organization_id).await
}

/// F2/P1: set the funding mode and the pending-credit-
/// checkout flag in one write (the mode write BIL-11
/// owns). `mode` is `byok`, `credits`, or cleared.
pub async fn set_model_credit_mode(
    pool: &PgPool,
    organization_id: &str,
    mode: Option<&str>,
    pending_credit_checkout: bool,
) -> Result<(), LedgerError> {
    sqlx::query(
        r#"UPDATE model_credit_accounts
              SET mode = $2, "pendingCreditCheckout" = $3, "updatedAt" = CURRENT_TIMESTAMP
            WHERE "organizationId" = $1"#,
    )
    .bind(organization_id)
    .bind(mode)
    .bind(pending_credit_checkout)
    .execute(pool)
    .await?;
    Ok(())
}

/// P1: flag a credit checkout in flight (or clear it).
pub async fn set_pending_credit_checkout(
    pool: &PgPool,
    organization_id: &str,
    pending: bool,
) -> Result<(), LedgerError> {
    sqlx::query(
        r#"UPDATE model_credit_accounts
              SET "pendingCreditCheckout" = $2, "updatedAt" = CURRENT_TIMESTAMP
            WHERE "organizationId" = $1"#,
    )
    .bind(organization_id)
    .bind(pending)
    .execute(pool)
    .await?;
    Ok(())
}

/// L2: the balance without credits that have lapsed but
/// were not expired in the table yet. Reads never lock the
/// wallet; one repeatable-read snapshot feeds every sum.
pub async fn unexpired_credit_account(
    pool: &PgPool,
    organization_id: &str,
    now: DateTime<Utc>,
) -> Result<CreditAccount, LedgerError> {
    credit_account(pool, organization_id).await?;
    let org = organization_id.to_owned();
    transact(
        pool,
        "read the unexpired credit balance",
        Isolation::RepeatableRead,
        async move |conn| {
            let account = fetch_account(conn, &org).await?;
            let lots_total: i64 = sqlx::query_scalar(
                r#"SELECT COALESCE(SUM("availableMicros"), 0)::bigint FROM model_credit_lots
                   WHERE "organizationId" = $1 AND "availableMicros" > 0"#,
            )
            .bind(org.as_str())
            .fetch_one(&mut *conn)
            .await?;
            let lapsed_total: i64 = sqlx::query_scalar(
                r#"SELECT COALESCE(SUM("availableMicros"), 0)::bigint FROM model_credit_lots
                   WHERE "organizationId" = $1 AND "availableMicros" > 0 AND "expiresAt" <= $2"#,
            )
            .bind(org.as_str())
            .bind(now.naive_utc())
            .fetch_one(&mut *conn)
            .await?;
            let funded = positive(account.balance_micros);
            let unsynced = checked_sub(lots_total, funded)?;
            let expiring = checked_sub(lapsed_total, positive(unsynced))?;
            let balance = checked_sub(account.balance_micros, positive(expiring))?;
            Ok(CreditAccount {
                balance_micros: balance,
                ..account
            })
        },
    )
    .await
}

/// L3's answer.
#[derive(Clone, Debug, PartialEq)]
pub struct MonthlyCreditUsage {
    pub used_percent: f64,
    pub resets_at: DateTime<Utc>,
    pub extra_micros: i64,
}

/// L3: how much of the current monthly allowance is spent.
/// The current period's lots are the ones lapsing last;
/// none live, or none granted, reads as nothing.
pub async fn monthly_credit_usage(
    pool: &PgPool,
    organization_id: &str,
    now: DateTime<Utc>,
) -> Result<Option<MonthlyCreditUsage>, LedgerError> {
    let rows = sqlx::query(
        r#"SELECT "amountMicros", "availableMicros", "expiresAt" FROM model_credit_lots
           WHERE "organizationId" = $1 AND ("expiresAt" > $2 OR "expiresAt" IS NULL)"#,
    )
    .bind(organization_id)
    .bind(now.naive_utc())
    .fetch_all(pool)
    .await?;
    struct LotFact {
        amount: i64,
        available: i64,
        expires_at: Option<DateTime<Utc>>,
    }
    let mut lots: Vec<LotFact> = Vec::with_capacity(rows.len());
    for row in &rows {
        lots.push(LotFact {
            amount: row.try_get("amountMicros")?,
            available: row.try_get("availableMicros")?,
            expires_at: optional_utc_timestamp(row, "expiresAt")?,
        });
    }
    let left = |picked: &[&LotFact]| -> Result<i64, LedgerError> {
        picked.iter().try_fold(0i64, |sum, lot| {
            checked_add(sum, positive(lot.available))
        })
    };
    let resets_at_ms = lots
        .iter()
        .map(|lot| lot.expires_at.map(millis).unwrap_or(0))
        .max()
        .unwrap_or(0)
        .max(0);
    let current: Vec<&LotFact> = lots
        .iter()
        .filter(|lot| lot.expires_at.is_some_and(|expires| millis(expires) == resets_at_ms))
        .collect();
    let granted = current.iter().try_fold(0i64, |sum, lot| {
        checked_add(sum, lot.amount)
    })?;
    if granted <= 0 {
        return Ok(None);
    }
    // TS: 100 − floor(left × 10000 / granted) / 100, bounded.
    let basis_points = (i128::from(left(&current)?) * 10_000) / i128::from(granted);
    let used = 100.0 - basis_points as f64 / 100.0;
    let extra: Vec<&LotFact> = lots
        .iter()
        .filter(|lot| lot.expires_at.is_none())
        .collect();
    Ok(Some(MonthlyCreditUsage {
        used_percent: used.clamp(0.0, 100.0),
        resets_at: DateTime::from_timestamp_millis(resets_at_ms)
            .unwrap_or(DateTime::UNIX_EPOCH),
        extra_micros: left(&extra)?,
    }))
}

/// E3: the reconciler's expiry entry point. No account,
/// nothing to do.
pub async fn expire_credits(
    pool: &PgPool,
    organization_id: &str,
    now: DateTime<Utc>,
) -> Result<(), LedgerError> {
    let org = organization_id.to_owned();
    transact(
        pool,
        "expire lapsed credit lots",
        Isolation::ReadCommitted,
        async move |conn| {
            let locked: Option<String> = sqlx::query_scalar(
                r#"SELECT "organizationId" FROM model_credit_accounts
                   WHERE "organizationId" = $1 FOR UPDATE"#,
            )
            .bind(org.as_str())
            .fetch_optional(&mut *conn)
            .await?;
            if locked.is_none() {
                // No account row: TS reads null and returns.
                return Ok(());
            }
            prepare_credit_lots(conn, &org, now).await?;
            expire_credit_lots(conn, &org, now).await?;
            Ok(())
        },
    )
    .await
}

/// C1: remove the organization's lots, entries, free tiers
/// and account inside the caller's transaction. On a
/// TS-created database the cascade does the same; both
/// leave the journal.
pub async fn close_credit_account(
    conn: &mut PgConnection,
    organization_id: &str,
) -> Result<(), LedgerError> {
    for table in [
        "model_credit_lots",
        "model_credit_entries",
        "free_byok_tiers",
        "model_credit_accounts",
    ] {
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "DELETE FROM {table} WHERE \"organizationId\" = $1"
        )))
        .bind(organization_id)
        .execute(&mut *conn)
        .await?;
    }
    Ok(())
}
