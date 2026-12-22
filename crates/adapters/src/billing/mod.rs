//! The billing provider contract (BIL-6, T1–T3): the async
//! trait every billing package uses, its provider-neutral
//! types, and its errors. TS sources:
//! `packages/adapter-kit/src/interfaces.ts`
//! (`BillingProvider`), `packages/adapter-kit/src/billing.ts`
//! (types), and
//! `packages/adapter-kit/src/billing-errors.ts` (errors).
//!
//! Methods return boxed futures without `async_trait`, as
//! the other adapter traits in this crate do. Optional
//! capabilities default to [`BillingError::Unsupported`];
//! `capabilities()` says which exist.

pub mod emulator;
pub mod partner_program;
pub mod stripe_client;
pub mod stripe_prices;
pub mod stripe_purchases;
pub mod stripe_invoice_refund;
pub mod stripe_reads;
pub mod stripe_webhook;
pub mod stripe_writes;

use std::fmt;
use std::future::Future;
use std::pin::Pin;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use rakazo_contracts::billing::{ByokInterval, ByokTier};

pub use stripe_client::{
    HttpMethod, HttpRequest, HttpResponse, HttpTransport, HttpTransportError, ReqwestTransport,
    StripeClient,
};
pub use stripe_reads::{StripeBillingConfig, StripeBillingProvider, billing_config_from_env};
pub use stripe_webhook::{WebhookOutcome, parse_stripe_webhook, sign_stripe_webhook};

/// One provider call as a boxed future (the adapters'
/// trait-object shape).
pub type BillingFuture<'a, T> =
    Pin<Box<dyn Future<Output = Result<T, BillingError>> + Send + 'a>>;

/// Provider errors carrying the TS texts (T3). `Request` is
/// TS `StripeRequestError` (`message`, `type`, `status`):
/// the message already reads `Stripe request failed
/// (<status>)[: <redacted message>]`.
#[derive(Debug, Clone, PartialEq)]
pub enum BillingError {
    /// `BillingCustomerNotFoundError` (`BILLING_CUSTOMER_NOT_FOUND`).
    CustomerNotFound,
    /// `BillingPaymentNotCompletedError`
    /// (`BILLING_PAYMENT_NOT_COMPLETED`).
    PaymentNotCompleted,
    /// `BillingCheckoutCompletedError`
    /// (`BILLING_CHECKOUT_COMPLETED`).
    CheckoutCompleted,
    /// `BillingNoMonthlyCreditsError`
    /// (`BILLING_NO_MONTHLY_CREDITS`).
    NoMonthlyCredits,
    /// A provider request failure with the vendor's type
    /// and HTTP status kept.
    Request {
        message: String,
        error_type: Option<String>,
        status: u16,
    },
    /// A plain refusal whose text is the whole error (the TS
    /// `new Error(...)` sites).
    Message(String),
    /// The request never got an answer (connection error or
    /// timeout); never retried, never carries the key.
    Transport(String),
    /// The optional capability this provider does not have.
    Unsupported,
}

impl BillingError {
    /// The TS error `code` for the four named errors.
    pub fn code(&self) -> Option<&'static str> {
        match self {
            BillingError::CustomerNotFound => Some("BILLING_CUSTOMER_NOT_FOUND"),
            BillingError::PaymentNotCompleted => Some("BILLING_PAYMENT_NOT_COMPLETED"),
            BillingError::CheckoutCompleted => Some("BILLING_CHECKOUT_COMPLETED"),
            BillingError::NoMonthlyCredits => Some("BILLING_NO_MONTHLY_CREDITS"),
            _ => None,
        }
    }

    /// Wrap a wire-parse failure the way TS zod failures
    /// surface to callers of the read paths.
    pub(crate) fn invalid_response() -> Self {
        BillingError::Message("Invalid Stripe response".to_owned())
    }
}

impl fmt::Display for BillingError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            BillingError::CustomerNotFound => {
                f.write_str("Billing customer no longer exists")
            }
            BillingError::PaymentNotCompleted => f.write_str("The card was not charged"),
            BillingError::CheckoutCompleted => {
                f.write_str("An earlier checkout has already completed")
            }
            BillingError::NoMonthlyCredits => {
                f.write_str("No monthly credit subscription")
            }
            BillingError::Request { message, .. } => f.write_str(message),
            BillingError::Message(message) | BillingError::Transport(message) => {
                f.write_str(message)
            }
            BillingError::Unsupported => f.write_str("billing operation not supported"),
        }
    }
}

impl std::error::Error for BillingError {}

/// What a provider can do (TS `describe()` capabilities).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BillingCapabilities {
    pub trials: bool,
    pub portal: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_credits: Option<bool>,
}

/// TS `AdapterDescriptor` as the billing providers describe
/// themselves.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BillingDescriptor {
    pub id: String,
    pub contract_version: String,
    pub adapter_version: String,
    pub capabilities: BillingCapabilities,
}

/// Provider-neutral subscription state (T2).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BillingSubscriptionStatus {
    Trialing,
    Active,
    Incomplete,
    PastDue,
    Unpaid,
    Paused,
    Canceled,
}

impl BillingSubscriptionStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            BillingSubscriptionStatus::Trialing => "trialing",
            BillingSubscriptionStatus::Active => "active",
            BillingSubscriptionStatus::Incomplete => "incomplete",
            BillingSubscriptionStatus::PastDue => "past_due",
            BillingSubscriptionStatus::Unpaid => "unpaid",
            BillingSubscriptionStatus::Paused => "paused",
            BillingSubscriptionStatus::Canceled => "canceled",
        }
    }

    /// Grants access now (trialing or active).
    pub fn grants_access(self) -> bool {
        matches!(
            self,
            BillingSubscriptionStatus::Trialing | BillingSubscriptionStatus::Active
        )
    }

    /// Grants access or resumes once paid, so another
    /// checkout would bill twice. TS
    /// `holdsBillingSubscription`.
    pub fn holds(self) -> bool {
        self.grants_access()
            || matches!(
                self,
                BillingSubscriptionStatus::PastDue
                    | BillingSubscriptionStatus::Unpaid
                    | BillingSubscriptionStatus::Paused
            )
    }
}

/// A recurring price's interval (TS `BillingPrice.interval`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum BillingInterval {
    Day,
    Week,
    Month,
    Year,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BillingPrice {
    /// Minor currency units, e.g. cents.
    pub amount: i64,
    pub currency: String,
    pub interval: BillingInterval,
    pub interval_count: i64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BillingCreditPurchase {
    /// Stable provider payment identity, including any
    /// subsequent refund adjustment.
    pub id: String,
    /// Paid net of refunds and lost disputes; a reduction
    /// is final.
    pub amount_cents: i64,
    /// Part of `amount_cents` an open payment dispute holds
    /// back; it returns if the dispute is won. Left out (in
    /// TS) when zero.
    pub disputed_cents: Option<i64>,
    /// Subscription service-period end (ISO text); absent
    /// for non-expiring top-ups.
    pub expires_at: Option<String>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct BillingPlanPayment {
    pub invoice_id: String,
    /// Paid before tax, in the currency's minor units.
    pub amount_cents: i64,
    /// Lowercase ISO 4217 code.
    pub currency: String,
    pub created_at: DateTime<Utc>,
    /// Every payment on it refunded in full, or lost to a
    /// dispute.
    pub reversed: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BillingRefundState {
    Refundable,
    Pending,
    Succeeded,
}

#[derive(Clone, Debug, PartialEq)]
pub struct BillingInvoiceRefund {
    pub invoice_id: String,
    /// The number on the customer's receipt; none when the
    /// provider gave the invoice none.
    pub invoice_number: Option<String>,
    /// When the invoice was created, as an ISO timestamp.
    pub created_at: String,
    /// The id the provider's credit purchases list the
    /// invoice's payment under; read on a preview.
    pub credit_purchase_id: String,
    pub amount_minor: i64,
    pub currency: String,
    pub state: BillingRefundState,
    pub refund_id: Option<String>,
    /// What the refund returns, once there is one; it can
    /// be less than the charge.
    pub refunded_minor: Option<i64>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BillingCreditCheckoutRequest {
    pub customer_id: String,
    pub amount_cents: i64,
    pub monthly: bool,
    pub success_url: String,
    pub cancel_url: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BillingByokCheckoutRequest {
    pub customer_id: String,
    pub amount_cents: i64,
    /// How often `amount_cents` bills; monthly when omitted.
    pub interval: Option<ByokInterval>,
    /// Standard when omitted.
    pub tier: Option<ByokTier>,
    /// Omitted when the customer has already used its trial.
    pub trial_days: Option<i64>,
    pub success_url: String,
    pub cancel_url: String,
}

/// One own-key plan: its tier, how often it bills, and what
/// it bills each period.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BillingByokPlan {
    pub tier: ByokTier,
    pub interval: ByokInterval,
    pub amount_cents: i64,
}

/// `changeByokPlan`'s change argument.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BillingByokPlanChange {
    pub from: BillingByokPlan,
    pub to: BillingByokPlan,
    pub resume: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BillingCheckoutRequest {
    pub customer_id: String,
    pub seats: i64,
    /// Omitted when the customer has already used its trial.
    pub trial_days: Option<i64>,
    pub success_url: String,
    pub cancel_url: String,
}

/// Full subscription state for one billing customer,
/// re-fetched from the provider on every sync.
#[derive(Clone, Debug, PartialEq)]
pub struct BillingSubscriptionSnapshot {
    pub credit_amount_cents: Option<i64>,
    pub subscription_id: String,
    pub subscription_item_id: String,
    pub price_id: String,
    pub status: BillingSubscriptionStatus,
    pub seats: i64,
    pub trial_ends_at: Option<DateTime<Utc>>,
    /// Start of the period being billed, or of the trial
    /// while one runs.
    pub current_period_starts_at: Option<DateTime<Utc>>,
    pub current_period_ends_at: Option<DateTime<Utc>>,
    pub cancel_at_period_end: bool,
    pub ended_at: Option<DateTime<Utc>>,
    /// When the latest invoice was settled, if it billed
    /// anything: a trial's free invoice is no payment. For a
    /// subscription that no longer grants access, its first
    /// paid invoice counts too.
    pub paid_at: Option<DateTime<Utc>>,
    /// The flat own-key plan, which grants access without
    /// credits.
    pub byok_plan: Option<bool>,
    /// What the own-key plan bills each period, which stays
    /// at the price it was bought at.
    pub byok_price_cents: Option<i64>,
    /// The own-key plan's billing period.
    pub byok_interval: Option<ByokInterval>,
    /// The own-key plan's tier, which the provider reports
    /// with the plan.
    pub byok_tier: Option<ByokTier>,
    /// Stable identity of the subscription's card across
    /// customers, when the provider has one.
    pub card_fingerprint: Option<String>,
    pub cancellation_reason: Option<rakazo_contracts::billing::BillingCancellationReason>,
    pub cancellation_comment: Option<String>,
}

/// The provider every billing package uses (T1). The
/// methods Stripe implements in BIL-6 are the reads and the
/// signed-event parser; the writes land in BIL-7 and its
/// neighbours, with their defaults here returning
/// `Unsupported` until then.
pub trait BillingProvider: Send + Sync {
    /// Optional prepaid model usage capabilities; product
    /// code owns the balance ledger.
    fn create_credit_checkout<'a>(
        &'a self,
        input: BillingCreditCheckoutRequest,
    ) -> BillingFuture<'a, (String, String)> {
        let _ = input;
        Box::pin(async { Err(BillingError::Unsupported) })
    }

    fn list_credit_purchases<'a>(
        &'a self,
        customer_id: String,
    ) -> BillingFuture<'a, Vec<BillingCreditPurchase>> {
        let _ = customer_id;
        Box::pin(async { Err(BillingError::Unsupported) })
    }

    /// Paid own-key plan invoices created since `since`, the
    /// payments a referring partner earns on. Credits never
    /// count.
    fn list_plan_payments<'a>(
        &'a self,
        customer_id: String,
        since: DateTime<Utc>,
    ) -> BillingFuture<'a, Vec<BillingPlanPayment>> {
        let _ = (customer_id, since);
        Box::pin(async { Err(BillingError::Unsupported) })
    }

    /// Inspects or refunds the card payment for a
    /// customer-owned paid invoice, named by its number or
    /// id; without one, the newest paid invoice. Refunds
    /// `amount_minor`, or the whole charge.
    fn refund_invoice<'a>(
        &'a self,
        customer_id: String,
        invoice: Option<String>,
        confirm: bool,
        amount_minor: Option<i64>,
    ) -> BillingFuture<'a, Option<BillingInvoiceRefund>> {
        let _ = (customer_id, invoice, confirm, amount_minor);
        Box::pin(async { Err(BillingError::Unsupported) })
    }

    fn set_monthly_credits<'a>(
        &'a self,
        customer_id: String,
        amount_cents: i64,
    ) -> BillingFuture<'a, ()> {
        let _ = (customer_id, amount_cents);
        Box::pin(async { Err(BillingError::Unsupported) })
    }

    /// Flat monthly own-key plan: access without credits.
    fn create_byok_checkout<'a>(
        &'a self,
        input: BillingByokCheckoutRequest,
    ) -> BillingFuture<'a, (String, String)> {
        let _ = input;
        Box::pin(async { Err(BillingError::Unsupported) })
    }

    /// Ends the customer's running trial now and bills the
    /// first period; a no-op without one.
    fn end_trial<'a>(&'a self, customer_id: String) -> BillingFuture<'a, ()> {
        let _ = customer_id;
        Box::pin(async { Err(BillingError::Unsupported) })
    }

    /// Moves the customer's own-key subscription
    /// `subscription_id` from plan `from` to plan `to`,
    /// billing the prorated difference now. Returns false
    /// without charging when the move does not apply (see
    /// the TS doc comment).
    fn change_byok_plan<'a>(
        &'a self,
        customer_id: String,
        subscription_id: String,
        change: BillingByokPlanChange,
    ) -> BillingFuture<'a, bool> {
        let _ = (customer_id, subscription_id, change);
        Box::pin(async { Err(BillingError::Unsupported) })
    }

    /// Ends every live own-key plan at its period end.
    fn end_byok_plans<'a>(&'a self, customer_id: String) -> BillingFuture<'a, ()> {
        let _ = customer_id;
        Box::pin(async { Err(BillingError::Unsupported) })
    }

    /// Credits the customer's account; future invoices draw
    /// it down before charging. Idempotent per
    /// `reference_id`, so a retry after an unknown outcome
    /// never credits twice.
    fn grant_balance_credit<'a>(
        &'a self,
        customer_id: String,
        amount_cents: i64,
        reference_id: String,
    ) -> BillingFuture<'a, ()> {
        let _ = (customer_id, amount_cents, reference_id);
        Box::pin(async { Err(BillingError::Unsupported) })
    }

    fn describe(&self) -> BillingDescriptor;

    fn get_price<'a>(&'a self) -> BillingFuture<'a, BillingPrice>;

    fn create_customer<'a>(
        &'a self,
        email: String,
        organization_id: String,
    ) -> BillingFuture<'a, String> {
        let _ = (email, organization_id);
        Box::pin(async { Err(BillingError::Unsupported) })
    }

    fn create_checkout<'a>(
        &'a self,
        input: BillingCheckoutRequest,
    ) -> BillingFuture<'a, (String, String)> {
        let _ = input;
        Box::pin(async { Err(BillingError::Unsupported) })
    }

    /// Expires every open checkout session of the customer;
    /// resolves once none can be paid.
    fn expire_open_checkouts<'a>(&'a self, customer_id: String) -> BillingFuture<'a, ()> {
        let _ = customer_id;
        Box::pin(async { Err(BillingError::Unsupported) })
    }

    /// Expires checkout session `id` so it cannot be paid;
    /// a no-op once it is no longer open.
    fn expire_checkout<'a>(&'a self, id: String) -> BillingFuture<'a, ()> {
        let _ = id;
        Box::pin(async { Err(BillingError::Unsupported) })
    }

    fn create_portal<'a>(
        &'a self,
        customer_id: String,
        return_url: String,
    ) -> BillingFuture<'a, String> {
        let _ = (customer_id, return_url);
        Box::pin(async { Err(BillingError::Unsupported) })
    }

    /// Current subscription for the customer, preferring one
    /// that grants access.
    fn get_customer_subscription<'a>(
        &'a self,
        customer_id: String,
    ) -> BillingFuture<'a, Option<BillingSubscriptionSnapshot>>;

    /// The earliest positive paid invoice, for providers
    /// whose snapshot may show a later charge.
    fn first_payment_at<'a>(
        &'a self,
        subscription_id: String,
    ) -> BillingFuture<'a, Option<DateTime<Utc>>> {
        let _ = subscription_id;
        Box::pin(async { Err(BillingError::Unsupported) })
    }

    /// Sets seats on the customer's subscription; a no-op
    /// when none can still take updates.
    fn update_seats<'a>(
        &'a self,
        customer_id: String,
        seats: i64,
    ) -> BillingFuture<'a, ()> {
        let _ = (customer_id, seats);
        Box::pin(async { Err(BillingError::Unsupported) })
    }

    fn cancel_customer_subscriptions<'a>(
        &'a self,
        customer_id: String,
    ) -> BillingFuture<'a, ()> {
        let _ = customer_id;
        Box::pin(async { Err(BillingError::Unsupported) })
    }

    /// Verifies the signature over the raw body bytes.
    /// `NotAuthentic` means the request is not authentic; a
    /// payment outcome names the payment for
    /// `customer_for_payment`.
    fn parse_webhook(&self, raw_body: &[u8], signature_header: Option<&str>) -> WebhookOutcome;

    /// The customer a payment named by `parse_webhook`
    /// belongs to, or none when it has none.
    fn customer_for_payment<'a>(
        &'a self,
        payment_id: String,
    ) -> BillingFuture<'a, Option<String>>;
}

/// Amounts sold today (`is_request_amount`): checkout and
/// plan changes accept the offered amounts, plus $30 that
/// apps released before it was retired still offer.
pub fn is_request_amount(amount_cents: i64) -> bool {
    rakazo_contracts::billing::MODEL_CREDIT_AMOUNTS.contains(&amount_cents)
        || amount_cents == 3000
}

/// Amounts once sold (`is_held_amount`), retired ones
/// included; reads use this list, never the request list.
pub fn is_held_amount(amount_cents: i64) -> bool {
    rakazo_contracts::billing::MODEL_CREDIT_AMOUNTS.contains(&amount_cents)
        || rakazo_contracts::billing::RETIRED_MODEL_CREDIT_AMOUNTS.contains(&amount_cents)
}

/// The TS `creditAmount` helper: the metadata string as a
/// JS number, kept only when it is a held amount.
pub fn credit_amount_cents(value: Option<&str>) -> Option<i64> {
    let number = js_number(value?)?;
    if number.fract() != 0.0 || number < i64::MIN as f64 || number > i64::MAX as f64 {
        return None;
    }
    let amount = number as i64;
    is_held_amount(amount).then_some(amount)
}

/// JS `Number(string)`: whitespace trimmed, empty reads 0,
/// hex accepted, anything else NaN (→ `None` here).
fn js_number(value: &str) -> Option<f64> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return Some(0.0);
    }
    if let Some(hex) = trimmed
        .strip_prefix("0x")
        .or_else(|| trimmed.strip_prefix("0X"))
    {
        return i64::from_str_radix(hex, 16).ok().map(|n| n as f64);
    }
    match trimmed {
        "Infinity" | "+Infinity" => Some(f64::INFINITY),
        "-Infinity" => Some(f64::NEG_INFINITY),
        _ => trimmed.parse::<f64>().ok(),
    }
}
