//! The connections mount over Postgres (CON-12): the
//! same eight routes as the seeded memory router, with
//! `connections/revoke` over the real tables and the
//! rest answering not-connected until CON-11/CON-24.
//! The memory router keeps serving memory mode; `app.rs`
//! chooses by store kind and mounts this beside the
//! memory router without its connection routes. TS
//! source: `revokeConnection` in
//! `apps/api/src/integrations/connection-flows.ts`.

use std::future::Future;
use std::sync::Arc;

use axum::body::Bytes;
use axum::extract::{Extension, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Json, Response};
use axum::routing::post;
use axum::{Router, middleware};
use serde::Deserialize;
use serde_json::{Value, json};
use sqlx::PgPool;

use rakazo_contracts::ids::Actor;
use rakazo_contracts::spaces::SpaceChangeKind;
use rakazo_db::connections::begin::{BeginOutcome, BeginRequest, begin_connection};
use rakazo_db::connections::complete::{
    complete_connection, reconnect_organization_connection,
};
use rakazo_db::connections::{
    ConnectionDeps, ConnectionError, connection_dto, managed_organization_id,
    revoke::revoke_connection,
};

use crate::auth_guard::{ActorContext, SignedInGuard, signed_in_guard};
use crate::rpc::RpcError;
use crate::rpc_orgs::{envelope_input, require_actor};

/// One PG connections mount: the shared connection deps
/// (pool, gate, settings, registry).
#[derive(Clone)]
pub struct ConnectionsPgState {
    pub deps: Arc<ConnectionDeps>,
    pub web_origin: String,
}

impl ConnectionsPgState {
    pub fn new(pool: PgPool, secret_key: Option<String>, web_origin: String) -> Self {
        Self {
            deps: Arc::new(ConnectionDeps::new(pool, secret_key)),
            web_origin,
        }
    }
}

/// The unguarded mount (the app's own guard layer applies).
pub fn router(pool: PgPool, secret_key: Option<String>, web_origin: String) -> Router {
    build_router(ConnectionsPgState::new(pool, secret_key, web_origin), None)
}

/// The mount with the signed-in guard, for tests.
pub fn router_with_guard(state: ConnectionsPgState, guard: SignedInGuard) -> Router {
    build_router(state, Some(guard))
}

fn build_router(state: ConnectionsPgState, guard: Option<SignedInGuard>) -> Router {
    let router = Router::new()
        .route("/rpc/connections/catalog", post(not_connected_h))
        .route("/rpc/connections/list", post(not_connected_h))
        .route("/rpc/connections/begin", post(begin_h))
        .route(
            "/rpc/connections/beginForOrganization",
            post(begin_for_organization_h),
        )
        .route("/rpc/connections/complete", post(complete_h))
        .route(
            "/rpc/connections/reconnectOrganization",
            post(reconnect_organization_h),
        )
        .route("/rpc/connections/rename", post(not_connected_h))
        .route("/rpc/connections/revoke", post(revoke_h))
        .route("/rpc/connections/tools", post(not_connected_h))
        .with_state(state);
    match guard {
        Some(guard) => router.layer(middleware::from_fn_with_state(guard, signed_in_guard)),
        None => router,
    }
}

async fn run_connections<F, Fut>(
    state: &ConnectionsPgState,
    actor: &Option<Extension<ActorContext>>,
    body: &Bytes,
    work: F,
) -> Response
where
    F: FnOnce(ConnectionsPgState, Actor, Value) -> Fut,
    Fut: Future<Output = Result<Value, RpcError>>,
{
    let result = async {
        let actor = require_actor(actor)?;
        let input = envelope_input(body)?;
        work(state.clone(), actor, input).await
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

async fn not_connected_h(
    State(state): State<ConnectionsPgState>,
    actor: Option<Extension<ActorContext>>,
    body: Bytes,
) -> Response {
    run_connections(&state, &actor, &body, |_state, _actor, _input| async {
        Err(RpcError {
            code: "SERVICE_UNAVAILABLE",
            message: "This procedure is not connected yet".to_string(),
            status: 503,
        })
    })
    .await
}

#[derive(Deserialize)]
struct ConnectionIdInput {
    #[serde(rename = "connectionId")]
    connection_id: String,
}

#[derive(Deserialize)]
struct BeginInput {
    #[serde(rename = "connectorId", default)]
    connector_id: Option<String>,
    provider: String,
    #[serde(rename = "displayName")]
    display_name: String,
}

#[derive(Deserialize)]
struct CompleteInput {
    #[serde(rename = "connectionId")]
    connection_id: String,
    #[serde(default)]
    code: Option<String>,
}

fn map_connection_error(error: ConnectionError, procedure: &str) -> RpcError {
    match error {
        ConnectionError::ForbiddenOrganization => {
            RpcError::forbidden(rakazo_db::connections::FORBIDDEN_ORGANIZATION_MESSAGE)
        }
        ConnectionError::Conflict(message) => RpcError::conflict(message),
        ConnectionError::NotFound => RpcError::not_found(procedure),
        ConnectionError::CredentialsChanged => {
            RpcError::conflict(rakazo_db::connections::CREDENTIALS_CHANGED_MESSAGE)
        }
        ConnectionError::ToolNotAllowed(message) => RpcError::forbidden(message),
        ConnectionError::ServiceUnavailable(message) => RpcError::service_unavailable(message),
        ConnectionError::IntegrationNotConfigured => {
            RpcError::bad_request("Integration provider is not configured")
        }
        ConnectionError::NotConfigured(connector_id) => {
            RpcError::bad_request(format!("Connector {connector_id} is not configured"))
        }
        ConnectionError::NameTaken => RpcError {
            code: "ORGANIZATION_CONNECTION_NAME_TAKEN",
            message: "A connection with this name already exists in the organization."
                .to_string(),
            status: 409,
        },
        ConnectionError::AuthUnavailable => RpcError {
            code: "CONNECTOR_AUTH_UNAVAILABLE",
            message: "This app needs its own sign-in setup to connect.".to_string(),
            status: 400,
        },
        ConnectionError::Busy => {
            RpcError::service_unavailable(rakazo_db::connections::BUSY_MESSAGE)
        }
        ConnectionError::Provider(error) => RpcError {
            code: "INTERNAL_SERVER_ERROR",
            message: error.to_string(),
            status: 500,
        },
        other => RpcError {
            code: "INTERNAL_SERVER_ERROR",
            message: other.to_string(),
            status: 500,
        },
    }
}

fn parse_begin(input: Value) -> Result<BeginInput, RpcError> {
    let parsed: BeginInput =
        serde_json::from_value(input).map_err(|_| RpcError::validation_failed())?;
    let name_units = parsed.display_name.trim().encode_utf16().count();
    if parsed.provider.trim().is_empty() || name_units == 0 || name_units > 80 {
        return Err(RpcError::validation_failed());
    }
    Ok(parsed)
}

fn begin_output(outcome: &BeginOutcome) -> Value {
    json!({
        "connectionId": outcome.connection_id,
        "authorizationUrl": outcome.authorization_url,
    })
}

async fn begin_h(
    State(state): State<ConnectionsPgState>,
    actor: Option<Extension<ActorContext>>,
    body: Bytes,
) -> Response {
    run_connections(&state, &actor, &body, |state, actor, input| async move {
        let parsed = parse_begin(input)?;
        let outcome = begin_connection(
            &state.deps,
            actor.space_id.as_str(),
            actor.user_id.as_str(),
            &BeginRequest {
                connector_id: parsed.connector_id,
                provider: parsed.provider,
                display_name: parsed.display_name,
            },
            None,
            None,
            &state.web_origin,
        )
        .await
        .map_err(|error| map_connection_error(error, "connections.begin"))?;
        Ok(begin_output(&outcome))
    })
    .await
}

async fn begin_for_organization_h(
    State(state): State<ConnectionsPgState>,
    actor: Option<Extension<ActorContext>>,
    body: Bytes,
) -> Response {
    run_connections(&state, &actor, &body, |state, actor, input| async move {
        let parsed = parse_begin(input)?;
        let organization_id = {
            let mut conn = state.deps.pool.acquire().await.map_err(|error| RpcError {
                code: "INTERNAL_SERVER_ERROR",
                message: error.to_string(),
                status: 500,
            })?;
            managed_organization_id(&mut conn, actor.space_id.as_str(), actor.user_id.as_str())
                .await
                .map_err(|error| map_connection_error(error, "connections.beginForOrganization"))?
        }
        .ok_or_else(|| {
            RpcError::forbidden(rakazo_db::connections::FORBIDDEN_ORGANIZATION_MESSAGE)
        })?;
        let outcome = begin_connection(
            &state.deps,
            actor.space_id.as_str(),
            actor.user_id.as_str(),
            &BeginRequest {
                connector_id: parsed.connector_id,
                provider: parsed.provider,
                display_name: parsed.display_name,
            },
            Some(organization_id),
            None,
            &state.web_origin,
        )
        .await
        .map_err(|error| map_connection_error(error, "connections.beginForOrganization"))?;
        Ok(begin_output(&outcome))
    })
    .await
}

async fn complete_h(
    State(state): State<ConnectionsPgState>,
    actor: Option<Extension<ActorContext>>,
    body: Bytes,
) -> Response {
    run_connections(&state, &actor, &body, |state, actor, input| async move {
        let parsed: CompleteInput =
            serde_json::from_value(input).map_err(|_| RpcError::validation_failed())?;
        if parsed.connection_id.is_empty() {
            return Err(RpcError::validation_failed());
        }
        let row = complete_connection(
            &state.deps,
            actor.space_id.as_str(),
            actor.user_id.as_str(),
            &parsed.connection_id,
            parsed.code.as_deref(),
        )
        .await
        .map_err(|error| map_connection_error(error, "connections.complete"))?;
        Ok(connection_dto(&row, row.organization_id.as_deref()))
    })
    .await
}

async fn reconnect_organization_h(
    State(state): State<ConnectionsPgState>,
    actor: Option<Extension<ActorContext>>,
    body: Bytes,
) -> Response {
    run_connections(&state, &actor, &body, |state, actor, input| async move {
        let parsed: ConnectionIdInput =
            serde_json::from_value(input).map_err(|_| RpcError::validation_failed())?;
        if parsed.connection_id.is_empty() {
            return Err(RpcError::validation_failed());
        }
        let outcome = reconnect_organization_connection(
            &state.deps,
            actor.space_id.as_str(),
            actor.user_id.as_str(),
            &parsed.connection_id,
            &state.web_origin,
        )
        .await
        .map_err(|error| map_connection_error(error, "connections.reconnectOrganization"))?;
        Ok(begin_output(&outcome))
    })
    .await
}

async fn revoke_h(
    State(state): State<ConnectionsPgState>,
    actor: Option<Extension<ActorContext>>,
    body: Bytes,
) -> Response {
    run_connections(&state, &actor, &body, |state, actor, input| async move {
        let parsed: ConnectionIdInput = serde_json::from_value(input)
            .map_err(|_| RpcError::validation_failed())?;
        if parsed.connection_id.is_empty() {
            return Err(RpcError::validation_failed());
        }
        let outcome = revoke_connection(
            &state.deps,
            actor.space_id.as_str(),
            actor.user_id.as_str(),
            &parsed.connection_id,
        )
        .await
        .map_err(|error| map_connection_error(error, "connections.revoke"))?;
        // R10: publish after the commit, on a found row
        // only; a publish failure never fails the caller.
        if outcome.had_snapshot {
            publish_integrations_change(
                &state.deps.pool,
                actor.space_id.as_str(),
                outcome.organization_id.as_deref(),
            )
            .await;
        }
        if let Some(error) = outcome.uncertain {
            return Err(RpcError {
                code: "INTERNAL_SERVER_ERROR",
                message: error.to_string(),
                status: 500,
            });
        }
        Ok(json!({ "ok": true }))
    })
    .await
}

/// The integrations signal (R10, TS
/// `publishConnectionChange`): the actor's space, or
/// every space of the organization.
async fn publish_integrations_change(
    pool: &PgPool,
    actor_space_id: &str,
    organization_id: Option<&str>,
) {
    match organization_id {
        Some(organization_id) => {
            let spaces: Vec<String> =
                sqlx::query_scalar("SELECT id FROM spaces WHERE \"organizationId\" = $1")
                    .bind(organization_id)
                    .fetch_all(pool)
                    .await
                    .unwrap_or_default();
            for space_id in spaces {
                rakazo_db::space_changes::publish(
                    pool,
                    &space_id,
                    SpaceChangeKind::Integrations,
                )
                .await;
            }
        }
        None => {
            rakazo_db::space_changes::publish(
                pool,
                actor_space_id,
                SpaceChangeKind::Integrations,
            )
            .await;
        }
    }
}
