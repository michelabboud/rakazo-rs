//! Who keeps the space (ORG-6 P3-P5): the new-owner
//! pick and the hand-over of an ownerless space. TS
//! sources: `departSpace` owner selection and
//! `handOwnership` in
//! `packages/db/src/spaces/space-members.ts`.

use sqlx::PgConnection;

use crate::lifecycle_mail::is_owner_role;

use super::DepartureError;

/// One other member of the space, in created order.
#[derive(Clone, Debug)]
pub struct OtherMember {
    pub user_id: String,
    pub role: String,
    /// The member's organization role (`guest` or a full role).
    pub member_role: String,
}

pub fn is_guest(member_role: &str) -> bool {
    member_role == "guest"
}

/// The pick's inputs beyond the connection and the
/// other members.
pub struct OwnerPick<'a> {
    pub space_id: &'a str,
    pub departing_user_id: &'a str,
    pub departing_role: &'a str,
    pub organization_id: &'a str,
    pub hand_over: bool,
    pub fallback_owner_id: Option<&'a str>,
}

/// P3: the new owner. The first other owner; in an
/// organization removal a co-owner who stays a full
/// member wins over a guest co-owner. With hand-over
/// and a departing owner, ownership passes first (P4).
/// Returns the new owner's user id.
pub async fn pick_new_owner(
    conn: &mut PgConnection,
    others: &[OtherMember],
    pick: &OwnerPick<'_>,
) -> Result<Option<String>, DepartureError> {
    let first_owner = others
        .iter()
        .find(|member| is_owner_role(&member.role))
        .map(|member| member.user_id.clone());
    let staying_owner = others
        .iter()
        .find(|member| is_owner_role(&member.role) && !is_guest(&member.member_role))
        .map(|member| member.user_id.clone());
    if pick.fallback_owner_id.is_some()
        && let Some(staying) = staying_owner
    {
        return Ok(Some(staying));
    }
    if pick.hand_over && is_owner_role(pick.departing_role) {
        return hand_ownership(
            conn,
            pick.space_id,
            pick.departing_user_id,
            pick.organization_id,
            pick.fallback_owner_id,
        )
        .await;
    }
    Ok(first_owner)
}

/// P4 (`handOwnership`): no other owner keeps it, so the
/// oldest member who is not a guest in the organization
/// becomes owner; failing that, the remover takes it
/// (still a manager, checked under the row lock) and
/// the space is renamed after the departing person.
async fn hand_ownership(
    conn: &mut PgConnection,
    space_id: &str,
    departing_user_id: &str,
    organization_id: &str,
    fallback_owner_id: Option<&str>,
) -> Result<Option<String>, DepartureError> {
    // A co-owner already keeps it: handOwnership says so
    // by returning null and the caller then fails, except
    // that the successor search below finds that same
    // co-owner first when they are a full member. Mirror
    // TS's two queries exactly.
    let co_owner: Option<String> = sqlx::query_scalar(
        r#"SELECT sm."userId" FROM space_members sm
             JOIN member m ON m."organizationId" = sm."organizationId"
                          AND m."userId" = sm."userId"
            WHERE sm."spaceId" = $1 AND sm."userId" <> $2
              AND sm.role LIKE '%owner%'
              AND ($3::text IS NULL OR m.role <> 'guest')
            ORDER BY sm."createdAt" ASC, sm.id ASC LIMIT 1"#,
    )
    .bind(space_id)
    .bind(departing_user_id)
    .bind(fallback_owner_id)
    .fetch_optional(&mut *conn)
    .await?;
    if co_owner.is_some() {
        return Ok(None);
    }
    let successor: Option<String> = sqlx::query_scalar(
        r#"SELECT sm."userId" FROM space_members sm
             JOIN member m ON m."organizationId" = sm."organizationId"
                          AND m."userId" = sm."userId"
            WHERE sm."spaceId" = $1 AND sm."userId" <> $2 AND m.role <> 'guest'
            ORDER BY sm."createdAt" ASC, sm.id ASC LIMIT 1"#,
    )
    .bind(space_id)
    .bind(departing_user_id)
    .fetch_optional(&mut *conn)
    .await?;
    if let Some(successor_id) = successor {
        sqlx::query(
            r#"UPDATE space_members SET role = 'owner'
                WHERE "spaceId" = $1 AND "userId" = $2"#,
        )
        .bind(space_id)
        .bind(&successor_id)
        .execute(&mut *conn)
        .await?;
        return Ok(Some(successor_id));
    }
    let Some(fallback_id) = fallback_owner_id else {
        return Ok(None);
    };
    // Only while they still manage the organization.
    let remover_role: Option<String> = sqlx::query_scalar(
        r#"SELECT role FROM member
            WHERE "organizationId" = $1 AND "userId" = $2 FOR SHARE"#,
    )
    .bind(organization_id)
    .bind(fallback_id)
    .fetch_optional(&mut *conn)
    .await?;
    // TS `organizationRole(role) === "member"` refuses:
    // owner tokens and admin tokens manage, everything
    // else (member, guest, missing) is shown as member.
    let is_manager = remover_role.as_deref().is_some_and(|role| {
        is_owner_role(role)
            || role.split(',').any(|token| token.trim() == "admin")
    });
    if !is_manager {
        return Err(DepartureError::AdminRequired);
    }
    let departing_name: Option<String> = sqlx::query_scalar(
        r#"SELECT name FROM "user" WHERE id = $1"#,
    )
    .bind(departing_user_id)
    .fetch_optional(&mut *conn)
    .await?;
    let name = departing_name
        .map(|raw| {
            let readable = rakazo_core::search_text::display_name(&raw, "");
            crate::text_limits::take_utf16(&readable, 60).trim().to_owned()
        })
        .unwrap_or_default();
    if !name.is_empty() {
        sqlx::query(r#"UPDATE spaces SET name = $2 WHERE id = $1"#)
            .bind(space_id)
            .bind(&name)
            .execute(&mut *conn)
            .await?;
    }
    sqlx::query(
        r#"INSERT INTO space_members (id, "spaceId", "organizationId", "userId", role, "createdAt")
           VALUES ($1, $2, $3, $4, 'owner', now())
           ON CONFLICT ("spaceId", "userId") DO UPDATE SET role = 'owner'"#,
    )
    .bind(crate::chat_blocks::new_id("spacemember"))
    .bind(space_id)
    .bind(organization_id)
    .bind(fallback_id)
    .execute(&mut *conn)
    .await?;
    Ok(Some(fallback_id.to_owned()))
}
