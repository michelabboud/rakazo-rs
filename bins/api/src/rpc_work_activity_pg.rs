//! Postgres-backed `notifications/followWorkActivity` and
//! `notifications/registerWorkActivityStarts` (MSG-23) over
//! `rakazo_db::work_activity`. The card feature is off until
//! MTG-15 lands its HTTP/2 APNs client: without a provider
//! the support check answers `following: false`, starts
//! answer `{"ok":true}` and store nothing — TS leaves
//! `WorkActivities` undefined in exactly that state. The
//! owner's user id and session id come from the authenticated
//! request, never from the input. After a register the
//! worker follower is signalled on `work-activity:<userId>`.

use std::sync::Arc;

use axum::body::Bytes;
use axum::extract::State;
use axum::http::StatusCode;
use axum::middleware;
use axum::response::{IntoResponse, Response};
use axum::routing::MethodRouter;
use axum::routing::post;
use axum::{Extension, Json, Router};
use chrono::Utc;
use rakazo_contracts::threads_rpc::{FollowWorkActivityInput, RegisterWorkActivityStartsInput};
use serde_json::{Value, json};
use sqlx::PgPool;

use crate::auth_guard::{ActorContext, SignedInGuard, signed_in_guard};
use crate::rpc::RpcError;

/// The PG work-activity store: pool, sealing key, and
/// whether an APNs provider backs the feature.
pub struct PgWorkActivityStore {
    pool: PgPool,
    encryption_key: String,
    supported: bool,
}

impl PgWorkActivityStore {
    /// Builds the store from the environment. No APNs
    /// provider exists until MTG-15, so support stays off.
    pub fn new(pool: PgPool) -> Self {
        let encryption_key = std::env::var("ENCRYPTION_KEY")
            .ok()
            .filter(|value| !value.trim().is_empty())
            .unwrap_or_default();
        Self::with_parts(pool, encryption_key, false)
    }

    /// Builds the store over explicit parts (tests).
    pub fn with_parts(pool: PgPool, encryption_key: String, supported: bool) -> Self {
        Self {
            pool,
            encryption_key,
            supported,
        }
    }

    fn unauthorized() -> RpcError {
        RpcError {
            code: "UNAUTHORIZED",
            message: "Unauthorized".to_owned(),
            status: 401,
        }
    }

    fn bad_input(procedure: &str, problem: &str) -> RpcError {
        RpcError::bad_request(format!("{procedure} input is invalid: {problem}"))
    }

    fn storage(error: rakazo_db::error::DbError) -> RpcError {
        tracing::warn!(error = %error, "work activity storage failed");
        RpcError {
            code: "INTERNAL_SERVER_ERROR",
            message: "Internal error".to_owned(),
            status: 500,
        }
    }

    fn is_work_token(value: &str) -> bool {
        (64..=512).contains(&value.len()) && value.chars().all(|c| c.is_ascii_hexdigit())
    }

    fn session_id(actor: &ActorContext) -> Option<&str> {
        actor
            .session_id
            .as_deref()
            .filter(|session| !session.is_empty())
    }

    async fn follow_work_activity(
        &self,
        actor: &ActorContext,
        input: &Value,
    ) -> Result<Value, RpcError> {
        let Some(session_id) = Self::session_id(actor) else {
            return Err(Self::unauthorized());
        };
        let parsed: FollowWorkActivityInput = serde_json::from_value(input.clone())
            .map_err(|_| Self::bad_input("notifications/followWorkActivity", "token is invalid"))?;
        let Some(token) = parsed.token else {
            // Support check only: nothing stored.
            return Ok(json!({ "following": self.supported }));
        };
        if !Self::is_work_token(&token) {
            return Err(Self::bad_input(
                "notifications/followWorkActivity",
                "token is invalid",
            ));
        }
        if !self.supported {
            return Ok(json!({ "following": false }));
        }
        let user_id = actor.actor.user_id.as_str();
        let registered = rakazo_db::work_activity::register_card(
            &self.pool,
            &self.encryption_key,
            user_id,
            session_id,
            &token,
            Utc::now(),
        )
        .await
        .map_err(Self::storage)?;
        let following = registered.is_some();
        if following {
            rakazo_db::work_activity::publish_work_activity(&self.pool, user_id).await;
        }
        Ok(json!({ "following": following }))
    }

    async fn register_work_activity_starts(
        &self,
        actor: &ActorContext,
        input: &Value,
    ) -> Result<Value, RpcError> {
        let Some(session_id) = Self::session_id(actor) else {
            return Err(Self::unauthorized());
        };
        let parsed: RegisterWorkActivityStartsInput = serde_json::from_value(input.clone())
            .map_err(|_| {
                Self::bad_input(
                    "notifications/registerWorkActivityStarts",
                    "token is invalid",
                )
            })?;
        if !Self::is_work_token(&parsed.token) {
            return Err(Self::bad_input(
                "notifications/registerWorkActivityStarts",
                "token is invalid",
            ));
        }
        if self.supported {
            let user_id = actor.actor.user_id.as_str();
            rakazo_db::work_activity::register_start(
                &self.pool,
                &self.encryption_key,
                user_id,
                session_id,
                &parsed.token,
                Utc::now(),
            )
            .await
            .map_err(Self::storage)?;
            rakazo_db::work_activity::publish_work_activity(&self.pool, user_id).await;
        }
        Ok(json!({ "ok": true }))
    }

    /// End every card of an account about to be deleted (TS
    /// `endUser`): the account area calls this before its
    /// deletion. The api holds no APNs provider (MTG-15), so
    /// rows are dropped here and the worker follower's
    /// `end_cards` sends the ends when a provider exists.
    pub async fn end_all(&self, user_id: &str) -> Result<(), RpcError> {
        let cards = rakazo_db::work_activity::load_cards(&self.pool, user_id)
            .await
            .map_err(Self::storage)?;
        for card in &cards {
            rakazo_db::work_activity::delete_card(&self.pool, &card.token_digest, user_id)
                .await
                .map_err(Self::storage)?;
        }
        Ok(())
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

fn work_procedure_route(procedure: &'static str) -> MethodRouter<Arc<PgWorkActivityStore>> {
    post(
        move |State(store): State<Arc<PgWorkActivityStore>>,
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
                "followWorkActivity" => store.follow_work_activity(&actor, &input).await,
                _ => store.register_work_activity_starts(&actor, &input).await,
            };
            match outcome {
                Ok(output) => Json(json!({ "json": output })).into_response(),
                Err(err) => error_response(err),
            }
        },
    )
}

/// Builds the Postgres-backed work-activity router.
pub fn router_pg(pool: PgPool) -> Router {
    router_with_guard(pool, None)
}

/// Builds the work-activity router with an optional guard.
pub fn router_with_guard(pool: PgPool, guard: Option<SignedInGuard>) -> Router {
    router_with_store(Arc::new(PgWorkActivityStore::new(pool)), guard)
}

/// Builds the work-activity router over a caller-supplied store.
pub fn router_with_store(store: Arc<PgWorkActivityStore>, guard: Option<SignedInGuard>) -> Router {
    let router = Router::new()
        .route(
            "/rpc/notifications/followWorkActivity",
            work_procedure_route("followWorkActivity"),
        )
        .route(
            "/rpc/notifications/registerWorkActivityStarts",
            work_procedure_route("registerWorkActivityStarts"),
        )
        .with_state(store);
    match guard {
        Some(guard) => router.layer(middleware::from_fn_with_state(guard, signed_in_guard)),
        None => router,
    }
}
