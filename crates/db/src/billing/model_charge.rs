//! Charging a model call (BIL-3, R/S/F): hold the maximum
//! price, settle to the real cost, and persist a receipt.
//! TS root: `packages/db/src/billing/model-credits.ts`.

use chrono::{DateTime, Utc};
use serde_json::Value;
use sqlx::{PgConnection, PgPool, Row};

use crate::system_tx::Isolation;

use super::credit_cap::enforce_model_credit_cap;
use super::credit_lots::{
    allocate_credit_lots, allocated_micros, expire_credit_lots, give_back_credit_lots,
    prepare_credit_lots, read_allocations, sync_lot_balance,
};
use super::{LedgerError, checked_neg, checked_sub, new_entry_id, transact};

/// The reconciler's fallback cost source (TS
/// `RECONCILED_ESTIMATE_COST_SOURCE`).
pub const RECONCILED_ESTIMATE_COST_SOURCE: &str = "reconciled-estimate";

const MICROS_PER_DOLLAR: f64 = 1_000_000.0;

/// `ceil(usd × 1,000,000)` in double precision, as TS
/// computes it; never through a decimal type.
fn ceil_micros(usd: f64) -> Result<i64, LedgerError> {
    let micros = (usd * MICROS_PER_DOLLAR).ceil();
    if micros > i64::MAX as f64 {
        return Err(LedgerError::Overflow);
    }
    Ok(micros as i64)
}

/// Who a call is charged to. Every field is optional, as
/// in TS; a given field must match a replayed hold (R4).
#[derive(Clone, Default)]
pub struct CallAttribution {
    pub call_id: Option<String>,
    pub user_id: Option<String>,
    pub space_id: Option<String>,
    pub run_id: Option<String>,
    pub provider: Option<String>,
    pub model: Option<String>,
    /// The funding snapshot, stored with the hold and
    /// compared by JSON value on replay (R4).
    pub usage: Option<Value>,
}

/// R1–R7: hold `max_cost_usd` before the provider call and
/// return the entry id (the `callId`).
pub async fn reserve_model_credits(
    pool: &PgPool,
    organization_id: &str,
    max_cost_usd: f64,
    attribution: &CallAttribution,
    now: DateTime<Utc>,
) -> Result<String, LedgerError> {
    if !max_cost_usd.is_finite() || max_cost_usd <= 0.0 || max_cost_usd > 10_000.0 {
        return Err(LedgerError::Unpriced);
    }
    let amount = ceil_micros(max_cost_usd)?;
    let call_id = match &attribution.call_id {
        Some(call_id) => call_id.clone(),
        None => new_entry_id()?,
    };
    let org = organization_id.to_owned();
    let attribution = attribution.clone();
    transact(
        pool,
        "reserve model credits",
        Isolation::ReadCommitted,
        async move |conn| {
            reserve_in_tx(conn, &org, amount, &attribution, &call_id, now).await
        },
    )
    .await
}

/// JSON equality ignoring object key order (R4 trap):
/// canonicalize by sorting keys recursively.
fn canonical_json(value: &Value) -> Value {
    match value {
        Value::Object(map) => {
            let mut entries: Vec<(&String, &Value)> = map.iter().collect();
            entries.sort_by(|a, b| a.0.cmp(b.0));
            Value::Object(
                entries
                    .into_iter()
                    .map(|(key, item)| (key.clone(), canonical_json(item)))
                    .collect(),
            )
        }
        Value::Array(items) => Value::Array(items.iter().map(canonical_json).collect()),
        other => other.clone(),
    }
}

async fn reserve_in_tx(
    conn: &mut PgConnection,
    organization_id: &str,
    amount: i64,
    attribution: &CallAttribution,
    call_id: &str,
    now: DateTime<Utc>,
) -> Result<String, LedgerError> {
    // Piggyback the nullable cap lookup on the account
    // lock, as TS does: no extra round trip uncapped.
    let cap: Option<Option<i64>> = sqlx::query_scalar(
        r#"SELECT (SELECT "modelCreditCapMicros" FROM "user" WHERE id = $2)
             AS "modelCreditCapMicros"
           FROM model_credit_accounts WHERE "organizationId" = $1 FOR UPDATE"#,
    )
    .bind(organization_id)
    .bind(attribution.user_id.as_deref())
    .fetch_optional(&mut *conn)
    .await?;

    let existing = sqlx::query(
        r#"SELECT id, "organizationId", "userId", "spaceId", provider, model, usage
           FROM model_credit_entries WHERE "callId" = $1"#,
    )
    .bind(call_id)
    .fetch_optional(&mut *conn)
    .await?;
    if let Some(existing) = existing {
        let stored_org: String = existing.try_get("organizationId")?;
        if stored_org != organization_id {
            return Err(LedgerError::CallBelongsToAnotherAccount);
        }
        let fields: [(Option<&String>, &str); 4] = [
            (attribution.user_id.as_ref(), "userId"),
            (attribution.space_id.as_ref(), "spaceId"),
            (attribution.provider.as_ref(), "provider"),
            (attribution.model.as_ref(), "model"),
        ];
        for (given, column) in fields {
            if let Some(given) = given {
                let stored: Option<String> = existing.try_get(column)?;
                if stored.as_ref() != Some(given) {
                    return Err(LedgerError::AttributionChanged);
                }
            }
        }
        if let Some(given) = &attribution.usage {
            let stored: Option<Value> = existing.try_get("usage")?;
            let matches = stored
                .as_ref()
                .is_some_and(|stored| canonical_json(stored) == canonical_json(given));
            if !matches {
                return Err(LedgerError::FundingSnapshotChanged);
            }
        }
        return Ok(existing.try_get("id")?);
    }

    if let (Some(user_id), Some(_)) = (&attribution.user_id, cap.flatten()) {
        enforce_model_credit_cap(conn, user_id, amount).await?;
    }
    let withheld = prepare_credit_lots(conn, organization_id, now).await?;
    expire_credit_lots(conn, organization_id, now).await?;

    // Atomic debit: concurrent calls cannot reserve the
    // same available funds.
    let reserved = sqlx::query(
        r#"UPDATE model_credit_accounts
           SET "balanceMicros" = "balanceMicros" - $2, "updatedAt" = CURRENT_TIMESTAMP
           WHERE "organizationId" = $1 AND "balanceMicros" >= $2 + $3"#,
    )
    .bind(organization_id)
    .bind(amount)
    .bind(withheld)
    .execute(&mut *conn)
    .await?;
    if reserved.rows_affected() != 1 {
        return Err(LedgerError::CreditsExhausted);
    }

    let allocations = allocate_credit_lots(conn, organization_id, amount, Some(now), None).await?;
    let funded = allocated_micros(&allocations)?;
    let allocations_json = serde_json::json!(
        allocations.iter().map(|a| a.to_json()).collect::<Vec<_>>()
    );
    sqlx::query(
        r#"INSERT INTO model_credit_entries
             (id, "callId", source, "organizationId", "userId", "spaceId", "runId",
              provider, model, usage, "amountMicros", pending, allocations,
              "fundedMicros", "reconciliationState", "nextReconcileAt")
           VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, true, $12, $13,
                   'pending', $14)"#,
    )
    .bind(call_id)
    .bind(call_id)
    .bind(format!("call:{call_id}"))
    .bind(organization_id)
    .bind(attribution.user_id.as_deref())
    .bind(attribution.space_id.as_deref())
    .bind(attribution.run_id.as_deref())
    .bind(attribution.provider.as_deref())
    .bind(attribution.model.as_deref())
    .bind(attribution.usage.clone())
    .bind(checked_neg(amount)?)
    .bind(allocations_json)
    .bind(funded)
    .bind((now + chrono::Duration::minutes(5)).naive_utc())
    .execute(&mut *conn)
    .await?;
    Ok(call_id.to_owned())
}

/// S1–S4 inside the caller's transaction: replace the
/// hold by the real cost. A NULL cost changes nothing;
/// an unknown id changes nothing.
pub async fn settle_model_credits_tx(
    conn: &mut PgConnection,
    reservation_id: &str,
    cost_usd: Option<f64>,
    reconcile: bool,
    now: DateTime<Utc>,
) -> Result<(), LedgerError> {
    let Some(cost_usd) = cost_usd else {
        return Ok(());
    };
    if !cost_usd.is_finite() || cost_usd < 0.0 {
        return Err(LedgerError::InvalidCost);
    }
    let organization_id: Option<String> = sqlx::query_scalar(
        r#"SELECT "organizationId" FROM model_credit_entries WHERE id = $1"#,
    )
    .bind(reservation_id)
    .fetch_optional(&mut *conn)
    .await?;
    let Some(organization_id) = organization_id else {
        return Ok(());
    };
    sqlx::query(
        r#"SELECT "organizationId" FROM model_credit_accounts
           WHERE "organizationId" = $1 FOR UPDATE"#,
    )
    .bind(&organization_id)
    .execute(&mut *conn)
    .await?;
    sqlx::query(r#"SELECT id FROM model_credit_entries WHERE id = $1 FOR UPDATE"#)
        .bind(reservation_id)
        .execute(&mut *conn)
        .await?;

    let withheld = prepare_credit_lots(conn, &organization_id, now).await?;
    expire_credit_lots(conn, &organization_id, now).await?;

    let entry = sqlx::query(
        r#"SELECT "amountMicros", pending, allocations
           FROM model_credit_entries WHERE id = $1"#,
    )
    .bind(reservation_id)
    .fetch_optional(&mut *conn)
    .await?;
    let Some(entry) = entry else {
        return Ok(());
    };
    let old_amount: i64 = entry.try_get("amountMicros")?;
    let pending: bool = entry.try_get("pending")?;
    if !pending && !reconcile {
        return Ok(());
    }
    let amount = checked_neg(ceil_micros(cost_usd)?)?;
    if !pending && amount == old_amount {
        return Ok(());
    }

    let stored: Option<Value> = entry.try_get("allocations")?;
    let mut allocations = read_allocations(reservation_id, stored.as_ref())?;
    let difference = checked_sub(amount, old_amount)?;
    if difference > 0 {
        // Lower cost: return the difference, reduced by
        // the part of the old amount no lot had funded.
        let funded = allocated_micros(&allocations)?;
        let unfunded = checked_sub(checked_neg(old_amount)?, funded)?;
        let refund = checked_sub(difference, unfunded.max(0))?;
        if refund > 0 {
            allocations = give_back_credit_lots(conn, allocations, refund, now).await?;
        }
    } else if difference < 0 {
        // Higher cost: take the rest from the lots, which
        // may cover less; the balance can go below zero.
        allocations.extend(
            allocate_credit_lots(conn, &organization_id, checked_neg(difference)?, Some(now), None)
                .await?,
        );
    }
    let funded = allocated_micros(&allocations)?;
    sqlx::query(
        r#"UPDATE model_credit_entries
           SET pending = false, "amountMicros" = $2, allocations = $3, "fundedMicros" = $4
           WHERE id = $1"#,
    )
    .bind(reservation_id)
    .bind(amount)
    .bind(serde_json::json!(
        allocations.iter().map(|a| a.to_json()).collect::<Vec<_>>()
    ))
    .bind(funded)
    .execute(&mut *conn)
    .await?;
    sqlx::query(
        r#"UPDATE model_credit_accounts
           SET "balanceMicros" = "balanceMicros" + $2, "updatedAt" = CURRENT_TIMESTAMP
           WHERE "organizationId" = $1"#,
    )
    .bind(&organization_id)
    .bind(difference)
    .execute(&mut *conn)
    .await?;
    sync_lot_balance(conn, &organization_id, withheld, None).await
}

/// S1 pool wrapper (TS `settleModelCredits`, never a
/// reconcile correction).
pub async fn settle_model_credits(
    pool: &PgPool,
    reservation_id: &str,
    cost_usd: Option<f64>,
    now: DateTime<Utc>,
) -> Result<(), LedgerError> {
    let id = reservation_id.to_owned();
    transact(
        pool,
        "settle model credits",
        Isolation::ReadCommitted,
        async move |conn| settle_model_credits_tx(conn, &id, cost_usd, false, now).await,
    )
    .await
}

/// F1: a provider cost, the reconciler's last resort, or
/// a proven pre-generation stop is final.
pub fn has_final_model_cost(
    cost_usd: Option<f64>,
    cost_source: Option<&str>,
    usage_source: Option<&str>,
) -> bool {
    let Some(cost_usd) = cost_usd else {
        return false;
    };
    if !cost_usd.is_finite() || cost_usd < 0.0 {
        return false;
    }
    matches!(
        cost_source,
        Some("provider-reported")
            | Some("deployment-tariff")
            | Some("free-endpoint")
            | Some(RECONCILED_ESTIMATE_COST_SOURCE)
    ) || (cost_usd == 0.0 && matches!(usage_source, Some("not-started") | Some("provider-rejected")))
}

/// What a receipt carries (F2): the stored usage JSON
/// plus the fields the settlement decision reads.
#[derive(Clone)]
pub struct ReceiptUsage {
    pub usage: Value,
    pub provider_request_id: Option<String>,
    pub cost_usd: Option<f64>,
    pub usage_source: Option<String>,
}

/// F2: persist a receipt before the canonical usage +
/// settlement transaction. On a pending entry store the
/// usage (and the provider request id when present); a
/// proven pre-generation stop also settles at 0 and makes
/// the entry due for reconciliation now.
pub async fn record_model_credit_receipt(
    pool: &PgPool,
    id: &str,
    usage: Option<&ReceiptUsage>,
    now: DateTime<Utc>,
) -> Result<(), LedgerError> {
    let Some(usage) = usage else {
        return Ok(());
    };
    sqlx::query(
        r#"UPDATE model_credit_entries
           SET usage = $2,
               "providerRequestId" = COALESCE($3, "providerRequestId")
           WHERE id = $1 AND pending = true"#,
    )
    .bind(id)
    .bind(&usage.usage)
    .bind(usage.provider_request_id.as_deref())
    .execute(pool)
    .await?;
    if usage.cost_usd == Some(0.0)
        && matches!(
            usage.usage_source.as_deref(),
            Some("not-started") | Some("provider-rejected")
        )
    {
        let entry_id = id.to_owned();
        transact(
            pool,
            "settle a zero-cost receipt",
            Isolation::ReadCommitted,
            async move |conn| {
                settle_model_credits_tx(conn, &entry_id, Some(0.0), false, now).await?;
                sqlx::query(
                    r#"UPDATE model_credit_entries SET "nextReconcileAt" = $2
                       WHERE id = $1 AND "reconciliationState" = 'pending'"#,
                )
                .bind(&entry_id)
                .bind(now.naive_utc())
                .execute(&mut *conn)
                .await?;
                Ok(())
            },
        )
        .await?;
    }
    Ok(())
}
