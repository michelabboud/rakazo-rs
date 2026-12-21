//! Organizations (ORG-2 B1-B13): the list a person opens
//! the app with, creating one, renaming one, and the home
//! organization fallbacks. TS sources:
//! `packages/db/src/spaces/organizations.ts`,
//! `packages/db/src/spaces/spaces.ts` (`homeOrganizationId`),
//! `packages/db/src/billing/billing.ts` (`LIVE_ORGANIZATION`,
//! `ownedOrganizationId`), `packages/db/src/spaces/personal-organization.ts`,
//! and `packages/db/src/threads/unread-inbox-chats.ts`.

use chrono::Utc;
use rakazo_auth::content_rows::MasterKey;
use rakazo_contracts::ids::Id;
use rakazo_contracts::spaces::{GROUP_MEMBER_MIN, OrganizationList, OrganizationListEntry};
use sqlx::{PgConnection, PgPool, Row};

use crate::home_rows::{self, HomeRows};
use crate::lifecycle_mail::is_owner_role;
use crate::organization_members::{OrgError, OrgResult};
use crate::system_tx::{self, Isolation};

/// How many live organizations one person may own (B10).
pub const MAX_ORGANIZATIONS_PER_USER: i64 = 10;

/// The live-organization condition for an id expression
/// (B1): its default space exists and is not being deleted.
pub fn live_organization_sql(id_expr: &str) -> String {
    format!(
        "EXISTS (SELECT 1 FROM spaces s WHERE s.\"organizationId\" = {id_expr} \
         AND s.\"isDefault\" AND s.\"deletingAt\" IS NULL)"
    )
}

/// The organization struct: every transaction is a system
/// transaction (`system_tx::begin`).
#[derive(Clone)]
pub struct Organizations {
    pool: PgPool,
}

impl Organizations {
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }

    /// The organizations the app opens with (B1-B9), read
    /// in one repeatable-read transaction so the active
    /// organization, spaces, and unread flags agree.
    pub async fn list(&self, user_id: &str, space_id: &str) -> OrgResult<OrganizationList> {
        let mut tx = system_tx::begin(
            &self.pool,
            "list the organizations a user belongs to",
            Isolation::RepeatableRead,
        )
        .await?;
        let active = home_organization_id(&mut tx, user_id, space_id).await?;
        let hidden = hidden_personal_id(&mut tx, user_id).await?;
        let live = live_organization_sql("o.id");
        let org_rows = sqlx::query(sqlx::AssertSqlSafe(format!(
            r#"SELECT o.id, o.name, ds.id AS default_space_id, m.role AS member_role
               FROM organization o
               JOIN member m ON m."organizationId" = o.id AND m."userId" = $1
                 AND m.role <> 'guest'
               LEFT JOIN LATERAL (
                 SELECT s.id FROM spaces s
                 WHERE s."organizationId" = o.id AND s."isDefault"
                 ORDER BY s."createdAt" ASC, s.id ASC LIMIT 1) ds ON TRUE
               WHERE {live}
               ORDER BY o."createdAt" ASC, o.id ASC"#
        )))
        .bind(user_id)
        .fetch_all(&mut *tx)
        .await?;
        let membership_rows = sqlx::query(
            r#"SELECT sm."spaceId", sm."organizationId", sm.role AS space_role, m.role AS member_role
               FROM space_members sm
               JOIN spaces s ON s.id = sm."spaceId"
               JOIN member m ON m."organizationId" = sm."organizationId"
                 AND m."userId" = sm."userId"
               WHERE sm."userId" = $1 AND s."deletingAt" IS NULL
               ORDER BY sm."createdAt" ASC, sm.id ASC"#,
        )
        .bind(user_id)
        .fetch_all(&mut *tx)
        .await?;
        let unread = organizations_with_unread(&mut tx, user_id).await?;
        let counts = member_counts(&mut tx).await?;
        tx.commit().await?;

        // The caller's space memberships, in join order.
        struct Membership {
            organization_id: String,
            space_id: String,
            space_role: String,
            member_role: String,
        }
        let mut memberships: Vec<Membership> = Vec::with_capacity(membership_rows.len());
        for row in membership_rows {
            memberships.push(Membership {
                organization_id: row.try_get("organizationId")?,
                space_id: row.try_get("spaceId")?,
                space_role: row.try_get("space_role")?,
                member_role: row.try_get("member_role")?,
            });
        }

        let mut organizations: Vec<OrganizationListEntry> = Vec::new();
        for row in org_rows {
            let org_id: String = row.try_get("id")?;
            let default_space_id: Option<String> = row.try_get("default_space_id")?;
            let member_role: String = row.try_get("member_role")?;
            let shown = crate::organization_members::shown_role(&member_role);
            let default_space = default_space_id.as_deref().unwrap_or(&org_id);
            let own: Vec<&Membership> = memberships
                .iter()
                .filter(|m| m.organization_id == org_id)
                .collect();
            // Another member's default space is not theirs:
            // they land in their own (owner space first).
            let landed = if own.iter().any(|m| m.space_id == default_space) {
                default_space.to_owned()
            } else if let Some(owned) = own.iter().find(|m| is_owner_role(&m.space_role)) {
                owned.space_id.clone()
            } else if let Some(first) = own.first() {
                first.space_id.clone()
            } else {
                default_space.to_owned()
            };
            // Spaces shared as a guest show beside the
            // active organization's own (B6).
            let space_ids: Vec<Id> = memberships
                .iter()
                .filter(|m| {
                    if m.member_role == "guest" {
                        org_id == active
                    } else {
                        m.organization_id == org_id
                    }
                })
                .map(|m| id_of(&m.space_id))
                .collect();
            let entry = OrganizationListEntry {
                id: id_of(&org_id),
                name: row.try_get("name")?,
                role: shown,
                can_manage: shown == rakazo_contracts::spaces::OrganizationRole::Owner,
                default_space_id: id_of(&landed),
                space_ids,
                member_count: counts.get(&org_id).copied().unwrap_or(0),
                has_unread: Some(unread.contains(&org_id)),
            };
            let is_active = org_id == active;
            if is_active || hidden.as_deref() != Some(org_id.as_str()) {
                organizations.push(entry);
            }
        }
        // The active organization leads (B8), even when it
        // is the hidden personal one.
        if let Some(position) = organizations
            .iter()
            .position(|entry| entry.id.as_str() == active)
        {
            let entry = organizations.remove(position);
            organizations.insert(0, entry);
        }
        Ok(OrganizationList {
            active_organization_id: id_of(&active),
            organizations,
        })
    }

    /// Create an organization for its owner (B10-B12):
    /// serialized per user, at most ten live owned
    /// organizations, the organization then its home rows
    /// (owner member, default space, sealed memory),
    /// converging on a slug collision instead of failing.
    /// `name` arrives readable-checked by the caller.
    pub async fn create(
        &self,
        user_id: &str,
        name: &str,
        masters: Option<&[MasterKey]>,
    ) -> OrgResult<(String, String)> {
        let mut attempt = 0u32;
        loop {
            match self.create_once(user_id, name, masters).await {
                Ok(done) => return Ok(done),
                Err(OrgError::Database(error)) if attempt < 2 && system_tx::is_conflict(&error) => {
                    attempt += 1;
                }
                Err(error) => return Err(error),
            }
        }
    }

    async fn create_once(
        &self,
        user_id: &str,
        name: &str,
        masters: Option<&[MasterKey]>,
    ) -> OrgResult<(String, String)> {
        let mut tx = system_tx::begin(
            &self.pool,
            "create an organization for its owner",
            Isolation::ReadCommitted,
        )
        .await?;
        sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
            .bind(format!("organizations:{user_id}"))
            .execute(&mut *tx)
            .await?;
        let live = live_organization_sql("m.\"organizationId\"");
        let owned: i64 = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
            r#"SELECT count(*) FROM member m
               WHERE m."userId" = $1 AND m.role LIKE '%owner%' AND {live}"#
        )))
        .bind(user_id)
        .fetch_one(&mut *tx)
        .await?;
        if owned >= MAX_ORGANIZATIONS_PER_USER {
            return Err(OrgError::Limit);
        }
        let organization_id = new_row_token()?;
        let slug = format!("org-{}", new_row_token()?);
        // Converge on the slug: a concurrent retry naming
        // the same organization finds the row and the home
        // inserts join it (the identifier is random, so
        // this is a backstop, never the path).
        let inserted = sqlx::query(
            r#"INSERT INTO organization ("id", "name", "slug", "createdAt")
               VALUES ($1, $2, $3, clock_timestamp()::timestamp)
               ON CONFLICT ("slug") DO NOTHING
               RETURNING "id""#,
        )
        .bind(&organization_id)
        .bind(name)
        .bind(&slug)
        .fetch_optional(&mut *tx)
        .await?;
        let (organization_id, stored_name) = match inserted {
            Some(row) => {
                let id: String = row.try_get("id")?;
                (id, name.to_owned())
            }
            None => {
                let row = sqlx::query(r#"SELECT id, name FROM organization WHERE slug = $1"#)
                    .bind(&slug)
                    .fetch_one(&mut *tx)
                    .await?;
                (row.try_get("id")?, row.try_get("name")?)
            }
        };
        home_rows::insert(
            &mut tx,
            &HomeRows {
                organization_id: &organization_id,
                user_id,
                name: &stored_name,
                now: Utc::now(),
                memory_text: home_rows::HOME_MEMORY,
                masters,
            },
        )
        .await?;
        tx.commit().await?;
        Ok((organization_id, stored_name))
    }

    /// Rename an organization the caller owns (B13): one
    /// update naming the live organization and an owner
    /// membership. `name` arrives readable-checked.
    pub async fn rename(&self, user_id: &str, organization_id: &str, name: &str) -> OrgResult<()> {
        let mut tx = system_tx::begin(
            &self.pool,
            "rename an organization for its owner",
            Isolation::ReadCommitted,
        )
        .await?;
        let live = live_organization_sql("o.id");
        let updated = sqlx::query(sqlx::AssertSqlSafe(format!(
            r#"UPDATE organization o SET name = $3
               WHERE o.id = $1 AND {live}
                 AND EXISTS (SELECT 1 FROM member m
                             WHERE m."organizationId" = o.id AND m."userId" = $2
                               AND m.role LIKE '%owner%')"#
        )))
        .bind(organization_id)
        .bind(user_id)
        .bind(name)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        if updated.rows_affected() == 0 {
            return Err(OrgError::NotFound);
        }
        Ok(())
    }
}

fn new_row_token() -> OrgResult<String> {
    rakazo_auth::generate_session_token()
        .map_err(|_| OrgError::Database(sqlx::Error::Configuration("id generation failed".into())))
}

fn id_of(value: &str) -> Id {
    Id::new(value.to_owned()).unwrap_or_else(|_| Id::new("unknown").expect("non-empty"))
}

/// The organization owning a space the caller belongs to
/// (B2): a guest's home is the oldest organization they
/// own. No membership at all is `NotFound`.
pub async fn home_organization_id(
    conn: &mut PgConnection,
    user_id: &str,
    space_id: &str,
) -> OrgResult<String> {
    let row = sqlx::query(
        r#"SELECT sm."organizationId", m.role
           FROM space_members sm
           JOIN member m ON m."organizationId" = sm."organizationId"
             AND m."userId" = sm."userId"
           WHERE sm."spaceId" = $1 AND sm."userId" = $2"#,
    )
    .bind(space_id)
    .bind(user_id)
    .fetch_optional(&mut *conn)
    .await?;
    let Some(row) = row else {
        return Err(OrgError::NotFound);
    };
    let role: String = row.try_get("role")?;
    if role == "guest" {
        return owned_organization_id(conn, user_id).await;
    }
    Ok(row.try_get("organizationId")?)
}

/// The oldest live organization the user owns (`ownedOrganizationId`).
pub async fn owned_organization_id(conn: &mut PgConnection, user_id: &str) -> OrgResult<String> {
    let live = live_organization_sql("m.\"organizationId\"");
    let rows = sqlx::query(sqlx::AssertSqlSafe(format!(
        r#"SELECT m."organizationId" AS org_id, m.role FROM member m
           WHERE m."userId" = $1 AND {live}
           ORDER BY m."createdAt" ASC"#
    )))
    .bind(user_id)
    .fetch_all(&mut *conn)
    .await?;
    for row in rows {
        let role: String = row.try_get("role")?;
        if is_owner_role(&role) {
            return Ok(row.try_get("org_id")?);
        }
    }
    Err(OrgError::NotFound)
}

/// The untouched personal organization to leave out of
/// the list (B7): slug `user-<first 12 of the user id>`,
/// live, solely the caller's, no invitations, no billing
/// subscription or payment, no connections or model
/// connections or MCP servers or secrets or agent skills
/// or capability installs, and every space the untouched
/// default with no progressed threads, bots, groups,
/// connections, or space invites.
pub async fn hidden_personal_id(
    conn: &mut PgConnection,
    user_id: &str,
) -> OrgResult<Option<String>> {
    let live = live_organization_sql("o.id");
    let row = sqlx::query(sqlx::AssertSqlSafe(format!(
        r#"SELECT o.id FROM organization o
           WHERE o.slug = 'user-' || left($1, 12)
             AND {live}
             AND EXISTS (SELECT 1 FROM member m
                         WHERE m."organizationId" = o.id AND m."userId" = $1)
             AND NOT EXISTS (SELECT 1 FROM member m
                             WHERE m."organizationId" = o.id AND m."userId" <> $1)
             AND NOT EXISTS (SELECT 1 FROM invitation i WHERE i."organizationId" = o.id)
             AND (NOT EXISTS (SELECT 1 FROM billing_accounts b WHERE b."organizationId" = o.id)
                  OR EXISTS (SELECT 1 FROM billing_accounts b
                             WHERE b."organizationId" = o.id
                               AND b."subscriptionId" IS NULL AND b."paidAt" IS NULL))
             AND NOT EXISTS (SELECT 1 FROM connections c WHERE c."organizationId" = o.id)
             AND NOT EXISTS (SELECT 1 FROM organization_model_connections c WHERE c."organizationId" = o.id)
             AND NOT EXISTS (SELECT 1 FROM mcp_servers c WHERE c."organizationId" = o.id)
             AND NOT EXISTS (SELECT 1 FROM secrets c WHERE c."organizationId" = o.id)
             AND NOT EXISTS (SELECT 1 FROM agent_skills c WHERE c."organizationId" = o.id)
             AND NOT EXISTS (SELECT 1 FROM capability_installs c WHERE c."organizationId" = o.id)
             AND NOT EXISTS (
               SELECT 1 FROM spaces s
               WHERE s."organizationId" = o.id
                 AND NOT (s."isDefault"
                   AND NOT EXISTS (SELECT 1 FROM threads t
                                   WHERE t."spaceId" = s.id AND t."nextMessageSeq" > 0)
                   AND NOT EXISTS (SELECT 1 FROM bots b WHERE b."spaceId" = s.id)
                   AND NOT EXISTS (SELECT 1 FROM chat_groups g WHERE g."spaceId" = s.id)
                   AND NOT EXISTS (SELECT 1 FROM connections c WHERE c."spaceId" = s.id)
                   AND NOT EXISTS (SELECT 1 FROM space_invites i WHERE i."spaceId" = s.id)))
           LIMIT 1"#
    )))
    .bind(user_id)
    .fetch_optional(&mut *conn)
    .await?;
    let Some(row) = row else { return Ok(None) };
    let personal: String = row.try_get("id")?;
    let other_live = live_organization_sql("m.\"organizationId\"");
    let has_other: bool = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        r#"SELECT EXISTS (SELECT 1 FROM member m
                         WHERE m."userId" = $1 AND m."organizationId" <> $2
                           AND m.role <> 'guest' AND {other_live})"#
    )))
    .bind(user_id)
    .bind(&personal)
    .fetch_one(&mut *conn)
    .await?;
    Ok(if has_other { Some(personal) } else { None })
}

/// Chats unread for this person that the inbox lists (MSG-22),
/// ported from `countUnreadInboxChats`: every chat in each Space
/// of the home organization, plus Spaces shared as a guest. The
/// badge on home pushes (`deliverChatNotice`) reads this count.
pub async fn count_unread_inbox_chats(
    conn: &mut PgConnection,
    user_id: &str,
    space_id: &str,
) -> OrgResult<i64> {
    let organization_id = home_organization_id(conn, user_id, space_id).await?;
    let row = sqlx::query(
        r#"WITH member_spaces AS (
             SELECT m."spaceId" FROM space_members m
             JOIN member o ON o."organizationId" = m."organizationId" AND o."userId" = m."userId"
             WHERE m."userId" = $1
               AND (m."organizationId" = $2 OR o.role = 'guest')
           )
           SELECT count(*)::int AS count FROM threads t
           JOIN member_spaces m ON m."spaceId" = t."spaceId"
           JOIN thread_reads r ON r."threadId" = t.id AND r."userId" = $1
           WHERE r.unread
             AND (r."snoozedUntil" IS NULL OR r."snoozedUntil" <= now())
             AND t."externalConversationId" IS NULL
             AND (
               EXISTS (SELECT 1 FROM bots b WHERE b.id = t."botId"
                 AND b."spaceId" = t."spaceId" AND b."archivedAt" IS NULL
                 AND b."conversationMode" = 'shared')
               OR (t."memberUserId" = r."userId" AND EXISTS (SELECT 1 FROM bots b
                 WHERE b.id = t."memberBotId" AND b."spaceId" = t."spaceId"
                 AND b."archivedAt" IS NULL AND b."conversationMode" = 'private'))
               OR EXISTS (SELECT 1 FROM chat_groups g WHERE g.id = t."groupId"
                 AND g."spaceId" = t."spaceId" AND g."archivedAt" IS NULL
                 AND (SELECT count(*) FROM chat_group_members gm
                      JOIN bots b ON b.id = gm."botId"
                      WHERE gm."groupId" = g.id AND b."archivedAt" IS NULL) >= $3)
             )"#,
    )
    .bind(user_id)
    .bind(&organization_id)
    .bind(GROUP_MEMBER_MIN as i64)
    .fetch_one(&mut *conn)
    .await?;
    Ok(i64::from(row.try_get::<i32, _>("count")?))
}

/// Organizations with unread inbox chats (B9), ported
/// from `organizationsWithUnread` / `unreadInboxChat`:
/// snooze-aware, external threads never count, shared-bot
/// and private-member-bot threads count by their bot, and
/// groups count at GROUP_MEMBER_MIN non-archived member
/// bots.
async fn organizations_with_unread(
    conn: &mut PgConnection,
    user_id: &str,
) -> OrgResult<std::collections::HashSet<String>> {
    let rows = sqlx::query(
        r#"SELECT DISTINCT m."organizationId" AS org_id
           FROM space_members m
           JOIN spaces s ON s.id = m."spaceId" AND s."deletingAt" IS NULL
           JOIN thread_reads r ON r."spaceId" = m."spaceId" AND r."userId" = m."userId"
           JOIN threads t ON t.id = r."threadId"
           WHERE m."userId" = $1
             AND r.unread
             AND (r."snoozedUntil" IS NULL OR r."snoozedUntil" <= now())
             AND t."externalConversationId" IS NULL
             AND (
               EXISTS (SELECT 1 FROM bots b
                       WHERE b.id = t."botId" AND b."spaceId" = t."spaceId"
                         AND b."archivedAt" IS NULL AND b."conversationMode" = 'shared')
               OR (t."memberUserId" = r."userId"
                   AND EXISTS (SELECT 1 FROM bots b
                               WHERE b.id = t."memberBotId" AND b."spaceId" = t."spaceId"
                                 AND b."archivedAt" IS NULL AND b."conversationMode" = 'private'))
               OR EXISTS (SELECT 1 FROM chat_groups g
                          WHERE g.id = t."groupId" AND g."spaceId" = t."spaceId"
                            AND g."archivedAt" IS NULL
                            AND (SELECT count(*) FROM chat_group_members gm
                                 JOIN bots b ON b.id = gm."botId"
                                 WHERE gm."groupId" = g.id AND b."archivedAt" IS NULL) >= $2)
             )"#,
    )
    .bind(user_id)
    .bind(GROUP_MEMBER_MIN as i64)
    .fetch_all(&mut *conn)
    .await?;
    let mut out = std::collections::HashSet::new();
    for row in rows {
        out.insert(row.try_get::<String, _>("org_id")?);
    }
    Ok(out)
}

/// Non-guest member counts per organization (B5).
async fn member_counts(
    conn: &mut PgConnection,
) -> OrgResult<std::collections::HashMap<String, i64>> {
    let rows = sqlx::query(
        r#"SELECT "organizationId" AS org_id, count(*) AS n FROM member
           WHERE role <> 'guest' GROUP BY "organizationId""#,
    )
    .fetch_all(&mut *conn)
    .await?;
    let mut out = std::collections::HashMap::new();
    for row in rows {
        out.insert(
            row.try_get::<String, _>("org_id")?,
            row.try_get::<i64, _>("n")?,
        );
    }
    Ok(out)
}
