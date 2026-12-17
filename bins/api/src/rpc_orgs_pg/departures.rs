//! Leaving and removing people (ORG-6 L1/L2/O1-O5):
//! `spaces/members/remove`, `spaces/members/leave`,
//! `organizations/members/remove`. TS sources:
//! `apps/api/src/routes/spaces.ts`,
//! `apps/api/src/routes/organizations.ts`, and the
//! db departure in `space-members.ts`.

use axum::body::Bytes;
use axum::extract::{Extension, State};
use axum::response::Response;
use serde::Deserialize;
use serde_json::json;
use sqlx::Row;

use rakazo_contracts::ids::Id;
use rakazo_contracts::spaces::{SpaceIdInput, SpaceMemberInput};
use rakazo_db::audit_events::{AuditActor, AuditEvent, AuditTarget, record};
use rakazo_db::departures::{Departure, DepartureError, Departing, DepartureKind};
use rakazo_db::organization_members::{self, OrgError};
use rakazo_db::spaces::{self, SpaceError};
use rakazo_db::{change_signals, space_members};

use super::spaces::scoped;
use super::{OrgsPgState, org_error, run_pg, space_error};
use crate::auth_guard::ActorContext;
use crate::departure_effects::{DepartureDeps, after_departure};
use crate::rpc::RpcError;
use crate::rpc_orgs::parse;

fn departure_deps<'a>(state: &'a OrgsPgState) -> DepartureDeps<'a> {
    DepartureDeps {
        pool: &state.pool,
        supervisor: state.supervisor.as_ref(),
    }
}

fn db_error(error: sqlx::Error) -> RpcError {
    space_error(SpaceError::Database(error))
}

fn departure_error(error: DepartureError) -> RpcError {
    match error {
        DepartureError::MemberNotFound => RpcError {
            code: "NOT_FOUND",
            message: "Member not found".into(),
            status: 404,
        },
        DepartureError::OwnerRequired => RpcError {
            code: "FORBIDDEN",
            message: "Only the space owner can do that".into(),
            status: 403,
        },
        DepartureError::CannotRemoveOwner => {
            RpcError::bad_request("The space owner cannot be removed")
        }
        DepartureError::CannotLeaveOwner => RpcError::bad_request(
            "The space owner cannot leave; delete the space instead",
        ),
        DepartureError::AdminRequired => org_error(OrgError::AdminRequired),
        DepartureError::Reactivated => RpcError {
            code: "CONFLICT",
            message: "Account reactivated".into(),
            status: 409,
        },
        DepartureError::Database(error) => db_error(error),
    }
}

async fn run_departure(
    state: &OrgsPgState,
    actor_user_id: &str,
    departed_user_id: &str,
    departure: &Departure,
    space_id: &str,
) {
    after_departure(
        &departure_deps(state),
        space_id,
        actor_user_id,
        departed_user_id,
        departure,
    )
    .await;
}

async fn audit_space_event(
    state: &OrgsPgState,
    kind: &str,
    actor_user_id: &str,
    space_id: &str,
    target_user_id: Option<&str>,
) {
    let mut event = AuditEvent::new(kind, AuditActor::user(actor_user_id));
    event.space_id = Some(space_id.to_owned());
    if let Some(target) = target_user_id {
        event.target = Some(AuditTarget::new("user").with_id(Some(target)));
    }
    record(&state.pool, &event).await;
}

/// L1: the owner removes a member. Pre-checks mirror
/// TS's wrapper (403 first); the transaction rechecks.
pub(super) async fn space_remove_h(
    State(state): State<OrgsPgState>,
    actor: Option<Extension<ActorContext>>,
    body: Bytes,
) -> Response {
    run_pg(&actor, &body, |actor, input| async move {
        let parsed: SpaceMemberInput = parse(&input, "spaces.members.remove")?;
        let user_id = actor.user_id.as_str().to_owned();
        let space_id = parsed.space_id.as_str().to_owned();
        let target_id = parsed.user_id.as_str().to_owned();
        scoped(&state, &user_id, &space_id).await?;
        {
            let mut conn = state.pool.acquire().await.map_err(db_error)?;
            space_members::require_owner(&mut conn, &space_id, &user_id)
                .await
                .map_err(space_error)?;
            let target_role: Option<String> = sqlx::query_scalar(
                r#"SELECT role FROM space_members
                    WHERE "spaceId" = $1 AND "userId" = $2"#,
            )
            .bind(&space_id)
            .bind(&target_id)
            .fetch_optional(&mut *conn)
            .await
            .map_err(db_error)?;
            let Some(target_role) = target_role else {
                return Err(RpcError {
                    code: "NOT_FOUND",
                    message: "Member not found".into(),
                    status: 404,
                });
            };
            if target_id == user_id || rakazo_db::lifecycle_mail::is_owner_role(&target_role) {
                return Err(RpcError::bad_request("The space owner cannot be removed"));
            }
        }
        let departure = rakazo_db::departures::depart(
            &state.pool,
            &Departing {
                space_id: &space_id,
                user_id: &target_id,
                kind: DepartureKind::Removed { by: &user_id },
            },
        )
        .await
        .map_err(departure_error)?;
        audit_space_event(
            &state,
            "space.member.removed",
            &user_id,
            &space_id,
            Some(&target_id),
        )
        .await;
        run_departure(&state, &user_id, &target_id, &departure, &space_id).await;
        Ok(json!({ "ok": true }))
    })
    .await
}

/// L2: the caller leaves the named space and lands in
/// `fallbackSpaceForMember`; nowhere left is a 404 after
/// the departure committed.
pub(super) async fn space_leave_h(
    State(state): State<OrgsPgState>,
    actor: Option<Extension<ActorContext>>,
    body: Bytes,
) -> Response {
    run_pg(&actor, &body, |actor, input| async move {
        let parsed: SpaceIdInput = parse(&input, "spaces.members.leave")?;
        let user_id = actor.user_id.as_str().to_owned();
        let space_id = parsed.space_id.as_str().to_owned();
        let state_row = scoped(&state, &user_id, &space_id).await?;
        if rakazo_db::lifecycle_mail::is_owner_role(&state_row.role) {
            return Err(RpcError::bad_request(
                "The space owner cannot leave; delete the space instead",
            ));
        }
        let departure = rakazo_db::departures::depart(
            &state.pool,
            &Departing {
                space_id: &space_id,
                user_id: &user_id,
                kind: DepartureKind::Left,
            },
        )
        .await
        .map_err(departure_error)?;
        audit_space_event(&state, "space.member.left", &user_id, &space_id, None).await;
        run_departure(&state, &user_id, &user_id, &departure, &space_id).await;
        let mut tx = rakazo_db::system_tx::begin(
            &state.pool,
            "find the next space after leaving",
            rakazo_db::system_tx::Isolation::ReadCommitted,
        )
        .await
        .map_err(db_error)?;
        let fallback = spaces::fallback_space(&mut tx, &user_id, None)
            .await
            .map_err(space_error)?;
        let Some(fallback_id) = fallback else {
            return Err(org_error(OrgError::NotFound));
        };
        Ok(json!({ "ok": true, "activeSpaceId": fallback_id }))
    })
    .await
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct OrganizationRemoveInput {
    organization_id: Id,
    user_id: Id,
}

/// O1-O5: revoke, leave every space (handing ownership
/// over), forget a space-less guest, audit unless they
/// rejoined; the organization hears of it in a finally.
pub(super) async fn org_remove_h(
    State(state): State<OrgsPgState>,
    actor: Option<Extension<ActorContext>>,
    body: Bytes,
) -> Response {
    run_pg(&actor, &body, |actor, input| async move {
        let parsed: OrganizationRemoveInput = parse(&input, "organizations.members.remove")?;
        let organization_id = parsed.organization_id.as_str().to_owned();
        let member_id = parsed.user_id.as_str().to_owned();
        let user_id = actor.user_id.as_str().to_owned();
        organization_members::revoke(&state.pool, &organization_id, &user_id, &member_id)
            .await
            .map_err(org_error)?;
        // The seat count follows once BIL-9 lands
        // (`sync_seats` has no Rust mount yet).
        tracing::warn!(
            organization_id = %organization_id,
            member_id = %member_id,
            "organization seat sync pending BIL-9"
        );
        let outcome = remove_from_spaces(&state, &organization_id, &user_id, &member_id).await;
        change_signals::organization(&state.pool, &organization_id, &[&member_id]);
        outcome?;
        Ok(json!({ "ok": true }))
    })
    .await
}

async fn remove_from_spaces(
    state: &OrgsPgState,
    organization_id: &str,
    caller_id: &str,
    member_id: &str,
) -> Result<(), RpcError> {
    let space_rows = sqlx::query(
        r#"SELECT "spaceId" FROM space_members
            WHERE "organizationId" = $1 AND "userId" = $2
            ORDER BY "createdAt" ASC, id ASC"#,
    )
    .bind(organization_id)
    .bind(member_id)
    .fetch_all(&state.pool)
    .await
    .map_err(db_error)?;
    let mut space_ids: Vec<String> = Vec::with_capacity(space_rows.len());
    for row in &space_rows {
        space_ids.push(row.try_get::<String, _>("spaceId").map_err(db_error)?);
    }
    for space_id in &space_ids {
        match rakazo_db::departures::depart(
            &state.pool,
            &Departing {
                space_id,
                user_id: member_id,
                kind: DepartureKind::OrganizationRemoval { by: caller_id },
            },
        )
        .await
        {
            Ok(departure) => {
                run_departure(state, caller_id, member_id, &departure, space_id).await;
                change_signals::roster(&state.pool, &[space_id], &[caller_id]);
            }
            Err(DepartureError::MemberNotFound) => {}
            Err(error) => return Err(departure_error(error)),
        }
    }
    organization_members::forget_revoked(&state.pool, organization_id, member_id)
        .await
        .map_err(org_error)?;
    let rejoined: bool = sqlx::query_scalar(
        r#"SELECT EXISTS (SELECT 1 FROM member
                          WHERE "organizationId" = $1 AND "userId" = $2)"#,
    )
    .bind(organization_id)
    .bind(member_id)
    .fetch_one(&state.pool)
    .await
    .map_err(db_error)?;
    if !rejoined {
        let mut event =
            AuditEvent::new("organization.member.removed", AuditActor::user(caller_id));
        event.organization_id = Some(organization_id.to_owned());
        event.target = Some(AuditTarget::new("user").with_id(Some(member_id)));
        record(&state.pool, &event).await;
    }
    Ok(())
}
