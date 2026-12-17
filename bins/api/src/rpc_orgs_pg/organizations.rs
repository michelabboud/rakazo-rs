//! The seven organization procedures over Postgres
//! (ORG-2): list, create, rename, members list, setRole,
//! and the two allowed-domain changes. TS source:
//! `apps/api/src/routes/organizations.ts`; the database
//! work is `rakazo_db::{organizations, organization_members}`.

use axum::body::Bytes;
use axum::extract::{Extension, State};
use axum::response::Response;
use rakazo_contracts::ids::Id;
use rakazo_contracts::spaces::{
    AllowedDomainInput, AllowedDomainsOutput, OrganizationIdInput, RenameOrganizationInput,
    SetOrganizationRoleInput,
};
use rakazo_db::audit_events::{AuditActor, AuditEvent, AuditTarget, record};
use rakazo_db::organization_members::{self, OrgError};
use serde::Deserialize;
use serde_json::Value;

use super::{OrgsPgState, org_error, run_pg};
use crate::auth_guard::ActorContext;
use crate::auth_home_pg::home_master_keys;
use crate::names::readable;
use crate::rpc::RpcError;
use crate::rpc_orgs::{bad_request, parse};

#[derive(Deserialize)]
struct CreateInput {
    name: String,
}

fn id_of(value: &str) -> Id {
    Id::new(value.to_owned()).unwrap_or_else(|_| Id::new("unknown").expect("non-empty"))
}

fn invalid_name() -> RpcError {
    bad_request("Organization name must be readable and between 1 and 60 characters")
}

fn to_value<T: serde::Serialize>(value: &T) -> Value {
    serde_json::to_value(value).expect("contracts types serialize")
}

async fn audit_created(state: &OrgsPgState, actor_id: &str, org_id: &str, name: &str) {
    let mut event = AuditEvent::new("organization.created", AuditActor::user(actor_id));
    event.organization_id = Some(org_id.to_owned());
    event.target = Some(
        AuditTarget::new("organization")
            .with_id(Some(org_id))
            .with_label(Some(name)),
    );
    record(&state.pool, &event).await;
}

async fn audit_renamed(state: &OrgsPgState, actor_id: &str, org_id: &str, name: &str) {
    let mut event = AuditEvent::new("organization.renamed", AuditActor::user(actor_id));
    event.organization_id = Some(org_id.to_owned());
    event.target = Some(
        AuditTarget::new("organization")
            .with_id(Some(org_id))
            .with_label(Some(name)),
    );
    record(&state.pool, &event).await;
}

/// `organizations/list` (B1): the first answer every app
/// start waits for, over one snapshot.
pub(crate) async fn list_h(
    State(state): State<OrgsPgState>,
    actor: Option<Extension<ActorContext>>,
    body: Bytes,
) -> Response {
    run_pg(&actor, &body, |actor, _input| async move {
        let listed = state
            .organizations
            .list(actor.user_id.as_str(), actor.space_id.as_str())
            .await
            .map_err(org_error)?;
        Ok(to_value(&listed))
    })
    .await
}

/// `organizations/create` (B10-B12): readable name, at
/// most ten live owned organizations, then the audit row.
pub(crate) async fn create_h(
    State(state): State<OrgsPgState>,
    actor: Option<Extension<ActorContext>>,
    body: Bytes,
) -> Response {
    run_pg(&actor, &body, |actor, input| async move {
        let parsed: CreateInput = parse(&input, "organizations.create")?;
        let name = readable(&parsed.name).ok_or_else(invalid_name)?;
        let user_id = actor.user_id.as_str().to_owned();
        let masters = home_master_keys(|name| std::env::var_os(name))
            .map_err(|error| org_error(OrgError::Database(error)))?;
        let (org_id, stored_name) = state
            .organizations
            .create(&user_id, &name, masters.as_deref())
            .await
            .map_err(org_error)?;
        audit_created(&state, &user_id, &org_id, &stored_name).await;
        Ok(serde_json::json!({ "id": id_of(&org_id), "name": stored_name }))
    })
    .await
}

/// `organizations/rename` (B13): only an owner of a live
/// organization renames it.
pub(crate) async fn rename_h(
    State(state): State<OrgsPgState>,
    actor: Option<Extension<ActorContext>>,
    body: Bytes,
) -> Response {
    run_pg(&actor, &body, |actor, input| async move {
        let parsed: RenameOrganizationInput = parse(&input, "organizations.rename")?;
        let name = readable(&parsed.name).ok_or_else(invalid_name)?;
        let user_id = actor.user_id.as_str().to_owned();
        let org_id = parsed.organization_id.as_str().to_owned();
        state
            .organizations
            .rename(&user_id, &org_id, &name)
            .await
            .map_err(org_error)?;
        audit_renamed(&state, &user_id, &org_id, &name).await;
        Ok(serde_json::json!({ "id": id_of(&org_id), "name": name }))
    })
    .await
}

/// `organizations/members/list` (B14-B17): invitation
/// links are built here from the configured web origin.
pub(crate) async fn members_list_h(
    State(state): State<OrgsPgState>,
    actor: Option<Extension<ActorContext>>,
    body: Bytes,
) -> Response {
    run_pg(&actor, &body, |actor, input| async move {
        let parsed: OrganizationIdInput = parse(&input, "organizations.members.list")?;
        let mut listed = organization_members::list(
            &state.pool,
            parsed.organization_id.as_str(),
            actor.user_id.as_str(),
        )
        .await
        .map_err(org_error)?;
        let origin = state.web_origin.trim_end_matches('/');
        for invitation in &mut listed.invitations {
            invitation.url = format!("{origin}/join/{}", invitation.id.as_str());
        }
        Ok(to_value(&listed))
    })
    .await
}

/// `organizations/members/setRole` (B18-B21): the audit
/// row and the organization signal follow the commit.
pub(crate) async fn members_set_role_h(
    State(state): State<OrgsPgState>,
    actor: Option<Extension<ActorContext>>,
    body: Bytes,
) -> Response {
    run_pg(&actor, &body, |actor, input| async move {
        let parsed: SetOrganizationRoleInput = parse(&input, "organizations.members.setRole")?;
        let user_id = actor.user_id.as_str().to_owned();
        let org_id = parsed.organization_id.as_str().to_owned();
        let member_id = parsed.user_id.as_str().to_owned();
        organization_members::set_role(&state.pool, &org_id, &user_id, &member_id, parsed.role)
            .await
            .map_err(org_error)?;
        let mut event = AuditEvent::new(
            "organization.member.role_changed",
            AuditActor::user(&user_id),
        );
        event.organization_id = Some(org_id.clone());
        event.target = Some(
            AuditTarget::new("user")
                .with_id(Some(&member_id))
                .with_label(Some(match parsed.role {
                    rakazo_contracts::spaces::OrganizationRoleNonOwner::Admin => "admin",
                    rakazo_contracts::spaces::OrganizationRoleNonOwner::Member => "member",
                })),
        );
        record(&state.pool, &event).await;
        rakazo_db::change_signals::organization_now(&state.pool, &org_id, &[]).await;
        Ok(serde_json::json!({ "ok": true }))
    })
    .await
}

async fn change_domain(
    state: &OrgsPgState,
    actor: rakazo_contracts::ids::Actor,
    input: Value,
    procedure: &str,
    add: bool,
) -> Result<Value, RpcError> {
    let parsed: AllowedDomainInput = parse(&input, procedure)?;
    let (domains, changed) = organization_members::change_domain(
        &state.pool,
        parsed.organization_id.as_str(),
        actor.user_id.as_str(),
        &parsed.domain,
        add,
    )
    .await
    .map_err(org_error)?;
    if changed {
        rakazo_db::change_signals::organization_now(
            &state.pool,
            parsed.organization_id.as_str(),
            &[],
        )
        .await;
    }
    Ok(to_value(&AllowedDomainsOutput {
        allowed_domains: domains,
    }))
}

/// `organizations/members/addAllowedDomain` (B22-B25).
pub(crate) async fn add_domain_h(
    State(state): State<OrgsPgState>,
    actor: Option<Extension<ActorContext>>,
    body: Bytes,
) -> Response {
    run_pg(&actor, &body, |actor, input| async move {
        change_domain(
            &state,
            actor,
            input,
            "organizations.members.addAllowedDomain",
            true,
        )
        .await
    })
    .await
}

/// `organizations/members/removeAllowedDomain` (B22-B25).
pub(crate) async fn remove_domain_h(
    State(state): State<OrgsPgState>,
    actor: Option<Extension<ActorContext>>,
    body: Bytes,
) -> Response {
    run_pg(&actor, &body, |actor, input| async move {
        change_domain(
            &state,
            actor,
            input,
            "organizations.members.removeAllowedDomain",
            false,
        )
        .await
    })
    .await
}
