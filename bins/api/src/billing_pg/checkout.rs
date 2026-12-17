//! Owner checkout actions (BIL-11, M1–M5/K1–K5):
//! the managed-organization gate, live-customer
//! replacement, lease-held checkout opening, own-key
//! and seat checkouts. TS root:
//! `apps/api/src/billing/billing.ts`.

use sqlx::PgPool;

use rakazo_adapters::billing::{
    BillingByokCheckoutRequest, BillingCheckoutRequest, BillingError,
};
use rakazo_contracts::billing::{BillingClient, ByokInterval, ByokTier, byok_tier_price_cents};
use rakazo_contracts::ids::Actor;
use rakazo_db::billing::{
    AccountError, BillingAccount, CheckoutLeaseOptions, LedgerError, TrialPlan, UnderLease,
    billing_account_for_organization, create_billing_account, credit_account,
    extend_byok_trial_checkout, has_billing_access, needs_billing_portal,
    organization_being_deleted, organization_for_member, organization_owner_had_trial,
    release_byok_trial_checkout, release_byok_trial_checkouts_tx, replace_billing_customer,
    reserve_byok_trial_checkout_tx, seat_count, with_checkout_lease,
};

use crate::rpc::RpcError;

use super::terms::byok_trial_available;
use super::{BillingPg, ServiceError};

/// M4: a lease lost after the session was made expires
/// it, up to three attempts (best effort, logged).
const EXPIRE_ATTEMPTS: usize = 3;

pub(crate) fn rpc(code: &'static str, message: &str, status: u16) -> RpcError {
    RpcError {
        code,
        message: message.to_owned(),
        status,
    }
}

pub(crate) fn forbidden() -> RpcError {
    rpc("FORBIDDEN", "Forbidden", 403)
}

pub(crate) fn not_found_bare() -> RpcError {
    rpc("NOT_FOUND", "NOT_FOUND", 404)
}

pub(crate) fn conflict(message: &str) -> RpcError {
    rpc("CONFLICT", message, 409)
}

pub(crate) fn busy() -> RpcError {
    conflict("Billing is busy; try again shortly")
}

pub(crate) fn internal_generic() -> RpcError {
    rpc("INTERNAL", "Internal server error", 500)
}

pub(crate) fn billing_disabled() -> RpcError {
    rpc("NOT_FOUND", "Billing is not enabled", 404)
}

/// An action failure before the wire mapping: storage,
/// provider, or an already-shaped refusal. Provider
/// variants survive so callers can answer the completed
/// checkout themselves (K4/P1).
#[derive(Debug)]
pub enum ActionError {
    Account(AccountError),
    Provider(BillingError),
    Rpc(RpcError),
}

impl From<AccountError> for ActionError {
    fn from(error: AccountError) -> Self {
        Self::Account(error)
    }
}

impl From<BillingError> for ActionError {
    fn from(error: BillingError) -> Self {
        Self::Provider(error)
    }
}

impl From<LedgerError> for ActionError {
    fn from(error: LedgerError) -> Self {
        Self::Account(AccountError::from(error))
    }
}

impl From<ServiceError> for ActionError {
    fn from(error: ServiceError) -> Self {
        match error {
            ServiceError::Account(error) => Self::Account(error),
            ServiceError::Provider(error) => Self::Provider(error),
            ServiceError::Ledger(error) => Self::from(error),
            other => Self::Rpc(map_service(other)),
        }
    }
}

impl From<RpcError> for ActionError {
    fn from(error: RpcError) -> Self {
        Self::Rpc(error)
    }
}

impl std::fmt::Display for ActionError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Account(error) => write!(f, "{error}"),
            Self::Provider(error) => write!(f, "{error}"),
            Self::Rpc(error) => write!(f, "{}", error.message),
        }
    }
}

impl ActionError {
    pub(crate) fn into_rpc(self) -> RpcError {
        match self {
            Self::Account(error) => map_account(error),
            Self::Provider(error) => map_provider(error),
            Self::Rpc(error) => error,
        }
    }

    pub(crate) fn is_checkout_completed(&self) -> bool {
        matches!(self, Self::Provider(BillingError::CheckoutCompleted))
    }
}

/// Map a storage refusal: busy and not-found keep
/// their codes; everything else is a generic 500 (the
/// storage text is logged, never sent).
pub(crate) fn map_account(error: AccountError) -> RpcError {
    match error {
        AccountError::Busy => busy(),
        AccountError::NotFound => not_found_bare(),
        other => {
            tracing::error!(%other, "billing storage failed");
            internal_generic()
        }
    }
}

/// Map a provider refusal (E2): an uncharged card is
/// the caller's to fix; any other provider text stays
/// server-side.
pub(crate) fn map_provider(error: BillingError) -> RpcError {
    match error {
        BillingError::PaymentNotCompleted => {
            rpc("PAYMENT_REQUIRED", "The card was not charged", 402)
        }
        other => {
            tracing::error!(%other, "billing provider failed");
            internal_generic()
        }
    }
}

pub(crate) fn map_service(error: ServiceError) -> RpcError {
    match error {
        ServiceError::Account(error) => map_account(error),
        ServiceError::Provider(error) => map_provider(error),
        ServiceError::Ledger(error) => {
            tracing::error!(%error, "billing ledger failed");
            internal_generic()
        }
        ServiceError::Partner(error) => {
            tracing::error!(%error, "partner program failed");
            internal_generic()
        }
        ServiceError::Db(error) => {
            tracing::error!(%error, "billing database failed");
            internal_generic()
        }
        ServiceError::Message(message) => {
            tracing::error!("billing failed: {message}");
            internal_generic()
        }
    }
}

/// M5: return addresses — success lands on the billing
/// return page, native clients keep their deep link.
fn return_url(service: &BillingPg, client: Option<BillingClient>) -> String {
    match client {
        Some(BillingClient::Mobile) => "rakazo://billing/return".to_owned(),
        Some(BillingClient::Exact) => "exact://billing/return".to_owned(),
        None => format!("{}/api/v1/billing/return", service.web_origin()),
    }
}

fn cancel_url(service: &BillingPg, client: Option<BillingClient>) -> String {
    match client {
        Some(BillingClient::Mobile) => "rakazo://billing/cancel".to_owned(),
        Some(BillingClient::Exact) => "exact://billing/cancel".to_owned(),
        None => format!("{}/app", service.web_origin()),
    }
}

impl BillingPg {
    /// M1: the actor's organization, owner only, not
    /// being deleted.
    pub(crate) async fn managed_organization(
        &self,
        actor: &Actor,
    ) -> Result<String, RpcError> {
        let found =
            organization_for_member(self.pool(), actor.space_id.as_str(), actor.user_id.as_str())
                .await
                .map_err(map_account)?;
        let (organization_id, is_owner) = found.ok_or_else(forbidden)?;
        if !is_owner {
            return Err(forbidden());
        }
        if organization_being_deleted(self.pool(), &organization_id)
            .await
            .map_err(map_account)?
        {
            return Err(conflict("Organization is being deleted"));
        }
        Ok(organization_id)
    }

    /// M2: the stored account, created with a fresh
    /// provider customer when missing.
    pub(crate) async fn billing_account_for(
        &self,
        actor: &Actor,
        organization_id: &str,
    ) -> Result<BillingAccount, RpcError> {
        if let Some(account) =
            billing_account_for_organization(self.pool(), organization_id)
                .await
                .map_err(map_account)?
        {
            return Ok(account);
        }
        let provider = self.provider().ok_or_else(billing_disabled)?;
        let customer_id = provider
            .create_customer(actor.email.clone(), organization_id.to_owned())
            .await
            .map_err(map_provider)?;
        create_billing_account(self.pool(), organization_id, &customer_id)
            .await
            .map_err(map_account)
    }

    /// M3: run `call`; when the provider says the
    /// customer is gone, store a fresh customer and
    /// run it once more.
    pub(crate) async fn with_live_customer<T, F, Fut>(
        &self,
        actor: &Actor,
        account: &BillingAccount,
        call: F,
    ) -> Result<T, ActionError>
    where
        F: Fn(String) -> Fut,
        Fut: std::future::Future<Output = Result<T, ActionError>>,
    {
        match call(account.customer_id.clone()).await {
            Err(ActionError::Provider(BillingError::CustomerNotFound)) => {
                let provider = self
                    .provider()
                    .ok_or_else(|| ActionError::Rpc(billing_disabled()))?;
                let customer_id = provider
                    .create_customer(actor.email.clone(), account.organization_id.clone())
                    .await?;
                let replaced = replace_billing_customer(
                    self.pool(),
                    &account.organization_id,
                    &account.customer_id,
                    &customer_id,
                )
                .await?;
                call(replaced.customer_id).await
            }
            other => other,
        }
    }

    /// M4: open a checkout under the organization's
    /// lease; a session made after the lease was lost
    /// is expired before the busy error.
    pub(crate) async fn open_checkout<F, Fut>(
        &self,
        actor: &Actor,
        account: &BillingAccount,
        call: F,
    ) -> Result<(String, String), ActionError>
    where
        F: Fn(String, UnderLease) -> Fut + Send + Sync,
        Fut: std::future::Future<Output = Result<(String, String), ActionError>> + Send,
    {
        let pool: PgPool = self.pool().clone();
        let provider = self.provider().cloned();
        let service = self.clone();
        let actor = actor.clone();
        let account = account.clone();
        let call_ref = &call;
        with_checkout_lease(
            &pool,
            &account.organization_id,
            CheckoutLeaseOptions::default(),
            |under_lease| {
                let service = service.clone();
                let actor = actor.clone();
                let account = account.clone();
                let under_lease = under_lease.clone();
                async move {
                    if organization_being_deleted(service.pool(), &account.organization_id)
                        .await?
                    {
                        return Err(ActionError::Rpc(conflict(
                            "Organization is being deleted",
                        )));
                    }
                    service
                        .with_live_customer(&actor, &account, |customer_id| {
                            call_ref(customer_id, under_lease.clone())
                        })
                        .await
                }
            },
            |session: (String, String)| async move {
                if let Some(provider) = &provider {
                    for _ in 0..EXPIRE_ATTEMPTS {
                        match provider.expire_checkout(session.0.clone()).await {
                            Ok(()) => break,
                            Err(error) => {
                                tracing::error!(%error, "expire late checkout failed");
                            }
                        }
                    }
                }
                Ok::<(), ActionError>(())
            },
        )
        .await
    }

    /// Whether the provider runs the write actions
    /// (K1/P1/N1/Y1/E1 capability checks).
    pub(crate) fn writes_supported(&self) -> bool {
        self.provider().is_some_and(|provider| {
            matches!(
                provider.describe().id.as_str(),
                "stripe" | "billing-emulator"
            )
        })
    }

    /// K1–K4: the own-key checkout (tier default
    /// standard, interval default month).
    pub(crate) async fn byok_checkout(
        &self,
        actor: &Actor,
        organization_id: &str,
        client: Option<BillingClient>,
        interval: ByokInterval,
        tier: ByokTier,
    ) -> Result<String, RpcError> {
        let amount_cents = byok_tier_price_cents(tier, interval);
        if !self.writes_supported() || amount_cents.is_none() {
            return Err(not_found_bare());
        }
        let amount_cents = amount_cents.expect("checked above");
        let provider = self.provider().cloned().expect("checked above");
        let account = self.billing_account_for(actor, organization_id).await?;
        let credits = credit_account(self.pool(), organization_id)
            .await
            .map_err(ActionError::from)
            .map_err(ActionError::into_rpc)?;
        let days = self
            .trial_days(organization_id)
            .await
            .map_err(map_service)?;
        let had_trial = organization_owner_had_trial(
            self.pool(),
            organization_id,
            TrialPlan::Byok,
        )
        .await
        .map_err(map_account)?;
        // Read before the lease; the reservation decides.
        let trial_available = byok_trial_available(
            account.subscribed_at,
            credits.byok_free_until,
            had_trial,
        );
        let success_url = return_url(self, client);
        let cancel_url = cancel_url(self, client);
        let service = self.clone();
        let pool = self.pool().clone();
        let outcome_owner = service.clone();
        let outcome = service
            .open_checkout(actor, &account, {
                let provider = provider.clone();
                let success_url = success_url.clone();
                let cancel_url = cancel_url.clone();
                let service = outcome_owner.clone();
                let pool = pool.clone();
                let organization_id = organization_id.to_owned();
                move |customer_id, under_lease| {
                    let provider = provider.clone();
                    let success_url = success_url.clone();
                    let cancel_url = cancel_url.clone();
                    let service = service.clone();
                    let pool = pool.clone();
                    let organization_id = organization_id.clone();
                    async move {
                        provider.expire_open_checkouts(customer_id.clone()).await?;
                        service.sync(&customer_id).await?;
                        let hold_org = organization_id.clone();
                        let hold = under_lease
                            .run(async move |conn| {
                                release_byok_trial_checkouts_tx(conn, &hold_org)
                                    .await?;
                                if trial_available {
                                    reserve_byok_trial_checkout_tx(conn, &hold_org)
                                        .await
                                } else {
                                    Ok(None)
                                }
                            })
                            .await?;
                        let session = provider
                            .create_byok_checkout(BillingByokCheckoutRequest {
                                customer_id,
                                amount_cents,
                                interval: Some(interval),
                                tier: Some(tier),
                                trial_days: hold.as_ref().map(|_| days),
                                success_url,
                                cancel_url,
                            })
                            .await;
                        let session = match session {
                            Ok(session) => session,
                            Err(error) => {
                                // No session came out of this attempt, so
                                // its hold goes back — except a completed
                                // checkout, whose hold the sync consumes.
                                if let Some(held) = hold
                                    && !matches!(error, BillingError::CheckoutCompleted)
                                {
                                    let _ = release_byok_trial_checkout(
                                        &pool,
                                        &organization_id,
                                        held,
                                    )
                                    .await;
                                }
                                return Err(ActionError::from(error));
                            }
                        };
                        // The session exists: a failure to extend the
                        // hold is returned and the hold stays.
                        if let Some(held) = hold {
                            extend_byok_trial_checkout(&pool, &organization_id, held)
                                .await?;
                        }
                        Ok(session)
                    }
                }
            })
            .await;
        match outcome {
            Ok((_id, url)) => Ok(url),
            Err(error) if error.is_checkout_completed() => {
                self.sync(&account.customer_id)
                    .await
                    .map_err(map_service)?;
                Err(conflict("Manage your existing subscription in Billing"))
            }
            Err(error) => Err(error.into_rpc()),
        }
    }

    /// K5 without model credits: the seat checkout.
    pub(crate) async fn seat_checkout(
        &self,
        actor: &Actor,
        organization_id: &str,
        client: Option<BillingClient>,
    ) -> Result<String, RpcError> {
        let mut account = billing_account_for_organization(self.pool(), organization_id)
            .await
            .map_err(map_account)?;
        if let Some(existing) = &account {
            self.sync(&existing.customer_id)
                .await
                .map_err(map_service)?;
            account = billing_account_for_organization(self.pool(), organization_id)
                .await
                .map_err(map_account)?;
        }
        let status = account.as_ref().and_then(|row| row.status.as_deref());
        if has_billing_access(status) {
            return Err(conflict("Already subscribed"));
        }
        if needs_billing_portal(status) {
            return Err(conflict("Resume the subscription in billing"));
        }
        let account = match account {
            Some(account) => account,
            None => self.billing_account_for(actor, organization_id).await?,
        };
        let seats = seat_count(self.pool(), organization_id)
            .await
            .map_err(map_account)?;
        let trial_days = if account.subscribed_at.is_some()
            || organization_owner_had_trial(
                self.pool(),
                organization_id,
                TrialPlan::Managed,
            )
            .await
            .map_err(map_account)?
        {
            None
        } else {
            Some(
                self.trial_days(organization_id)
                    .await
                    .map_err(map_service)?,
            )
        };
        let provider = self.provider().cloned().ok_or_else(billing_disabled)?;
        let success_url = return_url(self, client);
        let cancel_url = cancel_url(self, client);
        let outcome = self
            .open_checkout(actor, &account, move |customer_id, _under_lease| {
                let provider = provider.clone();
                let success_url = success_url.clone();
                let cancel_url = cancel_url.clone();
                async move {
                    provider
                        .create_checkout(BillingCheckoutRequest {
                            customer_id,
                            seats,
                            trial_days,
                            success_url,
                            cancel_url,
                        })
                        .await
                        .map_err(ActionError::from)
                }
            })
            .await;
        match outcome {
            Ok((_id, url)) => Ok(url),
            Err(error) if error.is_checkout_completed() => {
                self.sync(&account.customer_id)
                    .await
                    .map_err(map_service)?;
                Err(conflict("Already subscribed"))
            }
            Err(error) => Err(error.into_rpc()),
        }
    }
}

use axum::body::Bytes;
use axum::extract::{Extension, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use axum::{Json, Router};
use serde_json::{Value, json};

use rakazo_contracts::billing::CheckoutInput;

use crate::auth_guard::ActorContext;
use crate::rpc_orgs::{bad_request, envelope_input, require_actor};

/// The guarded checkout router (K5).
pub fn router(state: BillingPg) -> Router {
    Router::new()
        .route("/rpc/billing/checkout", post(checkout_h))
        .with_state(state)
}

fn respond(result: Result<Value, RpcError>) -> Response {
    match result {
        Ok(output) => Json(json!({ "json": output })).into_response(),
        Err(err) => {
            let status =
                StatusCode::from_u16(err.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
            (
                status,
                Json(json!({ "code": err.code, "message": err.message, "status": err.status })),
            )
                .into_response()
        }
    }
}

fn parse<T>(input: &Value, procedure: &str) -> Result<T, RpcError>
where
    T: serde::de::DeserializeOwned,
{
    serde_json::from_value(input.clone())
        .map_err(|err| bad_request(format!("{procedure} input is invalid: {err}")))
}

async fn checkout_h(
    State(state): State<BillingPg>,
    actor: Option<Extension<ActorContext>>,
    body: Bytes,
) -> Response {
    respond(
        async {
            if !state.enabled() {
                return Err(billing_disabled());
            }
            let actor = require_actor(&actor)?;
            let input = envelope_input(&body)?;
            let parsed: CheckoutInput = parse(&input, "billing.checkout")?;
            let organization_id = state.managed_organization(&actor).await?;
            let url = if state.model_credits() {
                state
                    .byok_checkout(
                        &actor,
                        &organization_id,
                        parsed.client,
                        parsed.interval.unwrap_or(ByokInterval::Month),
                        parsed.tier.unwrap_or(ByokTier::Standard),
                    )
                    .await?
            } else {
                state
                    .seat_checkout(&actor, &organization_id, parsed.client)
                    .await?
            };
            Ok(json!({ "url": url }))
        }
        .await,
    )
}
