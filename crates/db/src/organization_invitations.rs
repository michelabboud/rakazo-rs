//! Organization invitations over Postgres (ORG-3):
//! create, cancel, preview and accept. TS source:
//! `createOrganizationInvitation` /
//! `cancelOrganizationInvitation` /
//! `previewOrganizationInvitation` /
//! `acceptOrganizationInvitation` in
//! `packages/db/src/spaces/organization-members.ts`.
//!
//! An invitation is claimed and the member added in one
//! serializable transaction, so it is used at most once;
//! the new member lands in a space of their own and in
//! none of the organization's existing spaces.

use chrono::{Duration, Utc};
use rakazo_auth::content_rows::MasterKey;
use rakazo_contracts::spaces::OrganizationRole;
use sqlx::{PgConnection, PgPool, Row};

use crate::invitation_limits::{self, InviteLimitError};
use crate::organization_members::{OrgError, lock, require_manager, shown_role};
use crate::organizations::live_organization_sql;
use crate::own_space;
use crate::system_tx::{self, Isolation};

/// Pending invitations per organization (I9).
pub const MAX_PENDING_INVITATIONS: i64 = 50;
/// Spaces one person may belong to in one organization
/// (I25; `MAX_SPACES_PER_MEMBER` in TS `spaces.ts`).
pub const MAX_SPACES_PER_MEMBER: usize = 32;
/// How long an invitation link lives (I10).
const INVITATION_TTL: Duration = Duration::days(7);

/// The answers the invitation procedures give, in TS
/// `ClientError` terms; the RPC layer maps codes and
/// messages.
#[derive(Debug, thiserror::Error)]
pub enum InviteError {
    #[error("organization not found")]
    OrgNotFound,
    #[error("manager required")]
    AdminRequired,
    #[error("already a member")]
    AlreadyMember,
    #[error("email domain not allowed for invite")]
    DomainNotAllowedManager,
    #[error("email domain not allowed to join")]
    DomainNotAllowedInvitee,
    #[error("too many invitations today")]
    Rate,
    #[error("too many pending invitations")]
    PendingLimit,
    #[error("invitation not found")]
    InvitationNotFound,
    #[error("invitation email mismatch")]
    EmailMismatch,
    #[error("email not verified")]
    EmailNotVerified,
    #[error("account being deleted")]
    AccountBeingDeleted,
    #[error(transparent)]
    Database(#[from] sqlx::Error),
}

pub type InviteResult<T> = Result<T, InviteError>;

impl From<OrgError> for InviteError {
    fn from(error: OrgError) -> Self {
        match error {
            OrgError::NotFound => Self::OrgNotFound,
            OrgError::AdminRequired => Self::AdminRequired,
            OrgError::Database(inner) => Self::Database(inner),
            // Unreachable from the member lock and manager
            // check: they only fail the three ways above.
            other => Self::Database(sqlx::Error::Configuration(
                format!("unexpected organization error: {other:?}").into(),
            )),
        }
    }
}

impl From<InviteLimitError> for InviteError {
    fn from(error: InviteLimitError) -> Self {
        match error {
            InviteLimitError::Rate => Self::Rate,
            InviteLimitError::Database(inner) => Self::Database(inner),
        }
    }
}

/// What a create answered: the stored or existing
/// invitation, its names for the mail, and whether it
/// was created now and whether it will be emailed.
pub struct CreatedInvitation {
    pub id: String,
    pub email: String,
    pub organization_name: String,
    pub inviter_name: String,
    pub created: bool,
    pub send: bool,
}

/// What a preview answers (I20).
pub struct PreviewInvitation {
    pub organization_name: String,
    pub inviter_name: String,
}

/// What an accept committed (I26).
pub struct AcceptedInvitation {
    pub organization_id: String,
    pub space_id: String,
}

/// TS `normalizeEmail`: trimmed and lowercase.
fn normalize_email(email: &str) -> String {
    email.trim().to_lowercase()
}

/// TS `emailMatchesAllowedDomains`: any address when the
/// list is empty, else only an address whose whole
/// domain is listed.
fn email_matches_allowed_domains(email: &str, allowed_domains: &[String]) -> bool {
    if allowed_domains.is_empty() {
        return true;
    }
    let lowered = email.trim().to_lowercase();
    let parts: Vec<&str> = lowered.split('@').collect();
    if parts.len() != 2 || parts[0].is_empty() || parts[1].is_empty() {
        return false;
    }
    allowed_domains.iter().any(|domain| domain == parts[1])
}

fn new_row_id() -> Result<String, InviteError> {
    rakazo_auth::generate_session_token()
        .map_err(|_| sqlx::Error::Configuration("could not generate a row id".into()))
        .map_err(InviteError::Database)
}

/// Three attempts over serialization conflicts and
/// deadlocks, the TS `withTransactionRetry` shape.
async fn retry_conflicts<T, F, Fut>(mut run: F) -> InviteResult<T>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = InviteResult<T>>,
{
    for attempt in 0..3 {
        match run().await {
            Err(InviteError::Database(error)) if attempt < 2 && system_tx::is_conflict(&error) => {
                continue;
            }
            other => return other,
        }
    }
    unreachable!("the loop returns by the third attempt")
}

/// `organizations/invitations/create` (I1-I13): a manager
/// invites an address; at the recipient's daily limit the
/// pending invitation comes back unchanged.
pub async fn create(
    pool: &PgPool,
    organization_id: &str,
    inviter_id: &str,
    raw_email: &str,
    sends_email: bool,
    auth_secret: &[u8],
) -> InviteResult<CreatedInvitation> {
    let email = normalize_email(raw_email);
    let recipient = invitation_limits::recipient_key(auth_secret, &email);
    retry_conflicts(|| {
        create_once(
            pool,
            organization_id,
            inviter_id,
            &email,
            &recipient,
            sends_email,
        )
    })
    .await
}

async fn create_once(
    pool: &PgPool,
    organization_id: &str,
    inviter_id: &str,
    email: &str,
    recipient: &str,
    sends_email: bool,
) -> InviteResult<CreatedInvitation> {
    let mut tx = system_tx::begin(
        pool,
        "invite someone to an organization",
        Isolation::ReadCommitted,
    )
    .await?;
    lock(&mut tx, organization_id).await?;
    require_manager(&mut tx, organization_id, inviter_id).await?;
    // A non-guest member at this address (any case) cannot
    // be invited; a guest can (I3).
    let already: bool = sqlx::query_scalar(
        r#"SELECT EXISTS (
             SELECT 1 FROM member m
             JOIN "user" u ON u.id = m."userId"
             WHERE m."organizationId" = $1 AND m.role <> 'guest'
               AND lower(u.email) = lower($2))"#,
    )
    .bind(organization_id)
    .bind(email)
    .fetch_one(&mut *tx)
    .await?;
    if already {
        return Err(InviteError::AlreadyMember);
    }
    let Some(org) = sqlx::query(
        r#"SELECT name, "allowedDomains" FROM organization WHERE id = $1"#,
    )
    .bind(organization_id)
    .fetch_optional(&mut *tx)
    .await?
    else {
        return Err(InviteError::OrgNotFound);
    };
    let organization_name: String = org.try_get("name")?;
    let allowed_domains: Vec<String> = org.try_get("allowedDomains")?;
    // Before the daily limits, so an address that cannot
    // join never uses one up (I4).
    if !email_matches_allowed_domains(email, &allowed_domains) {
        return Err(InviteError::DomainNotAllowedManager);
    }
    let allowance =
        invitation_limits::allowance(&mut tx, inviter_id, recipient, sends_email).await?;
    let now = Utc::now();
    let inviter_name: String =
        sqlx::query_scalar(r#"SELECT name FROM "user" WHERE id = $1"#)
            .bind(inviter_id)
            .fetch_one(&mut *tx)
            .await?;
    let names = (organization_name, inviter_name);
    let pending: Option<String> = sqlx::query_scalar(
        r#"SELECT id FROM invitation
           WHERE "organizationId" = $1 AND email = $2 AND status = 'pending'
             AND "expiresAt" > $3"#,
    )
    .bind(organization_id)
    .bind(email)
    .bind(now)
    .fetch_optional(&mut *tx)
    .await?;
    // Past the address's limit nothing is emailed, but
    // the pending invitation still comes back (I8).
    if allowance.may_email && !allowance.send && let Some(id) = pending.clone() {
        tx.commit().await?;
        return Ok(CreatedInvitation {
            id,
            email: email.to_string(),
            organization_name: names.0,
            inviter_name: names.1,
            created: false,
            send: false,
        });
    }
    if pending.is_none() {
        let open: i64 = sqlx::query_scalar(
            r#"SELECT count(*) FROM invitation
               WHERE "organizationId" = $1 AND status = 'pending' AND "expiresAt" > $2"#,
        )
        .bind(organization_id)
        .bind(now)
        .fetch_one(&mut *tx)
        .await?;
        if open >= MAX_PENDING_INVITATIONS {
            return Err(InviteError::PendingLimit);
        }
    }
    // Its old link stops working: the new invitation
    // carries the new one (I10).
    sqlx::query(
        r#"UPDATE invitation SET status = 'canceled'
           WHERE "organizationId" = $1 AND email = $2 AND status = 'pending'"#,
    )
    .bind(organization_id)
    .bind(email)
    .execute(&mut *tx)
    .await?;
    let id = new_row_id()?;
    sqlx::query(
        r#"INSERT INTO invitation
             (id, "organizationId", email, role, status, "expiresAt", "createdAt", "inviterId")
           VALUES ($1, $2, $3, 'member', 'pending', $4, $5, $6)"#,
    )
    .bind(&id)
    .bind(organization_id)
    .bind(email)
    .bind(now + INVITATION_TTL)
    .bind(now)
    .bind(inviter_id)
    .execute(&mut *tx)
    .await?;
    if allowance.send {
        invitation_limits::record_sent(&mut tx, inviter_id, organization_id, recipient).await?;
    }
    tx.commit().await?;
    Ok(CreatedInvitation {
        id,
        email: email.to_string(),
        organization_name: names.0,
        inviter_name: names.1,
        created: true,
        send: allowance.send,
    })
}

/// `organizations/invitations/cancel` (I15): a manager
/// cancels one pending invitation of the organization;
/// anything else changes nothing.
pub async fn cancel(
    pool: &PgPool,
    organization_id: &str,
    user_id: &str,
    invitation_id: &str,
) -> InviteResult<bool> {
    let mut tx = system_tx::begin(
        pool,
        "cancel an organization invitation",
        Isolation::ReadCommitted,
    )
    .await?;
    lock(&mut tx, organization_id).await?;
    require_manager(&mut tx, organization_id, user_id).await?;
    let done = sqlx::query(
        r#"UPDATE invitation SET status = 'canceled'
           WHERE id = $1 AND "organizationId" = $2 AND status = 'pending'"#,
    )
    .bind(invitation_id)
    .bind(organization_id)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(done.rows_affected() > 0)
}

struct FoundInvitation {
    id: String,
    organization_id: String,
    email: String,
    role: Option<String>,
    organization_name: String,
    allowed_domains: Vec<String>,
    inviter_name: String,
}

/// The invitee's checks (I16-I19): a pending, unexpired
/// invitation to a live organization, the caller's
/// address the invited one, verified when the server
/// sends mail, and on an allowed domain.
async fn find_invitation(
    conn: &mut PgConnection,
    invitation_id: &str,
    user_id: &str,
    require_verified_email: bool,
) -> InviteResult<FoundInvitation> {
    let live = live_organization_sql("o.id");
    let row = sqlx::query(sqlx::AssertSqlSafe(format!(
        r#"SELECT i.id, i."organizationId", i.email, i.role,
                  o.name AS org_name, o."allowedDomains", u.name AS inviter_name
           FROM invitation i
           JOIN organization o ON o.id = i."organizationId"
           JOIN "user" u ON u.id = i."inviterId"
           WHERE i.id = $1 AND i.status = 'pending' AND i."expiresAt" > now()
             AND {live}"#
    )))
    .bind(invitation_id)
    .fetch_optional(&mut *conn)
    .await?;
    let Some(row) = row else {
        return Err(InviteError::InvitationNotFound);
    };
    let found = FoundInvitation {
        id: row.try_get("id")?,
        organization_id: row.try_get("organizationId")?,
        email: row.try_get("email")?,
        role: row.try_get("role")?,
        organization_name: row.try_get("org_name")?,
        allowed_domains: row.try_get("allowedDomains")?,
        inviter_name: row.try_get("inviter_name")?,
    };
    let caller: Option<(String, bool)> = sqlx::query_as(
        r#"SELECT email, "emailVerified" FROM "user" WHERE id = $1"#,
    )
    .bind(user_id)
    .fetch_optional(&mut *conn)
    .await?;
    let Some((caller_email, verified)) = caller else {
        return Err(InviteError::EmailMismatch);
    };
    if normalize_email(&caller_email) != found.email {
        return Err(InviteError::EmailMismatch);
    }
    if require_verified_email && !verified {
        return Err(InviteError::EmailNotVerified);
    }
    if !email_matches_allowed_domains(&caller_email, &found.allowed_domains) {
        return Err(InviteError::DomainNotAllowedInvitee);
    }
    Ok(found)
}

/// `organizations/invitations/preview` (I20): the names,
/// changing nothing.
pub async fn preview(
    pool: &PgPool,
    invitation_id: &str,
    user_id: &str,
    require_verified_email: bool,
) -> InviteResult<PreviewInvitation> {
    let mut tx = system_tx::begin(
        pool,
        "preview an invitation for its invitee",
        Isolation::ReadCommitted,
    )
    .await?;
    let found = find_invitation(&mut tx, invitation_id, user_id, require_verified_email).await?;
    Ok(PreviewInvitation {
        organization_name: found.organization_name,
        inviter_name: found.inviter_name,
    })
}

fn role_str(role: OrganizationRole) -> &'static str {
    match role {
        OrganizationRole::Owner => "owner",
        OrganizationRole::Admin => "admin",
        OrganizationRole::Member => "member",
    }
}

/// `organizations/invitations/accept` (I21-I26): claim
/// the invitation and join, atomically.
pub async fn accept(
    pool: &PgPool,
    invitation_id: &str,
    user_id: &str,
    require_verified_email: bool,
    masters: Option<&[MasterKey]>,
) -> InviteResult<AcceptedInvitation> {
    retry_conflicts(|| {
        accept_once(
            pool,
            invitation_id,
            user_id,
            require_verified_email,
            masters,
        )
    })
    .await
}

async fn accept_once(
    pool: &PgPool,
    invitation_id: &str,
    user_id: &str,
    require_verified_email: bool,
    masters: Option<&[MasterKey]>,
) -> InviteResult<AcceptedInvitation> {
    let mut tx = system_tx::begin(
        pool,
        "join an organization by invitation",
        Isolation::Serializable,
    )
    .await?;
    let found = find_invitation(&mut tx, invitation_id, user_id, require_verified_email).await?;
    let organization_id = found.organization_id.clone();
    lock(&mut tx, &organization_id).await?;
    // A space created here waits for, or is refused by, a
    // deletion of the organization (I22's lock order).
    system_tx::lock_name(&mut tx, &format!("organization-spaces:{organization_id}")).await?;
    // The address and allowed domains find_invitation
    // checked are still current: row-lock them before the
    // claim, as TS `lockJoinChecks` does.
    let domains: Option<Vec<String>> = sqlx::query_scalar(
        r#"SELECT "allowedDomains" FROM organization WHERE id = $1 FOR SHARE"#,
    )
    .bind(&organization_id)
    .fetch_optional(&mut *tx)
    .await?;
    if domains.as_ref().is_some_and(|d| !d.is_empty()) {
        sqlx::query(r#"SELECT id FROM "user" WHERE id = $1 FOR SHARE"#)
            .bind(user_id)
            .execute(&mut *tx)
            .await?;
        sqlx::query(
            r#"SELECT id FROM member
               WHERE "organizationId" = $1 AND "userId" = $2 FOR SHARE"#,
        )
        .bind(&organization_id)
        .bind(user_id)
        .execute(&mut *tx)
        .await?;
    }
    // Row-locked after the locks above, as deletions take
    // them: no live default space, no join (I16).
    let live_default: Option<String> = sqlx::query_scalar(
        r#"SELECT id FROM spaces
           WHERE "organizationId" = $1 AND "isDefault" AND "deletingAt" IS NULL
           FOR SHARE"#,
    )
    .bind(&organization_id)
    .fetch_optional(&mut *tx)
    .await?;
    if live_default.is_none() {
        return Err(InviteError::InvitationNotFound);
    }
    // An account being deleted joins nothing (I21).
    let deleting: Option<String> = sqlx::query_scalar(
        r#"SELECT key FROM leases
           WHERE key = $1 AND "expiresAt" > now() FOR SHARE"#,
    )
    .bind(format!("account-deletion:{user_id}"))
    .fetch_optional(&mut *tx)
    .await?;
    if deleting.is_some() {
        return Err(InviteError::AccountBeingDeleted);
    }
    // Claim exactly once (I22).
    let claimed = sqlx::query(
        r#"UPDATE invitation SET status = 'accepted'
           WHERE id = $1 AND status = 'pending' AND "expiresAt" > now()"#,
    )
    .bind(&found.id)
    .execute(&mut *tx)
    .await?;
    if claimed.rows_affected() != 1 {
        return Err(InviteError::InvitationNotFound);
    }
    let role = role_str(shown_role(found.role.as_deref().unwrap_or("member")));
    let existing: Option<(String, String)> = sqlx::query_as(
        r#"SELECT id, role FROM member
           WHERE "organizationId" = $1 AND "userId" = $2"#,
    )
    .bind(&organization_id)
    .bind(user_id)
    .fetch_optional(&mut *tx)
    .await?;
    match existing {
        Some((_, ref existing_role)) if existing_role != "guest" => {
            return Err(InviteError::AlreadyMember);
        }
        Some((member_id, _)) => {
            // A guest becomes a full member, keeping their
            // spaces (I23).
            sqlx::query(r#"UPDATE member SET role = $1 WHERE id = $2"#)
                .bind(role)
                .bind(&member_id)
                .execute(&mut *tx)
                .await?;
        }
        None => {
            let member_id = new_row_id()?;
            sqlx::query(
                r#"INSERT INTO member ("id", "organizationId", "userId", "role", "createdAt")
                   VALUES ($1, $2, $3, $4, $5)"#,
            )
            .bind(&member_id)
            .bind(&organization_id)
            .bind(user_id)
            .bind(role)
            .bind(Utc::now())
            .execute(&mut *tx)
            .await?;
            // The trigger added them to the default space;
            // a new member starts with none of anyone
            // else's spaces (I24).
            sqlx::query(
                r#"DELETE FROM space_members
                   WHERE id = 'default-space-member:' || $1 AND "userId" = $2"#,
            )
            .bind(&member_id)
            .bind(user_id)
            .execute(&mut *tx)
            .await?;
        }
    }
    // At the space cap, land in the first of their spaces;
    // otherwise a new own space (I25).
    let spaces: Vec<String> = sqlx::query_scalar(
        r#"SELECT "spaceId" FROM space_members
           WHERE "organizationId" = $1 AND "userId" = $2
           ORDER BY "createdAt" ASC, id ASC"#,
    )
    .bind(&organization_id)
    .bind(user_id)
    .fetch_all(&mut *tx)
    .await?;
    let space_id = if spaces.len() >= MAX_SPACES_PER_MEMBER {
        spaces[0].clone()
    } else {
        own_space::insert(
            &mut tx,
            &own_space::OwnSpace {
                organization_id: &organization_id,
                user_id,
                name: "Personal",
                now: Utc::now(),
                masters,
            },
        )
        .await?
    };
    tx.commit().await?;
    Ok(AcceptedInvitation {
        organization_id,
        space_id,
    })
}
