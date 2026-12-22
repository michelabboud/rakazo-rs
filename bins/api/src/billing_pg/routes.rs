//! The billing routes (BIL-9, W1–W5 + F3): the signed
//! provider webhook, the browser return page, and the
//! `billing/claimReferral` procedure. TS source:
//! `apps/api/src/billing/billing-webhook.ts` (routes)
//! and `billing.ts` (`claimReferral`). The webhook and
//! return routes sit outside the session guard; the
//! procedure mounts inside it, before the in-memory
//! billing router.

use std::sync::Arc;

use axum::body::Bytes;
use axum::extract::{Extension, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::Deserialize;
use serde_json::{Value, json};

use rakazo_adapters::billing::WebhookOutcome;
use rakazo_contracts::billing::{EXACT_BILLING_CALLBACK_URL, MOBILE_BILLING_CALLBACK_URL};
use rakazo_db::billing::organization_for_member;

use crate::auth_guard::{ActorContext, RequestAuthShape};
use crate::rpc::RpcError;
use crate::rpc_orgs::{bad_request, envelope_input, require_actor};

use super::BillingPg;

/// W1: the webhook body bound (512 KiB); larger answers
/// 413 before any signature work.
const WEBHOOK_MAX_BODY_BYTES: usize = 512 * 1024;

fn forbidden() -> RpcError {
    RpcError {
        code: "FORBIDDEN",
        message: "Forbidden".to_string(),
        status: 403,
    }
}

fn billing_disabled() -> RpcError {
    RpcError {
        code: "NOT_FOUND",
        message: "Billing is not enabled".to_string(),
        status: 404,
    }
}

/// The guarded router: `billing/claimReferral` (F3).
/// Mounted before the in-memory billing router so the
/// Postgres procedure wins in PG mode; with billing off
/// it answers `NOT_FOUND` (U3).
pub fn router(state: BillingPg) -> Router {
    Router::new()
        .route("/rpc/billing/claimReferral", post(claim_referral_h))
        .with_state(state.clone())
        .merge(super::grants::router(state.clone()))
        .merge(super::status::router(state.clone()))
        .merge(super::computer_usage::router(state.clone()))
        .merge(super::computer_sizes::router(state.clone()))
        .merge(super::checkout::router(state.clone()))
        .merge(super::funding::router(state.clone()))
        .merge(super::monthly_credits::router(state.clone()))
        .merge(super::plan_limits::router(state.clone()))
        .merge(super::plan_changes::router(state))
}

/// Merge the guarded router (claim) when billing is
/// built at all; with no service the merge is empty.
pub fn merge_guarded(base: Router, service: &Option<BillingPg>) -> Router {
    match service {
        Some(service) => base.merge(router(service.clone())),
        None => base,
    }
}

/// Merge the public routes (W1–W5) only when a provider
/// runs (U3).
pub fn merge_public(router: Router, service: &Option<BillingPg>) -> Router {
    match service {
        Some(service) if service.enabled() => router.merge(public_routes(service.clone())),
        _ => router,
    }
}

/// The public routes (W1–W5), mounted only when a
/// provider runs (U3) and outside the session guard.
pub fn public_routes(state: BillingPg) -> Router {
    Router::new()
        .route("/api/v1/billing/webhook", post(webhook_h))
        .route("/api/v1/billing/return", get(return_h))
        .with_state(state)
}

#[derive(Deserialize)]
struct CodeInput {
    code: String,
}

/// F3: `billing/claimReferral {code}` — always
/// `{ok:true}`; only an owner's claim counts. No answer
/// tells a caller whether a code exists.
async fn claim_referral_h(
    State(state): State<BillingPg>,
    actor: Option<Extension<ActorContext>>,
    body: Bytes,
) -> Response {
    let result = async {
        if !state.enabled() {
            return Err(billing_disabled());
        }
        let actor = require_actor(&actor)?;
        let input = envelope_input(&body)?;
        let parsed: CodeInput = serde_json::from_value(input).map_err(|_| {
            bad_request("billing.claimReferral input is invalid: code must be 1 to 64 characters")
        })?;
        if parsed.code.is_empty() || parsed.code.chars().count() > 64 {
            return Err(bad_request(
                "billing.claimReferral input is invalid: code must be 1 to 64 characters",
            ));
        }
        let (organization_id, is_owner) = organization_for_member(
            state.pool(),
            actor.space_id.as_str(),
            actor.user_id.as_str(),
        )
        .await
        .map_err(|error| RpcError {
            code: "INTERNAL",
            message: error.to_string(),
            status: 500,
        })?
        .ok_or_else(forbidden)?;
        if is_owner {
            state
                .referrals()
                .claim(&organization_id, &parsed.code, actor.user_id.as_str())
                .await
                .map_err(|error| RpcError {
                    code: "INTERNAL",
                    message: error.to_string(),
                    status: 500,
                })?;
        }
        Ok::<Value, RpcError>(json!({ "ok": true }))
    }
    .await;
    match result {
        Ok(output) => Json(json!({ "json": output })).into_response(),
        Err(err) => {
            let status =
                StatusCode::from_u16(err.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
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
    }
}

/// W1–W4: the provider webhook. The payload only names
/// the customer; sync re-reads every fact.
async fn webhook_h(State(state): State<BillingPg>, headers: HeaderMap, body: Bytes) -> Response {
    if body.len() > WEBHOOK_MAX_BODY_BYTES {
        return (StatusCode::PAYLOAD_TOO_LARGE, Json(json!({ "error": "Payload too large" })))
            .into_response();
    }
    let Some(provider) = state.provider().cloned() else {
        // Not mounted when billing is off (U3); answer
        // like an event nobody needs if reached anyway.
        return Json(json!({ "ok": true })).into_response();
    };
    let signature = headers
        .get("stripe-signature")
        .and_then(|value| value.to_str().ok());
    match provider.parse_webhook(&body, signature) {
        WebhookOutcome::NotAuthentic => {
            (StatusCode::BAD_REQUEST, Json(json!({ "error": "Invalid signature" }))).into_response()
        }
        WebhookOutcome::Ignored => Json(json!({ "ok": true })).into_response(),
        WebhookOutcome::Customer(customer_id) => {
            webhook_for_customer(&state, &provider, customer_id).await
        }
        WebhookOutcome::Payment(payment_id) => {
            let customer = match provider.customer_for_payment(payment_id).await {
                Ok(customer) => customer,
                Err(error) => {
                    tracing::error!(%error, "billing webhook sync failed");
                    return (
                        StatusCode::INTERNAL_SERVER_ERROR,
                        Json(json!({ "error": "Sync failed" })),
                    )
                        .into_response();
                }
            };
            match customer {
                Some(customer_id) => {
                    webhook_for_customer(&state, &provider, customer_id).await
                }
                None => Json(json!({ "ok": true })).into_response(),
            }
        }
    }
}

async fn webhook_for_customer(
    state: &BillingPg,
    _provider: &Arc<dyn rakazo_adapters::billing::BillingProvider>,
    customer_id: String,
) -> Response {
    // A non-2xx makes the provider retry the delivery.
    if let Err(error) = state.sync(&customer_id).await {
        tracing::error!(billing_customer_id = %customer_id, %error, "billing webhook sync failed");
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": "Sync failed" })),
        )
            .into_response();
    }
    if let Err(error) = state.report_partner_sales(&customer_id).await {
        tracing::error!(
            billing_customer_id = %customer_id,
            %error,
            "partner program reconciliation failed"
        );
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": "Partner program sync failed" })),
        )
            .into_response();
    }
    Json(json!({ "ok": true })).into_response()
}

#[derive(Deserialize)]
struct ReturnQuery {
    client: Option<String>,
}

/// W5: the browser return page; every answer is a 303.
/// The in-app browser has no session; the app refreshes
/// billing once it is back.
async fn return_h(
    State(state): State<BillingPg>,
    Query(query): Query<ReturnQuery>,
    headers: HeaderMap,
) -> Response {
    if query.client.as_deref() == Some("mobile") {
        return redirect303(MOBILE_BILLING_CALLBACK_URL);
    }
    if query.client.as_deref() == Some("exact") {
        return redirect303(EXACT_BILLING_CALLBACK_URL);
    }
    let web_origin = state.web_origin().to_owned();
    let actor = match &state.actor_resolver {
        Some(resolver) => {
            let shape = RequestAuthShape::from_headers(&headers);
            match resolver.resolve(shape).await {
                Ok(Some(ctx)) => Some(ctx.actor),
                Ok(None) => None,
                Err(error) => {
                    tracing::warn!(%error, "billing return authenticate failed");
                    None
                }
            }
        }
        None => None,
    };
    let Some(actor) = actor else {
        return redirect303(&web_origin);
    };
    if let Err(error) = state.sync_for_actor(&actor).await {
        // The webhook still delivers the change; the
        // app shows the paywall until it lands.
        tracing::error!(%error, "billing return sync failed");
    }
    redirect303(&format!("{web_origin}/app"))
}

/// Every W5 answer is a 303.
fn redirect303(url: &str) -> Response {
    (
        StatusCode::SEE_OTHER,
        [(axum::http::header::LOCATION, url.to_owned())],
    )
        .into_response()
}
