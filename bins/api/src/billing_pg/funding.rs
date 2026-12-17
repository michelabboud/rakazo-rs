//! Credit purchases and funding choice (BIL-11,
//! P1/F1/F2): `billing/purchaseCredits` and
//! `billing/selectFunding`. TS root:
//! `apps/api/src/billing/billing.ts`.

use axum::body::Bytes;
use axum::extract::{Extension, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use axum::{Json, Router};
use chrono::Utc;
use serde_json::{Value, json};

use rakazo_adapters::billing::BillingCreditCheckoutRequest;
use rakazo_contracts::billing::{
    BillingClient, BillingFunding, ByokInterval, ByokTier, MODEL_CREDIT_AMOUNTS,
    PurchaseCreditsInput, SelectFundingInput,
};
use rakazo_contracts::ids::Actor;
use rakazo_db::billing::{
    billing_account_for_organization, credit_account, expire_credits, has_model_access,
    set_model_credit_mode, set_pending_credit_checkout,
};

use crate::auth_guard::ActorContext;
use crate::rpc::RpcError;
use crate::rpc_orgs::{bad_request, envelope_input, require_actor};

use super::checkout::{
    ActionError, billing_disabled, conflict, map_account, not_found_bare, rpc,
};
use super::BillingPg;

/// The guarded funding router (P1/F1/F2).
pub fn router(state: BillingPg) -> Router {
    Router::new()
        .route("/rpc/billing/purchaseCredits", post(purchase_h))
        .route("/rpc/billing/selectFunding", post(select_h))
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

/// `ModelCreditRequestAmountSchema`: the offered
/// amounts plus retired $30 (case 16).
fn is_request_amount(amount: i64) -> bool {
    MODEL_CREDIT_AMOUNTS.contains(&amount) || amount == 3000
}

async fn purchase_h(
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
            let parsed: PurchaseCreditsInput = parse(&input, "billing.purchaseCredits")?;
            if !is_request_amount(parsed.amount_cents) {
                return Err(bad_request(
                    "billing.purchaseCredits input is invalid: amountCents is not a sold amount",
                ));
            }
            let url = state.purchase_credits(&actor, &parsed).await?;
            Ok(json!({ "url": url }))
        }
        .await,
    )
}

async fn select_h(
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
            let parsed: SelectFundingInput = parse(&input, "billing.selectFunding")?;
            state.select_funding(&actor, &parsed).await
        }
        .await,
    )
}

impl BillingPg {
    /// P1: a one-time or monthly credit purchase.
    pub(crate) async fn purchase_credits(
        &self,
        actor: &Actor,
        input: &PurchaseCreditsInput,
    ) -> Result<String, RpcError> {
        if !self.model_credits() || !self.writes_supported() {
            return Err(not_found_bare());
        }
        // Before anything else is read or written.
        if !self.managed_models_available() {
            return Err(rpc("PRECONDITION_FAILED", "PRECONDITION_FAILED", 428));
        }
        let organization_id = self.managed_organization(actor).await?;
        let account = self.billing_account_for(actor, &organization_id).await?;
        credit_account(self.pool(), &organization_id)
            .await
            .map_err(ActionError::from)
            .map_err(ActionError::into_rpc)?;
        let provider = self.provider().cloned().ok_or_else(billing_disabled)?;
        let success_url = match input.client {
            Some(BillingClient::Mobile) => "rakazo://billing/return".to_owned(),
            Some(BillingClient::Exact) => "exact://billing/return".to_owned(),
            None => format!("{}/api/v1/billing/return", self.web_origin()),
        };
        let cancel_url = match input.client {
            Some(BillingClient::Mobile) => "rakazo://billing/cancel".to_owned(),
            Some(BillingClient::Exact) => "exact://billing/cancel".to_owned(),
            None => format!("{}/app?billing=canceled", self.web_origin()),
        };
        let amount_cents = input.amount_cents;
        let monthly = input.monthly;
        let outcome = self
            .open_checkout(actor, &account, move |customer_id, _under_lease| {
                let provider = provider.clone();
                let success_url = success_url.clone();
                let cancel_url = cancel_url.clone();
                async move {
                    provider
                        .create_credit_checkout(BillingCreditCheckoutRequest {
                            customer_id,
                            amount_cents,
                            monthly,
                            success_url,
                            cancel_url,
                        })
                        .await
                        .map_err(ActionError::from)
                }
            })
            .await;
        match outcome {
            Ok((_id, url)) => {
                set_pending_credit_checkout(self.pool(), &organization_id, true)
                    .await
                    .map_err(ActionError::from)
                    .map_err(ActionError::into_rpc)?;
                Ok(url)
            }
            // P1 differs from K4: no sync first.
            Err(error) if error.is_checkout_completed() => {
                Err(conflict("Manage your existing subscription in Billing"))
            }
            Err(error) => Err(error.into_rpc()),
        }
    }

    /// F1/F2: choose credits or own-key funding.
    pub(crate) async fn select_funding(
        &self,
        actor: &Actor,
        input: &SelectFundingInput,
    ) -> Result<Value, RpcError> {
        let organization_id = self.managed_organization(actor).await?;
        // Choosing credits must see the balance left
        // after any lapsed monthly credits expire.
        if input.funding == BillingFunding::Credits {
            expire_credits(self.pool(), &organization_id, Utc::now())
                .await
                .map_err(ActionError::from)
                .map_err(ActionError::into_rpc)?;
        }
        let account = credit_account(self.pool(), &organization_id)
            .await
            .map_err(ActionError::from)
            .map_err(ActionError::into_rpc)?;
        let subscription = billing_account_for_organization(self.pool(), &organization_id)
            .await
            .map_err(map_account)?;
        let monthly_credits = subscription
            .as_ref()
            .and_then(|row| row.credit_amount_cents)
            .filter(|cents| *cents != 0);
        if input.funding == BillingFunding::Byok
            && monthly_credits.is_some()
            && subscription.as_ref().is_some_and(|row| !row.cancel_at_period_end)
            && !matches!(
                subscription.as_ref().and_then(|row| row.status.as_deref()),
                Some("canceled" | "incomplete_expired")
            )
        {
            return Err(conflict(
                "Cancel monthly credits in Billing before switching to your API key.",
            ));
        }
        // An unpaid own-key choice keeps the current
        // funding until checkout completes.
        if input.funding == BillingFunding::Byok
            && !has_model_access(
                Some("byok"),
                account.balance_micros,
                account.byok_free_until,
                subscription.as_ref().and_then(|row| row.status.as_deref()),
                Utc::now(),
            )
        {
            let url = self
                .byok_checkout(
                    actor,
                    &organization_id,
                    input.client,
                    input.interval.unwrap_or(ByokInterval::Month),
                    input.tier.unwrap_or(ByokTier::Standard),
                )
                .await?;
            return Ok(json!({ "ok": true, "url": url }));
        }
        let mode = match input.funding {
            BillingFunding::Byok => Some("byok"),
            BillingFunding::Credits => {
                if account.balance_micros > 0 {
                    Some("credits")
                } else {
                    None
                }
            }
        };
        set_model_credit_mode(self.pool(), &organization_id, mode, false)
            .await
            .map_err(ActionError::from)
            .map_err(ActionError::into_rpc)?;
        Ok(json!({ "ok": true }))
    }
}
