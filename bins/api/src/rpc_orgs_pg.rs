//! Organizations over Postgres (ORG-2): the same 28
//! routes as the seeded memory router, with the seven
//! organization procedures over the real tables and the
//! rest answering not-connected instead of seeded data.
//! TS source: `apps/api/src/routes/organizations.ts`.
//! The memory router keeps serving memory mode; `app.rs`
//! chooses by store kind.

mod deletion;
mod departures;
mod invitations;
mod organizations;
mod space_invites;
mod spaces;

use std::future::Future;

use axum::body::Bytes;
use axum::extract::{Extension, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Json, Response};
use axum::routing::post;
use axum::{Router, middleware};
use rakazo_db::organization_invitations::InviteError;
use rakazo_db::spaces::SpaceError;
use rakazo_db::space_invites::SpaceInviteError;
use rakazo_db::organization_members::OrgError;
use rakazo_db::organizations::Organizations;
use serde_json::{Value, json};
use sqlx::PgPool;

use crate::auth_guard::{ActorContext, SignedInGuard, signed_in_guard};
use crate::auth_routes::AuthMailQueue;
use crate::rpc::RpcError;
use crate::rpc_orgs::{bad_request, envelope_input, require_actor};

/// One PG organizations mount: the database struct, the
/// pool (audit/signal writes), the web origin the
/// invitation links are built from, and what the
/// invitation procedures need beyond the tables: the
/// mail queue, the auth secret behind the recipient key,
/// and whether this server can send email at all.
#[derive(Clone)]
pub struct OrgsPgState {
    pub organizations: Organizations,
    pub pool: PgPool,
    pub web_origin: String,
    pub mail: AuthMailQueue,
    pub auth_secret: String,
    pub sends_email: bool,
    /// The shared computer supervisor, for departure
    /// after-effects (ORG-6 E1). Defaults to the empty
    /// fake; the app installs the real supervisor.
    pub supervisor: std::sync::Arc<dyn crate::rpc_computer2::ComputerSupervisor>,
}

impl OrgsPgState {
    pub fn new(
        pool: PgPool,
        web_origin: String,
        mail: AuthMailQueue,
        auth_secret: String,
        sends_email: bool,
    ) -> Self {
        Self {
            organizations: Organizations::new(pool.clone()),
            pool,
            web_origin,
            mail,
            auth_secret,
            sends_email,
            supervisor: std::sync::Arc::new(crate::rpc_computer2::FakeSupervisor::new()),
        }
    }

    /// Install the shared supervisor (the app's one
    /// instance, as the groups mount holds).
    pub fn with_supervisor(
        mut self,
        supervisor: std::sync::Arc<dyn crate::rpc_computer2::ComputerSupervisor>,
    ) -> Self {
        self.supervisor = supervisor;
        self
    }
}

/// The unguarded mount (the app's own guard layer applies).
pub fn router(state: OrgsPgState) -> Router {
    build_router(state, None)
}

/// The mount with the signed-in guard, for tests.
pub fn router_with_guard(state: OrgsPgState, guard: SignedInGuard) -> Router {
    build_router(state, Some(guard))
}

fn build_router(state: OrgsPgState, guard: Option<SignedInGuard>) -> Router {
    let router = Router::new()
        .route("/rpc/organizations/list", post(organizations::list_h))
        .route("/rpc/organizations/create", post(organizations::create_h))
        .route("/rpc/organizations/rename", post(organizations::rename_h))
        .route("/rpc/organizations/remove", post(not_connected_h))
        .route(
            "/rpc/organizations/members/list",
            post(organizations::members_list_h),
        )
        .route(
            "/rpc/organizations/members/setRole",
            post(organizations::members_set_role_h),
        )
        .route("/rpc/organizations/members/remove", post(departures::org_remove_h))
        .route(
            "/rpc/organizations/members/addAllowedDomain",
            post(organizations::add_domain_h),
        )
        .route(
            "/rpc/organizations/members/removeAllowedDomain",
            post(organizations::remove_domain_h),
        )
        .route(
            "/rpc/organizations/invitations/create",
            post(invitations::create_h),
        )
        .route(
            "/rpc/organizations/invitations/cancel",
            post(invitations::cancel_h),
        )
        .route(
            "/rpc/organizations/invitations/preview",
            post(invitations::preview_h),
        )
        .route(
            "/rpc/organizations/invitations/accept",
            post(invitations::accept_h),
        )
        .route("/rpc/organizations/vault/settings", post(not_connected_h))
        .route("/rpc/organizations/vault/list", post(not_connected_h))
        .route("/rpc/organizations/vault/create", post(not_connected_h))
        .route("/rpc/organizations/vault/setAgents", post(not_connected_h))
        .route("/rpc/organizations/vault/remove", post(not_connected_h))
        .route(
            "/rpc/organizations/vault/revokeSession",
            post(not_connected_h),
        )
        .route("/rpc/organizations/vault/signIn", post(not_connected_h))
        .route("/rpc/spaces/rename", post(spaces::rename_h))
        .route("/rpc/spaces/remove", post(deletion::remove_h))
        .route("/rpc/spaces/members/list", post(spaces::members_list_h))
        .route("/rpc/spaces/members/add", post(spaces::members_add_h))
        .route("/rpc/spaces/members/remove", post(departures::space_remove_h))
        .route("/rpc/spaces/members/leave", post(departures::space_leave_h))
        .route("/rpc/spaces/invites/create", post(space_invites::create_h))
        .route("/rpc/spaces/invites/preview", post(space_invites::preview_h))
        .route("/rpc/spaces/invites/accept", post(space_invites::accept_h))
        .route("/rpc/spaces/invites/cancel", post(space_invites::cancel_h))
        .with_state(state);
    match guard {
        Some(guard) => router.layer(middleware::from_fn_with_state(guard, signed_in_guard)),
        None => router,
    }
}

/// The shared handler shape: actor, envelope, work, and
/// the memory router's response envelope.
pub(crate) async fn run_pg<F, Fut>(
    actor: &Option<Extension<ActorContext>>,
    body: &Bytes,
    work: F,
) -> Response
where
    F: FnOnce(rakazo_contracts::ids::Actor, Value) -> Fut,
    Fut: Future<Output = Result<Value, RpcError>>,
{
    let result = async {
        let actor = require_actor(actor)?;
        let input = envelope_input(body)?;
        work(actor, input).await
    }
    .await;
    match result {
        Ok(output) => Json(json!({ "json": output })).into_response(),
        Err(err) => {
            let status =
                StatusCode::from_u16(err.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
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
    }
}

/// The answer for a procedure this mount does not serve
/// yet (ORG-3+): a 503, never seeded data.
async fn not_connected_h(
    State(_state): State<OrgsPgState>,
    actor: Option<Extension<ActorContext>>,
    body: Bytes,
) -> Response {
    run_pg(&actor, &body, |_actor, _input| async {
        Err(RpcError {
            code: "SERVICE_UNAVAILABLE",
            message: "This procedure is not connected yet".to_string(),
            status: 503,
        })
    })
    .await
}

/// The TS answers for the organization errors (B13-B25).
pub(crate) fn org_error(error: OrgError) -> RpcError {
    match error {
        OrgError::NotFound => RpcError {
            code: "NOT_FOUND",
            message: "Resource not found".to_string(),
            status: 404,
        },
        OrgError::AdminRequired => RpcError {
            code: "FORBIDDEN",
            message: "Only the organization's owner and admins can do that".to_string(),
            status: 403,
        },
        OrgError::MemberNotFound => RpcError {
            code: "NOT_FOUND",
            message: "Member not found".to_string(),
            status: 404,
        },
        OrgError::OwnerUnchangeable => {
            bad_request("The organization's owner cannot be removed or given another role")
        }
        OrgError::InvalidDomain { too_many } => RpcError {
            code: "INVALID_ALLOWED_DOMAIN",
            message: if too_many {
                "Add at most 20 allowed domains".to_string()
            } else {
                "Enter a domain such as example.com".to_string()
            },
            status: 400,
        },
        OrgError::Limit => bad_request("You can have up to 10 organizations."),
        OrgError::Database(error) => {
            tracing::error!(error = %error, "organization procedure failed");
            RpcError {
                code: "INTERNAL",
                message: "Internal server error".to_string(),
                status: 500,
            }
        }
    }
}

/// The TS answers for the invitation errors (I3-I21,
/// M's `ClientError` classes).
pub(crate) fn invite_error(error: InviteError) -> RpcError {
    match error {
        InviteError::OrgNotFound => org_error(OrgError::NotFound),
        InviteError::AdminRequired => org_error(OrgError::AdminRequired),
        InviteError::AlreadyMember => RpcError {
            code: "ALREADY_MEMBER",
            message: "They are already a member".to_string(),
            status: 409,
        },
        InviteError::DomainNotAllowedManager => RpcError {
            code: "EMAIL_DOMAIN_NOT_ALLOWED",
            message: "Only email addresses on this organization's allowed domains can be invited"
                .to_string(),
            status: 403,
        },
        InviteError::DomainNotAllowedInvitee => RpcError {
            code: "EMAIL_DOMAIN_NOT_ALLOWED",
            message: "Your email domain is not allowed to join this organization".to_string(),
            status: 403,
        },
        InviteError::Rate => RpcError {
            code: "TOO_MANY_REQUESTS",
            message: "Too many invitations today; try again tomorrow".to_string(),
            status: 429,
        },
        InviteError::PendingLimit => {
            bad_request("Too many pending invitations; cancel some or wait for them to expire")
        }
        InviteError::InvitationNotFound => RpcError {
            code: "NOT_FOUND",
            message: "This invitation is invalid or has expired".to_string(),
            status: 404,
        },
        InviteError::EmailMismatch => RpcError {
            code: "INVITATION_EMAIL_MISMATCH",
            message: "Sign in with the email address this invitation was sent to".to_string(),
            status: 403,
        },
        InviteError::EmailNotVerified => RpcError {
            code: "EMAIL_NOT_VERIFIED",
            message: "Verify your email address to accept this invitation".to_string(),
            status: 403,
        },
        InviteError::AccountBeingDeleted => RpcError {
            code: "CONFLICT",
            message: "Your account is being deleted".to_string(),
            status: 409,
        },
        InviteError::Database(error) => {
            tracing::error!(error = %error, "invitation procedure failed");
            RpcError {
                code: "INTERNAL",
                message: "Internal server error".to_string(),
                status: 500,
            }
        }
    }
}

/// The TS answers for the space errors (M1-M17's
/// `ClientError` classes). Shared with the `rpc_bts`
/// `spaces/create` handler, which answers through the
/// same mapping.
pub(crate) fn space_error(error: SpaceError) -> RpcError {
    match error {
        SpaceError::Name => {
            bad_request("Space name must be readable and between 1 and 60 characters")
        }
        SpaceError::LimitReached => bad_request("Space limit reached"),
        SpaceError::BeingDeleted => RpcError {
            code: "CONFLICT",
            message: "Space deletion is already in progress".to_string(),
            status: 409,
        },
        SpaceError::ResourceNotFound => RpcError {
            code: "NOT_FOUND",
            message: "Resource not found".to_string(),
            status: 404,
        },
        SpaceError::NotFound => RpcError {
            code: "NOT_FOUND",
            message: "Space not found".to_string(),
            status: 404,
        },
        SpaceError::Paused => RpcError {
            code: "SPACE_PAUSED",
            message: "This space is paused".to_string(),
            status: 403,
        },
        SpaceError::CannotRename => RpcError {
            code: "FORBIDDEN",
            message: "Only the space owner can rename it".to_string(),
            status: 403,
        },
        SpaceError::OwnerRequired => RpcError {
            code: "FORBIDDEN",
            message: "Only the space owner can do that".to_string(),
            status: 403,
        },
        SpaceError::MemberNotFound => RpcError {
            code: "NOT_FOUND",
            message: "Member not found".to_string(),
            status: 404,
        },
        SpaceError::Database(error) => {
            tracing::error!(error = %error, "space procedure failed");
            RpcError {
                code: "INTERNAL",
                message: "Internal server error".to_string(),
                status: 500,
            }
        }
    }
}

/// The TS answers for the space-invite errors (V2-V14).
/// The domain, verified and rate answers are the
/// organization invitation ones, counted together.
pub(crate) fn space_invite_error(error: SpaceInviteError) -> RpcError {
    match error {
        SpaceInviteError::SpaceNotFound => RpcError {
            code: "NOT_FOUND",
            message: "Space not found".to_string(),
            status: 404,
        },
        SpaceInviteError::Paused => RpcError {
            code: "SPACE_PAUSED",
            message: "This space is paused".to_string(),
            status: 403,
        },
        SpaceInviteError::OwnerRequired => RpcError {
            code: "FORBIDDEN",
            message: "Only the space owner can do that".to_string(),
            status: 403,
        },
        SpaceInviteError::InviteLimit => bad_request(
            "Too many open invite links; wait for some to be used or expire",
        ),
        SpaceInviteError::InviteNotFound => RpcError {
            code: "NOT_FOUND",
            message: "This invite link is invalid or has expired".to_string(),
            status: 404,
        },
        SpaceInviteError::DomainNotAllowedManager => {
            invite_error(InviteError::DomainNotAllowedManager)
        }
        SpaceInviteError::DomainNotAllowedInvitee => {
            invite_error(InviteError::DomainNotAllowedInvitee)
        }
        SpaceInviteError::EmailNotVerified => invite_error(InviteError::EmailNotVerified),
        SpaceInviteError::Rate => invite_error(InviteError::Rate),
        SpaceInviteError::Database(error) => {
            tracing::error!(error = %error, "space invite procedure failed");
            RpcError {
                code: "INTERNAL",
                message: "Internal server error".to_string(),
                status: 500,
            }
        }
    }
}
