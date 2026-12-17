//! A delegating provider wrapper for the BIL-11
//! acceptance suites: gates the customer and checkout
//! calls until released, counts plan changes, can
//! fail the next change after applying it, and can
//! refuse a trial end as uncharged. Mirrors the TS
//! `GatedCheckoutEmulator` / `SlowCheckoutEmulator`.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use tokio::sync::Notify;

use rakazo_adapters::billing::emulator::BillingEmulator;
use rakazo_adapters::billing::{
    BillingByokCheckoutRequest, BillingByokPlanChange, BillingCheckoutRequest,
    BillingCreditCheckoutRequest, BillingCreditPurchase, BillingDescriptor, BillingError,
    BillingFuture, BillingPrice, BillingProvider, BillingSubscriptionSnapshot, WebhookOutcome,
};

/// A release gate: calls wait while armed; `entered`
/// fires when a call first waits. `arm_first` parks
/// only the next caller, so a second call can complete
/// while the first is held (restart-mid-checkout).
#[derive(Default)]
pub struct Gate {
    armed: AtomicBool,
    block_first: AtomicBool,
    taken: AtomicBool,
    release: Notify,
    entered: Notify,
}

impl Gate {
    pub fn armed() -> Self {
        Self {
            armed: AtomicBool::new(true),
            ..Self::default()
        }
    }

    #[allow(dead_code)]
    pub fn arm_first(&self) {
        self.taken.store(false, Ordering::SeqCst);
        self.block_first.store(true, Ordering::SeqCst);
        self.armed.store(true, Ordering::SeqCst);
    }

    pub fn disarm(&self) {
        self.armed.store(false, Ordering::SeqCst);
        self.release.notify_waiters();
    }

    pub async fn entered(&self) {
        self.entered.notified().await;
    }

    async fn wait(&self) {
        self.entered.notify_waiters();
        let parks = !self.block_first.load(Ordering::SeqCst)
            || !self.taken.swap(true, Ordering::SeqCst);
        if !parks {
            return;
        }
        loop {
            if !self.armed.load(Ordering::SeqCst) {
                return;
            }
            let notified = self.release.notified();
            tokio::pin!(notified);
            if notified.as_mut().enable() {
                // A release already fired.
            }
            if !self.armed.load(Ordering::SeqCst) {
                return;
            }
            notified.await;
        }
    }
}

/// The wrapper provider.
pub struct StubProvider {
    pub inner: Arc<BillingEmulator>,
    pub customer_gate: Arc<Gate>,
    pub checkout_gate: Arc<Gate>,
    pub customers_created: AtomicUsize,
    pub change_calls: AtomicUsize,
    pub change_fail_after_apply: AtomicBool,
    pub end_trial_uncharged: AtomicBool,
    pub create_byok_fails: AtomicBool,
    pub max_in_flight: AtomicUsize,
    in_flight: AtomicUsize,
    pub byok_trial_days: Mutex<Vec<Option<i64>>>,
    /// Backdate synced period starts by this many days
    /// (the smaller-allowance case).
    pub period_backdate_days: AtomicI64,
    open_sessions: Mutex<HashMap<String, String>>,
    pub canceled: Notify,
}

impl StubProvider {
    pub fn new(inner: Arc<BillingEmulator>) -> Self {
        Self {
            inner,
            customer_gate: Arc::new(Gate::armed()),
            checkout_gate: Arc::new(Gate::armed()),
            customers_created: AtomicUsize::new(0),
            change_calls: AtomicUsize::new(0),
            change_fail_after_apply: AtomicBool::new(false),
            end_trial_uncharged: AtomicBool::new(false),
            create_byok_fails: AtomicBool::new(false),
            max_in_flight: AtomicUsize::new(0),
            in_flight: AtomicUsize::new(0),
            byok_trial_days: Mutex::new(Vec::new()),
            period_backdate_days: AtomicI64::new(0),
            open_sessions: Mutex::new(HashMap::new()),
            canceled: Notify::new(),
        }
    }

    #[allow(dead_code)]
    pub fn open(&self) -> Self {
        Self {
            customer_gate: Arc::new(Gate::default()),
            checkout_gate: Arc::new(Gate::default()),
            ..Self::new(self.inner.clone())
        }
    }

    #[allow(dead_code)]
    pub fn open_sessions(&self) -> usize {
        self.open_sessions.lock().unwrap().len()
    }

    fn note_open(&self, id: &str, customer_id: &str) {
        self.open_sessions
            .lock()
            .unwrap()
            .insert(id.to_owned(), customer_id.to_owned());
    }

    fn note_closed(&self, id: &str) {
        self.open_sessions.lock().unwrap().remove(id);
    }

    fn enter(&self) {
        let now = self.in_flight.fetch_add(1, Ordering::SeqCst) + 1;
        self.max_in_flight.fetch_max(now, Ordering::SeqCst);
    }

    fn leave(&self) {
        self.in_flight.fetch_sub(1, Ordering::SeqCst);
    }
}

impl BillingProvider for StubProvider {
    fn describe(&self) -> BillingDescriptor {
        self.inner.describe()
    }

    fn get_price<'a>(&'a self) -> BillingFuture<'a, BillingPrice> {
        self.inner.get_price()
    }

    fn get_customer_subscription<'a>(
        &'a self,
        customer_id: String,
    ) -> BillingFuture<'a, Option<BillingSubscriptionSnapshot>> {
        Box::pin(async move {
            let mut snapshot = self.inner.get_customer_subscription(customer_id).await?;
            let days = self.period_backdate_days.load(Ordering::SeqCst);
            if days != 0
                && let Some(snapshot) = &mut snapshot
            {
                let shift = chrono::Duration::days(days);
                if let Some(start) = &mut snapshot.current_period_starts_at {
                    *start -= shift;
                }
                if let Some(end) = &mut snapshot.current_period_ends_at {
                    *end -= shift;
                }
            }
            Ok(snapshot)
        })
    }

    fn list_credit_purchases<'a>(
        &'a self,
        customer_id: String,
    ) -> BillingFuture<'a, Vec<BillingCreditPurchase>> {
        self.inner.list_credit_purchases(customer_id)
    }

    fn parse_webhook(&self, raw_body: &[u8], signature_header: Option<&str>) -> WebhookOutcome {
        self.inner.parse_webhook(raw_body, signature_header)
    }

    fn customer_for_payment<'a>(
        &'a self,
        payment_id: String,
    ) -> BillingFuture<'a, Option<String>> {
        self.inner.customer_for_payment(payment_id)
    }

    fn create_customer<'a>(
        &'a self,
        email: String,
        organization_id: String,
    ) -> BillingFuture<'a, String> {
        Box::pin(async move {
            self.customer_gate.wait().await;
            let customer = self.inner.create_customer(email, organization_id).await?;
            self.customers_created.fetch_add(1, Ordering::SeqCst);
            Ok(customer)
        })
    }

    fn create_credit_checkout<'a>(
        &'a self,
        input: BillingCreditCheckoutRequest,
    ) -> BillingFuture<'a, (String, String)> {
        Box::pin(async move {
            self.enter();
            self.checkout_gate.wait().await;
            let customer_id = input.customer_id.clone();
            let result = self.inner.create_credit_checkout(input).await;
            self.leave();
            if let Ok((id, _)) = &result {
                self.note_open(id, &customer_id);
            }
            result
        })
    }

    fn create_byok_checkout<'a>(
        &'a self,
        input: BillingByokCheckoutRequest,
    ) -> BillingFuture<'a, (String, String)> {
        Box::pin(async move {
            self.enter();
            self.checkout_gate.wait().await;
            self.byok_trial_days
                .lock()
                .unwrap()
                .push(input.trial_days);
            let customer_id = input.customer_id.clone();
            let result = if self.create_byok_fails.swap(false, Ordering::SeqCst) {
                Err(BillingError::Request {
                    status: 500,
                    message: "checkout refused".to_owned(),
                    error_type: None,
                })
            } else {
                self.inner.create_byok_checkout(input).await
            };
            self.leave();
            if let Ok((id, _)) = &result {
                self.note_open(id, &customer_id);
            }
            result
        })
    }

    fn create_checkout<'a>(
        &'a self,
        input: BillingCheckoutRequest,
    ) -> BillingFuture<'a, (String, String)> {
        Box::pin(async move {
            self.enter();
            self.checkout_gate.wait().await;
            let customer_id = input.customer_id.clone();
            let result = self.inner.create_checkout(input).await;
            self.leave();
            if let Ok((id, _)) = &result {
                self.note_open(id, &customer_id);
            }
            result
        })
    }

    fn expire_open_checkouts<'a>(&'a self, customer_id: String) -> BillingFuture<'a, ()> {
        Box::pin(async move {
            let result = self.inner.expire_open_checkouts(customer_id.clone()).await;
            if result.is_ok() {
                // The emulator expired this customer's sessions.
                let mut open = self.open_sessions.lock().unwrap();
                open.retain(|_, owner| owner != &customer_id);
            }
            result
        })
    }

    fn expire_checkout<'a>(&'a self, id: String) -> BillingFuture<'a, ()> {
        Box::pin(async move {
            let result = BillingProvider::expire_checkout(&*self.inner, id.clone()).await;
            if result.is_ok() {
                self.note_closed(&id);
            }
            result
        })
    }

    fn create_portal<'a>(
        &'a self,
        customer_id: String,
        return_url: String,
    ) -> BillingFuture<'a, String> {
        self.inner.create_portal(customer_id, return_url)
    }

    fn update_seats<'a>(&'a self, customer_id: String, seats: i64) -> BillingFuture<'a, ()> {
        self.inner.update_seats(customer_id, seats)
    }

    fn set_monthly_credits<'a>(
        &'a self,
        customer_id: String,
        amount_cents: i64,
    ) -> BillingFuture<'a, ()> {
        self.inner.set_monthly_credits(customer_id, amount_cents)
    }

    fn change_byok_plan<'a>(
        &'a self,
        customer_id: String,
        subscription_id: String,
        change: BillingByokPlanChange,
    ) -> BillingFuture<'a, bool> {
        Box::pin(async move {
            self.change_calls.fetch_add(1, Ordering::SeqCst);
            let changed = self
                .inner
                .change_byok_plan(customer_id, subscription_id, change)
                .await?;
            if self.change_fail_after_apply.swap(false, Ordering::SeqCst) {
                return Err(BillingError::Request {
                    status: 500,
                    message: "answer lost".to_owned(),
                    error_type: None,
                });
            }
            Ok(changed)
        })
    }

    fn end_trial<'a>(&'a self, customer_id: String) -> BillingFuture<'a, ()> {
        Box::pin(async move {
            if self.end_trial_uncharged.load(Ordering::SeqCst) {
                return Err(BillingError::PaymentNotCompleted);
            }
            self.inner.end_trial(customer_id).await
        })
    }

    fn end_byok_plans<'a>(&'a self, customer_id: String) -> BillingFuture<'a, ()> {
        self.inner.end_byok_plans(customer_id)
    }

    fn grant_balance_credit<'a>(
        &'a self,
        customer_id: String,
        amount_cents: i64,
        reference_id: String,
    ) -> BillingFuture<'a, ()> {
        self.inner
            .grant_balance_credit(customer_id, amount_cents, reference_id)
    }

    fn cancel_customer_subscriptions<'a>(
        &'a self,
        customer_id: String,
    ) -> BillingFuture<'a, ()> {
        Box::pin(async move {
            let result = self
                .inner
                .cancel_customer_subscriptions(customer_id.clone())
                .await;
            if result.is_ok() {
                self.open_sessions
                    .lock()
                    .unwrap()
                    .retain(|_, owner| owner != &customer_id);
            }
            self.canceled.notify_waiters();
            result
        })
    }
}
