//! Monthly credit amount changes (BIL-11, N1/N2):
//! `billing/setMonthlyCredits`. TS root:
//! `apps/api/src/billing/monthly-credits.ts`.

use axum::body::Bytes;
use axum::extract::{Extension, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use axum::{Json, Router};
use serde_json::{Value, json};

use rakazo_adapters::billing::BillingError;
use rakazo_contracts::billing::{MODEL_CREDIT_AMOUNTS, SetMonthlyCreditsInput};
use rakazo_db::billing::{CheckoutLeaseOptions, billing_account_for_organization, with_checkout_lease};

use crate::auth_guard::ActorContext;
use crate::rpc::RpcError;
use crate::rpc_orgs::{bad_request, envelope_input, require_actor};

use super::checkout::{ActionError, billing_disabled, conflict, map_account, not_found_bare, rpc};
use super::BillingPg;

/// The guarded monthly-credits router (N1/N2).
pub fn router(state: BillingPg) -> Router {
    Router::new()
        .route("/rpc/billing/setMonthlyCredits", post(set_h))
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

/// `ModelCreditRequestAmountSchema`: offered amounts
/// plus retired $30.
fn is_request_amount(amount: i64) -> bool {
    MODEL_CREDIT_AMOUNTS.contains(&amount) || amount == 3000
}

async fn set_h(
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
            let parsed: SetMonthlyCreditsInput =
                serde_json::from_value(input).map_err(|err| {
                    bad_request(format!("billing.setMonthlyCredits input is invalid: {err}"))
                })?;
            if !is_request_amount(parsed.amount_cents) {
                return Err(bad_request(
                    "billing.setMonthlyCredits input is invalid: amountCents is not a sold amount",
                ));
            }
            state
                .set_monthly_credits(&actor, parsed.amount_cents, parsed.expected_amount_cents)
                .await?;
            Ok(json!({ "ok": true }))
        }
        .await,
    )
}

impl BillingPg {
    /// N1/N2: change the monthly credit amount.
    pub(crate) async fn set_monthly_credits(
        &self,
        actor: &rakazo_contracts::ids::Actor,
        amount_cents: i64,
        expected_amount_cents: Option<i64>,
    ) -> Result<(), RpcError> {
        if !self.model_credits() {
            return Err(not_found_bare());
        }
        if !self.writes_supported() {
            return Err(rpc(
                "NOT_FOUND",
                "Monthly credits are unavailable.",
                404,
            ));
        }
        let organization_id = self.managed_organization(actor).await?;
        let service = self.clone();
        let actor = actor.clone();
        let provider = self.provider().cloned().expect("checked above");
        let result = with_checkout_lease(
            self.pool(),
            &organization_id,
            CheckoutLeaseOptions::default(),
            |_under_lease| {
                let service = service.clone();
                let actor = actor.clone();
                let provider = provider.clone();
                let organization_id = organization_id.clone();
                async move {
                    // The right is checked again under the lease.
                    let fresh = service.managed_organization(&actor).await?;
                    if fresh != organization_id {
                        return Err(ActionError::Rpc(forbidden_changed()));
                    }
                    let account =
                        billing_account_for_organization(service.pool(), &organization_id)
                            .await
                            .map_err(map_account)?;
                    let Some(account) = account else {
                        return Err(ActionError::Rpc(rpc(
                            "NOT_FOUND",
                            "No billing account.",
                            404,
                        )));
                    };
                    if let Some(expected) = expected_amount_cents {
                        service.sync(&account.customer_id).await?;
                        let latest =
                            billing_account_for_organization(service.pool(), &organization_id)
                                .await
                                .map_err(map_account)?;
                        if latest.and_then(|row| row.credit_amount_cents.map(i64::from))
                            != Some(expected)
                        {
                            return Err(ActionError::Rpc(conflict(
                                "Your monthly credits changed. Check the current amount and try again.",
                            )));
                        }
                    }
                    match provider
                        .set_monthly_credits(account.customer_id.clone(), amount_cents)
                        .await
                    {
                        Ok(()) => {}
                        Err(BillingError::NoMonthlyCredits) => {
                            service.sync(&account.customer_id).await?;
                            return Err(ActionError::Rpc(conflict(
                                "No monthly credit subscription",
                            )));
                        }
                        Err(error) => return Err(ActionError::from(error)),
                    }
                    service.sync(&account.customer_id).await?;
                    Ok(())
                }
            },
            |()| async move { Ok::<(), ActionError>(()) },
        )
        .await;
        result.map_err(ActionError::into_rpc)
    }
}

fn forbidden_changed() -> RpcError {
    rpc(
        "FORBIDDEN",
        "This Space changed organizations. Open billing again.",
        403,
    )
}
