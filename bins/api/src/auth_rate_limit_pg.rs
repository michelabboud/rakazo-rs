use std::{
    collections::HashMap,
    sync::Mutex,
    time::{Duration, Instant},
};

use sqlx::{PgPool, Postgres, Transaction};

use super::{
    KEY_NAMESPACE, KEY_NAMESPACE_END, LimitError, PASSWORD_LIMIT, PasswordOutcome, Reservation,
    Rule, SIGN_IN_WINDOW_MS, expired, random_id,
};

const PRUNE_INTERVAL: Duration = Duration::from_secs(60);
const PRUNE_TIMEOUT: Duration = Duration::from_secs(2);
const PRUNE_BATCH: u32 = 512;
const REFUSAL_CACHE_TTL: Duration = Duration::from_secs(10);
const MAX_CACHED_REFUSALS: usize = 4096;

const CHECK_SQL: &str = r#"
WITH tick AS (
    SELECT COALESCE($3::bigint, floor(extract(epoch FROM clock_timestamp()) * 1000)::bigint) AS ms
)
INSERT INTO "rateLimit" AS counter ("key", id, count, "lastRequest")
SELECT $1::text, $2::text, 1, ms FROM tick
ON CONFLICT ("key") DO UPDATE SET
    count = CASE WHEN counter."lastRequest" <= EXCLUDED."lastRequest" - $4
        OR counter."lastRequest" > EXCLUDED."lastRequest" + $4
        THEN 1 ELSE counter.count + 1 END,
    "lastRequest" = CASE WHEN counter."lastRequest" > EXCLUDED."lastRequest" + $4
        THEN EXCLUDED."lastRequest" ELSE GREATEST(counter."lastRequest", EXCLUDED."lastRequest") END
WHERE counter."lastRequest" <= EXCLUDED."lastRequest" - $4
    OR counter."lastRequest" > EXCLUDED."lastRequest" + $4
    OR counter.count < $5
RETURNING id
"#;

// Store pending reservations and failures separately in count. The low bit
// from earlier versions is ignored while reading and cleared on writes.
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
        OR counter."lastRequest" > EXCLUDED."lastRequest" + $4
        THEN EXCLUDED.id ELSE counter.id END,
    count = CASE WHEN counter."lastRequest" <= EXCLUDED."lastRequest" - $4
        OR counter."lastRequest" > EXCLUDED."lastRequest" + $4
        THEN $6 ELSE (counter.count / $7) * $7 + $6 END,
    "lastRequest" = CASE WHEN counter."lastRequest" > EXCLUDED."lastRequest" + $4
        THEN EXCLUDED."lastRequest" ELSE GREATEST(counter."lastRequest", EXCLUDED."lastRequest") END
WHERE counter."lastRequest" <= EXCLUDED."lastRequest" - $4
    OR counter."lastRequest" > EXCLUDED."lastRequest" + $4
    OR counter.count / $6 + (counter.count % $6) / $7 < $5
RETURNING id
"#;

const READ_REFUSAL_SQL: &str = r#"
WITH tick AS (
    SELECT COALESCE($2::bigint, floor(extract(epoch FROM clock_timestamp()) * 1000)::bigint) AS ms
)
SELECT "lastRequest", ms FROM "rateLimit" CROSS JOIN tick
WHERE "key" = $1 AND "lastRequest" > ms - $3 AND "lastRequest" <= ms + $3
  AND count / $5 + (count % $5) / $6 >= $4
"#;

const FINISH_PASSWORD_SQL: &str = r#"
UPDATE "rateLimit"
SET count = (count / $3 - 1) * $3
    + CASE WHEN $5 THEN 0 ELSE ((count % $3) / $4) * $4 + $6 END
WHERE "key" = $1 AND id = $2 AND count >= $3
"#;

const PRUNE_SQL: &str = r#"
WITH tick AS (
    SELECT COALESCE($3::bigint, floor(extract(epoch FROM clock_timestamp()) * 1000)::bigint) AS ms
), expired AS (
    SELECT "key" FROM "rateLimit" CROSS JOIN tick
    WHERE "key" >= $1 AND "key" < $2 AND starts_with("key", $1)
      AND ("lastRequest" <= ms - $4 OR "lastRequest" > ms + $4)
    LIMIT $5
    FOR UPDATE SKIP LOCKED
)
DELETE FROM "rateLimit" AS counter USING expired WHERE counter."key" = expired."key"
"#;

pub(super) struct PgLimits {
    pool: PgPool,
    last_prune: Mutex<Instant>,
    refusals: Mutex<Refusals>,
}

#[derive(Default)]
struct Refusals {
    entries: HashMap<String, Refusal>,
    revision: u64,
}

struct Refusal {
    database_ms: i64,
    last_ms: i64,
    wall_ms: i64,
    at: Instant,
    rule: Rule,
}

impl Refusal {
    fn retry(&self, now: Option<i64>) -> Option<LimitError> {
        let estimate = now.unwrap_or_else(|| {
            let shift = chrono::Utc::now().timestamp_millis().saturating_sub(self.wall_ms);
            self.database_ms.saturating_add(shift)
        });
        if expired(self.last_ms, self.rule, estimate) {
            return None;
        }
        let now = now.unwrap_or_else(|| {
            let elapsed = i64::try_from(self.at.elapsed().as_millis()).unwrap_or(i64::MAX);
            self.database_ms.saturating_add(elapsed)
        });
        (!expired(self.last_ms, self.rule, now)).then(|| super::retry(self.last_ms, self.rule, now))
    }
}

impl PgLimits {
    pub(super) fn new(pool: PgPool) -> Self {
        Self {
            pool,
            last_prune: Mutex::new(Instant::now()),
            refusals: Mutex::new(Refusals::default()),
        }
    }

    pub(super) async fn check(
        &self,
        key: &str,
        rule: Rule,
        now: Option<i64>,
    ) -> Result<(), LimitError> {
        self.increment(key, rule, now, false).await.map(|_| ())
    }

    pub(super) async fn reserve_password(
        &self,
        key: &str,
        now: Option<i64>,
    ) -> Result<String, LimitError> {
        self.increment(key, PASSWORD_LIMIT, now, true).await
    }

    async fn increment(
        &self,
        key: &str,
        rule: Rule,
        now: Option<i64>,
        password: bool,
    ) -> Result<String, LimitError> {
        drop(self.schedule_prune(now));
        loop {
            let revision = {
                let mut cache = self.refusals.lock().map_err(|_| LimitError::Unavailable)?;
                if let Some(refusal) = cache.entries.get(key) {
                    if refusal.at.elapsed() < REFUSAL_CACHE_TTL
                        && let Some(error) = refusal.retry(now)
                    {
                        return Err(error);
                    }
                    cache.entries.remove(key);
                }
                cache.revision
            };
            let sql = if password { RESERVE_PASSWORD_SQL } else { CHECK_SQL };
            let id = random_id()?;
            let query = sqlx::query_scalar(sql)
                .bind(key)
                .bind(id)
                .bind(now)
                .bind(rule.window_ms)
                .bind(rule.max);
            let query = if password { query.bind(PENDING_UNIT).bind(FAILURE_UNIT) } else { query };
            let mut connection = self.pool.acquire().await?;
            if let Some(id) = query.fetch_optional(&mut *connection).await? {
                return Ok(id);
            }

            // The conditional upsert leaves a refused row untouched. Read with a
            // fresh snapshot so a concurrent reset or expiry can open the slot.
            let (pending_unit, failure_unit) = if password { (PENDING_UNIT, FAILURE_UNIT) } else { (1, 1) };
            let at = Instant::now();
            let wall_ms = chrono::Utc::now().timestamp_millis();
            let refusal: Option<(i64, i64)> = sqlx::query_as(READ_REFUSAL_SQL)
                .bind(key)
                .bind(now)
                .bind(rule.window_ms)
                .bind(rule.max)
                .bind(pending_unit)
                .bind(failure_unit)
                .fetch_optional(&mut *connection)
                .await?;
            drop(connection);
            let Some((last_ms, database_ms)) = refusal else { continue };
            let refusal = Refusal { database_ms, last_ms, wall_ms, at, rule };
            let Some(error) = refusal.retry(now) else { continue };
            let mut cache = self.refusals.lock().map_err(|_| LimitError::Unavailable)?;
            if cache.revision == revision {
                if cache.entries.len() == MAX_CACHED_REFUSALS
                    && !cache.entries.contains_key(key)
                    && let Some(old) = cache.entries.keys().next().cloned()
                {
                    cache.entries.remove(&old);
                }
                cache.entries.insert(key.to_owned(), refusal);
            }
            return Err(error);
        }
    }

    pub(super) async fn finish_password(
        &self,
        attempt: Reservation,
        outcome: PasswordOutcome,
    ) -> Result<(), LimitError> {
        let failures = if matches!(outcome, PasswordOutcome::Failure) { FAILURE_UNIT } else { 0 };
        let result = sqlx::query(FINISH_PASSWORD_SQL)
            .bind(&attempt.key)
            .bind(attempt.generation)
            .bind(PENDING_UNIT)
            .bind(FAILURE_UNIT)
            .bind(matches!(outcome, PasswordOutcome::Verified))
            .bind(failures)
            .execute(&self.pool)
            .await?;
        if result.rows_affected() != 0 && !matches!(outcome, PasswordOutcome::Failure) {
            self.forget_refusal(&attempt.key);
        }
        Ok(())
    }

    pub(super) fn forget_refusal(&self, key: &str) {
        let Ok(mut cache) = self.refusals.lock() else {
            tracing::warn!("could not clear authentication limit refusal");
            return;
        };
        cache.entries.remove(key);
        cache.revision = cache.revision.wrapping_add(1);
    }

    #[cfg(test)]
    pub(super) fn age_refusal(&self, key: &str, elapsed: Duration) {
        self.refusals.lock().unwrap().entries.get_mut(key).unwrap().at -= elapsed;
    }

    fn schedule_prune(&self, now: Option<i64>) -> Option<tokio::task::JoinHandle<()>> {
        let Ok(mut last) = self.last_prune.lock() else {
            tracing::warn!("authentication rate limit cleanup unavailable");
            return None;
        };
        if last.elapsed() < PRUNE_INTERVAL {
            return None;
        }
        *last = Instant::now();
        let pool = self.pool.clone();
        Some(tokio::spawn(async move {
            if !matches!(tokio::time::timeout(PRUNE_TIMEOUT, prune(&pool, now)).await, Ok(Ok(()))) {
                tracing::warn!("authentication rate limit cleanup failed");
            }
        }))
    }
}

pub(super) async fn clear_password(
    tx: &mut Transaction<'_, Postgres>,
    key: &str,
) -> Result<(), LimitError> {
    sqlx::query(r#"DELETE FROM "rateLimit" WHERE "key" = $1"#)
        .bind(key)
        .execute(&mut **tx)
        .await?;
    Ok(())
}

async fn prune(pool: &PgPool, now: Option<i64>) -> Result<(), sqlx::Error> {
    loop {
        let done = sqlx::query(PRUNE_SQL)
            .bind(KEY_NAMESPACE)
            .bind(KEY_NAMESPACE_END)
            .bind(now)
            .bind(SIGN_IN_WINDOW_MS)
            .bind(i64::from(PRUNE_BATCH))
            .execute(pool)
            .await?;
        if done.rows_affected() < u64::from(PRUNE_BATCH) {
            return Ok(());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn cached_refusal_uses_the_real_retry_and_rechecks_after_ten_seconds() {
        let pool = sqlx::postgres::PgPoolOptions::new()
            .connect_lazy("postgres://localhost/rate_limit_test")
            .unwrap();
        pool.close().await;
        let limits = PgLimits::new(pool);
        let rule = PASSWORD_LIMIT;
        let now = SIGN_IN_WINDOW_MS;
        let key = "fixture";
        limits.refusals.lock().unwrap().entries.insert(key.to_owned(), Refusal {
            database_ms: now,
            last_ms: now,
            wall_ms: 0,
            at: Instant::now(),
            rule,
        });
        assert_eq!(
            limits.check(key, rule, Some(now)).await,
            Err(LimitError::RetryAfter(SIGN_IN_WINDOW_MS)),
        );

        limits.age_refusal(key, Duration::from_secs(10));
        assert_eq!(limits.check(key, rule, Some(now)).await, Err(LimitError::Unavailable));
    }

    #[tokio::test]
    async fn pruning_waits_for_the_time_interval_during_a_burst() {
        let pool = sqlx::postgres::PgPoolOptions::new()
            .connect_lazy("postgres://localhost/rate_limit_test")
            .unwrap();
        pool.close().await;
        let limits = PgLimits::new(pool);
        let initial = *limits.last_prune.lock().unwrap();
        for _ in 0..1024 {
            assert!(limits.schedule_prune(None).is_none());
        }
        assert_eq!(*limits.last_prune.lock().unwrap(), initial);

        *limits.last_prune.lock().unwrap() = initial - PRUNE_INTERVAL;
        limits.schedule_prune(None).unwrap().await.unwrap();
        let refreshed = *limits.last_prune.lock().unwrap();
        assert!(refreshed >= initial);
        for _ in 0..1024 {
            assert!(limits.schedule_prune(None).is_none());
        }
        assert_eq!(*limits.last_prune.lock().unwrap(), refreshed);
    }

    #[tokio::test]
    #[ignore = "requires TEST_DATABASE_URL"]
    async fn postgres_scheduled_pruning_drains_multiple_batches_and_keeps_live_foreign_and_locked_counters() {
        use crate::auth_rate_limit::tests::{CLOCK_START_MS, with_test_schema};

        with_test_schema(async |first_pool, second_pool| {
            let counter_key = |id| format!("{KEY_NAMESPACE}fixture:{id}");
            let cutoff = CLOCK_START_MS + SIGN_IN_WINDOW_MS;
            let old = r#"INSERT INTO "rateLimit" (id, "key", count, "lastRequest")
                         SELECT id::text, $1 || id::text, 1, $2
                         FROM generate_series(1, $3) AS counter(id)"#;
            sqlx::query(old).bind(counter_key("")).bind(CLOCK_START_MS).bind(i64::from(PRUNE_BATCH) * 2 + 8)
                .execute(&first_pool).await.unwrap();
            let insert = r#"INSERT INTO "rateLimit" (id, "key", count, "lastRequest") VALUES ($1,$2,1,$3)"#;
            sqlx::query(insert).bind("live").bind(counter_key("live")).bind(cutoff)
                .execute(&first_pool).await.unwrap();
            sqlx::query(insert).bind("foreign").bind("mcp:fixture").bind(CLOCK_START_MS)
                .execute(&first_pool).await.unwrap();

            let mut locked = first_pool.begin().await.unwrap();
            sqlx::query(r#"SELECT "key" FROM "rateLimit" WHERE id = '1' FOR UPDATE"#)
                .execute(&mut *locked).await.unwrap();
            let limits = PgLimits::new(second_pool.clone());
            let initial = *limits.last_prune.lock().unwrap();
            *limits.last_prune.lock().unwrap() = initial - PRUNE_INTERVAL;
            limits.schedule_prune(Some(cutoff)).unwrap().await.unwrap();
            let keys: Vec<String> = sqlx::query_scalar(r#"SELECT "key" FROM "rateLimit" ORDER BY id"#)
                .fetch_all(&second_pool).await.unwrap();
            assert_eq!(keys, [counter_key("1"), "mcp:fixture".to_owned(), counter_key("live")]);
            locked.commit().await.unwrap();
        }).await;
    }
}
