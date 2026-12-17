//! The Stripe provider's write side (BIL-7, W1–W20):
//! customers, checkout sessions, credit and own-key
//! plans, seats, cancellation, balance credits, and the
//! billing portal. TS source:
//! `packages/adapters/src/providers/billing/stripe/stripe-billing.ts`.

use std::collections::{HashMap, HashSet};

use serde::Deserialize;
use serde_json::{Value, json};

use rakazo_contracts::billing::{ByokInterval, ByokTier};

use super::stripe_client::{HttpMethod, encode_uri_component};
use super::stripe_reads::{
    BYOK_PLAN_METADATA, StripeBillingProvider, SubscriptionWire, byok_tier_of, is_byok_plan,
    map_stripe_subscription_status, parse_wire, subscription_credit_amount,
};
use super::{
    BillingByokCheckoutRequest, BillingByokPlanChange,  BillingCheckoutRequest,
    BillingCreditCheckoutRequest, BillingError, BillingSubscriptionStatus,
};

const MAX_SAFE_INTEGER: i64 = 9_007_199_254_740_991;

fn is_request_amount(cents: i64) -> bool {
    (1..=MAX_SAFE_INTEGER).contains(&cents)
}

fn checkout_from(value: Value) -> Result<(String, String), BillingError> {
    let id = value
        .get("id")
        .and_then(Value::as_str)
        .ok_or_else(BillingError::invalid_response)?;
    let url = value
        .get("url")
        .and_then(Value::as_str)
        .ok_or_else(BillingError::invalid_response)?;
    Ok((id.to_owned(), url.to_owned()))
}

/// W18: a 402 means the card was not charged; surface the
/// named error (settlement keeps the old plan).
fn rethrow_uncharged(error: BillingError) -> BillingError {
    match error {
        BillingError::Request { status: 402, .. } => BillingError::PaymentNotCompleted,
        other => other,
    }
}

impl StripeBillingProvider {
    /// W18: swallow an invalid-request failure only when
    /// a fresh read shows the subscription ended (or is
    /// gone); anything else propagates unchanged.
    async fn rethrow_unless_ended(
        &self,
        error: BillingError,
        customer_id: &str,
        subscription_id: &str,
    ) -> Result<(), BillingError> {
        let invalid_request = matches!(
            &error,
            BillingError::Request {
                error_type: Some(error_type),
                ..
            } if error_type == "invalid_request_error"
        );
        if !invalid_request {
            return Err(error);
        }
        let fresh = self
            .list_live_subscriptions(customer_id)
            .await?
            .into_iter()
            .find(|s| s.id == subscription_id);
        match fresh {
            Some(subscription)
                if map_stripe_subscription_status(&subscription.status)
                    != BillingSubscriptionStatus::Canceled =>
            {
                Err(error)
            }
            _ => Ok(()),
        }
    }

    /// W1: create the Stripe customer for an organization.
    pub(super) async fn create_customer(
        &self,
        email: String,
        organization_id: String,
    ) -> Result<String, BillingError> {
        #[derive(Deserialize)]
        struct CustomerWire {
            id: String,
        }
        let wire: CustomerWire = parse_wire(
            self.client
                .request(
                    HttpMethod::Post,
                    "/v1/customers",
                    Some(&json!({
                        "email": email,
                        "metadata": { "organization_id": organization_id },
                    })),
                    None,
                )
                .await?,
        )?;
        Ok(wire.id)
    }

    /// W2: expire every open checkout for the customer.
    /// Each pass expires only sessions not yet seen, so a
    /// session a concurrent writer keeps adding cannot
    /// spin this loop forever.
    pub(super) async fn expire_open_checkouts(
        &self,
        customer_id: &str,
    ) -> Result<(), BillingError> {
        #[derive(Deserialize)]
        struct SessionListWire {
            data: Vec<SessionWire>,
        }
        #[derive(Deserialize)]
        struct SessionWire {
            id: String,
        }
        let mut seen: HashSet<String> = HashSet::new();
        loop {
            let query_params = json!({
                "customer": customer_id,
                "status": "open",
                "limit": 100,
            });
            let query = super::stripe_client::encode_stripe_form(&query_params);
            let wire: SessionListWire = parse_wire(
                self.client
                    .request(
                        HttpMethod::Get,
                        &format!("/v1/checkout/sessions?{query}"),
                        None,
                        None,
                    )
                    .await?,
            )?;
            let fresh: Vec<String> = wire
                .data
                .into_iter()
                .map(|s| s.id)
                .filter(|id| seen.insert(id.clone()))
                .collect();
            if fresh.is_empty() {
                return Ok(());
            }
            for id in &fresh {
                self.expire_checkout(id).await?;
            }
        }
    }

    pub(super) async fn expire_checkout(&self, id: &str) -> Result<(), BillingError> {
        match self
            .client
            .request(
                HttpMethod::Post,
                &format!(
                    "/v1/checkout/sessions/{}/expire",
                    encode_uri_component(id)
                ),
                None,
                None,
            )
            .await
        {
            Ok(_) => Ok(()),
            Err(BillingError::Request {
                error_type: Some(error_type),
                ..
            }) if error_type == "invalid_request_error" => Ok(()),
            Err(error) => Err(error),
        }
    }

    /// W3/W4/W5: the legacy seat checkout. Refuses when a
    /// subscription already holds (W4).
    pub(super) async fn create_checkout(
        &self,
        input: BillingCheckoutRequest,
    ) -> Result<(String, String), BillingError> {
        let Some(price_id) = &self.price_id else {
            return Err(BillingError::Message(
                "Legacy subscription price is not configured".to_owned(),
            ));
        };
        self.expire_open_checkouts(&input.customer_id).await?;
        let live = self.list_subscriptions(&input.customer_id).await?;
        if live
            .iter()
            .any(|s| map_stripe_subscription_status(&s.status).holds())
        {
            return Err(BillingError::CheckoutCompleted);
        }
        let mut subscription_data = json!({ "billing_mode": { "type": "classic" } });
        if let Some(trial_days) = input.trial_days {
            subscription_data["trial_period_days"] = json!(trial_days);
        }
        let value = self
            .client
            .request(
                HttpMethod::Post,
                "/v1/checkout/sessions",
                Some(&json!({
                    "mode": "subscription",
                    "customer": input.customer_id,
                    "line_items": [{ "price": price_id, "quantity": input.seats }],
                    "payment_method_collection": "always",
                    "allow_promotion_codes": true,
                    "subscription_data": subscription_data,
                    "success_url": input.success_url,
                    "cancel_url": input.cancel_url,
                })),
                None,
            )
            .await?;
        checkout_from(value)
    }

    /// W6: a credits checkout (monthly plan or one-off
    /// payment). Monthly refuses when a non-own-key
    /// subscription already holds.
    pub(super) async fn create_credit_checkout(
        &self,
        input: BillingCreditCheckoutRequest,
    ) -> Result<(String, String), BillingError> {
        if !is_request_amount(input.amount_cents) {
            return Err(BillingError::Message("Invalid credit amount".to_owned()));
        }
        if input.monthly {
            self.expire_open_checkouts(&input.customer_id).await?;
            let live = self.list_subscriptions(&input.customer_id).await?;
            if live.iter().any(|s| {
                !is_byok_plan(s) && map_stripe_subscription_status(&s.status).holds()
            }) {
                return Err(BillingError::CheckoutCompleted);
            }
        }
        let metadata = json!({ "rakazo_credit_cents": input.amount_cents.to_string() });
        let line_item = if input.monthly {
            json!({
                "quantity": 1,
                "price": self.monthly_credits_price(input.amount_cents).await?,
            })
        } else {
            json!({
                "quantity": 1,
                "price_data": {
                    "currency": "usd",
                    "unit_amount": input.amount_cents,
                    "product_data": { "name": "Rakazo model credits" },
                },
            })
        };
        let mut body = json!({
            "customer": input.customer_id,
            "mode": if input.monthly { "subscription" } else { "payment" },
            "allowed_payment_method_types": ["card"],
            "payment_method_options": { "card": { "request_three_d_secure": "any" } },
            "adaptive_pricing": { "enabled": false },
            "line_items": [line_item],
            "metadata": metadata.clone(),
            "success_url": input.success_url,
            "cancel_url": input.cancel_url,
        });
        if input.monthly {
            body["subscription_data"] = json!({
                "metadata": metadata,
                "billing_mode": { "type": "classic" },
            });
        } else {
            body["payment_intent_data"] = json!({ "metadata": metadata });
            body["invoice_creation"] = json!({ "enabled": true });
        }
        let value = self
            .client
            .request(HttpMethod::Post, "/v1/checkout/sessions", Some(&body), None)
            .await?;
        checkout_from(value)
    }

    /// W7: resize the monthly credits subscription.
    pub(super) async fn set_monthly_credits(
        &self,
        customer_id: String,
        amount_cents: i64,
    ) -> Result<(), BillingError> {
        if !is_request_amount(amount_cents) {
            return Err(BillingError::Message("Invalid credit amount".to_owned()));
        }
        let live = self.list_subscriptions(&customer_id).await?;
        let subscription = live.iter().find(|s| {
            subscription_credit_amount(s).is_some()
                && map_stripe_subscription_status(&s.status).holds()
        });
        let (Some(subscription), Some(item), Some(previous)) = (
            subscription,
            subscription.and_then(|s| s.items.data.first()),
            subscription.and_then(subscription_credit_amount),
        ) else {
            return Err(BillingError::NoMonthlyCredits);
        };
        if amount_cents == previous {
            return Ok(());
        }
        let price = self.monthly_credits_price(amount_cents).await?;
        self.client
            .request(
                HttpMethod::Post,
                &format!(
                    "/v1/subscriptions/{}",
                    encode_uri_component(&subscription.id)
                ),
                Some(&json!({
                    "items": [{ "id": item.id, "price": price, "quantity": 1 }],
                    "metadata": { "rakazo_credit_cents": amount_cents.to_string() },
                    "proration_behavior": if amount_cents > previous { "always_invoice" } else { "none" },
                    "payment_behavior": "error_if_incomplete",
                })),
                None,
            )
            .await
            .map_err(rethrow_uncharged)?;
        Ok(())
    }

    /// W9: an own-key checkout. Refuses while any
    /// subscription holds.
    pub(super) async fn create_byok_checkout(
        &self,
        input: BillingByokCheckoutRequest,
    ) -> Result<(String, String), BillingError> {
        self.expire_open_checkouts(&input.customer_id).await?;
        let live = self.list_subscriptions(&input.customer_id).await?;
        if live
            .iter()
            .any(|s| map_stripe_subscription_status(&s.status).holds())
        {
            return Err(BillingError::CheckoutCompleted);
        }
        let metadata = json!({ BYOK_PLAN_METADATA: "byok" });
        let interval = input.interval.unwrap_or(ByokInterval::Month);
        let tier = input.tier.unwrap_or(ByokTier::Standard);
        let price = self.byok_price(tier, interval, input.amount_cents).await?;
        let mut subscription_data = json!({
            "metadata": metadata.clone(),
            "billing_mode": { "type": "classic" },
        });
        if let Some(trial_days) = input.trial_days {
            subscription_data["trial_period_days"] = json!(trial_days);
        }
        let value = self
            .client
            .request(
                HttpMethod::Post,
                "/v1/checkout/sessions",
                Some(&json!({
                    "customer": input.customer_id,
                    "mode": "subscription",
                    "allowed_payment_method_types": ["card"],
                    "adaptive_pricing": { "enabled": false },
                    "allow_promotion_codes": true,
                    "line_items": [{ "quantity": 1, "price": price }],
                    "metadata": metadata,
                    "subscription_data": subscription_data,
                    "success_url": input.success_url,
                    "cancel_url": input.cancel_url,
                })),
                None,
            )
            .await?;
        checkout_from(value)
    }

    /// W10/W11: move a live own-key subscription to another
    /// plan; false when any precondition no longer holds.
    pub(super) async fn change_byok_plan(
        &self,
        customer_id: String,
        subscription_id: String,
        change: BillingByokPlanChange,
    ) -> Result<bool, BillingError> {
        let subscriptions = self.list_subscriptions(&customer_id).await?;
        let Some(subscription) = subscriptions.iter().find(|s| s.id == subscription_id) else {
            return Ok(false);
        };
        let Some(item) = subscription.items.data.first() else {
            return Ok(false);
        };
        let status = map_stripe_subscription_status(&subscription.status);
        let cancelling =
            subscription.cancel_at_period_end == Some(true) || subscription.cancel_at.is_some();
        let from_interval = match change.from.interval {
            ByokInterval::Month => "month",
            ByokInterval::Year => "year",
        };
        let holds =
            |s: &SubscriptionWire| map_stripe_subscription_status(&s.status).holds();
        let refused = !is_byok_plan(subscription)
            || if change.resume {
                status != BillingSubscriptionStatus::Trialing
            } else {
                status != BillingSubscriptionStatus::Active
                    && status != BillingSubscriptionStatus::Trialing
            }
            || cancelling != change.resume
            || subscription.items.data.len() != 1
            || item.quantity.unwrap_or(1) != 1
            || item
                .price
                .recurring
                .as_ref()
                .and_then(|r| r.interval_count)
                .unwrap_or(1)
                != 1
            || item
                .price
                .recurring
                .as_ref()
                .map(|r| r.interval.as_str())
                != Some(from_interval)
            || item.price.unit_amount != Some(change.from.amount_cents)
            || byok_tier_of(item.price.lookup_key.as_deref()) != change.from.tier
            || subscriptions.iter().any(|s| {
                s.id != subscription_id
                    && holds(s)
                    && subscription_credit_amount(s).is_some()
            });
        if refused {
            return Ok(false);
        }
        let price = self
            .byok_price(change.to.tier, change.to.interval, change.to.amount_cents)
            .await?;
        let mut body = json!({
            "items": [{ "id": item.id, "price": price, "quantity": 1 }],
            "proration_behavior": "always_invoice",
            "payment_behavior": "error_if_incomplete",
        });
        if change.resume {
            if subscription.cancel_at_period_end == Some(true) {
                body["cancel_at_period_end"] = json!(false);
            } else {
                body["cancel_at"] = json!("");
            }
        }
        self.client
            .request(
                HttpMethod::Post,
                &format!(
                    "/v1/subscriptions/{}",
                    encode_uri_component(&subscription_id)
                ),
                Some(&body),
                None,
            )
            .await
            .map_err(rethrow_uncharged)?;
        Ok(true)
    }

    /// W12: end the picked subscription's trial now.
    pub(super) async fn end_trial(&self, customer_id: String) -> Result<(), BillingError> {
        let live = self.list_live_subscriptions(&customer_id).await?;
        let Some((subscription, status)) =
            super::stripe_reads::pick_subscription(&live)
        else {
            return Ok(());
        };
        if status != BillingSubscriptionStatus::Trialing {
            return Ok(());
        }
        let snapshot = super::stripe_reads::to_snapshot(&subscription, status)?;
        if snapshot.cancel_at_period_end {
            return Ok(());
        }
        self.client
            .request(
                HttpMethod::Post,
                &format!(
                    "/v1/subscriptions/{}",
                    encode_uri_component(&subscription.id)
                ),
                Some(&json!({
                    "trial_end": "now",
                    "payment_behavior": "error_if_incomplete",
                })),
                None,
            )
            .await
            .map_err(rethrow_uncharged)?;
        Ok(())
    }

    /// W13: schedule every live own-key plan to end.
    pub(super) async fn end_byok_plans(&self, customer_id: String) -> Result<(), BillingError> {
        let live = self.list_live_subscriptions(&customer_id).await?;
        for subscription in &live {
            let cancelling = subscription.cancel_at_period_end == Some(true)
                || subscription.cancel_at.is_some();
            if !is_byok_plan(subscription)
                || cancelling
                || !map_stripe_subscription_status(&subscription.status).holds()
            {
                continue;
            }
            match self
                .client
                .request(
                    HttpMethod::Post,
                    &format!(
                        "/v1/subscriptions/{}",
                        encode_uri_component(&subscription.id)
                    ),
                    Some(&json!({ "cancel_at_period_end": true })),
                    None,
                )
                .await
            {
                Ok(_) => {}
                Err(error) => {
                    self.rethrow_unless_ended(error, &customer_id, &subscription.id)
                        .await?;
                }
            }
        }
        Ok(())
    }

    /// W16: resize the picked seat subscription.
    pub(super) async fn update_seats(
        &self,
        customer_id: String,
        seats: i64,
    ) -> Result<(), BillingError> {
        loop {
            let live = self.list_live_subscriptions(&customer_id).await?;
            let Some((subscription, status)) =
                super::stripe_reads::pick_subscription(&live)
            else {
                return Ok(());
            };
            if !status.holds() {
                return Ok(());
            }
            if subscription_credit_amount(&subscription).is_some()
                || is_byok_plan(&subscription)
            {
                return Ok(());
            }
            let Some(item) = subscription.items.data.first() else {
                return Ok(());
            };
            if item.quantity == Some(seats) {
                return Ok(());
            }
            match self
                .client
                .request(
                    HttpMethod::Post,
                    &format!(
                        "/v1/subscription_items/{}",
                        encode_uri_component(&item.id)
                    ),
                    Some(&json!({
                        "quantity": seats,
                        "proration_behavior": "create_prorations",
                    })),
                    None,
                )
                .await
            {
                Ok(_) => {}
                Err(error) => {
                    self.rethrow_unless_ended(error, &customer_id, &subscription.id)
                        .await?;
                }
            }
        }
    }

    /// W17: expire open checkouts, then cancel every
    /// non-canceled subscription.
    pub(super) async fn cancel_customer_subscriptions(
        &self,
        customer_id: String,
    ) -> Result<(), BillingError> {
        match self.expire_open_checkouts(&customer_id).await {
            Ok(()) => {}
            Err(BillingError::CustomerNotFound) => {}
            Err(error) => return Err(error),
        }
        let live = self.list_live_subscriptions(&customer_id).await?;
        for subscription in &live {
            if map_stripe_subscription_status(&subscription.status)
                == BillingSubscriptionStatus::Canceled
            {
                continue;
            }
            match self
                .client
                .request(
                    HttpMethod::Delete,
                    &format!(
                        "/v1/subscriptions/{}",
                        encode_uri_component(&subscription.id)
                    ),
                    None,
                    None,
                )
                .await
            {
                Ok(_) => {}
                Err(error) => {
                    self.rethrow_unless_ended(error, &customer_id, &subscription.id)
                        .await?;
                }
            }
        }
        Ok(())
    }

    /// W19: grant a balance credit once per reference.
    pub(super) async fn grant_balance_credit(
        &self,
        customer_id: String,
        amount_cents: i64,
        reference: String,
    ) -> Result<(), BillingError> {
        if !is_request_amount(amount_cents) {
            return Err(BillingError::Message(
                "Invalid balance credit".to_owned(),
            ));
        }
        #[derive(Deserialize)]
        struct BalanceTransactionWire {
            #[serde(default)]
            metadata: Option<HashMap<String, String>>,
        }
        let existing: Vec<BalanceTransactionWire> = self
            .list_pages(&format!(
                "/v1/customers/{}/balance_transactions",
                encode_uri_component(&customer_id)
            ))
            .await?;
        for transaction in &existing {
            if transaction
                .metadata
                .as_ref()
                .and_then(|m| m.get("rakazo_reference"))
                .is_some_and(|value| value == &reference)
            {
                return Ok(());
            }
        }
        self.client
            .request(
                HttpMethod::Post,
                &format!(
                    "/v1/customers/{}/balance_transactions",
                    encode_uri_component(&customer_id)
                ),
                Some(&json!({
                    "amount": -amount_cents,
                    "currency": "usd",
                    "description": "Referral reward",
                    "metadata": { "rakazo_reference": reference },
                })),
                Some(&format!("rakazo-balance-{reference}")),
            )
            .await?;
        Ok(())
    }

    /// W20: a billing-portal session URL.
    pub(super) async fn create_portal(
        &self,
        customer_id: String,
        return_url: String,
    ) -> Result<String, BillingError> {
        #[derive(Deserialize)]
        struct PortalWire {
            url: String,
        }
        let wire: PortalWire = parse_wire(
            self.client
                .request(
                    HttpMethod::Post,
                    "/v1/billing_portal/sessions",
                    Some(&json!({
                        "customer": customer_id,
                        "return_url": return_url,
                    })),
                    None,
                )
                .await?,
        )?;
        Ok(wire.url)
    }
}
