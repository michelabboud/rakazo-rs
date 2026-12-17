//! Referral codes and rewards (BIL-9, F2/F5/F6 pieces):
//! the stored code per organization, the one-time claim
//! row, and the outcome decision persisted before any
//! grant. TS source: `apps/api/src/billing/referrals.ts`.

use chrono::DateTime;
use chrono::Utc;
use sqlx::{PgConnection, PgPool, Row};

use super::trials::extend_byok_free_period_tx;
use super::{AccountError, optional_utc_timestamp};

/// F2: 8 characters from this alphabet (no easily
/// confused glyphs), from the system's random source.
const CODE_ALPHABET: &[u8] = b"abcdefghjkmnpqrstuvwxyz23456789";
const CODE_LENGTH: usize = 8;

fn new_code() -> Result<String, AccountError> {
    let mut code = String::with_capacity(CODE_LENGTH);
    let mut buf = [0u8; 32];
    let mut read = 0usize;
    while code.len() < CODE_LENGTH {
        if read.is_multiple_of(buf.len()) {
            getrandom::fill(&mut buf).map_err(|error| {
                AccountError::Message(format!("random source failed: {error}"))
            })?;
        }
        let byte = buf[read % buf.len()];
        read += 1;
        // Reject at/above the largest multiple of the
        // alphabet size, so every character is unbiased
        // (TS `randomInt`); the read position always
        // advances past a rejected byte.
        let limit = 256u16 - (256u16 % CODE_ALPHABET.len() as u16);
        if (byte as u16) >= limit {
            continue;
        }
        code.push(CODE_ALPHABET[(byte as usize) % CODE_ALPHABET.len()] as char);
    }
    Ok(code)
}

/// F2: the stored code for an organization, else a new
/// one. A unique violation (concurrent create or code
/// collision) reads again and retries.
pub async fn referral_code_for(pool: &PgPool, organization_id: &str) -> Result<String, AccountError> {
    loop {
        let existing: Option<String> = sqlx::query_scalar(
            r#"SELECT code FROM referral_codes WHERE "organizationId" = $1"#,
        )
        .bind(organization_id)
        .fetch_optional(pool)
        .await?;
        if let Some(code) = existing {
            return Ok(code);
        }
        let inserted = sqlx::query(
            r#"INSERT INTO referral_codes (code, "organizationId") VALUES ($1, $2)"#,
        )
        .bind(new_code()?)
        .bind(organization_id)
        .execute(pool)
        .await;
        match inserted {
            Ok(_) => {
                let created: String = sqlx::query_scalar(
                    r#"SELECT code FROM referral_codes WHERE "organizationId" = $1"#,
                )
                .bind(organization_id)
                .fetch_one(pool)
                .await?;
                return Ok(created);
            }
            Err(sqlx::Error::Database(db)) if db.code().as_deref() == Some("23505") => continue,
            Err(error) => return Err(AccountError::Db(error)),
        }
    }
}

/// F3: the organization a code belongs to.
pub async fn referral_code_owner(
    pool: &PgPool,
    code: &str,
) -> Result<Option<String>, AccountError> {
    let owner: Option<String> = sqlx::query_scalar(
        r#"SELECT "organizationId" FROM referral_codes WHERE code = $1"#,
    )
    .bind(code)
    .fetch_optional(pool)
    .await?;
    Ok(owner)
}

/// F3: insert the claim once; an existing row stays.
pub async fn insert_referral(
    pool: &PgPool,
    organization_id: &str,
    referrer_organization_id: &str,
) -> Result<(), AccountError> {
    sqlx::query(
        r#"INSERT INTO referrals ("organizationId", "referrerOrganizationId")
           VALUES ($1, $2)
           ON CONFLICT ("organizationId") DO NOTHING"#,
    )
    .bind(organization_id)
    .bind(referrer_organization_id)
    .execute(pool)
    .await?;
    Ok(())
}

/// F4: what settling needs about a referral and its
/// referrer, in one read.
#[derive(Clone, Debug, PartialEq)]
pub struct ReferralSettle {
    pub referrer_organization_id: String,
    pub outcome: Option<String>,
    pub rewarded_at: Option<DateTime<Utc>>,
    pub referrer_customer_id: Option<String>,
    pub referrer_status: Option<String>,
    pub referrer_mode: Option<String>,
}

pub async fn referral_for_settle(
    pool: &PgPool,
    organization_id: &str,
) -> Result<Option<ReferralSettle>, AccountError> {
    let row = sqlx::query(
        r#"SELECT r."referrerOrganizationId", r.outcome,
                  r."rewardedAt" AS "rewardedAt",
                  b."customerId" AS "customerId", b.status AS "status",
                  c.mode AS "mode"
             FROM referrals r
             LEFT JOIN billing_accounts b
               ON b."organizationId" = r."referrerOrganizationId"
             LEFT JOIN model_credit_accounts c
               ON c."organizationId" = r."referrerOrganizationId"
            WHERE r."organizationId" = $1"#,
    )
    .bind(organization_id)
    .fetch_optional(pool)
    .await?;
    match row {
        Some(row) => Ok(Some(ReferralSettle {
            referrer_organization_id: row.try_get("referrerOrganizationId")?,
            outcome: row.try_get("outcome")?,
            rewarded_at: optional_utc_timestamp(&row, "rewardedAt")?,
            referrer_customer_id: row.try_get("customerId")?,
            referrer_status: row.try_get("status")?,
            referrer_mode: row.try_get("mode")?,
        })),
        None => Ok(None),
    }
}

/// F5: save the outcome once (only where NULL) with the
/// card fingerprint. When the fingerprint is already
/// used by another referral, save `declined` without it.
/// Returns what is stored afterwards.
pub async fn decide_referral_outcome(
    pool: &PgPool,
    organization_id: &str,
    outcome: &str,
    card_fingerprint: &str,
) -> Result<String, AccountError> {
    let saved = sqlx::query(
        r#"UPDATE referrals
              SET outcome = $2, "cardFingerprint" = $3
            WHERE "organizationId" = $1 AND outcome IS NULL"#,
    )
    .bind(organization_id)
    .bind(outcome)
    .bind(card_fingerprint)
    .execute(pool)
    .await;
    match saved {
        Ok(_) => {}
        Err(sqlx::Error::Database(db)) if db.code().as_deref() == Some("23505") => {
            sqlx::query(
                r#"UPDATE referrals SET outcome = 'declined'
                    WHERE "organizationId" = $1 AND outcome IS NULL"#,
            )
            .bind(organization_id)
            .execute(pool)
            .await?;
        }
        Err(error) => return Err(AccountError::Db(error)),
    }
    let stored: Option<String> = sqlx::query_scalar(
        r#"SELECT outcome FROM referrals WHERE "organizationId" = $1"#,
    )
    .bind(organization_id)
    .fetch_optional(pool)
    .await?;
    stored.ok_or(AccountError::Message("referral row missing".to_owned()))
}

/// F7: mark the referral rewarded where it is not yet;
/// true when this call changed the row.
pub async fn mark_referral_rewarded(
    pool: &PgPool,
    organization_id: &str,
) -> Result<bool, AccountError> {
    let updated = sqlx::query(
        r#"UPDATE referrals SET "rewardedAt" = clock_timestamp()
            WHERE "organizationId" = $1 AND "rewardedAt" IS NULL"#,
    )
    .bind(organization_id)
    .execute(pool)
    .await?;
    Ok(updated.rows_affected() > 0)
}

/// F6: in one transaction, mark rewarded where NULL and
/// only then extend the referrer's free own-key period
/// (creating their credit account when missing), so
/// concurrent settles extend once per referral.
pub async fn extend_free_period_reward(
    pool: &PgPool,
    organization_id: &str,
    referrer_organization_id: &str,
    days: i64,
) -> Result<(), AccountError> {
    let mut tx = pool.begin().await?;
    extend_free_period_reward_tx(&mut tx, organization_id, referrer_organization_id, days).await?;
    tx.commit().await?;
    Ok(())
}

/// The F6 transaction body, for callers already inside
/// one.
pub(super) async fn extend_free_period_reward_tx(
    tx: &mut PgConnection,
    organization_id: &str,
    referrer_organization_id: &str,
    days: i64,
) -> Result<(), AccountError> {
    let marked = sqlx::query(
        r#"UPDATE referrals SET "rewardedAt" = clock_timestamp()
            WHERE "organizationId" = $1 AND "rewardedAt" IS NULL"#,
    )
    .bind(organization_id)
    .execute(&mut *tx)
    .await?;
    if marked.rows_affected() == 0 {
        return Ok(());
    }
    sqlx::query(
        r#"INSERT INTO model_credit_accounts ("organizationId", "updatedAt")
           VALUES ($1, clock_timestamp())
           ON CONFLICT ("organizationId") DO NOTHING"#,
    )
    .bind(referrer_organization_id)
    .execute(&mut *tx)
    .await?;
    extend_byok_free_period_tx(tx, referrer_organization_id, days, None).await
}
