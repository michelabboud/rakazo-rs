//! Groups archive, restore and remove over Postgres
//! (ORG-10): the three serving procedures of the groups
//! mount, with the TS after-care (stop the cancelled
//! runs' computer work, expire their leases, resume
//! routines, signal templates, delete stored files).
//! The other group procedures stay with ORG-9; in
//! Postgres mode the memory vault router serves no
//! group routes at all (`mount` below). TS source:
//! `apps/api/src/routes/bots.ts` groups block.

use std::sync::Arc;

use axum::body::Bytes;
use axum::extract::{Extension, State};
use axum::middleware;
use axum::response::Response;
use axum::routing::post;
use axum::Router;
use rakazo_contracts::spaces::GroupIdInput;
use rakazo_db::groups::{self, GroupError};
use rakazo_db::run_teardown;
use rakazo_db::space_changes;
use serde_json::{Value, json};
use sqlx::PgPool;

use crate::artifact_storage::LocalArtifactStorage;
use crate::auth_guard::{ActorContext, SignedInGuard, signed_in_guard};
use crate::rpc::RpcError;
use crate::rpc_computer2::ComputerSupervisor;
use crate::rpc_orgs::bad_request;
use crate::rpc_orgs_pg::run_pg;

/// One PG groups mount: the pool, the computer
/// supervisor the stopped runs tear down through, and
/// the object storage the removed groups' files leave.
#[derive(Clone)]
pub struct GroupsPgState {
    pub pool: PgPool,
    pub supervisor: Arc<dyn ComputerSupervisor>,
    pub artifacts: LocalArtifactStorage,
}

impl GroupsPgState {
    pub fn new(
        pool: PgPool,
        supervisor: Arc<dyn ComputerSupervisor>,
        artifacts: LocalArtifactStorage,
    ) -> Self {
        Self {
            pool,
            supervisor,
            artifacts,
        }
    }
}

/// The unguarded mount (the app's own guard layer applies).
pub fn router(pool: PgPool, supervisor: Arc<dyn ComputerSupervisor>) -> Router {
    build_router(
        GroupsPgState::new(pool, supervisor, LocalArtifactStorage::from_env()),
        None,
    )
}

/// The mount with the signed-in guard, for tests.
pub fn router_with_guard(state: GroupsPgState, guard: SignedInGuard) -> Router {
    build_router(state, Some(guard))
}

fn build_router(state: GroupsPgState, guard: Option<SignedInGuard>) -> Router {
    let router = Router::new()
        .route("/rpc/groups/archive", post(archive_h))
        .route("/rpc/groups/restore", post(restore_h))
        .route("/rpc/groups/remove", post(remove_h))
        .with_state(state);
    match guard {
        Some(guard) => router.layer(middleware::from_fn_with_state(guard, signed_in_guard)),
        None => router,
    }
}

/// The app mount: Postgres serves vault without its group
/// routes plus these three procedures; memory mode keeps
/// the seeded vault router whole.
pub fn mount(pool: Option<PgPool>, supervisor: Arc<dyn ComputerSupervisor>) -> Router {
    match pool {
        Some(pool) => crate::rpc_vault2::router_without_groups().merge(router(pool, supervisor)),
        None => crate::rpc_vault2::router(),
    }
}

fn group_id(input: &Value, procedure: &str) -> Result<String, RpcError> {
    let parsed: GroupIdInput = serde_json::from_value(input.clone())
        .map_err(|error| bad_request(format!("{procedure} input is invalid: {error}")))?;
    Ok(parsed.group_id.as_str().to_owned())
}

/// The TS answers for the group errors: `IsolationError`
/// is the 404, `ComputerLimitError` the limit bad-request.
fn group_error(error: GroupError) -> RpcError {
    match error {
        GroupError::NotFound => RpcError {
            code: "NOT_FOUND",
            message: "Resource not found".to_string(),
            status: 404,
        },
        GroupError::ComputerLimit(limit) => {
            bad_request(format!("User computer limit ({limit}) reached"))
        }
        GroupError::Message(message) => {
            tracing::error!(message, "group procedure failed");
            RpcError {
                code: "INTERNAL",
                message: "Internal server error".to_string(),
                status: 500,
            }
        }
        GroupError::Database(error) => {
            tracing::error!(error = %error, "group procedure failed");
            RpcError {
                code: "INTERNAL",
                message: "Internal server error".to_string(),
                status: 500,
            }
        }
    }
}

/// After-commit teardown shared by archive and remove
/// (TS `stopCancelledGroupRuns`): signal and cancel the
/// runs' jobs, tear down their computer work, then expire
/// their leases last. Each step logs and never fails.
async fn stop_and_expire(state: &GroupsPgState, space_id: &str, user_id: &str, work: &rakazo_db::run_teardown::StoppedWork) {
    crate::run_stop::stop_runs(
        &state.pool,
        state.supervisor.as_ref(),
        space_id,
        user_id,
        work,
    )
    .await;
    if let Err(error) = run_teardown::expire_leases(&state.pool, &work.run_ids).await {
        tracing::warn!(error = %error, "group lease expiry failed");
    }
}

async fn archive_h(
    State(state): State<GroupsPgState>,
    actor: Option<Extension<ActorContext>>,
    body: Bytes,
) -> Response {
    run_pg(&actor, &body, |actor, input| async move {
        let group_id = group_id(&input, "groups.archive")?;
        let space_id = actor.space_id.as_str().to_owned();
        let user_id = actor.user_id.as_str().to_owned();
        let work = groups::archive(&state.pool, &space_id, &group_id)
            .await
            .map_err(group_error)?;
        stop_and_expire(&state, &space_id, &user_id, &work).await;
        Ok(json!({ "ok": true }))
    })
    .await
}

async fn restore_h(
    State(state): State<GroupsPgState>,
    actor: Option<Extension<ActorContext>>,
    body: Bytes,
) -> Response {
    run_pg(&actor, &body, |actor, input| async move {
        let group_id = group_id(&input, "groups.restore")?;
        let space_id = actor.space_id.as_str().to_owned();
        let user_id = actor.user_id.as_str().to_owned();
        let members = groups::restore(&state.pool, &space_id, &group_id)
            .await
            .map_err(group_error)?;
        // Its archived bots came back, and so do the
        // routines archiving them turned off (A4).
        groups::resume_routines_after_restore(&state.pool, &user_id, &members)
            .await
            .map_err(group_error)?;
        if groups::any_shared_as_template(&state.pool, &members)
            .await
            .map_err(group_error)?
        {
            space_changes::publish(
                &state.pool,
                space_changes::DEPLOYMENT_MODEL_SCOPE,
                rakazo_contracts::spaces::SpaceChangeKind::BotTemplates,
            )
            .await;
        }
        Ok(json!({ "ok": true }))
    })
    .await
}

async fn remove_h(
    State(state): State<GroupsPgState>,
    actor: Option<Extension<ActorContext>>,
    body: Bytes,
) -> Response {
    run_pg(&actor, &body, |actor, input| async move {
        let group_id = group_id(&input, "groups.remove")?;
        let space_id = actor.space_id.as_str().to_owned();
        let user_id = actor.user_id.as_str().to_owned();
        let removed = groups::remove(&state.pool, &space_id, &group_id)
            .await
            .map_err(group_error)?;
        // After commit, in TS order, each step even if an
        // earlier one failed (R4): stop, purge, files,
        // share-secret forgets. Failures are logged.
        stop_and_expire(&state, &space_id, &user_id, &removed.work).await;
        if let Some(memory) = &removed.memory {
            // Seam: MEM-8 purge_cleared_conversation
            tracing::warn!(
                thread_id = %memory.thread_id,
                generation = memory.generation,
                bots = ?memory.bot_ids,
                "removed group's learned memory purge awaits the MEM-8 seam",
            );
        }
        for storage_key in &removed.artifact_keys {
            state.artifacts.remove_bytes(&space_id, storage_key).await;
        }
        if !removed.share_secrets.is_empty() {
            // Seam: forget the share-secret ciphertexts in
            // the remote secret store (lands with the vault
            // secret store, ORG-16).
            tracing::warn!(
                count = removed.share_secrets.len(),
                "removed group's share-secret forget awaits the secret-store seam",
            );
        }
        Ok(json!({ "ok": true }))
    })
    .await
}
