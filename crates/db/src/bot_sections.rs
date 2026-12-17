//! Bot list sections (ACC-10 S1-S8): list, create (with an optional
//! bot or group filed into the section), rename and remove.
//! Sections belong to the space, not the person who made them: one
//! name per space, serialized by the space's content-creation lock.
//! TS sources: packages/db/src/bots/bot-repository.ts
//! (`listBotSections`, `createBotSection`, `updateBotSection`,
//! `deleteBotSection`), packages/db/src/spaces/spaces.ts
//! (`lockSpaceForContentCreation`).

use chrono::{NaiveDateTime, Utc};
use sqlx::{PgConnection, PgPool, Row};

use rakazo_contracts::bots_rpc::RemoveBotSectionOutput;
use rakazo_contracts::spaces::BotSection;

use crate::chat_blocks::new_id;
use crate::error::DbError;
use crate::tenant::set_tenant;

#[derive(Debug, thiserror::Error)]
pub enum BotSectionsError {
    /// TS `IsolationError`: unknown here, or not a member.
    #[error("Resource not found")]
    NotFound,
    /// TS `BotSectionNameConflictError`.
    #[error("Section name already used")]
    NameConflict,
    /// TS `SpacePausedError`.
    #[error("This space is paused")]
    Paused,
    /// TS `SpaceDeletionInProgressError`.
    #[error("Space deletion is already in progress")]
    Deleting,
    #[error("bot sections storage failed: {0}")]
    Storage(#[from] DbError),
}

impl From<sqlx::Error> for BotSectionsError {
    fn from(error: sqlx::Error) -> Self {
        Self::Storage(error.into())
    }
}

pub type Result<T> = std::result::Result<T, BotSectionsError>;

/// The chat a create files into the section (S3, S6).
#[derive(Clone, Copy)]
pub enum SectionTarget<'a> {
    Bot(&'a str),
    Group(&'a str),
}

const SECTION_COLUMNS: &str = r#"id, "name", "position", "createdAt", "updatedAt""#;

fn row_to_section(row: &sqlx::postgres::PgRow) -> Result<BotSection> {
    let created_at: NaiveDateTime = row.try_get("createdAt")?;
    let updated_at: NaiveDateTime = row.try_get("updatedAt")?;
    Ok(BotSection {
        id: rakazo_contracts::ids::Id::new(crate::pg_row::column::<String>(row, "id")?)
            .map_err(|_| DbError::Message("bot section row has an invalid id".into()))?,
        name: row.try_get("name")?,
        position: i64::from(row.try_get::<i32, _>("position")?),
        created_at: created_at.format("%Y-%m-%dT%H:%M:%S%.3fZ").to_string(),
        updated_at: updated_at.format("%Y-%m-%dT%H:%M:%S%.3fZ").to_string(),
    })
}

fn is_unique_violation(error: &sqlx::Error) -> bool {
    matches!(error, sqlx::Error::Database(db) if db.code().as_deref() == Some("23505"))
}

/// TS `lockSpaceForContentCreation`: the space lock (seed 0), then
/// membership, then the paused/deleting refusals.
pub async fn lock_space_for_creation(
    conn: &mut PgConnection,
    space_id: &str,
    user_id: &str,
) -> Result<()> {
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
        .bind(space_id)
        .execute(&mut *conn)
        .await?;
    let row = sqlx::query(
        r#"SELECT s."deletingAt" IS NOT NULL AS deleting,
                  s."pausedAt" IS NOT NULL AS paused
           FROM space_members m
           JOIN spaces s ON s.id = m."spaceId"
           WHERE m."spaceId" = $1 AND m."userId" = $2"#,
    )
    .bind(space_id)
    .bind(user_id)
    .fetch_optional(&mut *conn)
    .await?;
    let Some(row) = row else {
        return Err(BotSectionsError::NotFound);
    };
    if row.try_get::<bool, _>("deleting")? {
        return Err(BotSectionsError::Deleting);
    }
    if row.try_get::<bool, _>("paused")? {
        return Err(BotSectionsError::Paused);
    }
    Ok(())
}

/// S1: every section of the space, whoever made it, by position,
/// then creation, then id.
pub async fn list(pool: &PgPool, space_id: &str) -> Result<Vec<BotSection>> {
    let sql = format!(
        "SELECT {SECTION_COLUMNS} FROM bot_sections WHERE \"spaceId\" = $1 \
         ORDER BY \"position\" ASC, \"createdAt\" ASC, id ASC"
    );
    let rows = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(space_id)
        .fetch_all(pool)
        .await?;
    rows.iter().map(row_to_section).collect()
}

async fn attach_target(
    conn: &mut PgConnection,
    target: &SectionTarget<'_>,
    section_id: &str,
    now: NaiveDateTime,
) -> Result<()> {
    match target {
        SectionTarget::Bot(bot_id) => {
            sqlx::query(r#"UPDATE bots SET "sectionId" = $1, "updatedAt" = $2 WHERE id = $3"#)
                .bind(section_id)
                .bind(now)
                .bind(bot_id)
                .execute(&mut *conn)
                .await?;
        }
        SectionTarget::Group(group_id) => {
            sqlx::query(
                r#"UPDATE chat_groups SET "sectionId" = $1, "updatedAt" = $2 WHERE id = $3"#,
            )
            .bind(section_id)
            .bind(now)
            .bind(group_id)
            .execute(&mut *conn)
            .await?;
        }
    }
    Ok(())
}

/// S2-S6: target check first, then the space lock, membership and
/// the paused/deleting refusals, then the name. An existing section
/// of this name is used when filing a chat, and a conflict when
/// creating a standalone section.
pub async fn create(
    pool: &PgPool,
    space_id: &str,
    user_id: &str,
    name: &str,
    target: Option<SectionTarget<'_>>,
) -> Result<BotSection> {
    let mut tx = pool.begin().await?;
    set_tenant(&mut tx, space_id, user_id).await?;

    if let Some(target) = &target {
        let found = match target {
            SectionTarget::Bot(bot_id) => {
                sqlx::query_scalar::<_, String>(
                    r#"SELECT id FROM bots
                   WHERE id = $1 AND "spaceId" = $2 AND "archivedAt" IS NULL"#,
                )
                .bind(bot_id)
                .bind(space_id)
                .fetch_optional(&mut *tx)
                .await?
            }
            SectionTarget::Group(group_id) => {
                sqlx::query_scalar::<_, String>(
                    r#"SELECT id FROM chat_groups
                   WHERE id = $1 AND "spaceId" = $2 AND "archivedAt" IS NULL"#,
                )
                .bind(group_id)
                .bind(space_id)
                .fetch_optional(&mut *tx)
                .await?
            }
        };
        if found.is_none() {
            return Err(BotSectionsError::NotFound);
        }
    }

    lock_space_for_creation(&mut tx, space_id, user_id).await?;

    let existing_sql = format!(
        "SELECT {SECTION_COLUMNS} FROM bot_sections \
         WHERE \"spaceId\" = $1 AND \"name\" = $2 \
         ORDER BY \"position\" ASC, \"createdAt\" ASC, id ASC LIMIT 1"
    );
    let existing = sqlx::query(sqlx::AssertSqlSafe(existing_sql))
        .bind(space_id)
        .bind(name)
        .fetch_optional(&mut *tx)
        .await?;
    let now = Utc::now().naive_utc();
    let section = match existing {
        Some(row) => {
            if target.is_none() {
                return Err(BotSectionsError::NameConflict);
            }
            row_to_section(&row)?
        }
        None => {
            let position: i32 = sqlx::query_scalar(
                r#"SELECT COALESCE(MAX("position"), -1) + 1
                   FROM bot_sections WHERE "spaceId" = $1"#,
            )
            .bind(space_id)
            .fetch_one(&mut *tx)
            .await?;
            let id = new_id("section");
            let inserted = sqlx::query(sqlx::AssertSqlSafe(format!(
                "INSERT INTO bot_sections (id, \"spaceId\", \"userId\", \"name\", \"position\", \
                 \"createdAt\", \"updatedAt\") VALUES ($1, $2, $3, $4, $5, $6, $7) \
                 RETURNING {SECTION_COLUMNS}"
            )))
            .bind(&id)
            .bind(space_id)
            .bind(user_id)
            .bind(name)
            .bind(position)
            .bind(now)
            .bind(now)
            .fetch_one(&mut *tx)
            .await
            .map_err(|error| {
                if is_unique_violation(&error) {
                    BotSectionsError::NameConflict
                } else {
                    BotSectionsError::from(error)
                }
            })?;
            row_to_section(&inserted)?
        }
    };

    if let Some(target) = &target {
        attach_target(&mut tx, target, section.id.as_str(), now).await?;
    }
    tx.commit().await?;
    Ok(section)
}

/// S7: unknown in this space is 404; the same name answers the row
/// unchanged; only a differing name takes the space lock and the
/// name check.
pub async fn rename(
    pool: &PgPool,
    space_id: &str,
    user_id: &str,
    section_id: &str,
    name: &str,
) -> Result<BotSection> {
    let mut tx = pool.begin().await?;
    set_tenant(&mut tx, space_id, user_id).await?;

    let read_sql =
        format!("SELECT {SECTION_COLUMNS} FROM bot_sections WHERE id = $1 AND \"spaceId\" = $2");
    let row = sqlx::query(sqlx::AssertSqlSafe(read_sql))
        .bind(section_id)
        .bind(space_id)
        .fetch_optional(&mut *tx)
        .await?;
    let Some(row) = row else {
        return Err(BotSectionsError::NotFound);
    };
    let current = row_to_section(&row)?;
    if current.name == name {
        tx.commit().await?;
        return Ok(current);
    }

    lock_space_for_creation(&mut tx, space_id, user_id).await?;
    let taken: Option<String> = sqlx::query_scalar(
        r#"SELECT id FROM bot_sections
           WHERE "spaceId" = $1 AND "name" = $2 AND id <> $3 LIMIT 1"#,
    )
    .bind(space_id)
    .bind(name)
    .bind(section_id)
    .fetch_optional(&mut *tx)
    .await?;
    if taken.is_some() {
        return Err(BotSectionsError::NameConflict);
    }

    let updated = sqlx::query(sqlx::AssertSqlSafe(format!(
        "UPDATE bot_sections SET \"name\" = $1, \"updatedAt\" = $2 \
         WHERE id = $3 RETURNING {SECTION_COLUMNS}"
    )))
    .bind(name)
    .bind(Utc::now().naive_utc())
    .bind(section_id)
    .fetch_one(&mut *tx)
    .await
    .map_err(|error| {
        if is_unique_violation(&error) {
            BotSectionsError::NameConflict
        } else {
            BotSectionsError::from(error)
        }
    })?;
    let section = row_to_section(&updated)?;
    tx.commit().await?;
    Ok(section)
}

/// S8: the row locked `FOR UPDATE`, archived chats counted too, the
/// row deleted; the foreign keys empty the chats' sections.
pub async fn remove(
    pool: &PgPool,
    space_id: &str,
    user_id: &str,
    section_id: &str,
) -> Result<RemoveBotSectionOutput> {
    let mut tx = pool.begin().await?;
    set_tenant(&mut tx, space_id, user_id).await?;

    let locked: Option<String> = sqlx::query_scalar(
        r#"SELECT id FROM bot_sections WHERE id = $1 AND "spaceId" = $2 FOR UPDATE"#,
    )
    .bind(section_id)
    .bind(space_id)
    .fetch_optional(&mut *tx)
    .await?;
    if locked.is_none() {
        return Err(BotSectionsError::NotFound);
    }
    let released_bots: i64 =
        sqlx::query_scalar(r#"SELECT COUNT(*) FROM bots WHERE "sectionId" = $1"#)
            .bind(section_id)
            .fetch_one(&mut *tx)
            .await?;
    let released_groups: i64 =
        sqlx::query_scalar(r#"SELECT COUNT(*) FROM chat_groups WHERE "sectionId" = $1"#)
            .bind(section_id)
            .fetch_one(&mut *tx)
            .await?;
    sqlx::query("DELETE FROM bot_sections WHERE id = $1")
        .bind(section_id)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(RemoveBotSectionOutput {
        id: section_id.to_owned(),
        released_bots,
        released_groups,
    })
}
