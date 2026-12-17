//! Monthly allowances (BIL-10, A1–A10): the computer,
//! speech, and media plans an organization gets, plus
//! the operator-granted extra allowance and the run
//! hours behind them. TS root:
//! `packages/db/src/billing/sandbox-allowance.ts`.

use chrono::{DateTime, Utc};
use sqlx::{PgPool, Row};

use rakazo_contracts::billing::{
    ByokTier, CREDITS_SANDBOX_ALLOWANCE_PERCENT, SPEECH_ALLOWANCE_PERCENT,
    TRIAL_SANDBOX_ALLOWANCE_CENTS, byok_tier_terms,
};

use super::access::{active_free_tier, has_billing_access};
use super::accounts::billing_account_for_organization;
use super::allowance_period::{
    allowance_period, latest_monthly_anniversary, monthly_anniversary, months_between,
    next_month_start,
};
use super::deployment::model_credits_enabled;
use super::{AccountError, optional_utc_timestamp, utc_timestamp};

/// What the organization may spend on computers this
/// period: the limit in cents, the operator-granted
/// extra inside it, when the period began, and when it
/// resets (`None` when nothing renews).
#[derive(Clone, Debug, PartialEq)]
pub struct SandboxAllowancePlan {
    pub limit_cents: i64,
    pub extra_cents: i64,
    pub since: DateTime<Utc>,
    pub resets_at: Option<DateTime<Utc>>,
}

/// What the organization may spend on speech this
/// period, in micros, and when the period began.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SpeechAllowancePlan {
    pub limit_micros: i64,
    pub since: DateTime<Utc>,
}

/// One provider kind's run hours in a window.
#[derive(Clone, Debug, PartialEq)]
pub struct SandboxRunHours {
    pub kind: String,
    pub size: Option<String>,
    pub own_connection: bool,
    pub hours: f64,
}

/// One computer's run hours in a window.
#[derive(Clone, Debug, PartialEq)]
pub struct SandboxRunHoursByComputer {
    pub computer_id: String,
    pub kind: String,
    pub size: Option<String>,
    pub own_connection: bool,
    pub hours: f64,
}

/// The plan inputs one organization read carries.
pub(crate) struct PlanInputs {
    pub(crate) mode: Option<String>,
    pub(crate) free_tiers: Vec<(ByokTier, DateTime<Utc>)>,
    pub(crate) status: Option<String>,
    pub(crate) cancel_at_period_end: bool,
    pub(crate) period_starts_at: Option<DateTime<Utc>>,
    pub(crate) period_ends_at: Option<DateTime<Utc>>,
    pub(crate) yearly: bool,
    pub(crate) byok_tier_text: Option<String>,
    pub(crate) byok_price_cents: Option<i64>,
    pub(crate) credit_amount_cents: Option<i64>,
}

fn tier_from_text(text: &str) -> Option<ByokTier> {
    match text {
        "standard" => Some(ByokTier::Standard),
        "pro" => Some(ByokTier::Pro),
        "max" => Some(ByokTier::Max),
        "ultra" => Some(ByokTier::Ultra),
        _ => None,
    }
}

pub(crate) async fn plan_inputs(
    pool: &PgPool,
    organization_id: &str,
) -> Result<PlanInputs, AccountError> {
    let account = billing_account_for_organization(pool, organization_id).await?;
    let mode_row = sqlx::query(
        r#"SELECT mode FROM model_credit_accounts WHERE "organizationId" = $1"#,
    )
    .bind(organization_id)
    .fetch_optional(pool)
    .await?;
    let mode: Option<String> = match mode_row {
        Some(row) => row.try_get("mode")?,
        None => None,
    };
    let tier_rows = sqlx::query(
        r#"SELECT tier, "expiresAt" FROM free_byok_tiers WHERE "organizationId" = $1"#,
    )
    .bind(organization_id)
    .fetch_all(pool)
    .await?;
    let mut free_tiers = Vec::with_capacity(tier_rows.len());
    for row in &tier_rows {
        let text: String = row.try_get("tier")?;
        if let Some(tier) = tier_from_text(&text) {
            free_tiers.push((tier, utc_timestamp(row, "expiresAt")?));
        }
    }
    Ok(match account {
        Some(account) => PlanInputs {
            mode,
            free_tiers,
            status: account.status,
            cancel_at_period_end: account.cancel_at_period_end,
            period_starts_at: account.current_period_starts_at,
            period_ends_at: account.current_period_ends_at,
            yearly: account.byok_interval.as_deref() == Some("year"),
            byok_tier_text: account.byok_tier,
            byok_price_cents: account.byok_price_cents.map(i64::from),
            credit_amount_cents: account.credit_amount_cents.map(i64::from),
        },
        None => PlanInputs {
            mode,
            free_tiers,
            status: None,
            cancel_at_period_end: false,
            period_starts_at: None,
            period_ends_at: None,
            yearly: false,
            byok_tier_text: None,
            byok_price_cents: None,
            credit_amount_cents: None,
        },
    })
}

/// A2: the own-key tier an organization's computers
/// get — a live own-key subscription's tier, else
/// Standard while it uses its own key.
pub fn byok_tier_of(
    mode: Option<&str>,
    status: Option<&str>,
    byok_tier: Option<&str>,
    byok_price_cents: Option<i64>,
) -> Option<ByokTier> {
    let live = has_billing_access(status);
    let priced = byok_price_cents.is_some_and(|cents| cents != 0);
    if mode != Some("byok") && !(live && priced) {
        return None;
    }
    if live && let Some(tier) = byok_tier.and_then(tier_from_text) {
        return Some(tier);
    }
    Some(ByokTier::Standard)
}

/// Credit an operator granted the organization, summed,
/// and when the first grant applied (A6).
async fn granted_credit_pool(
    pool: &PgPool,
    organization_id: &str,
) -> Result<Option<(i64, DateTime<Utc>)>, AccountError> {
    let row = sqlx::query(
        r#"SELECT COALESCE(SUM("creditCents")::bigint, 0) AS cents,
                  MIN("appliedAt") AS first_at
             FROM access_grants
            WHERE "organizationId" = $1 AND "appliedAt" IS NOT NULL
              AND "creditCents" > 0"#,
    )
    .bind(organization_id)
    .fetch_one(pool)
    .await?;
    let cents: i64 = row.try_get("cents")?;
    let first_at = optional_utc_timestamp(&row, "first_at")?;
    Ok(match (cents, first_at) {
        (cents, Some(first_at)) if cents != 0 => Some((cents, first_at)),
        _ => None,
    })
}

/// Operator-granted computer allowance since `since`,
/// in cents (A5).
async fn granted_allowance_cents(
    pool: &PgPool,
    organization_id: &str,
    since: DateTime<Utc>,
) -> Result<i64, AccountError> {
    let cents: i64 = sqlx::query_scalar(
        r#"SELECT COALESCE(SUM("amountCents")::bigint, 0)
             FROM computer_allowance_grants
            WHERE "organizationId" = $1 AND "createdAt" >= $2"#,
    )
    .bind(organization_id)
    .bind(since.naive_utc())
    .fetch_one(pool)
    .await?;
    Ok(cents)
}

/// The computer allowance plan (A1–A7), or `None` when
/// the deployment has no computer limit.
pub async fn sandbox_allowance_plan(
    pool: &PgPool,
    organization_id: &str,
    now: DateTime<Utc>,
) -> Result<Option<SandboxAllowancePlan>, AccountError> {
    if !model_credits_enabled(pool).await? {
        return Ok(None);
    }
    let inputs = plan_inputs(pool, organization_id).await?;
    let live = has_billing_access(inputs.status.as_deref());
    let (period_start, since) = allowance_period(
        live,
        inputs.period_starts_at,
        inputs.yearly,
        now,
    );
    let free = active_free_tier(
        inputs.mode.as_deref(),
        &inputs.free_tiers,
        inputs.status.as_deref(),
        now,
    );
    let tier = free.map(|(held, _)| held).or_else(|| {
        byok_tier_of(
            inputs.mode.as_deref(),
            inputs.status.as_deref(),
            inputs.byok_tier_text.as_deref(),
            inputs.byok_price_cents,
        )
    });
    let credit_share = |cents: i64| (cents * CREDITS_SANDBOX_ALLOWANCE_PERCENT) / 100;
    let trialing = inputs.status.as_deref() == Some("trialing");
    let monthly_credits = inputs.credit_amount_cents.filter(|cents| *cents != 0);
    if !trialing && tier.is_none() && monthly_credits.is_none() {
        // Granted credit without a monthly plan: its
        // share is one pool, spent since the first grant.
        if let Some((granted_cents, granted_since)) =
            granted_credit_pool(pool, organization_id).await?
        {
            // Grants from a paid plan's earlier periods
            // already reset; its last period's still count.
            let last_period = match (inputs.period_starts_at, inputs.yearly) {
                (Some(start), true) => Some(latest_monthly_anniversary(
                    start,
                    match inputs.period_ends_at {
                        Some(end) if end < now => end,
                        _ => now,
                    },
                )),
                (Some(start), false) => Some(start),
                (None, _) => None,
            };
            let extra_since = match last_period {
                Some(last) if last > granted_since => last,
                _ => granted_since,
            };
            let extra_cents = granted_allowance_cents(pool, organization_id, extra_since).await?;
            return Ok(Some(SandboxAllowancePlan {
                limit_cents: credit_share(granted_cents) + extra_cents,
                extra_cents,
                since: granted_since,
                resets_at: None,
            }));
        }
    }
    let base_cents = if trialing {
        if inputs.cancel_at_period_end {
            0
        } else {
            TRIAL_SANDBOX_ALLOWANCE_CENTS
        }
    } else {
        match tier {
            Some(held) => byok_tier_terms(held).computer_allowance_cents,
            None => credit_share(inputs.credit_amount_cents.unwrap_or(0)),
        }
    };
    let extra_cents = granted_allowance_cents(pool, organization_id, since).await?;
    let limit_cents = base_cents + extra_cents;
    let period_end = if live { inputs.period_ends_at } else { None };
    let next_anniversary = match period_start {
        Some(start) if inputs.yearly => Some(monthly_anniversary(
            start,
            months_between(start, since) + 1,
        )),
        _ => None,
    };
    let reset = match period_start {
        Some(_) => next_anniversary.or(period_end),
        None => Some(next_month_start(now)),
    };
    let free_ends_first = match free {
        Some((_, expires)) => reset.is_some_and(|at| expires <= at),
        None => false,
    };
    let resets_at = match reset {
        None => None,
        Some(at)
            if base_cents <= 0
                || (tier.is_none() && !live)
                || trialing
                || at <= now
                || free_ends_first
                || (live && period_end.is_some_and(|end| end <= now))
                || (live && inputs.cancel_at_period_end) =>
        {
            None
        }
        Some(at) => Some(at),
    };
    Ok(Some(SandboxAllowancePlan {
        limit_cents,
        extra_cents,
        since,
        resets_at,
    }))
}

/// The speech allowance plan (A8), or `None` when the
/// deployment never limits speech.
pub async fn speech_allowance_plan(
    pool: &PgPool,
    organization_id: &str,
    now: DateTime<Utc>,
) -> Result<Option<SpeechAllowancePlan>, AccountError> {
    if !model_credits_enabled(pool).await? {
        return Ok(None);
    }
    let inputs = plan_inputs(pool, organization_id).await?;
    let live = has_billing_access(inputs.status.as_deref());
    let (_, since) = allowance_period(live, inputs.period_starts_at, inputs.yearly, now);
    // A paid tier counts only while its subscription is
    // live; a lapsed one pays for nothing (mode forced
    // away, as in TS).
    let tier = byok_tier_of(
        None,
        inputs.status.as_deref(),
        inputs.byok_tier_text.as_deref(),
        inputs.byok_price_cents,
    );
    let free = active_free_tier(
        inputs.mode.as_deref(),
        &inputs.free_tiers,
        inputs.status.as_deref(),
        now,
    );
    let ended = inputs.period_ends_at.is_some_and(|end| end <= now);
    let trialing = inputs.status.as_deref() == Some("trialing");
    let monthly_price = |held: ByokTier| byok_tier_terms(held).monthly_price_cents.unwrap_or(0);
    let plan_cents = match free {
        Some((held, _)) => monthly_price(held),
        None if !live || ended || (trialing && inputs.cancel_at_period_end) => 0,
        None if trialing => monthly_price(ByokTier::Standard),
        None => match tier {
            Some(held) => monthly_price(held),
            None => inputs.credit_amount_cents.unwrap_or(0),
        },
    };
    // One cent is 10,000 micros, so a percent of it is 100.
    let share = |cents: i64| cents * SPEECH_ALLOWANCE_PERCENT * 100;
    if plan_cents == 0
        && !trialing
        && let Some((granted_cents, granted_since)) =
            granted_credit_pool(pool, organization_id).await?
    {
        return Ok(Some(SpeechAllowancePlan {
            limit_micros: share(granted_cents),
            since: granted_since,
        }));
    }
    Ok(Some(SpeechAllowancePlan {
        limit_micros: share(plan_cents),
        since,
    }))
}

const RUN_WINDOW: &str = r#"SELECT r."computerId", r.kind, r.size, r."ownConnection",
       EXTRACT(EPOCH FROM (
         LEAST(COALESCE(r."endedAt", $3::timestamp(3)), $3::timestamp(3))
         - GREATEST(r."startedAt", $2::timestamp(3))
       )) AS seconds
  FROM computer_runs r
  JOIN spaces s ON s.id = r."spaceId"
 WHERE s."organizationId" = $1
   AND r."startedAt" < $3::timestamp(3)
   AND (r."endedAt" IS NULL OR r."endedAt" > $2::timestamp(3))"#;

/// A10: hours the organization's computers ran between
/// `since` and `now`, by kind, size, and own connection.
/// A run still open counts up to `now`.
pub async fn sandbox_run_hours(
    pool: &PgPool,
    organization_id: &str,
    since: DateTime<Utc>,
    now: DateTime<Utc>,
) -> Result<Vec<SandboxRunHours>, AccountError> {
    let sql = format!(
        r#"SELECT kind, size, "ownConnection", SUM(seconds)::float8 / 3600 AS hours
             FROM ({RUN_WINDOW}) AS runs
            GROUP BY kind, size, "ownConnection""#
    );
    let rows = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(organization_id)
        .bind(since.naive_utc())
        .bind(now.naive_utc())
        .fetch_all(pool)
        .await?;
    let mut out = Vec::with_capacity(rows.len());
    for row in &rows {
        out.push(SandboxRunHours {
            kind: row.try_get("kind")?,
            size: row.try_get("size")?,
            own_connection: row.try_get("ownConnection")?,
            hours: row.try_get("hours")?,
        });
    }
    Ok(out)
}

/// A10 by computer (C1).
pub async fn sandbox_run_hours_by_computer(
    pool: &PgPool,
    organization_id: &str,
    since: DateTime<Utc>,
    now: DateTime<Utc>,
) -> Result<Vec<SandboxRunHoursByComputer>, AccountError> {
    let sql = format!(
        r#"SELECT "computerId", kind, size, "ownConnection",
                  SUM(seconds)::float8 / 3600 AS hours
             FROM ({RUN_WINDOW}) AS runs
            GROUP BY "computerId", kind, size, "ownConnection""#
    );
    let rows = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(organization_id)
        .bind(since.naive_utc())
        .bind(now.naive_utc())
        .fetch_all(pool)
        .await?;
    let mut out = Vec::with_capacity(rows.len());
    for row in &rows {
        out.push(SandboxRunHoursByComputer {
            computer_id: row.try_get("computerId")?,
            kind: row.try_get("kind")?,
            size: row.try_get("size")?,
            own_connection: row.try_get("ownConnection")?,
            hours: row.try_get("hours")?,
        });
    }
    Ok(out)
}

/// Operator-only: extra computer allowance for the
/// organization's current period, kept in the journal.
pub async fn grant_computer_allowance(
    pool: &PgPool,
    organization_id: &str,
    amount_cents: i64,
) -> Result<(), AccountError> {
    if !(1..=1_000_000).contains(&amount_cents) {
        return Err(AccountError::Message(
            "Extra allowance must be between 1 cent and $10,000".to_owned(),
        ));
    }
    let mut tx = pool.begin().await?;
    let inserted = sqlx::query(
        r#"INSERT INTO computer_allowance_grants (id, "organizationId", "amountCents")
           VALUES ('grant_' || gen_random_uuid(), $1, $2)
           RETURNING id"#,
    )
    .bind(organization_id)
    .bind(amount_cents as i32)
    .fetch_one(&mut *tx)
    .await?;
    let grant_id: String = inserted.try_get("id")?;
    sqlx::query(
        r#"INSERT INTO billing_audit_events (source, kind, "organizationId", details)
           VALUES ($1, 'computer_allowance_granted', $2, $3)"#,
    )
    .bind(format!("computer-allowance:{grant_id}"))
    .bind(organization_id)
    .bind(serde_json::json!({ "amountCents": amount_cents, "by": "operator" }))
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(())
}
