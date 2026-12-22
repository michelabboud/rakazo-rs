//! Access grants and code redemption routes (BIL-12,
//! A1–A3/R1): `accessGrants.*` admin procedures and
//! `billing/redeemCreditCode`, mounted inside the
//! session guard before the in-memory billing router.
//! TS source: `apps/api/src/routes/account.ts`
//! (`accessGrants`, `redeemCreditCode`).

use axum::body::Bytes;
use axum::extract::{Extension, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use axum::{Json, Router};
use chrono::{DateTime, SecondsFormat, Utc};
use serde::Deserialize;
use serde_json::{Value, json};
use sqlx::Row;

use rakazo_contracts::ids::Actor;
use rakazo_db::billing::{
    AccessGrant, create_access_grant, credit_code_claims, list_access_grants, revoke_access_grant,
};

use crate::auth_guard::ActorContext;
use crate::rpc::RpcError;
use crate::rpc_orgs::{bad_request, envelope_input, require_actor};

use super::{BillingPg, ServiceError};

/// The guarded grant router (redeem + accessGrants.*).
pub fn router(state: BillingPg) -> Router {
    Router::new()
        .route("/rpc/billing/redeemCreditCode", post(redeem_h))
        .route("/rpc/accessGrants/list", post(list_h))
        .route("/rpc/accessGrants/codes", post(codes_h))
        .route("/rpc/accessGrants/create", post(create_h))
        .route("/rpc/accessGrants/revoke", post(revoke_h))
        .with_state(state)
}

fn internal(error: impl std::fmt::Display) -> RpcError {
    RpcError {
        code: "INTERNAL",
        message: error.to_string(),
        status: 500,
    }
}

fn forbidden(message: &str) -> RpcError {
    RpcError {
        code: "FORBIDDEN",
        message: message.to_owned(),
        status: 403,
    }
}

fn not_found(message: &str) -> RpcError {
    RpcError {
        code: "NOT_FOUND",
        message: message.to_owned(),
        status: 404,
    }
}

fn respond(result: Result<Value, RpcError>) -> Response {
    match result {
        Ok(output) => Json(json!({ "json": output })).into_response(),
        Err(err) => {
            let status =
                StatusCode::from_u16(err.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
            (status, Json(json!({ "code": err.code, "message": err.message, "status": err.status })))
                .into_response()
        }
    }
}

/// A1: billing on, verified admin email, model credits on.
async fn require_grant_admin(state: &BillingPg, actor: &Actor) -> Result<(), RpcError> {
    if !state.enabled() {
        return Err(not_found("Billing is not enabled"));
    }
    let row = sqlx::query(
        r#"SELECT email, "emailVerified" FROM "user" WHERE id = $1"#,
    )
    .bind(actor.user_id.as_str())
    .fetch_optional(state.pool())
    .await
    .map_err(|e| internal(ServiceError::from(e)))?;
    let (email, verified) = match row {
        Some(row) => {
            let email: String = row.try_get("email").map_err(internal)?;
            let verified: Option<bool> =
                row.try_get("emailVerified").map_err(internal)?;
            (email.to_lowercase(), verified == Some(true))
        }
        None => (String::new(), false),
    };
    if !verified || !state.admin_emails().contains(&email) {
        return Err(forbidden("Admins only"));
    }
    if !state.model_credits() {
        return Err(not_found("Model credits are not enabled"));
    }
    Ok(())
}

fn iso(value: DateTime<Utc>) -> String {
    value.to_rfc3339_opts(SecondsFormat::Millis, true)
}

fn tier_text(text: &str) -> Option<&'static str> {
    match text {
        "standard" => Some("standard"),
        "pro" => Some("pro"),
        "max" => Some("max"),
        "ultra" => Some("ultra"),
        _ => None,
    }
}

fn grant_view(grant: &AccessGrant) -> Value {
    let mut view = json!({
        "id": grant.id,
        "email": grant.email,
        "creditCents": grant.credit_cents,
        "freeMonths": grant.free_months,
        "createdBy": grant.created_by_email,
        "status": if grant.revoked_at.is_some() {
            "revoked"
        } else if grant.applied_at.is_some() {
            "applied"
        } else {
            "pending"
        },
        "createdAt": iso(grant.created_at),
        "appliedAt": grant.applied_at.map(iso),
    });
    if let Some(tier) = grant.byok_tier.as_deref().and_then(tier_text) {
        view["byokTier"] = json!(tier);
    }
    view
}

/// `valid_email` in rpc_billing2 is private; the same
/// one-`@`, dotted-domain rule lives here for the
/// PG procedure.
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

#[derive(Deserialize, Default)]
struct GrantInput {
    email: Option<String>,
    #[serde(rename = "creditCents", default)]
    credit_cents: Option<i64>,
    #[serde(rename = "freeMonths", default)]
    free_months: Option<i64>,
}

#[derive(Deserialize)]
struct CodeInput {
    code: String,
}

#[derive(Deserialize)]
struct RevokeInput {
    id: String,
}

async fn list_h(
    State(state): State<BillingPg>,
    actor: Option<Extension<ActorContext>>,
    _body: Bytes,
) -> Response {
    respond(
        async {
            let actor = require_actor(&actor)?;
            require_grant_admin(&state, &actor).await?;
            let grants = list_access_grants(state.pool())
                .await
                .map_err(|e| internal(ServiceError::from(e)))?;
            Ok(Value::Array(grants.iter().map(grant_view).collect()))
        }
        .await,
    )
}

async fn codes_h(
    State(state): State<BillingPg>,
    actor: Option<Extension<ActorContext>>,
    _body: Bytes,
) -> Response {
    respond(
        async {
            let actor = require_actor(&actor)?;
            require_grant_admin(&state, &actor).await?;
            let mut out = Vec::new();
            for def in state.credit_codes() {
                let claims = credit_code_claims(state.pool(), &def.code)
                    .await
                    .map_err(|e| internal(ServiceError::from(e)))?;
                out.push(json!({
                    "code": def.code,
                    "url": format!("{}/redeem/{}", state.web_origin(), def.code),
                    "creditCents": def.credit_cents,
                    "claims": claims,
                    "maxClaims": def.max_claims,
                }));
            }
            Ok(Value::Array(out))
        }
        .await,
    )
}

async fn create_h(
    State(state): State<BillingPg>,
    actor: Option<Extension<ActorContext>>,
    body: Bytes,
) -> Response {
    respond(
        async {
            let actor = require_actor(&actor)?;
            let input = envelope_input(&body)?;
            let parsed: GrantInput = serde_json::from_value(input)
                .map_err(|_| bad_request("accessGrants.create input is invalid"))?;
            require_grant_admin(&state, &actor).await?;
            let email = parsed
                .email
                .as_deref()
                .unwrap_or_default()
                .trim()
                .to_lowercase();
            if !valid_email(&email) {
                return Err(bad_request(
                    "accessGrants.create input is invalid: email is not valid",
                ));
            }
            let credit_cents = parsed.credit_cents.unwrap_or_default();
            if !(0..=100_000).contains(&credit_cents) {
                return Err(bad_request(
                    "accessGrants.create input is invalid: creditCents out of range",
                ));
            }
            let free_months = parsed.free_months.unwrap_or_default();
            if !(0..=12).contains(&free_months) {
                return Err(bad_request(
                    "accessGrants.create input is invalid: freeMonths out of range",
                ));
            }
            if credit_cents == 0 && free_months == 0 {
                return Err(bad_request("Grant credits, free months, or both"));
            }
            let grant = create_access_grant(
                state.pool(),
                &email,
                credit_cents,
                free_months,
                None,
                Some(actor.user_id.as_str()),
            )
            .await
            .map_err(|e| internal(ServiceError::from(e)))?;
            Ok(grant_view(&grant))
        }
        .await,
    )
}

async fn revoke_h(
    State(state): State<BillingPg>,
    actor: Option<Extension<ActorContext>>,
    body: Bytes,
) -> Response {
    respond(
        async {
            let actor = require_actor(&actor)?;
            let input = envelope_input(&body)?;
            let parsed: RevokeInput = serde_json::from_value(input)
                .map_err(|_| bad_request("accessGrants.revoke input is invalid"))?;
            require_grant_admin(&state, &actor).await?;
            let grant = revoke_access_grant(state.pool(), &parsed.id)
                .await
                .map_err(|error| match error {
                    rakazo_db::billing::AccountError::Message(ref message)
                        if message == "Grant not found" =>
                    {
                        not_found("Grant not found")
                    }
                    rakazo_db::billing::AccountError::Message(message)
                        if message == "Already applied" =>
                    {
                        RpcError {
                            code: "CONFLICT",
                            message,
                            status: 409,
                        }
                    }
                    other => internal(ServiceError::from(other)),
                })?;
            Ok(grant_view(&grant))
        }
        .await,
    )
}

async fn redeem_h(
    State(state): State<BillingPg>,
    actor: Option<Extension<ActorContext>>,
    body: Bytes,
) -> Response {
    respond(
        async {
            if !state.enabled() {
                return Err(not_found("Billing is not enabled"));
            }
            let actor = require_actor(&actor)?;
            let input = envelope_input(&body)?;
            let parsed: CodeInput = serde_json::from_value(input).map_err(|_| {
                bad_request("billing.redeemCreditCode input is invalid: code must be 1 to 64 characters")
            })?;
            let code_text = parsed.code.trim();
            if code_text.is_empty() || code_text.chars().count() > 64 {
                return Err(bad_request(
                    "billing.redeemCreditCode input is invalid: code must be 1 to 64 characters",
                ));
            }
            let upper = code_text.to_uppercase();
            let def = if state.model_credits() {
                state
                    .credit_codes()
                    .iter()
                    .find(|def| def.code == upper)
                    .cloned()
            } else {
                None
            };
            let Some(def) = def else {
                return Err(RpcError {
                    code: "CREDIT_CODE_INVALID",
                    message: "That code isn't valid".to_owned(),
                    status: 404,
                });
            };
            let cents = state.redeem_credit_code(&actor, &def).await?;
            Ok(json!({ "creditCents": cents }))
        }
        .await,
    )
}
