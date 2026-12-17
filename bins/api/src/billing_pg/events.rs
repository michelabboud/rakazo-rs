//! The billing event hook (BIL-9, S8): plan starts,
//! plan changes, cancellation feedback, and credits
//! connected, handed from `sync` to product analytics
//! and lifecycle mail. TS calls the analytics and
//! scheduler deps directly; in Rust they arrive through
//! this trait and the default does nothing (the account
//! area connects or drops the events). A failure is
//! logged and never stops a sync.

use std::future::Future;
use std::pin::Pin;

use chrono::DateTime;
use chrono::Utc;

use rakazo_adapters::billing::BillingSubscriptionSnapshot;
use rakazo_contracts::billing::{BillingCancellationReason, ByokInterval, ByokTier};

/// One boxed hook call.
pub type BillingEventFuture<'a> = Pin<Box<dyn Future<Output = ()> + Send + 'a>>;

/// A subscription started (S4).
#[derive(Clone, Debug)]
pub struct PlanStartedEvent {
    pub organization_id: String,
    pub customer_id: String,
    pub live: BillingSubscriptionSnapshot,
}

/// How a trial ended, as `sync` reports it (TS
/// `trialOutcome`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TrialOutcome {
    Paid,
    PaymentFailed,
    Cancelled,
    Recovered,
}

/// What a plan bills each period, as reporting names it
/// (TS `planTerms`): monthly credits include own-key.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PlanTerms {
    pub credits: bool,
    pub tier: Option<ByokTier>,
    pub interval: ByokInterval,
    pub amount_cents: i64,
}

/// A plan change worth reporting (S8): a start, a trial
/// outcome, or a first payment landing.
#[derive(Clone, Debug)]
pub struct PlanChangedEvent {
    pub organization_id: String,
    pub customer_id: String,
    pub owner_user_id: String,
    pub terms: PlanTerms,
    pub live: BillingSubscriptionSnapshot,
    pub started: bool,
    pub outcome: Option<TrialOutcome>,
    /// The snapshot's first paid-invoice time, when this
    /// sync is the first to carry one.
    pub first_paid_at: Option<DateTime<Utc>>,
    /// The provider's earliest-payment lookup, when it
    /// answered.
    pub first_payment_at: Option<DateTime<Utc>>,
}

/// Cancellation feedback captured from the provider
/// (S8).
#[derive(Clone, Debug, PartialEq)]
pub struct CancellationFeedbackEvent {
    pub organization_id: String,
    pub customer_id: String,
    pub reason: Option<BillingCancellationReason>,
    pub commented: bool,
}

/// Choosing credits with none on the account funded it
/// (S8).
#[derive(Clone, Debug, PartialEq)]
pub struct CreditsConnectedEvent {
    pub organization_id: String,
    pub user_id: String,
    pub attempt: String,
}

/// The hook `sync` reports through. Every method
/// defaults to nothing; failures are the caller's to
/// log.
pub trait BillingEvents: Send + Sync {
    fn plan_started<'a>(&'a self, event: PlanStartedEvent) -> BillingEventFuture<'a> {
        let _ = event;
        Box::pin(async {})
    }

    fn plan_changed<'a>(&'a self, event: PlanChangedEvent) -> BillingEventFuture<'a> {
        let _ = event;
        Box::pin(async {})
    }

    fn cancellation_feedback<'a>(
        &'a self,
        event: CancellationFeedbackEvent,
    ) -> BillingEventFuture<'a> {
        let _ = event;
        Box::pin(async {})
    }

    fn credits_connected<'a>(&'a self, event: CreditsConnectedEvent) -> BillingEventFuture<'a> {
        let _ = event;
        Box::pin(async {})
    }
}

/// The default hook: drops every event.
pub struct NoopBillingEvents;

impl BillingEvents for NoopBillingEvents {}
