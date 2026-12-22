//! `credit-cap` and `computer-allowance` (BIL-20,
//! CLI-16/CLI-17, I1/I2): the operator's model-credit
//! cap and computer allowance commands. TS sources:
//! `apps/api/src/cli/model-credit-cap.ts` and
//! `apps/api/src/cli/computer-allowance.ts`.

use chrono::Utc;
use serde_json::json;
use sqlx::PgConnection;

use rakazo_db::billing::allowance::{grant_computer_allowance, sandbox_allowance_plan};
use rakazo_db::billing::credit_cap::set_model_credit_cap;

use super::account;
use super::{AdminContext, AdminError, AdminOutcome, AdminResult};

/// K1: the exact stored email first, then the
/// single insensitive match (P4).
async fn resolve_cap_account(
    ctx: &AdminContext,
    conn: &mut PgConnection,
    address: &str,
) -> Result<(String, String), AdminError> {
    let lowered = address.trim().to_lowercase();
    let exact: Option<(String, String)> =
        sqlx::query_as(r#"SELECT id, email FROM "user" WHERE email = $1 LIMIT 1"#)
            .bind(&lowered)
            .fetch_optional(&mut *conn)
            .await
            .map_err(|error| ctx.other(&error))?;
    if let Some(found) = exact {
        return Ok(found);
    }
    account::by_email(ctx, conn, address).await
}

/// `$x.xxxxxx` at six decimals (TS `usd(micros)`).
fn usd(micros: i64) -> String {
    let sign = if micros < 0 { "-" } else { "" };
    let abs = micros.unsigned_abs();
    format!("${sign}{}.{:06}", abs / 1_000_000, abs % 1_000_000)
}

/// `$x.xx` at two decimals (TS `usdCents(cents)`).
pub(crate) fn usd_cents(cents: i64) -> String {
    let sign = if cents < 0 { "-" } else { "" };
    let abs = cents.unsigned_abs();
    format!("${sign}{}.{:02}", abs / 100, abs % 100)
}

fn cap_outcome(
    stored_email: &str,
    status: &rakazo_db::billing::credit_cap::ModelCreditCapStatus,
    cleared: bool,
) -> AdminOutcome {
    let cap = status.cap_micros;
    let committed = usd(status.committed_micros);
    let text = match (cleared, cap) {
        (true, _) => {
            format!("Model-credit cap for {stored_email} cleared (committed {committed}).")
        }
        (false, None) => format!("No model-credit cap for {stored_email} (committed {committed})."),
        (false, Some(cap)) => format!(
            "Model-credit cap for {stored_email} is {} (committed {committed}, remaining {}).",
            usd(cap),
            usd(status.remaining_micros.unwrap_or_default())
        ),
    };
    AdminOutcome {
        result: AdminResult {
            text,
            json: json!({
                "capMicros": cap.map(|v| v.to_string()),
                "committedMicros": status.committed_micros.to_string(),
                "remainingMicros": status.remaining_micros.map(|v| v.to_string()),
            }),
        },
        then_error: None,
    }
}

/// `credit-cap set <email> <total-usd>`.
pub async fn run_set(
    ctx: &AdminContext,
    address: &str,
    cap_micros: i64,
) -> Result<AdminOutcome, AdminError> {
    let mut conn = ctx
        .pool
        .acquire()
        .await
        .map_err(|error| ctx.other(&error))?;
    let (user_id, stored_email) = resolve_cap_account(ctx, &mut conn, address).await?;
    let status = set_model_credit_cap(&ctx.pool, &user_id, Some(cap_micros))
        .await
        .map_err(|error| ctx.other(&error))?;
    Ok(cap_outcome(&stored_email, &status, false))
}

/// `credit-cap clear <email>`.
pub async fn run_clear(ctx: &AdminContext, address: &str) -> Result<AdminOutcome, AdminError> {
    let mut conn = ctx
        .pool
        .acquire()
        .await
        .map_err(|error| ctx.other(&error))?;
    let (user_id, stored_email) = resolve_cap_account(ctx, &mut conn, address).await?;
    let status = set_model_credit_cap(&ctx.pool, &user_id, None)
        .await
        .map_err(|error| ctx.other(&error))?;
    Ok(cap_outcome(&stored_email, &status, true))
}

/// `credit-cap status <email>`.
pub async fn run_status(ctx: &AdminContext, address: &str) -> Result<AdminOutcome, AdminError> {
    let mut conn = ctx
        .pool
        .acquire()
        .await
        .map_err(|error| ctx.other(&error))?;
    let (user_id, stored_email) = resolve_cap_account(ctx, &mut conn, address).await?;
    let status = rakazo_db::billing::credit_cap::model_credit_cap_status(&ctx.pool, &user_id)
        .await
        .map_err(|error| ctx.other(&error))?;
    Ok(cap_outcome(&stored_email, &status, false))
}

async fn organization_of_space(
    ctx: &AdminContext,
    conn: &mut PgConnection,
    space_id: &str,
) -> Result<String, AdminError> {
    let organization_id: Option<String> =
        sqlx::query_scalar(r#"SELECT "organizationId" FROM spaces WHERE id = $1"#)
            .bind(space_id)
            .fetch_optional(&mut *conn)
            .await
            .map_err(|error| ctx.other(&error))?;
    organization_id.ok_or_else(|| AdminError::Refused(format!("No space has the id {space_id}")))
}

/// (base, extra, total) cents for the display.
async fn allowance_amounts(
    ctx: &AdminContext,
    organization_id: &str,
) -> Result<(i64, i64, i64), AdminError> {
    let plan = sandbox_allowance_plan(&ctx.pool, organization_id, Utc::now())
        .await
        .map_err(|error| ctx.other(&error))?;
    Ok(match plan {
        Some(plan) => (
            plan.limit_cents - plan.extra_cents,
            plan.extra_cents,
            plan.limit_cents,
        ),
        None => (0, 0, 0),
    })
}

/// `computer-allowance grant <organization-id> <extra-usd>`.
pub async fn run_allowance_grant(
    ctx: &AdminContext,
    space_id: &str,
    extra_cents: i64,
) -> Result<AdminOutcome, AdminError> {
    let mut conn = ctx
        .pool
        .acquire()
        .await
        .map_err(|error| ctx.other(&error))?;
    let organization_id = organization_of_space(ctx, &mut conn, space_id).await?;
    grant_computer_allowance(&ctx.pool, &organization_id, extra_cents)
        .await
        .map_err(|error| ctx.other(&error))?;
    let (base, extra, total) = allowance_amounts(ctx, &organization_id).await?;
    Ok(AdminOutcome {
        result: AdminResult {
            text: format!(
                "Granted {} of extra computer allowance to {organization_id}: base {}, extra {}, total {}.",
                usd_cents(extra_cents),
                usd_cents(base),
                usd_cents(extra),
                usd_cents(total)
            ),
            json: json!({
                "organizationId": organization_id,
                "baseCents": base,
                "extraCents": extra,
                "totalCents": total,
            }),
        },
        then_error: None,
    })
}

/// `computer-allowance status <organization-id>`.
pub async fn run_allowance_status(
    ctx: &AdminContext,
    space_id: &str,
) -> Result<AdminOutcome, AdminError> {
    let mut conn = ctx
        .pool
        .acquire()
        .await
        .map_err(|error| ctx.other(&error))?;
    let organization_id = organization_of_space(ctx, &mut conn, space_id).await?;
    let (base, extra, total) = allowance_amounts(ctx, &organization_id).await?;
    Ok(AdminOutcome {
        result: AdminResult {
            text: format!(
                "Computer allowance for {organization_id}: base {}, extra {}, total {}.",
                usd_cents(base),
                usd_cents(extra),
                usd_cents(total)
            ),
            json: json!({
                "organizationId": organization_id,
                "baseCents": base,
                "extraCents": extra,
                "totalCents": total,
            }),
        },
        then_error: None,
    })
}
