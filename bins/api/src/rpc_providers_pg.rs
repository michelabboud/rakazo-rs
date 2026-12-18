//! The credential-providers mount over Postgres
//! (ORG-25): `status`, `connect`, `createPairing` and
//! `disconnect` over the sealed provider rows. In
//! Postgres mode the memory fill router serves none of
//! the seven provider routes (`rpc_registry_fill`);
//! `sync`, `logins` and `saveLogin` answer not-
//! connected here until ORG-29. TS source:
//! `apps/api/src/routes/credential-providers.ts`.

use std::sync::Arc;

use axum::body::Bytes;
use axum::extract::{Extension, State};
use axum::http::StatusCode;
use axum::middleware;
use axum::response::{IntoResponse, Json, Response};
use axum::routing::post;
use axum::Router;
use rakazo_auth::content_rows::ContentKeyRing;
use rakazo_auth::provider_protocol::{canonical_provider_origin, pairable_user_id};
use rakazo_contracts::bots_credentials::{
    ConnectCredentialProviderInput, CredentialProviderConnection, CredentialProviderConnectionInput,
    CredentialProvidersStatus, CREDENTIAL_PROVIDER_LIMIT,
};
use rakazo_contracts::ids::Actor;
use rakazo_db::secrets::SecretStore;
use rakazo_db::security_events::{Caller, SecurityEvent};
use rakazo_db::space_changes;
use rakazo_db::vault::providers::store::{
    ProviderStoreError, StoredConnection, catalog_kind, connection_kind, connection_key,
    create_connection, delete_provider_rows, list_connections, load_catalog, load_connection,
    save_connection,
};
use rakazo_db::vault::providers::{forget_connection_logins, origins_for, origins_setting_from_env};
use rakazo_db::vault::BotSecretScope;
use serde_json::{Map, Value, json};
use sqlx::PgPool;

use crate::auth_guard::{ActorContext, SignedInGuard, signed_in_guard};
use crate::auth_routes::AuthStore;
use crate::rpc::RpcError;
use crate::rpc_orgs::{bad_request, envelope_input, require_actor};

/// One PG credential-providers mount: the pool, the
/// secret store and key ring, the shared auth store
/// (identity confirmation), and the deployment's
/// allowed-origins setting read once at start.
#[derive(Clone)]
pub struct ProvidersPgState {
    pub pool: PgPool,
    pub store: Arc<SecretStore>,
    pub ring: Option<Arc<ContentKeyRing>>,
    pub auth: Arc<AuthStore>,
    pub origins_setting: String,
}

impl ProvidersPgState {
    pub fn new(
        pool: PgPool,
        store: Arc<SecretStore>,
        ring: Option<Arc<ContentKeyRing>>,
        auth: Arc<AuthStore>,
        origins_setting: String,
    ) -> Self {
        Self {
            pool,
            store,
            ring,
            auth,
            origins_setting,
        }
    }

    fn origins_for(&self, user_id: &str) -> Vec<String> {
        origins_for(user_id, &self.origins_setting)
    }
}

/// The app mount: Postgres serves the provider routes;
/// memory mode keeps the fill router's handlers.
pub fn mount(
    pool: Option<PgPool>,
    auth: Arc<AuthStore>,
    store: Arc<SecretStore>,
    ring: Option<Arc<ContentKeyRing>>,
) -> Router {
    match pool {
        Some(pool) => router_with_guard(
            ProvidersPgState::new(pool, store, ring, auth, origins_setting_from_env()),
            None,
        ),
        None => Router::new(),
    }
}

/// The unguarded mount (the app's own guard layer applies).
pub fn router(
    pool: PgPool,
    store: Arc<SecretStore>,
    ring: Option<Arc<ContentKeyRing>>,
    auth: Arc<AuthStore>,
    origins_setting: String,
) -> Router {
    router_with_guard(
        ProvidersPgState::new(pool, store, ring, auth, origins_setting),
        None,
    )
}

/// The mount with the signed-in guard, for tests.
pub fn router_with_guard(state: ProvidersPgState, guard: Option<SignedInGuard>) -> Router {
    let router = Router::new()
        .route("/rpc/credentialProviders/status", post(status_h))
        .route("/rpc/credentialProviders/connect", post(connect_h))
        .route(
            "/rpc/credentialProviders/createPairing",
            post(create_pairing_h),
        )
        .route("/rpc/credentialProviders/sync", post(not_connected_h))
        .route("/rpc/credentialProviders/disconnect", post(disconnect_h))
        .route("/rpc/credentialProviders/logins", post(not_connected_h))
        .route("/rpc/credentialProviders/saveLogin", post(not_connected_h))
        .with_state(state);
    match guard {
        Some(guard) => router.layer(middleware::from_fn_with_state(guard, signed_in_guard)),
        None => router,
    }
}

async fn not_connected_h(
    State(_state): State<ProvidersPgState>,
    actor: Option<Extension<ActorContext>>,
    body: Bytes,
) -> Response {
    let _ = &body;
    let result = async {
        let _actor = require_actor(&actor)?;
        Err(RpcError {
            code: "SERVICE_UNAVAILABLE",
            message: "This procedure is not connected yet".to_string(),
            status: 503,
        })
    }
    .await;
    respond(result)
}

fn respond(result: Result<Value, RpcError>) -> Response {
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

fn store_error(error: ProviderStoreError) -> RpcError {
    let status = error.status();
    let code = match status {
        400 => "BAD_REQUEST",
        404 => "NOT_FOUND",
        _ => "INTERNAL",
    };
    let message = if status >= 500 {
        tracing::error!(error = %error.message(), "credential provider procedure failed");
        "Internal server error".to_string()
    } else {
        error.message()
    };
    RpcError {
        code,
        message,
        status,
    }
}

fn vault_error(error: rakazo_db::vault::VaultError) -> RpcError {
    crate::rpc_vault_pg::vault_rpc_error(error)
}

fn available(state: &ProvidersPgState, actor: &Actor) -> Result<Vec<String>, RpcError> {
    let origins = state.origins_for(actor.user_id.as_str());
    if origins.is_empty() {
        return Err(RpcError {
            code: "NOT_FOUND",
            message: "Provider logins aren't available here.".to_string(),
            status: 404,
        });
    }
    Ok(origins)
}

async fn own_connection(
    state: &ProvidersPgState,
    actor: &Actor,
    connection_id: &str,
) -> Result<StoredConnection, RpcError> {
    let connection = load_connection(&state.pool, &state.store, actor.user_id.as_str(), connection_id)
        .await
        .map_err(store_error)?;
    connection.ok_or_else(|| store_error(ProviderStoreError::NotFound))
}

async fn connection_view(
    state: &ProvidersPgState,
    actor: &Actor,
    connection: &StoredConnection,
) -> Result<CredentialProviderConnection, RpcError> {
    let allowed = state.origins_for(actor.user_id.as_str());
    let catalog = load_catalog(&state.pool, &state.store, actor.user_id.as_str(), connection)
        .await
        .map_err(store_error)?;
    Ok(CredentialProviderConnection {
        id: connection.id.clone(),
        label: connection.label.clone(),
        origin: connection.origin.clone(),
        paired: connection_key(connection).is_some(),
        allowed: allowed.contains(&connection.origin),
        created_at: connection.created_at.clone(),
        synced_at: catalog.as_ref().and_then(|c| c.synced_at.clone()),
        items: catalog.map(|c| c.items).unwrap_or_default(),
    })
}

async fn record_event(
    state: &ProvidersPgState,
    actor: &Actor,
    kind: &'static str,
    procedure: &'static str,
    connection_id: &str,
) {
    let mut metadata = Map::new();
    metadata.insert("procedure".to_string(), Value::String(procedure.to_string()));
    metadata.insert(
        "kind".to_string(),
        Value::String("credential_provider".to_string()),
    );
    metadata.insert(
        "connectionId".to_string(),
        Value::String(connection_id.to_string()),
    );
    let caller = Caller::default();
    let event = SecurityEvent::new(kind, &caller, &metadata)
        .with_user_space(Some(actor.user_id.as_str()), Some(actor.space_id.as_str()));
    rakazo_db::security_events::record(&state.pool, &event).await;
}

fn parse_input<T: serde::de::DeserializeOwned>(input: Value, procedure: &str) -> Result<T, RpcError> {
    serde_json::from_value(input)
        .map_err(|error| bad_request(format!("{procedure} input is invalid: {error}")))
}

async fn status_h(
    State(state): State<ProvidersPgState>,
    actor: Option<Extension<ActorContext>>,
    _body: Bytes,
) -> Response {
    let result = async {
        let actor = require_actor(&actor)?;
        let origins = state.origins_for(actor.user_id.as_str());
        let connections = list_connections(&state.pool, &state.store, actor.user_id.as_str())
            .await
            .map_err(store_error)?;
        let mut views = Vec::with_capacity(connections.len());
        for connection in &connections {
            views.push(connection_view(&state, &actor, connection).await?);
        }
        Ok(json!(CredentialProvidersStatus {
            available: !origins.is_empty(),
            origins,
            connections: views,
        }))
    }
    .await;
    respond(result)
}

async fn connect_h(
    State(state): State<ProvidersPgState>,
    actor: Option<Extension<ActorContext>>,
    body: Bytes,
) -> Response {
    let result = async {
        let actor = require_actor(&actor)?;
        let input: ConnectCredentialProviderInput =
            parse_input(envelope_input(&body)?, "credentialProviders.connect")?;
        rakazo_contracts::bots_credentials::validate_connect_label(&input.label)
            .and_then(|()| rakazo_contracts::bots_credentials::validate_origin_len(&input.origin))
            .map_err(|_| bad_request("credentialProviders.connect input is invalid"))?;
        let origins = available(&state, &actor)?;
        let Some(origin) = canonical_provider_origin(input.origin.trim()) else {
            return Err(bad_request("This provider isn't available here."));
        };
        if !origins.contains(&origin) {
            return Err(bad_request("This provider isn't available here."));
        }
        if !pairable_user_id(actor.user_id.as_str()) {
            return Err(bad_request("This account can't pair a provider."));
        }
        let mut id_bytes = [0u8; 12];
        getrandom::fill(&mut id_bytes).expect("system random");
        let connection = StoredConnection {
            v: 1,
            label: input.label.clone(),
            origin: origin.clone(),
            key: None,
            created_at: chrono::Utc::now()
                .format("%Y-%m-%dT%H:%M:%S%.3fZ")
                .to_string(),
            revoked_at: None,
            id: format!(
                "c{}",
                rakazo_auth::provider_protocol::encode_base64url(&id_bytes)
            ),
        };
        create_connection(
            &state.pool,
            &state.store,
            actor.user_id.as_str(),
            &connection,
            CREDENTIAL_PROVIDER_LIMIT,
        )
        .await
        .map_err(store_error)?;
        record_event(
            &state,
            &actor,
            "credential.created",
            "credentialProviders.connect",
            &connection.id,
        )
        .await;
        Ok(json!(connection_view(&state, &actor, &connection).await?))
    }
    .await;
    respond(result)
}

async fn create_pairing_h(
    State(state): State<ProvidersPgState>,
    actor: Option<Extension<ActorContext>>,
    body: Bytes,
) -> Response {
    let result = async {
        let session_id = actor.as_ref().and_then(|ext| ext.0.session_id.clone());
        let actor = require_actor(&actor)?;
        let input: CredentialProviderConnectionInput =
            parse_input(envelope_input(&body)?, "credentialProviders.createPairing")?;
        rakazo_contracts::bots_credentials::validate_provider_connection_id(&input.connection_id)
            .map_err(|_| bad_request("credentialProviders.createPairing input is invalid"))?;
        let origins = available(&state, &actor)?;
        // Identity confirmation of this session (P4): an
        // API key has no session and cannot pair.
        let confirmed = match &session_id {
            Some(session) => state
                .auth
                .has_recent_identity_confirmation(
                    session,
                    actor.user_id.as_str(),
                    chrono::Utc::now().timestamp_millis(),
                )
                .await
                .map_err(|_| RpcError::service_unavailable("storage unavailable"))?,
            None => false,
        };
        if !confirmed {
            return Err(RpcError {
                code: "IDENTITY_CONFIRMATION_REQUIRED",
                message: "Confirm it's you".to_string(),
                status: 403,
            });
        }
        let mut connection = own_connection(&state, &actor, &input.connection_id).await?;
        if !origins.contains(&connection.origin) || connection.revoked_at.is_some() {
            return Err(bad_request("This provider isn't available here."));
        }
        let mut key = [0u8; 32];
        getrandom::fill(&mut key).expect("system random");
        connection.key = Some(rakazo_auth::provider_protocol::encode_base64url(&key));
        save_connection(
            &state.pool,
            &state.store,
            actor.user_id.as_str(),
            &connection,
        )
        .await
        .map_err(store_error)?;
        record_event(
            &state,
            &actor,
            "credential.changed",
            "credentialProviders.createPairing",
            &connection.id,
        )
        .await;
        Ok(json!({
            "pairing": rakazo_auth::provider_protocol::provider_pairing_string(
                &connection.id,
                actor.user_id.as_str(),
                &key,
            )
        }))
    }
    .await;
    respond(result)
}

async fn disconnect_h(
    State(state): State<ProvidersPgState>,
    actor: Option<Extension<ActorContext>>,
    body: Bytes,
) -> Response {
    let result = async {
        let actor_ref_owned = require_actor(&actor)?;
        let actor_ref = &actor_ref_owned;
        let input: CredentialProviderConnectionInput =
            parse_input(envelope_input(&body)?, "credentialProviders.disconnect")?;
        rakazo_contracts::bots_credentials::validate_provider_connection_id(&input.connection_id)
            .map_err(|_| bad_request("credentialProviders.disconnect input is invalid"))?;
        own_connection(&state, actor_ref, &input.connection_id).await?;
        delete_provider_rows(
            &state.pool,
            &state.store,
            actor_ref.user_id.as_str(),
            &[
                connection_kind(&input.connection_id),
                catalog_kind(&input.connection_id),
            ],
        )
        .await
        .map_err(store_error)?;
        let scope = BotSecretScope {
            user_id: actor_ref.user_id.as_str().to_string(),
            space_id: actor_ref.space_id.as_str().to_string(),
            vault: None,
            bot_id: None,
            every_space: false,
        };
        let removed = forget_connection_logins(
            &state.pool,
            &state.store,
            state.ring.as_ref(),
            &scope,
            &input.connection_id,
        )
        .await
        .map_err(vault_error)?;
        if removed {
            space_changes::publish(
                &state.pool,
                &space_changes::vault_scope(actor_ref.user_id.as_str()),
                rakazo_contracts::spaces::SpaceChangeKind::Vault,
            )
            .await;
        }
        record_event(
            &state,
            actor_ref,
            "credential.deleted",
            "credentialProviders.disconnect",
            &input.connection_id,
        )
        .await;
        Ok(json!({ "ok": true }))
    }
    .await;
    respond(result)
}
