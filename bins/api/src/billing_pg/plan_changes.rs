//! Own-key plan changes (BIL-11, Y1–Y6/E1):
//! `billing/switchToYearly`, `changeTier`,
//! `renewTrial`, `endTrial`, and `portal`. TS roots:
//! `apps/api/src/billing/byok-plan-changes.ts`,
//! `byok-terms.ts`, and `billing.ts`.

use axum::body::Bytes;
use axum::extract::{Extension, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use axum::{Json, Router};
use chrono::Utc;
use serde_json::{Value, json};

use rakazo_adapters::billing::{BillingByokPlan, BillingByokPlanChange};
use rakazo_contracts::billing::{
    ChangeTierInput, RenewTrialInput, SwitchToYearlyInput, byok_tier_price_cents,
    byok_tier_terms, BillingClientInput,
};
use rakazo_contracts::ids::Actor;
use rakazo_db::billing::{CheckoutLeaseOptions, billing_account_for_organization, with_checkout_lease};

use crate::auth_guard::ActorContext;
use crate::rpc::RpcError;
use crate::rpc_orgs::{bad_request, envelope_input, require_actor};

use super::checkout::{ActionError, billing_disabled, conflict, map_account, map_service, rpc};
use super::computer_usage::sandbox_allowance;
use super::terms::subscribed_byok_price;
use super::BillingPg;

/// The guarded plan-change router (Y1–Y6/E1).
pub fn router(state: BillingPg) -> Router {
    Router::new()
        .route("/rpc/billing/switchToYearly", post(switch_h))
        .route("/rpc/billing/changeTier", post(change_tier_h))
        .route("/rpc/billing/renewTrial", post(renew_h))
        .route("/rpc/billing/endTrial", post(end_trial_h))
        .route("/rpc/billing/portal", post(portal_h))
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

fn changed_organizations() -> RpcError {
    rpc(
        "FORBIDDEN",
        "This Space changed organizations. Open billing again.",
        403,
    )
}

#[derive(Clone, Copy)]
enum PlanTarget {
    Yearly,
    Tier(rakazo_contracts::billing::ByokTier),
    Renew(rakazo_contracts::billing::ByokTier, rakazo_contracts::billing::ByokInterval),
}

fn plan_target(
    target: PlanTarget,
    from: &BillingByokPlan,
) -> Option<BillingByokPlan> {
    match target {
        PlanTarget::Yearly => {
            let amount_cents =
                byok_tier_price_cents(from.tier, rakazo_contracts::billing::ByokInterval::Year)?;
            if from.interval == rakazo_contracts::billing::ByokInterval::Month
                && from.amount_cents * 12 > amount_cents
            {
                Some(BillingByokPlan {
                    tier: from.tier,
                    interval: rakazo_contracts::billing::ByokInterval::Year,
                    amount_cents,
                })
            } else {
                None
            }
        }
        PlanTarget::Tier(tier) => {
            let amount_cents = byok_tier_price_cents(tier, from.interval)?;
            if tier != from.tier {
                Some(BillingByokPlan {
                    tier,
                    interval: from.interval,
                    amount_cents,
                })
            } else {
                None
            }
        }
        PlanTarget::Renew(tier, interval) => {
            if tier == from.tier && interval == from.interval {
                Some(*from)
            } else {
                byok_tier_price_cents(tier, interval).map(|amount_cents| BillingByokPlan {
                    tier,
                    interval,
                    amount_cents,
                })
            }
        }
    }
}

impl BillingPg {
    /// Y1–Y6: change the own-key plan under the lease.
    /// Answers the organization id for the status read.
    async fn change_byok_plan(
        &self,
        actor: &Actor,
        target: PlanTarget,
        resume: bool,
        quote: Option<&rakazo_contracts::billing::ByokPlanQuote>,
    ) -> Result<String, RpcError> {
        if !self.writes_supported() {
            return Err(rpc(
                "NOT_FOUND",
                "Own-key plan changes are unavailable.",
                404,
            ));
        }
        let organization_id = self.managed_organization(actor).await?;
        let service = self.clone();
        let actor = actor.clone();
        let provider = self.provider().cloned().expect("checked above");
        let quote = quote.cloned();
        let result = with_checkout_lease(
            self.pool(),
            &organization_id,
            CheckoutLeaseOptions::default(),
            |_under_lease| {
                let service = service.clone();
                let actor = actor.clone();
                let provider = provider.clone();
                let quote = quote.clone();
                let organization_id = organization_id.clone();
                async move {
                    let fresh = service.managed_organization(&actor).await?;
                    if fresh != organization_id {
                        return Err(ActionError::Rpc(changed_organizations()));
                    }
                    let stored =
                        billing_account_for_organization(service.pool(), &organization_id)
                            .await
                            .map_err(map_account)?;
                    let Some(stored) = stored else {
                        return Err(ActionError::Rpc(rpc(
                            "NOT_FOUND",
                            "No billing account",
                            404,
                        )));
                    };
                    // Decide from the provider, in case a
                    // webhook has yet to reach the app.
                    service.sync(&stored.customer_id).await?;
                    let account =
                        billing_account_for_organization(service.pool(), &organization_id)
                            .await
                            .map_err(map_account)?;
                    let plan_conflict = |with_quote: bool| {
                        ActionError::Rpc(conflict(if with_quote {
                            "Your plan changed. Review it and try again."
                        } else {
                            "No own-key plan to change"
                        }))
                    };
                    let Some(account) = account else {
                        return Err(plan_conflict(quote.is_some()));
                    };
                    let subscribed = subscribed_byok_price(Some(&account));
                    let status = account.status.as_deref();
                    let status_ok = if resume {
                        status == Some("trialing")
                    } else {
                        matches!(status, Some("active" | "trialing"))
                    };
                    if account.subscription_id.is_none()
                        || subscribed.is_none()
                        || account
                            .credit_amount_cents
                            .is_some_and(|cents| cents != 0)
                        || account.cancel_at_period_end != resume
                        || !status_ok
                    {
                        return Err(plan_conflict(quote.is_some()));
                    }
                    let subscribed = subscribed.expect("checked above");
                    let from = BillingByokPlan {
                        tier: subscribed.tier,
                        interval: subscribed.interval,
                        amount_cents: subscribed.cents,
                    };
                    let Some(to) = plan_target(target, &from) else {
                        return Err(plan_conflict(quote.is_some()));
                    };
                    let quote_state = quote.as_ref().map(|quote| match quote.state {
                        rakazo_contracts::billing::ByokPlanQuoteState::Active => "active",
                        rakazo_contracts::billing::ByokPlanQuoteState::Trialing => "trialing",
                    });
                    if let Some(quote) = &quote
                        && (quote.tier != from.tier
                            || quote.interval != from.interval
                            || quote_state != status
                            || quote.amount_cents != from.amount_cents
                            || quote.next_amount_cents != to.amount_cents)
                    {
                        return Err(plan_conflict(true));
                    }
                    // This period's computer use must
                    // already fit the smaller plan.
                    let to_allowance = byok_tier_terms(to.tier).computer_allowance_cents;
                    let from_allowance = byok_tier_terms(from.tier).computer_allowance_cents;
                    if to_allowance < from_allowance
                        && let Some(sandbox) = service.sandbox()
                    {
                        let allowance =
                            sandbox_allowance(service.pool(), sandbox.as_ref(), &organization_id, Utc::now())
                                .await
                                .map_err(ActionError::from)?;
                        if let Some(allowance) = allowance
                            && allowance.used_micros > (to_allowance as f64 * 1_000_000.0) / 100.0
                        {
                            return Err(ActionError::Rpc(conflict(
                                "This month's computer use is more than the smaller plan includes",
                            )));
                        }
                    }
                    let subscription_id = account
                        .subscription_id
                        .clone()
                        .expect("checked above");
                    let changed = provider
                        .change_byok_plan(
                            account.customer_id.clone(),
                            subscription_id,
                            BillingByokPlanChange {
                                from,
                                to,
                                resume,
                            },
                        )
                        .await
                        .map_err(ActionError::from)?;
                    service.sync(&account.customer_id).await?;
                    if !changed {
                        return Err(plan_conflict(quote.is_some()));
                    }
                    Ok(())
                }
            },
            |()| async move { Ok::<(), ActionError>(()) },
        )
        .await;
        result.map_err(ActionError::into_rpc)?;
        Ok(organization_id)
    }

    /// Y6: the status after a plan change.
    async fn status_after_change(
        &self,
        actor: &Actor,
        organization_id: &str,
    ) -> Result<Value, RpcError> {
        self.status_value(actor, organization_id, true)
            .await
            .map_err(map_service)
    }
}

async fn switch_h(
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
            let parsed: SwitchToYearlyInput = parse(&input, "billing.switchToYearly")?;
            let organization_id = state
                .change_byok_plan(&actor, PlanTarget::Yearly, false, parsed.quote.as_ref())
                .await?;
            state.status_after_change(&actor, &organization_id).await
        }
        .await,
    )
}

async fn change_tier_h(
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
            let parsed: ChangeTierInput = parse(&input, "billing.changeTier")?;
            let organization_id = state
                .change_byok_plan(
                    &actor,
                    PlanTarget::Tier(parsed.tier),
                    false,
                    parsed.quote.as_ref(),
                )
                .await?;
            state.status_after_change(&actor, &organization_id).await
        }
        .await,
    )
}

async fn renew_h(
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
            let parsed: RenewTrialInput = parse(&input, "billing.renewTrial")?;
            let organization_id = state
                .change_byok_plan(
                    &actor,
                    PlanTarget::Renew(parsed.tier, parsed.interval),
                    true,
                    parsed.quote.as_ref(),
                )
                .await?;
            state.status_after_change(&actor, &organization_id).await
        }
        .await,
    )
}

async fn end_trial_h(
    State(state): State<BillingPg>,
    actor: Option<Extension<ActorContext>>,
    _body: Bytes,
) -> Response {
    respond(
        async {
            if !state.enabled() {
                return Err(billing_disabled());
            }
            if !state.writes_supported() {
                return Err(super::checkout::not_found_bare());
            }
            let actor = require_actor(&actor)?;
            let organization_id = state.managed_organization(&actor).await?;
            let account = billing_account_for_organization(state.pool(), &organization_id)
                .await
                .map_err(map_account)?;
            let Some(account) = account else {
                return Err(rpc("NOT_FOUND", "No billing account", 404));
            };
            let provider = state.provider().cloned().expect("checked above");
            provider
                .end_trial(account.customer_id.clone())
                .await
                .map_err(super::checkout::map_provider)?;
            state.sync(&account.customer_id).await.map_err(map_service)?;
            state
                .status_value(&actor, &organization_id, true)
                .await
                .map_err(map_service)
        }
        .await,
    )
}

async fn portal_h(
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
            let parsed: BillingClientInput = parse(&input, "billing.portal")?;
            let organization_id = state.managed_organization(&actor).await?;
            let account = billing_account_for_organization(state.pool(), &organization_id)
                .await
                .map_err(map_account)?;
            let Some(account) = account else {
                return Err(rpc("NOT_FOUND", "No billing account", 404));
            };
            let return_url = match parsed.client {
                Some(rakazo_contracts::billing::BillingClient::Mobile) => {
                    "rakazo://billing/return".to_owned()
                }
                Some(rakazo_contracts::billing::BillingClient::Exact) => {
                    "exact://billing/return".to_owned()
                }
                None => format!("{}/app", state.web_origin()),
            };
            let provider = state.provider().cloned().ok_or_else(billing_disabled)?;
            let url = state
                .with_live_customer(&actor, &account, |customer_id| {
                    let provider = provider.clone();
                    let return_url = return_url.clone();
                    async move {
                        provider
                            .create_portal(customer_id, return_url)
                            .await
                            .map_err(ActionError::from)
                    }
                })
                .await
                .map_err(ActionError::into_rpc)?;
            Ok(json!({ "url": url }))
        }
        .await,
    )
}
