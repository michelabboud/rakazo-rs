//! The in-memory `BillingEmulator` (BIL-7, E1/E2): the
//! deterministic provider tests and development run
//! against, mirroring TS `billing-emulator.ts` method by
//! method, quirks included (a completed seat checkout
//! stays open for replay; `cancelAll` still timestamps
//! already-ended rows on delete paths it owns).

use std::collections::{HashMap, HashSet};
use std::sync::Mutex;

use chrono::{DateTime, Duration, Utc};

use rakazo_contracts::billing::{ByokInterval, ByokTier};

use super::stripe_reads::NowFn;
use super::stripe_webhook::{parse_stripe_webhook, sign_stripe_webhook};
use super::{
    BillingByokCheckoutRequest, BillingByokPlanChange,
    BillingCheckoutRequest, BillingCreditCheckoutRequest, BillingCreditPurchase, BillingDescriptor,
    BillingError, BillingFuture, BillingInterval, BillingPrice,
    BillingProvider, BillingSubscriptionSnapshot, BillingSubscriptionStatus, WebhookOutcome,
};

const WEBHOOK_SECRET: &str = "billing-emulator-webhook-secret";
const BYOK_PRICE_ID: &str = "price_byok_emulated";
const DAY_MS: i64 = 86_400_000;

/// Options for `BillingEmulator::new` (TS
/// `BillingEmulatorOptions`, all fields defaulted).
#[derive(Clone)]
pub struct BillingEmulatorOptions {
    pub namespace: String,
    pub model_credits: bool,
    pub price: BillingPrice,
    pub now: Option<NowFn>,
}

impl Default for BillingEmulatorOptions {
    fn default() -> Self {
        BillingEmulatorOptions {
            namespace: "emulated".to_owned(),
            model_credits: false,
            price: BillingPrice {
                amount: 1000,
                currency: "usd".to_owned(),
                interval: BillingInterval::Month,
                interval_count: 1,
            },
            now: None,
        }
    }
}

#[derive(Clone)]
struct EmulatedSubscription {
    snapshot: BillingSubscriptionSnapshot,
    customer_id: String,
    created: i64,
}

#[derive(Clone, PartialEq)]
enum StoredCheckout {
    Seat(BillingCheckoutRequest),
    Credit(BillingCreditCheckoutRequest),
    Byok(BillingByokCheckoutRequest),
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SessionKind {
    Seat,
    Credit,
    Byok,
}

struct SessionInfo {
    kind: SessionKind,
    customer_id: String,
    request: StoredCheckout,
}

#[derive(Default)]
struct EmulatorState {
    customers: HashMap<String, (String, String)>,
    subscriptions: Vec<EmulatedSubscription>,
    checkouts: HashMap<String, BillingCheckoutRequest>,
    credit_checkouts: HashMap<String, BillingCreditCheckoutRequest>,
    byok_checkouts: HashMap<String, BillingByokCheckoutRequest>,
    credit_purchases: HashMap<String, Vec<BillingCreditPurchase>>,
    sessions: HashMap<String, SessionInfo>,
    balance_credits: HashMap<String, i64>,
    balance_references: HashSet<String>,
    sequence: u64,
    customer_sequence: u64,
    session_sequence: u64,
}

/// The offline, deterministic billing provider. Every
/// method locks `state`; helpers never await under it.
pub struct BillingEmulator {
    price: BillingPrice,
    model_credits: bool,
    namespace: String,
    now: NowFn,
    state: Mutex<EmulatorState>,
}

impl BillingEmulator {
    pub fn new(options: BillingEmulatorOptions) -> Self {
        let now = options.now.unwrap_or_else(|| {
            std::sync::Arc::new(|| {
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_millis() as i64)
                    .unwrap_or(0)
            })
        });
        BillingEmulator {
            price: options.price,
            model_credits: options.model_credits,
            namespace: options.namespace,
            now,
            state: Mutex::new(EmulatorState::default()),
        }
    }

    fn now_ms(&self) -> i64 {
        (self.now)()
    }

    fn now_dt(&self) -> DateTime<Utc> {
        DateTime::from_timestamp_millis(self.now_ms()).unwrap_or_default()
    }

    /// Test helper: the customer finishes the last seat
    /// checkout they started. The open entry stays (TS
    /// quirk): completing twice subscribes twice.
    pub fn complete_checkout(
        &self,
        customer_id: &str,
        status: Option<BillingSubscriptionStatus>,
        card_fingerprint: &str,
    ) -> String {
        let mut state = self.state.lock().unwrap();
        let checkout = state
            .checkouts
            .get(customer_id)
            .cloned()
            .unwrap_or_else(|| panic!("No checkout for {customer_id}"));
        state.sequence += 1;
        let n = state.sequence;
        let now_seconds = self.now_ms() / 1000;
        let trial_end = checkout
            .trial_days
            .map(|days| now_seconds + days * 86_400);
        let effective = status.unwrap_or(if trial_end.is_some() {
            BillingSubscriptionStatus::Trialing
        } else {
            BillingSubscriptionStatus::Active
        });
        let mut snapshot = blank_snapshot(
            format!("sub_emulated_{n}"),
            format!("si_emulated_{n}"),
            "price_emulated",
            effective,
        );
        snapshot.card_fingerprint = Some(card_fingerprint.to_owned());
        if trial_end.is_none()
            && !(status.is_some() && status != Some(BillingSubscriptionStatus::Active))
        {
            snapshot.paid_at = DateTime::from_timestamp(now_seconds, 0);
        }
        snapshot.seats = checkout.seats;
        snapshot.trial_ends_at =
            trial_end.and_then(|sec| DateTime::from_timestamp(sec, 0));
        snapshot.current_period_starts_at = DateTime::from_timestamp(now_seconds, 0);
        snapshot.current_period_ends_at = DateTime::from_timestamp(
            trial_end.unwrap_or(now_seconds + 30 * 86_400),
            0,
        );
        let subscription_id = snapshot.subscription_id.clone();
        state.subscriptions.push(EmulatedSubscription {
            snapshot,
            customer_id: customer_id.to_owned(),
            created: now_seconds + n as i64,
        });
        subscription_id
    }

    /// Test helper: the customer pays for the credits
    /// checkout they started (one-off or monthly).
    pub fn complete_credit_checkout(
        &self,
        customer_id: &str,
        card_fingerprint: &str,
    ) -> BillingCreditPurchase {
        let mut state = self.state.lock().unwrap();
        let checkout = state
            .credit_checkouts
            .remove(customer_id)
            .unwrap_or_else(|| panic!("No credit checkout for {customer_id}"));
        state.sequence += 1;
        let n = state.sequence;
        let now = self.now_dt();
        let purchase = BillingCreditPurchase {
            id: format!("credit_{}_{n}", self.namespace),
            amount_cents: checkout.amount_cents,
            expires_at: checkout
                .monthly
                .then(|| iso_ms(now + Duration::milliseconds(30 * DAY_MS))),
            disputed_cents: None,
        };
        state
            .credit_purchases
            .entry(customer_id.to_owned())
            .or_default()
            .push(purchase.clone());
        if checkout.monthly {
            let mut snapshot = blank_snapshot(
                format!("sub_credit_{n}"),
                format!("si_credit_{n}"),
                "price_credit_emulated",
                BillingSubscriptionStatus::Active,
            );
            snapshot.card_fingerprint = Some(card_fingerprint.to_owned());
            snapshot.paid_at = Some(now);
            snapshot.credit_amount_cents = Some(checkout.amount_cents);
            snapshot.current_period_starts_at = Some(now);
            snapshot.current_period_ends_at =
                Some(now + Duration::milliseconds(30 * DAY_MS));
            state.subscriptions.push(EmulatedSubscription {
                snapshot,
                customer_id: customer_id.to_owned(),
                created: now.timestamp() + n as i64,
            });
        }
        purchase
    }

    /// Test helper: the customer pays for the own-key
    /// checkout they started.
    pub fn complete_byok_checkout(
        &self,
        customer_id: &str,
        card_fingerprint: &str,
    ) -> String {
        let mut state = self.state.lock().unwrap();
        let checkout = state
            .byok_checkouts
            .remove(customer_id)
            .unwrap_or_else(|| panic!("No own-key checkout for {customer_id}"));
        state.sequence += 1;
        let n = state.sequence;
        let now = self.now_dt();
        let trial_ends_at = checkout
            .trial_days
            .map(|days| now + Duration::milliseconds(days * DAY_MS));
        let interval = checkout.interval.unwrap_or(ByokInterval::Month);
        let mut snapshot = blank_snapshot(
            format!("sub_byok_{n}"),
            format!("si_byok_{n}"),
            BYOK_PRICE_ID,
            if trial_ends_at.is_some() {
                BillingSubscriptionStatus::Trialing
            } else {
                BillingSubscriptionStatus::Active
            },
        );
        snapshot.byok_plan = Some(true);
        snapshot.byok_price_cents = Some(checkout.amount_cents);
        snapshot.byok_interval = Some(interval);
        snapshot.byok_tier = Some(checkout.tier.unwrap_or(ByokTier::Standard));
        snapshot.card_fingerprint = Some(card_fingerprint.to_owned());
        if trial_ends_at.is_none() {
            snapshot.paid_at = Some(now);
        }
        snapshot.trial_ends_at = trial_ends_at;
        snapshot.current_period_starts_at = Some(now);
        snapshot.current_period_ends_at = Some(
            trial_ends_at.unwrap_or_else(|| {
                now + Duration::milliseconds(
                    (if interval == ByokInterval::Year { 365 } else { 30 }) * DAY_MS,
                )
            }),
        );
        let subscription_id = snapshot.subscription_id.clone();
        state.subscriptions.push(EmulatedSubscription {
            snapshot,
            customer_id: customer_id.to_owned(),
            created: now.timestamp() + n as i64,
        });
        subscription_id
    }

    /// Test helper: moves the customer's newest
    /// subscription to `status`.
    pub fn set_status(&self, customer_id: &str, status: BillingSubscriptionStatus) {
        let mut state = self.state.lock().unwrap();
        let index = newest_index(&state, customer_id)
            .unwrap_or_else(|| panic!("No subscription for {customer_id}"));
        state.subscriptions[index].snapshot.status = status;
    }

    /// Test helper: the charge for the customer's newest
    /// subscription goes through.
    pub fn pay(&self, customer_id: &str) {
        let mut state = self.state.lock().unwrap();
        let index = newest_index(&state, customer_id)
            .unwrap_or_else(|| panic!("No subscription for {customer_id}"));
        state.subscriptions[index].snapshot.status = BillingSubscriptionStatus::Active;
        let now = self.now_dt();
        state.subscriptions[index].snapshot.paid_at = Some(now);
    }

    /// Test helper: the balance credit granted to a
    /// customer so far, in cents (TS
    /// `provider.balanceCredits`).
    pub fn balance_credit_cents(&self, customer_id: &str) -> i64 {
        self.state
            .lock()
            .unwrap()
            .balance_credits
            .get(customer_id)
            .copied()
            .unwrap_or_default()
    }

    /// Test helper: one stored subscription by id, as
    /// the provider currently holds it.
    pub fn subscription_snapshot(
        &self,
        subscription_id: &str,
    ) -> Option<super::BillingSubscriptionSnapshot> {
        self.state
            .lock()
            .unwrap()
            .subscriptions
            .iter()
            .find(|sub| sub.snapshot.subscription_id == subscription_id)
            .map(|sub| sub.snapshot.clone())
    }

    /// Test helper: deleting the customer cancels its
    /// subscriptions and blocks further calls.
    pub fn delete_customer(&self, customer_id: &str) {
        let mut state = self.state.lock().unwrap();
        require_customer(&state, customer_id).expect("customer exists");
        let now = self.now_dt();
        cancel_all(&mut state, customer_id, now);
        state.customers.remove(customer_id);
    }

    /// Test helper: expire one checkout session by id.
    pub fn expire_checkout(&self, id: &str) {
        let mut state = self.state.lock().unwrap();
        expire_session(&mut state, id);
    }

    /// Test helper: a webhook signature this emulator's
    /// `parse_webhook` accepts.
    pub fn sign_webhook(&self, body: &str, timestamp_seconds: i64) -> String {
        sign_stripe_webhook(WEBHOOK_SECRET, body.as_bytes(), timestamp_seconds)
    }
}

fn require_customer(state: &EmulatorState, customer_id: &str) -> Result<(), BillingError> {
    if state.customers.contains_key(customer_id) {
        Ok(())
    } else {
        Err(BillingError::CustomerNotFound)
    }
}

fn for_customer_indices(state: &EmulatorState, customer_id: &str) -> Vec<usize> {
    state
        .subscriptions
        .iter()
        .enumerate()
        .filter(|(_, s)| s.customer_id == customer_id)
        .map(|(index, _)| index)
        .collect()
}

/// TS `pickBillingSubscription`: newest granting, else
/// newest holding, else newest (stable for equal created).
fn pick_index(state: &EmulatorState, customer_id: &str) -> Option<usize> {
    let mut indices = for_customer_indices(state, customer_id);
    indices.sort_by(|a, b| {
        state.subscriptions[*b]
            .created
            .cmp(&state.subscriptions[*a].created)
    });
    indices
        .iter()
        .copied()
        .find(|i| state.subscriptions[*i].snapshot.status.grants_access())
        .or_else(|| {
            indices
                .iter()
                .copied()
                .find(|i| state.subscriptions[*i].snapshot.status.holds())
        })
        .or_else(|| indices.first().copied())
}

fn newest_index(state: &EmulatorState, customer_id: &str) -> Option<usize> {
    // JS stable sort keeps the earliest inserted among equals.
    let mut best: Option<usize> = None;
    for index in for_customer_indices(state, customer_id) {
        if best.is_none_or(|b| {
            state.subscriptions[index].created > state.subscriptions[b].created
        }) {
            best = Some(index);
        }
    }
    best
}

fn iso_ms(dt: DateTime<Utc>) -> String {
    dt.format("%Y-%m-%dT%H:%M:%S.%3fZ").to_string()
}

fn renew_credits(
    state: &mut EmulatorState,
    customer_id: &str,
    now_ms: i64,
    namespace: &str,
) {
    for index in for_customer_indices(state, customer_id) {
        let credit = state.subscriptions[index].snapshot.credit_amount_cents;
        let Some(credit) = credit else { continue };
        if state.subscriptions[index].snapshot.status != BillingSubscriptionStatus::Active {
            continue;
        }
        while let Some(period_end) = state.subscriptions[index].snapshot.current_period_ends_at {
            if period_end.timestamp_millis() > now_ms {
                break;
            }
            if state.subscriptions[index].snapshot.cancel_at_period_end {
                state.subscriptions[index].snapshot.status = BillingSubscriptionStatus::Canceled;
                state.subscriptions[index].snapshot.ended_at = Some(period_end);
                break;
            }
            let new_end = period_end + Duration::milliseconds(30 * DAY_MS);
            state.subscriptions[index].snapshot.current_period_starts_at = Some(period_end);
            state.subscriptions[index].snapshot.current_period_ends_at = Some(new_end);
            state.sequence += 1;
            let purchase = BillingCreditPurchase {
                id: format!("renewal_{namespace}_{}", state.sequence),
                amount_cents: credit,
                expires_at: Some(iso_ms(new_end)),
                disputed_cents: None,
            };
            state
                .credit_purchases
                .entry(customer_id.to_owned())
                .or_default()
                .push(purchase);
        }
    }
}

fn cancel_all(state: &mut EmulatorState, customer_id: &str, now: DateTime<Utc>) {
    state.checkouts.remove(customer_id);
    state.byok_checkouts.remove(customer_id);
    state.credit_checkouts.remove(customer_id);
    for index in for_customer_indices(state, customer_id) {
        if state.subscriptions[index].snapshot.status == BillingSubscriptionStatus::Canceled {
            continue;
        }
        state.subscriptions[index].snapshot.status = BillingSubscriptionStatus::Canceled;
        state.subscriptions[index].snapshot.ended_at = Some(now);
    }
}

#[allow(clippy::too_many_arguments)]
fn open_session(
    state: &mut EmulatorState,
    kind: SessionKind,
    customer_id: &str,
    request: StoredCheckout,
    namespace: &str,
) -> (String, String) {
    match &request {
        StoredCheckout::Seat(req) => {
            state.checkouts.insert(customer_id.to_owned(), req.clone());
        }
        StoredCheckout::Credit(req) => {
            state
                .credit_checkouts
                .insert(customer_id.to_owned(), req.clone());
        }
        StoredCheckout::Byok(req) => {
            state.byok_checkouts.insert(customer_id.to_owned(), req.clone());
        }
    }
    // A newer checkout replaces the customer's earlier one
    // of this kind, so its session is kept no longer.
    state
        .sessions
        .retain(|_, s| !(s.kind == kind && s.customer_id == customer_id));
    state.session_sequence += 1;
    let id = format!("cs_{namespace}_{}", state.session_sequence);
    let kind_name = match kind {
        SessionKind::Seat => "checkout",
        SessionKind::Credit => "credits",
        SessionKind::Byok => "byok",
    };
    state.sessions.insert(
        id.clone(),
        SessionInfo {
            kind,
            customer_id: customer_id.to_owned(),
            request,
        },
    );
    (
        id.clone(),
        format!("https://billing.emulator.invalid/{kind_name}/{customer_id}"),
    )
}

fn expire_session(state: &mut EmulatorState, id: &str) {
    let Some(info) = state.sessions.remove(id) else {
        return;
    };
    // Only while it is still the customer's open session:
    // a newer one stays payable.
    let still_open = match &info.request {
        StoredCheckout::Seat(req) => state.checkouts.get(&info.customer_id) == Some(req),
        StoredCheckout::Credit(req) => {
            state.credit_checkouts.get(&info.customer_id) == Some(req)
        }
        StoredCheckout::Byok(req) => state.byok_checkouts.get(&info.customer_id) == Some(req),
    };
    if still_open {
        match info.kind {
            SessionKind::Seat => {
                state.checkouts.remove(&info.customer_id);
            }
            SessionKind::Credit => {
                state.credit_checkouts.remove(&info.customer_id);
            }
            SessionKind::Byok => {
                state.byok_checkouts.remove(&info.customer_id);
            }
        }
    }
}

fn blank_snapshot(
    subscription_id: String,
    item_id: String,
    price_id: &str,
    status: BillingSubscriptionStatus,
) -> BillingSubscriptionSnapshot {
    BillingSubscriptionSnapshot {
        credit_amount_cents: None,
        subscription_id,
        subscription_item_id: item_id,
        price_id: price_id.to_owned(),
        status,
        seats: 1,
        trial_ends_at: None,
        current_period_starts_at: None,
        current_period_ends_at: None,
        cancel_at_period_end: false,
        ended_at: None,
        paid_at: None,
        byok_plan: None,
        byok_price_cents: None,
        byok_interval: None,
        byok_tier: None,
        card_fingerprint: None,
        cancellation_reason: None,
        cancellation_comment: None,
    }
}

impl BillingProvider for BillingEmulator {
    fn describe(&self) -> BillingDescriptor {
        BillingDescriptor {
            id: "billing-emulator".to_owned(),
            contract_version: "1".to_owned(),
            adapter_version: "0.1.0".to_owned(),
            capabilities: super::BillingCapabilities {
                trials: true,
                portal: true,
                model_credits: Some(self.model_credits),
            },
        }
    }

    fn get_price<'a>(&'a self) -> BillingFuture<'a, BillingPrice> {
        Box::pin(async move { Ok(self.price.clone()) })
    }

    fn create_customer<'a>(
        &'a self,
        email: String,
        organization_id: String,
    ) -> BillingFuture<'a, String> {
        Box::pin(async move {
            let mut state = self.state.lock().unwrap();
            state.customer_sequence += 1;
            let id = format!("cus_{}_{}", self.namespace, state.customer_sequence);
            state
                .customers
                .insert(id.clone(), (email, organization_id));
            Ok(id)
        })
    }

    fn create_checkout<'a>(
        &'a self,
        input: BillingCheckoutRequest,
    ) -> BillingFuture<'a, (String, String)> {
        Box::pin(async move {
            let mut state = self.state.lock().unwrap();
            require_customer(&state, &input.customer_id)?;
            if for_customer_indices(&state, &input.customer_id)
                .iter()
                .any(|i| state.subscriptions[*i].snapshot.status.holds())
            {
                return Err(BillingError::CheckoutCompleted);
            }
            let customer_id = input.customer_id.clone();
            Ok(open_session(
                &mut state,
                SessionKind::Seat,
                &customer_id,
                StoredCheckout::Seat(input),
                &self.namespace.clone(),
            ))
        })
    }

    fn create_credit_checkout<'a>(
        &'a self,
        input: BillingCreditCheckoutRequest,
    ) -> BillingFuture<'a, (String, String)> {
        Box::pin(async move {
            let mut state = self.state.lock().unwrap();
            require_customer(&state, &input.customer_id)?;
            if input.monthly
                && for_customer_indices(&state, &input.customer_id)
                    .iter()
                    .any(|i| {
                        let s = &state.subscriptions[*i].snapshot;
                        s.price_id != BYOK_PRICE_ID && s.status.holds()
                    })
            {
                return Err(BillingError::CheckoutCompleted);
            }
            let customer_id = input.customer_id.clone();
            Ok(open_session(
                &mut state,
                SessionKind::Credit,
                &customer_id,
                StoredCheckout::Credit(input),
                &self.namespace.clone(),
            ))
        })
    }

    fn create_byok_checkout<'a>(
        &'a self,
        input: BillingByokCheckoutRequest,
    ) -> BillingFuture<'a, (String, String)> {
        Box::pin(async move {
            let mut state = self.state.lock().unwrap();
            require_customer(&state, &input.customer_id)?;
            if for_customer_indices(&state, &input.customer_id)
                .iter()
                .any(|i| state.subscriptions[*i].snapshot.status.holds())
            {
                return Err(BillingError::CheckoutCompleted);
            }
            let customer_id = input.customer_id.clone();
            Ok(open_session(
                &mut state,
                SessionKind::Byok,
                &customer_id,
                StoredCheckout::Byok(input),
                &self.namespace.clone(),
            ))
        })
    }

    fn end_trial<'a>(&'a self, customer_id: String) -> BillingFuture<'a, ()> {
        Box::pin(async move {
            let mut state = self.state.lock().unwrap();
            let Some(index) = pick_index(&state, &customer_id) else {
                return Ok(());
            };
            let snapshot = &mut state.subscriptions[index].snapshot;
            if snapshot.status != BillingSubscriptionStatus::Trialing
                || snapshot.cancel_at_period_end
            {
                return Ok(());
            }
            let now = self.now_dt();
            snapshot.status = BillingSubscriptionStatus::Active;
            snapshot.paid_at = Some(now);
            snapshot.trial_ends_at = Some(now);
            snapshot.current_period_starts_at = Some(now);
            snapshot.current_period_ends_at = Some(
                now + Duration::milliseconds(
                    (if snapshot.byok_interval == Some(ByokInterval::Year) {
                        365
                    } else {
                        30
                    }) * DAY_MS,
                ),
            );
            Ok(())
        })
    }

    fn change_byok_plan<'a>(
        &'a self,
        customer_id: String,
        subscription_id: String,
        change: BillingByokPlanChange,
    ) -> BillingFuture<'a, bool> {
        Box::pin(async move {
            let mut state = self.state.lock().unwrap();
            let indices = for_customer_indices(&state, &customer_id);
            let Some(index) = indices
                .iter()
                .copied()
                .find(|i| state.subscriptions[*i].snapshot.subscription_id == subscription_id)
            else {
                return Ok(false);
            };
            let snapshot = &state.subscriptions[index].snapshot;
            let status_ok = if change.resume {
                snapshot.status == BillingSubscriptionStatus::Trialing
            } else {
                matches!(
                    snapshot.status,
                    BillingSubscriptionStatus::Active | BillingSubscriptionStatus::Trialing
                )
            };
            let any_credit_holds = indices.iter().any(|i| {
                let s = &state.subscriptions[*i].snapshot;
                s.credit_amount_cents.is_some() && s.status.holds()
            });
            if snapshot.price_id != BYOK_PRICE_ID
                || !status_ok
                || snapshot.cancel_at_period_end != change.resume
                || snapshot.byok_tier != Some(change.from.tier)
                || snapshot.byok_interval != Some(change.from.interval)
                || snapshot.byok_price_cents != Some(change.from.amount_cents)
                || any_credit_holds
            {
                return Ok(false);
            }
            let now = self.now_dt();
            let snapshot = &mut state.subscriptions[index].snapshot;
            snapshot.byok_tier = Some(change.to.tier);
            snapshot.byok_price_cents = Some(change.to.amount_cents);
            snapshot.byok_interval = Some(change.to.interval);
            snapshot.cancel_at_period_end = false;
            if snapshot.status != BillingSubscriptionStatus::Trialing
                && change.to.interval != change.from.interval
            {
                snapshot.current_period_starts_at = Some(now);
                snapshot.current_period_ends_at = Some(
                    now + Duration::milliseconds(
                        (if change.to.interval == ByokInterval::Year {
                            365
                        } else {
                            30
                        }) * DAY_MS,
                    ),
                );
            }
            Ok(true)
        })
    }

    fn end_byok_plans<'a>(&'a self, customer_id: String) -> BillingFuture<'a, ()> {
        Box::pin(async move {
            let mut state = self.state.lock().unwrap();
            for index in for_customer_indices(&state, &customer_id) {
                if state.subscriptions[index].snapshot.price_id == BYOK_PRICE_ID {
                    state.subscriptions[index].snapshot.cancel_at_period_end = true;
                }
            }
            Ok(())
        })
    }

    fn grant_balance_credit<'a>(
        &'a self,
        customer_id: String,
        amount_cents: i64,
        reference: String,
    ) -> BillingFuture<'a, ()> {
        Box::pin(async move {
            let mut state = self.state.lock().unwrap();
            require_customer(&state, &customer_id)?;
            if !state.balance_references.insert(reference) {
                return Ok(());
            }
            *state.balance_credits.entry(customer_id).or_default() += amount_cents;
            Ok(())
        })
    }

    fn list_credit_purchases<'a>(
        &'a self,
        customer_id: String,
    ) -> BillingFuture<'a, Vec<BillingCreditPurchase>> {
        Box::pin(async move {
            let mut state = self.state.lock().unwrap();
            require_customer(&state, &customer_id)?;
            let now_ms = self.now_ms();
            let namespace = self.namespace.clone();
            renew_credits(&mut state, &customer_id, now_ms, &namespace);
            Ok(state
                .credit_purchases
                .get(&customer_id)
                .cloned()
                .unwrap_or_default())
        })
    }

    fn set_monthly_credits<'a>(
        &'a self,
        customer_id: String,
        amount_cents: i64,
    ) -> BillingFuture<'a, ()> {
        Box::pin(async move {
            let mut state = self.state.lock().unwrap();
            let now_ms = self.now_ms();
            let namespace = self.namespace.clone();
            renew_credits(&mut state, &customer_id, now_ms, &namespace);
            let Some(index) = pick_index(&state, &customer_id) else {
                return Err(BillingError::NoMonthlyCredits);
            };
            let (current, period_end, holds) = {
                let chosen = &state.subscriptions[index].snapshot;
                (
                    chosen.credit_amount_cents,
                    chosen.current_period_ends_at,
                    chosen.status.holds(),
                )
            };
            let Some(current) = current else {
                return Err(BillingError::NoMonthlyCredits);
            };
            if !holds {
                return Err(BillingError::NoMonthlyCredits);
            }
            if amount_cents > current {
                state.sequence += 1;
                let purchase = BillingCreditPurchase {
                    id: format!("upgrade_{namespace}_{}", state.sequence),
                    amount_cents: amount_cents - current,
                    expires_at: period_end.map(iso_ms),
                    disputed_cents: None,
                };
                state
                    .credit_purchases
                    .entry(customer_id)
                    .or_default()
                    .push(purchase);
            }
            state.subscriptions[index]
                .snapshot
                .credit_amount_cents = Some(amount_cents);
            Ok(())
        })
    }

    fn get_customer_subscription<'a>(
        &'a self,
        customer_id: String,
    ) -> BillingFuture<'a, Option<BillingSubscriptionSnapshot>> {
        Box::pin(async move {
            let mut state = self.state.lock().unwrap();
            let now_ms = self.now_ms();
            let namespace = self.namespace.clone();
            renew_credits(&mut state, &customer_id, now_ms, &namespace);
            Ok(pick_index(&state, &customer_id)
                .map(|i| state.subscriptions[i].snapshot.clone()))
        })
    }

    fn update_seats<'a>(&'a self, customer_id: String, seats: i64) -> BillingFuture<'a, ()> {
        Box::pin(async move {
            let mut state = self.state.lock().unwrap();
            if let Some(index) = pick_index(&state, &customer_id) {
                let snapshot = &mut state.subscriptions[index].snapshot;
                if snapshot.price_id != BYOK_PRICE_ID && snapshot.status.holds() {
                    snapshot.seats = seats;
                }
            }
            Ok(())
        })
    }

    fn cancel_customer_subscriptions<'a>(
        &'a self,
        customer_id: String,
    ) -> BillingFuture<'a, ()> {
        Box::pin(async move {
            let mut state = self.state.lock().unwrap();
            let now = self.now_dt();
            cancel_all(&mut state, &customer_id, now);
            Ok(())
        })
    }

    fn expire_open_checkouts<'a>(&'a self, customer_id: String) -> BillingFuture<'a, ()> {
        Box::pin(async move {
            let mut state = self.state.lock().unwrap();
            state.checkouts.remove(&customer_id);
            state.byok_checkouts.remove(&customer_id);
            state.credit_checkouts.remove(&customer_id);
            Ok(())
        })
    }

    fn create_portal<'a>(
        &'a self,
        customer_id: String,
        _return_url: String,
    ) -> BillingFuture<'a, String> {
        Box::pin(async move {
            let state = self.state.lock().unwrap();
            require_customer(&state, &customer_id)?;
            Ok(format!(
                "https://billing.emulator.invalid/portal/{customer_id}"
            ))
        })
    }

    fn customer_for_payment<'a>(
        &'a self,
        _payment_id: String,
    ) -> BillingFuture<'a, Option<String>> {
        Box::pin(async move { Ok(None) })
    }

    fn expire_checkout<'a>(&'a self, id: String) -> BillingFuture<'a, ()> {
        Box::pin(async move {
            self.expire_checkout(&id);
            Ok(())
        })
    }

    fn parse_webhook(
        &self,
        raw_body: &[u8],
        signature_header: Option<&str>,
    ) -> WebhookOutcome {
        parse_stripe_webhook(
            WEBHOOK_SECRET,
            raw_body,
            signature_header,
            self.now_ms(),
        )
    }
}


