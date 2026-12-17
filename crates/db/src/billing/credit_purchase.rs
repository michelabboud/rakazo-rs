//! Credit purchases (BIL-2, P1–P10): reconciling what the
//! payment provider lists into one durable grant per
//! purchase. Refunds lower the ceiling for good; disputes
//! only hold. TS root:
//! `packages/db/src/billing/model-credits.ts:108-214` and
//! `:402-426` (reserve/settle are BIL-3).

use chrono::{DateTime, NaiveDateTime, Utc};
use serde_json::Value;
use sqlx::{PgConnection, PgPool, Row};

use crate::system_tx::Isolation;

use super::credit_account::credit_account;
use super::credit_lots::{
    allocate_credit_lots, allocated_micros, expire_credit_lots, give_back_credit_lots,
    LotSnapshot, lot_snapshot, prepare_credit_lots, read_allocations, resize_credit_lot,
    sync_lot_balance,
};
use super::{
    CreditAllocation, LedgerError, checked_add, checked_mul, checked_sub, millis,
    new_entry_id, positive, transact,
};

/// Micros per cent (1 dollar = 1,000,000 micros).
pub(crate) const MICROS_PER_CENT: i64 = 10_000;
/// JS `Number.MAX_SAFE_INTEGER`: provider amounts arrive
/// as JSON numbers upstream, so the safe bound applies.
const MAX_SAFE_INTEGER: i64 = 9_007_199_254_740_991;

/// One provider purchase to reconcile (the BIL-6
/// `BillingCreditPurchase` shape, without `disputedCents`'
/// optionality collapsed: `None` is an undisputed read).
#[derive(Clone, Debug)]
pub struct CreditPurchase {
    pub id: String,
    pub amount_cents: i64,
    pub disputed_cents: Option<i64>,
    /// `None` = the provider gave no expiry (undefined in
    /// TS); `Some(None)` = an explicit null, which TS
    /// parses as the epoch; `Some(Some(text))` = ISO text.
    pub expires_at: Option<Option<String>>,
}

impl CreditPurchase {
    pub fn new(id: impl Into<String>, amount_cents: i64) -> Self {
        CreditPurchase {
            id: id.into(),
            amount_cents,
            disputed_cents: None,
            expires_at: None,
        }
    }

    pub fn with_expiry(id: impl Into<String>, amount_cents: i64, expires_at: &str) -> Self {
        CreditPurchase {
            expires_at: Some(Some(expires_at.to_owned())),
            ..Self::new(id, amount_cents)
        }
    }
}

struct EntryRow {
    id: String,
    organization_id: String,
    amount_micros: i64,
    disputed_micros: i64,
    purchase_read: i64,
    allocations: Option<Value>,
}

fn entry_from_row(row: &sqlx::postgres::PgRow) -> Result<EntryRow, LedgerError> {
    Ok(EntryRow {
        id: row.try_get("id")?,
        organization_id: row.try_get("organizationId")?,
        amount_micros: row.try_get("amountMicros")?,
        disputed_micros: row.try_get("disputedMicros")?,
        purchase_read: row.try_get("purchaseRead")?,
        allocations: row.try_get("allocations")?,
    })
}

const ENTRY_COLUMNS: &str =
    r#"id, "organizationId", "amountMicros", "disputedMicros", "purchaseRead", allocations"#;

/// Parse a provider expiry the way TS `new Date(text)`
/// does; an unparseable text is `Invalid credit
/// expiration` (P5). `Some(None)` becomes the epoch.
fn parse_expiry(purchase: &CreditPurchase) -> Result<Option<DateTime<Utc>>, LedgerError> {
    match &purchase.expires_at {
        None => Ok(None),
        Some(None) => Ok(Some(DateTime::UNIX_EPOCH)),
        Some(Some(text)) => parse_iso(text)
            .map(Some)
            .ok_or(LedgerError::InvalidExpiration),
    }
}

fn parse_iso(text: &str) -> Option<DateTime<Utc>> {
    if let Ok(parsed) = DateTime::parse_from_rfc3339(text) {
        return Some(parsed.with_timezone(&Utc));
    }
    for format in [
        "%Y-%m-%dT%H:%M:%S%.fZ",
        "%Y-%m-%dT%H:%M:%S%.f",
        "%Y-%m-%dT%H:%M:%SZ",
        "%Y-%m-%dT%H:%M:%S",
        "%Y-%m-%d %H:%M:%S%.f",
        "%Y-%m-%d %H:%M:%S",
        "%Y-%m-%d",
    ] {
        if let Ok(parsed) = NaiveDateTime::parse_from_str(text, format) {
            return Some(parsed.and_utc());
        }
        if let Ok(date) = chrono::NaiveDate::parse_from_str(text, format) {
            return Some(date.and_hms_opt(0, 0, 0)?.and_utc());
        }
    }
    None
}

/// P10 step one: number this read before the provider is
/// asked, so a later read always carries a larger number.
pub async fn begin_purchase_read(
    pool: &PgPool,
    organization_id: &str,
) -> Result<i64, LedgerError> {
    credit_account(pool, organization_id).await?;
    let read: i64 = sqlx::query_scalar(
        r#"UPDATE model_credit_accounts
           SET "purchaseReadsStarted" = "purchaseReadsStarted" + 1,
               "updatedAt" = CURRENT_TIMESTAMP
           WHERE "organizationId" = $1
           RETURNING "purchaseReadsStarted""#,
    )
    .bind(organization_id)
    .fetch_one(pool)
    .await?;
    Ok(read)
}

/// P10 step three: only a read that applied everything it
/// saw retires the reads before it.
pub async fn finish_purchase_read(
    pool: &PgPool,
    organization_id: &str,
    read: i64,
) -> Result<(), LedgerError> {
    sqlx::query(
        r#"UPDATE model_credit_accounts
           SET "purchaseReadApplied" = $2, "updatedAt" = CURRENT_TIMESTAMP
           WHERE "organizationId" = $1 AND "purchaseReadApplied" < $2"#,
    )
    .bind(organization_id)
    .bind(read)
    .execute(pool)
    .await?;
    Ok(())
}

/// P1–P9: reconcile one purchase. Returns the micros a
/// purchase seen for the first time granted, else 0.
pub async fn reconcile_credit_purchase(
    pool: &PgPool,
    organization_id: &str,
    purchase: CreditPurchase,
    now: DateTime<Utc>,
    read: Option<i64>,
) -> Result<i64, LedgerError> {
    let disputed_cents = purchase.disputed_cents.unwrap_or(0);
    if !(0..=MAX_SAFE_INTEGER).contains(&purchase.amount_cents)
        || !(0..=MAX_SAFE_INTEGER).contains(&disputed_cents)
    {
        return Err(LedgerError::InvalidPurchase);
    }
    credit_account(pool, organization_id).await?;
    let org = organization_id.to_owned();
    transact(
        pool,
        "reconcile a credit purchase",
        Isolation::ReadCommitted,
        async move |conn| {
            reconcile_in_tx(conn, &org, &purchase, now, read).await
        },
    )
    .await
}

async fn reconcile_in_tx(
    conn: &mut PgConnection,
    organization_id: &str,
    purchase: &CreditPurchase,
    now: DateTime<Utc>,
    read: Option<i64>,
) -> Result<i64, LedgerError> {
    let applied: i64 = sqlx::query_scalar(
        r#"SELECT "purchaseReadApplied" FROM model_credit_accounts
           WHERE "organizationId" = $1 FOR UPDATE"#,
    )
    .bind(organization_id)
    .fetch_one(&mut *conn)
    .await?;
    if read.is_some_and(|read| read < applied) {
        return Ok(0);
    }
    let withheld = prepare_credit_lots(conn, organization_id, now).await?;
    expire_credit_lots(conn, organization_id, now).await?;

    let source = format!("purchase:{}", purchase.id);
    let existing: Option<EntryRow> = sqlx::query(sqlx::AssertSqlSafe(format!(
        "SELECT {ENTRY_COLUMNS} FROM model_credit_entries WHERE source = $1"
    )))
    .bind(&source)
    .fetch_optional(&mut *conn)
    .await?
    .as_ref()
    .map(entry_from_row)
    .transpose()?;
    if let Some(existing) = &existing
        && existing.organization_id != organization_id
    {
        return Err(LedgerError::PurchaseBelongsToAnotherAccount);
    }
    if let (Some(read), Some(existing)) = (read, &existing)
        && read < existing.purchase_read
    {
        return Ok(0);
    }

    // Only what a dispute holds can come back; a refund or
    // a lost dispute lowers the ceiling for good (P4).
    let paid = checked_mul(purchase.amount_cents, MICROS_PER_CENT)?;
    let kept = match &existing {
        Some(existing) => {
            let ceiling = checked_add(existing.amount_micros, existing.disputed_micros)?;
            ceiling.min(paid)
        }
        None => paid,
    };
    let held = checked_mul(purchase.disputed_cents.unwrap_or(0), MICROS_PER_CENT)?;
    let amount = if held < kept {
        checked_sub(kept, held)?
    } else {
        0
    };
    let disputed = checked_sub(kept, amount)?;
    if existing.is_none() && kept == 0 {
        return Ok(0);
    }
    let delta = checked_sub(amount, existing.as_ref().map_or(0, |e| e.amount_micros))?;
    let expires_at = parse_expiry(purchase)?;

    let previous_lot = match &existing {
        Some(existing) => lot_snapshot(conn, &existing.id).await?,
        None => None,
    };
    if let (Some(existing), Some(previous)) = (&existing, &previous_lot)
        && delta == 0
        && existing.disputed_micros == disputed
        && (expires_at.is_none()
            || previous
                .expires_at
                .is_some_and(|prev| millis(prev) == millis(expires_at.unwrap())))
    {
        return Ok(0);
    }

    let entry_id = match &existing {
        Some(existing) => existing.id.clone(),
        None => new_entry_id()?,
    };
    sqlx::query(
        r#"INSERT INTO model_credit_entries
             (id, source, "organizationId", "amountMicros", "disputedMicros", "purchaseRead")
           VALUES ($1, $2, $3, $4, $5, COALESCE($6::bigint, 0))
           ON CONFLICT (source) DO UPDATE SET
             "amountMicros" = EXCLUDED."amountMicros",
             "disputedMicros" = EXCLUDED."disputedMicros",
             "purchaseRead" = COALESCE($6::bigint, model_credit_entries."purchaseRead")"#,
    )
    .bind(&entry_id)
    .bind(&source)
    .bind(organization_id)
    .bind(amount)
    .bind(disputed)
    .bind(read)
    .execute(&mut *conn)
    .await?;
    if delta != 0 {
        sqlx::query(
            r#"UPDATE model_credit_accounts
               SET "balanceMicros" = "balanceMicros" + $2, "updatedAt" = CURRENT_TIMESTAMP
               WHERE "organizationId" = $1"#,
        )
        .bind(organization_id)
        .bind(delta)
        .execute(&mut *conn)
        .await?;
    }
    sqlx::query(
        r#"INSERT INTO model_credit_lots
             (id, "organizationId", "amountMicros", "availableMicros", "expiresAt")
           VALUES ($1, $2, $3, $3, $4)
           ON CONFLICT (id) DO NOTHING"#,
    )
    .bind(&entry_id)
    .bind(organization_id)
    .bind(amount)
    .bind(expires_at.map(|dt| dt.naive_utc()))
    .execute(&mut *conn)
    .await?;
    resize_credit_lot(conn, &entry_id, amount, expires_at).await?;

    // Spending a cut grant had already used is charged to
    // other lots and remembered, so winning the dispute
    // gives it back to those lots, each keeping its own
    // expiry (P8).
    let owed = |snapshot: &LotSnapshot| -> Result<i64, LedgerError> {
        Ok(positive(checked_sub(
            checked_add(snapshot.used_micros, snapshot.expired_micros)?,
            snapshot.amount_micros,
        )?))
    };
    let owed_before = match &previous_lot {
        Some(previous) => owed(previous)?,
        None => 0,
    };
    let current = lot_snapshot(conn, &entry_id)
        .await?
        .ok_or_else(|| LedgerError::LotMissing(entry_id.clone()))?;
    let owed_now = owed(&current)?;
    let charged: Vec<CreditAllocation> = match &existing {
        Some(existing) => read_allocations(&existing.id, existing.allocations.as_ref())?,
        None => Vec::new(),
    };
    // Read before the return, which lowers the stored
    // allocations in place (trap).
    let charged_micros = allocated_micros(&charged)?;
    let covering = if owed_now > owed_before {
        let mut covering = charged;
        covering.extend(
            allocate_credit_lots(
                conn,
                organization_id,
                checked_sub(owed_now, owed_before)?,
                Some(now),
                None,
            )
            .await?,
        );
        covering
    } else {
        give_back_credit_lots(
            conn,
            charged,
            checked_sub(owed_before, owed_now)?,
            now,
        )
        .await?
    };
    if allocated_micros(&covering)? != charged_micros {
        sqlx::query("UPDATE model_credit_entries SET allocations = $2 WHERE id = $1")
            .bind(&entry_id)
            .bind(serde_json::json!(covering.iter().map(|a| a.to_json()).collect::<Vec<_>>()))
            .execute(&mut *conn)
            .await?;
    }
    // What no remembered charge covers returns with this
    // purchase's expiry, never as lasting credit (P9).
    let restored = if existing.is_some() && delta > 0 {
        Some(previous_lot.as_ref().and_then(|lot| lot.expires_at))
    } else {
        None
    };
    sync_lot_balance(conn, organization_id, withheld, restored).await?;
    expire_credit_lots(conn, organization_id, now).await?;
    Ok(if existing.is_some() { 0 } else { amount })
}

/// P10: reconcile every purchase the provider lists, in
/// order; true when a new one added credits. An error
/// mid-list skips the finish step.
pub async fn sync_credit_purchases(
    pool: &PgPool,
    organization_id: &str,
    purchases: Vec<CreditPurchase>,
) -> Result<bool, LedgerError> {
    let read = begin_purchase_read(pool, organization_id).await?;
    let mut added = false;
    for purchase in &purchases {
        if reconcile_credit_purchase(
            pool,
            organization_id,
            purchase.clone(),
            Utc::now(),
            Some(read),
        )
        .await?
            > 0
        {
            added = true;
        }
    }
    finish_purchase_read(pool, organization_id, read).await?;
    Ok(added)
}
