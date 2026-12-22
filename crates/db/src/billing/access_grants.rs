//! Access grants (BIL-12, G1–G5 storage half): credits
//! or free own-key months made out to an email, applied
//! once to the account that signs up with it. TS
//! source: `apps/api/src/auth/access-grants.ts`.

use chrono::{DateTime, Utc};
use sqlx::{PgConnection, PgPool, Row};

use super::credit_purchase::{CreditPurchase, reconcile_credit_purchase};
use super::trials::extend_byok_free_period_tx;
use super::{AccountError, FREE_MONTH_DAYS, optional_utc_timestamp, utc_timestamp};

/// One stored access-grant row, with the creator's
/// email for the admin DTO.
#[derive(Clone, Debug, PartialEq)]
pub struct AccessGrant {
    pub id: String,
    pub email: String,
    pub code: Option<String>,
    pub credit_cents: i64,
    pub free_months: i64,
    pub organization_id: Option<String>,
    pub applied_at: Option<DateTime<Utc>>,
    pub revoked_at: Option<DateTime<Utc>>,
    pub created_by_email: Option<String>,
    pub byok_tier: Option<String>,
    pub created_at: DateTime<Utc>,
}

const GRANT_COLUMNS: &str = r#"g.id, g.email, g.code, g."creditCents", g."freeMonths",
    g."organizationId", g."appliedAt", g."revokedAt", g."byokTier", g."createdAt",
    creator.email AS "createdByEmail""#;

fn grant_from_row(row: &sqlx::postgres::PgRow) -> Result<AccessGrant, AccountError> {
    Ok(AccessGrant {
        id: row.try_get("id")?,
        email: row.try_get("email")?,
        code: row.try_get("code")?,
        credit_cents: i64::from(row.try_get::<i32, _>("creditCents")?),
        free_months: i64::from(row.try_get::<i32, _>("freeMonths")?),
        organization_id: row.try_get("organizationId")?,
        applied_at: optional_utc_timestamp(row, "appliedAt")?,
        revoked_at: optional_utc_timestamp(row, "revokedAt")?,
        created_by_email: row.try_get("createdByEmail")?,
        byok_tier: row.try_get("byokTier")?,
        created_at: utc_timestamp(row, "createdAt")?,
    })
}

async fn grant_by_id(pool: &PgPool, id: &str) -> Result<Option<AccessGrant>, AccountError> {
    let sql = format!(
        r#"SELECT {GRANT_COLUMNS} FROM access_grants g
             LEFT JOIN "user" creator ON creator.id = g."createdById"
            WHERE g.id = $1"#
    );
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(id)
        .fetch_optional(pool)
        .await?;
    row.as_ref().map(grant_from_row).transpose()
}

/// G1: the stored grants for an email (pending first,
/// then oldest), code rows included.
pub async fn access_grants_for_email(
    pool: &PgPool,
    email: &str,
) -> Result<Vec<AccessGrant>, AccountError> {
    let sql = format!(
        r#"SELECT {GRANT_COLUMNS} FROM access_grants g
             LEFT JOIN "user" creator ON creator.id = g."createdById"
            WHERE g.email = $1
            ORDER BY g."appliedAt" ASC NULLS FIRST, g."createdAt" ASC, g.id ASC"#
    );
    let rows = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(email)
        .fetch_all(pool)
        .await?;
    let mut grants = Vec::new();
    for row in rows {
        grants.push(grant_from_row(&row)?);
    }
    Ok(grants)
}

/// G2: create a grant for an email.
pub async fn create_access_grant(
    pool: &PgPool,
    email: &str,
    credit_cents: i64,
    free_months: i64,
    byok_tier: Option<&str>,
    created_by: Option<&str>,
) -> Result<AccessGrant, AccountError> {
    let inserted = sqlx::query(
        r#"INSERT INTO access_grants
             (id, email, "creditCents", "freeMonths", "createdById", "byokTier")
           VALUES ('grant_' || gen_random_uuid(), $1, $2, $3, $4, $5)
           RETURNING id"#,
    )
    .bind(email)
    .bind(credit_cents)
    .bind(free_months)
    .bind(created_by)
    .bind(byok_tier)
    .fetch_one(pool)
    .await?;
    let id: String = inserted.try_get("id")?;
    grant_by_id(pool, &id)
        .await?
        .ok_or(AccountError::NotFound)
}

/// G3: the admin list — grants an admin wrote (code
/// redemptions excluded), newest first, at most 200.
pub async fn list_access_grants(pool: &PgPool) -> Result<Vec<AccessGrant>, AccountError> {
    let sql = format!(
        r#"SELECT {GRANT_COLUMNS} FROM access_grants g
             LEFT JOIN "user" creator ON creator.id = g."createdById"
            WHERE g.code IS NULL
            ORDER BY g."createdAt" DESC, g.id DESC
            LIMIT 200"#
    );
    let rows = sqlx::query(sqlx::AssertSqlSafe(sql)).fetch_all(pool).await?;
    let mut grants = Vec::new();
    for row in rows {
        grants.push(grant_from_row(&row)?);
    }
    Ok(grants)
}

/// G3: revoke a grant nobody has received (soft:
/// `revokedAt` is stamped). An unknown id is NOT_FOUND;
/// a received one is "Already applied"; revoking again
/// returns the revoked row.
pub async fn revoke_access_grant(pool: &PgPool, id: &str) -> Result<AccessGrant, AccountError> {
    let revoked = sqlx::query(
        r#"UPDATE access_grants SET "revokedAt" = clock_timestamp()
            WHERE id = $1 AND "organizationId" IS NULL AND "revokedAt" IS NULL"#,
    )
    .bind(id)
    .execute(pool)
    .await?;
    let grant = grant_by_id(pool, id).await?;
    let Some(grant) = grant else {
        return Err(AccountError::Message("Grant not found".to_owned()));
    };
    if revoked.rows_affected() == 0 && grant.revoked_at.is_none() {
        return Err(AccountError::Message("Already applied".to_owned()));
    }
    Ok(grant)
}

/// G4: how many times a code is redeemed (every row
/// carrying it; the used-up count).
pub async fn credit_code_claims(pool: &PgPool, code: &str) -> Result<i64, AccountError> {
    let claims: i64 = sqlx::query_scalar(
        r#"SELECT COUNT(*) FROM access_grants WHERE code = $1"#,
    )
    .bind(code)
    .fetch_one(pool)
    .await?;
    Ok(claims)
}

/// G4: the redemption row for an email and code, when
/// one was saved.
pub async fn credit_code_row(
    pool: &PgPool,
    email: &str,
    code: &str,
) -> Result<Option<AccessGrant>, AccountError> {
    let mut conn = pool.acquire().await?;
    credit_code_row_tx(&mut conn, email, code).await
}

/// The G4 read on one connection (the redemption
/// transaction holds the advisory lock on it).
pub async fn credit_code_row_tx(
    conn: &mut PgConnection,
    email: &str,
    code: &str,
) -> Result<Option<AccessGrant>, AccountError> {
    let row = sqlx::query(
        r#"SELECT id, email, code, "creditCents", "freeMonths",
                  "organizationId", "appliedAt", "revokedAt", "byokTier",
                  "createdAt", NULL::text AS "createdByEmail"
             FROM access_grants
            WHERE email = $1 AND code = $2"#,
    )
    .bind(email)
    .bind(code)
    .fetch_optional(&mut *conn)
    .await?;
    row.as_ref().map(grant_from_row).transpose()
}

/// G4 claims count on one connection.
pub async fn credit_code_claims_tx(
    conn: &mut PgConnection,
    code: &str,
) -> Result<i64, AccountError> {
    let claims: i64 = sqlx::query_scalar(
        r#"SELECT COUNT(*) FROM access_grants WHERE code = $1"#,
    )
    .bind(code)
    .fetch_one(&mut *conn)
    .await?;
    Ok(claims)
}

/// G4: save a redemption row when absent (a concurrent
/// claim of the same code wins the insert).
pub async fn insert_credit_code_row(
    pool: &PgPool,
    email: &str,
    code: &str,
    credit_cents: i64,
    organization_id: &str,
) -> Result<bool, AccountError> {
    let mut conn = pool.acquire().await?;
    insert_credit_code_row_tx(&mut conn, email, code, credit_cents, organization_id).await
}

/// The G4 insert on one connection.
pub async fn insert_credit_code_row_tx(
    conn: &mut PgConnection,
    email: &str,
    code: &str,
    credit_cents: i64,
    organization_id: &str,
) -> Result<bool, AccountError> {
    let inserted = sqlx::query(
        r#"INSERT INTO access_grants (id, email, code, "creditCents", "organizationId")
           VALUES ('grant_' || gen_random_uuid(), $1, $2, $3, $4)
           ON CONFLICT (code, email) DO NOTHING"#,
    )
    .bind(email)
    .bind(code)
    .bind(credit_cents)
    .bind(organization_id)
    .execute(&mut *conn)
    .await?;
    Ok(inserted.rows_affected() > 0)
}

fn parse_tier(text: &str) -> Option<rakazo_contracts::billing::ByokTier> {
    use rakazo_contracts::billing::ByokTier::*;
    match text {
        "standard" => Some(Standard),
        "pro" => Some(Pro),
        "max" => Some(Max),
        "ultra" => Some(Ultra),
        _ => None,
    }
}

/// G5: apply every pending grant for the account, in
/// TS order: claim each row for this organization,
/// fund its credits through the purchase ledger, then
/// in one transaction stamp it applied, grow the free
/// period, and set the funding mode where unset.
/// Rows an earlier attempt claimed are finished the
/// same way; applied rows stay untouched.
pub async fn apply_access_grants(
    pool: &PgPool,
    organization_id: &str,
    email: &str,
) -> Result<(), AccountError> {
    let pending = access_grants_for_email(pool, email).await?;
    for grant in pending {
        if grant.applied_at.is_some() || grant.revoked_at.is_some() {
            continue;
        }
        if let Some(claimed_org) = &grant.organization_id
            && claimed_org != organization_id
        {
            continue;
        }
        let claimed = sqlx::query(
            r#"UPDATE access_grants SET "organizationId" = $2
                WHERE id = $1 AND "appliedAt" IS NULL AND "revokedAt" IS NULL
                  AND ("organizationId" IS NULL OR "organizationId" = $2)"#,
        )
        .bind(&grant.id)
        .bind(organization_id)
        .execute(pool)
        .await?;
        if claimed.rows_affected() == 0 {
            continue;
        }
        if grant.credit_cents > 0 {
            reconcile_credit_purchase(
                pool,
                organization_id,
                CreditPurchase {
                    id: format!("grant_{}", grant.id),
                    amount_cents: grant.credit_cents,
                    disputed_cents: None,
                    expires_at: None,
                },
                Utc::now(),
                None,
            )
            .await?;
        }
        let mut tx = pool.begin().await?;
        stamp_grant_applied_tx(&mut tx, organization_id, &grant).await?;
        tx.commit().await?;
    }
    Ok(())
}

async fn stamp_grant_applied_tx(
    tx: &mut PgConnection,
    organization_id: &str,
    grant: &AccessGrant,
) -> Result<(), AccountError> {
    let applied = sqlx::query(
        r#"UPDATE access_grants SET "appliedAt" = clock_timestamp()
            WHERE id = $1 AND "appliedAt" IS NULL"#,
    )
    .bind(&grant.id)
    .execute(&mut *tx)
    .await?;
    if applied.rows_affected() == 0 {
        return Ok(());
    }
    sqlx::query(
        r#"INSERT INTO model_credit_accounts ("organizationId", "updatedAt")
           VALUES ($1, clock_timestamp())
           ON CONFLICT ("organizationId") DO NOTHING"#,
    )
    .bind(organization_id)
    .execute(&mut *tx)
    .await?;
    if grant.free_months > 0 {
        let tier = grant.byok_tier.as_deref().and_then(parse_tier);
        extend_byok_free_period_tx(
            tx,
            organization_id,
            grant.free_months * FREE_MONTH_DAYS,
            tier,
        )
        .await?;
    }
    let mode = if grant.credit_cents > 0 { "credits" } else { "byok" };
    sqlx::query(
        r#"UPDATE model_credit_accounts SET mode = $2, "updatedAt" = clock_timestamp()
            WHERE "organizationId" = $1 AND mode IS NULL"#,
    )
    .bind(organization_id)
    .bind(mode)
    .execute(&mut *tx)
    .await?;
    Ok(())
}
