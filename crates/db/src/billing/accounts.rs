//! Billing accounts and subscription snapshots (BIL-8,
//! C1/C2/Y1–Y4): the stored customer per organization
//! and the race-safe snapshot write. TS source:
//! `packages/db/src/billing/billing.ts`.

use chrono::{DateTime, Utc};
use sqlx::{AssertSqlSafe, PgPool, Row};

use rakazo_adapters::billing::{BillingSubscriptionSnapshot, BillingSubscriptionStatus};
use rakazo_contracts::billing::{ByokInterval, ByokTier};

use super::trials::mark_owners_trial_used_for_customer;
use super::{AccountError, naive, optional_utc_timestamp, utc_timestamp};

/// One stored `billing_accounts` row.
#[derive(Clone, Debug, PartialEq)]
pub struct BillingAccount {
    pub organization_id: String,
    pub customer_id: String,
    pub credit_amount_cents: Option<i32>,
    pub byok_price_cents: Option<i32>,
    pub seats: Option<i32>,
    pub byok_interval: Option<String>,
    pub byok_tier: Option<String>,
    pub subscription_id: Option<String>,
    pub subscription_item_id: Option<String>,
    pub price_id: Option<String>,
    pub status: Option<String>,
    pub cancellation_reason: Option<String>,
    pub cancellation_comment: Option<String>,
    pub trial_ends_at: Option<DateTime<Utc>>,
    pub current_period_starts_at: Option<DateTime<Utc>>,
    pub current_period_ends_at: Option<DateTime<Utc>>,
    pub ended_at: Option<DateTime<Utc>>,
    pub subscribed_at: Option<DateTime<Utc>>,
    pub paid_at: Option<DateTime<Utc>>,
    pub synced_at: Option<DateTime<Utc>>,
    pub cancel_at_period_end: bool,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

const ACCOUNT_COLUMNS: &str = r#""organizationId", "customerId", "creditAmountCents",
    "byokPriceCents", seats, "byokInterval", "byokTier", "subscriptionId",
    "subscriptionItemId", "priceId", status, "cancellationReason",
    "cancellationComment", "trialEndsAt", "currentPeriodStartsAt",
    "currentPeriodEndsAt", "endedAt", "subscribedAt", "paidAt", "syncedAt",
    "cancelAtPeriodEnd", "createdAt", "updatedAt""#;

impl BillingAccount {
    pub(super) fn from_row(row: &sqlx::postgres::PgRow) -> Result<Self, AccountError> {
        Ok(BillingAccount {
            organization_id: row.try_get("organizationId")?,
            customer_id: row.try_get("customerId")?,
            credit_amount_cents: row.try_get("creditAmountCents")?,
            byok_price_cents: row.try_get("byokPriceCents")?,
            seats: row.try_get("seats")?,
            byok_interval: row.try_get("byokInterval")?,
            byok_tier: row.try_get("byokTier")?,
            subscription_id: row.try_get("subscriptionId")?,
            subscription_item_id: row.try_get("subscriptionItemId")?,
            price_id: row.try_get("priceId")?,
            status: row.try_get("status")?,
            cancellation_reason: row.try_get("cancellationReason")?,
            cancellation_comment: row.try_get("cancellationComment")?,
            trial_ends_at: optional_utc_timestamp(row, "trialEndsAt")?,
            current_period_starts_at: optional_utc_timestamp(row, "currentPeriodStartsAt")?,
            current_period_ends_at: optional_utc_timestamp(row, "currentPeriodEndsAt")?,
            ended_at: optional_utc_timestamp(row, "endedAt")?,
            subscribed_at: optional_utc_timestamp(row, "subscribedAt")?,
            paid_at: optional_utc_timestamp(row, "paidAt")?,
            synced_at: optional_utc_timestamp(row, "syncedAt")?,
            cancel_at_period_end: row.try_get("cancelAtPeriodEnd")?,
            created_at: utc_timestamp(row, "createdAt")?,
            updated_at: utc_timestamp(row, "updatedAt")?,
        })
    }
}

/// The stored billing account, when one exists.
pub async fn billing_account_for_organization(
    pool: &PgPool,
    organization_id: &str,
) -> Result<Option<BillingAccount>, AccountError> {
    let sql = format!(
        r#"SELECT {ACCOUNT_COLUMNS} FROM billing_accounts WHERE "organizationId" = $1"#
    );
    let row = sqlx::query(AssertSqlSafe(sql))
        .bind(organization_id)
        .fetch_optional(pool)
        .await?;
    row.as_ref().map(BillingAccount::from_row).transpose()
}

/// C1: idempotent per organization — a concurrent create
/// keeps the first stored customer, and both callers see
/// that row.
pub async fn create_billing_account(
    pool: &PgPool,
    organization_id: &str,
    customer_id: &str,
) -> Result<BillingAccount, AccountError> {
    let inserted = sqlx::query(
        r#"INSERT INTO billing_accounts
             ("organizationId", "customerId", "updatedAt")
           VALUES ($1, $2, clock_timestamp())
           ON CONFLICT ("organizationId") DO NOTHING
           RETURNING "organizationId""#,
    )
    .bind(organization_id)
    .bind(customer_id)
    .fetch_optional(pool)
    .await;
    match inserted {
        Ok(Some(_)) => {}
        Ok(None) => {}
        Err(sqlx::Error::Database(db)) if db.code().as_deref() == Some("23505") => {
            // The customer already belongs to another
            // organization (TS rethrows when no account
            // exists for this organization).
            if billing_account_for_organization(pool, organization_id)
                .await?
                .is_none()
            {
                return Err(AccountError::Db(sqlx::Error::Database(db)));
            }
        }
        Err(error) => return Err(AccountError::Db(error)),
    }
    billing_account_for_organization(pool, organization_id)
        .await?
        .ok_or(AccountError::NotFound)
}

/// C2: point the organization at a new customer after
/// the provider deleted the old one, clearing the old
/// subscription snapshot but keeping `subscribedAt` and
/// `paidAt`. Returns the stored row either way.
pub async fn replace_billing_customer(
    pool: &PgPool,
    organization_id: &str,
    previous_customer_id: &str,
    customer_id: &str,
) -> Result<BillingAccount, AccountError> {
    sqlx::query(
        r#"UPDATE billing_accounts
              SET "customerId" = $3, "creditAmountCents" = NULL,
                  "byokPriceCents" = NULL, "byokInterval" = NULL,
                  "byokTier" = NULL, "subscriptionId" = NULL,
                  "subscriptionItemId" = NULL, "priceId" = NULL,
                  status = NULL, seats = NULL, "trialEndsAt" = NULL,
                  "currentPeriodStartsAt" = NULL,
                  "currentPeriodEndsAt" = NULL, "cancelAtPeriodEnd" = false,
                  "endedAt" = NULL, "cancellationReason" = NULL,
                  "cancellationComment" = NULL, "syncedAt" = NULL,
                  "updatedAt" = clock_timestamp()
            WHERE "organizationId" = $1 AND "customerId" = $2"#,
    )
    .bind(organization_id)
    .bind(previous_customer_id)
    .bind(customer_id)
    .execute(pool)
    .await?;
    billing_account_for_organization(pool, organization_id)
        .await?
        .ok_or(AccountError::NotFound)
}

/// Y1: the database clock before the provider is asked,
/// so API instances with skewed clocks still order
/// snapshot writes correctly.
pub async fn begin_snapshot(pool: &PgPool) -> Result<DateTime<Utc>, AccountError> {
    let value: DateTime<Utc> =
        sqlx::query_scalar("SELECT clock_timestamp()").fetch_one(pool).await?;
    Ok(value)
}

fn status_text(status: BillingSubscriptionStatus) -> &'static str {
    status.as_str()
}

fn interval_text(interval: ByokInterval) -> &'static str {
    match interval {
        ByokInterval::Month => "month",
        ByokInterval::Year => "year",
    }
}

fn tier_text(tier: ByokTier) -> &'static str {
    match tier {
        ByokTier::Standard => "standard",
        ByokTier::Pro => "pro",
        ByokTier::Max => "max",
        ByokTier::Ultra => "ultra",
    }
}

fn reason_text(
    reason: rakazo_contracts::billing::BillingCancellationReason,
) -> &'static str {
    use rakazo_contracts::billing::BillingCancellationReason as R;
    match reason {
        R::TooExpensive => "too_expensive",
        R::MissingFeatures => "missing_features",
        R::SwitchedService => "switched_service",
        R::Unused => "unused",
        R::CustomerService => "customer_service",
        R::TooComplex => "too_complex",
        R::LowQuality => "low_quality",
        R::Other => "other",
    }
}

fn cents(value: Option<i64>) -> Result<Option<i32>, AccountError> {
    value
        .map(i32::try_from)
        .transpose()
        .map_err(|_| AccountError::Message("Billing amount out of range".to_owned()))
}

/// Y2–Y4: overwrite the stored snapshot (none clears it)
/// only where no sync that started later has written.
/// With a snapshot, also set `subscribedAt` once and mark
/// the owners' trial used, even when Y2 wrote nothing;
/// `paidAt` is set once when the snapshot carries one.
/// Returns true when Y2 wrote or an account exists for
/// the customer.
///
/// The column is timestamp(3): compare at millisecond
/// granularity, as TS's Date does. Rounding up to the
/// next millisecond would drop a same-request sync that
/// started after the previous write landed.
pub async fn write_snapshot(
    pool: &PgPool,
    customer_id: &str,
    started_at: DateTime<Utc>,
    snapshot: Option<&BillingSubscriptionSnapshot>,
) -> Result<bool, AccountError> {
    let started_ms =
        DateTime::from_timestamp_millis(started_at.timestamp_millis()).unwrap_or(started_at);
    let written = sqlx::query(
        r#"UPDATE billing_accounts
              SET "creditAmountCents" = $2, "byokPriceCents" = $3,
                  "byokInterval" = $4, "byokTier" = $5,
                  "subscriptionId" = $6, "subscriptionItemId" = $7,
                  "priceId" = $8, status = $9, seats = $10,
                  "trialEndsAt" = $11, "currentPeriodStartsAt" = $12,
                  "currentPeriodEndsAt" = $13, "cancelAtPeriodEnd" = $14,
                  "endedAt" = $15, "cancellationReason" = $16,
                  "cancellationComment" = $17, "syncedAt" = $18,
                  "updatedAt" = clock_timestamp()
            WHERE "customerId" = $1
              AND ("syncedAt" IS NULL OR "syncedAt" <= $18)"#,
    )
    .bind(customer_id)
    .bind(cents(snapshot.and_then(|s| s.credit_amount_cents))?)
    .bind(cents(snapshot.and_then(|s| s.byok_price_cents))?)
    .bind(snapshot.and_then(|s| s.byok_interval).map(interval_text))
    .bind(snapshot.and_then(|s| s.byok_tier).map(tier_text))
    .bind(snapshot.map(|s| &s.subscription_id))
    .bind(snapshot.map(|s| &s.subscription_item_id))
    .bind(snapshot.map(|s| &s.price_id))
    .bind(snapshot.map(|s| status_text(s.status)))
    .bind(cents(snapshot.map(|s| s.seats))?)
    .bind(snapshot.and_then(|s| s.trial_ends_at).map(naive))
    .bind(snapshot.and_then(|s| s.current_period_starts_at).map(naive))
    .bind(snapshot.and_then(|s| s.current_period_ends_at).map(naive))
    .bind(snapshot.is_some_and(|s| s.cancel_at_period_end))
    .bind(snapshot.and_then(|s| s.ended_at).map(naive))
    .bind(snapshot.and_then(|s| s.cancellation_reason).map(reason_text))
    .bind(snapshot.and_then(|s| s.cancellation_comment.as_deref()))
    .bind(naive(started_ms))
    .execute(pool)
    .await?;
    if snapshot.is_some() {
        sqlx::query(
            r#"UPDATE billing_accounts
                SET "subscribedAt" = $2, "updatedAt" = clock_timestamp()
              WHERE "customerId" = $1 AND "subscribedAt" IS NULL"#,
        )
        .bind(customer_id)
        .bind(naive(started_ms))
        .execute(pool)
        .await?;
        mark_owners_trial_used_for_customer(pool, customer_id).await?;
    }
    if let Some(paid_at) = snapshot.and_then(|s| s.paid_at) {
        sqlx::query(
            r#"UPDATE billing_accounts
                SET "paidAt" = $2, "updatedAt" = clock_timestamp()
              WHERE "customerId" = $1 AND "paidAt" IS NULL"#,
        )
        .bind(customer_id)
        .bind(naive(paid_at))
        .execute(pool)
        .await?;
    }
    if written.rows_affected() > 0 {
        return Ok(true);
    }
    let exists: Option<i64> = sqlx::query_scalar(
        r#"SELECT 1::bigint FROM billing_accounts WHERE "customerId" = $1"#,
    )
    .bind(customer_id)
    .fetch_optional(pool)
    .await?;
    Ok(exists.is_some())
}
