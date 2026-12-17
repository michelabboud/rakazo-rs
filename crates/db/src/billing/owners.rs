//! Who owns an organization (BIL-8, O1–O5): owner roles,
//! the organization a member pays from, and seat counts.
//! TS source: `packages/db/src/billing/billing.ts`.

use sqlx::{PgPool, Row};

use super::accounts::BillingAccount;
use super::AccountError;

/// The guest role (TS `GUEST_ROLE`): a member who belongs
/// to an organization only through shared spaces.
pub const GUEST_ROLE: &str = "guest";

/// O1: Better Auth stores roles as a comma-separated
/// list; one trimmed part exactly `owner` makes an owner.
pub fn is_owner_role(role: &str) -> bool {
    role.split(',').any(|part| part.trim() == "owner")
}

/// O1: a guest is exactly the `guest` role.
pub fn is_guest_role(role: &str) -> bool {
    role == GUEST_ROLE
}

/// O2: the oldest organization the user owns whose
/// default space is not being deleted. None is the
/// isolation error, as everywhere in the db layer.
pub async fn owned_organization_id(
    pool: &PgPool,
    user_id: &str,
) -> Result<String, AccountError> {
    let rows = sqlx::query(
        r#"SELECT m."organizationId", m.role
             FROM "member" m
             WHERE m."userId" = $1
               AND EXISTS (
                   SELECT 1 FROM spaces s
                    WHERE s."organizationId" = m."organizationId"
                      AND s."isDefault" AND s."deletingAt" IS NULL)
             ORDER BY m."createdAt" ASC, m."organizationId" ASC, m.role ASC"#,
    )
    .bind(user_id)
    .fetch_all(pool)
    .await?;
    rows.iter()
        .find_map(|row| {
            let role: String = row.try_get("role").ok()?;
            is_owner_role(&role)
                .then(|| row.try_get::<String, _>("organizationId").ok())
                .flatten()
        })
        .ok_or(AccountError::NotFound)
}

/// M1: whether the organization's default space is
/// being deleted (deletion cancels billing once, so
/// nothing may start a charge after it claims it).
pub async fn organization_being_deleted(
    pool: &PgPool,
    organization_id: &str,
) -> Result<bool, AccountError> {
    let deleting: bool = sqlx::query_scalar(
        r#"SELECT EXISTS (SELECT 1 FROM spaces
                          WHERE "organizationId" = $1 AND "isDefault"
                            AND "deletingAt" IS NOT NULL)"#,
    )
    .bind(organization_id)
    .fetch_one(pool)
    .await?;
    Ok(deleting)
}

/// O3: the organization that pays for this person's work
/// in a space — the space's own, or for a guest their own
/// oldest organization (counting as its owner). Nothing
/// when the space or the membership does not exist.
pub async fn organization_for_member(
    pool: &PgPool,
    space_id: &str,
    user_id: &str,
) -> Result<Option<(String, bool)>, AccountError> {
    let space = sqlx::query(r#"SELECT "organizationId" FROM spaces WHERE id = $1"#)
        .bind(space_id)
        .fetch_optional(pool)
        .await?;
    let Some(space) = space else {
        return Ok(None);
    };
    let organization_id: String = space.try_get("organizationId")?;
    let member = sqlx::query(
        r#"SELECT role FROM "member"
            WHERE "organizationId" = $1 AND "userId" = $2"#,
    )
    .bind(&organization_id)
    .bind(user_id)
    .fetch_optional(pool)
    .await?;
    let Some(member) = member else {
        return Ok(None);
    };
    let role: String = member.try_get("role")?;
    if is_guest_role(&role) {
        let owned = owned_organization_id(pool, user_id).await?;
        Ok(Some((owned, true)))
    } else {
        Ok(Some((organization_id, is_owner_role(&role))))
    }
}

/// O4: the organization's first owner by membership date.
pub async fn organization_owner_id(
    pool: &PgPool,
    organization_id: &str,
) -> Result<Option<String>, AccountError> {
    let rows = sqlx::query(
        r#"SELECT "userId", role FROM "member"
            WHERE "organizationId" = $1 AND role LIKE '%owner%'
            ORDER BY "createdAt" ASC, "userId" ASC"#,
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

/// O4: the billing accounts of every organization the
/// user owns.
pub async fn owned_billing_accounts(
    pool: &PgPool,
    user_id: &str,
) -> Result<Vec<BillingAccount>, AccountError> {
    let rows = sqlx::query(
        r#"SELECT m.role, b.*
             FROM "member" m
             JOIN billing_accounts b
               ON b."organizationId" = m."organizationId"
            WHERE m."userId" = $1"#,
    )
    .bind(user_id)
    .fetch_all(pool)
    .await?;
    let mut accounts = Vec::new();
    for row in rows {
        let role: String = row.try_get("role")?;
        if is_owner_role(&role) {
            accounts.push(BillingAccount::from_row(&row)?);
        }
    }
    Ok(accounts)
}

/// O5: billable seats — every member but guests, at
/// least one.
pub async fn seat_count(pool: &PgPool, organization_id: &str) -> Result<i64, AccountError> {
    let count: i64 = sqlx::query_scalar(
        r#"SELECT COUNT(*) FROM "member"
            WHERE "organizationId" = $1 AND role <> $2"#,
    )
    .bind(organization_id)
    .bind(GUEST_ROLE)
    .fetch_one(pool)
    .await?;
    Ok(count.max(1))
}
