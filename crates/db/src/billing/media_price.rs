//! What a hosted generation will charge, or why it cannot be
//! submitted (BIL-14 M1–M4, M6). TS roots:
//! `priceMediaGeneration`, `mediaWithinAllowance` and
//! `hostedMediaWithinAllowance` in
//! `packages/adapters/src/media/media-usage.ts`, refusals in
//! `media-usage.prompt.ts`. Only the deployment's hosted
//! service is priced here; a member's own connection is never
//! priced, refused or charged (the caller decides that first).

use chrono::{DateTime, Utc};
use sqlx::{PgPool, Row};

use rakazo_contracts::billing::MEDIA_ALLOWANCE_CENTS;

use super::deployment::model_credits_enabled;
use super::media_balance::{HeldImage, media_balance};
use super::AccountError;

/// TS `MEDIA_REFUSALS.unavailable`.
pub const MEDIA_REFUSAL_UNAVAILABLE: &str = "Media generation is unavailable.";
/// TS `MEDIA_REFUSALS.trial`.
pub const MEDIA_REFUSAL_TRIAL: &str =
    "Image and video generation is unavailable during a trial. It starts with the paid plan.";
/// TS `MEDIA_REFUSALS.noPlan`.
pub const MEDIA_REFUSAL_NO_PLAN: &str =
    "Image and video generation needs a paid plan. The owner can subscribe in Billing.";

/// TS `MEDIA_REFUSALS.balance(kind)`.
pub fn media_refusal_balance(kind: MediaKind) -> String {
    format!(
        "Not enough media balance left this month for this {}.",
        kind.as_str()
    )
}

/// The kind of generation being priced.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MediaKind {
    Image,
    Video,
}

impl MediaKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            MediaKind::Image => "image",
            MediaKind::Video => "video",
        }
    }
}

/// The hosted service's per-generation prices in micros.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MediaPrices {
    pub image_micros: i64,
    pub video_micros: i64,
}

/// The outcome of a price check (TS `{charge} | {error}` plus the
/// nothing-to-charge case, where the charge is null).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PriceMediaOutcome {
    /// Charge this much to this organization when the file lands.
    Charge { organization_id: String, micros: i64 },
    /// Billing off, or the price is 0: nothing is metered.
    Free,
    /// Refused with TS's text for the bot to read.
    Refused(String),
}

/// M1: what one generation charges. An image costs its price
/// per picture sent in plus one made; a video its flat price.
pub fn media_price_micros(kind: MediaKind, prices: &MediaPrices, input_images: i64) -> i64 {
    match kind {
        MediaKind::Video => prices.video_micros,
        MediaKind::Image => prices.image_micros * (1 + input_images),
    }
}

/// M1/M2/M4: price one generation for a space. With `held_by`
/// (the second check, after the image's own hold row exists)
/// the balance left is compared with 0, not with the price:
/// the hold counting itself is how the price is charged
/// against the left already (BIL-14 trap).
pub async fn price_media(
    pool: &PgPool,
    space_id: &str,
    kind: MediaKind,
    prices: &MediaPrices,
    input_images: i64,
    held_by: Option<&HeldImage>,
    now: DateTime<Utc>,
) -> Result<PriceMediaOutcome, AccountError> {
    let micros = media_price_micros(kind, prices, input_images);
    if micros <= 0 {
        return Ok(PriceMediaOutcome::Free);
    }
    let org_row = sqlx::query(r#"SELECT "organizationId" FROM spaces WHERE id = $1"#)
        .bind(space_id)
        .fetch_optional(pool)
        .await?;
    let Some(org_row) = org_row else {
        return Ok(PriceMediaOutcome::Refused(
            MEDIA_REFUSAL_UNAVAILABLE.to_owned(),
        ));
    };
    let organization_id: String = org_row.try_get("organizationId")?;
    let Some(balance) = media_balance(pool, &organization_id, now, held_by).await? else {
        return Ok(PriceMediaOutcome::Free);
    };
    if balance.trial {
        return Ok(PriceMediaOutcome::Refused(MEDIA_REFUSAL_TRIAL.to_owned()));
    }
    if balance.limit_micros == 0 {
        return Ok(PriceMediaOutcome::Refused(MEDIA_REFUSAL_NO_PLAN.to_owned()));
    }
    let threshold = if held_by.is_some() { 0 } else { micros };
    if balance.limit_micros - balance.used_micros < threshold {
        return Ok(PriceMediaOutcome::Refused(media_refusal_balance(kind)));
    }
    Ok(PriceMediaOutcome::Charge {
        organization_id,
        micros,
    })
}

/// M6 first half (TS `mediaWithinAllowance`): a kind is offered
/// only when one generation costs at most one whole monthly
/// balance.
pub fn media_within_allowance(
    prices: &MediaPrices,
    images_capable: bool,
    video_capable: bool,
) -> (bool, bool) {
    let limit = MEDIA_ALLOWANCE_CENTS * 10_000;
    (
        images_capable && prices.image_micros <= limit,
        video_capable && prices.video_micros <= limit,
    )
}

/// M6 (TS `hostedMediaWithinAllowance`): with billing metering,
/// a kind whose price exceeds one monthly balance is not
/// offered at all, so a bot is never offered a tool every call
/// would refuse. Returns the (images, video) capabilities to offer.
pub async fn media_offer_capabilities(
    pool: &PgPool,
    prices: &MediaPrices,
    images_capable: bool,
    video_capable: bool,
) -> Result<(bool, bool), AccountError> {
    let fits = media_within_allowance(prices, images_capable, video_capable);
    let any_over = (images_capable && !fits.0) || (video_capable && !fits.1);
    if !any_over || !model_credits_enabled(pool).await? {
        return Ok((images_capable, video_capable));
    }
    Ok(fits)
}
