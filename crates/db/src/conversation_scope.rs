//! Common SQL for conversation membership, visibility, and member threads.

use sqlx::PgExecutor;

// The caller's bot chat follows the bot's current mode. Group chats have their own audience.
#[macro_export]
macro_rules! bot_chat_sql {
    ($user:literal) => {
        concat!(
            r#"t."spaceId" = b."spaceId"
                AND t."groupId" IS NULL AND t."externalConversationId" IS NULL
                AND t."helperBotId" IS NULL
                AND ((t."botId" = b.id AND b."conversationMode" = 'shared'
                      AND t."memberUserId" IS NULL AND t."memberBotId" IS NULL)
                  OR (t."memberBotId" = b.id AND b."conversationMode" = 'private'
                      AND t."botId" IS NULL AND t."memberUserId" = "#,
            $user,
            "))",
        )
    };
}

#[macro_export]
macro_rules! space_member_sql {
    ($space:literal, $user:literal) => {
        concat!(
            r#"EXISTS (SELECT 1 FROM space_members sm JOIN spaces s ON s.id = sm."spaceId"
                WHERE sm."spaceId" = "#,
            $space,
            r#" AND sm."userId" = "#,
            $user,
            r#" AND s."deletingAt" IS NULL)"#,
        )
    };
}

const ENSURE_MEMBER_THREADS: &str = concat!(
    r#"INSERT INTO threads (id, "spaceId", "userId", "memberBotId", "memberUserId")
       SELECT 'thread-' || gen_random_uuid(), b."spaceId", $2, b.id, $2
       FROM bots b WHERE b."spaceId" = $1 AND ($3 OR b."archivedAt" IS NULL)
         AND ($5::text[] IS NULL OR b.id = ANY($5))
         AND ($4::text IS NULL OR b.id = $4) AND b."conversationMode" = 'private'
         AND "#,
    space_member_sql!("$1", "$2"),
    r#" AND NOT EXISTS (SELECT 1 FROM threads t WHERE t."memberBotId" = b.id AND t."memberUserId" = $2)
       ON CONFLICT ("memberBotId", "memberUserId") DO NOTHING"#,
);

/// A private chat is created on entry, with one row per bot and member.
pub async fn ensure_member_threads<'e>(
    conn: impl PgExecutor<'e>,
    space_id: &str,
    user_id: &str,
    bot_id: Option<&str>,
    include_archived: bool,
) -> Result<(), sqlx::Error> {
    sqlx::query(ENSURE_MEMBER_THREADS)
        .bind(space_id)
        .bind(user_id)
        .bind(include_archived)
        .bind(bot_id)
        .bind(Option::<&[String]>::None)
        .execute(conn)
        .await?;
    Ok(())
}

pub async fn ensure_archived_member_threads<'e>(
    conn: impl PgExecutor<'e>,
    space_id: &str,
    user_id: &str,
    bot_ids: &[String],
) -> Result<(), sqlx::Error> {
    sqlx::query(ENSURE_MEMBER_THREADS)
        .bind(space_id)
        .bind(user_id)
        .bind(true)
        .bind(Option::<&str>::None)
        .bind(bot_ids)
        .execute(conn)
        .await?;
    Ok(())
}
