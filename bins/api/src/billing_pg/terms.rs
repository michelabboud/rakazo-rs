//! Own-key plan terms (BIL-10, S5/S6/S8): the tier
//! offers, the subscribed price a subscriber keeps,
//! and trial availability. TS root:
//! `apps/api/src/billing/byok-terms.ts`.

use chrono::{DateTime, Utc};
use serde_json::{Value, json};

use rakazo_contracts::billing::{
    ByokInterval, ByokTier, SANDBOX_HOURLY_COST_MICROS, byok_tier_price_cents, byok_tier_terms,
    parse_computer_size, sandbox_allowance_hours,
};
use rakazo_db::billing::{BillingAccount, has_billing_access, needs_billing_portal};

/// S8: only the own-key plan has a trial — never when
/// an owner had one, the organization subscribed
/// before, or a free own-key period was given.
pub fn byok_trial_available(
    subscribed_at: Option<DateTime<Utc>>,
    byok_free_until: Option<DateTime<Utc>>,
    owner_had_trial: bool,
) -> bool {
    !owner_had_trial && subscribed_at.is_none() && byok_free_until.is_none()
}

/// The subscribed own-key price (interval, tier, cents)
/// while the subscription keeps access or portal
/// state (S5).
pub struct SubscribedByokPrice {
    pub cents: i64,
    pub interval: ByokInterval,
    pub tier: ByokTier,
}

pub fn subscribed_byok_price(account: Option<&BillingAccount>) -> Option<SubscribedByokPrice> {
    let account = account?;
    let cents = i64::from(account.byok_price_cents?);
    if !(has_billing_access(account.status.as_deref())
        || needs_billing_portal(account.status.as_deref()))
    {
        return None;
    }
    let interval = if account.byok_interval.as_deref() == Some("year") {
        ByokInterval::Year
    } else {
        ByokInterval::Month
    };
    let tier = account
        .byok_tier
        .as_deref()
        .and_then(tier_from_text)
        .unwrap_or(ByokTier::Standard);
    Some(SubscribedByokPrice {
        cents,
        interval,
        tier,
    })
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

fn tier_text(tier: ByokTier) -> &'static str {
    match tier {
        ByokTier::Standard => "standard",
        ByokTier::Pro => "pro",
        ByokTier::Max => "max",
        ByokTier::Ultra => "ultra",
    }
}

/// S6: the tiers on offer, in order; empty when the
/// own-key plan is free.
pub fn byok_tier_offers(size_choice: bool, hour_micros: Option<i64>) -> Vec<Value> {
    let hour_micros = hour_micros.unwrap_or(SANDBOX_HOURLY_COST_MICROS);
    let mut offers = Vec::new();
    for tier in [
        ByokTier::Standard,
        ByokTier::Pro,
        ByokTier::Max,
        ByokTier::Ultra,
    ] {
        let Some(monthly) = byok_tier_price_cents(tier, ByokInterval::Month) else {
            continue;
        };
        let terms = byok_tier_terms(tier);
        let mut offer = json!({
            "tier": tier_text(tier),
            "name": terms.name,
            "monthlyPriceCents": monthly,
            "annualPriceCents": byok_tier_price_cents(tier, ByokInterval::Year),
            "computerSize": terms.computer_size,
            "computerHours": sandbox_allowance_hours(terms.computer_allowance_cents, hour_micros),
        });
        if size_choice {
            offer["computerSizeChoice"] = json!(true);
        }
        offers.push(offer);
    }
    offers
}

/// The tier's offered computer size as a size value
/// (S6 offers carry the word; this keeps the parse in
/// one place for callers).
pub fn tier_computer_size(tier: ByokTier) -> Option<rakazo_contracts::computers::ComputerSize> {
    parse_computer_size(&byok_tier_terms(tier).computer_size)
}
