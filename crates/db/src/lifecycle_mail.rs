//! Lifecycle-mail facts (ACC-22 W2, W3): who may receive a
//! lifecycle mail, and whether it still applies when its job
//! fires. TS sources:
//! `packages/adapters/src/email/lifecycle-email.ts` (`recipient`,
//! `needsModelConnection`, `hasImportedNothing`) and
//! `packages/db/src/billing/billing.ts` (`organizationOwnerId`,
//! `isOwnerRole`, `hasBillingAccess`).

use sqlx::{PgPool, Row};

use crate::product_emails::WelcomeUser;

/// Whether a stored role list names the owner (ORG-1): Better
/// Auth roles are comma-separated, so `admin, owner` counts
/// and `not-owner` does not.
pub fn is_owner_role(role: &str) -> bool {
    role.split(',').map(str::trim).any(|value| value == "owner")
}

/// Whether a billing status carries access: `trialing` or
/// `active` (BIL `hasBillingAccess`).
pub fn has_billing_access(status: Option<&str>) -> bool {
    matches!(status, Some("trialing" | "active"))
}

/// The organization owner to write to (P3): the earliest
/// member whose role both contains and exactly names the
/// owner, as TS `organizationOwnerId` picks.
pub async fn organization_owner(
    pool: &PgPool,
    organization_id: &str,
) -> Result<Option<String>, sqlx::Error> {
    let rows = sqlx::query(
        r#"SELECT "userId", role FROM member
           WHERE "organizationId" = $1 AND role LIKE '%owner%'
           ORDER BY "createdAt" ASC"#,
    )
    .bind(organization_id)
    .fetch_all(pool)
    .await?;
    for row in rows {
        let role: String = row.try_get("role")?;
        if is_owner_role(&role) {
            return Ok(Some(row.try_get("userId")?));
        }
    }
    Ok(None)
}

/// The account row the scheduler builds a message from (P5):
/// address, name, saved locale; no 24-hour gate here.
pub async fn lifecycle_user(
    pool: &PgPool,
    user_id: &str,
) -> Result<Option<WelcomeUser>, sqlx::Error> {
    let row = sqlx::query(r#"SELECT email, name, locale FROM "user" WHERE id = $1"#)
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

/// The address to send to now (W2), or `None` when the mail
/// no longer applies: the address is confirmed, no opt-out,
/// not deactivated, the person owns the organization, the
/// organization's default space is not being deleted, and
/// the address has a valid form. The address of now is used,
/// never the one the job was scheduled with.
pub async fn recipient(
    pool: &PgPool,
    user_id: &str,
    organization_id: &str,
) -> Result<Option<String>, sqlx::Error> {
    let row = sqlx::query(
        r#"SELECT email FROM "user"
           WHERE id = $1 AND "emailVerified"
             AND "marketingEmailOptOutAt" IS NULL
             AND "deactivatedAt" IS NULL"#,
    )
    .bind(user_id)
    .fetch_optional(pool)
    .await?;
    let Some(row) = row else { return Ok(None) };
    let email: String = row.try_get("email")?;
    let roles =
        sqlx::query(r#"SELECT role FROM member WHERE "organizationId" = $1 AND "userId" = $2"#)
            .bind(organization_id)
            .bind(user_id)
            .fetch_all(pool)
            .await?;
    if !roles
        .iter()
        .filter_map(|row| row.try_get::<String, _>("role").ok())
        .any(|role| is_owner_role(&role))
    {
        return Ok(None);
    }
    let deleting: bool = sqlx::query_scalar(
        r#"SELECT EXISTS (SELECT 1 FROM spaces
                         WHERE "organizationId" = $1 AND "isDefault"
                           AND "deletingAt" IS NOT NULL)"#,
    )
    .bind(organization_id)
    .fetch_one(pool)
    .await?;
    if deleting || !rakazo_contracts::ids::is_valid_email(&email) {
        return Ok(None);
    }
    Ok(Some(email))
}

/// Whether the model-credit mail is still wanted (W3a): a
/// billing account with access and no monthly credit, no
/// model credential for the owner and no model connection
/// for the organization, and the credit account in `byok`
/// mode (or neither mode with a balance of zero or less; no
/// account means mode absent and balance 0).
pub async fn wanted_model_credit(
    pool: &PgPool,
    organization_id: &str,
    user_id: &str,
) -> Result<bool, sqlx::Error> {
    let row = sqlx::query(
        r#"SELECT b.status, b."creditAmountCents", c.mode, c."balanceMicros",
                  EXISTS (SELECT 1 FROM user_model_credentials
                          WHERE "userId" = $2) AS has_credential,
                  EXISTS (SELECT 1 FROM organization_model_connections
                          WHERE "organizationId" = o.id) AS has_connection
           FROM organization o
           LEFT JOIN billing_accounts b ON b."organizationId" = o.id
           LEFT JOIN model_credit_accounts c ON c."organizationId" = o.id
           WHERE o.id = $1"#,
    )
    .bind(organization_id)
    .bind(user_id)
    .fetch_optional(pool)
    .await?;
    let Some(row) = row else { return Ok(false) };
    if row.try_get::<bool, _>("has_credential")? || row.try_get::<bool, _>("has_connection")? {
        return Ok(false);
    }
    let status: Option<String> = row.try_get("status")?;
    if !has_billing_access(status.as_deref()) {
        return Ok(false);
    }
    let credit: Option<i32> = row.try_get("creditAmountCents")?;
    if credit.is_some_and(|cents| cents != 0) {
        return Ok(false);
    }
    let mode: Option<String> = row.try_get("mode")?;
    if mode.as_deref() == Some("byok") {
        return Ok(true);
    }
    let balance: i64 = row.try_get("balanceMicros")?;
    Ok(mode.as_deref() != Some("credits") && balance <= 0)
}

/// Whether the agent-import mail is still wanted (W3b): the
/// billing account carries access and the owner has no
/// imported agent yet.
pub async fn wanted_agent_import(
    pool: &PgPool,
    organization_id: &str,
    user_id: &str,
) -> Result<bool, sqlx::Error> {
    let row = sqlx::query(
        r#"SELECT EXISTS (SELECT 1 FROM billing_accounts
                         WHERE "organizationId" = $1
                           AND status IN ('trialing', 'active')) AS billing_ok,
                  EXISTS (SELECT 1 FROM agent_imports
                          WHERE "userId" = $2) AS imported"#,
    )
    .bind(organization_id)
    .bind(user_id)
    .fetch_one(pool)
    .await?;
    Ok(row.try_get::<bool, _>("billing_ok")? && !row.try_get::<bool, _>("imported")?)
}
