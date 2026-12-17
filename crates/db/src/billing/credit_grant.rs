//! Grants (BIL-2, G1–G6): the one-time model credit of an
//! own-key plan, its first-spend claim, and the onboarding
//! reward. TS roots:
//! `packages/db/src/billing/model-credit-grant.ts` and
//! `onboarding-reward.ts`.

use chrono::{DateTime, NaiveDateTime, Utc};
use sqlx::{PgConnection, PgPool};

use crate::system_tx::{self, Isolation};

use super::credit_account::credit_account;
use super::credit_lots::{prepare_credit_lots, sync_lot_balance};
use super::{LedgerError, checked_mul, transact};

const MODEL_CREDIT_GRANT_MICROS: i64 = 2_000_000;
const MICROS_PER_CENT: i64 = 10_000;
const MAX_SAFE_INTEGER: i64 = 9_007_199_254_740_991;

/// The grant's entry, lot and journal source share one id,
/// so one organization holds one grant.
pub fn model_credit_grant_id(organization_id: &str) -> String {
    format!("grant:{organization_id}")
}

/// One-time ledger source per user and onboarding step,
/// prefixed `grant:` so the audit trigger classifies it
/// as a grant (G6).
pub fn onboarding_reward_source(user_id: &str, step_id: &str) -> String {
    format!("grant:onboarding:{user_id}:{step_id}")
}

/// TS `hasBillingAccess`: trialing or active.
fn has_billing_access(status: Option<&str>) -> bool {
    matches!(status, Some("trialing" | "active"))
}

/// TS `isOwnerRole`: a comma list containing `owner`.
fn is_owner_role(role: &str) -> bool {
    role.split(',')
        .any(|part| part.trim() == "owner")
}

/// G1: give an own-key plan's owner their one-time model
/// credit. Lock order: account, then billing account.
pub async fn grant_model_credit(
    pool: &PgPool,
    organization_id: &str,
    owner_user_id: &str,
    now: DateTime<Utc>,
) -> Result<ModelCreditGrant, LedgerError> {
    let id = model_credit_grant_id(organization_id);
    credit_account(pool, organization_id).await?;
    let org = organization_id.to_owned();
    let owner = owner_user_id.to_owned();
    transact(
        pool,
        "grant the own-key model credit",
        Isolation::ReadCommitted,
        async move |conn| {
            grant_model_credit_in_tx(conn, &org, &owner, &id, now).await
        },
    )
    .await
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ModelCreditGrant {
    Granted,
    AlreadyGranted,
    Ineligible,
}

impl ModelCreditGrant {
    pub fn as_str(self) -> &'static str {
        match self {
            ModelCreditGrant::Granted => "granted",
            ModelCreditGrant::AlreadyGranted => "already-granted",
            ModelCreditGrant::Ineligible => "ineligible",
        }
    }
}

async fn grant_model_credit_in_tx(
    conn: &mut PgConnection,
    organization_id: &str,
    owner_user_id: &str,
    id: &str,
    now: DateTime<Utc>,
) -> Result<ModelCreditGrant, LedgerError> {
    let account: Option<(Option<String>,)> = sqlx::query_as(
        r#"SELECT mode FROM model_credit_accounts WHERE "organizationId" = $1 FOR UPDATE"#,
    )
    .bind(organization_id)
    .fetch_optional(&mut *conn)
    .await?;
    let Some((mode,)) = account else {
        return Ok(ModelCreditGrant::Ineligible);
    };
    let granted_entry: Option<String> = sqlx::query_scalar(
        "SELECT id FROM model_credit_entries WHERE source = $1",
    )
    .bind(id)
    .fetch_optional(&mut *conn)
    .await?;
    if granted_entry.is_some() {
        // Only the owner it was given to: one who took the
        // organization over later got nothing (G2).
        let took: Option<String> = sqlx::query_scalar(
            r#"SELECT id FROM "user" WHERE id = $1 AND "modelCreditGrantedAt" IS NOT NULL"#,
        )
        .bind(owner_user_id)
        .fetch_optional(&mut *conn)
        .await?;
        return Ok(if took.is_some() {
            ModelCreditGrant::AlreadyGranted
        } else {
            ModelCreditGrant::Ineligible
        });
    }
    let billing: Option<(Option<String>, Option<i32>, bool)> = sqlx::query_as(
        r#"SELECT status, "creditAmountCents", "cancelAtPeriodEnd"
           FROM billing_accounts WHERE "organizationId" = $1 FOR UPDATE"#,
    )
    .bind(organization_id)
    .fetch_optional(&mut *conn)
    .await?;
    let eligible = match &billing {
        Some((status, credit_amount, cancelling)) => {
            has_billing_access(status.as_deref())
                && !cancelling
                && credit_amount.unwrap_or(0) == 0
                && mode.as_deref() == Some("byok")
        }
        None => false,
    };
    if !eligible {
        return Ok(ModelCreditGrant::Ineligible);
    }
    let owner: Option<Option<NaiveDateTime>> = sqlx::query_scalar(
        r#"SELECT "modelCreditGrantedAt" FROM "user" WHERE id = $1"#,
    )
    .bind(owner_user_id)
    .fetch_optional(&mut *conn)
    .await?;
    let Some(granted_at) = owner else {
        return Ok(ModelCreditGrant::Ineligible);
    };
    if granted_at.is_some() {
        return Ok(ModelCreditGrant::Ineligible);
    }
    let roles: Vec<String> = sqlx::query_scalar(
        r#"SELECT role FROM member WHERE "userId" = $1 AND "organizationId" = $2"#,
    )
    .bind(owner_user_id)
    .bind(organization_id)
    .fetch_all(&mut *conn)
    .await?;
    if !roles.iter().any(|role| is_owner_role(role)) {
        return Ok(ModelCreditGrant::Ineligible);
    }
    let claimed = sqlx::query(
        r#"UPDATE "user" SET "modelCreditGrantedAt" = $2
           WHERE id = $1 AND "modelCreditGrantedAt" IS NULL"#,
    )
    .bind(owner_user_id)
    .bind(now.naive_utc())
    .execute(&mut *conn)
    .await?;
    if claimed.rows_affected() != 1 {
        return Ok(ModelCreditGrant::Ineligible);
    }
    let withheld = prepare_credit_lots(conn, organization_id, now).await?;
    sqlx::query(
        r#"INSERT INTO model_credit_entries (id, source, "organizationId", "amountMicros")
           VALUES ($1, $1, $2, $3)"#,
    )
    .bind(id)
    .bind(organization_id)
    .bind(MODEL_CREDIT_GRANT_MICROS)
    .execute(&mut *conn)
    .await?;
    sqlx::query(
        r#"UPDATE model_credit_accounts
           SET "balanceMicros" = "balanceMicros" + $2, "updatedAt" = CURRENT_TIMESTAMP
           WHERE "organizationId" = $1"#,
    )
    .bind(organization_id)
    .bind(MODEL_CREDIT_GRANT_MICROS)
    .execute(&mut *conn)
    .await?;
    sqlx::query(
        r#"INSERT INTO model_credit_lots
             (id, "organizationId", "amountMicros", "availableMicros")
           VALUES ($1, $2, $3, $3)"#,
    )
    .bind(id)
    .bind(organization_id)
    .bind(MODEL_CREDIT_GRANT_MICROS)
    .execute(&mut *conn)
    .await?;
    sync_lot_balance(conn, organization_id, withheld, None).await?;
    Ok(ModelCreditGrant::Granted)
}

/// G5: whether an own-key organization still holds some
/// of its grant.
pub async fn holds_unspent_credit_grant(
    pool: &PgPool,
    organization_id: &str,
) -> Result<bool, LedgerError> {
    let found: Option<i64> = sqlx::query_scalar(
        r#"SELECT 1::bigint FROM model_credit_lots l
           JOIN model_credit_accounts a ON a."organizationId" = l."organizationId"
           WHERE l.id = $1 AND l."availableMicros" > 0 AND a.mode = 'byok'"#,
    )
    .bind(model_credit_grant_id(organization_id))
    .fetch_optional(pool)
    .await?;
    Ok(found.is_some())
}

/// G5: record the grant's first spend. True for exactly
/// one caller, once a call has drawn on the grant lot.
pub async fn claim_first_grant_spend(
    pool: &PgPool,
    organization_id: &str,
) -> Result<bool, LedgerError> {
    let claimed = sqlx::query(
        r#"UPDATE model_credit_accounts SET "grantSpentAt" = CURRENT_TIMESTAMP
           WHERE "organizationId" = $1 AND "grantSpentAt" IS NULL
             AND EXISTS (
               SELECT 1 FROM model_credit_lots
               WHERE id = $2 AND "usedMicros" > 0
             )"#,
    )
    .bind(organization_id)
    .bind(model_credit_grant_id(organization_id))
    .execute(pool)
    .await?;
    Ok(claimed.rows_affected() == 1)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OnboardingRewardGrant {
    Granted,
    AlreadyGranted,
    Ineligible,
}

impl OnboardingRewardGrant {
    pub fn as_str(self) -> &'static str {
        match self {
            OnboardingRewardGrant::Granted => "granted",
            OnboardingRewardGrant::AlreadyGranted => "already-granted",
            OnboardingRewardGrant::Ineligible => "ineligible",
        }
    }
}

/// G6: a one-time onboarding reward, idempotent on
/// `(userId, stepId)` across all organizations.
pub async fn grant_onboarding_reward(
    pool: &PgPool,
    organization_id: &str,
    user_id: &str,
    step_id: &str,
    reward_cents: i64,
    now: DateTime<Utc>,
) -> Result<OnboardingRewardGrant, LedgerError> {
    if reward_cents <= 0 || reward_cents > MAX_SAFE_INTEGER {
        return Ok(OnboardingRewardGrant::Ineligible);
    }
    let id = onboarding_reward_source(user_id, step_id);
    credit_account(pool, organization_id).await?;
    let amount = checked_mul(reward_cents, MICROS_PER_CENT)?;
    // Hand-rolled retry loop: a unique-violation race must
    // roll the whole transaction back before answering
    // `already-granted`, like TS's catch around `$transaction`.
    let mut attempt = 0;
    loop {
        attempt += 1;
        match onboarding_once(pool, organization_id, user_id, &id, amount, now).await {
            Ok(outcome) => return Ok(outcome),
            Err(OnboardingFailure::Conflict) => {
                return Ok(OnboardingRewardGrant::AlreadyGranted);
            }
            Err(OnboardingFailure::Ledger(error)) => {
                if matches!(
                    &error,
                    LedgerError::Db(sqlx::Error::Database(db))
                        if matches!(db.code().as_deref(), Some("40001") | Some("40P01"))
                ) && attempt <= 3
                {
                    continue;
                }
                return Err(error);
            }
        }
    }
}

enum OnboardingFailure {
    Conflict,
    Ledger(LedgerError),
}

async fn onboarding_once(
    pool: &PgPool,
    organization_id: &str,
    user_id: &str,
    id: &str,
    amount: i64,
    now: DateTime<Utc>,
) -> Result<OnboardingRewardGrant, OnboardingFailure> {
    let ledger = |error: LedgerError| OnboardingFailure::Ledger(error);
    let mut tx = system_tx::begin(pool, "grant an onboarding reward", Isolation::ReadCommitted)
        .await
        .map_err(|error| ledger(LedgerError::Db(error)))?;
    let outcome = onboarding_in_tx(&mut tx, organization_id, user_id, id, amount, now).await;
    match outcome {
        Ok(OnboardingRewardGrant::Granted) => {
            tx.commit()
                .await
                .map_err(|error| ledger(LedgerError::Db(error)))?;
            Ok(OnboardingRewardGrant::Granted)
        }
        Ok(other) => {
            tx.commit()
                .await
                .map_err(|error| ledger(LedgerError::Db(error)))?;
            Ok(other)
        }
        Err(OnboardingFailure::Conflict) => {
            let _ = tx.rollback().await;
            Err(OnboardingFailure::Conflict)
        }
        Err(failure) => {
            let _ = tx.rollback().await;
            Err(failure)
        }
    }
}

async fn onboarding_in_tx(
    conn: &mut PgConnection,
    organization_id: &str,
    user_id: &str,
    id: &str,
    amount: i64,
    now: DateTime<Utc>,
) -> Result<OnboardingRewardGrant, OnboardingFailure> {
    let ledger = |error: LedgerError| OnboardingFailure::Ledger(error);
    sqlx::query(
        r#"SELECT "organizationId" FROM model_credit_accounts
           WHERE "organizationId" = $1 FOR UPDATE"#,
    )
    .bind(organization_id)
    .execute(&mut *conn)
    .await
    .map_err(|error| ledger(LedgerError::Db(error)))?;
    let exists: Option<String> = sqlx::query_scalar(
        "SELECT id FROM model_credit_entries WHERE source = $1",
    )
    .bind(id)
    .fetch_optional(&mut *conn)
    .await
    .map_err(|error| ledger(LedgerError::Db(error)))?;
    if exists.is_some() {
        return Ok(OnboardingRewardGrant::AlreadyGranted);
    }
    let billing: Option<(Option<String>, bool)> = sqlx::query_as(
        r#"SELECT status, "cancelAtPeriodEnd" FROM billing_accounts
           WHERE "organizationId" = $1 FOR UPDATE"#,
    )
    .bind(organization_id)
    .fetch_optional(&mut *conn)
    .await
    .map_err(|error| ledger(LedgerError::Db(error)))?;
    let eligible = match &billing {
        Some((status, cancelling)) => has_billing_access(status.as_deref()) && !cancelling,
        None => false,
    };
    if !eligible {
        return Ok(OnboardingRewardGrant::Ineligible);
    }
    let withheld = prepare_credit_lots(conn, organization_id, now)
        .await
        .map_err(ledger)?;
    let inserted = sqlx::query(
        r#"INSERT INTO model_credit_entries
             (id, source, "organizationId", "userId", "amountMicros")
           VALUES ($1, $1, $2, $3, $4)
           ON CONFLICT (source) DO NOTHING"#,
    )
    .bind(id)
    .bind(organization_id)
    .bind(user_id)
    .bind(amount)
    .execute(&mut *conn)
    .await
    .map_err(|error| ledger(LedgerError::Db(error)))?;
    if inserted.rows_affected() == 0 {
        // Another organization claimed this user+step
        // between the check and the insert.
        return Err(OnboardingFailure::Conflict);
    }
    sqlx::query(
        r#"UPDATE model_credit_accounts
           SET "balanceMicros" = "balanceMicros" + $2, "updatedAt" = CURRENT_TIMESTAMP
           WHERE "organizationId" = $1"#,
    )
    .bind(organization_id)
    .bind(amount)
    .execute(&mut *conn)
    .await
    .map_err(|error| ledger(LedgerError::Db(error)))?;
    sqlx::query(
        r#"INSERT INTO model_credit_lots
             (id, "organizationId", "amountMicros", "availableMicros")
           VALUES ($1, $2, $3, $3)"#,
    )
    .bind(id)
    .bind(organization_id)
    .bind(amount)
    .execute(&mut *conn)
    .await
    .map_err(|error| ledger(LedgerError::Db(error)))?;
    sync_lot_balance(conn, organization_id, withheld, None)
        .await
        .map_err(ledger)?;
    Ok(OnboardingRewardGrant::Granted)
}
