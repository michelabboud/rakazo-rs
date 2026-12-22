//! The billing ledger (BIL-2): credit accounts, purchases,
//! lots, expiry, and grants over the real base schema. The
//! journal itself is written by PostgreSQL triggers (BIL-1
//! verified them); nothing here inserts journal rows.
//!
//! TS roots: `packages/db/src/billing/model-credits.ts`,
//! `model-credit-lots.ts`, `model-credit-grant.ts`,
//! `onboarding-reward.ts`. One dollar is 1,000,000 micros
//! and one cent is 10,000 micros; every amount is `i64`
//! with checked arithmetic.

pub mod access;
pub mod access_grants;
pub mod allowance;
pub mod allowance_period;
pub mod accounts;
pub mod checkout_lease;
pub mod computer_sizes;
pub mod credit_account;
pub mod credit_cap;
pub mod credit_grant;
pub mod credit_lots;
pub mod credit_purchase;
pub mod deployment;
pub mod invoice_credits;
pub mod partner_sales;
pub mod plan_limit_credentials;
pub mod routine_run_health;
pub mod spending;
pub mod usage_reads;
pub mod referrals;
pub mod media_balance;
pub mod media_charge;
pub mod media_price;
pub mod model_charge;
pub mod owners;
pub mod trials;
pub mod usage_record;



use sqlx::{PgConnection, PgPool, Row};

use crate::system_tx::{self, Isolation};

pub use credit_account::{
    CreditAccount, FreeByokTier, MonthlyCreditUsage, close_credit_account, credit_account,
    expire_credits, monthly_credit_usage, set_model_credit_mode, set_pending_credit_checkout,
    unexpired_credit_account,
};
pub use credit_grant::{
    ModelCreditGrant, OnboardingRewardGrant, claim_first_grant_spend, grant_model_credit,
    grant_onboarding_reward, holds_unspent_credit_grant, model_credit_grant_id,
    onboarding_reward_source,
};
pub use credit_lots::{
    CreditAllocation, allocate_credit_lots, allocated_micros, expire_credit_lots,
    give_back_credit_lots, prepare_credit_lots, read_allocations, resize_credit_lot,
    set_expired_credits, stored_allocations, sync_lot_balance,
};
pub use credit_cap::{ModelCreditCapStatus, model_credit_cap_status, set_model_credit_cap};
pub use credit_purchase::{
    CreditPurchase, begin_purchase_read, finish_purchase_read, reconcile_credit_purchase,
    sync_credit_purchases,
};
pub use allowance::{
    SandboxAllowancePlan, SandboxRunHours, SandboxRunHoursByComputer, SpeechAllowancePlan,
    byok_tier_of, grant_computer_allowance, sandbox_allowance_plan, sandbox_run_hours,
    sandbox_run_hours_by_computer, speech_allowance_plan,
};
pub use allowance_period::{
    allowance_period, latest_monthly_anniversary, monthly_anniversary, months_between,
};
pub use deployment::{model_credits_enabled, upsert_deployment_settings};
pub use computer_sizes::{
    SizeSetting, allowed_sizes_for_organization, chosen_computer_size, effective_computer_size,
    read_account_computer_size, read_space_computer_size, save_account_computer_size,
    save_space_computer_size, sized_kinds,
};
pub use media_balance::{
    HeldImage, MEDIA_JOB_KIND, MediaAllowancePlan, MediaBalance, media_allowance_plan,
    media_balance, queued_media_micros,
};
pub use media_price::{
    MEDIA_REFUSAL_NO_PLAN, MEDIA_REFUSAL_TRIAL, MEDIA_REFUSAL_UNAVAILABLE, MediaKind, MediaPrices,
    PriceMediaOutcome, media_offer_capabilities, media_price_micros, media_refusal_balance,
    media_within_allowance, price_media,
};
pub use media_charge::{charge_media, media_charged_micros};
pub use partner_sales::{
    OpenSale, claim_sale_report, insert_sale, insert_withdrawn_sales, mark_sale_refunded,
    open_sales, partner_founder, unclaim_sale_report,
};
pub use referrals::{
    ReferralSettle, decide_referral_outcome, extend_free_period_reward, insert_referral,
    mark_referral_rewarded, referral_code_for, referral_code_owner, referral_for_settle,
};
pub use model_charge::{
    CallAttribution, RECONCILED_ESTIMATE_COST_SOURCE, ReceiptUsage, has_final_model_cost,
    record_model_credit_receipt, reserve_model_credits, settle_model_credits,
    settle_model_credits_tx,
};
pub use access::{
    active_free_tier, byok_free_until, has_billing_access, has_model_access,
    member_has_model_access, needs_billing_portal, space_has_model_access,
};
pub use access_grants::{
    AccessGrant, access_grants_for_email, apply_access_grants, create_access_grant,
    credit_code_claims, credit_code_claims_tx, credit_code_row, credit_code_row_tx,
    insert_credit_code_row, insert_credit_code_row_tx, list_access_grants,
    revoke_access_grant,
};
pub use accounts::{
    BillingAccount, begin_snapshot, billing_account_for_organization, create_billing_account,
    replace_billing_customer, write_snapshot,
};
pub use checkout_lease::{
    CheckoutLeaseOptions, UnderLease, bound_lock_waits, is_lock_timeout, with_checkout_lease,
};
pub use owners::{
    GUEST_ROLE, is_guest_role, is_owner_role, organization_being_deleted, organization_for_member,
    organization_owner_id, owned_billing_accounts, owned_organization_id, seat_count,
};
pub use trials::{
    ByokTrialCheckoutHold, FREE_MONTH_DAYS, TrialPlan, extend_byok_free_period,
    extend_byok_trial_checkout,
    keep_organization_trial_use, mark_owners_byok_trial_used, mark_owners_trial_used,
    organization_owner_had_trial, owner_had_trial, release_byok_trial_checkout,
    release_byok_trial_checkouts, release_byok_trial_checkouts_tx,
    reserve_byok_trial_checkout, reserve_byok_trial_checkout_tx,
};
pub use usage_record::{UsageAttribution, UsageObservation, record_usage};

/// Ledger failures. The business refusals carry the exact
/// TS texts; anything else is a database error.
#[derive(Debug, thiserror::Error)]
pub enum LedgerError {
    #[error("Invalid credit purchase")]
    InvalidPurchase,
    #[error("Invalid credit expiration")]
    InvalidExpiration,
    #[error("Credit purchase belongs to another account")]
    PurchaseBelongsToAnotherAccount,
    #[error("Credit service period changed")]
    ServicePeriodChanged,
    /// A stored `allocations` value another shape than the
    /// schema allows (TS `JsonColumnMismatchError`): the
    /// message names the row, never the value.
    #[error(
        "Stored model_credit_entries.allocations of row {0} does not match its schema"
    )]
    UnreadableAllocations(String),
    #[error("billing ledger arithmetic overflow")]
    Overflow,
    #[error("credit account row missing for {0}")]
    AccountMissing(String),
    #[error("credit lot row missing for {0}")]
    LotMissing(String),
    #[error("This model has no reliable price. Connect your own API key to use it.")]
    Unpriced,
    #[error("Not enough model credits. Add credits in Billing or connect your own API key.")]
    CreditsExhausted,
    #[error("Usage limit reached. Contact support to continue.")]
    CapReached,
    #[error("Usage cap must be between $0 and $10,000")]
    InvalidCap,
    #[error("Invalid model cost")]
    InvalidCost,
    #[error("Model call belongs to another account")]
    CallBelongsToAnotherAccount,
    #[error("Model call attribution changed")]
    AttributionChanged,
    #[error("Model call funding snapshot changed")]
    FundingSnapshotChanged,
    #[error("Usage attribution does not match its credit reservation")]
    UsageAttributionMismatch,
    #[error(transparent)]
    Db(#[from] sqlx::Error),
}

/// The billing-account refusals (BIL-8): the isolation
/// error, the checkout-lease busy error, and database
/// failures. Texts are TS's.
#[derive(Debug, thiserror::Error)]
pub enum AccountError {
    /// TS `IsolationError` ("Resource not found").
    #[error("Resource not found")]
    NotFound,
    /// TS `BillingBusyError` (`CONFLICT`).
    #[error("Billing is busy; try again shortly")]
    Busy,
    #[error("{0}")]
    Message(String),
    #[error(transparent)]
    Db(#[from] sqlx::Error),
}

impl From<LedgerError> for AccountError {
    fn from(error: LedgerError) -> Self {
        match error {
            LedgerError::Db(inner) => AccountError::Db(inner),
            other => AccountError::Message(other.to_string()),
        }
    }
}

impl AccountError {
    /// The TS error code for the named refusals.
    pub fn code(&self) -> Option<&'static str> {
        match self {
            AccountError::NotFound => Some("NOT_FOUND"),
            AccountError::Busy => Some("CONFLICT"),
            _ => None,
        }
    }
}

/// A `timestamp(3)` column read as UTC (the base stores
/// naive timestamps; BIL-2 reads them the same way).
pub(super) fn utc_timestamp(
    row: &sqlx::postgres::PgRow,
    column: &str,
) -> Result<chrono::DateTime<chrono::Utc>, AccountError> {
    let value: chrono::NaiveDateTime = row.try_get(column)?;
    Ok(value.and_utc())
}

pub(super) fn optional_utc_timestamp(
    row: &sqlx::postgres::PgRow,
    column: &str,
) -> Result<Option<chrono::DateTime<chrono::Utc>>, AccountError> {
    let value: Option<chrono::NaiveDateTime> = row.try_get(column)?;
    Ok(value.map(|value| value.and_utc()))
}

/// Bind a UTC instant into a `timestamp(3)` column.
pub(super) fn naive(value: chrono::DateTime<chrono::Utc>) -> chrono::NaiveDateTime {
    value.naive_utc()
}

pub(crate) fn checked_add(a: i64, b: i64) -> Result<i64, LedgerError> {
    a.checked_add(b).ok_or(LedgerError::Overflow)
}

pub(crate) fn checked_sub(a: i64, b: i64) -> Result<i64, LedgerError> {
    a.checked_sub(b).ok_or(LedgerError::Overflow)
}

pub(crate) fn checked_mul(a: i64, b: i64) -> Result<i64, LedgerError> {
    a.checked_mul(b).ok_or(LedgerError::Overflow)
}

pub(crate) fn checked_neg(a: i64) -> Result<i64, LedgerError> {
    a.checked_neg().ok_or(LedgerError::Overflow)
}

/// TS `positive()`: amounts never go below zero.
pub(crate) fn positive(amount: i64) -> i64 {
    amount.max(0)
}

/// Millisecond comparison for expiries (the base stores
/// `timestamp(3)`; TS compares `getTime()`).
pub(crate) fn millis(value: chrono::DateTime<chrono::Utc>) -> i64 {
    value.timestamp_millis()
}

fn is_retryable(error: &LedgerError) -> bool {
    matches!(
        error,
        LedgerError::Db(sqlx::Error::Database(db))
            if matches!(db.code().as_deref(), Some("40001") | Some("40P01"))
    )
}

/// One system transaction, retried up to three times on
/// serialization failures and deadlocks (SQLSTATE 40001 /
/// 40P01) only; business errors roll back and return.
pub(crate) async fn transact<T>(
    pool: &PgPool,
    reason: &'static str,
    isolation: Isolation,
    body: impl AsyncFnMut(&mut PgConnection) -> Result<T, LedgerError> + Send,
) -> Result<T, LedgerError> {
    transact_attempts(pool, reason, isolation, body, 4).await
}

/// The same, with an explicit total attempt budget (U8:
/// three attempts in all, as TS `withTransactionRetry`).
pub(crate) async fn transact_attempts<T>(
    pool: &PgPool,
    reason: &'static str,
    isolation: Isolation,
    mut body: impl AsyncFnMut(&mut PgConnection) -> Result<T, LedgerError> + Send,
    max_attempts: u32,
) -> Result<T, LedgerError> {
    let mut attempt = 0;
    loop {
        attempt += 1;
        match run_once(pool, reason, isolation, &mut body).await {
            Ok(value) => return Ok(value),
            Err(error) => {
                if is_retryable(&error) && attempt < max_attempts {
                    continue;
                }
                return Err(error);
            }
        }
    }
}

async fn run_once<T>(
    pool: &PgPool,
    reason: &'static str,
    isolation: Isolation,
    body: &mut (impl AsyncFnMut(&mut PgConnection) -> Result<T, LedgerError> + Send),
) -> Result<T, LedgerError> {
    let mut tx = system_tx::begin(pool, reason, isolation)
        .await
        .map_err(LedgerError::Db)?;
    let outcome = body(&mut tx).await;
    match outcome {
        Ok(value) => {
            tx.commit().await.map_err(LedgerError::Db)?;
            Ok(value)
        }
        Err(error) => {
            let _ = tx.rollback().await;
            Err(error)
        }
    }
}

/// A fresh row id for ledger entries the TS code let
/// Prisma generate (expiry entries).
pub(crate) fn new_entry_id() -> Result<String, LedgerError> {
    rakazo_auth::generate_session_token().map_err(|_| {
        LedgerError::Db(sqlx::Error::Configuration(
            "could not generate a ledger row id".into(),
        ))
    })
}

