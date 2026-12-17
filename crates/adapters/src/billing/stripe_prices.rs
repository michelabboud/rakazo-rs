//! Recurring prices the writes resolve by lookup key
//! (BIL-7, W14–W15): a per-process cache in front of
//! `GET /v1/prices`, creating the price when no active
//! USD match at amount and interval exists.

use serde::Deserialize;
use serde_json::json;

use rakazo_contracts::billing::{ByokInterval, ByokTier, byok_tier_terms};

use super::stripe_client::{HttpMethod, encode_stripe_form};
use super::stripe_reads::{StripeBillingProvider, parse_wire};
use super::BillingError;

#[derive(Deserialize)]
struct PriceListWire {
    data: Vec<CreatedPriceWire>,
}

#[derive(Deserialize)]
struct CreatedPriceId {
    id: String,
}

#[derive(Deserialize)]
struct CreatedPriceWire {
    id: String,
    #[serde(default)]
    unit_amount: Option<i64>,
    #[serde(default)]
    currency: Option<String>,
    #[serde(default)]
    product: Option<ProductWire>,
    #[serde(default)]
    recurring: Option<RecurringWire>,
}

#[derive(Deserialize)]
struct ProductWire {
    #[serde(default)]
    active: Option<bool>,
}

#[derive(Deserialize)]
struct RecurringWire {
    #[serde(default)]
    interval: Option<String>,
    #[serde(default)]
    interval_count: Option<i64>,
}

impl StripeBillingProvider {
    /// W14: resolve `lookup_key` to an active USD price
    /// at `amount_cents` for the interval, creating it
    /// (with the product name) when none matches. Cached
    /// per lookup key for this process.
    pub(super) async fn recurring_price(
        &self,
        lookup_key: &str,
        amount_cents: i64,
        product_name: &str,
        interval: &str,
    ) -> Result<String, BillingError> {
        if let Some(cached) = self
            .recurring_prices
            .lock()
            .unwrap()
            .get(lookup_key)
            .cloned()
        {
            return Ok(cached);
        }
        let params = json!({
            "active": true,
            "lookup_keys": [lookup_key],
            "expand": ["data.product"],
        });
        let query = encode_stripe_form(&params);
        let wire: PriceListWire = parse_wire(
            self.client
                .request(
                    HttpMethod::Get,
                    &format!("/v1/prices?{query}"),
                    None,
                    None,
                )
                .await?,
        )?;
        let existing = wire.data.into_iter().find(|price| {
            price.product.as_ref().is_some_and(|p| p.active == Some(true))
                && price.currency.as_deref() == Some("usd")
                && price.unit_amount == Some(amount_cents)
                && price.recurring.as_ref().is_some_and(|r| {
                    r.interval.as_deref() == Some(interval) && r.interval_count == Some(1)
                })
        });
        let id = match existing {
            Some(found) => found.id,
            None => {
                let created: CreatedPriceId = parse_wire(
                    self.client
                        .request(
                            HttpMethod::Post,
                            "/v1/prices",
                            Some(&json!({
                                "currency": "usd",
                                "unit_amount": amount_cents,
                                "recurring": { "interval": interval },
                                "product_data": { "name": product_name },
                                "lookup_key": lookup_key,
                                "transfer_lookup_key": true,
                            })),
                            None,
                        )
                        .await?,
                )?;
                created.id
            }
        };
        self.recurring_prices
            .lock()
            .unwrap()
            .insert(lookup_key.to_owned(), id.clone());
        Ok(id)
    }

    /// W15: the own-key plan price for a tier, interval,
    /// and amount. Standard's key names no tier.
    pub(super) async fn byok_price(
        &self,
        tier: ByokTier,
        interval: ByokInterval,
        amount_cents: i64,
    ) -> Result<String, BillingError> {
        let (key, name, wire_interval) = byok_price_key(tier, interval, amount_cents);
        self.recurring_price(&key, amount_cents, &name, wire_interval)
            .await
    }

    /// The monthly-credits price for an amount (W6/W7).
    pub(super) async fn monthly_credits_price(
        &self,
        amount_cents: i64,
    ) -> Result<String, BillingError> {
        self.recurring_price(
            &format!("rakazo_monthly_credits_{amount_cents}"),
            amount_cents,
            "Rakazo monthly model credits",
            "month",
        )
        .await
    }
}

/// W15 key and product name: `rakazo_byok_[tier_]monthly|yearly_<cents>`.
fn byok_price_key(tier: ByokTier, interval: ByokInterval, amount_cents: i64) -> (String, String, &'static str) {
    let (period, wire_interval) = match interval {
        ByokInterval::Month => ("monthly", "month"),
        ByokInterval::Year => ("yearly", "year"),
    };
    match tier {
        ByokTier::Standard => (
            format!("rakazo_byok_{period}_{amount_cents}"),
            "Rakazo own-key plan".to_owned(),
            wire_interval,
        ),
        tier => {
            let fragment = match tier {
                ByokTier::Pro => "pro",
                ByokTier::Max => "max",
                ByokTier::Ultra => "ultra",
                ByokTier::Standard => unreachable!(),
            };
            (
                format!("rakazo_byok_{fragment}_{period}_{amount_cents}"),
                format!(
                    "Rakazo own-key plan ({})",
                    byok_tier_terms(tier).name
                ),
                wire_interval,
            )
        }
    }
}
