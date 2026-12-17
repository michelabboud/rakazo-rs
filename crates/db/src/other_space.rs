//! TS `bot-space.ts` (`otherSpaceOfBot` / `otherSpaceOfGroup`):
//! which of the caller's other Spaces holds a named bot or group.
//! One statement each, in a system transaction (the caller may not
//! hold tenant context for a Space they are not acting in).

use rakazo_contracts::spaces::GROUP_MEMBER_MIN;
use sqlx::PgPool;

use crate::system_tx::{Isolation, begin};

/// The caller's other Space holding their unarchived bot, if any.
pub async fn of_bot(
    pool: &PgPool,
    user_id: &str,
    space_id: &str,
    bot_id: &str,
) -> Result<Option<String>, sqlx::Error> {
    let mut tx = begin(pool, "find which of the caller's Spaces holds their bot", Isolation::ReadCommitted).await?;
    let found: Option<String> = sqlx::query_scalar(
        r#"SELECT b."spaceId" FROM bots b
           JOIN spaces s ON s.id = b."spaceId"
           WHERE b.id = $1 AND b."userId" = $2 AND b."archivedAt" IS NULL
             AND b."spaceId" <> $3 AND s."deletingAt" IS NULL
             AND EXISTS (SELECT 1 FROM space_members m
                         WHERE m."spaceId" = b."spaceId" AND m."userId" = $2)
           LIMIT 1"#,
    )
    .bind(bot_id)
    .bind(user_id)
    .bind(space_id)
    .fetch_optional(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(found)
}

/// The caller's other Space holding an openable group: at least
/// `GROUP_MEMBER_MIN` unarchived member bots, else the group reads
/// as archived in its own Space too.
pub async fn of_group(
    pool: &PgPool,
    user_id: &str,
    space_id: &str,
    group_id: &str,
) -> Result<Option<String>, sqlx::Error> {
    let mut tx = begin(pool, "find which of the caller's Spaces holds a group", Isolation::ReadCommitted).await?;
    let found: Option<(String, i64)> = sqlx::query_as(
        r#"SELECT g."spaceId" AS space_id,
                  (SELECT count(*) FROM chat_group_members gm
                     JOIN bots b ON b.id = gm."botId" AND b."spaceId" = g."spaceId"
                   WHERE gm."groupId" = g.id AND b."archivedAt" IS NULL) AS active_members
           FROM chat_groups g
           JOIN spaces s ON s.id = g."spaceId"
           WHERE g.id = $1 AND g."archivedAt" IS NULL
             AND g."spaceId" <> $2 AND s."deletingAt" IS NULL
             AND EXISTS (SELECT 1 FROM space_members m
                         WHERE m."spaceId" = g."spaceId" AND m."userId" = $3)
           LIMIT 1"#,
    )
    .bind(group_id)
    .bind(space_id)
    .bind(user_id)
    .fetch_optional(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(found.filter(|(_, count)| *count >= GROUP_MEMBER_MIN as i64).map(|(id, _)| id))
}
