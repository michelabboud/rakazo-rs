use rakazo_contracts::ids::Actor;
use sqlx::{PgConnection, PgExecutor, Row};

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
pub(crate) use space_member_sql;

pub(crate) use rakazo_db::bot_chat_sql;

macro_rules! group_chat_sql {
    () => {
        r#"t."spaceId" = g."spaceId" AND t."groupId" = g.id AND g."archivedAt" IS NULL
           AND t."botId" IS NULL AND t."memberBotId" IS NULL AND t."memberUserId" IS NULL
           AND t."externalConversationId" IS NULL AND t."helperBotId" IS NULL
           AND (SELECT count(*) FROM chat_group_members gm JOIN bots gb ON gb.id = gm."botId"
                WHERE gm."groupId" = g.id AND gb."spaceId" = g."spaceId"
                  AND gb."archivedAt" IS NULL) >= 2"#
    };
}
// SQL uses the same minimum as the group contract.
const _: () = assert!(rakazo_contracts::spaces::GROUP_MEMBER_MIN == 2);
pub(crate) use group_chat_sql;

/// Predicate for a product chat with thread alias `t`. The arguments are SQL expressions.
macro_rules! conversation_visible_sql {
    ($space:literal, $user:literal, $archived:literal) => {
        concat!(
            r#"t."spaceId" = "#,
            $space,
            " AND ",
            $crate::conversation_scope::space_member_sql!($space, $user),
            r#" AND (EXISTS (SELECT 1 FROM bots b WHERE b.id = COALESCE(t."botId", t."memberBotId")
                            AND ("#,
            $archived,
            r#" OR b."archivedAt" IS NULL)
                            AND "#,
            $crate::conversation_scope::bot_chat_sql!($user),
            ")
                     OR EXISTS (SELECT 1 FROM chat_groups g WHERE g.id = t.\"groupId\" AND ",
            $crate::conversation_scope::group_chat_sql!(),
            "))",
        )
    };
}
pub(crate) use conversation_visible_sql;

// Routine history keeps a member's earlier runs available across a mode change.
macro_rules! thread_history_sql {
    ($space:literal, $user:literal) => {
        concat!(
            r#"t."spaceId" = "#,
            $space,
            r#" AND t."externalConversationId" IS NULL AND t."helperBotId" IS NULL
                 AND (t."memberUserId" IS NULL OR t."memberUserId" = "#,
            $user,
            ") AND ",
            $crate::conversation_scope::space_member_sql!($space, $user),
        )
    };
}
pub(crate) use thread_history_sql;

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
pub(crate) async fn ensure_member_threads<'e>(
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

pub(crate) async fn ensure_archived_member_threads(
    conn: &mut PgConnection,
    actor: &Actor,
    bot_ids: &[String],
) -> Result<(), sqlx::Error> {
    sqlx::query(ENSURE_MEMBER_THREADS)
        .bind(actor.space_id.as_str())
        .bind(actor.user_id.as_str())
        .bind(true)
        .bind(Option::<&str>::None)
        .bind(bot_ids)
        .execute(conn)
        .await?;
    Ok(())
}

const RESOLVE_CHAT: &str = concat!(
    r#"SELECT t.id, COALESCE(t."botId", t."memberBotId", t.id) AS bot_id, t."memberUserId"
       FROM threads t WHERE "#,
    conversation_visible_sql!("$1", "$2", "$3"),
    r#" AND ((t."botId" = $4 OR (t."memberBotId" = $4 AND t."memberUserId" = $2))
          OR ($5::text IS NOT NULL AND t."groupId" = $5)
          OR ($6::text IS NOT NULL AND t.id = $6))"#,
);

pub(crate) struct Chat {
    pub thread_id: String,
    pub bot_id: String,
    pub member_user_id: Option<String>,
}

pub(crate) async fn resolve_chat(
    pool: &sqlx::PgPool,
    actor: &Actor,
    bot_id: Option<&str>,
    group_id: Option<&str>,
    thread_id: Option<&str>,
    include_archived: bool,
) -> Result<Option<Chat>, sqlx::Error> {
    if [bot_id, group_id, thread_id].into_iter().flatten().count() != 1 {
        return Ok(None);
    }
    if let Some(bot_id) = bot_id {
        ensure_member_threads(
            pool,
            actor.space_id.as_str(),
            actor.user_id.as_str(),
            Some(bot_id),
            include_archived,
        )
        .await?;
    }
    sqlx::query(RESOLVE_CHAT)
        .bind(actor.space_id.as_str())
        .bind(actor.user_id.as_str())
        .bind(include_archived)
        .bind(bot_id)
        .bind(group_id)
        .bind(thread_id)
        .fetch_optional(pool)
        .await?
        .map(|row| {
            Ok(Chat {
                thread_id: row.try_get("id")?,
                bot_id: row.try_get("bot_id")?,
                member_user_id: row.try_get("memberUserId")?,
            })
        })
        .transpose()
}

pub(crate) async fn lock_membership(
    conn: &mut PgConnection,
    actor: &Actor,
) -> Result<Option<bool>, sqlx::Error> {
    sqlx::query_scalar(
        r#"SELECT s."pausedAt" IS NOT NULL
           FROM spaces s JOIN space_members m ON m."spaceId" = s.id
           WHERE s.id = $1 AND m."userId" = $2 AND s."deletingAt" IS NULL
           FOR SHARE OF s, m"#,
    )
    .bind(actor.space_id.as_str())
    .bind(actor.user_id.as_str())
    .fetch_optional(conn)
    .await
}

/// Stabilize the thread and its target before a dependent write. Recheck after waiting on locks.
pub(crate) async fn lock_chat(
    conn: &mut PgConnection,
    actor: &Actor,
    thread_id: &str,
    touch_bot: bool,
) -> Result<bool, sqlx::Error> {
    let row = sqlx::query(concat!(
        r#"SELECT COALESCE(t."botId", t."memberBotId") AS bot_id, t."groupId" AS group_id
           FROM threads t WHERE t.id = $3 AND "#,
        conversation_visible_sql!("$1", "$2", "FALSE"),
    ))
    .bind(actor.space_id.as_str())
    .bind(actor.user_id.as_str())
    .bind(thread_id)
    .fetch_optional(&mut *conn)
    .await?;
    let Some(row) = row else {
        return Ok(false);
    };
    if let Some(bot_id) = row.try_get::<Option<String>, _>("bot_id")? {
        let lock = if touch_bot {
            "SELECT id FROM bots WHERE id = $1 AND \"spaceId\" = $2 FOR NO KEY UPDATE"
        } else {
            "SELECT id FROM bots WHERE id = $1 AND \"spaceId\" = $2 FOR SHARE"
        };
        sqlx::query(lock)
            .bind(bot_id)
            .bind(actor.space_id.as_str())
            .fetch_optional(&mut *conn)
            .await?;
    } else {
        sqlx::query(r#"SELECT id FROM chat_groups WHERE id = $1 AND "spaceId" = $2 FOR SHARE"#)
            .bind(row.try_get::<String, _>("group_id")?)
            .bind(actor.space_id.as_str())
            .fetch_optional(&mut *conn)
            .await?;
    }
    Ok(sqlx::query_scalar::<_, String>(concat!(
        "SELECT t.id FROM threads t WHERE t.id = $3 AND ",
        conversation_visible_sql!("$1", "$2", "FALSE"),
        " FOR NO KEY UPDATE OF t",
    ))
    .bind(actor.space_id.as_str())
    .bind(actor.user_id.as_str())
    .bind(thread_id)
    .fetch_optional(conn)
    .await?
    .is_some())
}

#[cfg(test)]
mod tests;
