//! The Postgres billing service (BIL-9): provider
//! selection at startup, subscription sync, the two
//! public routes, referrals, and partner-sales
//! reporting. TS roots: `apps/api/src/billing/billing.ts`,
//! `billing-webhook.ts`, `referrals.ts`,
//! `partner-sales.ts`, and the startup wiring in
//! `apps/api/src/app.ts`. BIL-10/BIL-11 add the
//! procedures on this service.

pub mod cancel;
pub mod checkout;
pub mod computer_sizes;
pub mod computer_usage;
pub mod credit_codes;
pub mod events;
pub mod funding;
pub mod grants;
pub mod monthly_credits;
pub mod partner_sales;
pub mod plan_changes;
pub mod provider;
pub mod referrals;
pub mod routes;
pub mod status;
pub mod sync;
pub mod terms;

use std::sync::Arc;

use sqlx::PgPool;

use rakazo_adapters::billing::partner_program::PartnerProgram;
use rakazo_adapters::billing::{BillingError, BillingProvider};
use computer_usage::SandboxPricing;
use rakazo_db::billing::{AccountError, LedgerError};

use crate::auth_guard::ActorResolver;

pub use events::BillingEvents;
pub use provider::BillingProviderEnv;
pub use routes::{merge_guarded, merge_public, public_routes, router};

/// Service failures across the db and provider seams.
#[derive(Debug, thiserror::Error)]
pub enum ServiceError {
    #[error(transparent)]
    Account(#[from] AccountError),
    #[error(transparent)]
    Ledger(#[from] LedgerError),
    #[error(transparent)]
    Provider(#[from] BillingError),
    #[error(transparent)]
    Partner(#[from] rakazo_adapters::billing::partner_program::PartnerProgramError),
    #[error(transparent)]
    Db(#[from] sqlx::Error),
    #[error("{0}")]
    Message(String),
}

pub type ServiceResult<T> = Result<T, ServiceError>;

/// The shared billing service state (cheap to clone).
/// `provider` is `None` when billing is off (U3): the
/// procedures then answer `NOT_FOUND` and the public
/// routes are not mounted.
#[derive(Clone)]
pub struct BillingPg {
    pool: PgPool,
    provider: Option<Arc<dyn BillingProvider>>,
    web_origin: String,
    referrals: referrals::Referrals,
    partner: Option<Arc<dyn PartnerProgram>>,
    events: Arc<dyn BillingEvents>,
    actor_resolver: Option<ActorResolver>,
    credit_codes: Vec<credit_codes::CreditCodeDef>,
    admin_emails: Vec<String>,
    sandbox: Option<Arc<dyn SandboxPricing>>,
    media: Option<HostedMediaPrices>,
    managed_models: Option<bool>,
    seat_price_cache: Arc<std::sync::Mutex<Option<(serde_json::Value, std::time::Instant)>>>,
}

/// The deployment's hosted-media prices (BIL-10 S11):
/// what the tools area sells, passed in as an option.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct HostedMediaPrices {
    pub images: bool,
    pub video: bool,
    pub image_micros: i64,
    pub video_micros: i64,
}

impl BillingPg {
    pub fn new(
        pool: PgPool,
        provider: Option<Arc<dyn BillingProvider>>,
        web_origin: String,
    ) -> Self {
        let referrals = referrals::Referrals::new(pool.clone(), provider.clone())
            .with_web_origin(web_origin.clone());
        BillingPg {
            pool,
            provider,
            web_origin,
            referrals,
            partner: None,
            events: Arc::new(events::NoopBillingEvents),
            actor_resolver: None,
            credit_codes: Vec::new(),
            admin_emails: Vec::new(),
            sandbox: None,
            media: None,
            managed_models: None,
            seat_price_cache: Arc::new(std::sync::Mutex::new(None)),
        }
    }

    pub fn seat_price_cache(
        &self,
    ) -> &Arc<std::sync::Mutex<Option<(serde_json::Value, std::time::Instant)>>> {
        &self.seat_price_cache
    }

    /// Install the deployment's sandbox pricing
    /// surface (BIL-10): its kind prices computer hours.
    pub fn with_sandbox(mut self, sandbox: Arc<dyn SandboxPricing>) -> Self {
        self.sandbox = Some(sandbox);
        self
    }

    pub fn sandbox(&self) -> Option<&Arc<dyn SandboxPricing>> {
        self.sandbox.as_ref()
    }

    /// Install the hosted-media prices (BIL-10 S11).
    pub fn with_media(mut self, media: HostedMediaPrices) -> Self {
        self.media = Some(media);
        self
    }

    pub fn media(&self) -> Option<HostedMediaPrices> {
        self.media
    }

    /// Whether hosted models are configured (TS
    /// `managedModelsAvailable`, `?? true`): unset
    /// until the models area wires
    /// `resolve_deployment_model`.
    pub fn with_managed_models(mut self, available: bool) -> Self {
        self.managed_models = Some(available);
        self
    }

    pub fn managed_models_available(&self) -> bool {
        self.managed_models.unwrap_or(true)
    }

    /// Install the parsed `CREDIT_CODES` list (K1).
    pub fn with_credit_codes(mut self, codes: Vec<credit_codes::CreditCodeDef>) -> Self {
        self.credit_codes = codes;
        self
    }

    /// Install the admin roster (A1), already lowercased.
    pub fn with_admin_emails(mut self, emails: Vec<String>) -> Self {
        self.admin_emails = emails;
        self
    }

    pub fn credit_codes(&self) -> &[credit_codes::CreditCodeDef] {
        &self.credit_codes
    }

    pub fn admin_emails(&self) -> &[String] {
        &self.admin_emails
    }

    /// Install the partner program (P1: only with a
    /// configured key).
    pub fn with_partner_program(mut self, partner: Arc<dyn PartnerProgram>) -> Self {
        self.partner = Some(partner);
        self
    }

    /// Install the analytics/lifecycle hook (S8); the
    /// default does nothing.
    pub fn with_events(mut self, events: Arc<dyn BillingEvents>) -> Self {
        self.events = events;
        self
    }

    /// Install the session resolver the return route
    /// authenticates with (it sits outside the session
    /// guard, like TS `authenticate`).
    pub fn with_actor_resolver(mut self, resolver: ActorResolver) -> Self {
        self.actor_resolver = Some(resolver);
        self
    }

    pub fn pool(&self) -> &PgPool {
        &self.pool
    }

    pub fn provider(&self) -> Option<&Arc<dyn BillingProvider>> {
        self.provider.as_ref()
    }

    pub fn web_origin(&self) -> &str {
        &self.web_origin
    }

    /// Whether billing runs at all (U3).
    pub fn enabled(&self) -> bool {
        self.provider.is_some()
    }

    /// The provider's model-credit capability (TS
    /// `describe().capabilities.modelCredits === true`).
    pub fn model_credits(&self) -> bool {
        self.provider
            .as_ref()
            .is_some_and(|p| p.describe().capabilities.model_credits == Some(true))
    }

    pub fn referrals(&self) -> &referrals::Referrals {
        &self.referrals
    }
}
