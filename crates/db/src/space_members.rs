//! A space's members: list them and add one (ORG-4).
//! TS source: `listSpaceMembers` / `addSpaceMember` in
//! `packages/db/src/spaces/space-members.ts`.
//!
//! Adding is owner-only, and both people must still be
//! full members of the space's organization: a guest
//! owner (whose removal has not finished) adds nobody,
//! and a guest or stranger cannot be added.

use chrono::Utc;
use rakazo_contracts::ids::Id;
use rakazo_contracts::spaces::{Person, SpaceMember, SpaceMembers, SpaceRole};
use sqlx::{PgConnection, PgPool, Row};

use crate::lifecycle_mail::is_owner_role;
use crate::spaces::{SpaceError, SpaceResult, lock_space};
use crate::system_tx::{self, Isolation};

fn id_of(value: &str) -> Id {
    Id::new(value.to_owned()).unwrap_or_else(|_| Id::new("unknown").expect("non-empty"))
}

/// The space owner's check (M13): the comma-listed owner
/// role in the space, else `OwnerRequired`.
pub async fn require_owner(
    conn: &mut PgConnection,
    space_id: &str,
    user_id: &str,
) -> SpaceResult<()> {
    let role: Option<String> = sqlx::query_scalar(
        r#"SELECT role FROM space_members
           WHERE "spaceId" = $1 AND "userId" = $2"#,
    )
    .bind(space_id)
    .bind(user_id)
    .fetch_optional(&mut *conn)
    .await?;
    match role {
        Some(role) if is_owner_role(&role) => Ok(()),
        _ => Err(SpaceError::OwnerRequired),
    }
}

struct MemberRow {
    user_id: String,
    name: String,
    email: String,
    image: Option<String>,
    space_role: String,
    member_role: String,
    organization_id: String,
    organization_name: String,
    space_name: String,
}

/// `spaces/members/list` (M10-M12): every member of the
/// space, owner first; only the owner also sees the open
/// invite count, who else could be added, and the
/// organization's name. The caller's own membership was
/// already checked by `member_scope`; a caller without
/// one reads `NotFound` here as well.
pub async fn list(pool: &PgPool, space_id: &str, user_id: &str) -> SpaceResult<SpaceMembers> {
    let mut tx = system_tx::begin(
        pool,
        "list a space's members for one of them",
        Isolation::ReadCommitted,
    )
    .await?;
    let rows = sqlx::query(
        r#"SELECT sm."userId", sm.role AS space_role, s.name AS space_name,
                  s."organizationId", o.name AS org_name, m.role AS member_role,
                  u.name, u.email, u.image
           FROM space_members sm
           JOIN spaces s ON s.id = sm."spaceId"
           JOIN organization o ON o.id = s."organizationId"
           JOIN member m ON m."organizationId" = sm."organizationId"
                        AND m."userId" = sm."userId"
           JOIN "user" u ON u.id = sm."userId"
           WHERE sm."spaceId" = $1
           ORDER BY sm."createdAt" ASC, sm.id ASC"#,
    )
    .bind(space_id)
    .fetch_all(&mut *tx)
    .await?;
    let mut members: Vec<MemberRow> = Vec::with_capacity(rows.len());
    for row in rows {
        members.push(MemberRow {
            user_id: row.try_get("userId")?,
            name: row.try_get("name")?,
            email: row.try_get("email")?,
            image: row.try_get("image")?,
            space_role: row.try_get("space_role")?,
            member_role: row.try_get("member_role")?,
            organization_id: row.try_get("organizationId")?,
            organization_name: row.try_get("org_name")?,
            space_name: row.try_get("space_name")?,
        });
    }
    let Some(self_row) = members.iter().find(|m| m.user_id == user_id) else {
        return Err(SpaceError::NotFound);
    };
    let can_manage = is_owner_role(&self_row.space_role);
    let space_name = self_row.space_name.clone();
    let organization_id = self_row.organization_id.clone();
    let organization_name = self_row.organization_name.clone();
    let caller_is_guest = self_row.member_role == "guest";
    // Owner first, then the order above held (the TS
    // stable sort by owner-ness).
    let mut owners: Vec<&MemberRow> = members
        .iter()
        .filter(|m| is_owner_role(&m.space_role))
        .collect();
    let others: Vec<&MemberRow> = members
        .iter()
        .filter(|m| !is_owner_role(&m.space_role))
        .collect();
    owners.extend(others);
    let member_dtos: Vec<SpaceMember> = owners
        .iter()
        .map(|m| SpaceMember {
            person: Person {
                user_id: id_of(&m.user_id),
                name: m.name.clone(),
                email: m.email.clone(),
                image: m.image.clone(),
            },
            role: if is_owner_role(&m.space_role) {
                SpaceRole::Owner
            } else {
                SpaceRole::Member
            },
            guest: Some(m.member_role == "guest"),
        })
        .collect();
    if !can_manage {
        return Ok(SpaceMembers {
            space_name,
            members: member_dtos,
            can_manage,
            open_invites: Some(0),
            addable: None,
            organization_name: None,
        });
    }
    let open_invites: i64 = sqlx::query_scalar(
        r#"SELECT count(*) FROM space_invites
           WHERE "spaceId" = $1 AND "acceptedAt" IS NULL AND "expiresAt" > now()"#,
    )
    .bind(space_id)
    .fetch_one(&mut *tx)
    .await?;
    // Only a full member of the organization sees who
    // else is in it (M12).
    let addable: Vec<Person> = if caller_is_guest {
        Vec::new()
    } else {
        let rows = sqlx::query(
            r#"SELECT m."userId", u.name, u.email, u.image
               FROM member m
               JOIN "user" u ON u.id = m."userId"
               WHERE m."organizationId" = $1 AND m.role <> 'guest'
                 AND NOT EXISTS (
                     SELECT 1 FROM space_members sm
                     WHERE sm."spaceId" = $2 AND sm."userId" = m."userId")
               ORDER BY m."createdAt" ASC, m.id ASC"#,
        )
        .bind(&organization_id)
        .bind(space_id)
        .fetch_all(&mut *tx)
        .await?;
        let mut people = Vec::with_capacity(rows.len());
        for row in rows {
            people.push(Person {
                user_id: id_of(&row.try_get::<String, _>("userId")?),
                name: row.try_get("name")?,
                email: row.try_get("email")?,
                image: row.try_get("image")?,
            });
        }
        people
    };
    Ok(SpaceMembers {
        space_name,
        members: member_dtos,
        can_manage,
        open_invites: Some(open_invites),
        addable: Some(addable),
        organization_name: Some(organization_name),
    })
}

/// `spaces/members/add` (M13-M17): under the space lock,
/// the owner adds a full member of the organization.
/// Answers whether a row was added; already-there is
/// `false` with nothing changed.
pub async fn add(
    pool: &PgPool,
    space_id: &str,
    caller_id: &str,
    member_user_id: &str,
) -> SpaceResult<bool> {
    let mut tx = system_tx::begin(
        pool,
        "add a member to a space",
        Isolation::ReadCommitted,
    )
    .await?;
    lock_space(&mut tx, space_id).await?;
    require_owner(&mut tx, space_id, caller_id).await?;
    let Some(space) = sqlx::query(
        r#"SELECT "organizationId", "deletingAt" FROM spaces WHERE id = $1"#,
    )
    .bind(space_id)
    .fetch_optional(&mut *tx)
    .await?
    else {
        return Err(SpaceError::NotFound);
    };
    if space.try_get::<Option<chrono::NaiveDateTime>, _>("deletingAt")?.is_some() {
        return Err(SpaceError::NotFound);
    }
    let organization_id: String = space.try_get("organizationId")?;
    // Locked, so a removal from the organization either
    // finishes first or waits for this (M14).
    let rows = sqlx::query(
        r#"SELECT "userId", role FROM member
           WHERE "organizationId" = $1 AND "userId" IN ($2, $3)
           ORDER BY "userId" FOR UPDATE"#,
    )
    .bind(&organization_id)
    .bind(caller_id)
    .bind(member_user_id)
    .fetch_all(&mut *tx)
    .await?;
    let full = |who: &str| {
        rows.iter().any(|row| {
            let row_user: String = row.try_get("userId").unwrap_or_default();
            let row_role: String = row.try_get("role").unwrap_or_default();
            row_user == who && row_role != "guest"
        })
    };
    if !full(caller_id) {
        return Err(SpaceError::OwnerRequired);
    }
    if !full(member_user_id) {
        return Err(SpaceError::MemberNotFound);
    }
    let already: bool = sqlx::query_scalar(
        r#"SELECT EXISTS (SELECT 1 FROM space_members
           WHERE "spaceId" = $1 AND "userId" = $2)"#,
    )
    .bind(space_id)
    .bind(member_user_id)
    .fetch_one(&mut *tx)
    .await?;
    if already {
        tx.commit().await?;
        return Ok(false);
    }
    let count: i64 = sqlx::query_scalar(
        r#"SELECT count(*) FROM space_members
           WHERE "organizationId" = $1 AND "userId" = $2"#,
    )
    .bind(&organization_id)
    .bind(member_user_id)
    .fetch_one(&mut *tx)
    .await?;
    if count >= crate::spaces::MAX_SPACES_PER_MEMBER {
        return Err(SpaceError::LimitReached);
    }
    let member_id = rakazo_auth::generate_session_token().map_err(|_| {
        SpaceError::Database(sqlx::Error::Configuration(
            "could not generate a row id".into(),
        ))
    })?;
    sqlx::query(
        r#"INSERT INTO space_members ("id", "spaceId", "organizationId", "userId", "role", "createdAt")
           VALUES ($1, $2, $3, $4, 'member', $5)"#,
    )
    .bind(&member_id)
    .bind(space_id)
    .bind(&organization_id)
    .bind(member_user_id)
    .bind(Utc::now())
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(true)
}
