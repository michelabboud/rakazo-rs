//! Postgres-backed `models.*` saved paths (MOD-4): credentials list,
//! rename, saveModelSettings, disconnect, and the connect procedure's
//! saved paths. Mounted only with a pool; memory mode keeps the seeded
//! stores in `rpc_rrsm` / `rpc_models2`.

use axum::body::Bytes;
use axum::extract::{Extension, State};
use axum::response::Response;
use axum::routing::post;
use axum::Router;
use sqlx::PgPool;

use crate::auth_guard::{signed_in_guard, ActorContext, SignedInGuard};
use crate::models_pg::connect_saved;
use crate::models_pg::space_catalog;
use crate::models_pg::credential_handlers::{self, ActorIds};
use crate::models_pg::ModelsPgState;
use crate::rpc_orgs_pg::run_pg;

pub fn mount(pool: Option<PgPool>) -> Router {
    match pool {
        Some(pool) => router(ModelsPgState::new(pool)),
        None => Router::new(),
    }
}

pub fn router(state: ModelsPgState) -> Router {
    Router::new()
        .route("/rpc/models/credentials", post(credentials_h))
        .route("/rpc/models/rename", post(rename_h))
        .route("/rpc/models/saveModelSettings", post(save_settings_h))
        .route("/rpc/models/disconnect", post(disconnect_h))
        .route("/rpc/models/connect", post(connect_h))
        .route("/rpc/models/list", post(list_h))
        .route("/rpc/models/forRole", post(for_role_h))
        .with_state(state)
}

pub fn router_with_guard(state: ModelsPgState, guard: SignedInGuard) -> Router {
    router(state).layer(axum::middleware::from_fn_with_state(guard, signed_in_guard))
}

fn actor_ids(actor: &rakazo_contracts::ids::Actor) -> ActorIds {
    ActorIds {
        user_id: actor.user_id.as_str().to_owned(),
        space_id: actor.space_id.as_str().to_owned(),
    }
}

async fn credentials_h(
    State(state): State<ModelsPgState>,
    actor: Option<Extension<ActorContext>>,
    body: Bytes,
) -> Response {
    run_pg(&actor, &body, |actor, _input| async move {
        credential_handlers::credentials(&state, &actor_ids(&actor)).await
    })
    .await
}

async fn rename_h(
    State(state): State<ModelsPgState>,
    actor: Option<Extension<ActorContext>>,
    body: Bytes,
) -> Response {
    run_pg(&actor, &body, |actor, input| async move {
        credential_handlers::rename(&state, &actor_ids(&actor), &input).await
    })
    .await
}

async fn save_settings_h(
    State(state): State<ModelsPgState>,
    actor: Option<Extension<ActorContext>>,
    body: Bytes,
) -> Response {
    run_pg(&actor, &body, |actor, input| async move {
        credential_handlers::save_model_settings(&state, &actor_ids(&actor), &input).await
    })
    .await
}

async fn disconnect_h(
    State(state): State<ModelsPgState>,
    actor: Option<Extension<ActorContext>>,
    body: Bytes,
) -> Response {
    run_pg(&actor, &body, |actor, input| async move {
        credential_handlers::disconnect(&state, &actor_ids(&actor), &input).await
    })
    .await
}

async fn list_h(
    State(state): State<ModelsPgState>,
    actor: Option<Extension<ActorContext>>,
    body: Bytes,
) -> Response {
    run_pg(&actor, &body, |actor, _input| async move {
        let entries = space_catalog::catalog(
            state,
            actor_ids(&actor),
            rakazo_contracts::models::ModelRole::Main,
            false,
        )
        .await?;
        Ok(serde_json::to_value(entries).unwrap_or(serde_json::Value::Null))
    })
    .await
}

async fn for_role_h(
    State(state): State<ModelsPgState>,
    actor: Option<Extension<ActorContext>>,
    body: Bytes,
) -> Response {
    run_pg(&actor, &body, |actor, input| async move {
        let parsed: rakazo_contracts::models::ForRoleInput =
            crate::models_pg::parse(&input, "models.forRole")?;
        let entries = space_catalog::catalog(
            state,
            actor_ids(&actor),
            parsed.role,
            true,
        )
        .await?;
        Ok(serde_json::to_value(entries).unwrap_or(serde_json::Value::Null))
    })
    .await
}

async fn connect_h(
    State(state): State<ModelsPgState>,
    actor: Option<Extension<ActorContext>>,
    body: Bytes,
) -> Response {
    run_pg(&actor, &body, |actor, input| async move {
        connect_saved::connect(&state, &actor_ids(&actor), &input).await
    })
    .await
}
