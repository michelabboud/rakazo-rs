//! Model access rules (BIL-8, A1–A4): who may run bots
//! on an organization's subscription, credits, or free
//! own-key period. TS source:
//! `packages/db/src/billing/billing.ts`. The pure rules
//! mirror `bins/api/src/rpc_billing2.rs`, which keeps its
//! in-memory copies.

use chrono::{DateTime, Utc};
use sqlx::{PgPool, Row};

use rakazo_contracts::billing::{ByokTier, byok_tier_terms};

use super::owners::{is_guest_role, owned_organization_id};
use super::{AccountError, optional_utc_timestamp};

/// A1: trialing or active subscriptions grant access.
pub fn has_billing_access(status: Option<&str>) -> bool {
    matches!(status, Some("trialing" | "active"))
}

/// A1: the subscription exists but has no access until
/// the owner settles it in the billing portal.
pub fn needs_billing_portal(status: Option<&str>) -> bool {
    matches!(status, Some("past_due" | "unpaid" | "paused"))
}

/// The free period's end while it is still running.
pub fn byok_free_until(
    byok_free_until: Option<DateTime<Utc>>,
    now: DateTime<Utc>,
) -> Option<DateTime<Utc>> {
    byok_free_until.filter(|end| *end > now)
}

/// A2: any live subscription grants access; in own-key
/// mode only a free period (or a priceless standard
/// tier) does; in other modes a positive balance does,
/// with the priceless-tier credit-mode fallback.
pub fn has_model_access(
    mode: Option<&str>,
    balance_micros: i64,
    free_until: Option<DateTime<Utc>>,
    status: Option<&str>,
    now: DateTime<Utc>,
) -> bool {
    if has_billing_access(status) {
        return true;
    }
    let standard_priceless =
        byok_tier_terms(ByokTier::Standard).monthly_price_cents.is_none();
    if mode == Some("byok") {
        return standard_priceless
            || (!needs_billing_portal(status) && byok_free_until(free_until, now).is_some());
    }
    if balance_micros > 0 {
        return true;
    }
    standard_priceless && mode == Some("credits")
}

/// A3: the highest unexpired named free tier, only in
/// own-key mode without access and without portal state.
pub fn active_free_tier(
    mode: Option<&str>,
    tiers: &[(ByokTier, DateTime<Utc>)],
    status: Option<&str>,
    now: DateTime<Utc>,
) -> Option<(ByokTier, DateTime<Utc>)> {
    if mode != Some("byok") || has_billing_access(status) || needs_billing_portal(status) {
        return None;
    }
    for tier in [ByokTier::Ultra, ByokTier::Max, ByokTier::Pro, ByokTier::Standard] {
        if let Some((_, end)) = tiers
            .iter()
            .find(|(held, end)| *held == tier && *end > now)
        {
            return Some((tier, *end));
        }
    }
    None
}

/// One organization's stored access inputs.
struct OrganizationAccess {
    mode: Option<String>,
    balance_micros: i64,
    byok_free_until: Option<DateTime<Utc>>,
    status: Option<String>,
}

fn organization_access(
    access: &OrganizationAccess,
    now: DateTime<Utc>,
) -> bool {
    has_model_access(
        access.mode.as_deref(),
        access.balance_micros,
        access.byok_free_until,
        access.status.as_deref(),
        now,
    )
}

async fn read_organization_access(
    pool: &PgPool,
    organization_id: &str,
) -> Result<OrganizationAccess, AccountError> {
    let credits = sqlx::query(
        r#"SELECT mode, "balanceMicros", "byokFreeUntil"
             FROM model_credit_accounts WHERE "organizationId" = $1"#,
    )
    .bind(organization_id)
    .fetch_optional(pool)
    .await?;
    let status: Option<String> = sqlx::query_scalar(
        r#"SELECT status FROM billing_accounts WHERE "organizationId" = $1"#,
    )
    .bind(organization_id)
    .fetch_optional(pool)
    .await?
    .flatten();
    Ok(match credits {
        Some(row) => OrganizationAccess {
            mode: row.try_get("mode")?,
            balance_micros: row.try_get("balanceMicros")?,
            byok_free_until: optional_utc_timestamp(&row, "byokFreeUntil")?,
            status,
        },
        None => OrganizationAccess {
            mode: None,
            balance_micros: 0,
            byok_free_until: None,
            status,
        },
    })
}

/// A4: whether the space's organization may run bots.
pub async fn space_has_model_access(pool: &PgPool, space_id: &str) -> Result<bool, AccountError> {
    let organization_id: Option<String> = sqlx::query_scalar(
        r#"SELECT "organizationId" FROM spaces WHERE id = $1"#,
    )
    .bind(space_id)
    .fetch_optional(pool)
    .await?;
    let Some(organization_id) = organization_id else {
        return Ok(false);
    };
    let access = read_organization_access(pool, &organization_id).await?;
    Ok(organization_access(&access, Utc::now()))
}

/// A4: access for one person's run — their own
/// organization's plan when they are a guest in the
/// space, else the space's organization.
pub async fn member_has_model_access(
    pool: &PgPool,
    space_id: &str,
    user_id: &str,
) -> Result<bool, AccountError> {
    let row = sqlx::query(
        r#"SELECT m.role, s."organizationId"
             FROM space_members sm
             JOIN spaces s ON s.id = sm."spaceId"
             JOIN "member" m
               ON m."organizationId" = s."organizationId"
              AND m."userId" = sm."userId"
            WHERE sm."spaceId" = $1 AND sm."userId" = $2"#,
    )
    .bind(space_id)
    .bind(user_id)
    .fetch_optional(pool)
    .await?;
    let Some(row) = row else {
        return Ok(false);
    };
    let role: String = row.try_get("role")?;
    let organization_id: String = if is_guest_role(&role) {
        owned_organization_id(pool, user_id).await?
    } else {
        row.try_get("organizationId")?
    };
    let access = read_organization_access(pool, &organization_id).await?;
    Ok(organization_access(&access, Utc::now()))
}
