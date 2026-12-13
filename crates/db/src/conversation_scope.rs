//! SQL for a bot chat with thread alias t and bot alias b.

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
