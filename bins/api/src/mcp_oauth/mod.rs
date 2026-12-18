//! MCP OAuth sign-in server, part 1 (CON-29): signing keys, the
//! discovery documents, and dynamic client registration. Authorize
//! and consent (CON-30) and the token endpoints (CON-32) mount here
//! later; until then their paths fall through to the auth router's
//! 404, and `/oauth2/consent` keeps the mount's blocked-path answer.

pub mod client_document;
pub mod client_document_cache;
pub mod client_document_fetch;
pub mod client_lookup;
pub mod config;
pub mod error;
pub mod jws;
pub mod keys;
pub mod metadata;
pub mod redirect_uri;
pub mod register;

use std::sync::Arc;

use axum::{
    Json, Router,
    extract::State,
    middleware,
    response::{IntoResponse, Response},
    routing::{any, get, post},
};
use serde_json::Value;
use sqlx::PgPool;

use rakazo_auth::mcp_oauth::{MCP_SCOPES, McpOAuthConfig};
use rakazo_db::mcp_oauth_clients::OAuthResourceRow;

use crate::auth_rate_limit::{AuthRateLimits, check_auth_request_limit};
use crate::auth_routes::{AuthStore, mcp_oauth_auth_state};
use error::{OAuthFailure, feature_off_response};

pub use metadata::metadata_router;

/// The resolved MCP OAuth server: config triple, pool, sign-in
/// secret, endpoint base, and the once-per-process resource seed.
pub struct McpOAuth {
    pub config: McpOAuthConfig,
    pub(super) pool: PgPool,
    pub(super) secret: String,
    pub(super) base_url: String,
    pub(super) fetcher: Arc<dyn client_document_fetch::DocumentFetcher>,
    pub(super) cache: Arc<client_document_cache::DocumentCache>,
    seeded: tokio::sync::OnceCell<()>,
}

impl McpOAuth {
    /// Build from the process environment and the sign-in base URL;
    /// `None` keeps the whole feature off (K0).
    pub fn from_process(pool: PgPool, auth_base_url: &str) -> Option<Arc<Self>> {
        Self::from_process_with_fetcher(
            pool,
            auth_base_url,
            Arc::new(client_document_fetch::SafeHttpDocumentFetcher),
        )
    }

    /// As `from_process`, with an injected document fetcher (tests
    /// serve documents from a fake; the permit and cache rules run
    /// around it unchanged).
    pub fn from_process_with_fetcher(
        pool: PgPool,
        auth_base_url: &str,
        fetcher: Arc<dyn client_document_fetch::DocumentFetcher>,
    ) -> Option<Arc<Self>> {
        let resolved = config::resolve(auth_base_url)?;
        Some(Arc::new(Self {
            config: resolved.config,
            pool,
            secret: resolved.secret,
            base_url: resolved.base_url,
            fetcher,
            cache: Arc::new(client_document_cache::DocumentCache::new()),
            seeded: tokio::sync::OnceCell::new(),
        }))
    }

    /// Sign one access token compactly (S2/S3/S4).
    pub async fn sign_access_token(
        &self,
        claims: &Value,
    ) -> Result<String, OAuthFailure> {
        let key = keys::signing_key(&self.pool, &self.secret).await?;
        keys::sign_compact(&key, claims)
    }

    /// The published public keys (S5).
    pub async fn own_keys(&self) -> Result<Vec<Value>, OAuthFailure> {
        keys::own_public_keys(&self.pool, &self.secret).await
    }

    async fn seed_resource(&self) -> Result<(), OAuthFailure> {
        let scopes: Vec<String> = MCP_SCOPES.iter().map(|scope| scope.to_string()).collect();
        rakazo_db::mcp_oauth_clients::ensure_resource(
            &self.pool,
            &self.config.resource,
            "Rakazo MCP",
            &scopes,
        )
        .await
        .map_err(OAuthFailure::from)
    }

    /// Q1: seed once per process before first use (a failed seed is
    /// retried by the next caller), and again when a lookup finds no
    /// row. An existing row is never changed.
    pub(crate) async fn ensure_resource(&self) -> Result<(), OAuthFailure> {
        match self.seeded.get_or_try_init(|| self.seed_resource()).await {
            Ok(()) => Ok(()),
            Err(_) => Err(OAuthFailure::database_unavailable()),
        }
    }

    /// The resource row after seeding (twice-checked, per Q1).
    pub(crate) async fn resource(&self) -> Result<Option<OAuthResourceRow>, OAuthFailure> {
        self.ensure_resource().await?;
        let found = rakazo_db::mcp_oauth_clients::find_resource(&self.pool, &self.config.resource)
            .await
            .map_err(OAuthFailure::from)?;
        if found.is_some() {
            return Ok(found);
        }
        self.seed_resource().await?;
        rakazo_db::mcp_oauth_clients::find_resource(&self.pool, &self.config.resource)
            .await
            .map_err(OAuthFailure::from)
    }
}

/// State for the `/api/auth` MCP routes.
#[derive(Clone)]
pub struct McpAuthState {
    pub mcp: Option<Arc<McpOAuth>>,
    pub store: AuthStore,
}

async fn jwks_handler(State(state): State<McpAuthState>) -> Response {
    let Some(mcp) = &state.mcp else {
        return feature_off_response();
    };
    match mcp.own_keys().await {
        Ok(keys) => Json(serde_json::json!({ "keys": keys })).into_response(),
        Err(failure) => failure.into_response(),
    }
}

/// The mount blocks consent over HTTP in every mode (K2); the real
/// consent step is the `mcpConsent` procedure.
async fn consent_handler() -> Response {
    (
        axum::http::StatusCode::NOT_FOUND,
        Json(serde_json::json!({ "error": "Not available in version 1" })),
    )
        .into_response()
}

/// The `/api/auth` MCP router: registration, JWKS, and the blocked
/// consent path. The sign-in rate counters layer over it (L1).
pub(crate) fn auth_router(
    mcp: Option<Arc<McpOAuth>>,
    store: AuthStore,
    limits: AuthRateLimits,
) -> Router {
    let auth_state = mcp_oauth_auth_state(store.clone(), limits);
    Router::new()
        .route("/oauth2/register", post(register::register_handler))
        .route("/jwks", get(jwks_handler))
        .route("/oauth2/consent", any(consent_handler))
        .route_layer(middleware::from_fn_with_state(
            auth_state,
            check_auth_request_limit,
        ))
        .with_state(McpAuthState { mcp, store })
}
