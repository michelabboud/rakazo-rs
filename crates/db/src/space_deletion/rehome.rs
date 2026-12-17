//! Items homed in a leaving space move out before it
//! goes (ORG-7 D8): what other spaces use moves out
//! (`rehomeItemsLeaving` in
//! `apps/api/src/spaces/name-claims.ts`). Each item to
//! a space it is already available in, or — for an item
//! available everywhere — its owner's oldest other
//! space. A plugin moves with its servers and skills as
//! one; a server's accounts move with it.

use sqlx::{PgPool, Row};

use super::{SpaceDeletionError, SpaceDeletionResult};
use crate::system_tx::{Isolation, begin};

pub async fn rehome_items_leaving(pool: &PgPool, space_id: &str) -> SpaceDeletionResult<()> {
    // Installs (with their servers and skills as one).
    let installs = sqlx::query(
        r#"SELECT i.id, i."userId", i."allSpaces",
                  (SELECT x."spaceId" FROM capability_install_spaces x
                    WHERE x."installId" = i.id AND x."spaceId" <> $1
                    ORDER BY x."spaceId" ASC LIMIT 1) AS chosen_home
           FROM capability_installs i
           WHERE i."spaceId" = $1 AND i."userId" IS NOT NULL
             AND (i."allSpaces" OR EXISTS (
                    SELECT 1 FROM capability_install_spaces x
                     WHERE x."installId" = i.id AND x."spaceId" <> $1))
           ORDER BY i.id"#,
    )
    .bind(space_id)
    .fetch_all(pool)
    .await?;
    for row in &installs {
        let user_id: Option<String> = row.try_get("userId")?;
        let Some(user_id) = user_id else { continue };
        let home = next_home(pool, space_id, &user_id, row).await?;
        let Some(home) = home else { continue };
        let id: String = row.try_get("id")?;
        let mut tx = begin(
            pool,
            "rehome an install leaving a deleted space",
            Isolation::ReadCommitted,
        )
        .await?;
        let moved: Result<(), sqlx::Error> = async {
            sqlx::query(r#"UPDATE capability_installs SET "spaceId" = $2 WHERE id = $1"#)
                .bind(&id)
                .bind(&home)
                .execute(&mut *tx)
                .await?;
            sqlx::query(r#"UPDATE agent_skills SET "spaceId" = $2 WHERE "installId" = $1"#)
                .bind(&id)
                .bind(&home)
                .execute(&mut *tx)
                .await?;
            sqlx::query(r#"UPDATE mcp_servers SET "spaceId" = $2 WHERE "installId" = $1"#)
                .bind(&id)
                .bind(&home)
                .execute(&mut *tx)
                .await?;
            sqlx::query(
                r#"DELETE FROM capability_install_spaces
                    WHERE "installId" = $1 AND "spaceId" = $2"#,
            )
            .bind(&id)
            .bind(&home)
            .execute(&mut *tx)
            .await?;
            Ok::<(), sqlx::Error>(())
        }
        .await;
        finish_move(tx, moved).await?;
    }

    // Servers (their accounts move with them).
    let servers = sqlx::query(
        r#"SELECT s.id, s."userId", s."allSpaces",
                  (SELECT x."spaceId" FROM mcp_server_spaces x
                    WHERE x."serverId" = s.id AND x."spaceId" <> $1
                    ORDER BY x."spaceId" ASC LIMIT 1) AS chosen_home
           FROM mcp_servers s
           WHERE s."spaceId" = $1 AND s."installId" IS NULL AND s."accountOfId" IS NULL
             AND (s."allSpaces" OR EXISTS (
                    SELECT 1 FROM mcp_server_spaces x
                     WHERE x."serverId" = s.id AND x."spaceId" <> $1))
           ORDER BY s.id"#,
    )
    .bind(space_id)
    .fetch_all(pool)
    .await?;
    for row in &servers {
        let user_id: Option<String> = row.try_get("userId")?;
        let Some(user_id) = user_id else { continue };
        let home = next_home(pool, space_id, &user_id, row).await?;
        let Some(home) = home else { continue };
        let id: String = row.try_get("id")?;
        let mut tx = begin(
            pool,
            "rehome a server leaving a deleted space",
            Isolation::ReadCommitted,
        )
        .await?;
        let moved: Result<(), sqlx::Error> = async {
            crate::system_tx::lock_name(&mut tx, &format!("names:mcpServer:{user_id}")).await?;
            let account_ids: Vec<String> = sqlx::query_scalar(
                r#"SELECT id FROM mcp_servers
                    WHERE "accountOfId" = $1 AND "spaceId" = $2"#,
            )
            .bind(&id)
            .bind(space_id)
            .fetch_all(&mut *tx)
            .await?;
            let mut ids = vec![id.clone()];
            ids.extend(account_ids);
            sqlx::query(r#"UPDATE mcp_servers SET "spaceId" = $2 WHERE id = ANY($1)"#)
                .bind(&ids)
                .bind(&home)
                .execute(&mut *tx)
                .await?;
            sqlx::query(
                r#"DELETE FROM mcp_server_spaces
                    WHERE "serverId" = ANY($1) AND "spaceId" = $2"#,
            )
            .bind(&ids)
            .bind(&home)
            .execute(&mut *tx)
            .await?;
            Ok::<(), sqlx::Error>(())
        }
        .await;
        finish_move(tx, moved).await?;
    }

    // Skills.
    let skills = sqlx::query(
        r#"SELECT s.id, s."userId", s."allSpaces",
                  (SELECT x."spaceId" FROM agent_skill_spaces x
                    WHERE x."skillId" = s.id AND x."spaceId" <> $1
                    ORDER BY x."spaceId" ASC LIMIT 1) AS chosen_home
           FROM agent_skills s
           WHERE s."spaceId" = $1 AND s."installId" IS NULL AND s."userId" IS NOT NULL
             AND (s."allSpaces" OR EXISTS (
                    SELECT 1 FROM agent_skill_spaces x
                     WHERE x."skillId" = s.id AND x."spaceId" <> $1))
           ORDER BY s.id"#,
    )
    .bind(space_id)
    .fetch_all(pool)
    .await?;
    for row in &skills {
        let user_id: Option<String> = row.try_get("userId")?;
        let Some(user_id) = user_id else { continue };
        let home = next_home(pool, space_id, &user_id, row).await?;
        let Some(home) = home else { continue };
        let id: String = row.try_get("id")?;
        let mut tx = begin(
            pool,
            "rehome a skill leaving a deleted space",
            Isolation::ReadCommitted,
        )
        .await?;
        let moved: Result<(), sqlx::Error> = async {
            sqlx::query(r#"UPDATE agent_skills SET "spaceId" = $2 WHERE id = $1"#)
                .bind(&id)
                .bind(&home)
                .execute(&mut *tx)
                .await?;
            sqlx::query(
                r#"DELETE FROM agent_skill_spaces
                    WHERE "skillId" = $1 AND "spaceId" = $2"#,
            )
            .bind(&id)
            .bind(&home)
            .execute(&mut *tx)
            .await?;
            Ok::<(), sqlx::Error>(())
        }
        .await;
        finish_move(tx, moved).await?;
    }
    Ok(())
}

/// An item's next home: a listed space other than the
/// leaving one, else — for an everywhere item — its
/// owner's oldest other space that is not being deleted.
async fn next_home(
    pool: &PgPool,
    space_id: &str,
    user_id: &str,
    row: &sqlx::postgres::PgRow,
) -> SpaceDeletionResult<Option<String>> {
    let chosen: Option<String> = row.try_get("chosen_home")?;
    if chosen.is_some() {
        return Ok(chosen);
    }
    let all_spaces: bool = row.try_get("allSpaces")?;
    if !all_spaces {
        return Ok(None);
    }
    let other: Option<String> = sqlx::query_scalar(
        r#"SELECT sm."spaceId"
           FROM space_members sm
           JOIN spaces s ON s.id = sm."spaceId" AND s."deletingAt" IS NULL
           WHERE sm."userId" = $1 AND sm."spaceId" <> $2
           ORDER BY sm."createdAt" ASC, sm.id ASC
           LIMIT 1"#,
    )
    .bind(user_id)
    .bind(space_id)
    .fetch_optional(pool)
    .await?;
    Ok(other)
}

/// Commit one item's move; a unique violation (the new
/// home already holds the same identity) leaves the
/// item where it is, as TS's catch does.
async fn finish_move(
    tx: sqlx::Transaction<'_, sqlx::Postgres>,
    moved: Result<(), sqlx::Error>,
) -> SpaceDeletionResult<()> {
    match moved {
        Ok(()) => {
            tx.commit().await?;
            Ok(())
        }
        Err(error) => {
            let code = error
                .as_database_error()
                .and_then(|db| db.code())
                .map(|c| c.to_string());
            if code.as_deref() == Some("23505") {
                return Ok(());
            }
            Err(SpaceDeletionError::Database(error))
        }
    }
}
