-- The TS readUsageBreakdown statement (BIL-4 B2-B10),
-- one snapshot: calls fold per run/day/model/bot, then
-- every section sums those. Parameters:
--   $1 text[] space ids, $2 user id,
--   $3 timestamp(3)[] local day starts (UTC instants),
--   $4 now, $5 provider, $6 model, $7 bot id (nullable
--   filters), $8 window start (nullable: all-range).
WITH RECURSIVE calls AS (
  SELECT COALESCE(u."parentRunId", u."runId") AS "runId",
    width_bucket(u."createdAt", $3) AS day,
    u.provider, u.model, u."botId",
    COUNT(*) AS "modelCalls",
    SUM(u."inputTokens")::double precision AS "inputTokens",
    BOOL_AND(u."inputTokens" IS NOT NULL OR u."operationKind" IN ('image', 'video')) AS "inputComplete",
    SUM(u."outputTokens")::double precision AS "outputTokens",
    BOOL_AND(u."outputTokens" IS NOT NULL OR u."operationKind" IN ('image', 'video')) AS "outputComplete",
    SUM(u."totalTokens")::double precision AS "totalTokens",
    BOOL_AND(u."totalTokens" IS NOT NULL OR u."operationKind" IN ('image', 'video')) AS "totalComplete",
    SUM(u."costUsd")::double precision AS "costUsd",
    BOOL_AND(u."costUsd" IS NOT NULL OR u."operationKind" IN ('image', 'video')) AS "costComplete",
    COUNT(*) FILTER (WHERE u."costUsd" IS NULL) AS "unpricedCalls",
    SUM(u."cacheReadTokens")::double precision AS "cachedTokens",
    BOOL_AND(COALESCE(u."cacheReadTokens" > 0 OR (u."cacheReadTokens" = 0 AND u."totalTokens" IS NOT NULL), false) OR u."operationKind" IN ('image', 'video')) AS "cachedComplete"
  FROM usage_records u
  WHERE u."spaceId" = ANY($1) AND u."userId" = $2 AND u."fundingSource" = 'customer'
    AND u."createdAt" <= $4
    AND ($8::timestamp(3) IS NULL OR u."createdAt" >= $8)
  GROUP BY 1, 2, 3, 4, 5
), selected AS (
  SELECT * FROM calls u
  WHERE ($5::text IS NULL OR u.provider = $5)
    AND ($6::text IS NULL OR u.model = $6)
    AND ($7::text IS NULL OR u."botId" = $7)
), by_run AS (
  SELECT u."runId",
    SUM(u."modelCalls")::double precision AS "modelCalls",
    SUM(u."inputTokens") AS "inputTokens",
    BOOL_AND(u."inputComplete") AS "inputComplete",
    SUM(u."outputTokens") AS "outputTokens",
    BOOL_AND(u."outputComplete") AS "outputComplete",
    SUM(u."totalTokens") AS "totalTokens",
    BOOL_AND(u."totalComplete") AS "totalComplete",
    SUM(u."costUsd") AS "costUsd",
    BOOL_AND(u."costComplete") AS "costComplete"
  FROM selected u GROUP BY 1
), chain AS (
  SELECT u."runId", r."routineId", r."delegatedFromRunId", 0 AS depth
  FROM by_run u
  JOIN runs r ON r.id = u."runId" AND r."spaceId" = ANY($1) AND r."userId" = $2
  UNION ALL
  SELECT chain."runId", r."routineId", r."delegatedFromRunId", chain.depth + 1
  FROM chain
  JOIN runs r ON r.id = chain."delegatedFromRunId" AND r."spaceId" = ANY($1) AND r."userId" = $2
  WHERE chain."routineId" IS NULL AND chain.depth < 16
)
SELECT
  (SELECT row_to_json(t) FROM (
    SELECT COUNT(DISTINCT u."runId")::int AS runs,
      SUM(u."modelCalls")::double precision AS "modelCalls",
      SUM(u."inputTokens") AS "inputTokens",
      BOOL_AND(u."inputComplete") AS "inputComplete",
      SUM(u."outputTokens") AS "outputTokens",
      BOOL_AND(u."outputComplete") AS "outputComplete",
      SUM(u."totalTokens") AS "totalTokens",
      BOOL_AND(u."totalComplete") AS "totalComplete",
      SUM(u."costUsd") AS "costUsd",
      BOOL_AND(u."costComplete") AS "costComplete",
      SUM(u."unpricedCalls")::int AS "unpricedCalls"
    FROM selected u
  ) t) AS totals,
  (SELECT COALESCE(json_agg(t ORDER BY COALESCE(t."totalTokens", 0) DESC, t."modelCalls" DESC), '[]') FROM (
    SELECT u.provider, u.model, COUNT(DISTINCT u."runId")::int AS runs,
      SUM(u."modelCalls")::double precision AS "modelCalls",
      SUM(u."inputTokens") AS "inputTokens",
      BOOL_AND(u."inputComplete") AS "inputComplete",
      SUM(u."outputTokens") AS "outputTokens",
      BOOL_AND(u."outputComplete") AS "outputComplete",
      SUM(u."totalTokens") AS "totalTokens",
      BOOL_AND(u."totalComplete") AS "totalComplete",
      SUM(u."costUsd") AS "costUsd",
      BOOL_AND(u."costComplete") AS "costComplete",
      SUM(u."cachedTokens") AS "cachedTokens",
      BOOL_AND(u."cachedComplete") AS "cachedComplete"
    FROM selected u GROUP BY u.provider, u.model
  ) t) AS models,
  (SELECT COALESCE(json_agg(t), '[]') FROM (
    SELECT u.day,
      SUM(u."modelCalls")::double precision AS "modelCalls",
      SUM(u."inputTokens") AS "inputTokens",
      BOOL_AND(u."inputComplete") AS "inputComplete",
      SUM(u."outputTokens") AS "outputTokens",
      BOOL_AND(u."outputComplete") AS "outputComplete",
      SUM(u."totalTokens") AS "totalTokens",
      BOOL_AND(u."totalComplete") AS "totalComplete",
      SUM(u."costUsd") AS "costUsd",
      BOOL_AND(u."costComplete") AS "costComplete"
    FROM selected u GROUP BY u.day
  ) t) AS days,
  (SELECT COALESCE(json_agg(t ORDER BY COALESCE(t."totalTokens", 0) DESC, t."modelCalls" DESC), '[]') FROM (
    SELECT u."botId", COALESCE(b.name, bd.name) AS name, (b.id IS NULL) AS deleted,
      COUNT(DISTINCT u."runId")::int AS runs,
      SUM(u."modelCalls")::double precision AS "modelCalls",
      SUM(u."inputTokens") AS "inputTokens",
      BOOL_AND(u."inputComplete") AS "inputComplete",
      SUM(u."outputTokens") AS "outputTokens",
      BOOL_AND(u."outputComplete") AS "outputComplete",
      SUM(u."totalTokens") AS "totalTokens",
      BOOL_AND(u."totalComplete") AS "totalComplete",
      SUM(u."costUsd") AS "costUsd",
      BOOL_AND(u."costComplete") AS "costComplete"
    FROM calls u
    LEFT JOIN bots b ON b.id = u."botId"
    LEFT JOIN bot_deletions bd ON bd.id = u."botId"
    WHERE u."botId" IS NOT NULL
    GROUP BY u."botId", b.id, b.name, bd.name
  ) t) AS bots,
  (SELECT COALESCE(json_agg(json_build_object('provider', t.provider, 'model', t.model) ORDER BY COALESCE(t."totalTokens", 0) DESC, t."modelCalls" DESC), '[]') FROM (
    SELECT u.provider, u.model, SUM(u."totalTokens") AS "totalTokens", SUM(u."modelCalls") AS "modelCalls"
    FROM calls u GROUP BY u.provider, u.model
  ) t) AS "modelOptions",
  (SELECT COALESCE(json_agg(t ORDER BY t."routineId" IS NULL, COALESCE(t."totalTokens", 0) DESC, t."modelCalls" DESC, t."routineId"), '[]') FROM (
    SELECT ro.id AS "routineId", ro.name, b.name AS "botName", COUNT(u."runId")::int AS runs,
      SUM(u."modelCalls")::double precision AS "modelCalls",
      SUM(u."inputTokens") AS "inputTokens",
      BOOL_AND(u."inputComplete") AS "inputComplete",
      SUM(u."outputTokens") AS "outputTokens",
      BOOL_AND(u."outputComplete") AS "outputComplete",
      SUM(u."totalTokens") AS "totalTokens",
      BOOL_AND(u."totalComplete") AS "totalComplete",
      SUM(u."costUsd") AS "costUsd",
      BOOL_AND(u."costComplete") AS "costComplete"
    FROM by_run u
    LEFT JOIN chain c ON c."runId" = u."runId" AND c."routineId" IS NOT NULL
    LEFT JOIN routines ro ON ro.id = c."routineId" AND ro."spaceId" = ANY($1)
    LEFT JOIN bots b ON b.id = ro."botId" AND b."spaceId" = ANY($1)
    GROUP BY ro.id, ro.name, b.name
  ) t) AS routines
