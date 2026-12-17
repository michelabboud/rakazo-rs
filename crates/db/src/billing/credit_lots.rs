//! Credit lots (BIL-2, S1–S3, R1, E1, E2, A1, B1, B2): the
//! per-purchase slices of a balance that carry their own
//! expiry. TS root:
//! `packages/db/src/billing/model-credit-lots.ts`.
//!
//! Every function runs inside a transaction whose account
//! row the caller has already locked. Amounts are micros
//! (`i64`, checked). The `allocations` JSON keeps any
//! extra keys an element carried; `NULL` means "not yet
//! classified" and is distinct from `[]`.

use std::collections::HashSet;
use std::sync::Mutex;

use chrono::{DateTime, Utc};
use serde_json::{Map, Value};
use sqlx::{PgConnection, Row};

use crate::pg_timestamp::optional_utc_timestamp;

use super::{
    LedgerError, checked_add, checked_neg, checked_sub, millis, new_entry_id, positive,
};

const ALLOCATIONS_TABLE: &str = "model_credit_entries";
const ALLOCATIONS_COLUMN: &str = "allocations";

/// One lot a call drew from: `{lotId, amountMicros}` plus
/// any extra keys the stored element carried.
#[derive(Clone, Debug, PartialEq)]
pub struct CreditAllocation {
    pub lot_id: String,
    pub amount_micros: i64,
    pub extra: Map<String, Value>,
}

impl CreditAllocation {
    pub fn new(lot_id: impl Into<String>, amount_micros: i64) -> Self {
        CreditAllocation {
            lot_id: lot_id.into(),
            amount_micros,
            extra: Map::new(),
        }
    }

    pub fn to_json(&self) -> Value {
        let mut object = self.extra.clone();
        object.insert("lotId".to_owned(), Value::String(self.lot_id.clone()));
        object.insert(
            "amountMicros".to_owned(),
            Value::String(self.amount_micros.to_string()),
        );
        Value::Object(object)
    }
}

fn allocations_to_json(allocations: &[CreditAllocation]) -> Value {
    Value::Array(allocations.iter().map(CreditAllocation::to_json).collect())
}

/// Read the `allocations` column through its schema (TS
/// `storedCreditAllocations`, `reject` policy): `NULL` and
/// `[]` both read as no allocations; any other shape is an
/// [`LedgerError::UnreadableAllocations`] naming the row.
pub fn read_allocations(
    entry_id: &str,
    allocations: Option<&Value>,
) -> Result<Vec<CreditAllocation>, LedgerError> {
    let Some(Value::Array(rows)) = allocations else {
        return match allocations {
            None | Some(Value::Null) => Ok(Vec::new()),
            _ => Err(LedgerError::UnreadableAllocations(entry_id.to_owned())),
        };
    };
    let mut parsed = Vec::with_capacity(rows.len());
    for row in rows {
        let Some(object) = row.as_object() else {
            return Err(LedgerError::UnreadableAllocations(entry_id.to_owned()));
        };
        let lot_id = object.get("lotId").and_then(Value::as_str);
        let amount = object
            .get("amountMicros")
            .and_then(Value::as_str)
            .filter(|text| valid_amount_text(text))
            .and_then(|text| text.parse::<i64>().ok());
        let (Some(lot_id), Some(amount_micros)) = (lot_id, amount) else {
            return Err(LedgerError::UnreadableAllocations(entry_id.to_owned()));
        };
        let mut extra = object.clone();
        extra.shift_remove("lotId");
        extra.shift_remove("amountMicros");
        parsed.push(CreditAllocation {
            lot_id: lot_id.to_owned(),
            amount_micros,
            extra,
        });
    }
    Ok(parsed)
}

fn valid_amount_text(text: &str) -> bool {
    let digits = text.strip_prefix('-').unwrap_or(text);
    !digits.is_empty() && digits.bytes().all(|byte| byte.is_ascii_digit())
}

/// `stored_allocations` without the entry context check:
/// the allocations column value of one entry row.
pub fn stored_allocations(
    entry_id: &str,
    allocations: Option<&Value>,
) -> Result<Vec<CreditAllocation>, LedgerError> {
    read_allocations(entry_id, allocations)
}

pub fn allocated_micros(allocations: &[CreditAllocation]) -> Result<i64, LedgerError> {
    allocations.iter().try_fold(0i64, |sum, allocation| {
        checked_add(sum, allocation.amount_micros)
    })
}

// One unreadable row is reported once per process (TS
// `reportJsonColumnOnce`): the table, column and id only,
// never the stored value.
static REPORTED_ROWS: Mutex<Option<HashSet<String>>> = Mutex::new(None);
const REPORTED_ROWS_MAX: usize = 1000;

pub(crate) fn report_unreadable(message: &str, entry_id: &str) {
    let key = format!("{ALLOCATIONS_TABLE}.{ALLOCATIONS_COLUMN}:{entry_id}");
    {
        let mut reported = REPORTED_ROWS.lock().unwrap();
        let set = reported.get_or_insert_with(HashSet::new);
        if set.contains(&key) {
            return;
        }
        if set.len() >= REPORTED_ROWS_MAX {
            set.clear();
        }
        set.insert(key);
    }
    tracing::error!(
        message,
        table = ALLOCATIONS_TABLE,
        column = ALLOCATIONS_COLUMN,
        id = entry_id
    );
}

#[derive(Clone)]
struct LotRow {
    id: String,
    organization_id: String,
    amount_micros: i64,
    available_micros: i64,
    used_micros: i64,
    expired_micros: i64,
    expires_at: Option<DateTime<Utc>>,
}

fn lot_from_row(row: &sqlx::postgres::PgRow) -> Result<LotRow, LedgerError> {
    Ok(LotRow {
        id: row.try_get("id")?,
        organization_id: row.try_get("organizationId")?,
        amount_micros: row.try_get("amountMicros")?,
        available_micros: row.try_get("availableMicros")?,
        used_micros: row.try_get("usedMicros")?,
        expired_micros: row.try_get("expiredMicros")?,
        expires_at: optional_utc_timestamp(row, "expiresAt")?,
    })
}

const LOT_COLUMNS: &str =
    r#"id, "organizationId", "amountMicros", "availableMicros", "usedMicros", "expiredMicros", "expiresAt""#;

async fn find_lot(conn: &mut PgConnection, id: &str) -> Result<Option<LotRow>, LedgerError> {
    let row = sqlx::query(sqlx::AssertSqlSafe(format!("SELECT {LOT_COLUMNS} FROM model_credit_lots WHERE id = $1")))
        .bind(id)
        .fetch_optional(&mut *conn)
        .await?;
    row.as_ref().map(lot_from_row).transpose()
}

async fn find_lot_or_throw(
    conn: &mut PgConnection,
    id: &str,
) -> Result<LotRow, LedgerError> {
    find_lot(conn, id)
        .await?
        .ok_or_else(|| LedgerError::LotMissing(id.to_owned()))
}

/// One lot's money columns as read before a resize (the
/// purchase reconciler's `previousLot`).
pub(crate) struct LotSnapshot {
    pub amount_micros: i64,
    pub used_micros: i64,
    pub expired_micros: i64,
    pub expires_at: Option<DateTime<Utc>>,
}

pub(crate) async fn lot_snapshot(
    conn: &mut PgConnection,
    id: &str,
) -> Result<Option<LotSnapshot>, LedgerError> {
    let row = sqlx::query(
        r#"SELECT "amountMicros", "usedMicros", "expiredMicros", "expiresAt"
           FROM model_credit_lots WHERE id = $1"#,
    )
    .bind(id)
    .fetch_optional(&mut *conn)
    .await?;
    match &row {
        Some(row) => Ok(Some(LotSnapshot {
            amount_micros: row.try_get("amountMicros")?,
            used_micros: row.try_get("usedMicros")?,
            expired_micros: row.try_get("expiredMicros")?,
            expires_at: optional_utc_timestamp(row, "expiresAt")?,
        })),
        None => Ok(None),
    }
}

fn owed_micros(lot: &LotRow) -> Result<i64, LedgerError> {
    let used_expired = checked_add(lot.used_micros, lot.expired_micros)?;
    Ok(positive(checked_sub(used_expired, lot.amount_micros)?))
}

/// S1: keep lots in step with entries before anything reads
/// balances. (a) purchase lots created/resized to their
/// entries; (b) previous-release `call:` entries with
/// `allocations` NULL get theirs from lots that existed
/// and had not lapsed at their `createdAt`; (c) settled
/// call entries whose funded total exceeds their cost
/// return the excess. Returns the micros withheld because
/// an entry's allocations could not be read (S1a).
pub async fn prepare_credit_lots(
    conn: &mut PgConnection,
    organization_id: &str,
    now: DateTime<Utc>,
) -> Result<i64, LedgerError> {
    let purchases = sqlx::query(
        r#"SELECT e.id, l.id AS "lotId", e."amountMicros", e."createdAt"
           FROM model_credit_entries e LEFT JOIN model_credit_lots l ON l.id = e.id
           WHERE e."organizationId" = $1 AND e.source LIKE 'purchase:%'
             AND ((l.id IS NULL AND e."amountMicros" > 0) OR l."amountMicros" <> e."amountMicros")
           ORDER BY e."createdAt", e.id"#,
    )
    .bind(organization_id)
    .fetch_all(&mut *conn)
    .await?;
    for purchase in &purchases {
        let id: String = purchase.try_get("id")?;
        match purchase.try_get::<Option<String>, _>("lotId")? {
            Some(_) => {
                let amount: i64 = purchase.try_get("amountMicros")?;
                resize_credit_lot(conn, &id, amount, None).await?;
            }
            None => {
                let amount: i64 = purchase.try_get("amountMicros")?;
                let created_at = crate::pg_timestamp::utc_timestamp(purchase, "createdAt")?;
                sqlx::query(
                    r#"INSERT INTO model_credit_lots
                         (id, "organizationId", "amountMicros", "availableMicros", "createdAt")
                       VALUES ($1, $2, $3, $3, $4)"#,
                )
                .bind(&id)
                .bind(organization_id)
                .bind(amount)
                .bind(created_at.naive_utc())
                .execute(&mut *conn)
                .await?;
            }
        }
    }

    loop {
        let calls = sqlx::query(
            r#"SELECT id, "amountMicros", "createdAt" FROM model_credit_entries
               WHERE "organizationId" = $1 AND source LIKE 'call:%'
                 AND allocations IS NULL AND "amountMicros" < 0
               ORDER BY "createdAt", id LIMIT 100"#,
        )
        .bind(organization_id)
        .fetch_all(&mut *conn)
        .await?;
        if calls.is_empty() {
            break;
        }
        for call in &calls {
            let id: String = call.try_get("id")?;
            let amount: i64 = call.try_get("amountMicros")?;
            let created_at = crate::pg_timestamp::utc_timestamp(call, "createdAt")?;
            let allocations = allocate_credit_lots(
                conn,
                organization_id,
                checked_neg(amount)?,
                Some(created_at),
                Some(created_at),
            )
            .await?;
            let funded = allocated_micros(&allocations)?;
            sqlx::query(
                "UPDATE model_credit_entries SET allocations = $2, \"fundedMicros\" = $3 \
                 WHERE id = $1",
            )
            .bind(&id)
            .bind(allocations_to_json(&allocations))
            .bind(funded)
            .execute(&mut *conn)
            .await?;
        }
    }

    let released = sqlx::query(
        r#"SELECT id, "amountMicros", allocations, "fundedMicros" FROM model_credit_entries
           WHERE "organizationId" = $1 AND source LIKE 'call:%'
             AND "fundedMicros" > GREATEST(-"amountMicros", 0)"#,
    )
    .bind(organization_id)
    .fetch_all(&mut *conn)
    .await?;
    let mut withheld: i64 = 0;
    for call in &released {
        let id: String = call.try_get("id")?;
        let amount: i64 = call.try_get("amountMicros")?;
        let funded: i64 = call.try_get("fundedMicros")?;
        let stored_value: Option<Value> = call.try_get("allocations")?;
        let excess = checked_sub(funded, positive(checked_neg(amount)?))?;
        let stored = match read_allocations(&id, stored_value.as_ref()) {
            Ok(stored) => stored,
            Err(LedgerError::UnreadableAllocations(_)) => {
                report_unreadable(
                    "Credit allocations cannot be read; their excess is withheld",
                    &id,
                );
                withheld = checked_add(withheld, excess)?;
                continue;
            }
            Err(error) => return Err(error),
        };
        let allocations = give_back_credit_lots(conn, stored, excess, now).await?;
        let funded = allocated_micros(&allocations)?;
        sqlx::query(
            "UPDATE model_credit_entries SET allocations = $2, \"fundedMicros\" = $3 \
             WHERE id = $1",
        )
        .bind(&id)
        .bind(allocations_to_json(&allocations))
        .bind(funded)
        .execute(&mut *conn)
        .await?;
    }

    sync_lot_balance(conn, organization_id, withheld, None).await?;
    Ok(withheld)
}

/// S2: make the lots' available total match the funded
/// balance. `withheld` is what `prepare_credit_lots`
/// returned in this transaction (no lot is minted for it);
/// `restored_expires_at` distinguishes "mint a restored
/// lot with this expiry" (`Some`) from "mint lasting
/// credit" (`None`).
pub async fn sync_lot_balance(
    conn: &mut PgConnection,
    organization_id: &str,
    withheld: i64,
    restored_expires_at: Option<Option<DateTime<Utc>>>,
) -> Result<(), LedgerError> {
    let balance: i64 = sqlx::query_scalar(
        r#"SELECT "balanceMicros" FROM model_credit_accounts WHERE "organizationId" = $1"#,
    )
    .bind(organization_id)
    .fetch_optional(&mut *conn)
    .await?
    .ok_or_else(|| LedgerError::AccountMissing(organization_id.to_owned()))?;
    let total: i64 = sqlx::query_scalar(
        r#"SELECT COALESCE(SUM("availableMicros"), 0)::bigint FROM model_credit_lots
           WHERE "organizationId" = $1 AND "availableMicros" > 0"#,
    )
    .bind(organization_id)
    .fetch_one(&mut *conn)
    .await?;
    let difference = checked_sub(positive(checked_sub(balance, withheld)?), total)?;
    if difference > 0 {
        let prefix = if restored_expires_at.is_none() {
            "legacy"
        } else {
            "restored"
        };
        let expires_at = restored_expires_at.flatten();
        sqlx::query(
            r#"INSERT INTO model_credit_lots
                 (id, "organizationId", "amountMicros", "availableMicros", "expiresAt")
               VALUES ($1, $2, $3, $3, $4)"#,
        )
        .bind(format!("{prefix}:{}", new_entry_id()?))
        .bind(organization_id)
        .bind(difference)
        .bind(expires_at.map(|dt| dt.naive_utc()))
        .execute(&mut *conn)
        .await?;
    } else if difference < 0 {
        let repaid =
            allocate_credit_lots(conn, organization_id, checked_neg(difference)?, None, None)
                .await?;
        cover_dispute_debt(conn, organization_id, repaid).await?;
    }
    Ok(())
}

/// S3: a dispute on spent credits leaves a debt later
/// grants repay; remember which lots repaid it per
/// purchase, so winning the dispute gives the value back
/// to those lots, each with its own expiry.
async fn cover_dispute_debt(
    conn: &mut PgConnection,
    organization_id: &str,
    repaid: Vec<CreditAllocation>,
) -> Result<(), LedgerError> {
    let purchases = sqlx::query(
        r#"SELECT e.id, e.allocations,
                  l."usedMicros" + l."expiredMicros" - l."amountMicros" AS "owedMicros"
           FROM model_credit_entries e JOIN model_credit_lots l ON l.id = e.id
           WHERE e."organizationId" = $1 AND e.source LIKE 'purchase:%'
             AND e."disputedMicros" > 0 AND l."usedMicros" + l."expiredMicros" > l."amountMicros"
           ORDER BY e."createdAt", e.id"#,
    )
    .bind(organization_id)
    .fetch_all(&mut *conn)
    .await?;
    let mut remaining = repaid;
    for purchase in &purchases {
        let id: String = purchase.try_get("id")?;
        let owed: i64 = purchase.try_get("owedMicros")?;
        let stored_value: Option<Value> = purchase.try_get("allocations")?;
        let stored = match read_allocations(&id, stored_value.as_ref()) {
            Ok(stored) => stored,
            Err(LedgerError::UnreadableAllocations(_)) => {
                report_unreadable(
                    "Dispute allocations cannot be read; later repayment is not linked",
                    &id,
                );
                continue;
            }
            Err(error) => return Err(error),
        };
        let mut gap = checked_sub(owed, allocated_micros(&stored)?)?;
        let mut taken: Vec<CreditAllocation> = Vec::new();
        for allocation in remaining.iter_mut() {
            if gap <= 0 {
                break;
            }
            let held = allocation.amount_micros;
            let used = held.min(gap);
            if used == 0 {
                continue;
            }
            taken.push(CreditAllocation::new(allocation.lot_id.clone(), used));
            allocation.amount_micros = checked_sub(held, used)?;
            gap = checked_sub(gap, used)?;
        }
        if !taken.is_empty() {
            let mut merged = stored;
            merged.extend(taken);
            sqlx::query("UPDATE model_credit_entries SET allocations = $2 WHERE id = $1")
                .bind(&id)
                .bind(allocations_to_json(&merged))
                .execute(&mut *conn)
                .await?;
        }
    }
    Ok(())
}

/// R1: resize a lot to `amount`, optionally setting its
/// expiry. A lot with an expiry refuses a different one;
/// a cut removes expired value first.
pub async fn resize_credit_lot(
    conn: &mut PgConnection,
    id: &str,
    amount: i64,
    expires_at: Option<DateTime<Utc>>,
) -> Result<(), LedgerError> {
    let lot = find_lot_or_throw(conn, id).await?;
    if let (Some(existing), Some(given)) = (lot.expires_at, expires_at)
        && millis(existing) != millis(given)
    {
        return Err(LedgerError::ServicePeriodChanged);
    }
    if amount == lot.amount_micros
        && (expires_at.is_none()
            || lot
                .expires_at
                .is_some_and(|existing| millis(existing) == millis(expires_at.unwrap())))
    {
        return Ok(());
    }
    let expired = if amount < lot.amount_micros {
        positive(checked_sub(
            checked_add(lot.expired_micros, amount)?,
            lot.amount_micros,
        )?)
    } else {
        lot.expired_micros
    };
    let available = positive(checked_sub(
        checked_sub(amount, lot.used_micros)?,
        expired,
    )?);
    if let Some(given) = expires_at {
        sqlx::query(
            r#"UPDATE model_credit_lots
               SET "amountMicros" = $2, "availableMicros" = $3, "expiredMicros" = $4, "expiresAt" = $5
               WHERE id = $1"#,
        )
        .bind(id)
        .bind(amount)
        .bind(available)
        .bind(expired)
        .bind(given.naive_utc())
        .execute(&mut *conn)
        .await?;
    } else {
        sqlx::query(
            r#"UPDATE model_credit_lots
               SET "amountMicros" = $2, "availableMicros" = $3, "expiredMicros" = $4
               WHERE id = $1"#,
        )
        .bind(id)
        .bind(amount)
        .bind(available)
        .bind(expired)
        .execute(&mut *conn)
        .await?;
    }
    set_expired_credits(conn, id, expired).await
}

/// E2: one entry per lot with source `expiry:<lot id>` and
/// amount `−expired`; the balance moves by the difference.
/// The account row must already be locked.
pub async fn set_expired_credits(
    conn: &mut PgConnection,
    lot_id: &str,
    expired: i64,
) -> Result<(), LedgerError> {
    let lot = find_lot_or_throw(conn, lot_id).await?;
    let source = format!("expiry:{lot_id}");
    let existing: Option<i64> = sqlx::query_scalar(
        "SELECT \"amountMicros\" FROM model_credit_entries WHERE source = $1",
    )
    .bind(&source)
    .fetch_optional(&mut *conn)
    .await?;
    let amount = checked_neg(expired)?;
    let delta = checked_sub(amount, existing.unwrap_or(0))?;
    if delta == 0 {
        return Ok(());
    }
    sqlx::query(
        r#"INSERT INTO model_credit_entries (id, source, "organizationId", "amountMicros")
           VALUES ($1, $2, $3, $4)
           ON CONFLICT (source) DO UPDATE SET "amountMicros" = EXCLUDED."amountMicros""#,
    )
    .bind(new_entry_id()?)
    .bind(&source)
    .bind(&lot.organization_id)
    .bind(amount)
    .execute(&mut *conn)
    .await?;
    sqlx::query(
        r#"UPDATE model_credit_accounts
           SET "balanceMicros" = "balanceMicros" + $2, "updatedAt" = CURRENT_TIMESTAMP
           WHERE "organizationId" = $1"#,
    )
    .bind(&lot.organization_id)
    .bind(delta)
    .execute(&mut *conn)
    .await?;
    Ok(())
}

/// E1: move every lapsed lot's available value into
/// expired, journalled through E2.
pub async fn expire_credit_lots(
    conn: &mut PgConnection,
    organization_id: &str,
    now: DateTime<Utc>,
) -> Result<(), LedgerError> {
    let lots = sqlx::query(sqlx::AssertSqlSafe(format!(
        "SELECT {LOT_COLUMNS} FROM model_credit_lots \
         WHERE \"organizationId\" = $1 AND \"expiresAt\" <= $2 AND \"availableMicros\" > 0"
    )))
    .bind(organization_id)
    .bind(now.naive_utc())
    .fetch_all(&mut *conn)
    .await?;
    for row in &lots {
        let lot = lot_from_row(row)?;
        let expired = checked_add(lot.expired_micros, lot.available_micros)?;
        sqlx::query(
            r#"UPDATE model_credit_lots
               SET "availableMicros" = 0, "expiredMicros" = $2 WHERE id = $1"#,
        )
        .bind(&lot.id)
        .bind(expired)
        .execute(&mut *conn)
        .await?;
        set_expired_credits(conn, &lot.id, expired).await?;
    }
    Ok(())
}

/// A1: spend from lots, expiring soonest first (no-expiry
/// lots last), moving available to used. `now` excludes
/// lots already lapsed at `now` (absent: no time limit);
/// `created_before` only considers lots created at or
/// before it. Returns what was covered, possibly less
/// than asked.
pub async fn allocate_credit_lots(
    conn: &mut PgConnection,
    organization_id: &str,
    amount: i64,
    now: Option<DateTime<Utc>>,
    created_before: Option<DateTime<Utc>>,
) -> Result<Vec<CreditAllocation>, LedgerError> {
    let mut remaining = amount;
    let mut allocations: Vec<CreditAllocation> = Vec::new();
    while remaining > 0 {
        let lots = sqlx::query(
            r#"SELECT id, "availableMicros" FROM model_credit_lots
               WHERE "organizationId" = $1 AND "availableMicros" > 0
                 AND ($2::timestamp IS NULL OR "createdAt" <= $2)
                 AND ($3::timestamp IS NULL OR "expiresAt" IS NULL OR "expiresAt" > $3)
               ORDER BY "expiresAt" ASC NULLS LAST, "createdAt" ASC, id ASC
               LIMIT 32"#,
        )
        .bind(organization_id)
        .bind(created_before.map(|dt| dt.naive_utc()))
        .bind(now.map(|dt| dt.naive_utc()))
        .fetch_all(&mut *conn)
        .await?;
        if lots.is_empty() {
            break;
        }
        for lot in &lots {
            if remaining == 0 {
                break;
            }
            let id: String = lot.try_get("id")?;
            let available: i64 = lot.try_get("availableMicros")?;
            let used = remaining.min(available);
            sqlx::query(
                r#"UPDATE model_credit_lots
                   SET "availableMicros" = "availableMicros" - $2,
                       "usedMicros" = "usedMicros" + $2
                   WHERE id = $1"#,
            )
            .bind(&id)
            .bind(used)
            .execute(&mut *conn)
            .await?;
            allocations.push(CreditAllocation::new(id, used));
            remaining = checked_sub(remaining, used)?;
        }
    }
    Ok(allocations)
}

/// B1: give allocations back, latest first. A lapsed lot
/// moves the returned availability into expired instead
/// of minting spendable funds; lowering a lot's debt
/// triggers B2. Returns the allocations still holding
/// something.
pub async fn give_back_credit_lots(
    conn: &mut PgConnection,
    mut allocations: Vec<CreditAllocation>,
    amount: i64,
    now: DateTime<Utc>,
) -> Result<Vec<CreditAllocation>, LedgerError> {
    let mut remaining = amount;
    for index in (0..allocations.len()).rev() {
        if remaining <= 0 {
            break;
        }
        let held = allocations[index].amount_micros;
        let returned = remaining.min(held);
        let lot_id = allocations[index].lot_id.clone();
        let lot = find_lot_or_throw(conn, &lot_id).await?;
        let used_new = checked_sub(lot.used_micros, returned)?;
        let mut expired_new = lot.expired_micros;
        let mut available_new = positive(checked_sub(
            checked_sub(lot.amount_micros, used_new)?,
            expired_new,
        )?);
        if let Some(expires_at) = lot.expires_at
            && millis(expires_at) <= millis(now)
        {
            expired_new = checked_add(expired_new, available_new)?;
            available_new = 0;
        }
        sqlx::query(
            r#"UPDATE model_credit_lots
               SET "usedMicros" = $2, "availableMicros" = $3, "expiredMicros" = $4
               WHERE id = $1"#,
        )
        .bind(&lot_id)
        .bind(used_new)
        .bind(available_new)
        .bind(expired_new)
        .execute(&mut *conn)
        .await?;
        if expired_new != lot.expired_micros {
            set_expired_credits(conn, &lot_id, expired_new).await?;
        }
        let owed_before = owed_micros(&lot)?;
        let repaid = checked_sub(
            owed_before,
            positive(checked_sub(
                checked_add(used_new, expired_new)?,
                lot.amount_micros,
            )?),
        )?;
        if repaid > 0 {
            return_dispute_repayment(conn, &lot_id, repaid, now).await?;
        }
        allocations[index].amount_micros = checked_sub(held, returned)?;
        remaining = checked_sub(remaining, returned)?;
    }
    allocations.retain(|allocation| allocation.amount_micros > 0);
    Ok(allocations)
}

/// B2: value returned to a disputed purchase's lot pays
/// down its debt instead of becoming spendable, so the
/// lots that repaid that debt get it back, each keeping
/// its own expiry.
async fn return_dispute_repayment(
    conn: &mut PgConnection,
    lot_id: &str,
    amount: i64,
    now: DateTime<Utc>,
) -> Result<(), LedgerError> {
    let purchase: Option<(String, Option<Value>)> = sqlx::query_as(
        "SELECT source, allocations FROM model_credit_entries WHERE id = $1",
    )
    .bind(lot_id)
    .fetch_optional(&mut *conn)
    .await?;
    let Some((source, allocations_value)) = purchase else {
        return Ok(());
    };
    if !source.starts_with("purchase:") {
        return Ok(());
    }
    let stored = match read_allocations(lot_id, allocations_value.as_ref()) {
        Ok(stored) => stored,
        Err(LedgerError::UnreadableAllocations(_)) => {
            report_unreadable(
                "Dispute allocations cannot be read; repayment is not returned",
                lot_id,
            );
            return Ok(());
        }
        Err(error) => return Err(error),
    };
    let stored_micros = allocated_micros(&stored)?;
    let remaining =
        Box::pin(give_back_credit_lots(conn, stored, amount, now)).await?;
    if allocated_micros(&remaining)? != stored_micros {
        sqlx::query("UPDATE model_credit_entries SET allocations = $2 WHERE id = $1")
            .bind(lot_id)
            .bind(allocations_to_json(&remaining))
            .execute(&mut *conn)
            .await?;
    }
    Ok(())
}

