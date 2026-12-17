SELECT t.id AS thread_id, b."spaceId" AS space_id, b.id AS bot_id, b."userId" AS owner_id,
       COALESCE(w.user_id, r."userId") AS user_id, u.name AS requester, u.timezone,
       CASE WHEN u."deactivatedAt" IS NOT NULL THEN 'account_deactivated'
            WHEN s.id IS NULL OR s."deletingAt" IS NOT NULL THEN 'space_deleted'
            WHEN s."pausedAt" IS NOT NULL THEN 'space_paused'
            WHEN actor.id IS NULL THEN 'former_member' END AS cancellation,
       origin.id IS NOT NULL AS has_origin, b."archivedAt" IS NOT NULL AS bot_archived,
       b.name, b.description, b.instructions, b."replyMode" AS reply_mode,
       b."fleetManagement" AS fleet_management, b."conversationMode" AS conversation_mode,
       CASE WHEN r."modelProvider" IS NOT NULL AND r."modelId" IS NOT NULL
            THEN r."modelProvider" ELSE b."modelProvider" END AS model_provider,
       CASE WHEN r."modelProvider" IS NOT NULL AND r."modelId" IS NOT NULL
            THEN r."modelId" ELSE b."modelId" END AS model_id,
       b."modelProvider" AS bot_model_provider, b."modelId" AS bot_model_id,
       b."modelCredentialId" AS bot_model_connection,
       COALESCE(w.trigger = 'api', false) AND r.id IS NULL
           AND w.model_provider IS NOT NULL AND w.model_id IS NOT NULL AS deployment_model,
       COALESCE(r.trigger, w.trigger, 'user') AS trigger,
       r.id IS NOT NULL AS canonical_run, r."createdAt" AS canonical_created_at,
       w.created_at AS mirror_created_at, r."sourceMessageId" AS source_id,
       r."delegatedFromRunId" AS delegated_from_run_id,
       t."memberUserId" IS NOT NULL AS private_chat,
       t."userId" AS thread_owner_id, t."historyCompactionSummary" AS summary, t."historyCompactedUpToSeq" AS cursor,
       g.name AS group_name, t."externalConversationId" AS external_id,
       f.id AS routine_id, f.name AS routine_name, f."inChat" AS routine_in_chat,
       f."computerPromptHash" IS NOT NULL AS isolated_routine,
       (f."endsAt" IS NOT NULL AND f.active AND f."nextRunAt" IS NULL) AS routine_at_end,
       f.crons AS routine_crons, (f.watch IS NOT NULL AND f.watch <> 'null'::jsonb) AS routine_watches,
       f.timezone AS routine_zone, r."lateSince" AS late_since,
       s."organizationId" AS organization_id,
       b."disabledBuiltinTools" AS disabled_builtin_tools,
       r."taskId" AS task_id, t."groupId" AS group_id,
       t."memberUserId" AS member_user_id, r."clientNonce" AS client_nonce,
       r."leaseFence" AS lease_fence, r."leaseOwner" AS lease_owner
FROM public.rakazo_runs w
LEFT JOIN runs r ON r.id = w.run_id
JOIN bots b ON b.id = w.bot_id AND b."spaceId" = COALESCE(w.space_id, r."spaceId")
JOIN threads t ON t.id = w.thread_id AND t."spaceId" = b."spaceId"
LEFT JOIN runs origin ON origin.id = r."delegatedFromRunId" AND origin."spaceId" = r."spaceId"
    AND origin."botId" = r."botId" AND origin."userId" = r."userId"
LEFT JOIN spaces s ON s.id = b."spaceId"
LEFT JOIN space_members actor ON actor."spaceId" = b."spaceId"
                              AND actor."userId" = COALESCE(w.user_id, r."userId")
JOIN "user" u ON u.id = COALESCE(w.user_id, r."userId")
LEFT JOIN chat_groups g ON g.id = t."groupId" AND g."spaceId" = b."spaceId"
LEFT JOIN external_conversations e ON e.id = t."externalConversationId"
    AND e."spaceId" = b."spaceId" AND e."botId" = b.id AND e."userId" = u.id
LEFT JOIN routines f ON f.id = r."routineId" AND f."spaceId" = b."spaceId" AND f."botId" = b.id
    AND f."userId" = u.id AND (f."memberUserId" IS NULL OR f."memberUserId" = t."memberUserId")
WHERE w.run_id = $1
  AND (r.id IS NULL OR (
      r."spaceId" = b."spaceId" AND r."threadId" = t.id AND r."botId" = b.id
      AND r."userId" = u.id AND (w.trigger IS NULL OR w.trigger = r.trigger)
  ))
  AND ((t."memberUserId" IS NOT NULL AND t."memberUserId" = u.id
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
