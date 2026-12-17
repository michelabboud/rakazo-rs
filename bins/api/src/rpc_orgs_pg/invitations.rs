//! `organizations/invitations.*` over Postgres (ORG-3):
//! create, cancel, preview and accept. The audit row and
//! the organization signal follow each commit; the
//! invitation email goes out last and its failure only
//! turns `emailed` false.

use axum::body::Bytes;
use axum::extract::{Extension, State};
use axum::response::Response;
use rakazo_contracts::spaces::{
    InvitationIdInput, OrganizationInviteCreateInput, OrganizationInviteCreateOutput,
    OrganizationInvitationInput, OrganizationInvitationPreview,
};
use rakazo_db::audit_events::{AuditActor, AuditEvent, AuditTarget, record};
use rakazo_db::change_signals;
use rakazo_db::organization_invitations::{self, InviteError};
use serde_json::{Value, json};

use crate::auth_guard::ActorContext;
use crate::auth_home_pg::home_master_keys;
use crate::invitation_mail;
use crate::rpc_orgs::{bad_request, parse, valid_email};
use crate::rpc_orgs_pg::{OrgsPgState, invite_error, run_pg};

fn to_value<T: serde::Serialize>(value: &T) -> Value {
    serde_json::to_value(value).expect("contracts types serialize")
}

async fn audit_invitation(
    state: &OrgsPgState,
    action: &'static str,
    actor_id: &str,
    org_id: &str,
    invitation_id: &str,
) {
    let mut event = AuditEvent::new(action, AuditActor::user(actor_id));
    event.organization_id = Some(org_id.to_owned());
    event.target = Some(AuditTarget::new("invitation").with_id(Some(invitation_id)));
    record(&state.pool, &event).await;
}

/// `organizations/invitations/create` (I1-I13): the audit
/// row and signal only for a newly created invitation,
/// then the email when one will go out.
pub(crate) async fn create_h(
    State(state): State<OrgsPgState>,
    actor: Option<Extension<ActorContext>>,
    body: Bytes,
) -> Response {
    run_pg(&actor, &body, |actor, input| async move {
        let parsed: OrganizationInviteCreateInput =
            parse(&input, "organizations.invitations.create")?;
        // The contract's address shape (at most 254
        // characters), normalized as TS stores it.
        let email = valid_email(&parsed.email)
            .filter(|_| parsed.email.chars().count() <= 254)
            .ok_or_else(|| {
                bad_request("organizations.invitations.create input is invalid: email")
            })?;
        let user_id = actor.user_id.as_str().to_owned();
        let org_id = parsed.organization_id.as_str().to_owned();
        let created = organization_invitations::create(
            &state.pool,
            &org_id,
            &user_id,
            &email,
            state.sends_email,
            state.auth_secret.as_bytes(),
        )
        .await
        .map_err(invite_error)?;
        let url = format!("{}/join/{}", state.web_origin, created.id);
        if created.created {
            audit_invitation(
                &state,
                "organization.invitation.created",
                &user_id,
                &org_id,
                &created.id,
            )
            .await;
            change_signals::organization_now(&state.pool, &org_id, &[]).await;
        }
        let emailed = created.send
            && invitation_mail::deliver(
                &state.mail,
                invitation_mail::organization_invitation(
                    &created.email,
                    &created.organization_name,
                    &created.inviter_name,
                    &url,
                ),
            )
            .await;
        Ok(to_value(&OrganizationInviteCreateOutput { url, emailed }))
    })
    .await
}

/// `organizations/invitations/cancel` (I15): audit and
/// signal only when a pending invitation was canceled;
/// always `{ok: true}`.
pub(crate) async fn cancel_h(
    State(state): State<OrgsPgState>,
    actor: Option<Extension<ActorContext>>,
    body: Bytes,
) -> Response {
    run_pg(&actor, &body, |actor, input| async move {
        let parsed: OrganizationInvitationInput =
            parse(&input, "organizations.invitations.cancel")?;
        let user_id = actor.user_id.as_str().to_owned();
        let org_id = parsed.organization_id.as_str().to_owned();
        let invitation_id = parsed.invitation_id.as_str().to_owned();
        let cancelled = organization_invitations::cancel(
            &state.pool,
            &org_id,
            &user_id,
            &invitation_id,
        )
        .await
        .map_err(invite_error)?;
        if cancelled {
            audit_invitation(
                &state,
                "organization.invitation.cancelled",
                &user_id,
                &org_id,
                &invitation_id,
            )
            .await;
            change_signals::organization_now(&state.pool, &org_id, &[]).await;
        }
        Ok(json!({ "ok": true }))
    })
    .await
}

/// `organizations/invitations/preview` (I20): the names
/// the invitee sees before joining.
pub(crate) async fn preview_h(
    State(state): State<OrgsPgState>,
    actor: Option<Extension<ActorContext>>,
    body: Bytes,
) -> Response {
    run_pg(&actor, &body, |actor, input| async move {
        let parsed: InvitationIdInput = parse(&input, "organizations.invitations.preview")?;
        let user_id = actor.user_id.as_str().to_owned();
        let invitation_id = parsed.invitation_id.as_str().to_owned();
        let preview = organization_invitations::preview(
            &state.pool,
            &invitation_id,
            &user_id,
            state.sends_email,
        )
        .await
        .map_err(invite_error)?;
        Ok(to_value(&OrganizationInvitationPreview {
            organization_name: preview.organization_name,
            inviter_name: preview.inviter_name,
        }))
    })
    .await
}

/// `organizations/invitations/accept` (I26): the joined
/// audit row, the organization signal (the caller among
/// those signalled), then the landing space.
pub(crate) async fn accept_h(
    State(state): State<OrgsPgState>,
    actor: Option<Extension<ActorContext>>,
    body: Bytes,
) -> Response {
    run_pg(&actor, &body, |actor, input| async move {
        let parsed: InvitationIdInput = parse(&input, "organizations.invitations.accept")?;
        let user_id = actor.user_id.as_str().to_owned();
        let invitation_id = parsed.invitation_id.as_str().to_owned();
        let masters = home_master_keys(|name| std::env::var_os(name))
            .map_err(|error| invite_error(InviteError::Database(error)))?;
        let joined = organization_invitations::accept(
            &state.pool,
            &invitation_id,
            &user_id,
            state.sends_email,
            masters.as_deref(),
        )
        .await
        .map_err(invite_error)?;
        audit_invitation(
            &state,
            "organization.member.joined",
            &user_id,
            &joined.organization_id,
            &invitation_id,
        )
        .await;
        // TS also recounts seats at the payment provider
        // here, best effort; the Rust billing area has no
        // seat sync to call yet, so nothing runs.
        change_signals::organization_now(
            &state.pool,
            &joined.organization_id,
            &[&user_id],
        )
        .await;
        Ok(json!({ "spaceId": joined.space_id }))
    })
    .await
}

