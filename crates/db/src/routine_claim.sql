WITH claimed AS MATERIALIZED (
SELECT r.id, r."spaceId", r."botId", r."userId", r.prompt, r.crons, r.timezone,
       r."endsAt", r."nextRunAt", r."modelProvider", r."modelId", r."thinkingLevel", r.watch,
       own.eligible AS member_home,
       home.id AS thread_id
FROM routines r
JOIN bots b ON b.id = r."botId" AND b."spaceId" = r."spaceId" AND b."archivedAt" IS NULL
JOIN spaces s ON s.id = r."spaceId" AND s."pausedAt" IS NULL AND s."deletingAt" IS NULL
CROSS JOIN LATERAL (
    SELECT b."conversationMode" = 'private'
        AND (r."memberUserId" IS NULL OR r."memberUserId" = r."userId")
        AND EXISTS (
            SELECT FROM space_members m JOIN "user" u ON u.id = m."userId"
            WHERE m."spaceId" = r."spaceId" AND u.id = r."userId" AND u."deactivatedAt" IS NULL
        ) AS eligible
) own
LEFT JOIN LATERAL (
    SELECT t.id FROM threads t
    WHERE t."spaceId" = r."spaceId" AND t."externalConversationId" IS NULL AND (
        (t.id = r."threadId" AND r."memberUserId" IS NULL
          AND t."botId" IS NULL AND t."memberBotId" IS NULL AND t."memberUserId" IS NULL
          AND EXISTS (
              SELECT FROM chat_groups g JOIN chat_group_members gm ON gm."groupId" = g.id
              WHERE g.id = t."groupId" AND g."spaceId" = r."spaceId"
                AND g."archivedAt" IS NULL AND gm."botId" = b.id
          ))
        OR (t."groupId" IS NULL AND (
            (b."conversationMode" = 'shared' AND r."memberUserId" IS NULL
                AND t."botId" = b.id AND t."memberBotId" IS NULL AND t."memberUserId" IS NULL)
            OR (b."conversationMode" = 'private' AND t."botId" IS NULL
                AND t."memberBotId" = b.id AND t."memberUserId" = r."userId"
                AND (r."memberUserId" IS NULL OR r."memberUserId" = r."userId"))
        ))
    )
    ORDER BY (t.id = r."threadId") DESC NULLS LAST, t.id LIMIT 1
) home ON true
WHERE r.active AND r."nextRunAt" IS NOT NULL AND r."nextRunAt" <= $1
-- Occurrences without a conversation stay due, so they must not use up the batch.
ORDER BY (home.id IS NULL AND NOT own.eligible), r."nextRunAt" ASC, r.id ASC
LIMIT $2
FOR UPDATE OF r SKIP LOCKED
FOR SHARE OF b SKIP LOCKED
)
-- Create member threads in their unique-key order across concurrent batches.
SELECT * FROM claimed ORDER BY "botId" COLLATE "C", "userId" COLLATE "C", "nextRunAt", id
