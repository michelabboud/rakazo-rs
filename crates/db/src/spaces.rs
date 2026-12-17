//! Spaces a member creates, renames and scopes
//! (ORG-4). TS source:
//! `createSpaceForMember` / `homeOrganizationId` /
//! `renameSpaceForMember` / `fallbackSpaceForMember` in
//! `packages/db/src/spaces/spaces.ts`.
//!
//! A space is a privacy boundary inside one
//! organization; the caller creates it in the
//! organization of the space they are acting from, or —
//! as a guest there — in their oldest own organization.
//! The owning tool (`create_space`, TOOL-25) calls the
//! same `create_for_member`.

use chrono::{NaiveDateTime, Utc};
use rakazo_auth::content_rows::MasterKey;
use sqlx::{PgConnection, PgPool, Row};

use crate::lifecycle_mail::is_owner_role;
use crate::organizations::live_organization_sql;
use crate::own_space;
use crate::system_tx::{self, Isolation};

/// Spaces one person may belong to in one organization
/// (M4; also ORG-3's landing rule).
pub const MAX_SPACES_PER_MEMBER: i64 = 32;

/// The refusals of the space procedures, in TS
/// `ClientError` terms; each variant's `Display` is the
/// rule's text. The RPC layer maps codes.
#[derive(Debug, thiserror::Error)]
pub enum SpaceError {
    #[error("Space name must be readable and between 1 and 60 characters")]
    Name,
    #[error("Space limit reached")]
    LimitReached,
    #[error("Space deletion is already in progress")]
    BeingDeleted,
    /// A membership the caller needs is not there
    /// (create's home organization, rename's current
    /// space): answered as a plain 404, so the resource
    /// stays private (TS `IsolationError`).
    #[error("Resource not found")]
    ResourceNotFound,
    #[error("Space not found")]
    NotFound,
    #[error("This space is paused")]
    Paused,
    #[error("Only the space owner can rename it")]
    CannotRename,
    #[error("Only the space owner can do that")]
    OwnerRequired,
    #[error("Member not found")]
    MemberNotFound,
    #[error(transparent)]
    Database(#[from] sqlx::Error),
}

pub type SpaceResult<T> = Result<T, SpaceError>;

/// TS `normalizeSpaceName`: trimmed, 1 to 60 UTF-16
/// units, and a readable display name (M1).
pub fn normalize_name(raw: &str) -> SpaceResult<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || crate::text_limits::utf16_len(trimmed) > 60
        || rakazo_auth::social::display_name(Some(trimmed), "").is_empty()
    {
        return Err(SpaceError::Name);
    }
    Ok(trimmed.to_string())
}

/// The bare-id advisory lock every space mutation takes
/// (deletion, handover, pausing, bot and group
/// creation): always before any row of the space, and
/// after the organization locks.
pub async fn lock_space(tx: &mut PgConnection, space_id: &str) -> SpaceResult<()> {
    system_tx::lock_name(tx, space_id).await?;
    Ok(())
}

/// Serialize one organization's space creations and
/// deletions against each other.
pub async fn lock_organization_spaces(
    tx: &mut PgConnection,
    organization_id: &str,
) -> SpaceResult<()> {
    system_tx::lock_name(tx, &format!("organization-spaces:{organization_id}")).await?;
    Ok(())
}

/// What one membership in a named space looks like (M7):
/// the caller belongs there, and the space is not
/// paused.
pub struct SpaceState {
    pub organization_id: String,
    /// The stored `space_members.role` text.
    pub role: String,
    pub name: String,
    pub is_default: bool,
    pub deleting_at: Option<NaiveDateTime>,
    pub paused_at: Option<NaiveDateTime>,
}

/// The caller's standing in one named space: no row is
/// `NotFound` ("Space not found"), a paused space is
/// `Paused` (M7).
pub async fn member_scope(
    conn: &mut PgConnection,
    space_id: &str,
    user_id: &str,
) -> SpaceResult<SpaceState> {
    let row = sqlx::query(
        r#"SELECT sm."organizationId", sm.role, s.name, s."isDefault",
                  s."deletingAt", s."pausedAt"
           FROM space_members sm
           JOIN spaces s ON s.id = sm."spaceId"
           WHERE sm."spaceId" = $1 AND sm."userId" = $2"#,
    )
    .bind(space_id)
    .bind(user_id)
    .fetch_optional(&mut *conn)
    .await?;
    let Some(row) = row else {
        return Err(SpaceError::NotFound);
    };
    let state = SpaceState {
        organization_id: row.try_get("organizationId")?,
        role: row.try_get("role")?,
        name: row.try_get("name")?,
        is_default: row.try_get("isDefault")?,
        deleting_at: row.try_get("deletingAt")?,
        paused_at: row.try_get("pausedAt")?,
    };
    if state.paused_at.is_some() {
        return Err(SpaceError::Paused);
    }
    Ok(state)
}

/// The organization whose spaces a person sees around
/// the given one: its own, unless they are a guest
/// there, in which case their oldest own live
/// organization (M2). No such organization is
/// `ResourceNotFound`.
async fn home_organization_id(
    tx: &mut PgConnection,
    user_id: &str,
    current_space_id: &str,
) -> SpaceResult<String> {
    let row = sqlx::query(
        r#"SELECT sm."organizationId", m.role
           FROM space_members sm
           JOIN member m ON m."organizationId" = sm."organizationId"
                        AND m."userId" = sm."userId"
           WHERE sm."spaceId" = $1 AND sm."userId" = $2"#,
    )
    .bind(current_space_id)
    .bind(user_id)
    .fetch_optional(&mut *tx)
    .await?;
    let Some(row) = row else {
        return Err(SpaceError::ResourceNotFound);
    };
    let organization_id: String = row.try_get("organizationId")?;
    let role: String = row.try_get("role")?;
    if role != "guest" {
        return Ok(organization_id);
    }
    let live = live_organization_sql("m.\"organizationId\"");
    let rows = sqlx::query(sqlx::AssertSqlSafe(format!(
        r#"SELECT m."organizationId", m.role FROM member m
           WHERE m."userId" = $1 AND {live}
           ORDER BY m."createdAt" ASC, m.id ASC"#
    )))
    .bind(user_id)
    .fetch_all(&mut *tx)
    .await?;
    for row in rows {
        let role: String = row.try_get("role")?;
        if is_owner_role(&role) {
            return Ok(row.try_get("organizationId")?);
        }
    }
    Err(SpaceError::ResourceNotFound)
}

/// What a creation needs (M2).
pub struct NewSpace<'a> {
    pub user_id: &'a str,
    /// The space the caller is acting from.
    pub current_space_id: &'a str,
    pub name: &'a str,
}

/// A created space (M6's id and name, plus where it
/// landed for the caller's signals).
pub struct CreatedSpace {
    pub id: String,
    pub name: String,
    pub organization_id: String,
}

/// `spaces/create` (M1-M5): serializable, three attempts
/// over conflicts. No audit or signal here — the caller
/// records those after the commit.
pub async fn create_for_member(
    pool: &PgPool,
    new_space: &NewSpace<'_>,
    masters: Option<&[MasterKey]>,
) -> SpaceResult<CreatedSpace> {
    let name = normalize_name(new_space.name)?;
    for attempt in 0..3 {
        match create_once(pool, new_space, &name, masters).await {
            Err(SpaceError::Database(error)) if attempt < 2 && system_tx::is_conflict(&error) => {
                continue;
            }
            other => return other,
        }
    }
    unreachable!("the loop returns by the third attempt")
}

async fn create_once(
    pool: &PgPool,
    new_space: &NewSpace<'_>,
    name: &str,
    masters: Option<&[MasterKey]>,
) -> SpaceResult<CreatedSpace> {
    let mut tx = system_tx::begin(
        pool,
        "create a Space for its member",
        Isolation::Serializable,
    )
    .await?;
    let organization_id =
        home_organization_id(&mut tx, new_space.user_id, new_space.current_space_id).await?;
    lock_organization_spaces(&mut tx, &organization_id).await?;
    // A deletion of the organization walks its default
    // space first; creating under one is refused (M3).
    let deleting: i64 = sqlx::query_scalar(
        r#"SELECT count(*) FROM spaces
           WHERE "organizationId" = $1 AND "isDefault" AND "deletingAt" IS NOT NULL"#,
    )
    .bind(&organization_id)
    .fetch_one(&mut *tx)
    .await?;
    if deleting > 0 {
        return Err(SpaceError::BeingDeleted);
    }
    let count: i64 = sqlx::query_scalar(
        r#"SELECT count(*) FROM space_members
           WHERE "userId" = $1 AND "organizationId" = $2"#,
    )
    .bind(new_space.user_id)
    .bind(&organization_id)
    .fetch_one(&mut *tx)
    .await?;
    if count >= MAX_SPACES_PER_MEMBER {
        return Err(SpaceError::LimitReached);
    }
    let space_id = own_space::insert(
        &mut tx,
        &own_space::OwnSpace {
            organization_id: &organization_id,
            user_id: new_space.user_id,
            name,
            now: Utc::now(),
            masters,
        },
    )
    .await?;
    tx.commit().await?;
    Ok(CreatedSpace {
        id: space_id,
        name: name.to_string(),
        organization_id,
    })
}

/// `spaces/rename` (M8): the caller belongs to the
/// actor's space and owns the target in the same
/// organization; the target is not being deleted. The
/// name is validated before the transaction, as TS
/// does; membership and the pause check happen in the
/// caller's `member_scope` before this runs (M7).
pub async fn rename(
    pool: &PgPool,
    current_space_id: &str,
    user_id: &str,
    space_id: &str,
    raw_name: &str,
) -> SpaceResult<String> {
    let name = normalize_name(raw_name)?;
    for attempt in 0..3 {
        match rename_once(pool, current_space_id, user_id, space_id, &name).await {
            Err(SpaceError::Database(error)) if attempt < 2 && system_tx::is_conflict(&error) => {
                continue;
            }
            other => return other,
        }
    }
    unreachable!("the loop returns by the third attempt")
}

async fn rename_once(
    pool: &PgPool,
    current_space_id: &str,
    user_id: &str,
    space_id: &str,
    name: &str,
) -> SpaceResult<String> {
    let mut tx = system_tx::begin(pool, "rename a space", Isolation::Serializable).await?;
    lock_space(&mut tx, space_id).await?;
    let current_org: Option<String> = sqlx::query_scalar(
        r#"SELECT "organizationId" FROM space_members
           WHERE "spaceId" = $1 AND "userId" = $2"#,
    )
    .bind(current_space_id)
    .bind(user_id)
    .fetch_optional(&mut *tx)
    .await?;
    let Some(current_org) = current_org else {
        return Err(SpaceError::ResourceNotFound);
    };
    let target = sqlx::query(
        r#"SELECT sm."organizationId", sm.role, s."deletingAt"
           FROM space_members sm
           JOIN spaces s ON s.id = sm."spaceId"
           WHERE sm."spaceId" = $1 AND sm."userId" = $2"#,
    )
    .bind(space_id)
    .bind(user_id)
    .fetch_optional(&mut *tx)
    .await?;
    let Some(target) = target else {
        return Err(SpaceError::NotFound);
    };
    let target_org: String = target.try_get("organizationId")?;
    if target_org != current_org {
        return Err(SpaceError::NotFound);
    }
    // The owner's exact stored role renames (M8, trap:
    // no comma rule here).
    let role: String = target.try_get("role")?;
    if role != "owner" {
        return Err(SpaceError::CannotRename);
    }
    let deleting_at: Option<NaiveDateTime> = target.try_get("deletingAt")?;
    if deleting_at.is_some() {
        return Err(SpaceError::BeingDeleted);
    }
    sqlx::query(r#"UPDATE spaces SET name = $1 WHERE id = $2"#)
        .bind(name)
        .bind(space_id)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(name.to_string())
}

/// The space a member lands in after leaving or
/// deleting one: their own default space first, then
/// the oldest they own, then the oldest they belong to
/// (TS `fallbackSpaceForMember`; ORG-6 and ORG-7 use
/// it). Spaces being deleted do not count.
pub async fn fallback_space(
    conn: &mut PgConnection,
    user_id: &str,
    except_space_id: Option<&str>,
) -> SpaceResult<Option<String>> {
    let rows = sqlx::query(
        r#"SELECT sm."spaceId", sm.role, s."isDefault"
           FROM space_members sm
           JOIN spaces s ON s.id = sm."spaceId"
           WHERE sm."userId" = $1 AND s."deletingAt" IS NULL
             AND ($2::text IS NULL OR sm."spaceId" <> $2)
           ORDER BY sm."createdAt" ASC, sm.id ASC"#,
    )
    .bind(user_id)
    .bind(except_space_id)
    .fetch_all(&mut *conn)
    .await?;
    let mut owned_default: Option<String> = None;
    let mut owned_first: Option<String> = None;
    let mut first: Option<String> = None;
    for row in rows {
        let space_id: String = row.try_get("spaceId")?;
        let role: String = row.try_get("role")?;
        let is_default: bool = row.try_get("isDefault")?;
        if first.is_none() {
            first = Some(space_id.clone());
        }
        if is_owner_role(&role) {
            if owned_first.is_none() {
                owned_first = Some(space_id.clone());
            }
            if is_default && owned_default.is_none() {
                owned_default = Some(space_id);
            }
        }
    }
    Ok(owned_default.or(owned_first).or(first))
}
