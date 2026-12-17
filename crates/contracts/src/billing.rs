//! TS source: packages/contracts/src/billing/billing.ts, usage.ts, payments.ts,
//! access-grants.ts, partner-click.ts, billing-rpc.ts.
//! `computerSize` mirrors packages/contracts/src/computers/computer.ts ComputerSizeSchema.

use std::collections::BTreeMap;

use serde::{Deserialize, Deserializer, Serialize};

use crate::ids::{Id, IsoDate};

/// Distinguishes explicit JSON `null` from an omitted field for `Option<Option<T>>`.
pub(crate) fn de_opt_nullable<'de, D, T>(deserializer: D) -> Result<Option<Option<T>>, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de>,
{
    let value = Option::<T>::deserialize(deserializer)?;
    Ok(Some(value))
}

pub const MODEL_CREDIT_AMOUNTS: [i64; 4] = [2000, 5000, 10000, 20000];
pub const RETIRED_MODEL_CREDIT_AMOUNTS: [i64; 3] = [1000, 3000, 50000];
pub const SANDBOX_HOURLY_COST_MICROS: i64 = 200_000;

/// The size/pricing helpers live with `ComputerSize`
/// (BIL-10); re-exported here with the billing numbers.
pub use crate::computers::{
    computer_size_text, computer_sizes_up_to, parse_computer_size, sandbox_size_hourly_cost_micros,
};
pub const TRIAL_SANDBOX_ALLOWANCE_CENTS: i64 = 100;
pub const CREDITS_SANDBOX_ALLOWANCE_PERCENT: i64 = 20;
pub const SPEECH_ALLOWANCE_PERCENT: i64 = 20;
pub const MEDIA_ALLOWANCE_CENTS: i64 = 100;
pub const INVITED_TRIAL_WEEKS: i64 = 2;
pub const TRIAL_DAYS: i64 = 7;
pub const DEFAULT_MONTHLY_CREDIT_AMOUNT: i64 = MODEL_CREDIT_AMOUNTS[0];
pub const MOBILE_BILLING_CALLBACK_URL: &str = "rakazo://billing";
pub const EXACT_BILLING_CALLBACK_URL: &str = "rakazo-exact://billing-checkout";
pub const SELF_HOST_URL: &str = "https://rakazo.com/docs/self-host";
pub const PARTNER_CLICK_COOKIE: &str = "rakazo_partner_click";
pub const MAX_SPENDING_LIMIT: i64 = 100_000_000;

pub fn plan_usage_multiple(amount_cents: i64) -> f64 {
    amount_cents as f64 / MODEL_CREDIT_AMOUNTS[0] as f64
}

/// Computer hours an allowance in cents buys at `hour_micros`.
pub fn sandbox_allowance_hours(allowance_cents: i64, hour_micros: i64) -> f64 {
    allowance_cents as f64 * 10_000.0 / hour_micros as f64
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ByokTier {
    Standard,
    Pro,
    Max,
    Ultra,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ByokInterval {
    Month,
    Year,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ByokTierTerms {
    pub name: String,
    pub monthly_price_cents: Option<i64>,
    pub annual_price_cents: Option<i64>,
    pub computer_allowance_cents: i64,
    pub computer_size: String,
}

/// billing.ts BYOK_TIERS table (name, prices, allowance, size), in tier order.
pub fn byok_tier_terms(tier: ByokTier) -> ByokTierTerms {
    let (name, monthly, annual, allowance, size) = match tier {
        ByokTier::Standard => ("Standard", Some(1500), Some(14400), 500, "standard"),
        ByokTier::Pro => ("Pro", Some(4900), Some(46800), 2000, "large"),
        ByokTier::Max => ("Max", Some(9900), Some(94800), 4000, "xlarge"),
        ByokTier::Ultra => ("Ultra", Some(19900), Some(190800), 12000, "xlarge"),
    };
    ByokTierTerms {
        name: name.to_owned(),
        monthly_price_cents: monthly,
        annual_price_cents: annual,
        computer_allowance_cents: allowance,
        computer_size: size.to_owned(),
    }
}

pub fn byok_tier_price_cents(tier: ByokTier, interval: ByokInterval) -> Option<i64> {
    let terms = byok_tier_terms(tier);
    let monthly = terms.monthly_price_cents?;
    Some(match interval {
        ByokInterval::Year => terms.annual_price_cents?,
        ByokInterval::Month => monthly,
    })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ByokPlanQuoteState {
    Active,
    Trialing,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ByokPlanQuote {
    pub tier: ByokTier,
    pub interval: ByokInterval,
    pub state: ByokPlanQuoteState,
    pub amount_cents: i64,
    pub next_amount_cents: i64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BillingClient {
    Mobile,
    Exact,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BillingCancellationReason {
    TooExpensive,
    MissingFeatures,
    SwitchedService,
    Unused,
    CustomerService,
    TooComplex,
    LowQuality,
    Other,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BillingFunding {
    Byok,
    Credits,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BillingState {
    None,
    Trialing,
    Active,
    PastDue,
    Incomplete,
    Unpaid,
    Paused,
    Canceled,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BillingPriceInterval {
    Day,
    Week,
    Month,
    Year,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BillingPrice {
    pub amount: i64,
    pub currency: String,
    pub interval: BillingPriceInterval,
    pub interval_count: i64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BillingPlanUsage {
    pub used_percent: f64,
    pub resets_at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub extra_usd: Option<f64>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ByokTierOffer {
    pub tier: ByokTier,
    pub name: String,
    pub monthly_price_cents: i64,
    pub annual_price_cents: Option<i64>,
    pub computer_size: String,
    pub computer_hours: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub computer_size_choice: Option<bool>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BillingMedia {
    pub left_cents: i64,
    pub limit_cents: i64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BillingReferral {
    pub url: String,
    pub rewards: i64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BillingStatus {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub funding: Option<BillingFunding>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub balance_usd: Option<f64>,
    #[serde(
        default,
        deserialize_with = "de_opt_nullable",
        skip_serializing_if = "Option::is_none"
    )]
    pub monthly_amount_cents: Option<Option<i64>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plan_usage: Option<BillingPlanUsage>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub can_change_monthly_credits: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub credit_purchases_enabled: Option<bool>,
    #[serde(
        default,
        deserialize_with = "de_opt_nullable",
        skip_serializing_if = "Option::is_none"
    )]
    pub byok_price_cents: Option<Option<i64>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub byok_interval: Option<ByokInterval>,
    #[serde(
        default,
        deserialize_with = "de_opt_nullable",
        skip_serializing_if = "Option::is_none"
    )]
    pub byok_annual_price_cents: Option<Option<i64>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub byok_tier: Option<ByokTier>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub can_change_byok_plan: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub can_end_trial: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub can_renew_byok_trial: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub byok_tiers: Option<Vec<ByokTierOffer>>,
    #[serde(
        default,
        deserialize_with = "de_opt_nullable",
        skip_serializing_if = "Option::is_none"
    )]
    pub byok_free_until: Option<Option<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub free_period_ended: Option<bool>,
    pub access: bool,
    pub can_manage: bool,
    pub trial_available: bool,
    pub trial_days: i64,
    pub state: BillingState,
    pub price: Option<BillingPrice>,
    pub seats: i64,
    pub trial_ends_at: Option<String>,
    pub current_period_ends_at: Option<String>,
    pub cancel_at_period_end: bool,
    pub has_customer: bool,
    #[serde(
        default,
        deserialize_with = "de_opt_nullable",
        skip_serializing_if = "Option::is_none"
    )]
    pub computer_hours_left: Option<Option<f64>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub standard_computer_hours: Option<bool>,
    #[serde(
        default,
        deserialize_with = "de_opt_nullable",
        skip_serializing_if = "Option::is_none"
    )]
    pub computer_hours_reset_at: Option<Option<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub media: Option<BillingMedia>,
    #[serde(
        default,
        deserialize_with = "de_opt_nullable",
        skip_serializing_if = "Option::is_none"
    )]
    pub referral: Option<Option<BillingReferral>>,
}

/// Hosted-model credit balance, or null for own-key-only members.
pub fn model_credits_usd(status: Option<&BillingStatus>) -> Option<f64> {
    let status = status?;
    let balance = status.balance_usd.unwrap_or(0.0);
    if status.funding == Some(BillingFunding::Credits) || balance > 0.0 {
        Some(balance)
    } else {
        None
    }
}

pub fn payment_overdue(status: &BillingStatus) -> bool {
    !status.access
        && status.has_customer
        && matches!(
            status.state,
            BillingState::PastDue | BillingState::Unpaid | BillingState::Paused
        )
}

pub fn is_cancelled_trial(status: &BillingStatus) -> bool {
    status.state == BillingState::Trialing && status.cancel_at_period_end
}

pub fn byok_yearly_savings_percent(monthly_cents: i64, annual_cents: i64) -> i64 {
    ((1.0 - annual_cents as f64 / (monthly_cents as f64 * 12.0)) * 100.0).round() as i64
}

/// access-grants.ts input (Zod defaults creditCents/freeMonths to 0).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AccessGrantInput {
    pub email: String,
    #[serde(default)]
    pub credit_cents: i64,
    #[serde(default)]
    pub free_months: i64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AccessGrantStatus {
    Pending,
    Applied,
    Revoked,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AccessGrant {
    pub id: Id,
    pub email: String,
    pub credit_cents: i64,
    pub free_months: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub byok_tier: Option<ByokTier>,
    pub created_by: Option<String>,
    pub status: AccessGrantStatus,
    pub created_at: String,
    pub applied_at: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CreditCodeSummary {
    pub code: String,
    pub url: String,
    pub credit_cents: i64,
    pub claims: i64,
    pub max_claims: Option<i64>,
}

/// partner-click.ts PartnerClickId.
pub type PartnerClickId = String;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum PaymentWalletStatus {
    Disconnected,
    Connecting {
        #[serde(rename = "verificationUrl")]
        verification_url: String,
        #[serde(rename = "userCode")]
        user_code: String,
        #[serde(rename = "expiresAt")]
        expires_at: IsoDate,
    },
    Connected {
        #[serde(rename = "connectedAt")]
        connected_at: IsoDate,
    },
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PurchaseRequestInput {
    pub merchant_name: String,
    pub merchant_url: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub merchant_account_id: Option<String>,
    pub amount: i64,
    pub currency: String,
    pub reason: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PurchaseIdInput {
    pub id: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PurchaseCardField {
    Number,
    Expiry,
    Cvc,
    PostalCode,
}

pub const PURCHASE_CARD_FIELDS: [PurchaseCardField; 4] = [
    PurchaseCardField::Number,
    PurchaseCardField::Expiry,
    PurchaseCardField::Cvc,
    PurchaseCardField::PostalCode,
];

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PaidRequestMethod {
    #[serde(rename = "GET")]
    Get,
    #[serde(rename = "POST")]
    Post,
    #[serde(rename = "PUT")]
    Put,
    #[serde(rename = "PATCH")]
    Patch_,
    #[serde(rename = "DELETE")]
    Delete,
}

/// PaidRequestInput: approved purchase reference, or a new paid request.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum PaidRequestInput {
    Purchase {
        purchase: String,
    },
    New {
        url: String,
        #[serde(default = "default_paid_method")]
        method: PaidRequestMethod,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        headers: Option<BTreeMap<String, String>>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        body: Option<String>,
        reason: String,
    },
}

fn default_paid_method() -> PaidRequestMethod {
    PaidRequestMethod::Get
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SpendingCurrency {
    Usd,
    Eur,
    Gbp,
    Ils,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SpendingPeriod {
    Day,
    Week,
    Month,
    #[serde(rename = "none")]
    None_,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SpendingLimit {
    pub amount: i64,
    pub currency: SpendingCurrency,
    pub period: SpendingPeriod,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SpendingStatus {
    pub limit: Option<SpendingLimit>,
    pub spent: i64,
    pub shown: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SpendingPayment {
    pub id: String,
    pub site: String,
    pub amount: i64,
    pub currency: String,
    pub bot_name: Option<String>,
    pub created_at: IsoDate,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UsageOperationKind {
    Answer,
    Setup,
    Retrieval,
    Subagent,
    Compaction,
    Image,
    Video,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UsageRecord {
    pub id: Id,
    pub bot_id: Option<Id>,
    pub run_id: Option<Id>,
    pub provider: String,
    pub model: String,
    pub input_tokens: Option<i64>,
    pub output_tokens: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_read_tokens: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_write_tokens: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_write_1h_tokens: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_tokens: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub total_tokens: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cost_usd: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cost_source: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pricing_version: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage_source: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub call_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub operation_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub operation_kind: Option<UsageOperationKind>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_run_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_id: Option<String>,
    pub created_at: String,
}

/// Totals are null when any counted call lacks that figure.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UsageTotals {
    pub input_tokens: Option<i64>,
    pub output_tokens: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub total_tokens: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cost_usd: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_calls: Option<i64>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UsageSummaryModel {
    pub input_tokens: Option<i64>,
    pub output_tokens: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub total_tokens: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cost_usd: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_calls: Option<i64>,
    pub provider: String,
    pub model: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UsageSummary {
    #[serde(flatten)]
    pub totals: UsageTotals,
    pub runs: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub models: Option<Vec<UsageSummaryModel>>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum UsageDateRange {
    #[serde(rename = "today")]
    Today,
    #[serde(rename = "7d")]
    SevenDays,
    #[serde(rename = "30d")]
    ThirtyDays,
    #[serde(rename = "all")]
    All,
}

fn default_usage_range() -> UsageDateRange {
    UsageDateRange::ThirtyDays
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UsageBreakdownInput {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub space_id: Option<Id>,
    #[serde(
        default,
        deserialize_with = "de_opt_nullable",
        skip_serializing_if = "Option::is_none"
    )]
    pub bot_id: Option<Option<Id>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default = "default_usage_range")]
    pub range: UsageDateRange,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UsageBreakdownModel {
    pub input_tokens: Option<i64>,
    pub output_tokens: Option<i64>,
    pub total_tokens: Option<i64>,
    pub cost_usd: Option<f64>,
    pub model_calls: i64,
    pub provider: String,
    pub model: String,
    pub cached_tokens: Option<i64>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UsageBreakdownPoint {
    pub input_tokens: Option<i64>,
    pub output_tokens: Option<i64>,
    pub total_tokens: Option<i64>,
    pub cost_usd: Option<f64>,
    pub model_calls: i64,
    pub date: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UsageBreakdownBot {
    pub id: Id,
    pub name: Option<String>,
    pub deleted: bool,
    pub runs: i64,
    pub input_tokens: Option<i64>,
    pub output_tokens: Option<i64>,
    pub total_tokens: Option<i64>,
    pub cost_usd: Option<f64>,
    pub model_calls: i64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UsageBreakdownRoutine {
    pub input_tokens: Option<i64>,
    pub output_tokens: Option<i64>,
    pub total_tokens: Option<i64>,
    pub cost_usd: Option<f64>,
    pub model_calls: i64,
    pub id: Option<Id>,
    pub name: Option<String>,
    pub bot_name: Option<String>,
    pub runs: i64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UsageBreakdownModelOption {
    pub provider: String,
    pub model: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UsageBreakdownTotals {
    pub input_tokens: Option<i64>,
    pub output_tokens: Option<i64>,
    pub total_tokens: Option<i64>,
    pub cost_usd: Option<f64>,
    pub model_calls: i64,
    pub runs: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tokens_partial: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unpriced_calls: Option<i64>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UsageOverTimeUnit {
    Day,
    Month,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UsageBreakdown {
    pub range: UsageDateRange,
    pub bots: Vec<UsageBreakdownBot>,
    pub model_options: Vec<UsageBreakdownModelOption>,
    pub totals: UsageBreakdownTotals,
    pub models: Vec<UsageBreakdownModel>,
    pub routines: Vec<UsageBreakdownRoutine>,
    pub over_time_unit: UsageOverTimeUnit,
    pub over_time: Vec<UsageBreakdownPoint>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PlanLimitPeriod {
    Session,
    Week,
    Month,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PlanLimitWindow {
    pub period: PlanLimitPeriod,
    pub used_percent: f64,
    pub resets_at: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PlanLimitsStatus {
    Ok,
    Stale,
    Unavailable,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PlanLimits {
    pub credential_id: String,
    pub name: String,
    pub label: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<PlanLimitsStatus>,
    #[serde(
        default,
        deserialize_with = "de_opt_nullable",
        skip_serializing_if = "Option::is_none"
    )]
    pub fetched_at: Option<Option<String>>,
    pub windows: Vec<PlanLimitWindow>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PlanLimitsInput {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refresh: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub credential_id: Option<Id>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub include_unavailable: Option<bool>,
}

/// Remaining percentage of one allowance window, clamped to 0..100.
pub fn plan_window_remaining_percent(used_percent: f64) -> f64 {
    (100.0 - used_percent).clamp(0.0, 100.0)
}

/// How used the subscription with the most room is.
pub fn plan_usage_percent(plans: &[PlanLimits]) -> Option<f64> {
    let readable: Vec<_> = plans.iter().filter(|p| !p.windows.is_empty()).collect();
    if readable.is_empty() {
        return None;
    }
    let mut best: Option<f64> = None;
    for plan in readable {
        let fullest = plan
            .windows
            .iter()
            .map(|w| w.used_percent)
            .fold(f64::NEG_INFINITY, f64::max);
        best = Some(match best {
            None => fullest,
            Some(b) => b.min(fullest),
        });
    }
    best
}

/// billing-rpc.ts inputs/outputs.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BillingStatusInput {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub referral_code: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ComputerUsageScope {
    Team,
    Dedicated,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ComputerUsageEntry {
    pub id: String,
    pub scope: ComputerUsageScope,
    pub bot_name: Option<String>,
    pub hours: f64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ComputerUsageOutput {
    pub computers: Vec<ComputerUsageEntry>,
    pub other_hours: f64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SelectFundingInput {
    pub funding: BillingFunding,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client: Option<BillingClient>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub surface: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub app_version: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub interval: Option<ByokInterval>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tier: Option<ByokTier>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SelectFundingOutput {
    pub ok: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PurchaseCreditsInput {
    pub amount_cents: i64,
    pub monthly: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client: Option<BillingClient>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct UrlOutput {
    pub url: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SetMonthlyCreditsInput {
    pub amount_cents: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_amount_cents: Option<i64>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct OkOutput {
    pub ok: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CheckoutInput {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client: Option<BillingClient>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub interval: Option<ByokInterval>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tier: Option<ByokTier>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BillingClientInput {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client: Option<BillingClient>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SwitchToYearlyInput {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quote: Option<ByokPlanQuote>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ChangeTierInput {
    pub tier: ByokTier,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quote: Option<ByokPlanQuote>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RenewTrialInput {
    pub tier: ByokTier,
    pub interval: ByokInterval,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quote: Option<ByokPlanQuote>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CodeInput {
    pub code: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RedeemCreditCodeOutput {
    pub credit_cents: i64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SetSpendingLimitInput {
    pub limit: Option<SpendingLimit>,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn round_trip<T>(value: T) -> String
    where
        T: serde::Serialize + serde::de::DeserializeOwned + PartialEq + std::fmt::Debug,
    {
        let json = serde_json::to_string(&value).unwrap();
        let back: T = serde_json::from_str(&json).unwrap();
        assert_eq!(back, value);
        json
    }

    #[test]
    fn billing_status_and_wallet_round_trip() {
        let json = r#"{"access":true,"canManage":true,"trialAvailable":false,"trialDays":0,"state":"active","price":null,"seats":1,"trialEndsAt":null,"currentPeriodEndsAt":null,"cancelAtPeriodEnd":false,"hasCustomer":true,"funding":"credits","balanceUsd":12.5}"#;
        let wire = round_trip(serde_json::from_str::<BillingStatus>(json).unwrap());
        assert!(wire.contains(r#""balanceUsd":12.5"#), "{wire}");
        let wallet: PaymentWalletStatus =
            serde_json::from_str(r#"{"status":"connected","connectedAt":"2026-01-01T00:00:00Z"}"#)
                .unwrap();
        round_trip(wallet);
        assert_eq!(
            byok_tier_price_cents(ByokTier::Pro, ByokInterval::Year),
            Some(46800)
        );
        assert_eq!(plan_usage_multiple(5000), 2.5);
    }

    #[test]
    fn usage_and_spending_round_trip() {
        let input: UsageBreakdownInput = serde_json::from_str(r#"{}"#).unwrap();
        assert_eq!(input.range, UsageDateRange::ThirtyDays);
        round_trip(input);
        let limit: SpendingLimit =
            serde_json::from_str(r#"{"amount":1000,"currency":"usd","period":"month"}"#).unwrap();
        let wire = round_trip(limit);
        assert!(wire.contains(r#""period":"month""#), "{wire}");
        assert_eq!(plan_window_remaining_percent(30.0), 70.0);
        let paid: PaidRequestInput = serde_json::from_str(r#"{"purchase":"p1"}"#).unwrap();
        round_trip(paid);
    }
}
