//! `spaces/rename` and `spaces/members/*` over Postgres
//! (ORG-4): each acts on the named space. `scoped` is
//! the membership-and-pause check (M7) the later space
//! procedures (ORG-5/6/7) reuse; the audit row and the
//! roster signal follow each commit.

use axum::body::Bytes;
use axum::extract::{Extension, State};
use axum::response::Response;
use rakazo_contracts::ids::Id;
use rakazo_contracts::spaces::{IdNameOutput, RenameSpaceInput, SpaceMemberInput};
use rakazo_db::audit_events::{AuditActor, AuditEvent, AuditTarget, record};
use rakazo_db::change_signals;
use rakazo_db::space_members;
use rakazo_db::spaces::{self, SpaceState};
use serde_json::{Value, json};

use crate::auth_guard::ActorContext;
use crate::rpc_orgs::parse;
use crate::rpc_orgs_pg::{OrgsPgState, run_pg, space_error};

fn to_value<T: serde::Serialize>(value: &T) -> Value {
    serde_json::to_value(value).expect("contracts types serialize")
}

/// M7, the route's `asMemberOf`: the caller belongs to
/// the named space and it is not paused, checked in a
/// system transaction before anything else. The state
/// rides along for handlers that need the organization.
pub(crate) async fn scoped(
    state: &OrgsPgState,
    user_id: &str,
    space_id: &str,
) -> Result<SpaceState, crate::rpc::RpcError> {
    let mut conn = state
        .pool
        .acquire()
        .await
        .map_err(|error| space_error(spaces::SpaceError::Database(error)))?;
    spaces::member_scope(&mut conn, space_id, user_id)
        .await
        .map_err(space_error)
}

/// `spaces/rename` (M8, M9): owner-only in the actor's
/// organization; audit and roster signal after commit.
pub(crate) async fn rename_h(
    State(state): State<OrgsPgState>,
    actor: Option<Extension<ActorContext>>,
    body: Bytes,
) -> Response {
    run_pg(&actor, &body, |actor, input| async move {
        let parsed: RenameSpaceInput = parse(&input, "spaces.rename")?;
        let user_id = actor.user_id.as_str().to_owned();
        let space_id = parsed.space_id.clone();
        scoped(&state, &user_id, space_id.as_str()).await?;
        let name = spaces::rename(
            &state.pool,
            actor.space_id.as_str(),
            &user_id,
            space_id.as_str(),
            &parsed.name,
        )
        .await
        .map_err(space_error)?;
        let mut event = AuditEvent::new("space.renamed", AuditActor::user(&user_id));
        event.space_id = Some(space_id.as_str().to_owned());
        event.target = Some(
            AuditTarget::new("space")
                .with_id(Some(space_id.as_str()))
                .with_label(Some(&name)),
        );
        record(&state.pool, &event).await;
        change_signals::roster(&state.pool, &[space_id.as_str()], &[&user_id]);
        Ok(to_value(&IdNameOutput {
            id: space_id,
            name,
        }))
    })
    .await
}

/// `spaces/members/list` (M10-M12).
pub(crate) async fn members_list_h(
    State(state): State<OrgsPgState>,
    actor: Option<Extension<ActorContext>>,
    body: Bytes,
) -> Response {
    run_pg(&actor, &body, |actor, input| async move {
        let parsed: rakazo_contracts::spaces::SpaceIdInput =
            parse(&input, "spaces.members.list")?;
        let user_id = actor.user_id.as_str().to_owned();
        let space_id = parsed.space_id.as_str().to_owned();
        scoped(&state, &user_id, &space_id).await?;
        let listed = space_members::list(&state.pool, &space_id, &user_id)
            .await
            .map_err(space_error)?;
        Ok(to_value(&listed))
    })
    .await
}

/// `spaces/members/add` (M13-M17): audit only when a row
/// was added; the roster signal goes to the space, the
/// caller and the person added (the TS middleware signals
/// every successful add, already-there included).
pub(crate) async fn members_add_h(
    State(state): State<OrgsPgState>,
    actor: Option<Extension<ActorContext>>,
    body: Bytes,
) -> Response {
    run_pg(&actor, &body, |actor, input| async move {
        let parsed: SpaceMemberInput = parse(&input, "spaces.members.add")?;
        let user_id = actor.user_id.as_str().to_owned();
        let space_id = parsed.space_id.clone();
        let member_id: Id = parsed.user_id.clone();
        scoped(&state, &user_id, space_id.as_str()).await?;
        let added = space_members::add(
            &state.pool,
            space_id.as_str(),
            &user_id,
            member_id.as_str(),
        )
        .await
        .map_err(space_error)?;
        if added {
            let mut event =
                AuditEvent::new("space.member.added", AuditActor::user(&user_id));
            event.space_id = Some(space_id.as_str().to_owned());
            event.target =
                Some(AuditTarget::new("user").with_id(Some(member_id.as_str())));
            record(&state.pool, &event).await;
        }
        change_signals::roster(
            &state.pool,
            &[space_id.as_str()],
            &[&user_id, member_id.as_str()],
        );
        Ok(json!({ "ok": true }))
    })
    .await
}
