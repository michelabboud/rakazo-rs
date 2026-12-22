//! `spendingLimit.get`, `spendingLimit.set` and
//! `spendingLimit.payments` over Postgres (BIL-15):
//! the signed-in person's own limit and payments,
//! whatever space the call arrives in. Validation
//! mirrors the in-memory router's: unknown fields and
//! an out-of-range amount are refused as bad requests.

use axum::Json;
use axum::Router;
use axum::body::Bytes;
use axum::extract::{Extension, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use serde_json::{Value, json};
use sqlx::PgPool;

use rakazo_contracts::billing::{MAX_SPENDING_LIMIT, SetSpendingLimitInput};
use rakazo_db::billing::spending::{
    recent_payments, save_spending_limit, spending_status,
};

use crate::auth_guard::ActorContext;
use crate::rpc::RpcError;
use crate::rpc_orgs::{bad_request, envelope_input, require_actor};

#[derive(Clone)]
pub struct SpendingPgState {
    pool: PgPool,
}

/// The Postgres `spendingLimit.*` router, mounted
/// before the billing router so these procedures win
/// in PG mode.
pub fn router_pg(pool: PgPool) -> Router {
    Router::new()
        .route("/rpc/spendingLimit/get", post(get_h))
        .route("/rpc/spendingLimit/set", post(set_h))
        .route("/rpc/spendingLimit/payments", post(payments_h))
        .with_state(SpendingPgState { pool })
}

fn internal(error: impl std::fmt::Display) -> RpcError {
    RpcError {
        code: "INTERNAL",
        message: error.to_string(),
        status: 500,
    }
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

async fn get_h(
    State(state): State<SpendingPgState>,
    actor: Option<Extension<ActorContext>>,
    _body: Bytes,
) -> Response {
    respond(
        async {
            let actor = require_actor(&actor)?;
            let status = spending_status(
                &state.pool,
                actor.user_id.as_str(),
                chrono::Utc::now(),
            )
            .await
            .map_err(internal)?;
            serde_json::to_value(status).map_err(internal)
        }
        .await,
    )
}

fn parse_set_input(input: &Value) -> Result<SetSpendingLimitInput, RpcError> {
    // TS `.strict()`: unknown keys at either level are
    // invalid, as the in-memory router refuses them.
    let strict_ok = input.as_object().is_some_and(|map| {
        map.keys().all(|key| key == "limit")
            && map.get("limit").is_none_or(|limit| {
                limit.is_null()
                    || limit.as_object().is_some_and(|inner| {
                        inner
                            .keys()
                            .all(|key| ["amount", "currency", "period"].contains(&key.as_str()))
                    })
            })
    });
    if !strict_ok {
        return Err(bad_request(
            "spendingLimit.set input is invalid: unknown fields",
        ));
    }
    let parsed: SetSpendingLimitInput = serde_json::from_value(input.clone()).map_err(|err| {
        bad_request(format!("spendingLimit.set input is invalid: {err}"))
    })?;
    if let Some(limit) = &parsed.limit
        && (limit.amount <= 0 || limit.amount > MAX_SPENDING_LIMIT)
    {
        return Err(bad_request(
            "spendingLimit.set input is invalid: amount out of range",
        ));
    }
    Ok(parsed)
}

async fn set_h(
    State(state): State<SpendingPgState>,
    actor: Option<Extension<ActorContext>>,
    body: Bytes,
) -> Response {
    respond(
        async {
            let actor = require_actor(&actor)?;
            let input = envelope_input(&body)?;
            let parsed = parse_set_input(&input)?;
            save_spending_limit(&state.pool, actor.user_id.as_str(), parsed.limit)
                .await
                .map_err(internal)?;
            let status = spending_status(
                &state.pool,
                actor.user_id.as_str(),
                chrono::Utc::now(),
            )
            .await
            .map_err(internal)?;
            serde_json::to_value(status).map_err(internal)
        }
        .await,
    )
}

async fn payments_h(
    State(state): State<SpendingPgState>,
    actor: Option<Extension<ActorContext>>,
    _body: Bytes,
) -> Response {
    respond(
        async {
            let actor = require_actor(&actor)?;
            let rows = recent_payments(&state.pool, actor.user_id.as_str())
                .await
                .map_err(internal)?;
            serde_json::to_value(rows).map_err(internal)
        }
        .await,
    )
}
