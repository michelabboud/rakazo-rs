SELECT r.id, r."nextRunAt"
FROM routines r
WHERE r.active AND r.watch IS NULL AND r."nextRunAt" IS NOT NULL AND r."nextRunAt" <= $1
  AND r.id <> ALL($3::text[])
ORDER BY r."nextRunAt" ASC, r.id ASC
LIMIT $2
