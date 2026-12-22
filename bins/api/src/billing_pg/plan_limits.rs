//! `usage/limits` over Postgres (BIL-5): the caller's
//! subscription sign-ins (ChatGPT, Claude) with the
//! share of each allowance used, read with their own
//! tokens through the adapters reader and its cache.
//! TS root: `apps/api/src/routes/content.ts`
//! (`usage.limits` → `readMemberPlanLimits`). A sign-in
//! whose secret is missing, unreadable, an API key, or
//! marked reconnect-required is left out silently (L3);
//! an expired token starts a refresh through the
//! injected starter and answers from the cache (L4) —
//! the models refresh behind that starter (MOD-8) is
//! not built yet, so production starts nothing.

use axum::Json;
use axum::Router;
use axum::body::Bytes;
use axum::extract::{Extension, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use chrono::Utc;
use serde_json::json;

use rakazo_adapters::models::allowlist::ProviderAllowlist;
use rakazo_adapters::plan_limits::{
    PLAN_LIMIT_PROVIDERS, PlanCredential, plan_limit_provider_name,
};
use rakazo_contracts::billing::{PlanLimits, PlanLimitsInput};
use rakazo_contracts::model_secret::{StoredModelSecret, parse_model_secret};
use rakazo_db::billing::plan_limit_credentials::{
    plan_limit_credentials, plan_limit_secret_ciphertexts,
};

use crate::auth_guard::ActorContext;
use crate::rpc::RpcError;
use crate::rpc_orgs::{bad_request, envelope_input, require_actor};

use super::BillingPg;

/// The guarded plan-limits router (L1).
pub fn router(state: BillingPg) -> Router {
    Router::new()
        .route("/rpc/usage/limits", post(limits_h))
        .with_state(state)
}

fn internal(error: impl std::fmt::Display) -> RpcError {
    RpcError {
        code: "INTERNAL",
        message: error.to_string(),
        status: 500,
    }
}

fn respond(result: Result<serde_json::Value, RpcError>) -> Response {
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

async fn limits_h(
    State(state): State<BillingPg>,
    actor: Option<Extension<ActorContext>>,
    body: Bytes,
) -> Response {
    respond(
        async {
            let actor = require_actor(&actor)?;
            let input = envelope_input(&body)?;
            let parsed: Option<PlanLimitsInput> =
                if input.is_null() {
                    None
                } else {
                    Some(serde_json::from_value(input).map_err(|err| {
                        bad_request(format!("usage.limits input is invalid: {err}"))
                    })?)
                };
            let output = read_member_plan_limits(&state, actor.user_id.as_str(), parsed.as_ref())
                .await
                .map_err(internal)?;
            Ok(serde_json::to_value(&output).unwrap_or(serde_json::Value::Null))
        }
        .await,
    )
}

/// `readMemberPlanLimits` (L2-L11): eligible sign-ins
/// in creation order, secrets opened and parsed, each
/// read in parallel with the row order kept.
async fn read_member_plan_limits(
    state: &BillingPg,
    user_id: &str,
    input: Option<&PlanLimitsInput>,
) -> Result<Vec<PlanLimits>, rakazo_db::error::DbError> {
    let allowlist = ProviderAllowlist::from_raw(
        std::env::var("RAKAZO_MODEL_PROVIDER_ALLOWLIST")
            .ok()
            .as_deref(),
    );
    let providers: Vec<String> = PLAN_LIMIT_PROVIDERS
        .iter()
        .filter(|provider| allowlist.allowed(provider))
        .map(|provider| (*provider).to_owned())
        .collect();
    let rows = plan_limit_credentials(state.pool(), user_id, &providers).await?;
    if rows.is_empty() {
        return Ok(Vec::new());
    }
    let secret_ids: Vec<String> = rows.iter().map(|row| row.secret_id.clone()).collect();
    let ciphertexts = plan_limit_secret_ciphertexts(state.pool(), user_id, &secret_ids).await?;
    let now_ms = Utc::now().timestamp_millis();
    let refresh = input.and_then(|input| input.refresh).unwrap_or(false);
    let only_credential = input.and_then(|input| input.credential_id.as_ref());
    let include_unavailable = input
        .and_then(|input| input.include_unavailable)
        .unwrap_or(false);

    let work = rows.into_iter().map(|row| {
        let state = state.clone();
        let ciphertext = ciphertexts.get(&row.secret_id).cloned();
        let only_credential_id = only_credential.map(|id| id.as_str().to_owned());
        async move {
            let ciphertext = ciphertext?;
            let secret_key = state.secret_key()?;
            let plaintext = match rakazo_auth::secret_seal::open_secret(
                secret_key,
                &row.secret_id,
                &ciphertext,
            ) {
                Ok(plaintext) => plaintext,
                Err(_) => return None,
            };
            let stored = match parse_model_secret(&plaintext) {
                Ok(stored) => stored,
                Err(_) => return None,
            };
            let (credential, reconnect_required) = match &stored {
                StoredModelSecret::Oauth {
                    credential,
                    reconnect_required,
                    ..
                } => (credential.clone(), *reconnect_required),
                _ => return None,
            };
            if reconnect_required {
                return None;
            }
            let expired = credential
                .as_ref()
                .is_none_or(|credential| credential.expires() <= now_ms as f64);
            if expired {
                (state.plan_refresher())(row.secret_id.clone(), row.provider.clone());
            }
            let plan_credential = credential.as_ref().map(|credential| PlanCredential {
                access: credential.access().to_owned(),
                expires_ms: credential.expires(),
                fields: credential.fields().to_vec(),
            });
            let key = format!("{user_id}:{}", row.secret_id);
            let wants_refresh =
                refresh && only_credential_id.as_deref().is_none_or(|id| id == row.id);
            let reading = state
                .plan_limits()
                .read_snapshot(&key, &row.provider, plan_credential.as_ref(), wants_refresh)
                .await?;
            if reading.windows.is_empty() && !include_unavailable {
                return None;
            }
            let name = plan_limit_provider_name(&row.provider)
                .map(str::to_owned)
                .unwrap_or_else(|| row.label.clone());
            Some(PlanLimits {
                credential_id: row.id.clone(),
                name,
                label: row.label.clone(),
                status: Some(reading.status),
                fetched_at: Some(reading.fetched_at),
                windows: reading.windows,
            })
        }
    });
    let plans: Vec<Option<PlanLimits>> = futures_util::future::join_all(work).await;
    Ok(plans.into_iter().flatten().collect())
}
