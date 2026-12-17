//! Product-mail claims and the marketing opt-out (ACC-21
//! W1-W2, U2). TS sources:
//! `apps/api/src/email/marketing-email.ts` (`welcomeCandidate`,
//! `claimWelcomeEmail`, `markMarketingEmailOptedOut`) and
//! `packages/db/prisma/schema.prisma` (`email_sends`).

use sqlx::{PgPool, Row};

/// The welcome candidate: an account created within the last
/// 24 hours by the database clock (W1).
#[derive(Debug, Clone)]
pub struct WelcomeUser {
    pub email: String,
    pub name: String,
    pub locale: Option<String>,
}

pub async fn welcome_candidate(
    pool: &PgPool,
    user_id: &str,
) -> Result<Option<WelcomeUser>, sqlx::Error> {
    let row = sqlx::query(
        r#"SELECT email, name, locale FROM "user"
           WHERE id = $1 AND "createdAt" >= now() - interval '24 hours'"#,
    )
    .bind(user_id)
    .fetch_optional(pool)
    .await?;
    match row {
        Some(row) => Ok(Some(WelcomeUser {
            email: row.try_get("email")?,
            name: row.try_get("name")?,
            locale: row.try_get("locale")?,
        })),
        None => Ok(None),
    }
}

/// Claim the one welcome mail for this account: `true` exactly
/// when this insert landed (W2). `email_sends` primary key is
/// (userId, kind).
pub async fn claim_welcome(pool: &PgPool, user_id: &str) -> Result<bool, sqlx::Error> {
    let inserted = sqlx::query(
        r#"INSERT INTO email_sends ("userId", kind)
           VALUES ($1, 'welcome')
           ON CONFLICT ("userId", kind) DO NOTHING"#,
    )
    .bind(user_id)
    .execute(pool)
    .await?;
    Ok(inserted.rows_affected() == 1)
}

/// Stamp the marketing opt-out (U2): idempotent, and a missing
/// account is still a successful confirmation.
pub async fn opt_out(pool: &PgPool, user_id: &str) -> Result<(), sqlx::Error> {
    sqlx::query(
        r#"UPDATE "user" SET "marketingEmailOptOutAt" = now()
           WHERE id = $1 AND "marketingEmailOptOutAt" IS NULL"#,
    )
    .bind(user_id)
    .execute(pool)
    .await?;
    Ok(())
}
