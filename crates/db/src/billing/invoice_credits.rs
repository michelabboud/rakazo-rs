//! What one invoice's credits bought and how much
//! of the charge a refund keeps (BIL-20, R3–R5): the
//! credit summary behind `billing refund`, and the
//! refund plan math. TS source:
//! `apps/api/src/cli/admin/billing-commands.ts`
//! (`invoiceCredits`, `refundPlan`).

use chrono::{DateTime, NaiveDateTime, Utc};
use sqlx::{PgPool, Row};

use super::AccountError;
use super::credit_account::unexpired_credit_account;

/// Model credits the invoice bought and used, what
/// the organization spent since, and its balance.
#[derive(Clone, Debug, PartialEq)]
pub struct InvoiceCredits {
    pub usage_known: bool,
    pub from_invoice_micros: i64,
    pub used_micros: i64,
    pub expired_micros: i64,
    pub balance_micros: i64,
    pub by_model: Vec<(String, i64)>,
}

/// How much of the charge to refund.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RefundPlan {
    pub refund_minor: i64,
    pub kept_minor: i64,
    pub balance_after: Option<i64>,
}

/// The credit summary for one refunded invoice
/// (R3); `None` when the organization has no credit
/// account at all.
pub async fn invoice_credits(
    pool: &PgPool,
    organization_id: &str,
    credit_purchase_id: &str,
    refund_created_at: &str,
) -> Result<Option<InvoiceCredits>, AccountError> {
    let has_account: bool = sqlx::query_scalar(
        r#"SELECT EXISTS(SELECT 1 FROM model_credit_accounts WHERE "organizationId" = $1)"#,
    )
    .bind(organization_id)
    .fetch_one(pool)
    .await?;
    if !has_account {
        return Ok(None);
    }
    let account = unexpired_credit_account(pool, organization_id, Utc::now()).await?;
    let source = format!("purchase:{credit_purchase_id}");
    let entry = sqlx::query(
        r#"SELECT id, "organizationId", "amountMicros", "createdAt" AT TIME ZONE 'UTC' AS "createdAt"
             FROM model_credit_entries WHERE source = $1"#,
    )
    .bind(&source)
    .fetch_optional(pool)
    .await?;
    let purchase = entry.filter(|row| {
        row.try_get::<String, _>("organizationId")
            .is_ok_and(|owner| owner == organization_id)
    });
    let (lot_used, lot_amount, lot_expired, lot_expires_at) = match &purchase {
        Some(row) => {
            let lot_id: String = row.try_get("id")?;
            let lot = sqlx::query(
                r#"SELECT "usedMicros", "amountMicros", "expiredMicros",
                          "expiresAt" AT TIME ZONE 'UTC' AS "expiresAt"
                     FROM model_credit_lots WHERE id = $1"#,
            )
            .bind(&lot_id)
            .fetch_optional(pool)
            .await?;
            match lot {
                Some(lot) => (
                    Some(lot.try_get::<i64, _>("usedMicros")?),
                    Some(lot.try_get::<i64, _>("amountMicros")?),
                    Some(lot.try_get::<i64, _>("expiredMicros")?),
                    lot.try_get::<Option<DateTime<Utc>>, _>("expiresAt")?,
                ),
                None => (None, None, None, None),
            }
        }
        None => (None, None, None, None),
    };
    let since: NaiveDateTime = purchase
        .as_ref()
        .and_then(|row| row.try_get::<DateTime<Utc>, _>("createdAt").ok())
        .map(|instant| instant.naive_utc())
        .or_else(|| {
            DateTime::parse_from_rfc3339(refund_created_at)
                .ok()
                .map(|parsed| parsed.naive_utc())
        })
        .unwrap_or_default();
    let spent_rows = sqlx::query(
        r#"SELECT model, SUM("amountMicros")::bigint AS micros
             FROM model_credit_entries
            WHERE "organizationId" = $1 AND "callId" IS NOT NULL AND "createdAt" >= $2
            GROUP BY model"#,
    )
    .bind(organization_id)
    .bind(since)
    .fetch_all(pool)
    .await?;
    let mut by_model: Vec<(String, i64)> = spent_rows
        .iter()
        .filter_map(|row| {
            let micros: Option<i64> = row.try_get("micros").ok()?;
            let spent = -micros?;
            (spent > 0).then_some((
                row.try_get::<Option<String>, _>("model")
                    .ok()
                    .flatten()
                    .unwrap_or_else(|| "unknown".to_owned()),
                spent,
            ))
        })
        .collect();
    by_model.sort_by_key(|entry| std::cmp::Reverse(entry.1));
    let now = Utc::now();
    Ok(Some(InvoiceCredits {
        usage_known: purchase.is_none()
            || lot_used.is_some()
            || purchase
                .as_ref()
                .and_then(|row| row.try_get::<i64, _>("amountMicros").ok())
                == Some(0),
        from_invoice_micros: purchase
            .as_ref()
            .and_then(|row| row.try_get::<i64, _>("amountMicros").ok())
            .unwrap_or_default(),
        used_micros: lot_used.unwrap_or_default(),
        expired_micros: match (lot_expires_at, &lot_amount, &lot_used, &lot_expired) {
            (Some(expires), Some(amount), Some(used), _) if expires <= now => amount - used,
            (_, _, _, expired) => expired.unwrap_or_default(),
        },
        balance_micros: account.balance_micros,
        by_model,
    }))
}

/// How much of the charge to refund (R4/R5):
/// unless `full`, keep the share of the payment
/// that paid for credits already used, so billing
/// sync lands the balance near zero. The `Err`
/// texts are the operator refusals.
pub fn refund_plan(
    credits: Option<&InvoiceCredits>,
    paid_minor: i64,
    full: bool,
) -> Result<RefundPlan, String> {
    if !full && credits.is_some_and(|credits| !credits.usage_known) {
        return Err(
            "This purchase's credit use is not recorded yet. Add --full to refund the whole charge."
                .to_owned(),
        );
    }
    let bought = credits
        .map(|credits| credits.from_invoice_micros)
        .unwrap_or(0);
    let used = match credits {
        Some(credits) if credits.used_micros < bought => credits.used_micros,
        _ => bought,
    };
    let paid = i128::from(paid_minor);
    // Sync grants whole cents in proportion to what
    // stays paid, so keep the least payment whose
    // grant covers the cents used.
    let bought_cents = i128::from(bought) / 10_000;
    let used_cents = (i128::from(used) + 9_999) / 10_000;
    let kept = if full || bought_cents == 0 {
        0
    } else {
        (used_cents * paid + bought_cents - 1) / bought_cents
    };
    if kept >= paid {
        return Err(
            "This invoice's credits are all used, so nothing is left to refund. Add --full to refund the whole charge."
                .to_owned(),
        );
    }
    // Sync shrinks the purchase to what the kept
    // amount buys, cutting expired credits first;
    // only the cut from credits still available
    // comes off the balance.
    let remaining = (bought_cents * kept / paid) * 10_000;
    let bought128 = i128::from(bought);
    let used128 = i128::from(used);
    let available = |amount: i128, expired: i128| {
        let left = amount - used128 - expired;
        if left > 0 { left } else { 0 }
    };
    let expired = i128::from(credits.map(|c| c.expired_micros).unwrap_or(0));
    let expired_after = {
        let cut = expired - (bought128 - remaining);
        if cut > 0 { cut } else { 0 }
    };
    let balance_after = credits.map(|credits| {
        (i128::from(credits.balance_micros) - available(bought128, expired)
            + available(remaining, expired_after)) as i64
    });
    Ok(RefundPlan {
        refund_minor: (paid - kept) as i64,
        kept_minor: kept as i64,
        balance_after,
    })
}
