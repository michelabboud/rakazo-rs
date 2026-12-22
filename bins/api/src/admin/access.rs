//! `access grant <email> <free-months> [tier]`
//! (BIL-20, CLI-18, G1–G4): save a free own-key
//! grant for a new account, apply it when the
//! account owns exactly one organization, signal
//! the change, and report whether it counts. TS
//! source: `apps/api/src/cli/admin/access-grant.ts`.

use chrono::{DateTime, Utc};
use serde_json::json;
use sqlx::Row;

use rakazo_contracts::billing::{ByokTier, byok_tier_terms};
use rakazo_db::billing::access::{active_free_tier, has_billing_access, needs_billing_portal};
use rakazo_db::billing::access_grants::{apply_access_grants, create_access_grant};
use rakazo_db::billing::owners::is_owner_role;
use rakazo_db::change_signals;

use super::account;
use super::{AdminContext, AdminError, AdminOutcome, AdminResult};

fn tier_name(tier: ByokTier) -> &'static str {
    match tier {
        ByokTier::Standard => "standard",
        ByokTier::Pro => "pro",
        ByokTier::Max => "max",
        ByokTier::Ultra => "ultra",
    }
}

fn tier_from_name(text: &str) -> Option<ByokTier> {
    match text {
        "standard" => Some(ByokTier::Standard),
        "pro" => Some(ByokTier::Pro),
        "max" => Some(ByokTier::Max),
        "ultra" => Some(ByokTier::Ultra),
        _ => None,
    }
}

/// `access grant <email> <free-months> [tier]`.
pub async fn run(
    ctx: &AdminContext,
    address: &str,
    free_months: i64,
    tier: Option<ByokTier>,
) -> Result<AdminOutcome, AdminError> {
    let mut conn = ctx
        .pool
        .acquire()
        .await
        .map_err(|error| ctx.other(&error))?;
    let (user_id, stored_email) = account::by_email(ctx, &mut conn, address).await?;
    let grant = create_access_grant(
        &ctx.pool,
        &stored_email,
        0,
        free_months,
        tier.map(tier_name),
        None,
    )
    .await
    .map_err(|error| ctx.other(&error))?;

    let memberships: Vec<(String, String)> =
        sqlx::query_as(r#"SELECT "organizationId", role FROM "member" WHERE "userId" = $1 AND role LIKE '%owner%'"#)
            .bind(&user_id)
            .fetch_all(&mut *conn)
            .await
            .map_err(|error| ctx.other(&error))?;
    let owned: Vec<String> = memberships
        .into_iter()
        .filter(|(_, role)| is_owner_role(role))
        .map(|(organization_id, _)| organization_id)
        .collect();
    let only_organization = (owned.len() == 1).then(|| owned[0].clone());
    if let Some(organization_id) = &only_organization {
        apply_access_grants(&ctx.pool, organization_id, &stored_email)
            .await
            .map_err(|error| ctx.other(&error))?;
    }

    let applied: Option<(Option<DateTime<Utc>>, Option<String>)> = sqlx::query_as(
        r#"SELECT "appliedAt" AT TIME ZONE 'UTC', "organizationId" FROM access_grants WHERE id = $1"#,
    )
    .bind(&grant.id)
    .fetch_optional(&mut *conn)
    .await
    .map_err(|error| ctx.other(&error))?;
    let organization_id = applied
        .and_then(|(applied_at, organization_id)| applied_at.map(|_| organization_id))
        .flatten();

    // The organization's free-period state, read back.
    let (mode, byok_free_until, tiers, status) = match &organization_id {
        Some(organization_id) => {
            let credits = sqlx::query(
                r#"SELECT mode, "byokFreeUntil" AT TIME ZONE 'UTC' AS "byokFreeUntil" FROM model_credit_accounts WHERE "organizationId" = $1"#,
            )
            .bind(organization_id)
            .fetch_optional(&mut *conn)
            .await
            .map_err(|error| ctx.other(&error))?;
            let tier_rows = sqlx::query(
                r#"SELECT tier, "expiresAt" AT TIME ZONE 'UTC' AS "expiresAt" FROM free_byok_tiers WHERE "organizationId" = $1"#,
            )
            .bind(organization_id)
            .fetch_all(&mut *conn)
            .await
            .map_err(|error| ctx.other(&error))?;
            let status: Option<String> = sqlx::query_scalar(
                r#"SELECT status FROM billing_accounts WHERE "organizationId" = $1"#,
            )
            .bind(organization_id)
            .fetch_optional(&mut *conn)
            .await
            .map_err(|error| ctx.other(&error))?
            .flatten();
            let tiers: Vec<(ByokTier, DateTime<Utc>)> = tier_rows
                .iter()
                .filter_map(|row| {
                    let text: String = row.try_get("tier").ok()?;
                    let expires: DateTime<Utc> = row.try_get("expiresAt").ok()?;
                    tier_from_name(&text).map(|tier| (tier, expires))
                })
                .collect();
            (
                credits
                    .as_ref()
                    .and_then(|row| row.try_get::<Option<String>, _>("mode").ok().flatten()),
                credits.as_ref().and_then(|row| {
                    row.try_get::<Option<DateTime<Utc>>, _>("byokFreeUntil")
                        .ok()
                        .flatten()
                }),
                tiers,
                status,
            )
        }
        None => (None, None, Vec::new(), None),
    };

    if let Some(organization_id) = &organization_id {
        change_signals::organization_now(&ctx.pool, organization_id, &[]).await;
    }

    let now = Utc::now();
    let subscription_takes_precedence =
        has_billing_access(status.as_deref()) || needs_billing_portal(status.as_deref());
    let expiry = match tier {
        Some(wanted) => tiers
            .iter()
            .find(|(held, _)| *held == wanted)
            .map(|(_, expires)| *expires),
        None => byok_free_until,
    };
    let counting = match tier {
        Some(wanted) => active_free_tier(mode.as_deref(), &tiers, status.as_deref(), now)
            .is_some_and(|(held, _)| held == wanted),
        None => mode.as_deref() == Some("byok") && !subscription_takes_precedence,
    };
    let plan_name = match tier {
        Some(held) => format!("Own-key {} plan", byok_tier_terms(held).name),
        None => "Own-key plan".to_owned(),
    };
    let text = match expiry {
        Some(free_until) => {
            let inactive = match tier {
                Some(_) if subscription_takes_precedence => {
                    " An existing subscription takes precedence."
                }
                Some(_) if mode.as_deref() != Some("byok") => {
                    " These benefits apply when using your own API key."
                }
                Some(_) => " A higher free tier currently applies.",
                None => {
                    " It counts only while the organization uses its own key without a subscription."
                }
            };
            format!(
                "{plan_name} free until {}.",
                free_until.format("%Y-%m-%dT%H:%M:%S%.3fZ")
            ) + if counting { "" } else { inactive }
        }
        None => format!(
            "{plan_name} grant saved. It applies the next time the account's owner opens billing."
        ),
    };
    let mut json = json!({
        "grantId": grant.id,
        "organizationId": organization_id,
        "freeUntil": expiry.map(|end| end.format("%Y-%m-%dT%H:%M:%S%.3fZ").to_string()),
        "counting": expiry.is_some() && counting,
    });
    if let Some(held) = tier {
        json["tier"] = json!(tier_name(held));
    }
    Ok(AdminOutcome {
        result: AdminResult { text, json },
        then_error: None,
    })
}
