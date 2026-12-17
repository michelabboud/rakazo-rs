//! Invite links into one space (ORG-5): create, cancel,
//! preview and accept. TS source:
//! `packages/db/src/spaces/space-invites.ts`.
//!
//! Only the SHA-256 hex of the token text is stored; the
//! token itself appears once, in the create answer.
//! Whoever opens a link from outside the organization
//! joins as a guest in this space alone; the claim and
//! the join commit together in one serializable
//! transaction, so a link is used at most once.

use chrono::{DateTime, Duration, Utc};
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};
use sqlx::{PgConnection, PgPool, Row};

use crate::invitation_limits;
use crate::organization_invitations::InviteError;
use crate::organization_members;
use crate::space_members;
use crate::spaces::{SpaceError, lock_space};
use crate::system_tx::{self, Isolation};

/// Open links per space (V3).
pub const MAX_OPEN_SPACE_INVITES: i64 = 20;
/// How long a link lives (V6).
const INVITE_TTL: Duration = Duration::days(7);

/// The refusals of the space-invite procedures. The
/// domain and limit answers are the organization
/// invitation ones, counted together (V4, V5); the
/// handler maps each variant to its TS code and text.
#[derive(Debug, thiserror::Error)]
pub enum SpaceInviteError {
    #[error("Space not found")]
    SpaceNotFound,
    #[error("This space is paused")]
    Paused,
    #[error("Only the space owner can do that")]
    OwnerRequired,
    #[error("Too many open invite links; wait for some to be used or expire")]
    InviteLimit,
    #[error("This invite link is invalid or has expired")]
    InviteNotFound,
    #[error("email domain not allowed for invite")]
    DomainNotAllowedManager,
    #[error("email domain not allowed to join")]
    DomainNotAllowedInvitee,
    #[error("email not verified")]
    EmailNotVerified,
    #[error("too many invitations today")]
    Rate,
    #[error(transparent)]
    Database(#[from] sqlx::Error),
}

pub type SpaceInviteResult<T> = Result<T, SpaceInviteError>;

impl From<SpaceError> for SpaceInviteError {
    fn from(error: SpaceError) -> Self {
        match error {
            SpaceError::NotFound => Self::SpaceNotFound,
            SpaceError::Paused => Self::Paused,
            SpaceError::OwnerRequired => Self::OwnerRequired,
            SpaceError::Database(inner) => Self::Database(inner),
            other => Self::Database(sqlx::Error::Configuration(
                format!("unexpected space error: {other:?}").into(),
            )),
        }
    }
}

impl From<crate::organization_members::OrgError> for SpaceInviteError {
    fn from(error: crate::organization_members::OrgError) -> Self {
        match error {
            crate::organization_members::OrgError::Database(inner) => Self::Database(inner),
            other => Self::Database(sqlx::Error::Configuration(
                format!("unexpected organization error: {other:?}").into(),
            )),
        }
    }
}

impl From<InviteError> for SpaceInviteError {
    fn from(error: InviteError) -> Self {
        match error {
            InviteError::DomainNotAllowedManager => Self::DomainNotAllowedManager,
            InviteError::DomainNotAllowedInvitee => Self::DomainNotAllowedInvitee,
            InviteError::EmailNotVerified => Self::EmailNotVerified,
            InviteError::Rate => Self::Rate,
            InviteError::Database(inner) => Self::Database(inner),
            other => Self::Database(sqlx::Error::Configuration(
                format!("unexpected invitation error: {other:?}").into(),
            )),
        }
    }
}

impl From<invitation_limits::InviteLimitError> for SpaceInviteError {
    fn from(error: invitation_limits::InviteLimitError) -> Self {
        match error {
            invitation_limits::InviteLimitError::Rate => Self::Rate,
            invitation_limits::InviteLimitError::Database(inner) => Self::Database(inner),
        }
    }
}

/// SHA-256 hex of the token text as received (V1): the
/// stored form of a link.
pub fn token_hash(token: &str) -> String {
    Sha256::digest(token.as_bytes())
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn new_id() -> Result<String, SpaceInviteError> {
    rakazo_auth::generate_session_token()
        .map_err(|_| sqlx::Error::Configuration("could not generate a row id".into()))
        .map_err(SpaceInviteError::Database)
}

/// Who a created link will be emailed to, when it may
/// go out now (V5, V7).
pub struct InviteMail {
    pub to: String,
    pub space_name: String,
    pub inviter_name: String,
}

/// A created link (V6, V7). The `Debug` impl never shows
/// the token: links pass through logs and errors.
pub struct CreatedInvite {
    pub token: String,
    pub expires_at: DateTime<Utc>,
    pub email: Option<InviteMail>,
}

impl std::fmt::Debug for CreatedInvite {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CreatedInvite")
            .field("token", &"<redacted>")
            .field("expires_at", &self.expires_at)
            .field("email", &self.email.as_ref().map(|mail| &mail.to))
            .finish()
    }
}

/// The address side of a creation, already normalized:
/// the address, its recipient key, and whether this
/// server sends mail.
pub struct InviteAddress<'a> {
    pub email: &'a str,
    pub recipient: &'a str,
    pub sends_email: bool,
}

/// `spaces/invites/create` writes (V2-V6): the space
/// owner (not a guest of the organization) mints a
/// link; with an address, the domain check and the
/// daily limits run inside the same transaction, and
/// an allowed send is recorded there.
pub async fn create(
    pool: &PgPool,
    space_id: &str,
    user_id: &str,
    address: Option<&InviteAddress<'_>>,
) -> SpaceInviteResult<CreatedInvite> {
    let mut tx = system_tx::begin(
        pool,
        "invite someone to a Space",
        Isolation::ReadCommitted,
    )
    .await?;
    lock_space(&mut tx, space_id).await?;
    space_members::require_owner(&mut tx, space_id, user_id).await?;
    // An owner being removed from the organization is a
    // guest already, and invites nobody (V2).
    let member_role: Option<Option<String>> = sqlx::query_scalar(
        r#"SELECT m.role FROM space_members sm
           LEFT JOIN member m ON m."organizationId" = sm."organizationId"
                              AND m."userId" = sm."userId"
           WHERE sm."spaceId" = $1 AND sm."userId" = $2"#,
    )
    .bind(space_id)
    .bind(user_id)
    .fetch_optional(&mut *tx)
    .await?;
    if member_role.flatten().as_deref() == Some("guest") {
        return Err(SpaceInviteError::OwnerRequired);
    }
    let space = sqlx::query(
        r#"SELECT name, "organizationId", "deletingAt" FROM spaces WHERE id = $1"#,
    )
    .bind(space_id)
    .fetch_optional(&mut *tx)
    .await?;
    let Some(space) = space else {
        return Err(SpaceInviteError::SpaceNotFound);
    };
    if space.try_get::<Option<chrono::NaiveDateTime>, _>("deletingAt")?.is_some() {
        return Err(SpaceInviteError::SpaceNotFound);
    }
    let space_name: String = space.try_get("name")?;
    let organization_id: String = space.try_get("organizationId")?;
    let now = Utc::now();
    let open: i64 = sqlx::query_scalar(
        r#"SELECT count(*) FROM space_invites
           WHERE "spaceId" = $1 AND "acceptedAt" IS NULL AND "expiresAt" > $2"#,
    )
    .bind(space_id)
    .bind(now)
    .fetch_one(&mut *tx)
    .await?;
    if open >= MAX_OPEN_SPACE_INVITES {
        return Err(SpaceInviteError::InviteLimit);
    }
    // Before the daily limits, so an address that cannot
    // join never uses one up (V4).
    let mut send = false;
    if let Some(address) = address {
        organization_members::require_invitable(&mut tx, &organization_id, address.email)
            .await?;
        let allowance = invitation_limits::allowance(
            &mut tx,
            user_id,
            address.recipient,
            address.sends_email,
        )
        .await?;
        send = allowance.send;
    }
    let token = new_id()?;
    let expires_at = now + INVITE_TTL;
    sqlx::query(
        r#"INSERT INTO space_invites
             (id, "spaceId", "tokenHash", "createdByUserId", "expiresAt")
           VALUES ($1, $2, $3, $4, $5)"#,
    )
    .bind(new_id()?)
    .bind(space_id)
    .bind(token_hash(&token))
    .bind(user_id)
    .bind(expires_at)
    .execute(&mut *tx)
    .await?;
    let email = if send {
        let address = address.expect("send implies an address");
        let mut metadata = Map::new();
        metadata.insert(
            "spaceId".to_string(),
            Value::String(space_id.to_string()),
        );
        metadata.insert(
            "recipient".to_string(),
            Value::String(address.recipient.to_string()),
        );
        invitation_limits::record_sent_with(&mut tx, user_id, &metadata).await?;
        let inviter_name: String =
            sqlx::query_scalar(r#"SELECT name FROM "user" WHERE id = $1"#)
                .bind(user_id)
                .fetch_one(&mut *tx)
                .await?;
        Some(InviteMail {
            to: address.email.to_string(),
            space_name,
            inviter_name,
        })
    } else {
        None
    };
    tx.commit().await?;
    Ok(CreatedInvite {
        token,
        expires_at,
        email,
    })
}

/// `spaces/invites/cancel` writes (V9): every link of
/// the space that was not accepted is deleted; used
/// ones stay.
pub async fn cancel(pool: &PgPool, space_id: &str, user_id: &str) -> SpaceInviteResult<()> {
    let mut tx = system_tx::begin(
        pool,
        "cancel a space's invite links",
        Isolation::ReadCommitted,
    )
    .await?;
    lock_space(&mut tx, space_id).await?;
    space_members::require_owner(&mut tx, space_id, user_id).await?;
    sqlx::query(
        r#"DELETE FROM space_invites
           WHERE "spaceId" = $1 AND "acceptedAt" IS NULL"#,
    )
    .bind(space_id)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(())
}

struct FoundInvite {
    id: String,
    space_id: String,
    space_name: String,
    organization_id: String,
    is_default: bool,
    allowed_domains: Vec<String>,
    inviter_name: String,
    already_member: bool,
}

/// The invitee's lookup (V10): by token hash, the space
/// not being deleted, and the link open — or used by
/// this caller, who still belongs to the space.
async fn find_invite(
    conn: &mut PgConnection,
    token: &str,
    user_id: &str,
) -> SpaceInviteResult<FoundInvite> {
    let row = sqlx::query(
        r#"SELECT i.id, i."spaceId", i."acceptedAt", i."acceptedByUserId", i."expiresAt",
                  s.name AS space_name, s."organizationId", s."isDefault", s."deletingAt",
                  o."allowedDomains", u.name AS inviter_name
           FROM space_invites i
           JOIN spaces s ON s.id = i."spaceId"
           JOIN organization o ON o.id = s."organizationId"
           JOIN "user" u ON u.id = i."createdByUserId"
           WHERE i."tokenHash" = $1"#,
    )
    .bind(token_hash(token))
    .fetch_optional(&mut *conn)
    .await?;
    let Some(row) = row else {
        return Err(SpaceInviteError::InviteNotFound);
    };
    if row.try_get::<Option<chrono::NaiveDateTime>, _>("deletingAt")?.is_some() {
        return Err(SpaceInviteError::InviteNotFound);
    }
    let space_id: String = row.try_get("spaceId")?;
    let membership: Option<String> = sqlx::query_scalar(
        r#"SELECT id FROM space_members WHERE "spaceId" = $1 AND "userId" = $2"#,
    )
    .bind(&space_id)
    .bind(user_id)
    .fetch_optional(&mut *conn)
    .await?;
    let already_member = membership.is_some();
    let accepted_at: Option<chrono::NaiveDateTime> = row.try_get("acceptedAt")?;
    let expires_at: chrono::NaiveDateTime = row.try_get("expiresAt")?;
    let accepted_by: Option<String> = row.try_get("acceptedByUserId")?;
    let open = accepted_at.is_none() && expires_at > Utc::now().naive_utc();
    let used_by_self = accepted_by.as_deref() == Some(user_id) && already_member;
    if !open && !used_by_self {
        return Err(SpaceInviteError::InviteNotFound);
    }
    Ok(FoundInvite {
        id: row.try_get("id")?,
        space_id,
        space_name: row.try_get("space_name")?,
        organization_id: row.try_get("organizationId")?,
        is_default: row.try_get("isDefault")?,
        allowed_domains: row.try_get("allowedDomains")?,
        inviter_name: row.try_get("inviter_name")?,
        already_member,
    })
}

/// What a preview answers (V12).
pub struct PreviewInvite {
    pub space_id: String,
    pub space_name: String,
    pub inviter_name: String,
    pub already_member: bool,
}

/// `spaces/invites/preview` (V12): the names, changing
/// nothing; a non-member previews under the domain
/// rules (V11), read without locks.
pub async fn preview(
    pool: &PgPool,
    token: &str,
    user_id: &str,
    require_verified_email: bool,
) -> SpaceInviteResult<PreviewInvite> {
    let mut tx = system_tx::begin(
        pool,
        "preview a space invite for its invitee",
        Isolation::ReadCommitted,
    )
    .await?;
    let found = find_invite(&mut tx, token, user_id).await?;
    if !found.already_member {
        organization_members::enforce_join_domain(
            &mut tx,
            &found.organization_id,
            &found.allowed_domains,
            user_id,
            require_verified_email,
        )
        .await?;
    }
    Ok(PreviewInvite {
        space_id: found.space_id,
        space_name: found.space_name,
        inviter_name: found.inviter_name,
        already_member: found.already_member,
    })
}

/// What an accept committed (V18): whether this call
/// joined them (an existing member's accept joins no
/// one and leaves the link unused, V13).
pub struct AcceptedInvite {
    pub space_id: String,
    pub organization_id: String,
    pub joined: bool,
}

/// `spaces/invites/accept` (V13-V17): claim the link
/// and join the space, atomically.
pub async fn accept(
    pool: &PgPool,
    token: &str,
    user_id: &str,
    require_verified_email: bool,
) -> SpaceInviteResult<AcceptedInvite> {
    for attempt in 0..3 {
        match accept_once(pool, token, user_id, require_verified_email).await {
            Err(SpaceInviteError::Database(error))
                if attempt < 2 && system_tx::is_conflict(&error) =>
            {
                continue;
            }
            other => return other,
        }
    }
    unreachable!("the loop returns by the third attempt")
}

async fn accept_once(
    pool: &PgPool,
    token: &str,
    user_id: &str,
    require_verified_email: bool,
) -> SpaceInviteResult<AcceptedInvite> {
    let mut tx = system_tx::begin(
        pool,
        "join a space by invite",
        Isolation::Serializable,
    )
    .await?;
    let found = find_invite(&mut tx, token, user_id).await?;
    if found.already_member {
        let done = AcceptedInvite {
            space_id: found.space_id,
            organization_id: found.organization_id,
            joined: false,
        };
        tx.commit().await?;
        return Ok(done);
    }
    // A change to the allowed domains or to anyone's
    // role takes the organization's member lock, so a
    // join to a domain-limited organization waits for
    // one, before the space lock as everywhere else
    // (V11's lock order).
    if !found.allowed_domains.is_empty() {
        organization_members::lock(&mut tx, &found.organization_id).await?;
    }
    lock_space(&mut tx, &found.space_id).await?;
    let allowed_domains =
        organization_members::lock_join_checks(&mut tx, &found.organization_id, user_id).await?;
    // The locked values decide (V11): a domain added
    // meanwhile applies, and a refusal here never uses
    // the link up.
    organization_members::enforce_join_domain(
        &mut tx,
        &found.organization_id,
        &allowed_domains,
        user_id,
        require_verified_email,
    )
    .await?;
    let now = Utc::now();
    let claimed = sqlx::query(
        r#"UPDATE space_invites
           SET "acceptedAt" = $1, "acceptedByUserId" = $2
           WHERE id = $3 AND "acceptedAt" IS NULL AND "expiresAt" > $1"#,
    )
    .bind(now)
    .bind(user_id)
    .bind(&found.id)
    .execute(&mut *tx)
    .await?;
    let space = sqlx::query(
        r#"SELECT "deletingAt", "pausedAt" FROM spaces WHERE id = $1"#,
    )
    .bind(&found.space_id)
    .fetch_optional(&mut *tx)
    .await?;
    let Some(space) = space else {
        return Err(SpaceInviteError::InviteNotFound);
    };
    if claimed.rows_affected() != 1
        || space.try_get::<Option<chrono::NaiveDateTime>, _>("deletingAt")?.is_some()
    {
        return Err(SpaceInviteError::InviteNotFound);
    }
    // After the claim, in the same transaction: a paused
    // refusal rolls the claim back with everything (V14).
    if space.try_get::<Option<chrono::NaiveDateTime>, _>("pausedAt")?.is_some() {
        return Err(SpaceInviteError::Paused);
    }
    let existing: Option<String> = sqlx::query_scalar(
        r#"SELECT id FROM member
           WHERE "organizationId" = $1 AND "userId" = $2"#,
    )
    .bind(&found.organization_id)
    .bind(user_id)
    .fetch_optional(&mut *tx)
    .await?;
    if existing.is_none() {
        let member_id = new_id()?;
        sqlx::query(
            r#"INSERT INTO member ("id", "organizationId", "userId", "role", "createdAt")
               VALUES ($1, $2, $3, 'guest', $4)"#,
        )
        .bind(&member_id)
        .bind(&found.organization_id)
        .bind(user_id)
        .bind(now)
        .execute(&mut *tx)
        .await?;
        // The trigger adds every new member to the
        // default space; an invite opens one space only
        // (V16).
        if !found.is_default {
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
    // An invite into the default space finds the
    // trigger's row, which copied the member role; the
    // joiner's space role is `member` either way (V17).
    sqlx::query(
        r#"INSERT INTO space_members ("id", "spaceId", "organizationId", "userId", "role", "createdAt")
           VALUES ($1, $2, $3, $4, 'member', $5)
           ON CONFLICT ("spaceId", "userId") DO UPDATE SET role = 'member'"#,
    )
    .bind(new_id()?)
    .bind(&found.space_id)
    .bind(&found.organization_id)
    .bind(user_id)
    .bind(now)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(AcceptedInvite {
        space_id: found.space_id,
        organization_id: found.organization_id,
        joined: true,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn token_hash_is_the_sha256_hex_of_the_text() {
        // sha256("") and sha256("abc") reference digests.
        assert_eq!(
            token_hash(""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            token_hash("abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    #[test]
    fn created_invite_debug_never_shows_the_token() {
        let created = CreatedInvite {
            token: "super-secret-token".to_string(),
            expires_at: Utc::now(),
            email: None,
        };
        let shown = format!("{created:?}");
        assert!(!shown.contains("super-secret-token"), "{shown}");
        assert!(shown.contains("redacted"), "{shown}");
    }
}
