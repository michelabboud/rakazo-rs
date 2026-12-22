//! `paymentWallet.status`, `paymentWallet.connect`
//! and `paymentWallet.disconnect` over Postgres
//! (BIL-16): the signed-in person's own wallet in any
//! space. With no provider configured, status and
//! disconnect answer `disconnected` and connect
//! answers NOT_FOUND (W1). The connect/disconnect
//! security events ride the call-events mount's
//! audited-procedure table; a finished sign-in
//! records `credential.created` in the service.

use std::sync::Arc;

use axum::Json;
use axum::Router;
use axum::body::Bytes;
use axum::extract::{Extension, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use serde_json::{Value, json};
use sqlx::PgPool;

use rakazo_contracts::billing::PaymentWalletStatus;
use rakazo_core::payment_wallet::WalletProvider;
use rakazo_db::payment_wallets::{
    PaymentWalletService, WalletActor, WalletServiceError,
};
use rakazo_db::secrets::SecretStore;

use crate::auth_guard::ActorContext;
use crate::rpc::RpcError;
use crate::rpc_orgs::require_actor;

#[derive(Clone)]
pub struct PaymentWalletPgState {
    pub service: Arc<PaymentWalletService>,
}

/// The Postgres `paymentWallet.*` router, mounted
/// before the billing router so these procedures win
/// in PG mode.
pub fn router_pg(
    pool: PgPool,
    secrets: Arc<SecretStore>,
    provider: Option<Arc<dyn WalletProvider>>,
) -> Router {
    Router::new()
        .route("/rpc/paymentWallet/status", post(status_h))
        .route("/rpc/paymentWallet/connect", post(connect_h))
        .route("/rpc/paymentWallet/disconnect", post(disconnect_h))
        .with_state(PaymentWalletPgState {
            service: Arc::new(PaymentWalletService::new(pool, secrets, provider)),
        })
}

fn internal(error: impl std::fmt::Display) -> RpcError {
    RpcError {
        code: "INTERNAL",
        message: error.to_string(),
        status: 500,
    }
}

fn not_found(message: impl Into<String>) -> RpcError {
    RpcError {
        code: "NOT_FOUND",
        message: message.into(),
        status: 404,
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

fn actor_of(actor: &rakazo_contracts::ids::Actor) -> WalletActor {
    WalletActor {
        user_id: actor.user_id.as_str().to_owned(),
        space_id: actor.space_id.as_str().to_owned(),
    }
}

fn status_value(status: PaymentWalletStatus) -> Result<Value, RpcError> {
    serde_json::to_value(status).map_err(internal)
}

async fn status_h(
    State(state): State<PaymentWalletPgState>,
    actor: Option<Extension<ActorContext>>,
    _body: Bytes,
) -> Response {
    respond(
        async {
            let actor = require_actor(&actor)?;
            let status = state
                .service
                .status(&actor_of(&actor))
                .await
                .map_err(internal)?;
            status_value(status)
        }
        .await,
    )
}

async fn connect_h(
    State(state): State<PaymentWalletPgState>,
    actor: Option<Extension<ActorContext>>,
    _body: Bytes,
) -> Response {
    respond(
        async {
            let actor = require_actor(&actor)?;
            if state.service.provider.is_none() {
                return Err(not_found("Payment wallet is unavailable"));
            }
            let status = state
                .service
                .connect(&actor_of(&actor))
                .await
                .map_err(|error| match error {
                    WalletServiceError::Rejected(message) => RpcError::bad_request(message),
                    WalletServiceError::NoProvider => {
                        not_found("Payment wallet is unavailable")
                    }
                    other => internal(other),
                })?;
            status_value(status)
        }
        .await,
    )
}

async fn disconnect_h(
    State(state): State<PaymentWalletPgState>,
    actor: Option<Extension<ActorContext>>,
    _body: Bytes,
) -> Response {
    respond(
        async {
            let actor = require_actor(&actor)?;
            let status = state
                .service
                .disconnect(&actor_of(&actor))
                .await
                .map_err(internal)?;
            status_value(status)
        }
        .await,
    )
}
