//! Postgres-backed `notifications/registerPush` and
//! `notifications/unregisterPush` (MSG-21) over
//! `rakazo_db::push_registrations`. The owner's user id
//! and session id come from the authenticated request,
//! never from the input.

use std::sync::Arc;

use axum::body::Bytes;
use axum::extract::State;
use axum::http::StatusCode;
use axum::middleware;
use axum::response::{IntoResponse, Response};
use axum::routing::MethodRouter;
use axum::routing::post;
use axum::{Extension, Json, Router};
use rakazo_contracts::threads_rpc::RegisterPushInput;
use rakazo_db::push_registrations::{RegisterError, end_session, register, remove};
use serde_json::{Value, json};
use sqlx::PgPool;

use crate::auth_guard::{ActorContext, SignedInGuard, signed_in_guard};
use crate::rpc::RpcError;

/// The PG push store: pool plus the secret-sealing key.
pub struct PgPushStore {
    pool: PgPool,
    encryption_key: String,
}

impl PgPushStore {
    /// Builds the store with the `ENCRYPTION_KEY` from the
    /// environment (TS `env.encryptionKey`).
    pub fn new(pool: PgPool) -> Self {
        let encryption_key = std::env::var("ENCRYPTION_KEY")
            .ok()
            .filter(|value| !value.trim().is_empty())
            .unwrap_or_default();
        Self::with_parts(pool, encryption_key)
    }

    /// Builds the store over explicit parts (tests).
    pub fn with_parts(pool: PgPool, encryption_key: String) -> Self {
        Self {
            pool,
            encryption_key,
        }
    }

    fn unauthorized() -> RpcError {
        RpcError {
            code: "UNAUTHORIZED",
            message: "Unauthorized".to_owned(),
            status: 401,
        }
    }

    fn bad_input(problem: &str) -> RpcError {
        RpcError::bad_request(format!(
            "notifications/registerPush input is invalid: {problem}"
        ))
    }

    fn storage(error: rakazo_db::error::DbError) -> RpcError {
        tracing::warn!(error = %error, "push registration storage failed");
        RpcError {
            code: "INTERNAL_SERVER_ERROR",
            message: "Internal error".to_owned(),
            status: 500,
        }
    }

    async fn register_push(&self, actor: &ActorContext, input: &Value) -> Result<Value, RpcError> {
        let session_id = actor.session_id.as_deref().filter(|s| !s.is_empty());
        let Some(session_id) = session_id else {
            return Err(Self::unauthorized());
        };
        let parsed: RegisterPushInput = serde_json::from_value(input.clone())
            .map_err(|_| Self::bad_input("token is invalid"))?;
        let count = parsed.token.chars().count();
        if !(8..=512).contains(&count) || parsed.token.chars().any(char::is_whitespace) {
            return Err(Self::bad_input("token is invalid"));
        }
        let android_sender = match parsed.presentation.as_deref() {
            None => false,
            Some("android_sender") => true,
            Some(_) => return Err(Self::bad_input("presentation is invalid")),
        };
        register(
            &self.pool,
            &self.encryption_key,
            actor.actor.user_id.as_str(),
            session_id,
            &parsed.token,
            android_sender,
        )
        .await
        .map_err(|error| match error {
            RegisterError::SessionEnded => Self::unauthorized(),
            RegisterError::Database(inner) => Self::storage(inner),
        })?;
        Ok(json!({ "ok": true }))
    }

    async fn unregister_push(&self, actor: &ActorContext) -> Result<Value, RpcError> {
        let user_id = actor.actor.user_id.as_str();
        match actor.session_id.as_deref().filter(|s| !s.is_empty()) {
            Some(session_id) => {
                end_session(&self.pool, user_id, session_id, None)
                    .await
                    .map_err(Self::storage)?;
                // MSG-23 E8: this session's live status cards
                // end with it; the follower ends them on the
                // phone through its usual retries.
                rakazo_db::work_activity::session_ended(&self.pool, user_id, session_id)
                    .await
                    .map_err(Self::storage)?;
                rakazo_db::work_activity::publish_work_activity(&self.pool, user_id).await;
            }
            None => {
                remove(&self.pool, user_id, None)
                    .await
                    .map_err(Self::storage)?;
            }
        }
        Ok(json!({ "ok": true }))
    }
}

fn error_response(err: RpcError) -> Response {
    let status = StatusCode::from_u16(err.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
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

fn push_procedure_route(procedure: &'static str) -> MethodRouter<Arc<PgPushStore>> {
    post(
        move |State(store): State<Arc<PgPushStore>>,
              actor: Option<Extension<ActorContext>>,
              body: Bytes| async move {
            let Some(Extension(actor)) = actor else {
                return error_response(RpcError::unauthorized());
            };
            let input: Value = if body.is_empty() {
                Value::Null
            } else {
                match serde_json::from_slice::<Value>(&body) {
                    Ok(value) => value.get("json").cloned().unwrap_or(value),
                    Err(err) => {
                        return error_response(RpcError::bad_request(format!(
                            "Request body is not valid JSON: {err}"
                        )));
                    }
                }
            };
            let outcome = match procedure {
                "registerPush" => store.register_push(&actor, &input).await,
                _ => store.unregister_push(&actor).await,
            };
            match outcome {
                Ok(output) => Json(json!({ "json": output })).into_response(),
                Err(err) => error_response(err),
            }
        },
    )
}

/// Builds the Postgres-backed push router.
pub fn router_pg(pool: PgPool) -> Router {
    router_with_guard(pool, None)
}

/// Builds the push router with an optional guard.
pub fn router_with_guard(pool: PgPool, guard: Option<SignedInGuard>) -> Router {
    router_with_store(Arc::new(PgPushStore::new(pool)), guard)
}

/// Builds the push router over a caller-supplied store.
pub fn router_with_store(store: Arc<PgPushStore>, guard: Option<SignedInGuard>) -> Router {
    let router = Router::new()
        .route(
            "/rpc/notifications/registerPush",
            push_procedure_route("registerPush"),
        )
        .route(
            "/rpc/notifications/unregisterPush",
            push_procedure_route("unregisterPush"),
        )
        .with_state(store);
    match guard {
        Some(guard) => router.layer(middleware::from_fn_with_state(guard, signed_in_guard)),
        None => router,
    }
}
