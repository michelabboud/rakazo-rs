//! Wave 9 batch 2 — billing procedures (28): `billing.*` (14),
//! `accessGrants.*` (4), `usage.*` (4), `spendingLimit.*` (3) and
//! `paymentWallet.*` (3). The client-called subset still marked
//! Missing in `docs/wave7-contract-gaps.md` is billing 11 +
//! accessGrants 4 + usage 2 (`summary`, `limits`) + spendingLimit 2
//! (`get`, `set`) + paymentWallet 1 (`status`); the remaining
//! contract procedures over the same seeded store (`computerUsage`,
//! `refresh`, `claimReferral`, `usage/list`, `usage/breakdown`,
//! `spendingLimit/payments`, `paymentWallet/connect`/`disconnect`)
//! ride along so the group is complete offline.
//!
//! TS sources: contracts `billing/{billing-rpc,billing,usage,payments,
//! access-grants}.ts`; handlers `apps/api/src/routes/{account.ts
//! (billing + accessGrants), content.ts (usage), spending-limit.ts,
//! payment-wallet.ts}`, `billing/{billing,byok-terms,byok-plan-changes,
//! monthly-credits,credit-codes,referrals}.ts`, `auth/access-grants.ts`,
//! `packages/db/src/billing/{spending,usage-breakdown}.ts` and
//! `packages/adapters/src/payments/payment-wallets.ts` (wallet status
//! machine), `packages/core/src/billing/spending.ts`
//! (`spendingPeriodStart`). Behavior ported per procedure: owner-only
//! managed operations, BYOK tier/interval plan changes with quote
//! checks, monthly-credit amount changes with the expected-amount
//! guard, credit-code redemption once per account, access-grant
//! lifecycle (pending/applied/revoked), usage totals that read null
//! when a counted call lacks the figure, spending-limit period math.
//!
//! Seams (offline stand-ins, integrator swaps): Stripe/billing
//! provider sits behind [`BillingProvider`] ([`FakeBillingProvider`]
//! mints fixture checkout/portal URLs, no live calls); the payment
//! wallet provider sits behind [`PaymentWalletProvider`]. Accounts,
//! grants, usage rows, spending payments and wallet rows are
//! module-scoped in-memory maps seeded for the fixture actor
//! (`user_fixture` owns `org_fixture`; `user_member` is a non-owner
//! member). Membership/owner/admin facts are seeded sets because the
//! Postgres membership + `RAKAZO_ADMIN_EMAILS` reads have no offline
//! table yet — see the `seed_*` methods. Spending periods use the
//! timezone stored for the user, defaulting to UTC. Checkout completions land on `billing/refresh`
//! (the TS webhook/`syncForActor` seam), never on `status`.
//!
//! Wire shapes are `rakazo-contracts` structs in the oRPC
//! `{"json": ...}` envelope; errors reuse `rpc::RpcError` typed
//! `{code, message, status}` envelopes like the sibling routers.
//! Auth: every procedure is `signedIn` in TS. Mount with
//! [`router_with_guard`] so `auth_guard` resolves the actor; the
//! plain [`router`] falls back to the fixture actor.

use std::{
    collections::{BTreeMap, HashMap, HashSet},
    sync::{Arc, Mutex},
};

use axum::{
    Json, Router,
    body::Bytes,
    extract::{Extension, State},
    http::StatusCode,
    middleware,
    response::{IntoResponse, Response},
    routing::{MethodRouter, post},
};
use rakazo_adapters::mailer::billing_time::{Span, TimeZone, Timestamp};
use rakazo_contracts::{
    billing::{
        AccessGrant, AccessGrantInput, AccessGrantStatus, BillingClientInput, BillingFunding,
        BillingPlanUsage, BillingPrice, BillingPriceInterval, BillingReferral, BillingState,
        BillingStatus, BillingStatusInput, ByokInterval, ByokPlanQuote, ByokTier, ByokTierOffer,
        ChangeTierInput, CheckoutInput, CodeInput, ComputerUsageEntry, ComputerUsageOutput,
        ComputerUsageScope, CreditCodeSummary, MAX_SPENDING_LIMIT, MODEL_CREDIT_AMOUNTS, OkOutput,
        PaymentWalletStatus, PlanLimitPeriod, PlanLimitWindow, PlanLimits, PlanLimitsInput,
        PlanLimitsStatus, PurchaseCreditsInput, RETIRED_MODEL_CREDIT_AMOUNTS,
        RedeemCreditCodeOutput, RenewTrialInput, SANDBOX_HOURLY_COST_MICROS, SelectFundingInput,
        SelectFundingOutput, SetMonthlyCreditsInput, SetSpendingLimitInput, SpendingLimit,
        SpendingPayment, SpendingPeriod, SpendingStatus, SwitchToYearlyInput, UrlOutput,
        UsageBreakdown, UsageBreakdownBot, UsageBreakdownInput, UsageBreakdownModel,
        UsageBreakdownModelOption, UsageBreakdownPoint, UsageBreakdownRoutine,
        UsageBreakdownTotals, UsageDateRange, UsageOperationKind, UsageOverTimeUnit, UsageRecord,
        UsageSummary, UsageSummaryModel, UsageTotals, byok_tier_price_cents, byok_tier_terms,
        sandbox_allowance_hours,
    },
    ids::{Actor, Id, IsoDate},
};
use serde::de::DeserializeOwned;
use serde_json::{Value, json};

use crate::{
    auth_guard::{ActorContext, SignedInGuard, signed_in_guard},
    rpc::{ClientErrorKind, RpcError, client_error_status},
};

pub const FIXTURE_USER: &str = "user_fixture";
pub const FIXTURE_SPACE: &str = "space_fixture";
pub const FIXTURE_ORG: &str = "org_fixture";
const SEED_TIME: &str = "2026-12-11T00:00:00.000Z";
/// TS `MICROS_PER_DOLLAR` (db billing/model-credits.ts).
const MICROS_PER_DOLLAR: i64 = 1_000_000;
/// TS `FREE_MONTH_DAYS` (db billing/billing.ts).
const FREE_MONTH_DAYS: i64 = 30;
const DAY_MS: i64 = 86_400_000;
const WEB_ORIGIN: &str = "https://rakazo.example";
const GRANT_LIST_LIMIT: usize = 200;
const PAYMENTS_TAKE: usize = 50;

fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

fn iso_ms(ms: i64) -> String {
    chrono::DateTime::from_timestamp_millis(ms)
        .map(|dt| dt.format("%Y-%m-%dT%H:%M:%S%.3fZ").to_string())
        .unwrap_or_else(|| SEED_TIME.to_string())
}

fn parse_ms(iso: &str) -> i64 {
    chrono::DateTime::parse_from_rfc3339(iso)
        .map(|dt| dt.timestamp_millis())
        .unwrap_or(0)
}

fn iso_date(ms: i64) -> IsoDate {
    IsoDate::new(iso_ms(ms)).expect("generated ISO timestamp")
}

fn id_of(value: &str) -> Id {
    Id::new(value.to_owned()).expect("fixture id is non-empty without NUL")
}

/// The actor the unguarded mount falls back to (see module doc).
pub fn fixture_actor() -> Actor {
    Actor {
        user_id: id_of(FIXTURE_USER),
        space_id: id_of(FIXTURE_SPACE),
        email: "fixture@example.com".into(),
        is_deployment_owner: false,
    }
}

fn conflict(message: impl Into<String>) -> RpcError {
    RpcError {
        code: "CONFLICT",
        message: message.into(),
        status: client_error_status(ClientErrorKind::Conflict),
    }
}

fn forbidden(message: impl Into<String>) -> RpcError {
    RpcError {
        code: "FORBIDDEN",
        message: message.into(),
        status: client_error_status(ClientErrorKind::Forbidden),
    }
}

fn not_found(message: impl Into<String>) -> RpcError {
    RpcError {
        code: "NOT_FOUND",
        message: message.into(),
        status: client_error_status(ClientErrorKind::NotFound),
    }
}

fn parse<T: DeserializeOwned>(input: &Value, procedure: &str) -> Result<T, RpcError> {
    serde_json::from_value(input.clone())
        .map_err(|err| RpcError::bad_request(format!("{procedure} input is invalid: {err}")))
}

/// Parse an optional-object input: JSON null reads as `{}` (every
/// field of these inputs is itself optional).
fn parse_optional<T: DeserializeOwned>(input: &Value, procedure: &str) -> Result<T, RpcError> {
    if input.is_null() {
        serde_json::from_value(json!({}))
            .map_err(|err| RpcError::bad_request(format!("{procedure} input is invalid: {err}")))
    } else {
        parse(input, procedure)
    }
}

fn to_value<T: serde::Serialize>(value: &T) -> Value {
    serde_json::to_value(value).expect("contract type serializes")
}

/// Provider failures the billing handlers branch on (TS
/// `BillingCheckoutCompletedError` / `BillingNoMonthlyCreditsError`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProviderError {
    /// A checkout for this customer already completed.
    CheckoutCompleted,
    /// The subscription carries no monthly credits to change.
    NoMonthlyCredits,
}

impl ProviderError {
    fn message(&self) -> &'static str {
        match self {
            ProviderError::CheckoutCompleted => "Manage your existing subscription in Billing",
            ProviderError::NoMonthlyCredits => "This subscription has no monthly credits",
        }
    }
}

/// Which provider operations this deployment offers (TS
/// `provider.describe().capabilities` + optional methods): a missing
/// operation answers NOT_FOUND, an offered one sets the matching
/// `can*` flag on `billing/status`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProviderCaps {
    pub byok_checkout: bool,
    pub credit_checkout: bool,
    pub end_trial: bool,
    pub change_byok_plan: bool,
    pub set_monthly_credits: bool,
}

impl Default for ProviderCaps {
    fn default() -> Self {
        Self {
            byok_checkout: true,
            credit_checkout: true,
            end_trial: true,
            change_byok_plan: true,
            set_monthly_credits: true,
        }
    }
}

/// The Stripe-shaped seam (TS `BillingProvider`). No live calls:
/// [`FakeBillingProvider`] mints fixture URLs and records intent in
/// the store's pending-completion records, applied by `refresh`.
pub trait BillingProvider: Send + Sync {
    fn caps(&self) -> ProviderCaps;
    fn create_byok_checkout(
        &self,
        tier: ByokTier,
        interval: ByokInterval,
        amount_cents: i64,
    ) -> Result<String, ProviderError>;
    fn create_credit_checkout(
        &self,
        amount_cents: i64,
        monthly: bool,
    ) -> Result<String, ProviderError>;
    fn create_portal(&self) -> String;
    fn end_trial(&self) -> Result<(), ProviderError>;
    /// Returns false when the provider reports the plan already
    /// changed (TS `changeByokPlan` read-back), which syncs + conflicts.
    fn change_byok_plan(&self) -> Result<bool, ProviderError>;
    fn set_monthly_credits(&self, amount_cents: i64) -> Result<(), ProviderError>;
}

/// Offline provider: deterministic fixture URLs, configurable
/// capability/completion failures for the conflict paths.
#[derive(Debug, Clone)]
pub struct FakeBillingProvider {
    pub caps: ProviderCaps,
    /// Every checkout answers completed (TS `BillingCheckoutCompletedError`).
    pub checkout_completed: bool,
    /// `setMonthlyCredits` finds no monthly plan on the subscription.
    pub no_monthly_credits: bool,
    /// `changeByokPlan` applies nothing (read-back mismatch).
    pub change_applies: bool,
}

impl Default for FakeBillingProvider {
    fn default() -> Self {
        Self {
            caps: ProviderCaps::default(),
            checkout_completed: false,
            no_monthly_credits: false,
            change_applies: true,
        }
    }
}

impl FakeBillingProvider {
    fn tier_str(tier: ByokTier) -> &'static str {
        match tier {
            ByokTier::Standard => "standard",
            ByokTier::Pro => "pro",
            ByokTier::Max => "max",
            ByokTier::Ultra => "ultra",
        }
    }
    fn interval_str(interval: ByokInterval) -> &'static str {
        match interval {
            ByokInterval::Month => "month",
            ByokInterval::Year => "year",
        }
    }
}

impl BillingProvider for FakeBillingProvider {
    fn caps(&self) -> ProviderCaps {
        self.caps
    }
    fn create_byok_checkout(
        &self,
        tier: ByokTier,
        interval: ByokInterval,
        amount_cents: i64,
    ) -> Result<String, ProviderError> {
        if self.checkout_completed {
            return Err(ProviderError::CheckoutCompleted);
        }
        Ok(format!(
            "https://checkout.fixture/byok?tier={}&interval={}&amount={amount_cents}",
            Self::tier_str(tier),
            Self::interval_str(interval),
        ))
    }
    fn create_credit_checkout(
        &self,
        amount_cents: i64,
        monthly: bool,
    ) -> Result<String, ProviderError> {
        if self.checkout_completed {
            return Err(ProviderError::CheckoutCompleted);
        }
        Ok(format!(
            "https://checkout.fixture/credits?amount={amount_cents}&monthly={monthly}"
        ))
    }
    fn create_portal(&self) -> String {
        "https://billing.fixture/portal".to_owned()
    }
    fn end_trial(&self) -> Result<(), ProviderError> {
        Ok(())
    }
    fn change_byok_plan(&self) -> Result<bool, ProviderError> {
        Ok(self.change_applies)
    }
    fn set_monthly_credits(&self, _amount_cents: i64) -> Result<(), ProviderError> {
        if self.no_monthly_credits {
            return Err(ProviderError::NoMonthlyCredits);
        }
        Ok(())
    }
}

/// Where a wallet sign-in poll lands (TS `pollConnect` result).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WalletPoll {
    Pending,
    Connected,
    Denied,
}

/// The payment-wallet provider seam (TS `PaymentWalletProvider`).
pub trait PaymentWalletProvider: Send + Sync {
    fn configured(&self) -> bool;
    fn begin_connect(&self) -> WalletBegin;
    fn poll_connect(&self) -> WalletPoll;
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WalletBegin {
    pub verification_url: String,
    pub user_code: String,
    pub expires_in_ms: i64,
    pub interval_ms: i64,
}

/// Offline wallet provider with a scripted poll outcome.
#[derive(Debug, Clone)]
pub struct FakePaymentWallet {
    pub configured: bool,
    pub poll: WalletPoll,
    pub verification_url: String,
}

impl Default for FakePaymentWallet {
    fn default() -> Self {
        Self {
            configured: true,
            poll: WalletPoll::Pending,
            verification_url: "https://wallet.fixture/verify".to_owned(),
        }
    }
}

impl PaymentWalletProvider for FakePaymentWallet {
    fn configured(&self) -> bool {
        self.configured
    }
    fn begin_connect(&self) -> WalletBegin {
        WalletBegin {
            verification_url: self.verification_url.clone(),
            user_code: "FIXTURE-1234".to_owned(),
            expires_in_ms: 10 * 60_000,
            interval_ms: 5_000,
        }
    }
    fn poll_connect(&self) -> WalletPoll {
        self.poll
    }
}

/// One parsed `CREDIT_CODES` entry (TS `CreditCode`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CreditCodeDef {
    pub code: String,
    pub credit_cents: i64,
    pub max_claims: Option<i64>,
}

/// Port of `parseCreditCodes` (billing/credit-codes.ts): each entry
/// is `CODE:dollars` or `CODE:dollars:max-accounts`, codes matched
/// case-insensitively, 8–64 chars of `[A-Z0-9_-]`.
pub fn parse_credit_codes(spec: &str) -> Result<Vec<CreditCodeDef>, String> {
    let mut codes: Vec<CreditCodeDef> = Vec::new();
    for entry in spec.split(',').map(str::trim).filter(|e| !e.is_empty()) {
        let parts: Vec<&str> = entry.split(':').collect();
        let (raw_code, dollars, claims) = match parts.as_slice() {
            [code, dollars] => (*code, *dollars, None),
            [code, dollars, claims] => (*code, *dollars, Some(*claims)),
            _ => return Err("CREDIT_CODES entries are CODE:dollars[:max-accounts]".into()),
        };
        let code = raw_code.trim().to_uppercase();
        let wellformed = (8..=64).contains(&code.len())
            && code
                .chars()
                .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_' || c == '-');
        let credit_cents = parse_dollars_cents(dollars).filter(|c| *c > 0 && *c <= 100_000);
        let max_claims = match claims {
            None => Some(None),
            Some(c) => {
                let bad =
                    c.is_empty() || !c.chars().all(|ch| ch.is_ascii_digit()) || c.starts_with('0');
                let n: Option<i64> = if bad { None } else { c.parse().ok() };
                n.filter(|n| *n >= 1 && *n <= 999_999).map(Some)
            }
        };
        let (Some(credit_cents), Some(max_claims)) = (credit_cents, max_claims) else {
            return Err(format!("invalid CREDIT_CODES entry: {entry}"));
        };
        if !wellformed || codes.iter().any(|e| e.code == code) {
            return Err(format!("invalid CREDIT_CODES entry: {entry}"));
        }
        codes.push(CreditCodeDef {
            code,
            credit_cents,
            max_claims,
        });
    }
    Ok(codes)
}

fn parse_dollars_cents(text: &str) -> Option<i64> {
    let (whole, frac) = match text.split_once('.') {
        Some((w, f)) if !f.is_empty() && !f.contains('.') => (w, f),
        Some(_) => return None,
        None => (text, ""),
    };
    if whole.is_empty() || !whole.chars().all(|c| c.is_ascii_digit()) || whole.len() > 4 {
        return None;
    }
    if (frac.len() > 2) || !frac.chars().all(|c| c.is_ascii_digit()) {
        return None;
    }
    let dollars: i64 = whole.parse().ok()?;
    let cents: i64 = if frac.is_empty() {
        0
    } else {
        format!("{frac:0<2}").parse().ok()?
    };
    Some(dollars * 100 + cents)
}

/// `ModelCreditRequestAmountSchema`: offered amounts plus retired $30.
fn is_request_amount(amount: i64) -> bool {
    MODEL_CREDIT_AMOUNTS.contains(&amount) || amount == 3000
}

/// `HeldCreditAmountSchema`: offered plus every retired amount.
fn is_held_amount(amount: i64) -> bool {
    MODEL_CREDIT_AMOUNTS.contains(&amount) || RETIRED_MODEL_CREDIT_AMOUNTS.contains(&amount)
}

/// Zod `.email()` stand-in: one `@`, a dotted domain, no spaces.
/// The input schema also trims and lowercases before this check.
fn valid_email(email: &str) -> bool {
    if email.len() > 254 || email.chars().any(char::is_whitespace) {
        return false;
    }
    let Some((local, domain)) = email.split_once('@') else {
        return false;
    };
    !local.is_empty()
        && domain.contains('.')
        && !domain.starts_with('.')
        && !domain.ends_with('.')
        && !domain.contains('@')
}

/// Deterministic per-org referral code (TS `newCode`: 8 chars from a
/// 31-symbol alphabet). FNV-1a over the org id; collisions only
/// matter against the seeded org set, which the seed pins directly.
fn referral_code_for(org: &str) -> String {
    const ALPHABET: &[u8] = b"abcdefghjkmnpqrstuvwxyz23456789";
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in org.bytes() {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    (0..8)
        .map(|i| {
            let idx = ((hash >> (i * 5)) % 31) as usize;
            ALPHABET[idx] as char
        })
        .collect()
}

#[derive(Debug, Clone)]
struct PendingByok {
    tier: ByokTier,
    interval: ByokInterval,
}

#[derive(Debug, Clone)]
struct PendingPurchase {
    amount_cents: i64,
    monthly: bool,
}

/// One organization's billing account (TS `BillingAccount` +
/// `ModelCreditAccount` merged, the offline record behind status).
#[derive(Debug, Clone)]
struct OrgAccount {
    mode: Option<BillingFunding>,
    balance_micros: i64,
    extra_micros: i64,
    plan_used_percent: f64,
    credit_amount_cents: Option<i64>,
    byok_price_cents: Option<i64>,
    byok_interval: ByokInterval,
    byok_tier: ByokTier,
    state: BillingState,
    cancel_at_period_end: bool,
    subscribed_at_ms: Option<i64>,
    trial_ends_at_ms: Option<i64>,
    current_period_ends_at_ms: Option<i64>,
    byok_free_until_ms: Option<i64>,
    byok_free_tier: Option<ByokTier>,
    had_trial: bool,
    has_customer: bool,
    computer_used_micros: i64,
    pending_byok: Option<PendingByok>,
    pending_purchases: Vec<PendingPurchase>,
    referral_code: String,
    claimed_referrer: Option<String>,
    referral_rewarded: bool,
    referral_rewards: i64,
}

impl OrgAccount {
    fn new(org: &str) -> Self {
        Self {
            mode: None,
            balance_micros: 0,
            extra_micros: 0,
            plan_used_percent: 0.0,
            credit_amount_cents: None,
            byok_price_cents: None,
            byok_interval: ByokInterval::Month,
            byok_tier: ByokTier::Standard,
            state: BillingState::None,
            cancel_at_period_end: false,
            subscribed_at_ms: None,
            trial_ends_at_ms: None,
            current_period_ends_at_ms: None,
            byok_free_until_ms: None,
            byok_free_tier: None,
            had_trial: false,
            has_customer: false,
            computer_used_micros: 0,
            pending_byok: None,
            pending_purchases: Vec::new(),
            referral_code: referral_code_for(org),
            claimed_referrer: None,
            referral_rewarded: false,
            referral_rewards: 0,
        }
    }

    /// Invited organizations trial for two weeks, others one (TS
    /// `trialDays` over `referrals.invited`).
    fn trial_days(&self) -> i64 {
        if self.claimed_referrer.is_some() && self.subscribed_at_ms.is_none() {
            rakazo_contracts::billing::INVITED_TRIAL_WEEKS * 7
        } else {
            rakazo_contracts::billing::TRIAL_DAYS
        }
    }
}

fn has_billing_access(state: BillingState) -> bool {
    matches!(state, BillingState::Active | BillingState::Trialing)
}

fn needs_portal(state: BillingState) -> bool {
    matches!(
        state,
        BillingState::PastDue | BillingState::Unpaid | BillingState::Paused
    )
}

/// A live free own-key period (TS `activeFreeByokTier`): the account
/// is on BYOK funding and its free days have not run out.
fn free_tier_of(acct: &OrgAccount, now: i64) -> Option<ByokTier> {
    if acct.mode == Some(BillingFunding::Byok)
        && acct.byok_free_until_ms.is_some_and(|until| until > now)
    {
        Some(acct.byok_free_tier.unwrap_or(ByokTier::Standard))
    } else {
        None
    }
}

/// The subscribed own-key price kept until the subscription ends
/// (TS `subscribedByokPrice`).
fn subscribed_price(acct: &OrgAccount) -> Option<(i64, ByokInterval, ByokTier)> {
    let cents = acct.byok_price_cents?;
    if cents > 0 && (has_billing_access(acct.state) || needs_portal(acct.state)) {
        Some((cents, acct.byok_interval, acct.byok_tier))
    } else {
        None
    }
}

/// TS `hasModelAccess` over the merged account at `now`.
fn access_of(acct: &OrgAccount, now: i64) -> bool {
    if free_tier_of(acct, now).is_some() || acct.balance_micros > 0 {
        return true;
    }
    if !has_billing_access(acct.state) {
        return false;
    }
    acct.mode.is_some()
        && (acct.credit_amount_cents.is_some()
            || acct.byok_price_cents.is_some()
            || acct.state == BillingState::Trialing)
}

/// Computer allowance in cents for the current funding (TS
/// `sandboxAllowance` stand-in): a trial spends at most the trial
/// allowance, monthly credits share `CREDITS_SANDBOX_ALLOWANCE_PERCENT`,
/// BYOK follows its tier; a cancelled trial has none.
fn computer_allowance_cents(acct: &OrgAccount, now: i64) -> i64 {
    if acct.state == BillingState::Trialing && acct.cancel_at_period_end {
        return 0;
    }
    if acct.mode == Some(BillingFunding::Credits)
        && let Some(amount) = acct.credit_amount_cents
    {
        return amount * rakazo_contracts::billing::CREDITS_SANDBOX_ALLOWANCE_PERCENT / 100;
    }
    let tier = free_tier_of(acct, now).unwrap_or(acct.byok_tier);
    let allowance = byok_tier_terms(tier).computer_allowance_cents;
    if acct.state == BillingState::Trialing && acct.subscribed_at_ms.is_none() {
        allowance.min(rakazo_contracts::billing::TRIAL_SANDBOX_ALLOWANCE_CENTS)
    } else {
        allowance
    }
}

fn computer_hours_left(acct: &OrgAccount, now: i64) -> f64 {
    let bought = sandbox_allowance_hours(
        computer_allowance_cents(acct, now),
        SANDBOX_HOURLY_COST_MICROS,
    );
    let used = acct.computer_used_micros as f64 / SANDBOX_HOURLY_COST_MICROS as f64;
    (bought - used).max(0.0)
}

/// TS `byokTrialAvailable`: never subscribed, no free period, and
/// the owner has had no own-key trial before.
fn byok_trial_available(acct: &OrgAccount) -> bool {
    !acct.had_trial && acct.subscribed_at_ms.is_none() && acct.byok_free_until_ms.is_none()
}

#[derive(Debug, Clone)]
struct GrantRow {
    grant: AccessGrant,
    code: Option<String>,
    organization_id: Option<String>,
    revoked: bool,
    created_ms: i64,
}

#[derive(Debug, Clone)]
struct UsageRow {
    space_id: String,
    user_id: String,
    routine_id: Option<Id>,
    routine_name: Option<String>,
    routine_bot_name: Option<String>,
    created_ms: i64,
    record: UsageRecord,
}

#[derive(Debug, Clone)]
struct StoredPayment {
    user_id: String,
    id: String,
    site: String,
    amount: i64,
    currency: String,
    bot_id: String,
    created_ms: i64,
    released: bool,
}

#[derive(Debug, Clone)]
struct StoredLimit {
    limit: SpendingLimit,
    starts_at_ms: i64,
}

#[derive(Debug, Clone)]
enum WalletRow {
    Connecting {
        verification_url: String,
        user_code: String,
        expires_at_ms: i64,
        next_poll_at_ms: i64,
        interval_ms: i64,
    },
    Connected {
        connected_at: String,
    },
}

#[derive(Debug, Clone)]
struct PlanCredential {
    credential_id: String,
    name: String,
    label: String,
    status: PlanLimitsStatus,
    fetched_at: Option<String>,
    windows: Vec<PlanLimitWindow>,
}

#[derive(Debug, Clone)]
struct ComputerUsageRow {
    computer_id: String,
    space_id: String,
    scope: ComputerUsageScope,
    bot_name: Option<String>,
    hours: f64,
}

/// Seed input for one usage record (tests, scripted boot).
#[derive(Debug, Clone, Default)]
pub struct UsageSeed {
    pub space_id: String,
    pub user_id: String,
    pub bot_id: Option<String>,
    pub run_id: Option<String>,
    pub parent_run_id: Option<String>,
    pub provider: String,
    pub model: String,
    pub input_tokens: Option<i64>,
    pub output_tokens: Option<i64>,
    pub total_tokens: Option<i64>,
    pub cost_usd: Option<f64>,
    pub cache_read_tokens: Option<i64>,
    pub operation_kind: Option<UsageOperationKind>,
    pub routine_id: Option<String>,
    pub routine_name: Option<String>,
    pub routine_bot_name: Option<String>,
    /// ISO timestamp; empty reads as the seed time.
    pub created_at: String,
}

impl UsageSeed {
    pub fn new(space_id: &str, user_id: &str, provider: &str, model: &str) -> Self {
        Self {
            space_id: space_id.to_owned(),
            user_id: user_id.to_owned(),
            provider: provider.to_owned(),
            model: model.to_owned(),
            ..Self::default()
        }
    }
}

#[derive(Debug)]
struct Inner {
    space_org: HashMap<String, String>,
    org_owners: HashMap<String, HashSet<String>>,
    org_members: HashMap<String, HashSet<String>>,
    accounts: HashMap<String, OrgAccount>,
    admins: HashSet<String>,
    credit_codes: Vec<CreditCodeDef>,
    grants: Vec<GrantRow>,
    usage: Vec<UsageRow>,
    user_spaces: HashMap<String, Vec<String>>,
    bots: BTreeMap<String, (String, bool)>,
    limits: HashMap<String, StoredLimit>,
    payments: HashMap<String, Vec<StoredPayment>>,
    /// User timezone for spending periods.
    timezones: HashMap<String, String>,
    has_card: HashSet<String>,
    wallets: HashMap<String, WalletRow>,
    plan_credentials: HashMap<String, Vec<PlanCredential>>,
    computer_usage: Vec<ComputerUsageRow>,
    next_grant: u64,
    next_usage: u64,
    next_payment: u64,
}

/// In-memory billing store. `TODO(wave-8+)`: swap the maps for the
/// Postgres billing/spending/usage tables behind the same seams.
pub struct Billing2Store {
    inner: Mutex<Inner>,
    provider: Arc<dyn BillingProvider>,
    wallet: Arc<dyn PaymentWalletProvider>,
}

impl Billing2Store {
    /// Seeded store over the fake providers (see module doc).
    pub fn new_seeded() -> Self {
        Self::with_providers(
            Arc::new(FakeBillingProvider {
                caps: ProviderCaps::default(),
                checkout_completed: false,
                no_monthly_credits: false,
                change_applies: true,
            }),
            Arc::new(FakePaymentWallet::default()),
        )
    }

    /// Seeded store over caller-supplied providers (tests pinning
    /// capability/completion failures, the live Stripe swap later).
    pub fn with_providers(
        provider: Arc<dyn BillingProvider>,
        wallet: Arc<dyn PaymentWalletProvider>,
    ) -> Self {
        let now = now_ms();
        let mut inner = Inner {
            space_org: HashMap::new(),
            org_owners: HashMap::new(),
            org_members: HashMap::new(),
            accounts: HashMap::new(),
            admins: HashSet::new(),
            credit_codes: parse_credit_codes("FIXTURE10:10,LIMITED25:25:1")
                .expect("seeded credit codes parse"),
            grants: Vec::new(),
            usage: Vec::new(),
            user_spaces: HashMap::new(),
            bots: BTreeMap::new(),
            limits: HashMap::new(),
            payments: HashMap::new(),
            timezones: HashMap::new(),
            has_card: HashSet::new(),
            wallets: HashMap::new(),
            plan_credentials: HashMap::new(),
            computer_usage: Vec::new(),
            next_grant: 0,
            next_usage: 0,
            next_payment: 0,
        };
        inner
            .space_org
            .insert(FIXTURE_SPACE.to_owned(), FIXTURE_ORG.to_owned());
        inner
            .space_org
            .insert("space_other".to_owned(), FIXTURE_ORG.to_owned());
        inner
            .org_owners
            .entry(FIXTURE_ORG.to_owned())
            .or_default()
            .insert(FIXTURE_USER.to_owned());
        inner
            .org_members
            .entry(FIXTURE_ORG.to_owned())
            .or_default()
            .extend([FIXTURE_USER.to_owned(), "user_member".to_owned()]);
        inner.admins.insert("fixture@example.com".to_owned());
        inner.user_spaces.insert(
            FIXTURE_USER.to_owned(),
            vec![FIXTURE_SPACE.to_owned(), "space_other".to_owned()],
        );
        inner
            .bots
            .insert("bot_fixture_chief".into(), ("Chief".into(), false));
        inner
            .bots
            .insert("bot_fixture_helper".into(), ("Helper".into(), false));
        inner
            .bots
            .insert("bot_deleted_fixture".into(), ("Old Bot".into(), true));
        // Fixture organization: a Standard own-key trial just started.
        let mut acct = OrgAccount::new(FIXTURE_ORG);
        acct.mode = Some(BillingFunding::Byok);
        acct.state = BillingState::Trialing;
        acct.byok_price_cents = byok_tier_price_cents(ByokTier::Standard, ByokInterval::Month);
        acct.trial_ends_at_ms = Some(now + 7 * DAY_MS);
        acct.current_period_ends_at_ms = Some(now + 7 * DAY_MS);
        acct.has_customer = true;
        inner.accounts.insert(FIXTURE_ORG.to_owned(), acct);
        // Seeded usage (relative to now so date ranges stay stable).
        let seed = |inner: &mut Inner, mut row: UsageSeed| {
            if row.created_at.is_empty() {
                row.created_at = iso_ms(now);
            }
            inner.push_usage(row);
        };
        seed(
            &mut inner,
            UsageSeed {
                space_id: FIXTURE_SPACE.into(),
                user_id: FIXTURE_USER.into(),
                bot_id: Some("bot_fixture_chief".into()),
                run_id: Some("run_fixture_1".into()),
                provider: "anthropic".into(),
                model: "claude-fixture".into(),
                input_tokens: Some(1000),
                output_tokens: Some(500),
                total_tokens: Some(1500),
                cost_usd: Some(1.25),
                cache_read_tokens: Some(200),
                routine_id: Some("routine_fixture_1".into()),
                routine_name: Some("Nightly report".into()),
                routine_bot_name: Some("Chief".into()),
                created_at: iso_ms(now - DAY_MS),
                ..UsageSeed::default()
            },
        );
        seed(
            &mut inner,
            UsageSeed {
                space_id: FIXTURE_SPACE.into(),
                user_id: FIXTURE_USER.into(),
                bot_id: Some("bot_fixture_chief".into()),
                run_id: Some("run_fixture_1".into()),
                provider: "anthropic".into(),
                model: "claude-fixture".into(),
                input_tokens: Some(2000),
                output_tokens: Some(1000),
                total_tokens: Some(3000),
                cost_usd: Some(2.50),
                cache_read_tokens: Some(0),
                routine_id: Some("routine_fixture_1".into()),
                routine_name: Some("Nightly report".into()),
                routine_bot_name: Some("Chief".into()),
                created_at: iso_ms(now - DAY_MS),
                ..UsageSeed::default()
            },
        );
        seed(
            &mut inner,
            UsageSeed {
                space_id: FIXTURE_SPACE.into(),
                user_id: FIXTURE_USER.into(),
                bot_id: Some("bot_fixture_helper".into()),
                run_id: Some("run_fixture_2".into()),
                provider: "openai".into(),
                model: "gpt-fixture".into(),
                input_tokens: None,
                output_tokens: Some(300),
                total_tokens: None,
                cost_usd: Some(0.75),
                created_at: iso_ms(now - 3 * DAY_MS),
                ..UsageSeed::default()
            },
        );
        seed(
            &mut inner,
            UsageSeed {
                space_id: FIXTURE_SPACE.into(),
                user_id: FIXTURE_USER.into(),
                bot_id: Some("bot_fixture_helper".into()),
                run_id: Some("run_fixture_2".into()),
                provider: "media".into(),
                model: "image-fixture".into(),
                operation_kind: Some(UsageOperationKind::Image),
                cost_usd: Some(0.40),
                created_at: iso_ms(now - 3 * DAY_MS),
                ..UsageSeed::default()
            },
        );
        seed(
            &mut inner,
            UsageSeed {
                space_id: FIXTURE_SPACE.into(),
                user_id: FIXTURE_USER.into(),
                bot_id: Some("bot_deleted_fixture".into()),
                run_id: Some("run_fixture_3".into()),
                provider: "anthropic".into(),
                model: "claude-fixture".into(),
                input_tokens: Some(100),
                output_tokens: Some(50),
                total_tokens: Some(150),
                cost_usd: Some(0.10),
                created_at: iso_ms(now - 4 * DAY_MS),
                ..UsageSeed::default()
            },
        );
        seed(
            &mut inner,
            UsageSeed {
                space_id: "space_other".into(),
                user_id: FIXTURE_USER.into(),
                bot_id: Some("bot_fixture_chief".into()),
                run_id: Some("run_fixture_9".into()),
                provider: "anthropic".into(),
                model: "claude-fixture".into(),
                input_tokens: Some(500),
                output_tokens: Some(250),
                total_tokens: Some(750),
                cost_usd: Some(0.60),
                created_at: iso_ms(now - 2 * DAY_MS),
                ..UsageSeed::default()
            },
        );
        // Seeded spending payments (the user can pay, so the limit shows).
        inner.push_payment(StoredPayment {
            user_id: FIXTURE_USER.into(),
            id: "pay_fixture_1".into(),
            site: "shop.example".into(),
            amount: 1200,
            currency: "usd".into(),
            bot_id: "bot_fixture_chief".into(),
            created_ms: now - 2 * 3_600_000,
            released: false,
        });
        inner.push_payment(StoredPayment {
            user_id: FIXTURE_USER.into(),
            id: "pay_fixture_2".into(),
            site: "books.example".into(),
            amount: 500,
            currency: "eur".into(),
            bot_id: "bot_fixture_helper".into(),
            created_ms: now - 3_600_000,
            released: false,
        });
        // Seeded subscription allowances (one unreadable sign-in).
        inner.plan_credentials.insert(
            FIXTURE_USER.to_owned(),
            vec![
                PlanCredential {
                    credential_id: "cred_chatgpt_fixture".into(),
                    name: "ChatGPT Plus".into(),
                    label: "ChatGPT Plus".into(),
                    status: PlanLimitsStatus::Ok,
                    fetched_at: Some(iso_ms(now)),
                    windows: vec![
                        PlanLimitWindow {
                            period: PlanLimitPeriod::Session,
                            used_percent: 40.0,
                            resets_at: Some(iso_ms(now + 5 * 3_600_000)),
                        },
                        PlanLimitWindow {
                            period: PlanLimitPeriod::Week,
                            used_percent: 65.0,
                            resets_at: Some(iso_ms(now + 3 * DAY_MS)),
                        },
                    ],
                },
                PlanCredential {
                    credential_id: "cred_claude_fixture".into(),
                    name: "Claude Max".into(),
                    label: "Claude Max".into(),
                    status: PlanLimitsStatus::Ok,
                    fetched_at: Some(iso_ms(now)),
                    windows: vec![PlanLimitWindow {
                        period: PlanLimitPeriod::Week,
                        used_percent: 20.0,
                        resets_at: Some(iso_ms(now + 3 * DAY_MS)),
                    }],
                },
                PlanCredential {
                    credential_id: "cred_work_fixture".into(),
                    name: "Claude Max".into(),
                    label: "Work".into(),
                    status: PlanLimitsStatus::Unavailable,
                    fetched_at: None,
                    windows: Vec::new(),
                },
            ],
        );
        inner.computer_usage = vec![
            ComputerUsageRow {
                computer_id: "computer_fixture_team".into(),
                space_id: FIXTURE_SPACE.into(),
                scope: ComputerUsageScope::Team,
                bot_name: None,
                hours: 3.5,
            },
            ComputerUsageRow {
                computer_id: "computer_fixture_dedicated".into(),
                space_id: FIXTURE_SPACE.into(),
                scope: ComputerUsageScope::Dedicated,
                bot_name: Some("Chief".into()),
                hours: 1.25,
            },
            ComputerUsageRow {
                computer_id: "computer_fixture_other".into(),
                space_id: "space_other".into(),
                scope: ComputerUsageScope::Dedicated,
                bot_name: Some("Chief".into()),
                hours: 2.0,
            },
        ];
        Self {
            inner: Mutex::new(inner),
            provider,
            wallet,
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

impl Inner {
    fn push_usage(&mut self, seed: UsageSeed) {
        self.next_usage += 1;
        let created_ms = if seed.created_at.is_empty() {
            parse_ms(SEED_TIME)
        } else {
            parse_ms(&seed.created_at)
        };
        let record = UsageRecord {
            id: id_of(&format!("usage_seed_{}", self.next_usage)),
            bot_id: seed.bot_id.as_deref().map(id_of),
            run_id: seed.run_id.as_deref().map(id_of),
            provider: seed.provider.clone(),
            model: seed.model.clone(),
            input_tokens: seed.input_tokens,
            output_tokens: seed.output_tokens,
            cache_read_tokens: seed.cache_read_tokens,
            cache_write_tokens: None,
            cache_write_1h_tokens: None,
            reasoning_tokens: None,
            total_tokens: seed.total_tokens,
            cost_usd: seed.cost_usd,
            cost_source: None,
            pricing_version: None,
            usage_source: None,
            call_id: None,
            operation_id: None,
            operation_kind: seed.operation_kind,
            parent_run_id: seed.parent_run_id.clone(),
            agent_id: None,
            created_at: iso_ms(created_ms),
        };
        self.usage.push(UsageRow {
            space_id: seed.space_id.clone(),
            user_id: seed.user_id.clone(),
            routine_id: seed.routine_id.as_deref().map(id_of),
            routine_name: seed.routine_name.clone(),
            routine_bot_name: seed.routine_bot_name.clone(),
            created_ms,
            record,
        });
        let spaces = self.user_spaces.entry(seed.user_id.clone()).or_default();
        if !spaces.contains(&seed.space_id) {
            spaces.push(seed.space_id.clone());
        }
    }

    fn push_payment(&mut self, payment: StoredPayment) {
        let user_id = payment.user_id.clone();
        self.payments.entry(user_id).or_default().push(payment);
    }

    fn org_of(&self, actor: &Actor) -> String {
        self.space_org
            .get(actor.space_id.as_str())
            .cloned()
            .unwrap_or_else(|| actor.space_id.as_str().to_owned())
    }

    fn is_owner(&self, actor: &Actor, org: &str) -> bool {
        self.org_owners
            .get(org)
            .is_some_and(|owners| owners.contains(actor.user_id.as_str()))
    }

    fn account(&mut self, org: &str) -> &mut OrgAccount {
        self.accounts
            .entry(org.to_owned())
            .or_insert_with(|| OrgAccount::new(org))
    }

    /// TS `organization` / `managedOrganization`: members may read
    /// status, only owners manage billing. Offline membership is the
    /// seeded owner set, so a non-owner reads as a plain member.
    fn require_owner(&self, actor: &Actor, org: &str) -> Result<(), RpcError> {
        if self.is_owner(actor, org) {
            Ok(())
        } else {
            Err(forbidden("Forbidden"))
        }
    }

    fn require_admin(&self, actor: &Actor) -> Result<(), RpcError> {
        let email = actor.email.trim().to_lowercase();
        if actor.is_deployment_owner || self.admins.contains(&email) {
            Ok(())
        } else {
            Err(forbidden("Admins only"))
        }
    }

    /// TS `applyAccessGrants`: pending grants for the actor's email
    /// (verified offline) credit the organization once, then mark
    /// applied. Code redemptions saved-but-unapplied finish here.
    fn apply_access_grants(&mut self, actor: &Actor, org: &str, now: i64) {
        let email = actor.email.trim().to_lowercase();
        let targets: Vec<usize> = self
            .grants
            .iter()
            .enumerate()
            .filter(|(_, row)| {
                !row.revoked
                    && row.grant.applied_at.is_none()
                    && row.grant.email == email
                    && row
                        .organization_id
                        .as_deref()
                        .is_none_or(|owner| owner == org)
            })
            .map(|(index, _)| index)
            .collect();
        for index in targets {
            let (credit_cents, free_months, free_tier) = {
                let row = &mut self.grants[index];
                row.organization_id = Some(org.to_owned());
                row.grant.applied_at = Some(iso_ms(now));
                (
                    row.grant.credit_cents,
                    row.grant.free_months,
                    row.grant.byok_tier,
                )
            };
            let acct = self.account(org);
            if credit_cents > 0 {
                acct.balance_micros += credit_cents * 10_000;
            }
            if free_months > 0 {
                let base = acct
                    .byok_free_until_ms
                    .filter(|until| *until > now)
                    .unwrap_or(now);
                acct.byok_free_until_ms = Some(base + free_months * FREE_MONTH_DAYS * DAY_MS);
                if free_tier.is_some() {
                    acct.byok_free_tier = free_tier;
                }
            }
            if acct.mode.is_none() {
                acct.mode = Some(if credit_cents > 0 {
                    BillingFunding::Credits
                } else {
                    BillingFunding::Byok
                });
            }
        }
    }

    /// TS `referrals.claim`: saved once, ignored after subscribing,
    /// for the claiming org itself, or from a shared member.
    fn claim_referral(&mut self, actor: &Actor, org: &str, code: &str) {
        if !self.is_owner(actor, org) {
            return;
        }
        let referrer = self
            .accounts
            .iter()
            .find(|(other, acct)| **other != org && acct.referral_code == code)
            .map(|(other, _)| other.clone());
        let Some(referrer) = referrer else { return };
        let shared = self
            .org_members
            .get(&referrer)
            .is_some_and(|members| members.contains(actor.user_id.as_str()))
            || self.is_owner(actor, &referrer);
        if shared {
            return;
        }
        let acct = self.account(org);
        if acct.subscribed_at_ms.is_some() || acct.claimed_referrer.is_some() {
            return;
        }
        acct.claimed_referrer = Some(referrer);
    }

    /// First subscription settles the referral: the referrer earns a
    /// free month (the offline stand-in for the card/mode branching
    /// in TS `referrals.settle`).
    fn settle_referral(&mut self, org: &str, now: i64) {
        let Some(referrer) = self
            .accounts
            .get(org)
            .and_then(|acct| acct.claimed_referrer.clone())
            .filter(|_| {
                self.accounts
                    .get(org)
                    .is_some_and(|acct| !acct.referral_rewarded && acct.subscribed_at_ms.is_some())
            })
        else {
            return;
        };
        if let Some(acct) = self.accounts.get_mut(org) {
            acct.referral_rewarded = true;
        }
        let referrer_acct = self.account(&referrer);
        referrer_acct.referral_rewards += 1;
        let base = referrer_acct
            .byok_free_until_ms
            .filter(|until| *until > now)
            .unwrap_or(now);
        referrer_acct.byok_free_until_ms = Some(base + FREE_MONTH_DAYS * DAY_MS);
        if referrer_acct.mode.is_none() {
            referrer_acct.mode = Some(BillingFunding::Byok);
        }
    }

    /// Landing pending checkouts (the webhook/`sync` seam): an
    /// own-key checkout starts a trial when one is available, else
    /// a paid period; credit purchases land as balance or monthly.
    fn apply_pending(&mut self, org: &str, now: i64) {
        let pending_byok = self.account(org).pending_byok.take();
        if let Some(pending) = pending_byok {
            let acct = self.account(org);
            acct.has_customer = true;
            acct.mode = Some(BillingFunding::Byok);
            acct.byok_tier = pending.tier;
            acct.byok_interval = pending.interval;
            acct.byok_price_cents = byok_tier_price_cents(pending.tier, pending.interval);
            acct.credit_amount_cents = None;
            acct.cancel_at_period_end = false;
            let trial = byok_trial_available(acct);
            acct.subscribed_at_ms = Some(now);
            if trial {
                acct.had_trial = true;
                acct.state = BillingState::Trialing;
                let days = acct.trial_days();
                acct.trial_ends_at_ms = Some(now + days * DAY_MS);
                acct.current_period_ends_at_ms = Some(now + days * DAY_MS);
            } else {
                acct.state = BillingState::Active;
                acct.trial_ends_at_ms = None;
                let days = match pending.interval {
                    ByokInterval::Year => 365,
                    ByokInterval::Month => 30,
                };
                acct.current_period_ends_at_ms = Some(now + days * DAY_MS);
            }
        }
        let purchases = std::mem::take(&mut self.account(org).pending_purchases);
        for purchase in purchases {
            let acct = self.account(org);
            acct.has_customer = true;
            if purchase.monthly {
                acct.credit_amount_cents = Some(purchase.amount_cents);
                acct.mode = Some(BillingFunding::Credits);
                acct.state = BillingState::Active;
                acct.subscribed_at_ms.get_or_insert(now);
                acct.current_period_ends_at_ms = Some(now + 30 * DAY_MS);
            } else {
                acct.balance_micros += purchase.amount_cents * 10_000;
                if acct.mode.is_none() {
                    acct.mode = Some(BillingFunding::Credits);
                }
            }
        }
        self.settle_referral(org, now);
    }
}

impl Billing2Store {
    /// Map a Space to its organization with `owner` as its owner
    /// (tests, scripted boot), mirroring the `store.rs` seed seams.
    pub fn seed_space_org(&self, space_id: &str, org: &str, owner_user_id: &str) {
        let mut inner = self.lock();
        inner.space_org.insert(space_id.to_owned(), org.to_owned());
        inner
            .org_owners
            .entry(org.to_owned())
            .or_default()
            .insert(owner_user_id.to_owned());
        inner
            .org_members
            .entry(org.to_owned())
            .or_default()
            .insert(owner_user_id.to_owned());
        inner.account(org);
    }

    /// Add a plain member to an organization (can read status,
    /// cannot manage billing).
    pub fn seed_member(&self, org: &str, user_id: &str) {
        self.lock()
            .org_members
            .entry(org.to_owned())
            .or_default()
            .insert(user_id.to_owned());
    }

    /// Allow an email to administer access grants (`RAKAZO_ADMIN_EMAILS`).
    pub fn seed_admin_email(&self, email: &str) {
        self.lock().admins.insert(email.trim().to_lowercase());
    }

    /// Pin an organization's referral code (claim tests).
    pub fn seed_referral_code(&self, org: &str, code: &str) {
        self.lock().account(org).referral_code = code.to_owned();
    }

    /// Seed computer usage against an organization's allowance
    /// (the tier-downgrade check reads this).
    pub fn seed_computer_used_micros(&self, org: &str, micros: i64) {
        self.lock().account(org).computer_used_micros = micros;
    }

    /// Seed one usage record.
    pub fn seed_usage(&self, seed: UsageSeed) {
        self.lock().push_usage(seed);
    }

    /// Seed a payment that counts against the spending limit.
    pub fn seed_payment(
        &self,
        user_id: &str,
        site: &str,
        amount: i64,
        currency: &str,
        bot_id: &str,
        created_at: &str,
    ) {
        let mut inner = self.lock();
        inner.next_payment += 1;
        let payment_id = format!("pay_seed_{}", inner.next_payment);
        inner.push_payment(StoredPayment {
            user_id: user_id.to_owned(),
            id: payment_id,
            site: site.to_owned(),
            amount,
            currency: currency.to_owned(),
            bot_id: bot_id.to_owned(),
            created_ms: parse_ms(created_at),
            released: false,
        });
    }

    /// Mark a user as holding a saved card (the spending limit shows).
    pub fn seed_saved_card(&self, user_id: &str) {
        self.lock().has_card.insert(user_id.to_owned());
    }

    /// Store the user's timezone preference for spending calculations.
    pub fn set_user_timezone(&self, user_id: &str, timezone: Option<&str>) {
        let mut inner = self.lock();
        match timezone {
            Some(timezone) => {
                inner
                    .timezones
                    .insert(user_id.to_owned(), timezone.to_owned());
            }
            None => {
                inner.timezones.remove(user_id);
            }
        }
    }

    /// Seed a connected payment wallet for a user.
    pub fn seed_wallet_connected(&self, user_id: &str, connected_at: &str) {
        self.lock().wallets.insert(
            user_id.to_owned(),
            WalletRow::Connected {
                connected_at: connected_at.to_owned(),
            },
        );
    }

    /// Back-date a connecting wallet's next poll so the next
    /// `paymentWallet/status` polls the provider.
    pub fn seed_wallet_poll_due(&self, user_id: &str) {
        let mut inner = self.lock();
        if let Some(WalletRow::Connecting {
            next_poll_at_ms, ..
        }) = inner.wallets.get_mut(user_id)
        {
            *next_poll_at_ms = 0;
        }
    }
}

/// TS `byokTierOffers`: every tier on offer, in order, hours
/// measured at the Standard size's rate (no size choice offline).
fn byok_tier_offers() -> Vec<ByokTierOffer> {
    [
        ByokTier::Standard,
        ByokTier::Pro,
        ByokTier::Max,
        ByokTier::Ultra,
    ]
    .into_iter()
    .filter_map(|tier| {
        let monthly = byok_tier_price_cents(tier, ByokInterval::Month)?;
        let terms = byok_tier_terms(tier);
        Some(ByokTierOffer {
            tier,
            name: terms.name,
            monthly_price_cents: monthly,
            annual_price_cents: byok_tier_price_cents(tier, ByokInterval::Year),
            computer_size: terms.computer_size,
            computer_hours: sandbox_allowance_hours(
                terms.computer_allowance_cents,
                SANDBOX_HOURLY_COST_MICROS,
            ),
            computer_size_choice: None,
        })
    })
    .collect()
}

/// Build the wire status (TS `status` modelCredits branch): owned
/// flags gate the `can*` markers, the referral block is owner-only.
fn build_status(
    inner: &Inner,
    actor: &Actor,
    org: &str,
    acct: &OrgAccount,
    caps: ProviderCaps,
    now: i64,
) -> BillingStatus {
    let is_owner = inner.is_owner(actor, org);
    let free = free_tier_of(acct, now);
    let subscribed = subscribed_price(acct);
    let tier = free.unwrap_or(acct.byok_tier);
    let free_until_exposed = acct.mode == Some(BillingFunding::Byok)
        && byok_tier_price_cents(ByokTier::Standard, ByokInterval::Month).is_some()
        && !has_billing_access(acct.state)
        && !needs_portal(acct.state);
    let free_until = if free_until_exposed {
        acct.byok_free_until_ms.map(iso_ms)
    } else {
        None
    };
    let access = access_of(acct, now);
    let free_period_ended = !access
        && acct.subscribed_at_ms.is_none()
        && acct.byok_free_until_ms.is_some_and(|until| until <= now);
    let byok_price = if let Some(free_tier) = free {
        byok_tier_price_cents(free_tier, ByokInterval::Month)
    } else {
        Some(subscribed.map(|(cents, _, _)| cents).unwrap_or_else(|| {
            byok_tier_price_cents(ByokTier::Standard, ByokInterval::Month).unwrap_or(0)
        }))
    };
    let offers = byok_tier_offers();
    let plan_usage = if acct.mode == Some(BillingFunding::Credits)
        && acct.credit_amount_cents.is_some()
        && has_billing_access(acct.state)
    {
        Some(BillingPlanUsage {
            used_percent: acct.plan_used_percent.clamp(0.0, 100.0),
            resets_at: acct
                .current_period_ends_at_ms
                .map(iso_ms)
                .unwrap_or_else(|| iso_ms(now + 30 * DAY_MS)),
            extra_usd: Some(acct.extra_micros as f64 / MICROS_PER_DOLLAR as f64),
        })
    } else {
        None
    };
    let referral = if is_owner {
        Some(Some(BillingReferral {
            url: format!("{WEB_ORIGIN}/sign-up?ref={}", acct.referral_code),
            rewards: acct.referral_rewards,
        }))
    } else {
        Some(None)
    };
    BillingStatus {
        funding: if acct.mode == Some(BillingFunding::Byok) {
            Some(BillingFunding::Byok)
        } else if acct.mode == Some(BillingFunding::Credits) || acct.balance_micros > 0 {
            Some(BillingFunding::Credits)
        } else {
            None
        },
        balance_usd: Some(acct.balance_micros as f64 / MICROS_PER_DOLLAR as f64),
        monthly_amount_cents: Some(acct.credit_amount_cents),
        plan_usage,
        can_change_monthly_credits: (is_owner && caps.set_monthly_credits).then_some(true),
        credit_purchases_enabled: Some(true),
        byok_price_cents: Some(byok_price),
        byok_interval: Some(if free.is_some() {
            ByokInterval::Month
        } else {
            subscribed
                .map(|(_, interval, _)| interval)
                .unwrap_or(ByokInterval::Month)
        }),
        byok_annual_price_cents: Some(byok_tier_price_cents(tier, ByokInterval::Year)),
        byok_tier: Some(tier),
        can_change_byok_plan: (is_owner && caps.change_byok_plan).then_some(true),
        can_end_trial: (is_owner && caps.end_trial).then_some(true),
        can_renew_byok_trial: (is_owner && caps.change_byok_plan).then_some(true),
        byok_tiers: (!offers.is_empty()).then_some(offers),
        byok_free_until: Some(free_until),
        free_period_ended: free_period_ended.then_some(true),
        access,
        can_manage: is_owner,
        trial_available: byok_trial_available(acct)
            && byok_tier_price_cents(ByokTier::Standard, ByokInterval::Month).is_some(),
        trial_days: acct.trial_days(),
        state: acct.state,
        price: acct.credit_amount_cents.map(|amount| BillingPrice {
            amount,
            currency: "usd".into(),
            interval: BillingPriceInterval::Month,
            interval_count: 1,
        }),
        seats: 1,
        trial_ends_at: acct.trial_ends_at_ms.map(iso_ms),
        current_period_ends_at: acct.current_period_ends_at_ms.map(iso_ms),
        cancel_at_period_end: acct.cancel_at_period_end,
        has_customer: acct.has_customer,
        computer_hours_left: Some(Some(computer_hours_left(acct, now))),
        standard_computer_hours: None,
        computer_hours_reset_at: Some(acct.current_period_ends_at_ms.map(iso_ms)),
        media: None,
        referral,
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct PlanFrom {
    tier: ByokTier,
    interval: ByokInterval,
    amount_cents: i64,
}

impl PlanFrom {
    fn quote_matches(&self, quote: &ByokPlanQuote, to_amount: i64, state: BillingState) -> bool {
        let expected_state = match state {
            BillingState::Active => Some(rakazo_contracts::billing::ByokPlanQuoteState::Active),
            BillingState::Trialing => Some(rakazo_contracts::billing::ByokPlanQuoteState::Trialing),
            _ => None,
        };
        Some(quote.state) == expected_state
            && quote.tier == self.tier
            && quote.interval == self.interval
            && quote.amount_cents == self.amount_cents
            && quote.next_amount_cents == to_amount
    }
}

impl Billing2Store {
    /// Dispatch one RPC procedure (`domain`, `procedure`, oRPC input).
    pub fn dispatch(
        &self,
        actor: &Actor,
        domain: &str,
        procedure: &str,
        input: &Value,
    ) -> Result<Value, RpcError> {
        match (domain, procedure) {
            ("billing", "status") => self.billing_status(actor, input),
            ("billing", "refresh") => self.billing_refresh(actor),
            ("billing", "computerUsage") => self.billing_computer_usage(actor),
            ("billing", "selectFunding") => self.billing_select_funding(actor, input),
            ("billing", "purchaseCredits") => self.billing_purchase_credits(actor, input),
            ("billing", "setMonthlyCredits") => self.billing_set_monthly_credits(actor, input),
            ("billing", "checkout") => self.billing_checkout(actor, input),
            ("billing", "portal") => self.billing_portal(actor, input),
            ("billing", "endTrial") => self.billing_end_trial(actor),
            ("billing", "switchToYearly") => self.billing_switch_to_yearly(actor, input),
            ("billing", "changeTier") => self.billing_change_tier(actor, input),
            ("billing", "renewTrial") => self.billing_renew_trial(actor, input),
            ("billing", "claimReferral") => self.billing_claim_referral(actor, input),
            ("billing", "redeemCreditCode") => self.billing_redeem_credit_code(actor, input),
            ("accessGrants", "list") => self.grants_list(actor),
            ("accessGrants", "codes") => self.grants_codes(actor),
            ("accessGrants", "create") => self.grants_create(actor, input),
            ("accessGrants", "revoke") => self.grants_revoke(actor, input),
            ("usage", "list") => self.usage_list(actor),
            ("usage", "summary") => self.usage_summary(actor),
            ("usage", "breakdown") => self.usage_breakdown(actor, input),
            ("usage", "limits") => self.usage_limits(actor, input),
            ("spendingLimit", "get") => self.spending_get(actor),
            ("spendingLimit", "set") => self.spending_set(actor, input),
            ("spendingLimit", "payments") => self.spending_payments(actor),
            ("paymentWallet", "status") => self.wallet_status(actor),
            ("paymentWallet", "connect") => self.wallet_connect(actor),
            ("paymentWallet", "disconnect") => self.wallet_disconnect(actor),
            _ => Err(RpcError::not_found(&format!("{domain}/{procedure}"))),
        }
    }

    fn status_value(
        &self,
        inner: &Inner,
        actor: &Actor,
        org: &str,
        acct: &OrgAccount,
        now: i64,
    ) -> Value {
        to_value(&build_status(
            inner,
            actor,
            org,
            acct,
            self.provider.caps(),
            now,
        ))
    }

    fn billing_status(&self, actor: &Actor, input: &Value) -> Result<Value, RpcError> {
        let parsed: BillingStatusInput = if input.is_null() {
            BillingStatusInput {
                referral_code: None,
            }
        } else {
            parse(input, "billing.status")?
        };
        if let Some(code) = &parsed.referral_code {
            let len = code.chars().count();
            if len == 0 || len > 64 {
                return Err(RpcError::bad_request(
                    "billing.status input is invalid: referralCode must be 1 to 64 characters",
                ));
            }
        }
        let now = now_ms();
        let mut inner = self.lock();
        let org = inner.org_of(actor);
        if parsed.referral_code.is_some() {
            let code = parsed.referral_code.clone().expect("checked above");
            inner.claim_referral(actor, &org, &code);
        }
        if inner.is_owner(actor, &org) {
            inner.apply_access_grants(actor, &org, now);
        }
        let acct = inner.account(&org).clone();
        Ok(self.status_value(&inner, actor, &org, &acct, now))
    }

    fn billing_refresh(&self, actor: &Actor) -> Result<Value, RpcError> {
        let now = now_ms();
        let mut inner = self.lock();
        let org = inner.org_of(actor);
        inner.apply_pending(&org, now);
        if inner.is_owner(actor, &org) {
            inner.apply_access_grants(actor, &org, now);
        }
        let acct = inner.account(&org).clone();
        Ok(self.status_value(&inner, actor, &org, &acct, now))
    }

    fn billing_computer_usage(&self, actor: &Actor) -> Result<Value, RpcError> {
        let inner = self.lock();
        let org = inner.org_of(actor);
        if !inner.is_owner(actor, &org) {
            return Err(forbidden("Forbidden"));
        }
        let actor_space = actor.space_id.as_str();
        let org_spaces: HashSet<&str> = inner
            .space_org
            .iter()
            .filter(|(_, owner_org)| **owner_org == org)
            .map(|(space, _)| space.as_str())
            .collect();
        let mut computers: Vec<ComputerUsageEntry> = Vec::new();
        let mut other_hours = 0.0;
        for row in &inner.computer_usage {
            if !org_spaces.contains(row.space_id.as_str()) && row.space_id != actor_space {
                continue;
            }
            if row.space_id == actor_space {
                computers.push(ComputerUsageEntry {
                    id: row.computer_id.clone(),
                    scope: row.scope,
                    bot_name: row.bot_name.clone(),
                    hours: row.hours,
                });
            } else {
                other_hours += row.hours;
            }
        }
        computers.sort_by(|a, b| {
            b.hours
                .partial_cmp(&a.hours)
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        Ok(to_value(&ComputerUsageOutput {
            computers,
            other_hours,
        }))
    }

    fn billing_select_funding(&self, actor: &Actor, input: &Value) -> Result<Value, RpcError> {
        let parsed: SelectFundingInput = parse(input, "billing.selectFunding")?;
        let tier = parsed.tier.unwrap_or(ByokTier::Standard);
        let interval = parsed.interval.unwrap_or(ByokInterval::Month);
        let now = now_ms();
        let mut inner = self.lock();
        let org = inner.org_of(actor);
        inner.require_owner(actor, &org)?;
        {
            let acct = inner.account(&org);
            if parsed.funding == BillingFunding::Byok
                && acct.credit_amount_cents.is_some()
                && !acct.cancel_at_period_end
                && !matches!(
                    acct.state,
                    BillingState::Canceled | BillingState::Incomplete
                )
            {
                return Err(conflict(
                    "Cancel monthly credits in Billing before switching to your API key.",
                ));
            }
        }
        let byok_access = {
            let acct = inner.account(&org);
            free_tier_of(acct, now).is_some()
                || (has_billing_access(acct.state) && acct.byok_price_cents.is_some())
        };
        if parsed.funding == BillingFunding::Byok && !byok_access {
            if !self.provider.caps().byok_checkout {
                return Err(not_found("Checkout is unavailable"));
            }
            let amount = byok_tier_price_cents(tier, interval)
                .ok_or_else(|| not_found("Checkout is unavailable"))?;
            let url = self
                .provider
                .create_byok_checkout(tier, interval, amount)
                .map_err(|err| match err {
                    ProviderError::CheckoutCompleted => conflict(err.message()),
                    ProviderError::NoMonthlyCredits => conflict(err.message()),
                })?;
            let acct = inner.account(&org);
            acct.has_customer = true;
            acct.pending_byok = Some(PendingByok { tier, interval });
            return Ok(to_value(&SelectFundingOutput {
                ok: true,
                url: Some(url),
            }));
        }
        let acct = inner.account(&org);
        acct.mode = match parsed.funding {
            BillingFunding::Byok => Some(BillingFunding::Byok),
            // TS: choosing credits with no balance leaves funding unset.
            BillingFunding::Credits => {
                if acct.balance_micros > 0 {
                    Some(BillingFunding::Credits)
                } else {
                    None
                }
            }
        };
        Ok(to_value(&OkOutput { ok: true }))
    }

    fn billing_purchase_credits(&self, actor: &Actor, input: &Value) -> Result<Value, RpcError> {
        let parsed: PurchaseCreditsInput = parse(input, "billing.purchaseCredits")?;
        if !is_request_amount(parsed.amount_cents) {
            return Err(RpcError::bad_request(
                "billing.purchaseCredits input is invalid: amountCents is not an offered amount",
            ));
        }
        if !self.provider.caps().credit_checkout {
            return Err(not_found("Credit purchases are unavailable"));
        }
        let mut inner = self.lock();
        let org = inner.org_of(actor);
        inner.require_owner(actor, &org)?;
        let url = self
            .provider
            .create_credit_checkout(parsed.amount_cents, parsed.monthly)
            .map_err(|err| conflict(err.message()))?;
        let acct = inner.account(&org);
        acct.has_customer = true;
        acct.pending_purchases.push(PendingPurchase {
            amount_cents: parsed.amount_cents,
            monthly: parsed.monthly,
        });
        Ok(to_value(&UrlOutput { url }))
    }

    fn billing_set_monthly_credits(&self, actor: &Actor, input: &Value) -> Result<Value, RpcError> {
        let parsed: SetMonthlyCreditsInput = parse(input, "billing.setMonthlyCredits")?;
        if !is_request_amount(parsed.amount_cents) {
            return Err(RpcError::bad_request(
                "billing.setMonthlyCredits input is invalid: amountCents is not an offered amount",
            ));
        }
        if let Some(expected) = parsed.expected_amount_cents
            && !is_held_amount(expected)
        {
            return Err(RpcError::bad_request(
                "billing.setMonthlyCredits input is invalid: expectedAmountCents is not a held amount",
            ));
        }
        if !self.provider.caps().set_monthly_credits {
            return Err(not_found("Monthly credits are unavailable."));
        }
        let now = now_ms();
        let mut inner = self.lock();
        let org = inner.org_of(actor);
        inner.require_owner(actor, &org)?;
        if !inner.account(&org).has_customer {
            return Err(not_found("No billing account."));
        }
        if let Some(expected) = parsed.expected_amount_cents {
            inner.apply_pending(&org, now);
            if inner.account(&org).credit_amount_cents != Some(expected) {
                return Err(conflict(
                    "Your monthly credits changed. Check the current amount and try again.",
                ));
            }
        }
        self.provider
            .set_monthly_credits(parsed.amount_cents)
            .map_err(|err| match err {
                ProviderError::NoMonthlyCredits => conflict(err.message()),
                ProviderError::CheckoutCompleted => conflict(err.message()),
            })?;
        let acct = inner.account(&org);
        acct.credit_amount_cents = Some(parsed.amount_cents);
        acct.mode = Some(BillingFunding::Credits);
        acct.has_customer = true;
        if acct.state == BillingState::None {
            acct.state = BillingState::Active;
        }
        acct.subscribed_at_ms.get_or_insert(now);
        acct.current_period_ends_at_ms = Some(now + 30 * DAY_MS);
        inner.settle_referral(&org, now);
        Ok(to_value(&OkOutput { ok: true }))
    }

    fn billing_checkout(&self, actor: &Actor, input: &Value) -> Result<Value, RpcError> {
        let parsed: CheckoutInput = parse_optional(input, "billing.checkout")?;
        let tier = parsed.tier.unwrap_or(ByokTier::Standard);
        let interval = parsed.interval.unwrap_or(ByokInterval::Month);
        if !self.provider.caps().byok_checkout {
            return Err(not_found("Checkout is unavailable"));
        }
        let amount = byok_tier_price_cents(tier, interval)
            .ok_or_else(|| not_found("Checkout is unavailable"))?;
        let mut inner = self.lock();
        let org = inner.org_of(actor);
        inner.require_owner(actor, &org)?;
        let url = self
            .provider
            .create_byok_checkout(tier, interval, amount)
            .map_err(|err| conflict(err.message()))?;
        let acct = inner.account(&org);
        acct.has_customer = true;
        acct.pending_byok = Some(PendingByok { tier, interval });
        Ok(to_value(&UrlOutput { url }))
    }

    fn billing_portal(&self, actor: &Actor, input: &Value) -> Result<Value, RpcError> {
        let _parsed: BillingClientInput = parse_optional(input, "billing.portal")?;
        let inner = self.lock();
        let org = inner.org_of(actor);
        inner.require_owner(actor, &org)?;
        if !inner
            .accounts
            .get(&org)
            .is_some_and(|acct| acct.has_customer)
        {
            return Err(not_found("No billing account"));
        }
        Ok(to_value(&UrlOutput {
            url: self.provider.create_portal(),
        }))
    }

    fn billing_end_trial(&self, actor: &Actor) -> Result<Value, RpcError> {
        if !self.provider.caps().end_trial {
            return Err(not_found("End trial is unavailable"));
        }
        let now = now_ms();
        let mut inner = self.lock();
        let org = inner.org_of(actor);
        inner.require_owner(actor, &org)?;
        if !inner.account(&org).has_customer {
            return Err(not_found("No billing account"));
        }
        self.provider
            .end_trial()
            .map_err(|err| conflict(err.message()))?;
        let acct = inner.account(&org);
        if acct.state == BillingState::Trialing {
            acct.state = BillingState::Active;
            acct.trial_ends_at_ms = None;
            acct.current_period_ends_at_ms = Some(now + 30 * DAY_MS);
        }
        acct.subscribed_at_ms.get_or_insert(now);
        let snapshot = acct.clone();
        drop(inner);
        let inner = self.lock();
        Ok(self.status_value(&inner, actor, &org, &snapshot, now))
    }

    /// Shared own-key plan change (TS `changeByokPlan`): quote
    /// re-check, smaller-allowance guard, provider apply + read-back.
    fn change_byok_plan(
        &self,
        actor: &Actor,
        resume: bool,
        quote: Option<&ByokPlanQuote>,
        target: impl FnOnce(PlanFrom) -> Option<PlanFrom>,
    ) -> Result<Value, RpcError> {
        if !self.provider.caps().change_byok_plan {
            return Err(not_found("Own-key plan changes are unavailable."));
        }
        let now = now_ms();
        let mut inner = self.lock();
        let org = inner.org_of(actor);
        inner.require_owner(actor, &org)?;
        if !inner.account(&org).has_customer {
            return Err(not_found("No billing account"));
        }
        inner.apply_pending(&org, now);
        let conflict_err = || {
            if quote.is_some() {
                conflict("Your plan changed. Review it and try again.")
            } else {
                conflict("No own-key plan to change")
            }
        };
        let (from, state, to) = {
            let acct = inner.account(&org);
            let Some((cents, interval, tier)) = subscribed_price(acct) else {
                return Err(conflict_err());
            };
            if acct.credit_amount_cents.is_some() || acct.cancel_at_period_end != resume {
                return Err(conflict_err());
            }
            let state_ok = if resume {
                acct.state == BillingState::Trialing
            } else {
                matches!(acct.state, BillingState::Active | BillingState::Trialing)
            };
            if !state_ok {
                return Err(conflict_err());
            }
            let from = PlanFrom {
                tier,
                interval,
                amount_cents: cents,
            };
            let Some(to) = target(from) else {
                return Err(conflict_err());
            };
            if let Some(quote) = quote
                && !from.quote_matches(quote, to.amount_cents, acct.state)
            {
                return Err(conflict_err());
            }
            (from, acct.state, to)
        };
        let _ = state;
        let to_allowance = byok_tier_terms(to.tier).computer_allowance_cents;
        let from_allowance = byok_tier_terms(from.tier).computer_allowance_cents;
        if to_allowance < from_allowance {
            let used = inner.account(&org).computer_used_micros;
            if used > to_allowance * 10_000 {
                return Err(conflict(
                    "This month's computer use is more than the smaller plan includes",
                ));
            }
        }
        let changed = self
            .provider
            .change_byok_plan()
            .map_err(|err| conflict(err.message()))?;
        inner.apply_pending(&org, now);
        if !changed {
            return Err(conflict_err());
        }
        let acct = inner.account(&org);
        acct.byok_tier = to.tier;
        acct.byok_interval = to.interval;
        acct.byok_price_cents = Some(to.amount_cents);
        if resume {
            acct.cancel_at_period_end = false;
        }
        let snapshot = acct.clone();
        Ok(self.status_value(&inner, actor, &org, &snapshot, now))
    }

    fn billing_switch_to_yearly(&self, actor: &Actor, input: &Value) -> Result<Value, RpcError> {
        let parsed: SwitchToYearlyInput = parse_optional(input, "billing.switchToYearly")?;
        self.change_byok_plan(actor, false, parsed.quote.as_ref(), |from| {
            let annual = byok_tier_price_cents(from.tier, ByokInterval::Year)?;
            if from.interval == ByokInterval::Month && from.amount_cents * 12 > annual {
                Some(PlanFrom {
                    tier: from.tier,
                    interval: ByokInterval::Year,
                    amount_cents: annual,
                })
            } else {
                None
            }
        })
    }

    fn billing_change_tier(&self, actor: &Actor, input: &Value) -> Result<Value, RpcError> {
        let parsed: ChangeTierInput = parse(input, "billing.changeTier")?;
        let tier = parsed.tier;
        self.change_byok_plan(actor, false, parsed.quote.as_ref(), |from| {
            let amount = byok_tier_price_cents(tier, from.interval)?;
            if tier != from.tier {
                Some(PlanFrom {
                    tier,
                    interval: from.interval,
                    amount_cents: amount,
                })
            } else {
                None
            }
        })
    }

    fn billing_renew_trial(&self, actor: &Actor, input: &Value) -> Result<Value, RpcError> {
        let parsed: RenewTrialInput = parse(input, "billing.renewTrial")?;
        let tier = parsed.tier;
        let interval = parsed.interval;
        self.change_byok_plan(actor, true, parsed.quote.as_ref(), |from| {
            if tier == from.tier && interval == from.interval {
                Some(from)
            } else {
                Some(PlanFrom {
                    tier,
                    interval,
                    amount_cents: byok_tier_price_cents(tier, interval)?,
                })
            }
        })
    }

    fn billing_claim_referral(&self, actor: &Actor, input: &Value) -> Result<Value, RpcError> {
        let parsed: CodeInput = parse(input, "billing.claimReferral")?;
        let len = parsed.code.chars().count();
        if len == 0 || len > 64 {
            return Err(RpcError::bad_request(
                "billing.claimReferral input is invalid: code must be 1 to 64 characters",
            ));
        }
        let mut inner = self.lock();
        let org = inner.org_of(actor);
        inner.claim_referral(actor, &org, &parsed.code);
        Ok(to_value(&OkOutput { ok: true }))
    }

    fn billing_redeem_credit_code(&self, actor: &Actor, input: &Value) -> Result<Value, RpcError> {
        let parsed: CodeInput = parse(input, "billing.redeemCreditCode")?;
        let code = parsed.code.trim();
        let len = code.chars().count();
        if len == 0 || len > 64 {
            return Err(RpcError::bad_request(
                "billing.redeemCreditCode input is invalid: code must be 1 to 64 characters",
            ));
        }
        let code_upper = code.to_uppercase();
        let now = now_ms();
        let mut inner = self.lock();
        let org = inner.org_of(actor);
        inner.require_owner(actor, &org)?;
        let Some(def) = inner
            .credit_codes
            .iter()
            .find(|def| def.code == code_upper)
            .cloned()
        else {
            return Err(not_found("That code isn't valid"));
        };
        let email = actor.email.trim().to_lowercase();
        let existing = inner
            .grants
            .iter()
            .find(|row| row.code.as_deref() == Some(def.code.as_str()) && row.grant.email == email)
            .map(|row| (row.grant.applied_at.is_some(), row.organization_id.clone()));
        if let Some((true, _)) = existing {
            return Err(conflict("You already redeemed this code"));
        }
        let target_org = existing
            .clone()
            .and_then(|(_, org_id)| org_id)
            .unwrap_or_else(|| org.clone());
        if existing.is_none() {
            let claims = inner
                .grants
                .iter()
                .filter(|row| row.code.as_deref() == Some(def.code.as_str()))
                .count() as i64;
            if let Some(max) = def.max_claims
                && claims >= max
            {
                return Err(conflict("This code has been fully redeemed"));
            }
            inner.next_grant += 1;
            let grant = AccessGrant {
                id: id_of(&format!("grant_{}", inner.next_grant)),
                email: email.clone(),
                credit_cents: def.credit_cents,
                free_months: 0,
                byok_tier: None,
                created_by: None,
                status: AccessGrantStatus::Pending,
                created_at: iso_ms(now),
                applied_at: None,
            };
            inner.grants.push(GrantRow {
                grant,
                code: Some(def.code.clone()),
                organization_id: Some(target_org.clone()),
                revoked: false,
                created_ms: now,
            });
        }
        // `applyAccessGrants` finishes the saved redemption (verified
        // offline); the credit lands on the target organization.
        let target = target_org.clone();
        inner.apply_access_grants(actor, &target, now);
        Ok(to_value(&RedeemCreditCodeOutput {
            credit_cents: def.credit_cents,
        }))
    }

    fn grants_list(&self, actor: &Actor) -> Result<Value, RpcError> {
        let inner = self.lock();
        inner.require_admin(actor)?;
        let mut rows: Vec<&GrantRow> = inner
            .grants
            .iter()
            .filter(|row| row.code.is_none())
            .collect();
        rows.sort_by_key(|row| std::cmp::Reverse(row.created_ms));
        rows.truncate(GRANT_LIST_LIMIT);
        let out: Vec<AccessGrant> = rows.iter().map(|row| grant_dto(row)).collect();
        Ok(to_value(&out))
    }

    fn grants_codes(&self, actor: &Actor) -> Result<Value, RpcError> {
        let inner = self.lock();
        inner.require_admin(actor)?;
        let out: Vec<CreditCodeSummary> = inner
            .credit_codes
            .iter()
            .map(|def| {
                let claims = inner
                    .grants
                    .iter()
                    .filter(|row| row.code.as_deref() == Some(def.code.as_str()))
                    .count() as i64;
                CreditCodeSummary {
                    url: format!("{WEB_ORIGIN}/redeem/{}", def.code),
                    code: def.code.clone(),
                    credit_cents: def.credit_cents,
                    claims,
                    max_claims: def.max_claims,
                }
            })
            .collect();
        Ok(to_value(&out))
    }

    fn grants_create(&self, actor: &Actor, input: &Value) -> Result<Value, RpcError> {
        let parsed: AccessGrantInput = parse(input, "accessGrants.create")?;
        let inner_ref_check = self.lock();
        inner_ref_check.require_admin(actor)?;
        drop(inner_ref_check);
        let email = parsed.email.trim().to_lowercase();
        if !valid_email(&email) {
            return Err(RpcError::bad_request(
                "accessGrants.create input is invalid: email is not valid",
            ));
        }
        if !(0..=100_000).contains(&parsed.credit_cents) {
            return Err(RpcError::bad_request(
                "accessGrants.create input is invalid: creditCents out of range",
            ));
        }
        if !(0..=12).contains(&parsed.free_months) {
            return Err(RpcError::bad_request(
                "accessGrants.create input is invalid: freeMonths out of range",
            ));
        }
        if parsed.credit_cents == 0 && parsed.free_months == 0 {
            return Err(RpcError::bad_request("Grant credits, free months, or both"));
        }
        let now = now_ms();
        let mut inner = self.lock();
        inner.next_grant += 1;
        let grant = AccessGrant {
            id: id_of(&format!("grant_{}", inner.next_grant)),
            email,
            credit_cents: parsed.credit_cents,
            free_months: parsed.free_months,
            byok_tier: None,
            created_by: Some(actor.email.clone()),
            status: AccessGrantStatus::Pending,
            created_at: iso_ms(now),
            applied_at: None,
        };
        inner.grants.push(GrantRow {
            grant,
            code: None,
            organization_id: None,
            revoked: false,
            created_ms: now,
        });
        let row = inner.grants.last().expect("just pushed");
        Ok(to_value(&grant_dto(row)))
    }

    fn grants_revoke(&self, actor: &Actor, input: &Value) -> Result<Value, RpcError> {
        let parsed: RevokeGrantInput = parse(input, "accessGrants.revoke")?;
        let now = now_ms();
        let mut inner = self.lock();
        inner.require_admin(actor)?;
        let Some(row) = inner
            .grants
            .iter_mut()
            .find(|row| row.grant.id == parsed.id)
        else {
            return Err(not_found("Grant not found"));
        };
        if row.revoked {
            return Ok(to_value(&grant_dto(row)));
        }
        if row.grant.applied_at.is_some() {
            return Err(conflict("Already applied"));
        }
        row.revoked = true;
        row.grant.status = AccessGrantStatus::Revoked;
        let _ = now;
        Ok(to_value(&grant_dto(row)))
    }

    fn usage_list(&self, actor: &Actor) -> Result<Value, RpcError> {
        let inner = self.lock();
        let space = actor.space_id.as_str();
        let user = actor.user_id.as_str();
        let mut rows: Vec<&UsageRow> = inner
            .usage
            .iter()
            .filter(|row| row.space_id == space && row.user_id == user)
            .collect();
        rows.sort_by_key(|row| std::cmp::Reverse(row.created_ms));
        rows.truncate(100);
        let out: Vec<UsageRecord> = rows.iter().map(|row| row.record.clone()).collect();
        Ok(to_value(&out))
    }

    fn usage_summary(&self, actor: &Actor) -> Result<Value, RpcError> {
        let inner = self.lock();
        let space = actor.space_id.as_str();
        let user = actor.user_id.as_str();
        let rows: Vec<&UsageRow> = inner
            .usage
            .iter()
            .filter(|row| row.space_id == space && row.user_id == user)
            .collect();
        let runs = distinct_runs(&rows);
        let totals = summary_totals(&rows, None);
        let mut by_model: BTreeMap<(String, String), Vec<&UsageRow>> = BTreeMap::new();
        for row in &rows {
            by_model
                .entry((row.record.provider.clone(), row.record.model.clone()))
                .or_default()
                .push(row);
        }
        let mut models: Vec<UsageSummaryModel> = by_model
            .into_iter()
            .map(|((provider, model), group)| {
                let media = media_counts(&group, None);
                let sums = complete_sums(&group, media);
                UsageSummaryModel {
                    provider,
                    model,
                    input_tokens: sums.input_tokens,
                    output_tokens: sums.output_tokens,
                    total_tokens: sums.total_tokens,
                    cost_usd: sums.cost_usd,
                    model_calls: sums.model_calls,
                }
            })
            .collect();
        models.sort_by(|a, b| {
            (b.total_tokens.unwrap_or(0), b.model_calls.unwrap_or(0))
                .cmp(&(a.total_tokens.unwrap_or(0), a.model_calls.unwrap_or(0)))
        });
        Ok(to_value(&UsageSummary {
            totals,
            runs,
            models: Some(models),
        }))
    }

    #[allow(clippy::type_complexity)]
    fn usage_breakdown(&self, actor: &Actor, input: &Value) -> Result<Value, RpcError> {
        let parsed: UsageBreakdownInput = parse(input, "usage.breakdown")?;
        for value in [&parsed.provider, &parsed.model] {
            if let Some(text) = value
                && text.is_empty()
            {
                return Err(RpcError::bad_request(
                    "usage.breakdown input is invalid: provider/model must not be empty",
                ));
            }
        }
        let inner = self.lock();
        let user = actor.user_id.as_str();
        let spaces: Vec<String> = match &parsed.space_id {
            Some(space) => vec![space.as_str().to_owned()],
            None => inner
                .user_spaces
                .get(user)
                .cloned()
                .unwrap_or_else(|| vec![actor.space_id.as_str().to_owned()]),
        };
        let now = now_ms();
        let today = day_key(now);
        let (first_day, unit, since_ms) = match parsed.range {
            UsageDateRange::Today => (today.clone(), UsageOverTimeUnit::Day, day_start_ms(&today)),
            UsageDateRange::SevenDays => (
                day_offset(&today, -6),
                UsageOverTimeUnit::Day,
                day_start_ms(&day_offset(&today, -6)),
            ),
            UsageDateRange::ThirtyDays => (
                day_offset(&today, -29),
                UsageOverTimeUnit::Day,
                day_start_ms(&day_offset(&today, -29)),
            ),
            UsageDateRange::All => {
                let earliest = inner
                    .usage
                    .iter()
                    .filter(|row| {
                        row.user_id == user
                            && spaces.contains(&row.space_id)
                            && row.created_ms <= now
                    })
                    .map(|row| row.created_ms)
                    .min();
                let first = earliest.map(day_key).unwrap_or_else(|| today.clone());
                let span_days = days_between(&first, &today);
                let unit = if span_days > 60 {
                    UsageOverTimeUnit::Month
                } else {
                    UsageOverTimeUnit::Day
                };
                (first, unit, i64::MIN)
            }
        };
        let days = day_range(&first_day, &today);
        let in_range: Vec<&UsageRow> = inner
            .usage
            .iter()
            .filter(|row| {
                row.user_id == user
                    && spaces.contains(&row.space_id)
                    && row.created_ms <= now
                    && row.created_ms >= since_ms
            })
            .collect();
        let selected: Vec<&UsageRow> = in_range
            .iter()
            .copied()
            .filter(|row| {
                parsed
                    .provider
                    .as_ref()
                    .is_none_or(|p| &row.record.provider == p)
                    && parsed.model.as_ref().is_none_or(|m| &row.record.model == m)
                    && parsed.bot_id.as_ref().is_none_or(|bot| {
                        bot.is_none() || row.record.bot_id.as_ref() == bot.as_ref()
                    })
            })
            .collect();
        // Bots + model options list everything in range (TS `calls` CTE).
        let mut bot_groups: BTreeMap<String, Vec<&UsageRow>> = BTreeMap::new();
        for row in &in_range {
            if let Some(bot) = &row.record.bot_id {
                bot_groups
                    .entry(bot.as_str().to_owned())
                    .or_default()
                    .push(row);
            }
        }
        let mut bots: Vec<UsageBreakdownBot> = bot_groups
            .into_iter()
            .map(|(bot_id, group)| {
                let (name, deleted) = inner
                    .bots
                    .get(&bot_id)
                    .cloned()
                    .unwrap_or_else(|| (String::new(), true));
                let sums = breakdown_sums(&group, None);
                UsageBreakdownBot {
                    id: id_of(&bot_id),
                    name: Some(name).filter(|n| !n.is_empty()),
                    deleted,
                    runs: distinct_runs(&group),
                    input_tokens: sums.input_tokens,
                    output_tokens: sums.output_tokens,
                    total_tokens: sums.total_tokens,
                    cost_usd: sums.cost_usd,
                    model_calls: sums.model_calls.unwrap_or(0),
                }
            })
            .collect();
        bots.sort_by(|a, b| {
            (b.total_tokens.unwrap_or(0), b.model_calls)
                .cmp(&(a.total_tokens.unwrap_or(0), a.model_calls))
        });
        let mut option_keys: Vec<(String, String)> = Vec::new();
        for row in &in_range {
            let key = (row.record.provider.clone(), row.record.model.clone());
            if !option_keys.contains(&key) {
                option_keys.push(key);
            }
        }
        let mut sorted_options = option_keys.clone();
        sorted_options.sort_by(|a, b| {
            let score = |key: &(String, String)| {
                let group: Vec<&UsageRow> = in_range
                    .iter()
                    .copied()
                    .filter(|row| row.record.provider == key.0 && row.record.model == key.1)
                    .collect();
                let sums = breakdown_sums(&group, None);
                (
                    sums.total_tokens.unwrap_or(0),
                    sums.model_calls.unwrap_or(0),
                )
            };
            score(b).cmp(&score(a))
        });
        let model_options: Vec<UsageBreakdownModelOption> = sorted_options
            .into_iter()
            .map(|(provider, model)| UsageBreakdownModelOption { provider, model })
            .collect();

        let totals_measures = breakdown_sums(&selected, None);
        // A few calls without a count must not blank the token total.
        let tokens_partial =
            totals_measures.total_complete == Some(false) && totals_measures.total_sum.is_some();
        let totals = UsageBreakdownTotals {
            input_tokens: totals_measures.input_tokens,
            output_tokens: totals_measures.output_tokens,
            total_tokens: if tokens_partial {
                totals_measures.total_sum
            } else {
                totals_measures.total_tokens
            },
            cost_usd: totals_measures.cost_usd,
            model_calls: totals_measures.model_calls.unwrap_or(0),
            runs: distinct_runs(&selected),
            tokens_partial: Some(tokens_partial).filter(|partial| *partial),
            unpriced_calls: Some(
                selected
                    .iter()
                    .filter(|row| row.record.cost_usd.is_none())
                    .count() as i64,
            ),
        };
        let totals = if selected.is_empty() {
            UsageBreakdownTotals {
                input_tokens: Some(0),
                output_tokens: Some(0),
                total_tokens: Some(0),
                cost_usd: Some(0.0),
                model_calls: 0,
                runs: 0,
                tokens_partial: None,
                unpriced_calls: Some(0),
            }
        } else {
            totals
        };

        let mut model_groups: BTreeMap<(String, String), Vec<&UsageRow>> = BTreeMap::new();
        for row in &selected {
            model_groups
                .entry((row.record.provider.clone(), row.record.model.clone()))
                .or_default()
                .push(row);
        }
        let mut models: Vec<UsageBreakdownModel> = model_groups
            .into_iter()
            .map(|((provider, model), group)| {
                let sums = breakdown_sums(&group, None);
                let cached_complete = group.iter().all(|row| {
                    is_media_row(row)
                        || row.record.cache_read_tokens.is_some_and(|cached| {
                            cached > 0 || (cached == 0 && row.record.total_tokens.is_some())
                        })
                });
                let cached_sum: Option<i64> = {
                    let mut total = 0i64;
                    let mut seen = false;
                    for row in &group {
                        if let Some(cached) = row.record.cache_read_tokens {
                            total += cached;
                            seen = true;
                        }
                    }
                    seen.then_some(total)
                };
                UsageBreakdownModel {
                    provider,
                    model,
                    input_tokens: sums.input_tokens,
                    output_tokens: sums.output_tokens,
                    total_tokens: sums.total_tokens,
                    cost_usd: sums.cost_usd,
                    model_calls: sums.model_calls.unwrap_or(0),
                    cached_tokens: if cached_complete { cached_sum } else { None },
                }
            })
            .collect();
        models.sort_by(|a, b| {
            (b.total_tokens.unwrap_or(0), b.model_calls)
                .cmp(&(a.total_tokens.unwrap_or(0), a.model_calls))
        });

        let mut routine_groups: BTreeMap<
            (Option<String>, Option<String>, Option<String>),
            Vec<&UsageRow>,
        > = BTreeMap::new();
        for row in &selected {
            routine_groups
                .entry((
                    row.routine_id.as_ref().map(|id| id.as_str().to_owned()),
                    row.routine_name.clone(),
                    row.routine_bot_name.clone(),
                ))
                .or_default()
                .push(row);
        }
        let mut routines: Vec<UsageBreakdownRoutine> = routine_groups
            .into_iter()
            .map(|((routine_id, name, bot_name), group)| {
                let sums = breakdown_sums(&group, None);
                UsageBreakdownRoutine {
                    id: routine_id.as_deref().map(id_of),
                    name,
                    bot_name,
                    runs: distinct_runs(&group),
                    input_tokens: sums.input_tokens,
                    output_tokens: sums.output_tokens,
                    total_tokens: sums.total_tokens,
                    cost_usd: sums.cost_usd,
                    model_calls: sums.model_calls.unwrap_or(0),
                }
            })
            .collect();
        routines.sort_by(|a, b| {
            a.id.is_none().cmp(&b.id.is_none()).then_with(|| {
                (b.total_tokens.unwrap_or(0), b.model_calls)
                    .cmp(&(a.total_tokens.unwrap_or(0), a.model_calls))
            })
        });

        let mut over_time: Vec<UsageBreakdownPoint> = Vec::new();
        for day in &days {
            let date = if unit == UsageOverTimeUnit::Month {
                format!("{}-01", &day[..7])
            } else {
                day.clone()
            };
            let day_rows: Vec<&UsageRow> = selected
                .iter()
                .copied()
                .filter(|row| day_key(row.created_ms) == *day)
                .collect();
            let sums = breakdown_sums(&day_rows, Some(0));
            let point = UsageBreakdownPoint {
                date: date.clone(),
                input_tokens: sums.input_tokens,
                output_tokens: sums.output_tokens,
                total_tokens: sums.total_tokens,
                cost_usd: sums.cost_usd,
                model_calls: sums.model_calls.unwrap_or(0),
            };
            match over_time.last_mut() {
                Some(last) if last.date == date => {
                    last.model_calls += point.model_calls;
                    last.input_tokens = add_opt(last.input_tokens, point.input_tokens);
                    last.output_tokens = add_opt(last.output_tokens, point.output_tokens);
                    last.total_tokens = add_opt(last.total_tokens, point.total_tokens);
                    last.cost_usd = add_opt_f64(last.cost_usd, point.cost_usd);
                }
                _ => over_time.push(point),
            }
        }

        Ok(to_value(&UsageBreakdown {
            range: parsed.range,
            bots,
            model_options,
            totals,
            models,
            routines,
            over_time_unit: unit,
            over_time,
        }))
    }

    fn usage_limits(&self, actor: &Actor, input: &Value) -> Result<Value, RpcError> {
        let parsed: Option<PlanLimitsInput> = if input.is_null() {
            None
        } else {
            Some(parse(input, "usage.limits")?)
        };
        let inner = self.lock();
        let user = actor.user_id.as_str();
        let include_unavailable = parsed
            .as_ref()
            .and_then(|input| input.include_unavailable)
            .unwrap_or(false);
        let only = parsed.as_ref().and_then(|input| {
            input
                .credential_id
                .as_ref()
                .map(|id| id.as_str().to_owned())
        });
        let mut out: Vec<PlanLimits> = Vec::new();
        if let Some(creds) = inner.plan_credentials.get(user) {
            for cred in creds {
                if only.as_deref().is_some_and(|id| id != cred.credential_id) {
                    continue;
                }
                let readable = !cred.windows.is_empty();
                if !readable && !include_unavailable {
                    continue;
                }
                out.push(PlanLimits {
                    credential_id: cred.credential_id.clone(),
                    name: cred.name.clone(),
                    label: cred.label.clone(),
                    status: Some(cred.status),
                    fetched_at: Some(cred.fetched_at.clone()),
                    windows: cred.windows.clone(),
                });
            }
        }
        Ok(to_value(&out))
    }

    fn spending_get(&self, actor: &Actor) -> Result<Value, RpcError> {
        let inner = self.lock();
        Ok(to_value(&spending_status_of(
            &inner,
            actor.user_id.as_str(),
            now_ms(),
        )))
    }

    fn spending_set(&self, actor: &Actor, input: &Value) -> Result<Value, RpcError> {
        // TS `.strict()`: unknown keys at either level are invalid.
        let object_map = input.as_object();
        let strict_ok = object_map.is_some_and(|map| {
            map.keys().all(|key| key == "limit")
                && map.get("limit").is_none_or(|limit| {
                    limit.is_null()
                        || limit.as_object().is_some_and(|inner_map| {
                            inner_map
                                .keys()
                                .all(|key| ["amount", "currency", "period"].contains(&key.as_str()))
                        })
                })
        });
        if !strict_ok {
            return Err(RpcError::bad_request(
                "spendingLimit.set input is invalid: unknown fields",
            ));
        }
        let parsed: SetSpendingLimitInput = parse(input, "spendingLimit.set")?;
        if let Some(limit) = &parsed.limit
            && (limit.amount <= 0 || limit.amount > MAX_SPENDING_LIMIT)
        {
            return Err(RpcError::bad_request(
                "spendingLimit.set input is invalid: amount out of range",
            ));
        }
        let now = now_ms();
        let mut inner = self.lock();
        let user = actor.user_id.as_str().to_owned();
        match parsed.limit {
            None => {
                inner.limits.remove(&user);
            }
            Some(limit) => {
                let current_period = inner.limits.get(&user).map(|stored| stored.limit.period);
                let restart = limit.period == SpendingPeriod::None_
                    && current_period != Some(SpendingPeriod::None_);
                let starts_at_ms = match inner.limits.get(&user) {
                    Some(stored) if !restart => stored.starts_at_ms,
                    _ => now,
                };
                inner.limits.insert(
                    user.clone(),
                    StoredLimit {
                        limit,
                        starts_at_ms,
                    },
                );
            }
        }
        Ok(to_value(&spending_status_of(&inner, &user, now)))
    }

    fn spending_payments(&self, actor: &Actor) -> Result<Value, RpcError> {
        let inner = self.lock();
        let user = actor.user_id.as_str();
        let mut rows: Vec<&StoredPayment> = inner
            .payments
            .get(user)
            .map(|payments| {
                payments
                    .iter()
                    .filter(|payment| !payment.released)
                    .collect()
            })
            .unwrap_or_default();
        rows.sort_by(|a, b| {
            b.created_ms
                .cmp(&a.created_ms)
                .then_with(|| b.id.cmp(&a.id))
        });
        rows.truncate(PAYMENTS_TAKE);
        let out: Vec<SpendingPayment> = rows
            .iter()
            .map(|payment| SpendingPayment {
                id: payment.id.clone(),
                site: payment.site.clone(),
                amount: payment.amount,
                currency: payment.currency.clone(),
                bot_name: inner
                    .bots
                    .get(&payment.bot_id)
                    .filter(|(_, deleted)| !*deleted)
                    .map(|(name, _)| name.clone()),
                created_at: iso_date(payment.created_ms),
            })
            .collect();
        Ok(to_value(&out))
    }

    fn wallet_status(&self, actor: &Actor) -> Result<Value, RpcError> {
        if !self.wallet.configured() {
            return Ok(to_value(&PaymentWalletStatus::Disconnected));
        }
        let now = now_ms();
        let mut inner = self.lock();
        let user = actor.user_id.as_str().to_owned();
        let status = wallet_status_of(&mut inner, &user, now, self.wallet.as_ref());
        Ok(to_value(&status))
    }

    fn wallet_connect(&self, actor: &Actor) -> Result<Value, RpcError> {
        if !self.wallet.configured() {
            return Err(not_found("Payment wallet is unavailable"));
        }
        let begin = self.wallet.begin_connect();
        if !valid_https_url(&begin.verification_url) {
            return Err(RpcError::bad_request("Could not open wallet sign-in."));
        }
        let now = now_ms();
        let expires_at_ms = now + begin.expires_in_ms;
        let interval_ms = begin.interval_ms.max(1_000);
        let mut inner = self.lock();
        let user = actor.user_id.as_str().to_owned();
        inner.wallets.insert(
            user,
            WalletRow::Connecting {
                verification_url: begin.verification_url.clone(),
                user_code: begin.user_code.clone(),
                expires_at_ms,
                next_poll_at_ms: now + interval_ms,
                interval_ms: begin.interval_ms,
            },
        );
        Ok(to_value(&PaymentWalletStatus::Connecting {
            verification_url: begin.verification_url,
            user_code: begin.user_code,
            expires_at: iso_date(expires_at_ms),
        }))
    }

    fn wallet_disconnect(&self, actor: &Actor) -> Result<Value, RpcError> {
        let mut inner = self.lock();
        inner.wallets.remove(actor.user_id.as_str());
        Ok(to_value(&PaymentWalletStatus::Disconnected))
    }
}

#[derive(Clone, Debug, serde::Deserialize)]
struct RevokeGrantInput {
    id: Id,
}

/// TS `accessGrantDto`: status reads revoked > applied > pending.
fn grant_dto(row: &GrantRow) -> AccessGrant {
    let mut grant = row.grant.clone();
    grant.status = if row.revoked {
        AccessGrantStatus::Revoked
    } else if grant.applied_at.is_some() {
        AccessGrantStatus::Applied
    } else {
        AccessGrantStatus::Pending
    };
    grant
}

fn is_media_row(row: &UsageRow) -> bool {
    matches!(
        row.record.operation_kind,
        Some(UsageOperationKind::Image) | Some(UsageOperationKind::Video)
    )
}

/// Distinct runs by parent run first (TS summary `runGroups`).
fn distinct_runs(rows: &[&UsageRow]) -> i64 {
    let mut seen: HashSet<String> = HashSet::new();
    for row in rows {
        let key = row
            .record
            .parent_run_id
            .clone()
            .or_else(|| row.record.run_id.as_ref().map(|id| id.as_str().to_owned()));
        if let Some(key) = key
            && !key.is_empty()
        {
            seen.insert(key);
        }
    }
    seen.len() as i64
}

#[derive(Debug, Clone, Copy, Default)]
struct MediaCounts {
    all: i64,
    unpriced: i64,
}

fn media_counts(rows: &[&UsageRow], filter: Option<(&str, &str)>) -> MediaCounts {
    let mut counts = MediaCounts::default();
    for row in rows {
        if !is_media_row(row) {
            continue;
        }
        if let Some((provider, model)) = filter
            && (row.record.provider != provider || row.record.model != model)
        {
            continue;
        }
        counts.all += 1;
        if row.record.cost_usd.is_none() {
            counts.unpriced += 1;
        }
    }
    counts
}

/// TS summary `completeSums`: a field reads null unless every
/// counted call has it (media rows excuse tokens, unpriced media
/// excuses only cost); an empty group reads zero.
fn complete_sums(rows: &[&UsageRow], media: MediaCounts) -> UsageTotals {
    let total = rows.len() as i64;
    let complete = |present: i64, extra: i64| -> bool { present + extra == total };
    let int_field = |get: &dyn Fn(&UsageRecord) -> Option<i64>, extra: i64| -> Option<i64> {
        let present = rows.iter().filter(|row| get(&row.record).is_some()).count() as i64;
        if !complete(present, extra) {
            return None;
        }
        let sum: Option<i64> = rows
            .iter()
            .filter_map(|row| get(&row.record))
            .reduce(|a, b| a + b);
        // A media-only group has no figure at all: null, not zero.
        match sum {
            Some(value) => Some(value),
            None if total == 0 => Some(0),
            None => None,
        }
    };
    let cost_present = rows
        .iter()
        .filter(|row| row.record.cost_usd.is_some())
        .count() as i64;
    let cost_usd = if complete(cost_present, media.unpriced) {
        let sum: Option<f64> = rows
            .iter()
            .filter_map(|row| row.record.cost_usd)
            .reduce(|a, b| a + b);
        match sum {
            Some(value) => Some(value),
            None if total == 0 => Some(0.0),
            None => None,
        }
    } else {
        None
    };
    UsageTotals {
        input_tokens: int_field(&|record| record.input_tokens, media.all),
        output_tokens: int_field(&|record| record.output_tokens, media.all),
        total_tokens: int_field(&|record| record.total_tokens, media.all),
        cost_usd,
        model_calls: Some(total),
    }
}

fn summary_totals(rows: &[&UsageRow], _filter: Option<(&str, &str)>) -> UsageTotals {
    complete_sums(rows, media_counts(rows, None))
}

/// Breakdown measures (TS `totalsOf`): a field is complete when
/// every row has it or is media; empty groups read zero.
#[derive(Debug, Clone, Copy)]
struct BreakdownSums {
    input_tokens: Option<i64>,
    output_tokens: Option<i64>,
    total_tokens: Option<i64>,
    total_sum: Option<i64>,
    total_complete: Option<bool>,
    cost_usd: Option<f64>,
    model_calls: Option<i64>,
}

/// `nothing` is what a complete-but-empty figure reads as: chart
/// points pass 0 (TS `totalsOf(point, 0)`), model/bot groups null.
fn breakdown_sums(rows: &[&UsageRow], nothing: Option<i64>) -> BreakdownSums {
    let field = |get: &dyn Fn(&UsageRecord) -> Option<i64>| -> (Option<i64>, Option<i64>, bool) {
        let present_complete = rows
            .iter()
            .all(|row| get(&row.record).is_some() || is_media_row(row));
        let sum: Option<i64> = rows
            .iter()
            .filter_map(|row| get(&row.record))
            .reduce(|a, b| a + b);
        let value = if present_complete {
            sum.or(nothing)
        } else {
            None
        };
        (value, sum, present_complete)
    };
    let (input_tokens, _, _) = field(&|record| record.input_tokens);
    let (output_tokens, _, _) = field(&|record| record.output_tokens);
    let (total_tokens, total_sum, total_is_complete) = field(&|record| record.total_tokens);
    let cost_complete = rows
        .iter()
        .all(|row| row.record.cost_usd.is_some() || is_media_row(row));
    let cost_usd = if cost_complete {
        let sum: Option<f64> = rows
            .iter()
            .filter_map(|row| row.record.cost_usd)
            .reduce(|a, b| a + b);
        match sum {
            Some(value) => Some(value),
            None => nothing.map(|_| 0.0),
        }
    } else {
        None
    };
    BreakdownSums {
        input_tokens,
        output_tokens,
        total_tokens,
        total_sum,
        total_complete: Some(total_is_complete),
        cost_usd,
        model_calls: Some(rows.len() as i64),
    }
}

fn add_opt(a: Option<i64>, b: Option<i64>) -> Option<i64> {
    match (a, b) {
        (Some(x), Some(y)) => Some(x + y),
        _ => None,
    }
}

fn add_opt_f64(a: Option<f64>, b: Option<f64>) -> Option<f64> {
    match (a, b) {
        (Some(x), Some(y)) => Some(x + y),
        _ => None,
    }
}

/// UTC day key `YYYY-MM-DD` for the usage chart.
fn day_key(ms: i64) -> String {
    iso_ms(ms)[..10].to_owned()
}

fn day_offset(day: &str, offset_days: i64) -> String {
    let ms = parse_ms(&format!("{day}T00:00:00.000Z")) + offset_days * DAY_MS;
    day_key(ms)
}

fn day_start_ms(day: &str) -> i64 {
    parse_ms(&format!("{day}T00:00:00.000Z"))
}

fn days_between(first: &str, last: &str) -> i64 {
    (day_start_ms(last) - day_start_ms(first)) / DAY_MS
}

fn day_range(first_day: &str, last_day: &str) -> Vec<String> {
    let mut days = Vec::new();
    let mut day = first_day.to_owned();
    loop {
        days.push(day.clone());
        if day.as_str() >= last_day {
            break;
        }
        day = day_offset(&day, 1);
    }
    days
}

/// TS `spendingPeriodStart`: pick the first wall date, then resolve midnight
/// on that date. Its offset can differ from the current offset across DST.
fn spending_period_start_ms(
    period: SpendingPeriod,
    starts_at_ms: i64,
    timezone: Option<&str>,
    now: i64,
) -> i64 {
    if period == SpendingPeriod::None_ {
        return starts_at_ms;
    }
    let zone = timezone
        .and_then(|name| TimeZone::get(name).ok())
        .unwrap_or(TimeZone::UTC);
    let Ok(now) = Timestamp::from_millisecond(now) else {
        return starts_at_ms;
    };
    let today = zone.to_datetime(now).date();
    let first = match period {
        SpendingPeriod::Day => today,
        SpendingPeriod::Week => today
            .checked_sub(Span::new().days(today.weekday().to_monday_zero_offset()))
            .unwrap_or(today),
        SpendingPeriod::Month => today.first_of_month(),
        SpendingPeriod::None_ => unreachable!("handled above"),
    };
    let midnight = first.at(0, 0, 0, 0);
    zone.to_timestamp(midnight)
        .or_else(|_| TimeZone::UTC.to_timestamp(midnight))
        .map_or(starts_at_ms, |start| start.as_millisecond())
}

/// TS `spendingStatus`: spent counts the limit's currency since the
/// period start; shown once the user can pay or already set a limit.
fn spending_status_of(inner: &Inner, user: &str, now: i64) -> SpendingStatus {
    let stored = inner.limits.get(user);
    let limit = stored.map(|stored| stored.limit.clone());
    let spent = match stored {
        Some(stored) => {
            let since = spending_period_start_ms(
                stored.limit.period,
                stored.starts_at_ms,
                inner.timezones.get(user).map(String::as_str),
                now,
            );
            inner
                .payments
                .get(user)
                .map(|payments| {
                    payments
                        .iter()
                        .filter(|payment| {
                            !payment.released
                                && payment.currency == spending_currency_str(stored.limit.currency)
                                && payment.created_ms >= since
                        })
                        .map(|payment| payment.amount)
                        .sum()
                })
                .unwrap_or(0)
        }
        None => 0,
    };
    let shown = stored.is_some()
        || inner.has_card.contains(user)
        || matches!(inner.wallets.get(user), Some(WalletRow::Connected { .. }))
        || inner
            .payments
            .get(user)
            .is_some_and(|payments| payments.iter().any(|payment| !payment.released));
    SpendingStatus {
        limit,
        spent,
        shown,
    }
}

fn spending_currency_str(currency: rakazo_contracts::billing::SpendingCurrency) -> &'static str {
    match currency {
        rakazo_contracts::billing::SpendingCurrency::Usd => "usd",
        rakazo_contracts::billing::SpendingCurrency::Eur => "eur",
        rakazo_contracts::billing::SpendingCurrency::Gbp => "gbp",
        rakazo_contracts::billing::SpendingCurrency::Ils => "ils",
    }
}

/// TS `WalletVerificationUrlSchema`: an https URL with no credentials.
fn valid_https_url(url: &str) -> bool {
    let Some(rest) = url.trim().strip_prefix("https://") else {
        return false;
    };
    !rest.is_empty()
        && !rest.contains('@')
        && rest.len() <= 2048
        && !rest.chars().any(char::is_whitespace)
}

/// TS `paymentWalletStatus`: a pending sign-in advances by polling
/// once due; expired or unreadable rows read as disconnected.
fn wallet_status_of(
    inner: &mut Inner,
    user: &str,
    now: i64,
    wallet: &dyn PaymentWalletProvider,
) -> PaymentWalletStatus {
    let row = match inner.wallets.get(user).cloned() {
        Some(row) => row,
        None => return PaymentWalletStatus::Disconnected,
    };
    match row {
        WalletRow::Connected { connected_at } => PaymentWalletStatus::Connected {
            connected_at: IsoDate::new(connected_at)
                .unwrap_or_else(|_| iso_date(parse_ms(SEED_TIME))),
        },
        WalletRow::Connecting {
            verification_url,
            user_code,
            expires_at_ms,
            next_poll_at_ms,
            interval_ms,
        } => {
            if expires_at_ms <= now || !valid_https_url(&verification_url) {
                inner.wallets.remove(user);
                return PaymentWalletStatus::Disconnected;
            }
            let connecting = PaymentWalletStatus::Connecting {
                verification_url: verification_url.clone(),
                user_code: user_code.clone(),
                expires_at: iso_date(expires_at_ms),
            };
            if next_poll_at_ms > now {
                return connecting;
            }
            match wallet.poll_connect() {
                WalletPoll::Pending => {
                    let interval = interval_ms.max(1_000);
                    inner.wallets.insert(
                        user.to_owned(),
                        WalletRow::Connecting {
                            verification_url,
                            user_code,
                            expires_at_ms,
                            next_poll_at_ms: now + interval,
                            interval_ms: interval,
                        },
                    );
                    connecting
                }
                WalletPoll::Connected => {
                    let connected_at = iso_ms(now);
                    inner.wallets.insert(
                        user.to_owned(),
                        WalletRow::Connected {
                            connected_at: connected_at.clone(),
                        },
                    );
                    PaymentWalletStatus::Connected {
                        connected_at: IsoDate::new(connected_at).expect("generated ISO"),
                    }
                }
                WalletPoll::Denied => {
                    inner.wallets.remove(user);
                    PaymentWalletStatus::Disconnected
                }
            }
        }
    }
}

/// Axum state for the billing routers.
#[derive(Clone)]
pub struct Billing2State {
    pub store: Arc<Billing2Store>,
}

/// Router with a freshly seeded store (unguarded legacy mount; see
/// the module doc for the fixture-actor fallback).
pub fn router() -> Router {
    router_with_store(Arc::new(Billing2Store::new_seeded()))
}

/// Router over a caller-supplied store.
pub fn router_with_store(store: Arc<Billing2Store>) -> Router {
    build_router(store, None, false)
}

/// The PG billing service's procedures (BIL-9/BIL-10/
/// BIL-12): served by `billing_pg` in PG mode, so the
/// memory twin must not register them again (axum
/// refuses overlapping routes).
const PG_BILLING_PROCEDURES: [(&str, &str); 22] = [
    ("usage", "limits"),
    ("usage", "list"),
    ("usage", "summary"),
    ("usage", "breakdown"),
    ("billing", "status"),
    ("billing", "refresh"),
    ("billing", "computerUsage"),
    ("billing", "claimReferral"),
    ("billing", "redeemCreditCode"),
    ("billing", "checkout"),
    ("billing", "selectFunding"),
    ("billing", "purchaseCredits"),
    ("billing", "setMonthlyCredits"),
    ("billing", "portal"),
    ("billing", "endTrial"),
    ("billing", "switchToYearly"),
    ("billing", "changeTier"),
    ("billing", "renewTrial"),
    ("accessGrants", "list"),
    ("accessGrants", "codes"),
    ("accessGrants", "create"),
    ("accessGrants", "revoke"),
];

/// PG-mode router: the procedures `billing_pg` serves
/// are left to it; the rest stay on the memory twin
/// until their packages land.
pub fn router_with_store_pg(store: Arc<Billing2Store>) -> Router {
    build_router(store, None, true)
}

/// The store router for the app's mode (PG-mode skips
/// the procedures `billing_pg` serves).
pub fn router_for_mode(store: Arc<Billing2Store>, pg_mode: bool) -> Router {
    build_router(store, None, pg_mode)
}

/// Router with the `signedIn` guard layered over these procedures.
pub fn router_with_guard(store: Arc<Billing2Store>, guard: SignedInGuard) -> Router {
    build_router(store, Some(guard), false)
}

fn build_router(
    store: Arc<Billing2Store>,
    guard: Option<SignedInGuard>,
    skip_pg: bool,
) -> Router {
    let mut router = Router::new();
    for (domain, procedure) in [
        ("billing", "status"),
        ("billing", "refresh"),
        ("billing", "computerUsage"),
        ("billing", "selectFunding"),
        ("billing", "purchaseCredits"),
        ("billing", "setMonthlyCredits"),
        ("billing", "checkout"),
        ("billing", "portal"),
        ("billing", "endTrial"),
        ("billing", "switchToYearly"),
        ("billing", "changeTier"),
        ("billing", "renewTrial"),
        ("billing", "claimReferral"),
        ("billing", "redeemCreditCode"),
        ("accessGrants", "list"),
        ("accessGrants", "codes"),
        ("accessGrants", "create"),
        ("accessGrants", "revoke"),
        ("usage", "list"),
        ("usage", "summary"),
        ("usage", "breakdown"),
        ("usage", "limits"),
        ("spendingLimit", "get"),
        ("spendingLimit", "set"),
        ("spendingLimit", "payments"),
        ("paymentWallet", "status"),
        ("paymentWallet", "connect"),
        ("paymentWallet", "disconnect"),
    ] {
        if skip_pg && PG_BILLING_PROCEDURES.contains(&(domain, procedure)) {
            continue;
        }
        let path = format!("/rpc/{domain}/{procedure}");
        router = router.route(&path, procedure_route(domain, procedure));
    }
    let router = router.with_state(Billing2State { store });
    match guard {
        Some(guard) => router.layer(middleware::from_fn_with_state(guard, signed_in_guard)),
        None => router,
    }
}

/// One static procedure route. Static segments win over the generic
/// `/rpc/{domain}/{procedure}` route in rpc.rs (matchit priority).
fn procedure_route(domain: &'static str, procedure: &'static str) -> MethodRouter<Billing2State> {
    post(
        move |State(state): State<Billing2State>,
              actor: Option<Extension<ActorContext>>,
              body: Bytes| async move {
            let actor = actor
                .map(|Extension(ctx)| ctx.actor)
                .unwrap_or_else(fixture_actor);
            handle_envelope(&state.store, &actor, domain, procedure, body)
        },
    )
}

fn handle_envelope(
    store: &Arc<Billing2Store>,
    actor: &Actor,
    domain: &str,
    procedure: &str,
    body: Bytes,
) -> Response {
    let input: Value = if body.is_empty() {
        Value::Null
    } else {
        match serde_json::from_slice::<Value>(&body) {
            Ok(value) => value.get("json").cloned().unwrap_or(value),
            Err(err) => {
                return error_response(RpcError::bad_request(format!(
                    "Request body is not valid JSON: {err}"
                )));
            }
        }
    };
    match store.dispatch(actor, domain, procedure, &input) {
        Ok(output) => Json(json!({ "json": output })).into_response(),
        Err(err) => error_response(err),
    }
}

fn error_response(err: RpcError) -> Response {
    let status = StatusCode::from_u16(err.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    (
        status,
        Json(json!({
            "code": err.code,
            "message": err.message,
            "status": err.status,
        })),
    )
        .into_response()
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::http::Request;
    use tower::ServiceExt;

    fn actor(user: &str, space: &str, email: &str) -> Actor {
        Actor {
            user_id: id_of(user),
            space_id: id_of(space),
            email: email.into(),
            is_deployment_owner: false,
        }
    }

    fn fixture() -> Actor {
        fixture_actor()
    }

    fn member() -> Actor {
        actor("user_member", FIXTURE_SPACE, "member@example.com")
    }

    fn call(
        store: &Billing2Store,
        who: &Actor,
        domain: &str,
        procedure: &str,
        input: Value,
    ) -> Value {
        store
            .dispatch(who, domain, procedure, &input)
            .expect("procedure succeeds")
    }

    fn call_err(
        store: &Billing2Store,
        who: &Actor,
        domain: &str,
        procedure: &str,
        input: Value,
    ) -> RpcError {
        store
            .dispatch(who, domain, procedure, &input)
            .expect_err("procedure fails")
    }

    fn status_of(store: &Billing2Store, who: &Actor) -> Value {
        call(store, who, "billing", "status", json!({}))
    }

    #[test]
    fn tier_table_offers_and_prices() {
        let offers = byok_tier_offers();
        assert_eq!(offers.len(), 4);
        assert_eq!(offers[0].tier, ByokTier::Standard);
        assert_eq!(offers[0].name, "Standard");
        assert_eq!(offers[0].monthly_price_cents, 1500);
        assert_eq!(offers[0].annual_price_cents, Some(14400));
        assert_eq!(offers[0].computer_size, "standard");
        assert!((offers[0].computer_hours - 25.0).abs() < 1e-9);
        assert_eq!(offers[1].monthly_price_cents, 4900);
        assert_eq!(offers[1].computer_size, "large");
        assert!((offers[1].computer_hours - 100.0).abs() < 1e-9);
        assert_eq!(offers[2].monthly_price_cents, 9900);
        assert_eq!(offers[2].computer_size, "xlarge");
        assert_eq!(offers[3].monthly_price_cents, 19900);
        assert_eq!(
            byok_tier_price_cents(ByokTier::Max, ByokInterval::Year),
            Some(94800)
        );
        assert_eq!(
            byok_tier_price_cents(ByokTier::Ultra, ByokInterval::Month),
            Some(19900)
        );
        assert!((rakazo_contracts::billing::plan_usage_multiple(5000) - 2.5).abs() < 1e-9);
        assert_eq!(
            rakazo_contracts::billing::byok_yearly_savings_percent(1500, 14400),
            20
        );
    }

    #[test]
    fn credit_code_spec_parsing() {
        let codes = parse_credit_codes("FIXTURE10:10,limited25:25.50:3").unwrap();
        assert_eq!(codes.len(), 2);
        assert_eq!(codes[0].code, "FIXTURE10");
        assert_eq!(codes[0].credit_cents, 1000);
        assert_eq!(codes[0].max_claims, None);
        assert_eq!(codes[1].code, "LIMITED25");
        assert_eq!(codes[1].credit_cents, 2550);
        assert_eq!(codes[1].max_claims, Some(3));
        assert!(parse_credit_codes("SHORT:10").is_err());
        assert!(parse_credit_codes("FIXTURE10:10,FIXTURE10:5").is_err());
        assert!(parse_credit_codes("FIXTURE10:0").is_err());
        assert!(parse_credit_codes("FIXTURE10:10:0").is_err());
        assert!(parse_credit_codes("FIXTURE10:10:2:extra").is_err());
        assert!(parse_credit_codes("FIXTURE10:10.").is_err());
    }

    #[test]
    fn status_seeded_trial_shape() {
        let store = Billing2Store::new_seeded();
        let status = status_of(&store, &fixture());
        assert_eq!(status["state"], "trialing");
        assert_eq!(status["access"], true);
        assert_eq!(status["canManage"], true);
        assert_eq!(status["funding"], "byok");
        assert_eq!(status["byokTier"], "standard");
        assert_eq!(status["byokPriceCents"], 1500);
        assert_eq!(status["byokInterval"], "month");
        assert_eq!(status["byokAnnualPriceCents"], 14400);
        assert_eq!(status["trialAvailable"], true);
        assert_eq!(status["trialDays"], 7);
        assert_eq!(status["canEndTrial"], true);
        assert_eq!(status["canChangeByokPlan"], true);
        assert_eq!(status["canRenewByokTrial"], true);
        assert_eq!(status["canChangeMonthlyCredits"], true);
        assert_eq!(status["creditPurchasesEnabled"], true);
        assert_eq!(status["balanceUsd"], 0.0);
        assert_eq!(status["monthlyAmountCents"], serde_json::Value::Null);
        assert_eq!(status["hasCustomer"], true);
        assert_eq!(status["seats"], 1);
        // Trial computer allowance: min(tier 500c, trial 100c) at 200k micros/h.
        assert_eq!(status["computerHoursLeft"], 5.0);
        let tiers = status["byokTiers"].as_array().unwrap();
        assert_eq!(tiers.len(), 4);
        assert_eq!(tiers[3]["tier"], "ultra");
        assert_eq!(tiers[3]["monthlyPriceCents"], 19900);
        let referral = &status["referral"];
        assert!(referral["url"].as_str().unwrap().contains("/sign-up?ref="));
        assert_eq!(referral["rewards"], 0);
    }

    #[test]
    fn status_member_cannot_manage() {
        let store = Billing2Store::new_seeded();
        let status = status_of(&store, &member());
        assert_eq!(status["canManage"], false);
        assert!(status.get("canEndTrial").is_none());
        assert!(status.get("canChangeByokPlan").is_none());
        assert_eq!(status["referral"], serde_json::Value::Null);
        let err = call_err(&store, &member(), "billing", "checkout", json!({}));
        assert_eq!((err.code, err.status), ("FORBIDDEN", 403));
        let err = call_err(&store, &member(), "billing", "computerUsage", json!({}));
        assert_eq!(err.code, "FORBIDDEN");
        let err = call_err(
            &store,
            &member(),
            "billing",
            "selectFunding",
            json!({"funding": "credits"}),
        );
        assert_eq!(err.code, "FORBIDDEN");
    }

    #[test]
    fn computer_usage_lists_current_space_only() {
        let store = Billing2Store::new_seeded();
        let usage = call(&store, &fixture(), "billing", "computerUsage", json!({}));
        let computers = usage["computers"].as_array().unwrap();
        assert_eq!(computers.len(), 2);
        assert_eq!(computers[0]["id"], "computer_fixture_team");
        assert_eq!(computers[0]["scope"], "team");
        assert_eq!(computers[0]["botName"], serde_json::Value::Null);
        assert_eq!(computers[0]["hours"], 3.5);
        assert_eq!(computers[1]["botName"], "Chief");
        assert_eq!(usage["otherHours"], 2.0);
    }

    #[test]
    fn select_funding_checkout_and_monthly_conflict() {
        let store = Billing2Store::new_seeded();
        // Already on a live BYOK trial: re-selecting needs no checkout.
        let out = call(
            &store,
            &fixture(),
            "billing",
            "selectFunding",
            json!({"funding": "byok"}),
        );
        assert_eq!(out["ok"], true);
        assert!(out.get("url").is_none());
        // Credits with no balance leave funding unset.
        let out = call(
            &store,
            &fixture(),
            "billing",
            "selectFunding",
            json!({"funding": "credits"}),
        );
        assert_eq!(out["ok"], true);
        let status = status_of(&store, &fixture());
        assert!(status.get("funding").is_none());
        assert_eq!(status["state"], "trialing");

        // A fresh organization choosing BYOK gets a checkout URL and
        // keeps its (empty) funding until refresh lands the trial.
        store.seed_space_org("space_new", "org_new", "user_new");
        let new_owner = actor("user_new", "space_new", "new@example.com");
        let out = call(
            &store,
            &new_owner,
            "billing",
            "selectFunding",
            json!({"funding": "byok", "tier": "pro", "interval": "year"}),
        );
        assert_eq!(out["ok"], true);
        assert!(out["url"].as_str().unwrap().contains("tier=pro"));
        assert!(out["url"].as_str().unwrap().contains("amount=46800"));
        let refreshed = call(&store, &new_owner, "billing", "refresh", json!({}));
        assert_eq!(refreshed["state"], "trialing");
        assert_eq!(refreshed["byokTier"], "pro");
        assert_eq!(refreshed["byokInterval"], "year");
        assert_eq!(refreshed["trialAvailable"], false);
        // Monthly credits then block switching back to BYOK.
        call(
            &store,
            &new_owner,
            "billing",
            "setMonthlyCredits",
            json!({"amountCents": 2000}),
        );
        let err = call_err(
            &store,
            &new_owner,
            "billing",
            "selectFunding",
            json!({"funding": "byok"}),
        );
        assert_eq!(err.code, "CONFLICT");
        assert!(err.message.contains("Cancel monthly credits"));
    }

    #[test]
    fn purchase_credits_land_on_refresh() {
        let store = Billing2Store::new_seeded();
        let err = call_err(
            &store,
            &fixture(),
            "billing",
            "purchaseCredits",
            json!({"amountCents": 1234, "monthly": false}),
        );
        assert_eq!((err.code, err.status), ("BAD_REQUEST", 400));
        // Retired $30 still accepted from older apps.
        let out = call(
            &store,
            &fixture(),
            "billing",
            "purchaseCredits",
            json!({"amountCents": 3000, "monthly": false}),
        );
        assert!(out["url"].as_str().unwrap().contains("amount=3000"));
        assert_eq!(status_of(&store, &fixture())["balanceUsd"], 0.0);
        let refreshed = call(&store, &fixture(), "billing", "refresh", json!({}));
        assert_eq!(refreshed["balanceUsd"], 30.0);
        // Monthly purchase becomes the monthly plan on refresh.
        call(
            &store,
            &fixture(),
            "billing",
            "purchaseCredits",
            json!({"amountCents": 2000, "monthly": true}),
        );
        let refreshed = call(&store, &fixture(), "billing", "refresh", json!({}));
        assert_eq!(refreshed["monthlyAmountCents"], 2000);
        assert_eq!(refreshed["price"]["amount"], 2000);
        assert_eq!(refreshed["price"]["interval"], "month");
        assert_eq!(refreshed["planUsage"]["usedPercent"], 0.0);
        assert_eq!(refreshed["funding"], "credits");
    }

    #[test]
    fn set_monthly_credits_guards() {
        let store = Billing2Store::new_seeded();
        let err = call_err(
            &store,
            &fixture(),
            "billing",
            "setMonthlyCredits",
            json!({"amountCents": 1000}),
        );
        assert_eq!(err.code, "BAD_REQUEST");
        let err = call_err(
            &store,
            &fixture(),
            "billing",
            "setMonthlyCredits",
            json!({"amountCents": 2000, "expectedAmountCents": 5000}),
        );
        assert_eq!(err.code, "CONFLICT");
        assert!(err.message.contains("monthly credits changed"));
        let err = call_err(
            &store,
            &fixture(),
            "billing",
            "setMonthlyCredits",
            json!({"amountCents": 2000, "expectedAmountCents": 1234}),
        );
        assert_eq!(err.code, "BAD_REQUEST");
        let out = call(
            &store,
            &fixture(),
            "billing",
            "setMonthlyCredits",
            json!({"amountCents": 5000}),
        );
        assert_eq!(out["ok"], true);
        assert_eq!(status_of(&store, &fixture())["monthlyAmountCents"], 5000);
        // Guarded by the now-current amount.
        let out = call(
            &store,
            &fixture(),
            "billing",
            "setMonthlyCredits",
            json!({"amountCents": 10000, "expectedAmountCents": 5000}),
        );
        assert_eq!(out["ok"], true);
        assert_eq!(status_of(&store, &fixture())["monthlyAmountCents"], 10000);
        let err = call_err(
            &store,
            &member(),
            "billing",
            "setMonthlyCredits",
            json!({"amountCents": 2000}),
        );
        assert_eq!(err.code, "FORBIDDEN");
    }

    #[test]
    fn checkout_and_portal_lifecycle() {
        let store = Billing2Store::new_seeded();
        store.seed_space_org("space_lonely", "org_lonely", "user_lonely");
        let lonely = actor("user_lonely", "space_lonely", "lonely@example.com");
        let err = call_err(&store, &lonely, "billing", "portal", json!({}));
        assert_eq!((err.code, err.status), ("NOT_FOUND", 404));
        let err = call_err(
            &store,
            &lonely,
            "billing",
            "setMonthlyCredits",
            json!({"amountCents": 2000}),
        );
        assert_eq!(err.code, "NOT_FOUND");
        let out = call(&store, &lonely, "billing", "checkout", json!({}));
        assert!(out["url"].as_str().unwrap().contains("amount=1500"));
        let portal = call(&store, &lonely, "billing", "portal", json!({}));
        assert_eq!(portal["url"], "https://billing.fixture/portal");
        let refreshed = call(&store, &lonely, "billing", "refresh", json!({}));
        assert_eq!(refreshed["state"], "trialing");
        assert_eq!(refreshed["hasCustomer"], true);
    }

    #[test]
    fn end_trial_and_yearly_switch_with_quote_guard() {
        let store = Billing2Store::new_seeded();
        let ended = call(&store, &fixture(), "billing", "endTrial", json!({}));
        assert_eq!(ended["state"], "active");
        assert_eq!(ended["trialEndsAt"], serde_json::Value::Null);
        let switched = call(&store, &fixture(), "billing", "switchToYearly", json!({}));
        assert_eq!(switched["byokInterval"], "year");
        assert_eq!(switched["byokPriceCents"], 14400);
        // Already yearly: no cheaper yearly plan to move to.
        let err = call_err(&store, &fixture(), "billing", "switchToYearly", json!({}));
        assert_eq!(err.code, "CONFLICT");
        assert!(err.message.contains("No own-key plan"));
        // Stale quote (amount/tier moved) conflicts with review wording.
        let err = call_err(
            &store,
            &fixture(),
            "billing",
            "changeTier",
            json!({
                "tier": "pro",
                "quote": {
                    "tier": "standard", "interval": "month",
                    "state": "active", "amountCents": 1500,
                    "nextAmountCents": 4900
                }
            }),
        );
        assert_eq!(err.code, "CONFLICT");
        assert!(err.message.contains("Review it and try again"));
        // Correct quote applies.
        let changed = call(
            &store,
            &fixture(),
            "billing",
            "changeTier",
            json!({
                "tier": "pro",
                "quote": {
                    "tier": "standard", "interval": "year",
                    "state": "active", "amountCents": 14400,
                    "nextAmountCents": 46800
                }
            }),
        );
        assert_eq!(changed["byokTier"], "pro");
        assert_eq!(changed["byokPriceCents"], 46800);
        // Same tier is not a change.
        let err = call_err(
            &store,
            &fixture(),
            "billing",
            "changeTier",
            json!({"tier": "pro"}),
        );
        assert_eq!(err.code, "CONFLICT");
    }

    #[test]
    fn renew_cancelled_trial_and_downgrade_guard() {
        let store = Billing2Store::new_seeded();
        store.lock().account(FIXTURE_ORG).cancel_at_period_end = true;
        let err = call_err(&store, &fixture(), "billing", "switchToYearly", json!({}));
        assert_eq!(err.code, "CONFLICT");
        let renewed = call(
            &store,
            &fixture(),
            "billing",
            "renewTrial",
            json!({"tier": "pro", "interval": "month"}),
        );
        assert_eq!(renewed["cancelAtPeriodEnd"], false);
        assert_eq!(renewed["byokTier"], "pro");
        assert_eq!(renewed["byokPriceCents"], 4900);
        assert_eq!(renewed["state"], "trialing");

        // Computer use beyond the smaller tier's allowance blocks a downgrade.
        let store = Billing2Store::new_seeded();
        {
            let mut inner = store.lock();
            let acct = inner.account(FIXTURE_ORG);
            acct.byok_tier = ByokTier::Pro;
            acct.byok_price_cents = Some(4900);
            acct.state = BillingState::Active;
        }
        store.seed_computer_used_micros(FIXTURE_ORG, 600 * 10_000);
        let err = call_err(
            &store,
            &fixture(),
            "billing",
            "changeTier",
            json!({"tier": "standard"}),
        );
        assert_eq!(err.code, "CONFLICT");
        assert!(err.message.contains("smaller plan"));
        let upgraded = call(
            &store,
            &fixture(),
            "billing",
            "changeTier",
            json!({"tier": "max"}),
        );
        assert_eq!(upgraded["byokTier"], "max");
        assert_eq!(upgraded["byokPriceCents"], 9900);
    }

    #[test]
    fn provider_failure_paths_conflict() {
        let store = Billing2Store::with_providers(
            Arc::new(FakeBillingProvider {
                checkout_completed: true,
                ..FakeBillingProvider::default()
            }),
            Arc::new(FakePaymentWallet::default()),
        );
        let err = call_err(&store, &fixture(), "billing", "checkout", json!({}));
        assert_eq!(err.code, "CONFLICT");
        assert!(err.message.contains("Manage your existing subscription"));

        let store = Billing2Store::with_providers(
            Arc::new(FakeBillingProvider {
                change_applies: false,
                ..FakeBillingProvider::default()
            }),
            Arc::new(FakePaymentWallet::default()),
        );
        let err = call_err(&store, &fixture(), "billing", "switchToYearly", json!({}));
        assert_eq!(err.code, "CONFLICT");

        let store = Billing2Store::with_providers(
            Arc::new(FakeBillingProvider {
                no_monthly_credits: true,
                ..FakeBillingProvider::default()
            }),
            Arc::new(FakePaymentWallet::default()),
        );
        let err = call_err(
            &store,
            &fixture(),
            "billing",
            "setMonthlyCredits",
            json!({"amountCents": 2000}),
        );
        assert_eq!(err.code, "CONFLICT");
    }

    #[test]
    fn redeem_credit_code_once_per_account() {
        let store = Billing2Store::new_seeded();
        let out = call(
            &store,
            &fixture(),
            "billing",
            "redeemCreditCode",
            json!({"code": " fixture10 "}),
        );
        assert_eq!(out["creditCents"], 1000);
        assert_eq!(status_of(&store, &fixture())["balanceUsd"], 10.0);
        let err = call_err(
            &store,
            &fixture(),
            "billing",
            "redeemCreditCode",
            json!({"code": "FIXTURE10"}),
        );
        assert_eq!(err.code, "CONFLICT");
        assert!(err.message.contains("already redeemed"));
        let err = call_err(
            &store,
            &fixture(),
            "billing",
            "redeemCreditCode",
            json!({"code": "NOPE12345"}),
        );
        assert_eq!(err.code, "NOT_FOUND");
        // Limited code: one claim across accounts.
        call(
            &store,
            &fixture(),
            "billing",
            "redeemCreditCode",
            json!({"code": "LIMITED25"}),
        );
        store.seed_space_org("space_two", "org_two", "user_two");
        let two = actor("user_two", "space_two", "two@example.com");
        let err = call_err(
            &store,
            &two,
            "billing",
            "redeemCreditCode",
            json!({"code": "LIMITED25"}),
        );
        assert_eq!(err.code, "CONFLICT");
        assert!(err.message.contains("fully redeemed"));
        let err = call_err(
            &store,
            &member(),
            "billing",
            "redeemCreditCode",
            json!({"code": "FIXTURE10"}),
        );
        assert_eq!(err.code, "FORBIDDEN");
    }

    #[test]
    fn access_grants_lifecycle_and_codes() {
        let store = Billing2Store::new_seeded();
        let err = call_err(&store, &member(), "accessGrants", "list", json!({}));
        assert_eq!(err.code, "FORBIDDEN");
        assert!(err.message.contains("Admins only"));
        let err = call_err(
            &store,
            &fixture(),
            "accessGrants",
            "create",
            json!({"email": "person@example.com"}),
        );
        assert_eq!(err.code, "BAD_REQUEST");
        assert!(err.message.contains("Grant credits"));
        let err = call_err(
            &store,
            &fixture(),
            "accessGrants",
            "create",
            json!({"email": "not-an-email", "creditCents": 100}),
        );
        assert_eq!(err.code, "BAD_REQUEST");
        let err = call_err(
            &store,
            &fixture(),
            "accessGrants",
            "create",
            json!({"email": "person@example.com", "creditCents": 100001}),
        );
        assert_eq!(err.code, "BAD_REQUEST");
        let err = call_err(
            &store,
            &fixture(),
            "accessGrants",
            "create",
            json!({"email": "person@example.com", "freeMonths": 13}),
        );
        assert_eq!(err.code, "BAD_REQUEST");

        let created = call(
            &store,
            &fixture(),
            "accessGrants",
            "create",
            json!({"email": " Person@Example.com ", "creditCents": 1500}),
        );
        assert_eq!(created["email"], "person@example.com");
        assert_eq!(created["status"], "pending");
        assert_eq!(created["createdBy"], "fixture@example.com");
        assert_eq!(created["appliedAt"], serde_json::Value::Null);
        let grant_id = created["id"].as_str().unwrap().to_owned();

        // A free-months grant for the fixture user applies on status.
        call(
            &store,
            &fixture(),
            "accessGrants",
            "create",
            json!({"email": "fixture@example.com", "freeMonths": 2}),
        );
        status_of(&store, &fixture());
        let list = call(&store, &fixture(), "accessGrants", "list", json!({}));
        let grants = list.as_array().unwrap();
        assert_eq!(grants.len(), 2);
        let applied = grants
            .iter()
            .find(|grant| grant["email"] == "fixture@example.com")
            .unwrap();
        assert_eq!(applied["status"], "applied");
        assert!(applied["appliedAt"].is_string());
        let err = call_err(
            &store,
            &fixture(),
            "accessGrants",
            "revoke",
            json!({"id": applied["id"].clone()}),
        );
        assert_eq!(err.code, "CONFLICT");
        assert!(err.message.contains("Already applied"));

        let revoked = call(
            &store,
            &fixture(),
            "accessGrants",
            "revoke",
            json!({"id": grant_id.clone()}),
        );
        assert_eq!(revoked["status"], "revoked");
        // Revoking again is idempotent, as in TS.
        let again = call(
            &store,
            &fixture(),
            "accessGrants",
            "revoke",
            json!({"id": grant_id}),
        );
        assert_eq!(again["status"], "revoked");
        let err = call_err(
            &store,
            &fixture(),
            "accessGrants",
            "revoke",
            json!({"id": "grant_missing"}),
        );
        assert_eq!(err.code, "NOT_FOUND");

        let codes = call(&store, &fixture(), "accessGrants", "codes", json!({}));
        let codes = codes.as_array().unwrap();
        assert_eq!(codes.len(), 2);
        assert_eq!(codes[0]["code"], "FIXTURE10");
        assert_eq!(codes[0]["claims"], 0);
        assert_eq!(codes[1]["maxClaims"], 1);
        assert!(
            codes[0]["url"]
                .as_str()
                .unwrap()
                .contains("/redeem/FIXTURE10")
        );
        call(
            &store,
            &fixture(),
            "billing",
            "redeemCreditCode",
            json!({"code": "FIXTURE10"}),
        );
        let codes = call(&store, &fixture(), "accessGrants", "codes", json!({}));
        assert_eq!(codes.as_array().unwrap()[0]["claims"], 1);
        // Code redemptions never appear in the admin grant list.
        let list = call(&store, &fixture(), "accessGrants", "list", json!({}));
        assert_eq!(list.as_array().unwrap().len(), 2);
    }

    #[test]
    fn referral_claim_doubles_trial_and_settles() {
        let store = Billing2Store::new_seeded();
        store.seed_space_org("space_ref", "org_ref", "user_ref");
        store.seed_referral_code("org_ref", "referral1");
        store.seed_space_org("space_inv", "org_inv", "user_inv");
        let invited = actor("user_inv", "space_inv", "invited@example.com");
        assert_eq!(status_of(&store, &invited)["trialDays"], 7);
        // Claiming through status (referralCode) works like the endpoint.
        let status = call(
            &store,
            &invited,
            "billing",
            "status",
            json!({"referralCode": "referral1"}),
        );
        assert_eq!(status["trialDays"], 14);
        // Unknown codes are ignored; self-claims too.
        let out = call(
            &store,
            &invited,
            "billing",
            "claimReferral",
            json!({"code": "unknown1"}),
        );
        assert_eq!(out["ok"], true);
        let fixture_status = status_of(&store, &fixture());
        let own_code = fixture_status["referral"]["url"]
            .as_str()
            .unwrap()
            .split("ref=")
            .nth(1)
            .unwrap()
            .to_owned();
        call(
            &store,
            &fixture(),
            "billing",
            "claimReferral",
            json!({"code": own_code}),
        );
        assert_eq!(status_of(&store, &fixture())["trialDays"], 7);
        // Subscribing settles: the referrer earns a reward.
        call(&store, &invited, "billing", "checkout", json!({}));
        call(&store, &invited, "billing", "refresh", json!({}));
        let referrer = actor("user_ref", "space_ref", "ref@example.com");
        assert_eq!(status_of(&store, &referrer)["referral"]["rewards"], 1);
        // After subscribing, claiming changes nothing.
        let out = call(
            &store,
            &invited,
            "billing",
            "claimReferral",
            json!({"code": "referral1"}),
        );
        assert_eq!(out["ok"], true);
    }

    #[test]
    fn usage_summary_null_propagation_and_media() {
        let store = Billing2Store::new_seeded();
        let summary = call(&store, &fixture(), "usage", "summary", json!({}));
        // Fixture-space rows: 2 anthropic (chief), 1 partial openai,
        // 1 media image, 1 anthropic (deleted bot).
        assert_eq!(summary["modelCalls"], 5);
        assert_eq!(summary["runs"], 3);
        assert_eq!(summary["inputTokens"], serde_json::Value::Null);
        assert_eq!(summary["outputTokens"], 1850);
        assert_eq!(summary["totalTokens"], serde_json::Value::Null);
        assert!((summary["costUsd"].as_f64().unwrap() - 5.0).abs() < 1e-9);
        let models = summary["models"].as_array().unwrap();
        assert_eq!(models.len(), 3);
        assert_eq!(models[0]["provider"], "anthropic");
        assert_eq!(models[0]["inputTokens"], 3100);
        assert_eq!(models[0]["totalTokens"], 4650);
        let openai = models
            .iter()
            .find(|model| model["provider"] == "openai")
            .unwrap();
        assert_eq!(openai["inputTokens"], serde_json::Value::Null);
        assert_eq!(openai["outputTokens"], 300);
        let media = models
            .iter()
            .find(|model| model["provider"] == "media")
            .unwrap();
        assert_eq!(media["inputTokens"], serde_json::Value::Null);
        assert_eq!(media["totalTokens"], serde_json::Value::Null);
        assert!((media["costUsd"].as_f64().unwrap() - 0.4).abs() < 1e-9);
        assert_eq!(media["modelCalls"], 1);
        // list is newest-first, current space only.
        let list = call(&store, &fixture(), "usage", "list", json!({}));
        let rows = list.as_array().unwrap();
        assert_eq!(rows.len(), 5);
        assert!(
            rows.iter()
                .all(|row| row["provider"] != "media" || row["model"] == "image-fixture")
        );
        // Empty user reads zeros, not nulls.
        let empty = actor("user_none", FIXTURE_SPACE, "none@example.com");
        let summary = call(&store, &empty, "usage", "summary", json!({}));
        assert_eq!(summary["inputTokens"], 0);
        assert_eq!(summary["costUsd"], 0.0);
        assert_eq!(summary["runs"], 0);
        assert_eq!(summary["models"].as_array().unwrap().len(), 0);
    }

    #[test]
    fn usage_breakdown_ranges_and_selectors() {
        let store = Billing2Store::new_seeded();
        let out = call(&store, &fixture(), "usage", "breakdown", json!({}));
        assert_eq!(out["range"], "30d");
        assert_eq!(out["overTimeUnit"], "day");
        assert_eq!(out["overTime"].as_array().unwrap().len(), 30);
        let totals = &out["totals"];
        assert_eq!(totals["modelCalls"], 6);
        assert_eq!(totals["runs"], 4);
        assert_eq!(totals["inputTokens"], serde_json::Value::Null);
        assert_eq!(totals["outputTokens"], 2100);
        assert_eq!(totals["tokensPartial"], true);
        assert_eq!(totals["totalTokens"], 5400);
        assert_eq!(totals["unpricedCalls"], 0);
        assert!((totals["costUsd"].as_f64().unwrap() - 5.6).abs() < 1e-9);
        let bots = out["bots"].as_array().unwrap();
        assert_eq!(bots.len(), 3);
        assert_eq!(bots[0]["id"], "bot_fixture_chief");
        assert_eq!(bots[0]["name"], "Chief");
        assert_eq!(bots[0]["deleted"], false);
        let deleted = bots
            .iter()
            .find(|bot| bot["id"] == "bot_deleted_fixture")
            .unwrap();
        assert_eq!(deleted["deleted"], true);
        assert_eq!(deleted["name"], "Old Bot");
        assert_eq!(out["modelOptions"].as_array().unwrap().len(), 3);
        let routines = out["routines"].as_array().unwrap();
        assert!(routines[0]["id"].is_string());
        assert_eq!(routines[0]["name"], "Nightly report");
        assert_eq!(routines[0]["runs"], 1);
        let plain = routines
            .iter()
            .find(|routine| routine["id"].is_null())
            .unwrap();
        assert_eq!(plain["name"], serde_json::Value::Null);
        let models = out["models"].as_array().unwrap();
        let anthropic = models
            .iter()
            .find(|model| model["provider"] == "anthropic")
            .unwrap();
        // Deleted bot's row has no cache figure, so cached reads null.
        assert_eq!(anthropic["cachedTokens"], serde_json::Value::Null);

        // Bot selection narrows totals but not the bot selector list.
        let out = call(
            &store,
            &fixture(),
            "usage",
            "breakdown",
            json!({"botId": "bot_fixture_helper", "range": "7d"}),
        );
        assert_eq!(out["totals"]["modelCalls"], 2);
        assert_eq!(out["bots"].as_array().unwrap().len(), 3);
        assert_eq!(out["overTime"].as_array().unwrap().len(), 7);
        // Space selection restricts to that Space's rows.
        let out = call(
            &store,
            &fixture(),
            "usage",
            "breakdown",
            json!({"spaceId": "space_other", "range": "all"}),
        );
        assert_eq!(out["totals"]["modelCalls"], 1);
        assert_eq!(out["totals"]["runs"], 1);
        assert_eq!(out["overTimeUnit"], "day");
        // Provider selection narrows models.
        let out = call(
            &store,
            &fixture(),
            "usage",
            "breakdown",
            json!({"provider": "anthropic"}),
        );
        assert_eq!(out["models"].as_array().unwrap().len(), 1);
        assert_eq!(out["models"][0]["provider"], "anthropic");
        let err = call_err(
            &store,
            &fixture(),
            "usage",
            "breakdown",
            json!({"provider": ""}),
        );
        assert_eq!(err.code, "BAD_REQUEST");
    }

    #[test]
    fn usage_limits_inclusion_rules() {
        let store = Billing2Store::new_seeded();
        let limits = call(&store, &fixture(), "usage", "limits", json!({}));
        let plans = limits.as_array().unwrap();
        assert_eq!(plans.len(), 2);
        assert_eq!(plans[0]["credentialId"], "cred_chatgpt_fixture");
        assert_eq!(plans[0]["windows"].as_array().unwrap().len(), 2);
        assert_eq!(plans[0]["windows"][0]["usedPercent"], 40.0);
        let with_unavailable = call(
            &store,
            &fixture(),
            "usage",
            "limits",
            json!({"includeUnavailable": true}),
        );
        let plans = with_unavailable.as_array().unwrap();
        assert_eq!(plans.len(), 3);
        let work = plans.iter().find(|plan| plan["label"] == "Work").unwrap();
        assert_eq!(work["status"], "unavailable");
        assert_eq!(work["windows"].as_array().unwrap().len(), 0);
        let only = call(
            &store,
            &fixture(),
            "usage",
            "limits",
            json!({"credentialId": "cred_claude_fixture", "refresh": true}),
        );
        let plans = only.as_array().unwrap();
        assert_eq!(plans.len(), 1);
        assert_eq!(plans[0]["windows"][0]["usedPercent"], 20.0);
        let empty = actor("user_none", FIXTURE_SPACE, "none@example.com");
        let limits = call(&store, &empty, "usage", "limits", json!({}));
        assert_eq!(limits.as_array().unwrap().len(), 0);
    }

    #[test]
    fn spending_period_starts_utc() {
        for zone in [None, Some(""), Some("UTC"), Some("Mars/Olympus")] {
            assert_spending_boundaries(
                zone,
                "2026-11-05T02:30:00Z",
                [
                    "2026-11-05T00:00:00Z",
                    "2026-11-02T00:00:00Z",
                    "2026-11-01T00:00:00Z",
                ],
            );
        }
    }

    fn assert_spending_boundaries(zone: Option<&str>, now: &str, starts: [&str; 3]) {
        let set = parse_ms("2026-01-01T00:00:00.000Z");
        for (period, expected) in [
            SpendingPeriod::Day,
            SpendingPeriod::Week,
            SpendingPeriod::Month,
        ]
        .into_iter()
        .zip(starts)
        {
            assert_eq!(
                spending_period_start_ms(period, set, zone, parse_ms(now)),
                parse_ms(expected),
                "{period:?} at {now} in {zone:?}",
            );
        }
        assert_eq!(
            spending_period_start_ms(SpendingPeriod::None_, set, zone, parse_ms(now)),
            set
        );
    }

    #[test]
    fn spending_period_starts_at_kathmandu_midnight() {
        let zone = Some("Asia/Kathmandu");
        // Local midnight starts a new day, Monday, and June at the same instant.
        assert_spending_boundaries(
            zone,
            "2026-05-31T18:14:59.999Z",
            [
                "2026-05-30T18:15:00Z",
                "2026-05-24T18:15:00Z",
                "2026-04-30T18:15:00Z",
            ],
        );
        assert_spending_boundaries(zone, "2026-05-31T18:15:00Z", ["2026-05-31T18:15:00Z"; 3]);
    }

    #[test]
    fn spending_boundaries_use_the_offset_on_the_boundary_date() {
        let zone = Some("America/New_York");
        assert_spending_boundaries(
            zone,
            "2026-03-09T03:59:59.999Z",
            [
                "2026-03-08T05:00:00Z",
                "2026-03-02T05:00:00Z",
                "2026-03-01T05:00:00Z",
            ],
        );
        assert_spending_boundaries(
            zone,
            "2026-03-09T04:00:00Z",
            [
                "2026-03-09T04:00:00Z",
                "2026-03-09T04:00:00Z",
                "2026-03-01T05:00:00Z",
            ],
        );
        assert_spending_boundaries(
            zone,
            "2026-11-02T04:59:59.999Z",
            [
                "2026-11-01T04:00:00Z",
                "2026-10-26T04:00:00Z",
                "2026-11-01T04:00:00Z",
            ],
        );
        assert_spending_boundaries(
            zone,
            "2026-11-02T05:00:00Z",
            [
                "2026-11-02T05:00:00Z",
                "2026-11-02T05:00:00Z",
                "2026-11-01T04:00:00Z",
            ],
        );
    }

    #[test]
    fn spending_status_filters_payments_by_stored_timezone() {
        let store = Billing2Store::new_seeded();
        let user = "user_spend";
        call(
            &store,
            &actor(user, FIXTURE_SPACE, "spend@example.com"),
            "spendingLimit",
            "set",
            json!({"limit": {"amount": 5000, "currency": "usd", "period": "month"}}),
        );
        store.seed_payment(
            user,
            "shop.example",
            100,
            "usd",
            "bot_fixture_chief",
            "2026-05-31T18:14:59.999Z",
        );
        store.seed_payment(
            user,
            "shop.example",
            200,
            "usd",
            "bot_fixture_chief",
            "2026-05-31T18:15:00Z",
        );
        let now = parse_ms("2026-05-31T20:00:00Z");
        assert_eq!(spending_status_of(&store.lock(), user, now).spent, 300);
        store.set_user_timezone(user, Some("Asia/Kathmandu"));
        assert_eq!(spending_status_of(&store.lock(), user, now).spent, 200);
        store.set_user_timezone(user, None);
        assert_eq!(spending_status_of(&store.lock(), user, now).spent, 300);
    }

    #[test]
    fn spending_limit_math_and_validation() {
        let store = Billing2Store::new_seeded();
        let fresh = actor("user_spend", FIXTURE_SPACE, "spend@example.com");
        let status = call(&store, &fresh, "spendingLimit", "get", json!({}));
        assert_eq!(status["limit"], serde_json::Value::Null);
        assert_eq!(status["spent"], 0);
        assert_eq!(status["shown"], false);
        for bad in [
            json!({"limit": {"amount": 0, "currency": "usd", "period": "month"}}),
            json!({"limit": {"amount": 100_000_001, "currency": "usd", "period": "month"}}),
            json!({"limit": {"amount": 100, "currency": "jpy", "period": "month"}}),
            json!({"limit": {"amount": 100, "currency": "usd", "period": "month"}, "extra": 1}),
            json!({"limit": {"amount": 100, "currency": "usd", "period": "month", "x": 1}}),
        ] {
            let err = call_err(&store, &fresh, "spendingLimit", "set", bad);
            assert_eq!(err.code, "BAD_REQUEST", "{err:?}");
        }
        let now = now_ms();
        store.seed_payment(
            "user_spend",
            "shop.example",
            1200,
            "usd",
            "bot_fixture_chief",
            &iso_ms(now - 3_600_000),
        );
        store.seed_payment(
            "user_spend",
            "books.example",
            700,
            "eur",
            "bot_unknown",
            &iso_ms(now - 1_800_000),
        );
        store.seed_payment(
            "user_spend",
            "old.example",
            999,
            "usd",
            "bot_fixture_helper",
            &iso_ms(now - 40 * DAY_MS),
        );
        let status = call(
            &store,
            &fresh,
            "spendingLimit",
            "set",
            json!({"limit": {"amount": 5000, "currency": "usd", "period": "month"}}),
        );
        assert_eq!(status["shown"], true);
        assert_eq!(status["spent"], 1200);
        assert_eq!(status["limit"]["amount"], 5000);
        // Changing the amount keeps what was spent this period.
        let status = call(
            &store,
            &fresh,
            "spendingLimit",
            "set",
            json!({"limit": {"amount": 6000, "currency": "usd", "period": "month"}}),
        );
        assert_eq!(status["spent"], 1200);
        let payments = call(&store, &fresh, "spendingLimit", "payments", json!({}));
        let payments = payments.as_array().unwrap();
        assert_eq!(payments.len(), 3);
        assert_eq!(payments[0]["site"], "books.example");
        assert_eq!(payments[0]["botName"], serde_json::Value::Null);
        assert_eq!(payments[1]["botName"], "Chief");
        assert_eq!(payments[2]["amount"], 999);
        // Switching to a never-resetting limit restarts its counting.
        let status = call(
            &store,
            &fresh,
            "spendingLimit",
            "set",
            json!({"limit": {"amount": 5000, "currency": "usd", "period": "none"}}),
        );
        assert_eq!(status["spent"], 0);
        let status = call(
            &store,
            &fresh,
            "spendingLimit",
            "set",
            json!({"limit": null}),
        );
        assert_eq!(status["limit"], serde_json::Value::Null);
        assert_eq!(status["spent"], 0);
        // Payments still make the setting relevant once removed.
        assert_eq!(status["shown"], true);
    }

    #[test]
    fn wallet_connect_poll_disconnect_lifecycle() {
        let store = Billing2Store::new_seeded();
        let fresh = actor("user_wallet", FIXTURE_SPACE, "wallet@example.com");
        let status = call(&store, &fresh, "paymentWallet", "status", json!({}));
        assert_eq!(status["status"], "disconnected");
        let connecting = call(&store, &fresh, "paymentWallet", "connect", json!({}));
        assert_eq!(connecting["status"], "connecting");
        assert_eq!(
            connecting["verificationUrl"],
            "https://wallet.fixture/verify"
        );
        assert_eq!(connecting["userCode"], "FIXTURE-1234");
        assert!(connecting["expiresAt"].as_str().unwrap() > SEED_TIME);
        // Not due yet: status reports the pending sign-in unchanged.
        let status = call(&store, &fresh, "paymentWallet", "status", json!({}));
        assert_eq!(status["status"], "connecting");
        store.seed_wallet_poll_due("user_wallet");
        let status = call(&store, &fresh, "paymentWallet", "status", json!({}));
        assert_eq!(status["status"], "connecting");
        let out = call(&store, &fresh, "paymentWallet", "disconnect", json!({}));
        assert_eq!(out["status"], "disconnected");
        let status = call(&store, &fresh, "paymentWallet", "status", json!({}));
        assert_eq!(status["status"], "disconnected");

        // Poll completing connects.
        let store = Billing2Store::with_providers(
            Arc::new(FakeBillingProvider::default()),
            Arc::new(FakePaymentWallet {
                poll: WalletPoll::Connected,
                ..FakePaymentWallet::default()
            }),
        );
        call(&store, &fresh, "paymentWallet", "connect", json!({}));
        store.seed_wallet_poll_due("user_wallet");
        let status = call(&store, &fresh, "paymentWallet", "status", json!({}));
        assert_eq!(status["status"], "connected");
        assert!(status["connectedAt"].is_string());

        // Poll denying disconnects.
        let store = Billing2Store::with_providers(
            Arc::new(FakeBillingProvider::default()),
            Arc::new(FakePaymentWallet {
                poll: WalletPoll::Denied,
                ..FakePaymentWallet::default()
            }),
        );
        call(&store, &fresh, "paymentWallet", "connect", json!({}));
        store.seed_wallet_poll_due("user_wallet");
        let status = call(&store, &fresh, "paymentWallet", "status", json!({}));
        assert_eq!(status["status"], "disconnected");

        // No provider configured: status reads disconnected, connect 404s.
        let store = Billing2Store::with_providers(
            Arc::new(FakeBillingProvider::default()),
            Arc::new(FakePaymentWallet {
                configured: false,
                ..FakePaymentWallet::default()
            }),
        );
        let status = call(&store, &fresh, "paymentWallet", "status", json!({}));
        assert_eq!(status["status"], "disconnected");
        let err = call_err(&store, &fresh, "paymentWallet", "connect", json!({}));
        assert_eq!(err.code, "NOT_FOUND");

        // A non-https verification URL is refused at connect.
        let store = Billing2Store::with_providers(
            Arc::new(FakeBillingProvider::default()),
            Arc::new(FakePaymentWallet {
                verification_url: "http://wallet.fixture/verify".into(),
                ..FakePaymentWallet::default()
            }),
        );
        let err = call_err(&store, &fresh, "paymentWallet", "connect", json!({}));
        assert_eq!(err.code, "BAD_REQUEST");
    }

    #[tokio::test]
    async fn http_envelope_round_trip() {
        let app = router_with_store(Arc::new(Billing2Store::new_seeded()));
        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/rpc/billing/status")
                    .header("content-type", "application/json")
                    .body(Body::from(r#"{"json":{}}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), axum::http::StatusCode::OK);
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let body: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(body["json"]["state"], "trialing");
        assert_eq!(body["json"]["byokTier"], "standard");

        let response = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/rpc/billing/purchaseCredits")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        r#"{"json":{"amountCents":1234,"monthly":false}}"#,
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), axum::http::StatusCode::BAD_REQUEST);
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let body: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(body["code"], "BAD_REQUEST");
        assert_eq!(body["status"], 400);
        assert!(body["message"].as_str().unwrap().contains("amountCents"));
    }
}
