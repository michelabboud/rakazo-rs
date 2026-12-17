//! The one free trial per person (BIL-8, T1–T7): trial
//! use marks, the own-key trial checkout hold, and free
//! own-key periods. TS source:
//! `packages/db/src/billing/billing.ts`.

use chrono::{DateTime, Duration, Utc};
use sqlx::{AssertSqlSafe, PgConnection, PgPool, Row};

use rakazo_contracts::billing::ByokTier;

use super::owners::is_owner_role;
use super::{AccountError, naive, optional_utc_timestamp};

/// Which trial a question is about (TS `"byok" | "managed"`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TrialPlan {
    Byok,
    Managed,
}

/// How long an open checkout session holds the owner's
/// trial; sessions live about a day.
const TRIAL_CHECKOUT_HOLD: Duration = Duration::hours(24);

/// TS `FREE_MONTH_DAYS`: the free own-key month a
/// referral reward or trial grant extends by.
pub const FREE_MONTH_DAYS: i64 = 30;

/// A hold one checkout attempt took on the owners' one
/// own-key trial, identifying that attempt.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ByokTrialCheckoutHold {
    pub expires_at: DateTime<Utc>,
}

/// The base stores `timestamp(3)`; round before writing
/// or the stored expiry never compares equal (TS compares
/// millisecond `getTime()`).
fn round_millis(value: DateTime<Utc>) -> DateTime<Utc> {
    DateTime::from_timestamp_millis(value.timestamp_millis()).unwrap_or(value)
}

async fn mark_trial_used(
    pool: &PgPool,
    column: &str,
    organization_id: Option<&str>,
    customer_id: Option<&str>,
) -> Result<(), AccountError> {
    let mut conn = pool.acquire().await?;
    mark_trial_used_conn(&mut conn, column, organization_id, customer_id).await
}

async fn mark_trial_used_conn(
    conn: &mut PgConnection,
    column: &str,
    organization_id: Option<&str>,
    customer_id: Option<&str>,
) -> Result<(), AccountError> {
    let sql = match (organization_id, customer_id) {
        (Some(_), None) => format!(
            r#"UPDATE "user"
                SET "{column}" = clock_timestamp(), "updatedAt" = clock_timestamp()
              WHERE "{column}" IS NULL
                AND id IN (SELECT "userId" FROM "member"
                            WHERE "organizationId" = $1 AND role LIKE '%owner%')"#
        ),
        (None, Some(_)) => format!(
            r#"UPDATE "user"
                SET "{column}" = clock_timestamp(), "updatedAt" = clock_timestamp()
              WHERE "{column}" IS NULL
                AND id IN (SELECT m."userId" FROM "member" m
                             JOIN billing_accounts b
                               ON b."organizationId" = m."organizationId"
                            WHERE b."customerId" = $1 AND m.role LIKE '%owner%')"#
        ),
        _ => unreachable!("exactly one scope is given"),
    };
    let bind_value = organization_id.or(customer_id).unwrap_or_default();
    sqlx::query(AssertSqlSafe(sql)).bind(bind_value).execute(&mut *conn).await?;
    Ok(())
}

/// T5: mark the owners' managed-plan trial used,
/// surviving the organization.
pub async fn mark_owners_trial_used(
    pool: &PgPool,
    organization_id: &str,
) -> Result<(), AccountError> {
    mark_trial_used(pool, "billingTrialUsedAt", Some(organization_id), None).await
}

/// T5 (Y3): the same, for the organization behind a
/// billing customer.
pub(super) async fn mark_owners_trial_used_for_customer(
    pool: &PgPool,
    customer_id: &str,
) -> Result<(), AccountError> {
    mark_trial_used(pool, "billingTrialUsedAt", None, Some(customer_id)).await
}

/// T5: mark the owners' own-key trial used.
pub async fn mark_owners_byok_trial_used(
    pool: &PgPool,
    organization_id: &str,
) -> Result<(), AccountError> {
    mark_trial_used(pool, "byokTrialUsedAt", Some(organization_id), None).await
}

/// T6: extend the free own-key period in one statement,
/// so concurrent grants add up. With a tier, the tier's
/// grant grows from the later of its end and now, and
/// `byokFreeUntil` rises to that end when later; without
/// one, the free period grows from the later of its
/// value and now. Either way the owners' own-key trial
/// is used up.
pub async fn extend_byok_free_period(
    pool: &PgPool,
    organization_id: &str,
    days: i64,
    tier: Option<ByokTier>,
) -> Result<(), AccountError> {
    let mut conn = pool.acquire().await?;
    extend_byok_free_period_tx(&mut conn, organization_id, days, tier).await
}

/// The T6 body on one connection, for callers already
/// inside a transaction (F6 hands it its own).
pub(super) async fn extend_byok_free_period_tx(
    conn: &mut PgConnection,
    organization_id: &str,
    days: i64,
    tier: Option<ByokTier>,
) -> Result<(), AccountError> {
    match tier {
        Some(tier) => {
            sqlx::query(
                r#"WITH grant_expiry AS (
                     INSERT INTO free_byok_tiers ("organizationId", tier, "expiresAt")
                     VALUES ($1, $2, now() + make_interval(days => $3::int))
                     ON CONFLICT ("organizationId", tier) DO UPDATE
                       SET "expiresAt" = GREATEST(free_byok_tiers."expiresAt", now())
                                         + make_interval(days => $3::int)
                     RETURNING "expiresAt")
                   UPDATE model_credit_accounts
                      SET "byokFreeUntil" = GREATEST("byokFreeUntil", grant_expiry."expiresAt")
                     FROM grant_expiry
                    WHERE "organizationId" = $1"#,
            )
            .bind(organization_id)
            .bind(tier_text(tier))
            .bind(days)
            .execute(&mut *conn)
            .await?;
        }
        None => {
            sqlx::query(
                r#"UPDATE model_credit_accounts
                      SET "byokFreeUntil" = GREATEST(COALESCE("byokFreeUntil", now()), now())
                                          + make_interval(days => $2::int)
                    WHERE "organizationId" = $1"#,
            )
            .bind(organization_id)
            .bind(days)
            .execute(&mut *conn)
            .await?;
        }
    }
    mark_trial_used_conn(conn, "byokTrialUsedAt", Some(organization_id), None).await
}

fn tier_text(tier: ByokTier) -> &'static str {
    match tier {
        ByokTier::Standard => "standard",
        ByokTier::Pro => "pro",
        ByokTier::Max => "max",
        ByokTier::Ultra => "ultra",
    }
}

/// T1: whether this person has used their one trial —
/// a user-level mark, a still-open own-key checkout hold
/// of another organization, or an organization they own
/// that subscribed (or, for own-key, had free days).
pub async fn owner_had_trial(
    pool: &PgPool,
    user_id: &str,
    plan: TrialPlan,
    for_organization_id: Option<&str>,
) -> Result<bool, AccountError> {
    let user = sqlx::query(
        r#"SELECT "billingTrialUsedAt", "byokTrialUsedAt",
                  "byokTrialCheckoutOrganizationId", "byokTrialCheckoutExpiresAt"
             FROM "user" WHERE id = $1"#,
    )
    .bind(user_id)
    .fetch_optional(pool)
    .await?;
    if let Some(user) = &user {
        if optional_utc_timestamp(user, "billingTrialUsedAt")?.is_some() {
            return Ok(true);
        }
        if plan == TrialPlan::Byok {
            if optional_utc_timestamp(user, "byokTrialUsedAt")?.is_some() {
                return Ok(true);
            }
            let hold_expires = optional_utc_timestamp(user, "byokTrialCheckoutExpiresAt")?;
            let hold_org: Option<String> =
                user.try_get("byokTrialCheckoutOrganizationId")?;
            if hold_expires.is_some_and(|end| end > Utc::now())
                && hold_org.as_deref() != for_organization_id
            {
                return Ok(true);
            }
        }
    }
    let org_condition = match plan {
        TrialPlan::Byok => {
            r#"EXISTS (SELECT 1 FROM billing_accounts b
                        WHERE b."organizationId" = m."organizationId"
                          AND b."subscribedAt" IS NOT NULL)
               OR EXISTS (SELECT 1 FROM model_credit_accounts c
                        WHERE c."organizationId" = m."organizationId"
                          AND c."byokFreeUntil" IS NOT NULL)"#
        }
        TrialPlan::Managed => {
            r#"EXISTS (SELECT 1 FROM billing_accounts b
                        WHERE b."organizationId" = m."organizationId"
                          AND b."subscribedAt" IS NOT NULL)"#
        }
    };
    let sql = format!(
        r#"SELECT m.role FROM "member" m
            WHERE m."userId" = $1 AND m.role LIKE '%owner%'
              AND ({org_condition})"#
    );
    let rows = sqlx::query(AssertSqlSafe(sql)).bind(user_id).fetch_all(pool).await?;
    for row in rows {
        let role: String = row.try_get("role")?;
        if is_owner_role(&role) {
            return Ok(true);
        }
    }
    Ok(false)
}

/// T2: whether any of the organization's owners has used
/// their one trial, whichever member is asking.
pub async fn organization_owner_had_trial(
    pool: &PgPool,
    organization_id: &str,
    plan: TrialPlan,
) -> Result<bool, AccountError> {
    let rows = sqlx::query(
        r#"SELECT "userId", role FROM "member"
            WHERE "organizationId" = $1 AND role LIKE '%owner%'"#,
    )
    .bind(organization_id)
    .fetch_all(pool)
    .await?;
    for row in rows {
        let role: String = row.try_get("role")?;
        if !is_owner_role(&role) {
            continue;
        }
        let user_id: String = row.try_get("userId")?;
        if owner_had_trial(pool, &user_id, plan, Some(organization_id)).await? {
            return Ok(true);
        }
    }
    Ok(false)
}

async fn owner_ids_tx(
    conn: &mut PgConnection,
    organization_id: &str,
) -> Result<Vec<String>, AccountError> {
    let rows = sqlx::query(
        r#"SELECT "userId", role FROM "member"
            WHERE "organizationId" = $1 AND role LIKE '%owner%'"#,
    )
    .bind(organization_id)
    .fetch_all(&mut *conn)
    .await?;
    let mut ids = Vec::new();
    for row in rows {
        let role: String = row.try_get("role")?;
        if is_owner_role(&role) {
            ids.push(row.try_get("userId")?);
        }
    }
    Ok(ids)
}

/// T3: take the owners' own-key trial for this
/// organization's checkout session, all owners at once.
/// Owners that do not qualify keep any partial hold
/// (it expires or `release_byok_trial_checkouts` clears
/// it); the result is then "not reserved", as TS leaves
/// it. No owner is also not reserved.
pub async fn reserve_byok_trial_checkout(
    pool: &PgPool,
    organization_id: &str,
) -> Result<Option<ByokTrialCheckoutHold>, AccountError> {
    let mut conn = pool.acquire().await?;
    reserve_byok_trial_checkout_tx(&mut conn, organization_id).await
}

/// T3 inside the checkout lease's transaction (K2).
pub async fn reserve_byok_trial_checkout_tx(
    conn: &mut PgConnection,
    organization_id: &str,
) -> Result<Option<ByokTrialCheckoutHold>, AccountError> {
    let owners = owner_ids_tx(conn, organization_id).await?;
    if owners.is_empty() {
        return Ok(None);
    }
    let expires_at = round_millis(Utc::now() + TRIAL_CHECKOUT_HOLD);
    let updated = sqlx::query(
        r#"UPDATE "user"
              SET "byokTrialCheckoutOrganizationId" = $2,
                  "byokTrialCheckoutExpiresAt" = $3,
                  "updatedAt" = clock_timestamp()
            WHERE id = ANY($1)
              AND "billingTrialUsedAt" IS NULL
              AND "byokTrialUsedAt" IS NULL
              AND ("byokTrialCheckoutOrganizationId" IS NULL
                   OR "byokTrialCheckoutOrganizationId" = $2
                   OR "byokTrialCheckoutExpiresAt" <= clock_timestamp())"#,
    )
    .bind(&owners)
    .bind(organization_id)
    .bind(naive(expires_at))
    .execute(&mut *conn)
    .await?;
    if updated.rows_affected() as usize == owners.len() {
        Ok(Some(ByokTrialCheckoutHold { expires_at }))
    } else {
        Ok(None)
    }
}

/// T4: give back a hold once the provider refused the
/// session. A newer attempt's hold has another expiry
/// and stays.
pub async fn release_byok_trial_checkout(
    pool: &PgPool,
    organization_id: &str,
    hold: ByokTrialCheckoutHold,
) -> Result<(), AccountError> {
    sqlx::query(
        r#"UPDATE "user"
              SET "byokTrialCheckoutOrganizationId" = NULL,
                  "byokTrialCheckoutExpiresAt" = NULL,
                  "updatedAt" = clock_timestamp()
            WHERE "byokTrialCheckoutOrganizationId" = $1
              AND "byokTrialCheckoutExpiresAt" = $2"#,
    )
    .bind(organization_id)
    .bind(naive(hold.expires_at))
    .execute(pool)
    .await?;
    Ok(())
}

/// T4: move the hold to now + 24 h — the moment the
/// session was created, which is when it starts
/// expiring — only for this attempt's hold.
pub async fn extend_byok_trial_checkout(
    pool: &PgPool,
    organization_id: &str,
    hold: ByokTrialCheckoutHold,
) -> Result<(), AccountError> {
    let expires_at = round_millis(Utc::now() + TRIAL_CHECKOUT_HOLD);
    sqlx::query(
        r#"UPDATE "user"
              SET "byokTrialCheckoutExpiresAt" = $3,
                  "updatedAt" = clock_timestamp()
            WHERE "byokTrialCheckoutOrganizationId" = $1
              AND "byokTrialCheckoutExpiresAt" = $2"#,
    )
    .bind(organization_id)
    .bind(naive(hold.expires_at))
    .bind(naive(expires_at))
    .execute(pool)
    .await?;
    Ok(())
}

/// T4: release every hold the organization's open
/// checkout sessions had on their owners' trial.
pub async fn release_byok_trial_checkouts(
    pool: &PgPool,
    organization_id: &str,
) -> Result<(), AccountError> {
    let mut conn = pool.acquire().await?;
    release_byok_trial_checkouts_tx(&mut conn, organization_id).await
}

/// T4 inside the checkout lease's transaction (K2/X2).
pub async fn release_byok_trial_checkouts_tx(
    conn: &mut PgConnection,
    organization_id: &str,
) -> Result<(), AccountError> {
    sqlx::query(
        r#"UPDATE "user"
              SET "byokTrialCheckoutOrganizationId" = NULL,
                  "byokTrialCheckoutExpiresAt" = NULL,
                  "updatedAt" = clock_timestamp()
            WHERE "byokTrialCheckoutOrganizationId" = $1"#,
    )
    .bind(organization_id)
    .execute(&mut *conn)
    .await?;
    Ok(())
}

/// T7: before an organization's billing rows are
/// deleted, mark the owners when the organization
/// subscribed or had free own-key days.
pub async fn keep_organization_trial_use(
    pool: &PgPool,
    organization_id: &str,
) -> Result<(), AccountError> {
    sqlx::query(
        r#"UPDATE "user"
              SET "billingTrialUsedAt" = clock_timestamp(),
                  "updatedAt" = clock_timestamp()
            WHERE "billingTrialUsedAt" IS NULL
              AND id IN (SELECT "userId" FROM "member"
                          WHERE "organizationId" = $1 AND role LIKE '%owner%')
              AND EXISTS (SELECT 1 FROM billing_accounts
                           WHERE "organizationId" = $1
                             AND "subscribedAt" IS NOT NULL)"#,
    )
    .bind(organization_id)
    .execute(pool)
    .await?;
    sqlx::query(
        r#"UPDATE "user"
              SET "byokTrialUsedAt" = clock_timestamp(),
                  "updatedAt" = clock_timestamp()
            WHERE "byokTrialUsedAt" IS NULL
              AND id IN (SELECT "userId" FROM "member"
                          WHERE "organizationId" = $1 AND role LIKE '%owner%')
              AND EXISTS (SELECT 1 FROM model_credit_accounts
                           WHERE "organizationId" = $1
                             AND "byokFreeUntil" IS NOT NULL)"#,
    )
    .bind(organization_id)
    .execute(pool)
    .await?;
    Ok(())
}
