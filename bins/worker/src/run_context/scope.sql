SELECT t.id AS thread_id, s.id AS space_id, b.id AS bot_id, b."userId" AS owner_id,
       actor."userId" AS user_id, u.name AS requester, u.timezone,
       b.name, b.description, b.instructions, b."replyMode" AS reply_mode,
       b."modelProvider" AS model_provider, b."modelId" AS model_id,
       COALESCE(r.trigger, w.trigger, 'user') AS trigger,
       COALESCE(r."createdAt", w.created_at) AS created_at, r."sourceMessageId" AS source_id,
       t."memberUserId" IS NOT NULL AS private_chat,
       t."historyCompactionSummary" AS summary, t."historyCompactedUpToSeq" AS cursor,
       g.name AS group_name, t."externalConversationId" AS external_id,
       f.id AS routine_id, f.name AS routine_name, f."inChat" AS routine_in_chat,
       f."computerPromptHash" IS NOT NULL AS isolated_routine,
       (f."endsAt" IS NOT NULL AND f.active AND f."nextRunAt" IS NULL) AS routine_at_end,
       f.crons AS routine_crons, (f.watch IS NOT NULL AND f.watch <> 'null'::jsonb) AS routine_watches,
       f.timezone AS routine_zone, r."lateSince" AS late_since
FROM public.rakazo_runs w
LEFT JOIN runs r ON r.id = w.run_id
JOIN spaces s ON s.id = COALESCE(w.space_id, r."spaceId")
JOIN bots b ON b.id = w.bot_id AND b."spaceId" = s.id
JOIN threads t ON t.id = w.thread_id AND t."spaceId" = s.id
JOIN space_members actor ON actor."spaceId" = s.id
                         AND actor."userId" = COALESCE(w.user_id, r."userId")
JOIN "user" u ON u.id = actor."userId"
LEFT JOIN chat_groups g ON g.id = t."groupId" AND g."spaceId" = s.id
LEFT JOIN external_conversations e ON e.id = t."externalConversationId"
    AND e."spaceId" = s.id AND e."botId" = b.id AND e."userId" = actor."userId"
LEFT JOIN routines f ON f.id = r."routineId" AND f."spaceId" = s.id AND f."botId" = b.id
    AND f."userId" = actor."userId" AND f."memberUserId" IS NOT DISTINCT FROM t."memberUserId"
    AND (f."threadId" IS NULL OR f."threadId" = t.id)
WHERE w.run_id = $1
  AND s."deletingAt" IS NULL AND s."pausedAt" IS NULL
  AND b."archivedAt" IS NULL AND u."deactivatedAt" IS NULL
  AND (r.id IS NULL OR (
      r."spaceId" = s.id AND r."threadId" = t.id AND r."botId" = b.id
      AND r."userId" = actor."userId" AND (w.trigger IS NULL OR w.trigger = r.trigger)
  ))
  AND ((t."memberUserId" IS NOT NULL AND t."memberUserId" = actor."userId"
         AND t."memberBotId" = b.id AND t."botId" IS NULL AND b."conversationMode" = 'private'
         AND t."groupId" IS NULL AND t."externalConversationId" IS NULL)
       OR (t."memberUserId" IS NULL AND t."memberBotId" IS NULL AND (
          (t."externalConversationId" IS NOT NULL AND e.id IS NOT NULL
             AND COALESCE(r.trigger, w.trigger) = 'messaging' AND t."groupId" IS NULL
             AND (t."botId" IS NULL OR t."botId" = b.id))
          OR (t."externalConversationId" IS NULL AND (
             (t."groupId" IS NOT NULL AND t."botId" IS NULL AND g.id IS NOT NULL AND EXISTS (
                 SELECT FROM chat_group_members gm WHERE gm."groupId" = g.id AND gm."botId" = b.id
             ))
             OR (t."groupId" IS NULL AND t."botId" = b.id AND b."conversationMode" = 'shared')
          ))
       )))
  AND (COALESCE(r.trigger, w.trigger, 'user') <> 'api'
       OR (b."conversationMode" = 'shared' AND t."botId" = b.id
           AND t."memberUserId" IS NULL AND t."groupId" IS NULL AND t."externalConversationId" IS NULL))
