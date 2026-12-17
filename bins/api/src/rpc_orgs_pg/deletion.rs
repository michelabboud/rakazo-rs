//! Deleting a space (ORG-7): `spaces/remove`. TS
//! source: `apps/api/src/routes/spaces.ts` (the remove
//! procedure) over `space-deletion.ts`.

use axum::body::Bytes;
use axum::extract::{Extension, State};
use axum::response::Response;
use serde_json::json;

use rakazo_contracts::spaces::SpaceIdInput;
use rakazo_db::audit_events::{AuditActor, AuditEvent, AuditTarget, record};
use rakazo_db::change_signals;
use rakazo_db::space_deletion::SpaceDeletionError;

use super::spaces::scoped;
use super::{OrgsPgState, run_pg};
use crate::auth_guard::ActorContext;
use crate::rpc::RpcError;
use crate::rpc_orgs::parse;
use crate::space_deletion::{DeleteSpaceFailure, SpaceDeletionDeps, delete_space};

fn deletion_error(error: DeleteSpaceFailure) -> RpcError {
    match error {
        DeleteSpaceFailure::Calendar => RpcError {
            code: "SERVICE_UNAVAILABLE",
            message: "Disconnect meeting calendars before deleting.".to_owned(),
            status: 503,
        },
        DeleteSpaceFailure::Teardown(message) => RpcError {
            code: "INTERNAL_SERVER_ERROR",
            message,
            status: 500,
        },
        DeleteSpaceFailure::Space(inner) => match inner {
            SpaceDeletionError::Isolation => RpcError {
                code: "NOT_FOUND",
                message: "Resource not found".to_owned(),
                status: 404,
            },
            SpaceDeletionError::NotFound => RpcError {
                code: "NOT_FOUND",
                message: "Space not found".to_owned(),
                status: 404,
            },
            SpaceDeletionError::NotOwner => RpcError {
                code: "FORBIDDEN",
                message: "Only the space owner can delete it".to_owned(),
                status: 403,
            },
            SpaceDeletionError::DefaultSpace => {
                RpcError::bad_request("The default space cannot be deleted")
            }
            SpaceDeletionError::LastSpace => {
                RpcError::bad_request("The last remaining space cannot be deleted")
            }
            SpaceDeletionError::InProgress => RpcError {
                code: "CONFLICT",
                message: "Space deletion is already in progress".to_owned(),
                status: 409,
            },
            SpaceDeletionError::Database(error) => RpcError {
                code: "INTERNAL_SERVER_ERROR",
                message: error.to_string(),
                status: 500,
            },
        },
    }
}

/// `spaces/remove`: acts on the space being deleted,
/// not the current one, so its teardown sees that
/// space's rows. Ownership is checked inside. The
/// audit row carries the organization and name read
/// before the space went (D12).
pub(super) async fn remove_h(
    State(state): State<OrgsPgState>,
    actor: Option<Extension<ActorContext>>,
    body: Bytes,
) -> Response {
    run_pg(&actor, &body, |actor, input| async move {
        let parsed: SpaceIdInput = parse(&input, "spaces.remove")?;
        let user_id = actor.user_id.as_str().to_owned();
        let space_id = parsed.space_id.as_str().to_owned();
        let current_space_id = actor.space_id.as_str().to_owned();
        scoped(&state, &user_id, &space_id).await?;
        let org_name = rakazo_db::space_deletion::space_org_name(&state.pool, &space_id)
            .await
            .map_err(|error| match error {
                SpaceDeletionError::Database(inner) => RpcError {
                    code: "INTERNAL_SERVER_ERROR",
                    message: inner.to_string(),
                    status: 500,
                },
                other => deletion_error(DeleteSpaceFailure::Space(other)),
            })?;
        let deps = SpaceDeletionDeps {
            pool: &state.pool,
            supervisor: state.supervisor.as_ref(),
        };
        let active_space_id = delete_space(&deps, &user_id, &current_space_id, &space_id)
            .await
            .map_err(deletion_error)?;
        if let Some((organization_id, space_name)) = org_name {
            let mut event = AuditEvent::new("space.deleted", AuditActor::user(&user_id));
            event.space_id = Some(space_id.clone());
            event.organization_id = Some(organization_id);
            event.space_name = Some(space_name.clone());
            event.target = Some(
                AuditTarget::new("space")
                    .with_id(Some(&space_id))
                    .with_label(Some(&space_name)),
            );
            record(&state.pool, &event).await;
        }
        change_signals::roster(&state.pool, &[&space_id], &[&user_id]);
        Ok(json!({ "ok": true, "activeSpaceId": active_space_id }))
    })
    .await
}
