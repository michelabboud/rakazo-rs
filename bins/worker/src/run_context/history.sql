WITH input AS NOT MATERIALIZED (
    SELECT $1::text AS thread_id, $2::text AS space_id, $3::text AS bot_id, $4::text AS user_id,
           $5::text AS run_id, $6::text AS source_id, $7::int AS source_seq,
           $8::timestamptz AS created_at, $9::text AS channel_id, $10::bool AS source_only,
           $11::bool AS routine, $12::text AS routine_id, $13::int AS cursor,
           $17::text AS external_id
), readable AS NOT MATERIALIZED (
    SELECT m.id, m.seq, m.role
    FROM input i JOIN messages m ON m."threadId" = i.thread_id
    WHERE (
        m.id = i.source_id OR m."runId" = i.run_id
        OR CASE WHEN i.source_seq IS NULL THEN m."createdAt" <= i.created_at
                ELSE m.seq <= i.source_seq END
        -- A queued follow-up can have its predecessor's response appended after its own input.
        OR (m.role = 'bot' AND EXISTS (
            SELECT FROM public.rakazo_runs p
            WHERE p.run_id = m."runId" AND p.thread_id = i.thread_id AND p.space_id = i.space_id
              AND p.bot_id = m."botId"
              AND EXISTS (
                  SELECT FROM messages predecessor
                  WHERE predecessor."runId" = p.run_id AND predecessor."threadId" = i.thread_id
                    AND predecessor.role = 'user' AND predecessor.seq < i.source_seq
              )
        ))
        -- Steering attached to this attempt is already part of its current conversation.
        OR EXISTS (
            SELECT FROM steering_messages sm WHERE sm."messageId" = m.id AND sm."botId" = i.bot_id
                AND sm."runId" = i.run_id AND sm."userId" = i.user_id
                AND (sm."originTrigger" IS NULL OR sm."originTrigger" IN ('user', 'follow_up', 'messaging'))
        )
    )
      AND CASE WHEN i.source_only THEN m.id = i.source_id
               WHEN i.channel_id IS NOT NULL THEN
                   m.role = 'user' AND m.blocks @> jsonb_build_array(
                       jsonb_build_object('kind', 'channel_message', 'channelId', i.channel_id))
               ELSE i.external_id IS NULL OR NOT (m.blocks @> '[{"kind":"channel_message"}]'::jsonb)
          END
      AND (NOT i.routine OR (m.seq > COALESCE(i.cursor, -1) AND (
          (m.role = 'user' AND m."authorUserId" = i.user_id
              AND jsonb_typeof(m.blocks) = 'array'
              AND NOT jsonb_path_exists(m.blocks, '$[*] ? (@.kind == "channel_message" || !(exists(@.kind)))'))
          OR (m.role = 'bot' AND m."botId" = i.bot_id AND (
              EXISTS (SELECT FROM runs owned WHERE owned.id = m."runId"
                  AND owned."threadId" = i.thread_id AND owned."spaceId" = i.space_id
                  AND owned."botId" = i.bot_id AND owned."userId" = i.user_id
                  AND owned.trigger IN ('user', 'follow_up', 'routine'))
              OR EXISTS (SELECT FROM public.rakazo_runs owned WHERE owned.run_id = m."runId"
                  AND owned.thread_id = i.thread_id AND owned.space_id = i.space_id
                  AND owned.bot_id = i.bot_id AND owned.user_id = i.user_id
                  AND owned.trigger IN ('user', 'follow_up', 'routine'))
          ))
      )))
), recent AS (
    (SELECT id FROM readable ORDER BY seq DESC LIMIT $14)
    UNION
    (SELECT id FROM readable WHERE role = 'user' ORDER BY seq DESC LIMIT $15)
), earlier AS (
    SELECT last_reply.id
    FROM input i
    JOIN runs r ON r."routineId" = i.routine_id AND r."threadId" = i.thread_id
        AND r."spaceId" = i.space_id AND r."botId" = i.bot_id AND r."userId" = i.user_id
        AND r."createdAt" <= i.created_at AND r.id <> i.run_id
    LEFT JOIN public.rakazo_runs w ON w.run_id = r.id AND w.thread_id = i.thread_id
        AND w.space_id = i.space_id AND w.bot_id = i.bot_id AND w.user_id = i.user_id
    CROSS JOIN LATERAL (
        SELECT m.id FROM messages m WHERE m."runId" = r.id AND m."threadId" = i.thread_id
            AND m.role = 'bot' AND m."botId" = i.bot_id AND m.seq > COALESCE(i.cursor, -1)
        ORDER BY m.seq DESC LIMIT 1
    ) last_reply
    WHERE COALESCE(w.status, r.status) = 'completed'
    ORDER BY r."createdAt" DESC, r.id DESC LIMIT $16
), chosen AS (
    SELECT id, false AS earlier_result FROM recent
    UNION ALL
    SELECT e.id, true FROM earlier e WHERE NOT EXISTS (SELECT FROM recent WHERE recent.id = e.id)
)
SELECT m.id, m.seq, m.role, m."botId" AS bot_id, b.name AS bot_name, u.name AS author_name,
       m."createdAt" AS at, m."clientNonce" AS nonce, chosen.earlier_result,
       hidden.waiting OR attached.steering AS waiting, attached.steering,
       CASE WHEN NOT hidden.waiting THEN m.blocks END AS blocks,
       CASE WHEN NOT hidden.waiting AND NOT i.routine AND NOT i.source_only
            THEN m."replyToMessageId" END AS reply_id,
       CASE WHEN NOT hidden.waiting AND NOT i.routine AND NOT i.source_only
            THEN m."replyQuote" END AS excerpt,
       CASE WHEN NOT hidden.waiting AND NOT i.routine AND NOT i.source_only
                      AND i.channel_id IS NULL AND i.external_id IS NULL
            THEN m."replyQuotes" END AS quotes
FROM chosen JOIN messages m ON m.id = chosen.id
JOIN input i ON m."threadId" = i.thread_id
LEFT JOIN bots b ON b.id = m."botId" AND b."spaceId" = i.space_id
LEFT JOIN "user" u ON u.id = m."authorUserId"
CROSS JOIN LATERAL (
    SELECT m.role = 'user' AND m.id IS DISTINCT FROM i.source_id AND EXISTS (
        SELECT FROM steering_messages sm WHERE sm."messageId" = m.id
            AND sm."botId" = i.bot_id AND sm."runId" = i.run_id AND sm."userId" = i.user_id
            AND (sm."originTrigger" IS NULL OR sm."originTrigger" IN ('user', 'follow_up', 'messaging'))
    ) AS steering
) attached
CROSS JOIN LATERAL (
    SELECT COALESCE(m.id = i.source_id OR m."runId" = i.run_id, false)
           AND NOT attached.steering
           OR EXISTS (
               SELECT FROM steering_messages sm WHERE sm."messageId" = m.id
                   AND sm."botId" = i.bot_id AND sm."runId" IS NULL
           )
           OR EXISTS (
               SELECT FROM external_messages em
               WHERE em."externalConversationId" = i.external_id AND em."runId" = i.run_id
                 AND em."threadMessageId" = m.id
           ) AS waiting
) hidden
ORDER BY m.seq
