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

/// The outcome of [`claim`] (TS `claimProductEmail`, ACC-22 W5).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Claim {
    /// This caller inserted the one row; send the mail.
    Claimed,
    /// A row of this kind exists, or the account is gone.
    Skip,
    /// Another product mail is inside the gap; `clear_at` is
    /// when the gap ends (latest send + gap).
    NotBefore(chrono::DateTime<chrono::Utc>),
}

/// Claim one product mail (W5): at most once per kind, and
/// never within `gap` of another of the person's product
/// mails. The `user` row is locked `FOR NO KEY UPDATE` for
/// the check and the insert, with the database clock, so two
/// mails racing from different paths cannot both pass and
/// account deletion waits on the lock.
pub async fn claim(
    pool: &PgPool,
    user_id: &str,
    kind: &str,
    gap: chrono::Duration,
) -> Result<Claim, sqlx::Error> {
    let mut tx = pool.begin().await?;
    let locked = sqlx::query(
        r#"SELECT clock_timestamp()::timestamp AS now FROM "user"
           WHERE id = $1 FOR NO KEY UPDATE"#,
    )
    .bind(user_id)
    .fetch_optional(&mut *tx)
    .await?;
    let Some(locked) = locked else {
        return Ok(Claim::Skip);
    };
    let now: chrono::NaiveDateTime = locked.try_get("now")?;
    let cutoff = now - gap;
    let sends = sqlx::query(
        r#"SELECT kind, "sentAt" FROM email_sends
           WHERE "userId" = $1 AND (kind = $2 OR "sentAt" > $3)"#,
    )
    .bind(user_id)
    .bind(kind)
    .bind(cutoff)
    .fetch_all(&mut *tx)
    .await?;
    let mut decoded: Vec<(String, chrono::NaiveDateTime)> = Vec::with_capacity(sends.len());
    for row in &sends {
        decoded.push((row.try_get("kind")?, row.try_get("sentAt")?));
    }
    if decoded.iter().any(|(sent_kind, _)| sent_kind == kind) {
        return Ok(Claim::Skip);
    }
    if let Some(last) = decoded.iter().map(|(_, sent_at)| *sent_at).max() {
        return Ok(Claim::NotBefore((last + gap).and_utc()));
    }
    sqlx::query(r#"INSERT INTO email_sends ("userId", kind, "sentAt") VALUES ($1, $2, $3)"#)
        .bind(user_id)
        .bind(kind)
        .bind(now)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(Claim::Claimed)
}

/// One referral-mail candidate (ACC-22 R3): the account row
/// plus every membership role, for the exact owner check.
#[derive(Debug, Clone)]
pub struct ReferralCandidate {
    pub id: String,
    pub email: String,
    pub name: String,
    pub locale: Option<String>,
    pub roles: Vec<String>,
}

/// The referral candidates at `now` (R3): accounts created
/// 24 h to 72 h ago inclusive, address confirmed, no opt-out,
/// not deactivated (a Rust addition TS omits here; W2 checks
/// it for the lifecycle mails), a membership whose role
/// contains `owner` (the exact comma-split check is the
/// caller's, as in TS), no `referral-day1` row and no product
/// mail of any kind inside the last 24 h (exactly 24 h ago
/// is allowed). Oldest first, then by id.
pub async fn referral_candidates(
    pool: &PgPool,
    now: chrono::NaiveDateTime,
    limit: i64,
) -> Result<Vec<ReferralCandidate>, sqlx::Error> {
    let rows = sqlx::query(
        r#"SELECT u.id, u.email, u.name, u.locale,
                  COALESCE((SELECT array_agg(m.role) FROM member m
                            WHERE m."userId" = u.id), ARRAY[]::text[]) AS roles
           FROM "user" u
           WHERE u."createdAt" >= $1 - interval '72 hours'
             AND u."createdAt" <= $1 - interval '24 hours'
             AND u."emailVerified"
             AND u."marketingEmailOptOutAt" IS NULL
             AND u."deactivatedAt" IS NULL
             AND EXISTS (SELECT 1 FROM member m
                         WHERE m."userId" = u.id AND m.role LIKE '%owner%')
             AND NOT EXISTS (SELECT 1 FROM email_sends s
                             WHERE s."userId" = u.id
                               AND (s.kind = 'referral-day1'
                                    OR s."sentAt" > $1 - interval '24 hours'))
           ORDER BY u."createdAt" ASC, u.id ASC
           LIMIT $2"#,
    )
    .bind(now)
    .bind(limit)
    .fetch_all(pool)
    .await?;
    let mut out = Vec::with_capacity(rows.len());
    for row in rows {
        out.push(ReferralCandidate {
            id: row.try_get("id")?,
            email: row.try_get("email")?,
            name: row.try_get("name")?,
            locale: row.try_get("locale")?,
            roles: row.try_get("roles")?,
        });
    }
    Ok(out)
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
