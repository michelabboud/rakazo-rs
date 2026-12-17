//! `spaces/invites.*` over Postgres (ORG-5): create and
//! cancel act on the named space behind the ORG-4 scope
//! check; preview and accept find everything through
//! the token hash. Audits and the roster signal follow
//! each commit; the link itself never reaches a log.

use axum::body::Bytes;
use axum::extract::{Extension, State};
use axum::response::Response;
use rakazo_contracts::ids::Id;
use rakazo_contracts::spaces::{
    AcceptInviteOutput, InviteCreateInput, InviteTokenInput, SpaceIdInput, SpaceInviteLink,
    SpaceInvitePreview,
};
use rakazo_db::audit_events::{AuditActor, AuditEvent, record};
use rakazo_db::change_signals;
use rakazo_db::invitation_limits::recipient_key;
use rakazo_db::space_invites::{self, InviteAddress};
use serde_json::{Value, json};

use crate::auth_guard::ActorContext;
use crate::invitation_mail;
use crate::rpc_orgs::{bad_request, parse, valid_email};
use crate::rpc_orgs_pg::spaces::scoped;
use crate::rpc_orgs_pg::{OrgsPgState, run_pg, space_invite_error};

fn to_value<T: serde::Serialize>(value: &T) -> Value {
    serde_json::to_value(value).expect("contracts types serialize")
}

async fn audit_space(state: &OrgsPgState, action: &'static str, user_id: &str, space_id: &str) {
    let mut event = AuditEvent::new(action, AuditActor::user(user_id));
    event.space_id = Some(space_id.to_owned());
    record(&state.pool, &event).await;
}

/// `spaces/invites/create` (V2-V7): audit after the
/// commit, then the email when one will go out; the
/// `emailed` key exists only when an address was given.
pub(crate) async fn create_h(
    State(state): State<OrgsPgState>,
    actor: Option<Extension<ActorContext>>,
    body: Bytes,
) -> Response {
    run_pg(&actor, &body, |actor, input| async move {
        let parsed: InviteCreateInput = parse(&input, "spaces.invites.create")?;
        let user_id = actor.user_id.as_str().to_owned();
        let space_id = parsed.space_id.clone();
        scoped(&state, &user_id, space_id.as_str()).await?;
        let address = match &parsed.email {
            Some(raw) => {
                let email = valid_email(raw)
                    .filter(|_| raw.chars().count() <= 254)
                    .ok_or_else(|| {
                        bad_request("spaces.invites.create input is invalid: email")
                    })?;
                let recipient = recipient_key(state.auth_secret.as_bytes(), &email);
                Some((email, recipient))
            }
            None => None,
        };
        let invite_address = address.as_ref().map(|(email, recipient)| InviteAddress {
            email,
            recipient,
            sends_email: state.sends_email,
        });
        let created = space_invites::create(
            &state.pool,
            space_id.as_str(),
            &user_id,
            invite_address.as_ref(),
        )
        .await
        .map_err(space_invite_error)?;
        audit_space(&state, "space.invite.created", &user_id, space_id.as_str()).await;
        let url = format!("{}/invite/{}", state.web_origin, created.token);
        let emailed = match (&address, &created.email) {
            (Some(_), Some(mail)) => Some(
                invitation_mail::deliver(
                    &state.mail,
                    invitation_mail::space_invitation(
                        &mail.to,
                        &mail.space_name,
                        &mail.inviter_name,
                        &url,
                    ),
                )
                .await,
            ),
            (Some(_), None) => Some(false),
            (None, _) => None,
        };
        Ok(to_value(&SpaceInviteLink {
            url,
            expires_at: created
                .expires_at
                .format("%Y-%m-%dT%H:%M:%S%.3fZ")
                .to_string(),
            emailed,
        }))
    })
    .await
}

/// `spaces/invites/cancel` (V9): the audit row lands
/// whether or not any link was deleted.
pub(crate) async fn cancel_h(
    State(state): State<OrgsPgState>,
    actor: Option<Extension<ActorContext>>,
    body: Bytes,
) -> Response {
    run_pg(&actor, &body, |actor, input| async move {
        let parsed: SpaceIdInput = parse(&input, "spaces.invites.cancel")?;
        let user_id = actor.user_id.as_str().to_owned();
        let space_id = parsed.space_id.as_str().to_owned();
        scoped(&state, &user_id, &space_id).await?;
        space_invites::cancel(&state.pool, &space_id, &user_id)
            .await
            .map_err(space_invite_error)?;
        audit_space(&state, "space.invites.cancelled", &user_id, &space_id).await;
        Ok(json!({ "ok": true }))
    })
    .await
}

/// `spaces/invites/preview` (V12).
pub(crate) async fn preview_h(
    State(state): State<OrgsPgState>,
    actor: Option<Extension<ActorContext>>,
    body: Bytes,
) -> Response {
    run_pg(&actor, &body, |actor, input| async move {
        let parsed: InviteTokenInput = parse(&input, "spaces.invites.preview")?;
        let user_id = actor.user_id.as_str().to_owned();
        let preview = space_invites::preview(
            &state.pool,
            &parsed.token,
            &user_id,
            state.sends_email,
        )
        .await
        .map_err(space_invite_error)?;
        Ok(to_value(&SpaceInvitePreview {
            space_id: Id::new(preview.space_id)
                .unwrap_or_else(|_| Id::new("unknown").expect("non-empty")),
            space_name: preview.space_name,
            inviter_name: preview.inviter_name,
            already_member: preview.already_member,
        }))
    })
    .await
}

/// `spaces/invites/accept` (V18): the joined audit only
/// for a real join; the roster signal follows every
/// success.
pub(crate) async fn accept_h(
    State(state): State<OrgsPgState>,
    actor: Option<Extension<ActorContext>>,
    body: Bytes,
) -> Response {
    run_pg(&actor, &body, |actor, input| async move {
        let parsed: InviteTokenInput = parse(&input, "spaces.invites.accept")?;
        let user_id = actor.user_id.as_str().to_owned();
        let accepted = space_invites::accept(
            &state.pool,
            &parsed.token,
            &user_id,
            state.sends_email,
        )
        .await
        .map_err(space_invite_error)?;
        if accepted.joined {
            audit_space(
                &state,
                "space.member.joined",
                &user_id,
                &accepted.space_id,
            )
            .await;
        }
        change_signals::roster(&state.pool, &[&accepted.space_id], &[&user_id]);
        Ok(to_value(&AcceptInviteOutput {
            space_id: Id::new(accepted.space_id)
                .unwrap_or_else(|_| Id::new("unknown").expect("non-empty")),
        }))
    })
    .await
}
