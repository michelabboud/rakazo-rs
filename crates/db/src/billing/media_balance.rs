//! The media balance (BIL-10, A9): the period plan, the
//! charged sum, and the generations still running that
//! hold their price from submission. TS roots:
//! `packages/db/src/billing/sandbox-allowance.ts`
//! (`mediaAllowancePlan`),
//! `packages/db/src/billing/media-charges.ts`, and
//! `packages/adapters/src/media/media-queued.ts`.

use chrono::{DateTime, Duration, Utc};
use sqlx::{PgPool, Row};

use rakazo_contracts::billing::MEDIA_ALLOWANCE_CENTS;

use super::access::{active_free_tier, has_billing_access};
use super::allowance::{byok_tier_of, plan_inputs};
use super::allowance_period::allowance_period;
use super::deployment::model_credits_enabled;
use super::media_charge::media_charged_micros;
use super::AccountError;

/// A video still polling holds its price this long
/// (TS `MEDIA_POLL_DEADLINE_MS`).
pub const MEDIA_POLL_DEADLINE_MS: i64 = 60 * 60_000;
/// An image still submitting holds its price this long.
const IMAGE_HOLD_MS: i64 = 10 * 60_000;
/// The external-effect kind of a media job.
pub const MEDIA_JOB_KIND: &str = "media_generation_job";

/// What the organization may spend on hosted media
/// this period, in micros, when the period began, and
/// whether it is a trial.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct MediaAllowancePlan {
    pub limit_micros: i64,
    pub since: DateTime<Utc>,
    pub trial: bool,
}

/// The organization's media balance this period in
/// micros, with generations still running counted at
/// their saved price.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct MediaBalance {
    pub limit_micros: i64,
    pub used_micros: i64,
    pub trial: bool,
}

/// A9: the media plan, or `None` when the deployment
/// never meters media.
pub async fn media_allowance_plan(
    pool: &PgPool,
    organization_id: &str,
    now: DateTime<Utc>,
) -> Result<Option<MediaAllowancePlan>, AccountError> {
    if !model_credits_enabled(pool).await? {
        return Ok(None);
    }
    let inputs = plan_inputs(pool, organization_id).await?;
    let live = has_billing_access(inputs.status.as_deref());
    let (_, since) = allowance_period(live, inputs.period_starts_at, inputs.yearly, now);
    let trial = inputs.status.as_deref() == Some("trialing");
    let ended = inputs.period_ends_at.is_some_and(|end| end <= now);
    let tier = byok_tier_of(
        None,
        inputs.status.as_deref(),
        inputs.byok_tier_text.as_deref(),
        inputs.byok_price_cents,
    );
    let credits = inputs.credit_amount_cents.filter(|cents| *cents != 0);
    let paid = live && !ended && !trial && (tier.is_some() || credits.is_some());
    let free = active_free_tier(
        inputs.mode.as_deref(),
        &inputs.free_tiers,
        inputs.status.as_deref(),
        now,
    );
    // One cent is 10,000 micros.
    let limit_micros = if paid || free.is_some() {
        MEDIA_ALLOWANCE_CENTS * 10_000
    } else {
        0
    };
    Ok(Some(MediaAllowancePlan {
        limit_micros,
        since,
        trial,
    }))
}

/// The price a generation saved when it was submitted
/// (TS `savedMediaCharge`): `request.charge`.
fn saved_media_charge(request: &serde_json::Value) -> Option<(String, i64)> {
    let charge = request.get("charge")?;
    let organization_id = charge.get("organizationId")?.as_str()?;
    let micros = charge.get("micros")?.as_i64()?;
    if micros <= 0 {
        return None;
    }
    Some((organization_id.to_owned(), micros))
}

/// An image hold being checked (TS `HeldImage`): only holds
/// made before it count — its own included, later ones not — so
/// images started together go through in submission order.
#[derive(Clone, Debug, PartialEq)]
pub struct HeldImage {
    pub id: String,
    pub created_at: DateTime<Utc>,
}

/// What the organization's generations still in flight
/// will charge once they complete: videos polling
/// within the poll deadline and images submitting
/// within ten minutes, each without its charge yet. With
/// `held_by`, image holds after that hold do not count.
pub async fn queued_media_micros(
    pool: &PgPool,
    organization_id: &str,
    now: DateTime<Utc>,
    held_by: Option<&HeldImage>,
) -> Result<i64, AccountError> {
    let video_since = (now - Duration::milliseconds(MEDIA_POLL_DEADLINE_MS)).naive_utc();
    let image_since = (now - Duration::milliseconds(IMAGE_HOLD_MS)).naive_utc();
    let held_at = held_by.map(|held| held.created_at);
    let held_id = held_by.map(|held| held.id.as_str());
    let rows = sqlx::query(
        r#"SELECT e.id, e.request
             FROM external_effects e
             JOIN spaces s ON s.id = e."spaceId"
            WHERE e.kind = $3 AND s."organizationId" = $1
              AND (
                (e.request ->> 'tool' = 'generate_video'
                 AND e.status IN ('media_pending', 'media_polling')
                 AND e."createdAt" >= $2)
                OR
                (e.request ->> 'tool' = 'generate_image'
                 AND e.status = 'media_submitting'
                 AND e."createdAt" >= $4
                 AND ($5::timestamptz IS NULL
                      OR e."createdAt" < $5
                      OR (e."createdAt" = $5 AND e.id <= $6)))
              )"#,
    )
    .bind(organization_id)
    .bind(video_since)
    .bind(MEDIA_JOB_KIND)
    .bind(image_since)
    .bind(held_at)
    .bind(held_id)
    .fetch_all(pool)
    .await?;
    if rows.is_empty() {
        return Ok(0);
    }
    let mut jobs: Vec<(String, serde_json::Value)> = Vec::with_capacity(rows.len());
    for row in &rows {
        jobs.push((row.try_get("id")?, row.try_get("request")?));
    }
    let sources: Vec<String> = jobs.iter().map(|(id, _)| format!("media:{id}")).collect();
    let charged_rows = sqlx::query(
        r#"SELECT source FROM media_charges WHERE source = ANY($1)"#,
    )
    .bind(&sources)
    .fetch_all(pool)
    .await?;
    let done: std::collections::HashSet<String> = charged_rows
        .iter()
        .map(|row| row.try_get::<String, _>("source"))
        .collect::<Result<_, _>>()?;
    let mut micros: i64 = 0;
    for (id, request) in &jobs {
        if done.contains(&format!("media:{id}")) {
            continue;
        }
        if let Some((owner, price)) = saved_media_charge(request)
            && owner == organization_id
        {
            micros += price;
        }
    }
    Ok(micros)
}

/// A9: charged since the period began plus queued.
pub async fn media_balance(
    pool: &PgPool,
    organization_id: &str,
    now: DateTime<Utc>,
    held_by: Option<&HeldImage>,
) -> Result<Option<MediaBalance>, AccountError> {
    let Some(plan) = media_allowance_plan(pool, organization_id, now).await? else {
        return Ok(None);
    };
    let charged = media_charged_micros(pool, organization_id, plan.since).await?;
    let queued = queued_media_micros(pool, organization_id, now, held_by).await?;
    Ok(Some(MediaBalance {
        limit_micros: plan.limit_micros,
        used_micros: charged + queued,
        trial: plan.trial,
    }))
}
