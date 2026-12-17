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

pub mod credit_account;
pub mod credit_cap;
pub mod credit_grant;
pub mod credit_lots;
pub mod credit_purchase;
pub mod media_charge;
pub mod model_charge;
pub mod usage_record;



use sqlx::{PgConnection, PgPool};

use crate::system_tx::{self, Isolation};

pub use credit_account::{
    CreditAccount, FreeByokTier, MonthlyCreditUsage, close_credit_account, credit_account,
    expire_credits, monthly_credit_usage, unexpired_credit_account,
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
pub use media_charge::{charge_media, media_charged_micros};
pub use model_charge::{
    CallAttribution, RECONCILED_ESTIMATE_COST_SOURCE, ReceiptUsage, has_final_model_cost,
    record_model_credit_receipt, reserve_model_credits, settle_model_credits,
    settle_model_credits_tx,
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

