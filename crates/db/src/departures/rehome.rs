//! Rehoming shared items (ORG-6 P13): what the
//! departing person made available in other spaces was
//! homed in this one and would go when it does. TS
//! source: `rehomeSharedItems` in
//! `packages/db/src/spaces/spaces.ts` (also used by
//! ORG-7). Runs inside the departure transaction,
//! after `bot_mcp_servers` rows are deleted and before
//! the servers, skills and installs themselves go.

use sqlx::{PgConnection, Row};

/// Move the departing person's shared servers, skills
/// and installs out of this space to a space each is
/// already available in (or the fallback space for
/// everywhere items), unless the target already holds
/// the same person's item under the same slug or name.
pub async fn rehome_shared_items(
    conn: &mut PgConnection,
    space_id: &str,
    user_id: &str,
) -> Result<(), sqlx::Error> {
    let fallback = crate::spaces::fallback_space(conn, user_id, Some(space_id))
        .await
        .map_err(|error| match error {
            crate::spaces::SpaceError::Database(inner) => inner,
            other => sqlx::Error::Configuration(Box::new(std::io::Error::other(other.to_string()))),
        })?;
    // Servers made here, available elsewhere or everywhere.
    let server_rows = sqlx::query(
        r#"SELECT s.id, s.slug, s."installId", s."allSpaces",
                  (SELECT x."spaceId" FROM mcp_server_spaces x
                     JOIN spaces hs ON hs.id = x."spaceId" AND hs."deletingAt" IS NULL
                    WHERE x."serverId" = s.id AND x."spaceId" <> $1
                    ORDER BY x."spaceId" ASC LIMIT 1) AS chosen_home
             FROM mcp_servers s
            WHERE s."spaceId" = $1 AND s."userId" = $2
              AND (s."allSpaces" OR EXISTS (
                     SELECT 1 FROM mcp_server_spaces x
                      WHERE x."serverId" = s.id AND x."spaceId" <> $1))"#,
    )
    .bind(space_id)
    .bind(user_id)
    .fetch_all(&mut *conn)
    .await?;
    for row in &server_rows {
        if row.try_get::<Option<String>, _>("installId")?.is_some() {
            continue;
        }
        let home = home_of(row, &fallback, "chosen_home");
        let Some(home) = home else { continue };
        let slug: String = row.try_get("slug")?;
        if slug_taken(conn, &home, user_id, &slug).await? {
            continue;
        }
        let id: String = row.try_get("id")?;
        sqlx::query(r#"UPDATE mcp_servers SET "spaceId" = $2 WHERE id = $1"#)
            .bind(&id)
            .bind(&home)
            .execute(&mut *conn)
            .await?;
        sqlx::query(
            r#"DELETE FROM mcp_server_spaces WHERE "serverId" = $1 AND "spaceId" = $2"#,
        )
        .bind(&id)
        .bind(&home)
        .execute(&mut *conn)
        .await?;
    }

    // Skills made here, available elsewhere or everywhere.
    let skill_rows = sqlx::query(
        r#"SELECT s.id, s.name, s."installId", s."allSpaces",
                  (SELECT x."spaceId" FROM agent_skill_spaces x
                     JOIN spaces hs ON hs.id = x."spaceId" AND hs."deletingAt" IS NULL
                    WHERE x."skillId" = s.id AND x."spaceId" <> $1
                    ORDER BY x."spaceId" ASC LIMIT 1) AS chosen_home
             FROM agent_skills s
            WHERE s."spaceId" = $1 AND s."userId" = $2
              AND (s."allSpaces" OR EXISTS (
                     SELECT 1 FROM agent_skill_spaces x
                      WHERE x."skillId" = s.id AND x."spaceId" <> $1))"#,
    )
    .bind(space_id)
    .bind(user_id)
    .fetch_all(&mut *conn)
    .await?;
    for row in &skill_rows {
        if row.try_get::<Option<String>, _>("installId")?.is_some() {
            continue;
        }
        let home = home_of(row, &fallback, "chosen_home");
        let Some(home) = home else { continue };
        let name: String = row.try_get("name")?;
        if skill_name_taken(conn, &home, user_id, &name).await? {
            continue;
        }
        let id: String = row.try_get("id")?;
        sqlx::query(r#"UPDATE agent_skills SET "spaceId" = $2 WHERE id = $1"#)
            .bind(&id)
            .bind(&home)
            .execute(&mut *conn)
            .await?;
        sqlx::query(
            r#"DELETE FROM agent_skill_spaces WHERE "skillId" = $1 AND "spaceId" = $2"#,
        )
        .bind(&id)
        .bind(&home)
        .execute(&mut *conn)
        .await?;
    }

    // Plugins move as one with their servers and skills.
    let install_rows = sqlx::query(
        r#"SELECT s.id, s."allSpaces",
                  (SELECT x."spaceId" FROM capability_install_spaces x
                     JOIN spaces hs ON hs.id = x."spaceId" AND hs."deletingAt" IS NULL
                    WHERE x."installId" = s.id AND x."spaceId" <> $1
                    ORDER BY x."spaceId" ASC LIMIT 1) AS chosen_home
             FROM capability_installs s
            WHERE s."spaceId" = $1 AND s."userId" = $2
              AND (s."allSpaces" OR EXISTS (
                     SELECT 1 FROM capability_install_spaces x
                      WHERE x."installId" = s.id AND x."spaceId" <> $1))"#,
    )
    .bind(space_id)
    .bind(user_id)
    .fetch_all(&mut *conn)
    .await?;
    for row in &install_rows {
        let home = home_of(row, &fallback, "chosen_home");
        let Some(home) = home else { continue };
        let id: String = row.try_get("id")?;
        let slugs: Vec<String> = sqlx::query_scalar(
            r#"SELECT slug FROM mcp_servers WHERE "installId" = $1"#,
        )
        .bind(&id)
        .fetch_all(&mut *conn)
        .await?;
        let names: Vec<String> = sqlx::query_scalar(
            r#"SELECT name FROM agent_skills WHERE "installId" = $1"#,
        )
        .bind(&id)
        .fetch_all(&mut *conn)
        .await?;
        let mut taken = false;
        for slug in &slugs {
            taken |= slug_taken(conn, &home, user_id, slug).await?;
        }
        for name in &names {
            taken |= skill_name_taken(conn, &home, user_id, name).await?;
        }
        if taken {
            continue;
        }
        sqlx::query(r#"UPDATE capability_installs SET "spaceId" = $2 WHERE id = $1"#)
            .bind(&id)
            .bind(&home)
            .execute(&mut *conn)
            .await?;
        sqlx::query(r#"UPDATE mcp_servers SET "spaceId" = $2 WHERE "installId" = $1"#)
            .bind(&id)
            .bind(&home)
            .execute(&mut *conn)
            .await?;
        sqlx::query(r#"UPDATE agent_skills SET "spaceId" = $2 WHERE "installId" = $1"#)
            .bind(&id)
            .bind(&home)
            .execute(&mut *conn)
            .await?;
        sqlx::query(
            r#"DELETE FROM capability_install_spaces WHERE "installId" = $1 AND "spaceId" = $2"#,
        )
        .bind(&id)
        .bind(&home)
        .execute(&mut *conn)
        .await?;
    }
    Ok(())
}

fn home_of(
    row: &sqlx::postgres::PgRow,
    fallback: &Option<String>,
    chosen_column: &str,
) -> Option<String> {
    let all_spaces: bool = row.try_get("allSpaces").unwrap_or(false);
    if all_spaces {
        fallback.clone()
    } else {
        row.try_get::<Option<String>, _>(chosen_column).ok().flatten()
    }
}

async fn slug_taken(
    conn: &mut PgConnection,
    home: &str,
    user_id: &str,
    slug: &str,
) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar(
        r#"SELECT EXISTS (SELECT 1 FROM mcp_servers
                          WHERE "spaceId" = $1 AND "userId" = $2 AND slug = $3)"#,
    )
    .bind(home)
    .bind(user_id)
    .bind(slug)
    .fetch_one(&mut *conn)
    .await
}

async fn skill_name_taken(
    conn: &mut PgConnection,
    home: &str,
    user_id: &str,
    name: &str,
) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar(
        r#"SELECT EXISTS (SELECT 1 FROM agent_skills
                          WHERE "spaceId" = $1 AND "userId" = $2 AND lower(name) = lower($3))"#,
    )
    .bind(home)
    .bind(user_id)
    .bind(name)
    .fetch_one(&mut *conn)
    .await
}
