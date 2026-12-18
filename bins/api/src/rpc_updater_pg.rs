//! TOOL-60: `updater.status`, `updater.check` and `updater.apply`
//! in Postgres mode. The sidecar calls live in
//! [`crate::updater_client`]; this mount adds the administrator
//! check (TS `updater-routes.ts`: `requireAdmin` before the sidecar
//! is called). The admin roster is `RAKAZO_ADMIN_EMAILS` matched
//! against the session actor's email, the same read the other PG
//! twins use (`PgBots2Store::is_admin`).

use axum::body::Bytes;
use axum::extract::{Extension, State};
use axum::middleware;
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use axum::{Json, Router};
use serde_json::json;
use sqlx::PgPool;

use crate::auth_guard::{ActorContext, SignedInGuard, signed_in_guard};
use crate::rpc::RpcError;
use crate::rpc_bots2::pg_admin_emails;
use crate::updater_client::UpdaterClient;

/// The PG updater mount state: the sidecar client and the admin
/// roster (`RAKAZO_ADMIN_EMAILS`, lowercased).
#[derive(Clone)]
pub struct UpdaterPgState {
    pub client: UpdaterClient,
    pub admin_emails: Vec<String>,
}

impl UpdaterPgState {
    /// Process-env state (the app mount): the env-backed client
    /// and the env admin roster.
    pub fn from_env() -> Self {
        Self {
            client: UpdaterClient::default(),
            admin_emails: pg_admin_emails(),
        }
    }

    /// TS `isAdmin` over the session identity: the roster must be
    /// non-empty and list the actor's email.
    fn is_admin(&self, actor: &rakazo_contracts::ids::Actor) -> bool {
        let email = actor.email.to_lowercase();
        self.admin_emails.iter().any(|admin| admin == &email)
    }
}

/// The unguarded mount (the app's own guard layer applies).
pub fn router(state: UpdaterPgState) -> Router {
    build_router(state, None)
}

/// The mount with the signed-in guard, for tests.
pub fn router_with_guard(state: UpdaterPgState, guard: SignedInGuard) -> Router {
    build_router(state, Some(guard))
}

fn build_router(state: UpdaterPgState, guard: Option<SignedInGuard>) -> Router {
    let router = Router::new()
        .route("/rpc/updater/status", post(updater_status))
        .route("/rpc/updater/check", post(updater_check))
        .route("/rpc/updater/apply", post(updater_apply))
        .with_state(state);
    match guard {
        Some(guard) => router.layer(middleware::from_fn_with_state(guard, signed_in_guard)),
        None => router,
    }
}

/// The app mount: Postgres serves the three procedures here (the
/// memory router excludes them there); memory mode mounts nothing.
/// The pool is only the mode signal — the dispatch reads no tables.
pub fn mount(pool: Option<PgPool>) -> Router {
    match pool {
        Some(_) => router(UpdaterPgState::from_env()),
        None => Router::new(),
    }
}

fn unauthorized() -> RpcError {
    RpcError {
        code: "UNAUTHORIZED",
        message: "Unauthorized".into(),
        status: 401,
    }
}

fn require_actor(actor: &Option<Extension<ActorContext>>) -> Result<ActorContext, RpcError> {
    actor
        .as_ref()
        .map(|Extension(ctx)| ctx.clone())
        .ok_or_else(unauthorized)
}

/// TS `requireAdmin`: administrators only, checked before the
/// sidecar is called.
fn require_admin(state: &UpdaterPgState, ctx: &ActorContext) -> Result<(), RpcError> {
    if state.is_admin(&ctx.actor) {
        Ok(())
    } else {
        Err(RpcError::forbidden("Admins only"))
    }
}

fn respond<T: serde::Serialize>(output: T) -> Result<Response, RpcError> {
    let value = serde_json::to_value(output)
        .map_err(|err| RpcError::bad_request(format!("output is not serializable: {err}")))?;
    Ok(Json(json!({ "json": value })).into_response())
}

fn error_response(err: RpcError) -> Response {
    let status = axum::http::StatusCode::from_u16(err.status)
        .unwrap_or(axum::http::StatusCode::INTERNAL_SERVER_ERROR);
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

async fn updater_status(
    State(state): State<UpdaterPgState>,
    actor: Option<Extension<ActorContext>>,
    _body: Bytes,
) -> Response {
    let ctx = match require_actor(&actor) {
        Ok(ctx) => ctx,
        Err(error) => return error_response(error),
    };
    if let Err(error) = require_admin(&state, &ctx) {
        return error_response(error);
    }
    match respond(state.client.status().await) {
        Ok(response) => response,
        Err(error) => error_response(error),
    }
}

async fn updater_check(
    State(state): State<UpdaterPgState>,
    actor: Option<Extension<ActorContext>>,
    _body: Bytes,
) -> Response {
    let ctx = match require_actor(&actor) {
        Ok(ctx) => ctx,
        Err(error) => return error_response(error),
    };
    if let Err(error) = require_admin(&state, &ctx) {
        return error_response(error);
    }
    match state.client.check().await {
        Ok(value) => match respond(value) {
            Ok(response) => response,
            Err(error) => error_response(error),
        },
        Err(error) => error_response(error),
    }
}

async fn updater_apply(
    State(state): State<UpdaterPgState>,
    actor: Option<Extension<ActorContext>>,
    _body: Bytes,
) -> Response {
    let ctx = match require_actor(&actor) {
        Ok(ctx) => ctx,
        Err(error) => return error_response(error),
    };
    if let Err(error) = require_admin(&state, &ctx) {
        return error_response(error);
    }
    match state.client.apply().await {
        Ok(value) => match respond(value) {
            Ok(response) => response,
            Err(error) => error_response(error),
        },
        Err(error) => error_response(error),
    }
}
