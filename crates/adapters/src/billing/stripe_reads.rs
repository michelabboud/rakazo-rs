//! The Stripe provider's read side (BIL-6): price,
//! subscription snapshots, credit purchases, plan payments,
//! first payment, and the customer behind a payment. TS
//! source:
//! `packages/adapters/src/providers/billing/stripe/stripe-billing.ts`.
//! Writes land in BIL-7; until then they answer
//! `Unsupported` through the trait defaults.

use std::collections::HashMap;
use std::fmt;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use chrono::{DateTime, Utc};
use serde::Deserialize;
use serde_json::{Value, json};

use rakazo_contracts::billing::{BillingCancellationReason, ByokInterval, ByokTier};

use super::stripe_client::{HttpMethod, StripeClient, Sleeper, encode_stripe_form, encode_uri_component};
use super::BillingInvoiceRefund;
use super::{
    BillingByokCheckoutRequest, BillingByokPlanChange, BillingCheckoutRequest,
    BillingCreditCheckoutRequest, BillingCreditPurchase, BillingDescriptor, BillingError,
    BillingFuture, BillingInterval, BillingPlanPayment, BillingPrice, BillingProvider,
    BillingSubscriptionSnapshot, BillingSubscriptionStatus, HttpTransport, WebhookOutcome,
    credit_amount_cents, parse_stripe_webhook,
};

/// The clock the webhook tolerance reads (unix epoch
/// milliseconds, TS `Date.now`).
pub type NowFn = Arc<dyn Fn() -> i64 + Send + Sync>;

fn default_now() -> NowFn {
    Arc::new(|| {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis() as i64)
            .unwrap_or(0)
    })
}

/// Stripe credentials and injection points. The secret
/// keys live only in the client (and the webhook secret
/// here); `Debug` prints neither.
pub struct StripeBillingConfig {
    pub secret_key: String,
    pub webhook_secret: String,
    pub price_id: Option<String>,
    pub api_base: Option<String>,
    pub transport: Option<Arc<dyn HttpTransport>>,
    pub sleep: Option<Sleeper>,
    pub now: Option<NowFn>,
}

impl fmt::Debug for StripeBillingConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("StripeBillingConfig")
            .field("secret_key", &"[redacted]")
            .field("webhook_secret", &"[redacted]")
            .field("price_id", &self.price_id)
            .field("api_base", &self.api_base)
            .finish_non_exhaustive()
    }
}

impl StripeBillingConfig {
    pub fn new(secret_key: String, webhook_secret: String) -> Self {
        StripeBillingConfig {
            secret_key,
            webhook_secret,
            price_id: None,
            api_base: None,
            transport: None,
            sleep: None,
            now: None,
        }
    }
}

/// H9: configuration from the three settings, each trimmed.
/// None set → no provider; one of the first two missing →
/// the partially-configured error naming them; the price id
/// is optional.
pub fn billing_config_from_env(
    secret_key: Option<&str>,
    webhook_secret: Option<&str>,
    price_id: Option<&str>,
) -> Result<Option<StripeBillingConfig>, BillingError> {
    fn trimmed(value: Option<&str>) -> Option<&str> {
        value.map(str::trim).filter(|v| !v.is_empty())
    }
    let secret = trimmed(secret_key);
    let webhook = trimmed(webhook_secret);
    let price = trimmed(price_id);
    if secret.is_none() && webhook.is_none() && price.is_none() {
        return Ok(None);
    }
    let mut missing: Vec<&str> = Vec::new();
    if secret.is_none() {
        missing.push("STRIPE_SECRET_KEY");
    }
    if webhook.is_none() {
        missing.push("STRIPE_WEBHOOK_SECRET");
    }
    if !missing.is_empty() {
        return Err(BillingError::Message(format!(
            "Stripe billing is partially configured; set {}",
            missing.join(", ")
        )));
    }
    Ok(Some(StripeBillingConfig {
        secret_key: secret.expect("present").to_owned(),
        webhook_secret: webhook.expect("present").to_owned(),
        price_id: price.map(str::to_owned),
        api_base: None,
        transport: None,
        sleep: None,
        now: None,
    }))
}

/// The Stripe billing provider: reads and signed-event
/// parsing (BIL-6). `Debug` prints neither secret.
pub struct StripeBillingProvider {
    pub(super) client: StripeClient,
    webhook_secret: String,
    pub(super) price_id: Option<String>,
    now: NowFn,
    /// W14: lookup keys already resolved this process.
    pub(super) recurring_prices: std::sync::Mutex<std::collections::HashMap<String, String>>,
}

impl fmt::Debug for StripeBillingProvider {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("StripeBillingProvider")
            .field("client", &self.client)
            .field("webhook_secret", &"[redacted]")
            .field("price_id", &self.price_id)
            .finish()
    }
}

impl StripeBillingProvider {
    pub fn new(config: StripeBillingConfig) -> Self {
        let now = config.now.unwrap_or_else(default_now);
        StripeBillingProvider {
            client: StripeClient::new(
                config.secret_key,
                config.api_base,
                config.transport,
                config.sleep,
            ),
            webhook_secret: config.webhook_secret,
            price_id: config.price_id,
            now,
            recurring_prices: std::sync::Mutex::new(std::collections::HashMap::new()),
        }
    }

    pub fn from_env(
        secret_key: Option<&str>,
        webhook_secret: Option<&str>,
        price_id: Option<&str>,
    ) -> Result<Option<Self>, BillingError> {
        Ok(billing_config_from_env(secret_key, webhook_secret, price_id)?.map(Self::new))
    }

    async fn get_price(&self) -> Result<BillingPrice, BillingError> {
        let Some(price_id) = &self.price_id else {
            return Err(BillingError::Message(
                "Legacy subscription price is not configured".to_owned(),
            ));
        };
        let wire: PriceWire = parse_wire(
            self.client
                .request(
                    HttpMethod::Get,
                    &format!("/v1/prices/{}", encode_uri_component(price_id)),
                    None,
                    None,
                )
                .await?,
        )?;
        Ok(BillingPrice {
            amount: wire.unit_amount,
            currency: wire.currency,
            interval: wire.recurring.interval,
            interval_count: wire.recurring.interval_count,
        })
    }

    async fn get_customer_subscription(
        &self,
        customer_id: String,
    ) -> Result<Option<BillingSubscriptionSnapshot>, BillingError> {
        let Some((subscription, status)) =
            pick_subscription(&self.list_live_subscriptions(&customer_id).await?)
        else {
            return Ok(None);
        };
        let mut snapshot = to_snapshot(&subscription, status)?;
        if snapshot.paid_at.is_none() && !status.grants_access() {
            // One that stopped billing may have paid for
            // earlier periods before its latest charge failed.
            if let Some(paid_at) = self.first_payment_at(subscription.id.clone()).await? {
                snapshot.paid_at = Some(paid_at);
            }
        }
        Ok(Some(snapshot))
    }

    async fn first_payment_at(
        &self,
        subscription_id: String,
    ) -> Result<Option<DateTime<Utc>>, BillingError> {
        let path = format!(
            "/v1/invoices?subscription={}&status=paid",
            encode_uri_component(&subscription_id)
        );
        let invoices: Vec<FirstPaymentInvoiceWire> = self.list_pages(&path).await?;
        let earliest = invoices
            .iter()
            .filter(|invoice| invoice.total.unwrap_or(0) > 0)
            .filter_map(|invoice| {
                invoice
                    .status_transitions
                    .as_ref()
                    .and_then(|transitions| transitions.paid_at)
            })
            .min();
        Ok(earliest.and_then(|secs| from_seconds(Some(secs))))
    }

    /// Deleting a customer cancels its subscriptions, so a
    /// deleted one has none left (R2 tolerant variant).
    pub(super) async fn list_live_subscriptions(
        &self,
        customer_id: &str,
    ) -> Result<Vec<SubscriptionWire>, BillingError> {
        match self.list_subscriptions(customer_id).await {
            Err(BillingError::CustomerNotFound) => Ok(Vec::new()),
            other => other,
        }
    }

    pub(super) async fn list_subscriptions(
        &self,
        customer_id: &str,
    ) -> Result<Vec<SubscriptionWire>, BillingError> {
        let mut all: Vec<SubscriptionWire> = Vec::new();
        let mut starting_after: Option<String> = None;
        loop {
            let mut params = json!({
                "customer": customer_id,
                "status": "all",
                "limit": 100,
                "expand": ["data.default_payment_method", "data.latest_invoice"],
            });
            if let Some(after) = &starting_after {
                params["starting_after"] = Value::String(after.clone());
            }
            let query = encode_stripe_form(&params);
            let page: PageWire = parse_wire(
                self.client
                    .request(
                        HttpMethod::Get,
                        &format!("/v1/subscriptions?{query}"),
                        None,
                        None,
                    )
                    .await?,
            )?;
            let mut last_id: Option<String> = None;
            for row in page.data {
                let subscription: SubscriptionWire = parse_wire(row)?;
                last_id = Some(subscription.id.clone());
                all.push(subscription);
            }
            match last_id {
                Some(id) if page.has_more => starting_after = Some(id),
                _ => return Ok(all),
            }
        }
    }

    /// Every page of a list endpoint (H8): `limit=100`,
    /// `starting_after=<last id>`, until `has_more` is false
    /// or a page is empty. Each row must carry an id.
    pub(super) async fn list_pages<T: serde::de::DeserializeOwned>(
        &self,
        path: &str,
    ) -> Result<Vec<T>, BillingError> {
        let mut rows: Vec<T> = Vec::new();
        let mut starting_after: Option<String> = None;
        loop {
            let mut params = json!({ "limit": 100 });
            if let Some(after) = &starting_after {
                params["starting_after"] = Value::String(after.clone());
            }
            let query = encode_stripe_form(&params);
            let separator = if path.contains('?') { '&' } else { '?' };
            let page: PageWire = parse_wire(
                self.client
                    .request(
                        HttpMethod::Get,
                        &format!("{path}{separator}{query}"),
                        None,
                        None,
                    )
                    .await?,
            )?;
            let mut last_id: Option<String> = None;
            for row in page.data {
                let id = row
                    .get("id")
                    .and_then(Value::as_str)
                    .filter(|id| !id.is_empty())
                    .ok_or_else(BillingError::invalid_response)?;
                last_id = Some(id.to_owned());
                rows.push(parse_wire(row)?);
            }
            match last_id {
                Some(id) if page.has_more => starting_after = Some(id),
                _ => return Ok(rows),
            }
        }
    }
}

pub(super) fn parse_wire<T: serde::de::DeserializeOwned>(value: Value) -> Result<T, BillingError> {
    T::deserialize(value).map_err(|_| BillingError::invalid_response())
}

pub(super) fn from_seconds(value: Option<i64>) -> Option<DateTime<Utc>> {
    value.and_then(|secs| DateTime::from_timestamp(secs, 0))
}

pub(super) fn iso_string(millis: i64) -> String {
    DateTime::from_timestamp_millis(millis)
        .map(|dt| dt.format("%Y-%m-%dT%H:%M:%S%.3fZ").to_string())
        .unwrap_or_default()
}

/// Stripe statuses collapse onto the neutral set;
/// `incomplete_expired` is terminal (R3).
pub fn map_stripe_subscription_status(status: &str) -> BillingSubscriptionStatus {
    match status {
        "trialing" => BillingSubscriptionStatus::Trialing,
        "active" => BillingSubscriptionStatus::Active,
        "past_due" => BillingSubscriptionStatus::PastDue,
        "incomplete" => BillingSubscriptionStatus::Incomplete,
        "unpaid" => BillingSubscriptionStatus::Unpaid,
        "paused" => BillingSubscriptionStatus::Paused,
        _ => BillingSubscriptionStatus::Canceled,
    }
}

/// Which subscription counts (R4): newest (`created`) that
/// grants access, else newest that holds, else newest.
pub(super) fn pick_subscription(
    subscriptions: &[SubscriptionWire],
) -> Option<(SubscriptionWire, BillingSubscriptionStatus)> {
    let mut sorted: Vec<&SubscriptionWire> = subscriptions.iter().collect();
    sorted.sort_by_key(|subscription| std::cmp::Reverse(subscription.created));
    let chosen = sorted
        .iter()
        .find(|s| map_stripe_subscription_status(&s.status).grants_access())
        .or_else(|| sorted.iter().find(|s| map_stripe_subscription_status(&s.status).holds()))
        .or_else(|| sorted.first())?;
    Some((
        (*chosen).clone(),
        map_stripe_subscription_status(&chosen.status),
    ))
}

pub(super) const BYOK_PLAN_METADATA: &str = "rakazo_plan";
const BYOK_PRICE_KEY_PREFIX: &str = "rakazo_byok_";

pub(super) fn is_byok_plan(subscription: &SubscriptionWire) -> bool {
    subscription
        .metadata
        .as_ref()
        .and_then(|metadata| metadata.get(BYOK_PLAN_METADATA))
        .is_some_and(|value| value == "byok")
}

/// The tier named in an own-key price's lookup key; a key
/// without a known tier is `standard` (R7). TS
/// `byokTierOf`.
pub fn byok_tier_of(lookup_key: Option<&str>) -> ByokTier {
    let named = lookup_key
        .and_then(|key| key.strip_prefix(BYOK_PRICE_KEY_PREFIX))
        .and_then(|rest| rest.split('_').next());
    match named {
        Some("pro") => ByokTier::Pro,
        Some("max") => ByokTier::Max,
        Some("ultra") => ByokTier::Ultra,
        _ => ByokTier::Standard,
    }
}

fn cancellation_reason(
    feedback: Option<&str>,
) -> Option<BillingCancellationReason> {
    let feedback = feedback.filter(|text| !text.is_empty())?;
    Some(match feedback {
        "too_expensive" => BillingCancellationReason::TooExpensive,
        "missing_features" => BillingCancellationReason::MissingFeatures,
        "switched_service" => BillingCancellationReason::SwitchedService,
        "unused" => BillingCancellationReason::Unused,
        "customer_service" => BillingCancellationReason::CustomerService,
        "too_complex" => BillingCancellationReason::TooComplex,
        "low_quality" => BillingCancellationReason::LowQuality,
        "other" => BillingCancellationReason::Other,
        _ => BillingCancellationReason::Other,
    })
}

pub(super) fn subscription_credit_amount(subscription: &SubscriptionWire) -> Option<i64> {
    let value = subscription
        .metadata
        .as_ref()
        .and_then(|metadata| metadata.get("rakazo_credit_cents"))?;
    credit_amount_cents(Some(value))
}

pub(super) fn to_snapshot(
    subscription: &SubscriptionWire,
    status: BillingSubscriptionStatus,
) -> Result<BillingSubscriptionSnapshot, BillingError> {
    let item = subscription
        .items
        .data
        .first()
        .ok_or_else(|| BillingError::Message("Stripe subscription has no items".to_owned()))?;
    let fingerprint = match &subscription.default_payment_method {
        Some(PaymentMethodWire::Expanded { card }) => card
            .as_ref()
            .and_then(|card| card.fingerprint.as_deref())
            .filter(|fingerprint| !fingerprint.is_empty())
            .map(str::to_owned),
        _ => None,
    };
    let reason = cancellation_reason(
        subscription
            .cancellation_details
            .as_ref()
            .and_then(|details| details.feedback.as_deref()),
    );
    let comment = subscription
        .cancellation_details
        .as_ref()
        .and_then(|details| details.comment.as_deref())
        .map(str::trim)
        .filter(|comment| !comment.is_empty())
        .map(str::to_owned);
    // By its total, so an invoice settled from the
    // customer's balance counts and a free one does not (R6).
    let paid_at = match &subscription.latest_invoice {
        Some(LatestInvoiceWire::Expanded(invoice))
            if invoice.status.as_deref() == Some("paid") && invoice.total.unwrap_or(0) > 0 =>
        {
            from_seconds(
                invoice
                    .status_transitions
                    .as_ref()
                    .and_then(|transitions| transitions.paid_at),
            )
        }
        _ => None,
    };
    let byok = is_byok_plan(subscription);
    Ok(BillingSubscriptionSnapshot {
        credit_amount_cents: subscription_credit_amount(subscription),
        subscription_id: subscription.id.clone(),
        subscription_item_id: item.id.clone(),
        price_id: item.price.id.clone(),
        status,
        seats: item.quantity.unwrap_or(1),
        trial_ends_at: from_seconds(subscription.trial_end),
        current_period_starts_at: from_seconds(
            item.current_period_start.or(subscription.current_period_start),
        ),
        current_period_ends_at: from_seconds(
            item.current_period_end.or(subscription.current_period_end),
        ),
        cancel_at_period_end: subscription.cancel_at_period_end.unwrap_or(false)
            || subscription.cancel_at.is_some(),
        ended_at: from_seconds(subscription.ended_at),
        paid_at,
        byok_plan: byok.then_some(true),
        byok_price_cents: if byok {
            item.price
                .unit_amount
                .map(|unit| unit.saturating_mul(item.quantity.unwrap_or(1)))
        } else {
            None
        },
        byok_interval: byok.then(|| {
            if item.price.recurring.as_ref().is_some_and(|r| r.interval == "year") {
                ByokInterval::Year
            } else {
                ByokInterval::Month
            }
        }),
        byok_tier: byok.then(|| byok_tier_of(item.price.lookup_key.as_deref())),
        card_fingerprint: fingerprint,
        cancellation_reason: reason,
        cancellation_comment: comment,
    })
}

#[derive(Deserialize)]
struct PriceWire {
    unit_amount: i64,
    currency: String,
    recurring: RecurringWire,
}

#[derive(Deserialize)]
struct RecurringWire {
    interval: BillingInterval,
    interval_count: i64,
}

#[derive(Deserialize)]
struct PageWire {
    data: Vec<Value>,
    has_more: bool,
}

#[derive(Clone, Deserialize)]
pub(super) struct SubscriptionWire {
    pub(super) id: String,
    pub(super) status: String,
    #[serde(default)]
    pub(super) metadata: Option<HashMap<String, String>>,
    pub(super) created: i64,
    #[serde(default)]
    pub(super) trial_end: Option<i64>,
    #[serde(default)]
    pub(super) current_period_start: Option<i64>,
    #[serde(default)]
    pub(super) current_period_end: Option<i64>,
    #[serde(default)]
    pub(super) cancel_at_period_end: Option<bool>,
    #[serde(default)]
    pub(super) cancel_at: Option<i64>,
    #[serde(default)]
    pub(super) ended_at: Option<i64>,
    #[serde(default)]
    pub(super) cancellation_details: Option<CancellationDetailsWire>,
    #[serde(default)]
    pub(super) default_payment_method: Option<PaymentMethodWire>,
    #[serde(default)]
    pub(super) latest_invoice: Option<LatestInvoiceWire>,
    pub(super) items: ItemsWire,
}

#[derive(Clone, Deserialize)]
pub(super) struct CancellationDetailsWire {
    #[serde(default)]
    pub(super) feedback: Option<String>,
    #[serde(default)]
    pub(super) comment: Option<String>,
}

#[derive(Clone, Deserialize)]
#[serde(untagged)]
#[allow(dead_code)] // the id arm only discriminates the union
pub(super) enum PaymentMethodWire {
    Id(String),
    Expanded {
        #[serde(default)]
        card: Option<CardWire>,
    },
}

#[derive(Clone, Deserialize)]
pub(super) struct CardWire {
    #[serde(default)]
    pub(super) fingerprint: Option<String>,
}

#[derive(Clone, Deserialize)]
#[serde(untagged)]
#[allow(dead_code)] // the id arm only discriminates the union
pub(super) enum LatestInvoiceWire {
    Id(String),
    Expanded(InvoiceSummaryWire),
}

#[derive(Clone, Deserialize)]
pub(super) struct InvoiceSummaryWire {
    #[serde(default)]
    status: Option<String>,
    #[serde(default)]
    total: Option<i64>,
    #[serde(default)]
    status_transitions: Option<StatusTransitionsWire>,
}

#[derive(Clone, Deserialize)]
pub(super) struct StatusTransitionsWire {
    #[serde(default)]
    pub(super) paid_at: Option<i64>,
}

#[derive(Clone, Deserialize)]
pub(super) struct ItemsWire {
    pub(super) data: Vec<ItemWire>,
}

#[derive(Clone, Deserialize)]
pub(super) struct ItemWire {
    pub(super) id: String,
    #[serde(default)]
    pub(super) quantity: Option<i64>,
    #[serde(default)]
    pub(super) current_period_start: Option<i64>,
    #[serde(default)]
    pub(super) current_period_end: Option<i64>,
    pub(super) price: PriceRefWire,
}

#[derive(Clone, Deserialize)]
pub(super) struct PriceRefWire {
    pub(super) id: String,
    #[serde(default)]
    #[allow(dead_code)]
    pub(super) product: Option<String>,
    #[serde(default)]
    pub(super) lookup_key: Option<String>,
    #[serde(default)]
    pub(super) unit_amount: Option<i64>,
    #[serde(default)]
    pub(super) recurring: Option<ItemRecurringWire>,
}

#[derive(Clone, Deserialize)]
pub(super) struct ItemRecurringWire {
    pub(super) interval: String,
    #[serde(default)]
    #[allow(dead_code)]
    pub(super) interval_count: Option<i64>,
}

#[derive(Deserialize)]
struct FirstPaymentInvoiceWire {
    #[serde(default)]
    total: Option<i64>,
    #[serde(default)]
    status_transitions: Option<StatusTransitionsWire>,
}

impl StripeBillingProvider {
    async fn customer_for_payment(
        &self,
        payment_id: String,
    ) -> Result<Option<String>, BillingError> {
        let wire: ChargeCustomerWire = parse_wire(
            self.client
                .request(
                    HttpMethod::Get,
                    &format!(
                        "/v1/charges/{}",
                        encode_uri_component(&payment_id)
                    ),
                    None,
                    None,
                )
                .await?,
        )?;
        Ok(match wire.customer {
            Some(CustomerRefWire::Id(id)) => Some(id),
            Some(CustomerRefWire::Expanded { id }) => Some(id),
            None => None,
        })
    }
}

#[derive(Deserialize)]
struct ChargeCustomerWire {
    customer: Option<CustomerRefWire>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum CustomerRefWire {
    Id(String),
    Expanded { id: String },
}

impl BillingProvider for StripeBillingProvider {
    fn describe(&self) -> BillingDescriptor {
        BillingDescriptor {
            id: "stripe".to_owned(),
            contract_version: "1".to_owned(),
            adapter_version: "0.1.0".to_owned(),
            capabilities: super::BillingCapabilities {
                trials: true,
                portal: true,
                model_credits: Some(true),
            },
        }
    }

    fn get_price<'a>(&'a self) -> BillingFuture<'a, BillingPrice> {
        Box::pin(self.get_price())
    }

    fn list_credit_purchases<'a>(
        &'a self,
        customer_id: String,
    ) -> BillingFuture<'a, Vec<BillingCreditPurchase>> {
        Box::pin(self.list_credit_purchases(customer_id))
    }

    fn list_plan_payments<'a>(
        &'a self,
        customer_id: String,
        since: DateTime<Utc>,
    ) -> BillingFuture<'a, Vec<BillingPlanPayment>> {
        Box::pin(self.list_plan_payments(customer_id, since))
    }

    fn refund_invoice<'a>(
        &'a self,
        customer_id: String,
        reference: Option<String>,
        confirm: bool,
        amount_minor: Option<i64>,
    ) -> BillingFuture<'a, Option<BillingInvoiceRefund>> {
        Box::pin(super::stripe_invoice_refund::refund_invoice(
            self,
            customer_id,
            reference,
            confirm,
            amount_minor,
        ))
    }

    fn get_customer_subscription<'a>(
        &'a self,
        customer_id: String,
    ) -> BillingFuture<'a, Option<BillingSubscriptionSnapshot>> {
        Box::pin(self.get_customer_subscription(customer_id))
    }

    fn first_payment_at<'a>(
        &'a self,
        subscription_id: String,
    ) -> BillingFuture<'a, Option<DateTime<Utc>>> {
        Box::pin(self.first_payment_at(subscription_id))
    }

    fn parse_webhook(&self, raw_body: &[u8], signature_header: Option<&str>) -> WebhookOutcome {
        parse_stripe_webhook(&self.webhook_secret, raw_body, signature_header, (self.now)())
    }

    fn customer_for_payment<'a>(
        &'a self,
        payment_id: String,
    ) -> BillingFuture<'a, Option<String>> {
        Box::pin(self.customer_for_payment(payment_id))
    }

    fn create_customer<'a>(
        &'a self,
        email: String,
        organization_id: String,
    ) -> BillingFuture<'a, String> {
        Box::pin(self.create_customer(email, organization_id))
    }

    fn create_checkout<'a>(
        &'a self,
        input: BillingCheckoutRequest,
    ) -> BillingFuture<'a, (String, String)> {
        Box::pin(self.create_checkout(input))
    }

    fn create_credit_checkout<'a>(
        &'a self,
        input: BillingCreditCheckoutRequest,
    ) -> BillingFuture<'a, (String, String)> {
        Box::pin(self.create_credit_checkout(input))
    }

    fn set_monthly_credits<'a>(
        &'a self,
        customer_id: String,
        amount_cents: i64,
    ) -> BillingFuture<'a, ()> {
        Box::pin(self.set_monthly_credits(customer_id, amount_cents))
    }

    fn create_byok_checkout<'a>(
        &'a self,
        input: BillingByokCheckoutRequest,
    ) -> BillingFuture<'a, (String, String)> {
        Box::pin(self.create_byok_checkout(input))
    }

    fn change_byok_plan<'a>(
        &'a self,
        customer_id: String,
        subscription_id: String,
        change: BillingByokPlanChange,
    ) -> BillingFuture<'a, bool> {
        Box::pin(self.change_byok_plan(customer_id, subscription_id, change))
    }

    fn end_trial<'a>(&'a self, customer_id: String) -> BillingFuture<'a, ()> {
        Box::pin(self.end_trial(customer_id))
    }

    fn end_byok_plans<'a>(&'a self, customer_id: String) -> BillingFuture<'a, ()> {
        Box::pin(self.end_byok_plans(customer_id))
    }

    fn update_seats<'a>(&'a self, customer_id: String, seats: i64) -> BillingFuture<'a, ()> {
        Box::pin(self.update_seats(customer_id, seats))
    }

    fn cancel_customer_subscriptions<'a>(
        &'a self,
        customer_id: String,
    ) -> BillingFuture<'a, ()> {
        Box::pin(self.cancel_customer_subscriptions(customer_id))
    }

    fn grant_balance_credit<'a>(
        &'a self,
        customer_id: String,
        amount_cents: i64,
        reference: String,
    ) -> BillingFuture<'a, ()> {
        Box::pin(self.grant_balance_credit(customer_id, amount_cents, reference))
    }

    fn create_portal<'a>(
        &'a self,
        customer_id: String,
        return_url: String,
    ) -> BillingFuture<'a, String> {
        Box::pin(self.create_portal(customer_id, return_url))
    }

    fn expire_checkout<'a>(&'a self, id: String) -> BillingFuture<'a, ()> {
        Box::pin(async move { self.expire_checkout(&id).await })
    }

    fn expire_open_checkouts<'a>(
        &'a self,
        customer_id: String,
    ) -> BillingFuture<'a, ()> {
        Box::pin(async move { self.expire_open_checkouts(&customer_id).await })
    }
}
