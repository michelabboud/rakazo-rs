//! Prompt-part loaders (MSG-27 B30): the teammate
//! directory rows and the group roster texts.

use rakazo_core::bot_messages::BotAddress;
use sqlx::{PgPool, Row};

use super::BotMessagesError;

/// TS `BOT_DIRECTORY_LIMIT`.
const BOT_DIRECTORY_LIMIT: i64 = 40;

/// The teammate directory rows (MSG-27 B30): the space's
/// other unarchived bots with a chat, oldest first.
pub async fn teammate_addresses(
    pool: &PgPool,
    space_id: &str,
    bot_id: &str,
) -> Result<Vec<BotAddress>, BotMessagesError> {
    let rows = sqlx::query(
        r#"SELECT id, name, description FROM bots
           WHERE "spaceId" = $1 AND "archivedAt" IS NULL AND id <> $2
             AND EXISTS (SELECT 1 FROM threads t WHERE t."botId" = bots.id)
           ORDER BY "createdAt" ASC, id ASC LIMIT $3"#,
    )
    .bind(space_id)
    .bind(bot_id)
    .bind(BOT_DIRECTORY_LIMIT)
    .fetch_all(pool)
    .await?;
    let mut bots = Vec::with_capacity(rows.len());
    for row in rows {
        bots.push(BotAddress {
            id: row.try_get("id")?,
            name: row.try_get("name")?,
            description: row.try_get("description")?,
        });
    }
    Ok(bots)
}

/// TS `loadGroupContext`: the group roster prompt text.
pub async fn load_group_context(
    pool: &PgPool,
    group_id: &str,
    self_bot: &BotAddress,
    shared_space: bool,
) -> Result<Option<String>, BotMessagesError> {
    let group = sqlx::query(r#"SELECT name FROM chat_groups WHERE id = $1"#)
        .bind(group_id)
        .fetch_optional(pool)
        .await?;
    let Some(group) = group else {
        return Ok(None);
    };
    let group_name: String = group.try_get("name")?;
    let rows = sqlx::query(
        r#"SELECT b.id, b.name, b.description FROM chat_group_members gm
           JOIN bots b ON b.id = gm."botId"
           WHERE gm."groupId" = $1 AND b."archivedAt" IS NULL
           ORDER BY gm."createdAt" ASC, gm.id ASC"#,
    )
    .bind(group_id)
    .fetch_all(pool)
    .await?;
    let mut members = Vec::with_capacity(rows.len());
    for row in rows {
        members.push(BotAddress {
            id: row.try_get("id")?,
            name: row.try_get("name")?,
            description: row.try_get("description")?,
        });
    }
    Ok(Some(rakazo_core::bot_messages::render_group_members_context(
        &group_name,
        &members,
        self_bot,
        shared_space,
    )))
}

/// TS `loadBotGroupDirectory`: the bot's groups prompt text.
pub async fn load_bot_group_directory(
    pool: &PgPool,
    bot_id: &str,
    space_id: &str,
) -> Result<Option<String>, BotMessagesError> {
    let group_rows = sqlx::query(
        r#"SELECT g.id, g.name FROM chat_groups g
           WHERE g."spaceId" = $1 AND g."archivedAt" IS NULL
             AND EXISTS (SELECT 1 FROM threads t WHERE t."groupId" = g.id)
             AND EXISTS (SELECT 1 FROM chat_group_members gm
                         JOIN bots b ON b.id = gm."botId"
                         WHERE gm."groupId" = g.id AND gm."botId" = $2
                           AND b."archivedAt" IS NULL)
           ORDER BY g."createdAt" ASC, g.id ASC LIMIT 40"#,
    )
    .bind(space_id)
    .bind(bot_id)
    .fetch_all(pool)
    .await?;
    let mut groups: Vec<(String, String, Vec<BotAddress>)> = Vec::with_capacity(group_rows.len());
    for row in &group_rows {
        let group_id: String = row.try_get("id")?;
        let name: String = row.try_get("name")?;
        let member_rows = sqlx::query(
            r#"SELECT b.id, b.name FROM chat_group_members gm
               JOIN bots b ON b.id = gm."botId"
               WHERE gm."groupId" = $1 AND b."archivedAt" IS NULL
               ORDER BY gm."createdAt" ASC, gm.id ASC"#,
        )
        .bind(&group_id)
        .fetch_all(pool)
        .await?;
        let mut members = Vec::with_capacity(member_rows.len());
        for member in member_rows {
            members.push(BotAddress {
                id: member.try_get("id")?,
                name: member.try_get("name")?,
                description: None,
            });
        }
        groups.push((group_id, name, members));
    }
    Ok(rakazo_core::bot_messages::render_bot_group_directory(&groups))
}
