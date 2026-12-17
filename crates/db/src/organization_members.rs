//! Organization membership facts (ORG-2 B14-B25): the
//! shown role, the members lock, manager checks, the
//! member list, role changes, and allowed-domain edits.
//! TS source: `packages/db/src/spaces/organization-members.ts`.
//! Every transaction is a system transaction
//! (`system_tx::begin`); locks and checks name the
//! organization and the caller in SQL.

use chrono::NaiveDateTime;
use rakazo_contracts::ids::Id;
use rakazo_contracts::spaces::{
    OrganizationInvitation, OrganizationMember, OrganizationMembers, OrganizationRole,
    OrganizationRoleNonOwner, Person,
};
use sqlx::{ConnectOptions as _, PgConnection, PgPool, Row};

use crate::audit_events::{AuditActor, AuditEvent, AuditTarget};
use crate::lifecycle_mail::is_owner_role;
use crate::organizations::live_organization_sql;
use crate::system_tx::{self, Isolation};

/// The errors the organization procedures answer (B13-B25).
/// ORG-3 adds variants.
#[derive(Debug)]
pub enum OrgError {
    /// Not a (non-guest) member: the organization stays
    /// private, answered as a plain 404.
    NotFound,
    /// A plain member tried a manager's change.
    AdminRequired,
    /// The setRole target is not a non-guest member.
    MemberNotFound,
    /// The owner's role never changes.
    OwnerUnchangeable,
    /// The domain is not a plain host name, or the list is full.
    InvalidDomain { too_many: bool },
    /// The caller already owns the maximum live organizations.
    Limit,
    /// The database failed the call.
    Database(sqlx::Error),
}

impl From<sqlx::Error> for OrgError {
    fn from(error: sqlx::Error) -> Self {
        OrgError::Database(error)
    }
}

pub type OrgResult<T> = Result<T, OrgError>;

/// The role shown and checked for a stored Better Auth
/// role (M `organizationRole`): owner, else admin when a
/// comma part is exactly `admin`, else member.
pub fn shown_role(role: &str) -> OrganizationRole {
    if is_owner_role(role) {
        return OrganizationRole::Owner;
    }
    if role.split(',').map(str::trim).any(|part| part == "admin") {
        OrganizationRole::Admin
    } else {
        OrganizationRole::Member
    }
}

/// Serialize one organization's membership changes (M
/// `lockOrganizationMembers`): advisory xact lock on
/// `organization-members:<organizationId>`, taken first in
/// `set_role` and the domain edits so each check holds
/// until commit.
pub async fn lock(tx: &mut PgConnection, organization_id: &str) -> OrgResult<()> {
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
        .bind(format!("organization-members:{organization_id}"))
        .execute(tx)
        .await?;
    Ok(())
}

/// The caller's shown role in an organization: a non-guest
/// member of a live organization, else `None` (M
/// `memberRole`).
pub async fn role(
    conn: &mut PgConnection,
    organization_id: &str,
    user_id: &str,
) -> OrgResult<Option<OrganizationRole>> {
    let live = live_organization_sql("m.\"organizationId\"");
    let row = sqlx::query(sqlx::AssertSqlSafe(format!(
        r#"SELECT m.role FROM member m
           WHERE m."organizationId" = $1 AND m."userId" = $2
             AND m.role <> 'guest' AND {live}"#
    )))
    .bind(organization_id)
    .bind(user_id)
    .fetch_optional(&mut *conn)
    .await?;
    match row {
        Some(row) => Ok(Some(shown_role(&row.try_get::<String, _>("role")?))),
        None => Ok(None),
    }
}

/// The caller's role when they may manage: non-members are
/// `NotFound` (the organization stays private), plain
/// members `AdminRequired` (M `requireManager`).
pub async fn require_manager(
    conn: &mut PgConnection,
    organization_id: &str,
    user_id: &str,
) -> OrgResult<OrganizationRole> {
    match role(conn, organization_id, user_id).await? {
        None => Err(OrgError::NotFound),
        Some(OrganizationRole::Member) => Err(OrgError::AdminRequired),
        Some(shown) => Ok(shown),
    }
}

fn id_of(value: &str) -> Id {
    Id::new(value.to_owned()).unwrap_or_else(|_| Id::new("unknown").expect("non-empty"))
}

fn iso_ms(at: NaiveDateTime) -> String {
    at.format("%Y-%m-%dT%H:%M:%S%.3fZ").to_string()
}

/// The members of one organization (B14-B17): every
/// non-guest, plus a guest who still owns a space here (a
/// removal that stopped part way), ordered owner, admin,
/// member, then by member creation and id. Managers also
/// see the still-open invitations.
pub async fn list(
    pool: &PgPool,
    organization_id: &str,
    user_id: &str,
) -> OrgResult<OrganizationMembers> {
    let mut tx = system_tx::begin(
        pool,
        "list an organization's members for one of them",
        Isolation::ReadCommitted,
    )
    .await?;
    let shown = role(&mut tx, organization_id, user_id)
        .await?
        .ok_or(OrgError::NotFound)?;
    let can_manage = shown != OrganizationRole::Member;
    let rows = sqlx::query(
        r#"SELECT m."userId", m.role, u.name, u.email, u.image
           FROM member m
           JOIN "user" u ON u.id = m."userId"
           WHERE m."organizationId" = $1
             AND (m.role <> 'guest'
                  OR EXISTS (SELECT 1 FROM space_members sm
                             WHERE sm."userId" = m."userId"
                               AND sm."organizationId" = m."organizationId"
                               AND sm.role LIKE '%owner%'))
           ORDER BY m."createdAt" ASC, m.id ASC"#,
    )
    .bind(organization_id)
    .fetch_all(&mut *tx)
    .await?;
    let mut members: Vec<(u8, OrganizationMember)> = Vec::with_capacity(rows.len());
    for row in rows {
        let stored_role: String = row.try_get("role")?;
        let member_user_id: String = row.try_get("userId")?;
        let shown_member = shown_role(&stored_role);
        let manageable =
            can_manage && shown_member != OrganizationRole::Owner && member_user_id != user_id;
        let rank = match shown_member {
            OrganizationRole::Owner => 0,
            OrganizationRole::Admin => 1,
            OrganizationRole::Member => 2,
        };
        members.push((
            rank,
            OrganizationMember {
                person: Person {
                    user_id: id_of(&member_user_id),
                    name: row.try_get("name")?,
                    email: row.try_get("email")?,
                    image: row.try_get("image")?,
                },
                role: shown_member,
                manageable,
                // A listed guest is a removal that stopped
                // part way: removing again finishes it, but
                // the role itself does not change.
                role_changeable: manageable && stored_role != "guest",
            },
        ));
    }
    members.sort_by_key(|(rank, _)| *rank);
    let invitations = if can_manage {
        let rows = sqlx::query(
            r#"SELECT id, email, "expiresAt" FROM invitation
               WHERE "organizationId" = $1 AND status = 'pending'
                 AND "expiresAt" > clock_timestamp()::timestamp
               ORDER BY "createdAt" ASC"#,
        )
        .bind(organization_id)
        .fetch_all(&mut *tx)
        .await?;
        let mut out = Vec::with_capacity(rows.len());
        for row in rows {
            let id: String = row.try_get("id")?;
            out.push(OrganizationInvitation {
                email: row.try_get("email")?,
                url: String::new(),
                expires_at: iso_ms(row.try_get::<NaiveDateTime, _>("expiresAt")?),
                id: id_of(&id),
            });
        }
        out
    } else {
        Vec::new()
    };
    let allowed_domains: Vec<String> =
        sqlx::query_scalar(r#"SELECT "allowedDomains" FROM organization WHERE id = $1"#)
            .bind(organization_id)
            .fetch_one(&mut *tx)
            .await?;
    tx.commit().await?;
    Ok(OrganizationMembers {
        members: members.into_iter().map(|(_, member)| member).collect(),
        invitations,
        can_manage,
        allowed_domains,
    })
}

/// Withdraw the pending invitations someone sent to an
/// organization, once they cannot invite (B20).
async fn cancel_invitations_by(
    tx: &mut PgConnection,
    organization_id: &str,
    inviter_id: &str,
) -> OrgResult<()> {
    sqlx::query(
        r#"UPDATE invitation SET status = 'canceled'
           WHERE "organizationId" = $1 AND "inviterId" = $2 AND status = 'pending'"#,
    )
    .bind(organization_id)
    .bind(inviter_id)
    .execute(tx)
    .await?;
    Ok(())
}

/// Change a member's role between admin and member
/// (B18-B20): the members lock first, then the manager
/// check, then the target checks. Demoting to member
/// cancels the target's pending invitations here.
pub async fn set_role(
    pool: &PgPool,
    organization_id: &str,
    user_id: &str,
    member_user_id: &str,
    new_role: OrganizationRoleNonOwner,
) -> OrgResult<()> {
    let mut tx = system_tx::begin(
        pool,
        "change an organization member's role",
        Isolation::ReadCommitted,
    )
    .await?;
    lock(&mut tx, organization_id).await?;
    require_manager(&mut tx, organization_id, user_id).await?;
    let target = role(&mut tx, organization_id, member_user_id)
        .await?
        .ok_or(OrgError::MemberNotFound)?;
    if target == OrganizationRole::Owner {
        return Err(OrgError::OwnerUnchangeable);
    }
    let role_text = match new_role {
        OrganizationRoleNonOwner::Admin => "admin",
        OrganizationRoleNonOwner::Member => "member",
    };
    sqlx::query(
        r#"UPDATE member SET role = $3
           WHERE "organizationId" = $1 AND "userId" = $2"#,
    )
    .bind(organization_id)
    .bind(member_user_id)
    .bind(role_text)
    .execute(&mut *tx)
    .await?;
    if new_role == OrganizationRoleNonOwner::Member {
        cancel_invitations_by(&mut tx, organization_id, member_user_id).await?;
    }
    tx.commit().await?;
    Ok(())
}

/// The first step of an organization removal (ORG-6 O1,
/// O2): under the members lock, the caller must manage
/// and must not name themselves; the target becomes a
/// guest at once, the invitations they sent are
/// cancelled, and so are the open ones to their address.
/// A second call finds them a guest already (O5).
pub async fn revoke(
    pool: &PgPool,
    organization_id: &str,
    user_id: &str,
    member_user_id: &str,
) -> OrgResult<()> {
    let mut tx = system_tx::begin(
        pool,
        "revoke an organization member",
        Isolation::ReadCommitted,
    )
    .await?;
    lock(&mut tx, organization_id).await?;
    require_manager(&mut tx, organization_id, user_id).await?;
    if member_user_id == user_id {
        return Err(OrgError::AdminRequired);
    }
    let target_role: Option<String> = sqlx::query_scalar(
        r#"SELECT role FROM member
            WHERE "organizationId" = $1 AND "userId" = $2"#,
    )
    .bind(organization_id)
    .bind(member_user_id)
    .fetch_optional(&mut *tx)
    .await?;
    let Some(target_role) = target_role else {
        return Err(OrgError::MemberNotFound);
    };
    if crate::lifecycle_mail::is_owner_role(&target_role) {
        return Err(OrgError::OwnerUnchangeable);
    }
    if target_role != "guest" {
        sqlx::query(
            r#"UPDATE member SET role = 'guest'
                WHERE "organizationId" = $1 AND "userId" = $2"#,
        )
        .bind(organization_id)
        .bind(member_user_id)
        .execute(&mut *tx)
        .await?;
    }
    cancel_invitations_by(&mut tx, organization_id, member_user_id).await?;
    let removed_email: Option<String> =
        sqlx::query_scalar(r#"SELECT email FROM "user" WHERE id = $1"#)
            .bind(member_user_id)
            .fetch_optional(&mut *tx)
            .await?;
    if let Some(email) = removed_email {
        let normalized = crate::organization_invitations::normalize_email(&email);
        sqlx::query(
            r#"UPDATE invitation SET status = 'canceled'
                WHERE "organizationId" = $1 AND email = $2 AND status = 'pending'"#,
        )
        .bind(organization_id)
        .bind(&normalized)
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await?;
    Ok(())
}

/// The last step of an organization removal (O4): a
/// guest who belongs to no space of the organization
/// any more leaves the member list.
pub async fn forget_revoked(pool: &PgPool, organization_id: &str, member_user_id: &str) -> OrgResult<()> {
    sqlx::query(
        r#"DELETE FROM member
            WHERE "organizationId" = $1 AND "userId" = $2 AND role = 'guest'
              AND NOT EXISTS (SELECT 1 FROM space_members sm
                               WHERE sm."organizationId" = $1 AND sm."userId" = $2)"#,
    )
    .bind(organization_id)
    .bind(member_user_id)
    .execute(pool)
    .await?;
    Ok(())
}

/// `normalizeAllowedDomain` (B22): lowercase, one leading
/// `@` dropped, at most 200 characters, at least two
/// labels of 1–63 `a-z0-9-` not starting or ending with
/// `-`, never `messaging.invalid`.
pub fn normalize_allowed_domain(raw: &str) -> Option<String> {
    let lowered = raw.trim().to_lowercase();
    let domain = lowered.strip_prefix('@').unwrap_or(&lowered);
    if domain.is_empty() || domain.len() > 200 || domain == "messaging.invalid" {
        return None;
    }
    let labels: Vec<&str> = domain.split('.').collect();
    let valid = labels.len() >= 2
        && labels.iter().all(|label| {
            !label.is_empty()
                && label.len() <= 63
                && !label.starts_with('-')
                && !label.ends_with('-')
                && label
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        });
    valid.then(|| domain.to_owned())
}

/// Add or remove one allowed domain (B22-B25) under the
/// members lock; a real change audits in the same
/// transaction. Returns the stored list and whether it
/// changed (the caller signals only then).
pub async fn change_domain(
    pool: &PgPool,
    organization_id: &str,
    user_id: &str,
    raw_domain: &str,
    add: bool,
) -> OrgResult<(Vec<String>, bool)> {
    let domain = if add {
        normalize_allowed_domain(raw_domain).ok_or(OrgError::InvalidDomain { too_many: false })?
    } else {
        // A stored value that would not pass today's rules
        // can still be removed (B24).
        normalize_allowed_domain(raw_domain).unwrap_or_else(|| raw_domain.trim().to_lowercase())
    };
    let mut tx = system_tx::begin(
        pool,
        "change an organization's allowed email domains",
        Isolation::ReadCommitted,
    )
    .await?;
    lock(&mut tx, organization_id).await?;
    require_manager(&mut tx, organization_id, user_id).await?;
    let current: Vec<String> =
        sqlx::query_scalar(r#"SELECT "allowedDomains" FROM organization WHERE id = $1 FOR UPDATE"#)
            .bind(organization_id)
            .fetch_one(&mut *tx)
            .await?;
    let domains: Vec<String> = if add {
        if current.contains(&domain) {
            current.clone()
        } else if current.len() >= 20 {
            return Err(OrgError::InvalidDomain { too_many: true });
        } else {
            let mut next = current.clone();
            next.push(domain.clone());
            next
        }
    } else if current.contains(&domain) {
        current
            .iter()
            .filter(|existing| existing.as_str() != domain)
            .cloned()
            .collect()
    } else {
        current.clone()
    };
    if domains == current {
        return Ok((current, false));
    }
    sqlx::query(r#"UPDATE organization SET "allowedDomains" = $2 WHERE id = $1"#)
        .bind(organization_id)
        .bind(&domains)
        .execute(&mut *tx)
        .await?;
    let mut event = AuditEvent::new(
        "organization.allowed_domains.updated",
        AuditActor::user(user_id),
    );
    event.organization_id = Some(organization_id.to_owned());
    event.target = Some(AuditTarget::new("organization").with_id(Some(organization_id)));
    let operation = if add { "add" } else { "remove" };
    event.metadata.insert(
        "operation".to_string(),
        serde_json::Value::String(operation.to_string()),
    );
    event
        .metadata
        .insert("domain".to_string(), serde_json::Value::String(domain));
    event.metadata.insert(
        "domains".to_string(),
        serde_json::Value::Number(domains.len().into()),
    );
    let url = pool.connect_options().to_url_lossy();
    let bypass_key = crate::row_security::rls_bypass_key(Some(url.as_str()));
    crate::audit_events::record_in(&mut tx, &bypass_key, &event).await?;
    tx.commit().await?;
    Ok((domains, true))
}

/// TS `emailMatchesAllowedDomains`
/// (`organization-domains.ts`): any address when the
/// list is empty, else only an address whose whole
/// domain is listed, so a subdomain or a look-alike
/// suffix never matches.
pub fn email_matches_allowed_domains(email: &str, allowed_domains: &[String]) -> bool {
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

/// TS `requireInvitableAddress` (M:363-382): an address
/// a manager may invite to the organization or one of
/// its spaces — on an allowed domain, or belonging to a
/// non-guest member (literal `lower()` equality: an
/// underscore in an address is no wildcard).
pub async fn require_invitable(
    conn: &mut PgConnection,
    organization_id: &str,
    email: &str,
) -> Result<(), crate::organization_invitations::InviteError> {
    use crate::organization_invitations::InviteError;
    let allowed_domains: Vec<String> = sqlx::query_scalar(
        r#"SELECT "allowedDomains" FROM organization WHERE id = $1"#,
    )
    .bind(organization_id)
    .fetch_one(&mut *conn)
    .await?;
    if email_matches_allowed_domains(email, &allowed_domains) {
        return Ok(());
    }
    let member: Option<String> = sqlx::query_scalar(
        r#"SELECT m.id FROM member m
           JOIN "user" u ON u.id = m."userId"
           WHERE m."organizationId" = $1 AND m.role <> 'guest'
             AND lower(u.email) = lower($2)
           LIMIT 1"#,
    )
    .bind(organization_id)
    .bind(email)
    .fetch_optional(&mut *conn)
    .await?;
    if member.is_none() {
        return Err(InviteError::DomainNotAllowedManager);
    }
    Ok(())
}

/// TS `enforceSpaceInviteDomain` (M:388-415): someone
/// joining from outside an organization that limits
/// its domains needs an address on one of them,
/// proven when the server sends mail. Its own members
/// may join any of its spaces.
pub async fn enforce_join_domain(
    conn: &mut PgConnection,
    organization_id: &str,
    allowed_domains: &[String],
    user_id: &str,
    require_verified: bool,
) -> Result<(), crate::organization_invitations::InviteError> {
    use crate::organization_invitations::InviteError;
    if allowed_domains.is_empty() {
        return Ok(());
    }
    let member: Option<String> = sqlx::query_scalar(
        r#"SELECT id FROM member
           WHERE "organizationId" = $1 AND "userId" = $2 AND role <> 'guest'"#,
    )
    .bind(organization_id)
    .bind(user_id)
    .fetch_optional(&mut *conn)
    .await?;
    if member.is_some() {
        return Ok(());
    }
    let caller: Option<(String, bool)> =
        sqlx::query_as(r#"SELECT email, "emailVerified" FROM "user" WHERE id = $1"#)
            .bind(user_id)
            .fetch_optional(&mut *conn)
            .await?;
    let Some((email, verified)) = caller else {
        return Err(InviteError::DomainNotAllowedInvitee);
    };
    if !email_matches_allowed_domains(&email, allowed_domains) {
        return Err(InviteError::DomainNotAllowedInvitee);
    }
    if require_verified && !verified {
        return Err(InviteError::EmailNotVerified);
    }
    Ok(())
}

/// TS `lockJoinChecks` (M:340-357): row-lock the
/// organization always and, when it limits domains, the
/// caller's user and member rows, so the domain and
/// address an earlier check read are still current at
/// the claim. Answers the locked allowed domains.
pub async fn lock_join_checks(
    tx: &mut PgConnection,
    organization_id: &str,
    user_id: &str,
) -> Result<Vec<String>, crate::organization_invitations::InviteError> {
    let domains: Option<Vec<String>> = sqlx::query_scalar(
        r#"SELECT "allowedDomains" FROM organization WHERE id = $1 FOR SHARE"#,
    )
    .bind(organization_id)
    .fetch_optional(&mut *tx)
    .await?;
    let domains = domains.unwrap_or_default();
    if !domains.is_empty() {
        sqlx::query(r#"SELECT id FROM "user" WHERE id = $1 FOR SHARE"#)
            .bind(user_id)
            .execute(&mut *tx)
            .await?;
        sqlx::query(
            r#"SELECT id FROM member
               WHERE "organizationId" = $1 AND "userId" = $2 FOR SHARE"#,
        )
        .bind(organization_id)
        .bind(user_id)
        .execute(&mut *tx)
        .await?;
    }
    Ok(domains)
}
