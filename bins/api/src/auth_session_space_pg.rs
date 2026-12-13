//! Session organization and default space selection. TS reference: packages/db/src/database/scope.ts.

use super::*;

use crate::auth_home_pg::{home_space_id, personal_slug};

const ORGANIZATION_LOOKUP_TABLES: &[&str] = &[
    "runs",
    "bots",
    "threads",
    "chat_groups",
    "connections",
    "organization_model_connections",
    "mcp_servers",
    "secrets",
    "agent_skills",
    "capability_installs",
    "space_invites",
    "billing_accounts",
];

const PIN_SQL: &str =
    r#"SELECT "activeOrganizationId" FROM "session" WHERE "id" = $1 AND "userId" = $2"#;

const EXPLICIT_SPACE_SQL: &str = r#"SELECT s."id", s."pausedAt" IS NOT NULL
    FROM "space_members" m
    JOIN "spaces" s ON s."id" = m."spaceId" AND s."organizationId" = m."organizationId"
    WHERE m."userId" = $1 AND m."spaceId" = $2"#;

const ORGANIZATION_SPACE_SQL: &str = r#"SELECT s."id", s."pausedAt" IS NOT NULL
    FROM "space_members" m
    JOIN "spaces" s ON s."id" = m."spaceId" AND s."organizationId" = m."organizationId"
    WHERE m."userId" = $1 AND ($2::text IS NULL OR m."organizationId" = $2) AND s."deletingAt" IS NULL
    ORDER BY s."pausedAt" ASC NULLS FIRST, s."isDefault" DESC, m."createdAt", m."id"
    LIMIT 1"#;

const LATEST_RUN_ORGANIZATION_SQL: &str = r#"SELECT m."organizationId"
    FROM "space_members" m
    JOIN "spaces" s ON s."id" = m."spaceId" AND s."organizationId" = m."organizationId"
    CROSS JOIN LATERAL (
        SELECT r."completedAt" FROM "runs" r
        WHERE r."spaceId" = m."spaceId" AND r."userId" = m."userId"
            AND r."status" IN ('completed', 'failed', 'cancelled')
            AND r."trigger" NOT IN ('tickets', 'helper', 'helper_result')
            AND r."completedAt" IS NOT NULL
        ORDER BY r."completedAt" DESC LIMIT 1
    ) latest
    WHERE m."userId" = $1 AND s."deletingAt" IS NULL
    ORDER BY latest."completedAt" DESC, m."id" LIMIT 1"#;

// An unused personal organization stays out of the default when there is another full membership.
const FIRST_ORGANIZATION_SQL: &str = r#"WITH hidden AS (
    SELECT o."id" FROM "organization" o
    WHERE (o."id" = $3 OR o."slug" = $2)
        AND EXISTS (SELECT 1 FROM "member" m WHERE m."organizationId" = o."id" AND m."userId" = $1)
        AND NOT EXISTS (SELECT 1 FROM "member" m WHERE m."organizationId" = o."id" AND m."userId" <> $1)
        AND NOT EXISTS (SELECT 1 FROM "invitation" i WHERE i."organizationId" = o."id")
        AND NOT EXISTS (SELECT 1 FROM "billing_accounts" b WHERE b."organizationId" = o."id"
                         AND (b."subscriptionId" IS NOT NULL OR b."paidAt" IS NOT NULL))
        AND NOT EXISTS (SELECT 1 FROM "connections" c WHERE c."organizationId" = o."id")
        AND NOT EXISTS (SELECT 1 FROM "organization_model_connections" c WHERE c."organizationId" = o."id")
        AND NOT EXISTS (SELECT 1 FROM "mcp_servers" m WHERE m."organizationId" = o."id")
        AND NOT EXISTS (SELECT 1 FROM "secrets" v WHERE v."organizationId" = o."id")
        AND NOT EXISTS (SELECT 1 FROM "agent_skills" a WHERE a."organizationId" = o."id")
        AND NOT EXISTS (SELECT 1 FROM "capability_installs" a WHERE a."organizationId" = o."id")
        AND EXISTS (SELECT 1 FROM "spaces" s WHERE s."organizationId" = o."id"
                    AND s."isDefault" AND s."deletingAt" IS NULL)
        AND NOT EXISTS (
            SELECT 1 FROM "spaces" s WHERE s."organizationId" = o."id" AND (
                NOT s."isDefault"
                OR EXISTS (SELECT 1 FROM "threads" t WHERE t."spaceId" = s."id" AND t."nextMessageSeq" > 0)
                OR EXISTS (SELECT 1 FROM "bots" b WHERE b."spaceId" = s."id")
                OR EXISTS (SELECT 1 FROM "chat_groups" g WHERE g."spaceId" = s."id")
                OR EXISTS (SELECT 1 FROM "connections" c WHERE c."spaceId" = s."id")
                OR EXISTS (SELECT 1 FROM "space_invites" i WHERE i."spaceId" = s."id")
            )
        )
        AND EXISTS (
            SELECT 1 FROM "member" m
            JOIN "spaces" s ON s."organizationId" = m."organizationId"
            WHERE m."userId" = $1 AND m."role" <> 'guest' AND m."organizationId" <> o."id"
                AND s."isDefault" AND s."deletingAt" IS NULL
        )
    ORDER BY (o."id" = $3) DESC LIMIT 1
)
SELECT m."organizationId" FROM "space_members" m
JOIN "spaces" s ON s."id" = m."spaceId" AND s."organizationId" = m."organizationId"
WHERE m."userId" = $1 AND s."deletingAt" IS NULL
    AND NOT EXISTS (SELECT 1 FROM hidden WHERE "id" = m."organizationId")
ORDER BY s."isDefault" DESC, m."createdAt", m."id" LIMIT 1"#;

type SelectedSpace = Option<(String, bool)>;

impl PgAuthStore {
    pub(crate) async fn session_space(
        &self,
        user_id: &str,
        session_id: &str,
        requested: Option<&str>,
    ) -> Result<SelectedSpace, sqlx::Error> {
        if let Some(space_id) = requested {
            return sqlx::query_as(EXPLICIT_SPACE_SQL)
                .bind(user_id)
                .bind(space_id)
                .fetch_optional(&self.pool)
                .await;
        }
        let Some(pinned) = read_pin(&self.pool, user_id, session_id).await? else {
            return Ok(None);
        };
        if let Some(pinned) = pinned.as_deref()
            && let Some(space) = organization_space(&self.pool, user_id, Some(pinned)).await?
        {
            return Ok(Some(space));
        }

        let mut tx = self.pool.begin_with("BEGIN ISOLATION LEVEL READ COMMITTED").await?;
        self.set_workspace_lookup_context(
            &mut tx,
            "select a session's initial organization",
            ORGANIZATION_LOOKUP_TABLES,
        )
        .await?;
        let recent: Option<String> = sqlx::query_scalar(LATEST_RUN_ORGANIZATION_SQL)
            .bind(user_id)
            .fetch_optional(&mut *tx)
            .await?;
        let chosen: Option<String> = match recent {
            Some(recent) => Some(recent),
            None => sqlx::query_scalar(FIRST_ORGANIZATION_SQL)
                .bind(user_id)
                .bind(personal_slug(user_id))
                .bind(home_space_id(user_id))
                .fetch_optional(&mut *tx)
                .await?,
        };
        let space = match chosen {
            Some(chosen) => {
                choose_pinned_space(&mut tx, user_id, session_id, pinned.as_deref(), &chosen).await?
            }
            None => organization_space(&mut *tx, user_id, None).await?,
        };
        tx.commit().await?;
        Ok(space)
    }

    pub(crate) async fn set_workspace_lookup_context(
        &self,
        tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
        reason: &str,
        protected_tables: &[&str],
    ) -> Result<(), sqlx::Error> {
        let context = rakazo_db::DbContext::system(reason);
        let settings = rakazo_db::settings_for(Some(&context), &self.registration_rls_key);
        let [space, user, bypass, key] = settings.params();
        sqlx::query(rakazo_db::LOCAL_SETTINGS_SQL)
            .bind(space)
            .bind(user)
            .bind(bypass)
            .bind(key)
            .execute(&mut **tx)
            .await?;
        let restricted: bool = sqlx::query_scalar(
            r#"SELECT to_regprocedure('app_rls_bypass()') IS NOT NULL
                AND EXISTS (SELECT 1 FROM unnest($1::text[]) AS rls_table(name)
                            WHERE row_security_active(rls_table.name))"#,
        )
        .bind(protected_tables)
        .fetch_one(&mut **tx)
        .await?;
        if restricted
            && !sqlx::query_scalar::<_, bool>("SELECT app_rls_bypass()").fetch_one(&mut **tx).await?
        {
            return Err(sqlx::Error::Configuration(
                "workspace lookup requires the database system context".into(),
            ));
        }
        Ok(())
    }
}

async fn read_pin<'e>(
    conn: impl sqlx::PgExecutor<'e>,
    user_id: &str,
    session_id: &str,
) -> Result<Option<Option<String>>, sqlx::Error> {
    sqlx::query_scalar(PIN_SQL)
        .bind(session_id)
        .bind(user_id)
        .fetch_optional(conn)
        .await
}

async fn organization_space<'e>(
    conn: impl sqlx::PgExecutor<'e>,
    user_id: &str,
    organization_id: Option<&str>,
) -> Result<SelectedSpace, sqlx::Error> {
    sqlx::query_as(ORGANIZATION_SPACE_SQL)
        .bind(user_id)
        .bind(organization_id)
        .fetch_optional(conn)
        .await
}

async fn choose_pinned_space(
    conn: &mut sqlx::PgConnection,
    user_id: &str,
    session_id: &str,
    pinned: Option<&str>,
    chosen: &str,
) -> Result<SelectedSpace, sqlx::Error> {
    let updated = sqlx::query(r#"UPDATE "session" SET "activeOrganizationId" = $3
        WHERE "id" = $1 AND "userId" = $2 AND "activeOrganizationId" IS NOT DISTINCT FROM $4"#)
        .bind(session_id)
        .bind(user_id)
        .bind(chosen)
        .bind(pinned)
        .execute(&mut *conn)
        .await?;
    if updated.rows_affected() == 0 {
        // Another request may have settled the pin while this one selected an organization.
        let Some(winner) = read_pin(&mut *conn, user_id, session_id).await? else {
            return Ok(None);
        };
        if let Some(winner) = winner
            && let Some(space) = organization_space(&mut *conn, user_id, Some(&winner)).await?
        {
            return Ok(Some(space));
        }
    }
    organization_space(conn, user_id, Some(chosen)).await
}
