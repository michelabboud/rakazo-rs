use std::{
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use sqlx::PgPool;

use super::{
    KEY_NAMESPACE, KEY_NAMESPACE_END, LimitError, PASSWORD_LIMIT, PasswordAttempt, PasswordOutcome,
    Rule, SIGN_IN_WINDOW_MS, random_id,
};

const PRUNE_INTERVAL: Duration = Duration::from_secs(60);
const PRUNE_TIMEOUT: Duration = Duration::from_secs(2);
const PRUNE_EVERY_CHECKS: usize = 256;
const PRUNE_BATCH: i64 = 512;

// A count of max + 1 denotes a denied check. Denials leave the window unchanged.
const CHECK_SQL: &str = r#"
WITH tick AS (
    SELECT COALESCE($3::bigint, floor(extract(epoch FROM clock_timestamp()) * 1000)::bigint) AS ms
)
INSERT INTO "rateLimit" AS counter ("key", id, count, "lastRequest")
SELECT $1::text, $2::text, 1, ms FROM tick
ON CONFLICT ("key") DO UPDATE SET
    count = CASE WHEN counter."lastRequest" <= EXCLUDED."lastRequest" - $4
        THEN 1 ELSE LEAST(counter.count + 1, $5 + 1) END,
    "lastRequest" = CASE WHEN counter."lastRequest" <= EXCLUDED."lastRequest" - $4
        OR counter.count < $5 THEN GREATEST(counter."lastRequest", EXCLUDED."lastRequest")
        ELSE counter."lastRequest" END
RETURNING count <= $5 AS allowed, "lastRequest" + $4 - (SELECT ms FROM tick) AS retry_ms
"#;

// Store pending reservations and failures in separate digits of count. A low bit
// records denial so RETURNING can report it without leaving the atomic upsert.
const FAILURE_UNIT: i32 = 2;
const PENDING_UNIT: i32 = FAILURE_UNIT * (PASSWORD_LIMIT.max + 1);
const RESERVE_PASSWORD_SQL: &str = r#"
WITH tick AS (
    SELECT COALESCE($3::bigint, floor(extract(epoch FROM clock_timestamp()) * 1000)::bigint) AS ms
)
INSERT INTO "rateLimit" AS counter ("key", id, count, "lastRequest")
SELECT $1::text, $2::text, $6::integer, ms FROM tick
ON CONFLICT ("key") DO UPDATE SET
    id = CASE WHEN counter."lastRequest" <= EXCLUDED."lastRequest" - $4
        THEN EXCLUDED.id ELSE counter.id END,
    count = CASE WHEN counter."lastRequest" <= EXCLUDED."lastRequest" - $4
        THEN $6
        WHEN counter.count / $6 + (counter.count % $6) / $7 < $5
        THEN (counter.count / $7) * $7 + $6
        ELSE (counter.count / $7) * $7 + 1 END,
    "lastRequest" = CASE WHEN counter."lastRequest" <= EXCLUDED."lastRequest" - $4
        OR counter.count / $6 + (counter.count % $6) / $7 < $5
        THEN GREATEST(counter."lastRequest", EXCLUDED."lastRequest")
        ELSE counter."lastRequest" END
RETURNING count % $7 = 0 AS allowed, "lastRequest" + $4 - (SELECT ms FROM tick) AS retry_ms, id
"#;

const FINISH_PASSWORD_SQL: &str = r#"
UPDATE "rateLimit"
SET count = (count / $3 - 1) * $3
    + CASE WHEN $5 THEN 0 ELSE ((count % $3) / $4) * $4 + $6 END
WHERE "key" = $1 AND id = $2 AND count >= $3
"#;

const PRUNE_SQL: &str = r#"
WITH expired AS (
    SELECT "key" FROM "rateLimit"
    WHERE "key" >= $1 AND "key" < $2 AND starts_with("key", $1)
      AND "lastRequest" <=
        COALESCE($3::bigint, floor(extract(epoch FROM clock_timestamp()) * 1000)::bigint) - $4
    LIMIT $5
    FOR UPDATE SKIP LOCKED
)
DELETE FROM "rateLimit" AS counter USING expired WHERE counter."key" = expired."key"
"#;

pub(super) struct PgLimits {
    pool: PgPool,
    sweep: Arc<Mutex<Sweep>>,
}

struct Sweep {
    last: Instant,
    checks: usize,
    running: bool,
}

impl PgLimits {
    pub(super) fn new(pool: PgPool) -> Self {
        Self {
            pool,
            sweep: Arc::new(Mutex::new(Sweep {
                last: Instant::now(),
                checks: 0,
                running: false,
            })),
        }
    }

    pub(super) async fn check(
        &self,
        key: &str,
        rule: Rule,
        now: Option<i64>,
    ) -> Result<(), LimitError> {
        let (allowed, retry_ms): (bool, i64) = sqlx::query_as(CHECK_SQL)
            .bind(key)
            .bind(random_id()?)
            .bind(now)
            .bind(rule.window_ms)
            .bind(rule.max)
            .fetch_one(&self.pool)
            .await?;
        self.schedule_prune(now);
        if allowed {
            Ok(())
        } else {
            Err(LimitError::RetryAfter(retry_ms))
        }
    }

    pub(super) async fn reserve_password(
        &self,
        key: &str,
        now: Option<i64>,
    ) -> Result<String, LimitError> {
        let (allowed, retry_ms, generation): (bool, i64, String) = sqlx::query_as(RESERVE_PASSWORD_SQL)
            .bind(key)
            .bind(random_id()?)
            .bind(now)
            .bind(PASSWORD_LIMIT.window_ms)
            .bind(PASSWORD_LIMIT.max)
            .bind(PENDING_UNIT)
            .bind(FAILURE_UNIT)
            .fetch_one(&self.pool)
            .await?;
        self.schedule_prune(now);
        if allowed {
            Ok(generation)
        } else {
            Err(LimitError::RetryAfter(retry_ms))
        }
    }

    pub(super) async fn finish_password(
        &self,
        attempt: PasswordAttempt,
        outcome: PasswordOutcome,
    ) -> Result<(), LimitError> {
        let failures = if matches!(outcome, PasswordOutcome::Failure) {
            FAILURE_UNIT
        } else {
            0
        };
        sqlx::query(FINISH_PASSWORD_SQL)
            .bind(attempt.key)
            .bind(attempt.generation)
            .bind(PENDING_UNIT)
            .bind(FAILURE_UNIT)
            .bind(matches!(outcome, PasswordOutcome::Verified))
            .bind(failures)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    fn schedule_prune(&self, now: Option<i64>) {
        let Ok(mut sweep) = self.sweep.lock() else {
            tracing::warn!("authentication rate limit cleanup unavailable");
            return;
        };
        sweep.checks = sweep.checks.saturating_add(1);
        if sweep.running
            || (sweep.checks < PRUNE_EVERY_CHECKS && sweep.last.elapsed() < PRUNE_INTERVAL)
        {
            return;
        }
        sweep.checks = 0;
        sweep.last = Instant::now();
        sweep.running = true;
        let pool = self.pool.clone();
        let state = self.sweep.clone();
        tokio::spawn(async move {
            match tokio::time::timeout(PRUNE_TIMEOUT, prune(&pool, now)).await {
                Ok(Ok(_)) => {}
                Ok(Err(_)) | Err(_) => tracing::warn!("authentication rate limit cleanup failed"),
            }
            if let Ok(mut sweep) = state.lock() {
                sweep.running = false;
            }
        });
    }
}

pub(super) async fn prune(pool: &PgPool, now: Option<i64>) -> Result<u64, sqlx::Error> {
    sqlx::query(PRUNE_SQL)
        .bind(KEY_NAMESPACE)
        .bind(KEY_NAMESPACE_END)
        .bind(now)
        .bind(SIGN_IN_WINDOW_MS)
        .bind(PRUNE_BATCH)
        .execute(pool)
        .await
        .map(|done| done.rows_affected())
}
