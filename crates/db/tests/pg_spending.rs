#![allow(clippy::too_many_arguments)]

//! BIL-15 acceptance (storage half): the payment
//! counting rules — concurrency under the limit, one
//! row per operation, period borders, release and
//! re-record, unknown amounts and currencies, broken
//! stored limits, and space-deletion releases.
//! Gated like the other `pg_*` suites.

use chrono::{DateTime, NaiveDateTime, Utc};
use sqlx::postgres::{PgConnectOptions, PgPoolOptions};
use sqlx::{Acquire, PgPool, Row};

use rakazo_contracts::billing::{SpendingCurrency, SpendingLimit, SpendingPeriod};
use rakazo_db::billing::spending::{
    PaymentInput, RefusalKind, check_payment, load_spending_limit, record_payment,
    release_payment, release_pending_space_payments, save_spending_limit, spending_status,
};

fn test_url() -> String {
    std::env::var("TEST_DATABASE_URL")
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
        .expect("TEST_DATABASE_URL must be set and non-empty to run this test")
}

async fn with_database<F, Fut>(exercise: F)
where
    F: FnOnce(PgPool) -> Fut + Send + 'static,
    Fut: std::future::Future<Output = ()> + Send + 'static,
{
    let options: PgConnectOptions = test_url().parse().expect("parse TEST_DATABASE_URL");
    let admin = PgPoolOptions::new().connect_with(options.clone()).await.unwrap();
    let dbname: String =
        sqlx::query_scalar("SELECT 'spending_' || replace(gen_random_uuid()::text, '-', '')")
            .fetch_one(&admin)
            .await
            .unwrap();
    sqlx::query(sqlx::AssertSqlSafe(format!("CREATE DATABASE \"{dbname}\"")))
        .execute(&admin)
        .await
        .unwrap();
    let pool = PgPoolOptions::new()
        .max_connections(8)
        .connect_lazy_with(options.database(&dbname).options([("TimeZone", "UTC")]));
    let check = tokio::spawn({
        let pool = pool.clone();
        async move {
            rakazo_db::migrate_all(&pool).await.unwrap();
            exercise(pool).await;
        }
    })
    .await;
    pool.close().await;
    sqlx::query(
        "SELECT pg_terminate_backend(pid) FROM pg_stat_activity \
         WHERE datname = $1 AND pid <> pg_backend_pid()",
    )
    .bind(&dbname)
    .execute(&admin)
    .await
    .unwrap();
    sqlx::query(sqlx::AssertSqlSafe(format!("DROP DATABASE \"{dbname}\"")))
        .execute(&admin)
        .await
        .unwrap();
    check.unwrap();
}

fn nonce() -> String {
    format!(
        "{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| (d.as_nanos() % 1_000_000_000) as u64)
            .unwrap_or(0)
    )
}

async fn seed_user(pool: &PgPool, id: &str, timezone: &str) {
    sqlx::query(
        r#"INSERT INTO "user" (id, name, email, "emailVerified", timezone, "updatedAt")
           VALUES ($1, 'Spending User', $2, true, $3, now())"#,
    )
    .bind(id)
    .bind(format!("{id}@example.test"))
    .bind(timezone)
    .execute(pool)
    .await
    .unwrap();
}

async fn seed_space_member_bot(pool: &PgPool, tag: &str, user: &str) -> (String, String) {
    let space = format!("space_{tag}_{}", nonce());
    let bot = format!("bot_{tag}_{}", nonce());
    sqlx::query(
        r#"INSERT INTO organization (id, name, slug, "createdAt")
           VALUES ('org-spending', 'Org', 'org-spending', now()) ON CONFLICT (id) DO NOTHING"#,
    )
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        r#"INSERT INTO spaces (id, "organizationId", name, "createdAt", "isDefault")
           VALUES ($1, 'org-spending', 'Space', now(), false) ON CONFLICT (id) DO NOTHING"#,
    )
    .bind(&space)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        r#"INSERT INTO member (id, "organizationId", "userId", role, "createdAt")
           VALUES ($1, 'org-spending', $2, 'member', now()) ON CONFLICT (id) DO NOTHING"#,
    )
    .bind(format!("mem-{user}"))
    .bind(user)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        r#"INSERT INTO space_members (id, "spaceId", "organizationId", "userId", role, "createdAt")
           VALUES ($1, $2, 'org-spending', $3, 'member', now())"#,
    )
    .bind(format!("sm-{space}-{user}"))
    .bind(&space)
    .bind(user)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        r#"INSERT INTO bots (id, "spaceId", "userId", name, color, "createdAt", "updatedAt")
           VALUES ($1, $2, $3, 'Botty', 'blue', now(), now())"#,
    )
    .bind(&bot)
    .bind(&space)
    .bind(user)
    .execute(pool)
    .await
    .unwrap();
    (space, bot)
}

fn payment(user: &str, space: &str, bot: &str, key: &str, amount: i64) -> PaymentInput {
    PaymentInput {
        operation_key: key.to_owned(),
        user_id: user.to_owned(),
        space_id: space.to_owned(),
        bot_id: bot.to_owned(),
        thread_id: "thread-1".to_owned(),
        site: "shop.example".to_owned(),
        amount: Some(amount),
        currency: Some("usd".to_owned()),
    }
}

fn limit(amount: i64, period: SpendingPeriod) -> SpendingLimit {
    SpendingLimit {
        amount,
        currency: SpendingCurrency::Usd,
        period,
    }
}

async fn payment_rows(pool: &PgPool, user: &str) -> i64 {
    sqlx::query_scalar(r#"SELECT COUNT(*) FROM payments WHERE "userId" = $1"#)
        .bind(user)
        .fetch_one(pool)
        .await
        .unwrap()
}

async fn seed_payment(
    pool: &PgPool,
    user: &str,
    space: &str,
    bot: &str,
    key: &str,
    amount: i64,
    currency: &str,
    at: NaiveDateTime,
) {
    sqlx::query(
        r#"INSERT INTO payments (id, "operationKey", "userId", "spaceId", "botId", "threadId", site, amount, currency, "createdAt")
           VALUES ($1, $2, $3, $4, $5, 'thread-1', 'shop.example', $6, $7, $8)"#,
    )
    .bind(format!("pay_{key}"))
    .bind(key)
    .bind(user)
    .bind(space)
    .bind(bot)
    .bind(amount as i32)
    .bind(currency)
    .bind(at)
    .execute(pool)
    .await
    .unwrap();
}

fn utc(text: &str) -> DateTime<Utc> {
    text.parse::<DateTime<Utc>>().unwrap()
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn concurrent_payments_never_exceed_the_limit() {
    let _url = test_url();
    with_database(|pool| async move {
        let user = format!("u_conc_{}", nonce());
        seed_user(&pool, &user, "UTC").await;
        let (space, bot) = seed_space_member_bot(&pool, "conc", &user).await;
        save_spending_limit(&pool, &user, Some(limit(100, SpendingPeriod::Day)))
            .await
            .unwrap();

        // Test 1: ten payments of 30 at once against a
        // limit of 100: three recorded, seven refused.
        let mut handles = Vec::new();
        for i in 0..10 {
            let pool = pool.clone();
            let input = payment(&user, &space, &bot, &format!("op-{i}"), 30);
            handles.push(tokio::spawn(async move {
                record_payment(&pool, &input, None).await.unwrap()
            }));
        }
        let mut allowed = 0;
        let mut refused = 0;
        for handle in handles {
            match handle.await.unwrap() {
                None => allowed += 1,
                Some(refusal) => {
                    assert_eq!(refusal.kind, RefusalKind::OverLimit);
                    refused += 1;
                }
            }
        }
        assert_eq!((allowed, refused), (3, 7));
        assert_eq!(payment_rows(&pool, &user).await, 3);
        let status = spending_status(&pool, &user, Utc::now()).await.unwrap();
        assert_eq!(status.spent, 90);

        // Test 3: exactly the limit passes, one more
        // cent does not (checked without writing).
        let user2 = format!("u_exact_{}", nonce());
        seed_user(&pool, &user2, "UTC").await;
        let (space2, bot2) = seed_space_member_bot(&pool, "exact", &user2).await;
        save_spending_limit(&pool, &user2, Some(limit(100, SpendingPeriod::Day)))
            .await
            .unwrap();
        let at = Utc::now();
        let fit = check_payment(&pool, &user2, Some(100), Some("usd"), at)
            .await
            .unwrap();
        assert!(fit.is_none(), "{fit:?}");
        let over = check_payment(&pool, &user2, Some(101), Some("usd"), at)
            .await
            .unwrap();
        assert_eq!(over.unwrap().kind, RefusalKind::OverLimit);

        // Test 2: the same operationKey from eight
        // connections lands as one row.
        let mut handles = Vec::new();
        for _ in 0..8 {
            let pool = pool.clone();
            let input = payment(&user2, &space2, &bot2, "same-op", 40);
            handles.push(tokio::spawn(async move {
                record_payment(&pool, &input, None).await.unwrap()
            }));
        }
        for handle in handles {
            assert!(handle.await.unwrap().is_none());
        }
        let same: i64 = sqlx::query_scalar(
            r#"SELECT COUNT(*) FROM payments WHERE "operationKey" = 'same-op'"#,
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(same, 1);
    })
    .await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn period_borders_and_clock_after_lock() {
    let _url = test_url();
    with_database(|pool| async move {
        // Test 4 (db side): New York's day began at
        // 05:00Z; a payment before it does not count.
        let user = format!("u_period_{}", nonce());
        seed_user(&pool, &user, "America/New_York").await;
        let (space, bot) = seed_space_member_bot(&pool, "period", &user).await;
        save_spending_limit(&pool, &user, Some(limit(1000, SpendingPeriod::Day)))
            .await
            .unwrap();
        seed_payment(&pool, &user, &space, &bot, "before", 7, "usd", utc("2026-11-04T04:30:00Z").naive_utc()).await;
        seed_payment(&pool, &user, &space, &bot, "after", 11, "usd", utc("2026-11-04T05:30:00Z").naive_utc()).await;
        let status = spending_status(&pool, &user, utc("2026-11-05T02:30:00Z"))
            .await
            .unwrap();
        assert_eq!(status.spent, 11, "{status:?}");

        // Test 5: a payment that waits for the lock and
        // reads its clock after midnight counts in the
        // new day.
        let user2 = format!("u_wait_{}", nonce());
        seed_user(&pool, &user2, "UTC").await;
        let (space2, bot2) = seed_space_member_bot(&pool, "wait", &user2).await;
        save_spending_limit(&pool, &user2, Some(limit(100, SpendingPeriod::Day)))
            .await
            .unwrap();
        let mut holder = pool.acquire().await.unwrap();
        let mut tx = holder.begin().await.unwrap();
        sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended('spending:' || $1::text, 0))")
            .bind(&user2)
            .execute(&mut *tx)
            .await
            .unwrap();
        let input = payment(&user2, &space2, &bot2, "waited", 100);
        let waiting = {
            let pool = pool.clone();
            tokio::spawn(async move {
                record_payment(&pool, &input, Some(utc("2026-11-06T00:00:01Z")))
                    .await
                    .unwrap()
            })
        };
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        tx.commit().await.unwrap();
        assert!(waiting.await.unwrap().is_none());
        // The clock read after the lock stamps the row
        // in the new day, where it counts.
        let created: NaiveDateTime = sqlx::query_scalar(
            r#"SELECT "createdAt" FROM payments WHERE "operationKey" = 'waited'"#,
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(created, utc("2026-11-06T00:00:01Z").naive_utc());
        let after = spending_status(&pool, &user2, utc("2026-11-06T00:00:01Z"))
            .await
            .unwrap();
        assert_eq!(after.spent, 100, "{after:?}");

        // Test 6: lowering the limit while a payment
        // waits stays consistent either way round.
        let user3 = format!("u_race_{}", nonce());
        seed_user(&pool, &user3, "UTC").await;
        let (space3, bot3) = seed_space_member_bot(&pool, "race", &user3).await;
        save_spending_limit(&pool, &user3, Some(limit(100, SpendingPeriod::Day)))
            .await
            .unwrap();
        let mut holder = pool.acquire().await.unwrap();
        let mut tx = holder.begin().await.unwrap();
        sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended('spending:' || $1::text, 0))")
            .bind(&user3)
            .execute(&mut *tx)
            .await
            .unwrap();
        let input = payment(&user3, &space3, &bot3, "racing", 80);
        let record_task = {
            let pool = pool.clone();
            tokio::spawn(async move { record_payment(&pool, &input, None).await.unwrap() })
        };
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        let set_task = {
            let pool = pool.clone();
            let user3 = user3.clone();
            tokio::spawn(async move {
                save_spending_limit(&pool, &user3, Some(limit(50, SpendingPeriod::Day)))
                    .await
                    .unwrap()
            })
        };
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        tx.commit().await.unwrap();
        let refused = record_task.await.unwrap();
        set_task.await.unwrap();
        let rows: i64 = sqlx::query_scalar(
            r#"SELECT COUNT(*) FROM payments WHERE "operationKey" = 'racing' AND "releasedAt" IS NULL"#,
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        match refused {
            Some(_) => assert_eq!(rows, 0, "refused yet counted"),
            None => assert_eq!(rows, 1, "allowed yet not counted"),
        }
        let stored = load_spending_limit(&pool, &user3).await.unwrap().unwrap();
        assert_eq!(stored.limit.amount, 50);
    })
    .await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn release_rerecord_unknown_and_broken() {
    let _url = test_url();
    with_database(|pool| async move {
        let user = format!("u_rel_{}", nonce());
        seed_user(&pool, &user, "UTC").await;
        let (space, bot) = seed_space_member_bot(&pool, "rel", &user).await;
        save_spending_limit(&pool, &user, Some(limit(100, SpendingPeriod::Day)))
            .await
            .unwrap();

        // Test 7: release twice, record again with the
        // same key: counted once, with the new values.
        let t1 = utc("2026-11-01T10:00:00Z");
        let t2 = utc("2026-11-01T11:00:00Z");
        assert!(record_payment(&pool, &payment(&user, &space, &bot, "reop", 30), Some(t1))
            .await
            .unwrap()
            .is_none());
        release_payment(&pool, "reop").await.unwrap();
        release_payment(&pool, "reop").await.unwrap();
        let again = payment(&user, &space, &bot, "reop", 45);
        assert!(record_payment(&pool, &again, Some(t2)).await.unwrap().is_none());
        let row = sqlx::query(
            r#"SELECT amount, "releasedAt", "createdAt" FROM payments WHERE "operationKey" = 'reop'"#,
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(row.get::<i32, _>("amount"), 45);
        assert!(row.get::<Option<NaiveDateTime>, _>("releasedAt").is_none());
        assert_eq!(row.get::<NaiveDateTime, _>("createdAt"), t2.naive_utc());
        let status = spending_status(&pool, &user, t2).await.unwrap();
        assert_eq!(status.spent, 45);

        // Test 8: unknown amount. With a limit it is
        // unchecked; without one it is allowed and not
        // stored.
        let mut unknown = payment(&user, &space, &bot, "unknown-1", 30);
        unknown.amount = None;
        unknown.currency = None;
        let refusal = record_payment(&pool, &unknown, Some(t2)).await.unwrap();
        assert_eq!(refusal.unwrap().kind, RefusalKind::Unchecked);
        let user2 = format!("u_free_{}", nonce());
        seed_user(&pool, &user2, "UTC").await;
        let (space2, bot2) = seed_space_member_bot(&pool, "free", &user2).await;
        let mut unknown2 = payment(&user2, &space2, &bot2, "unknown-2", 30);
        unknown2.amount = None;
        unknown2.currency = None;
        assert!(record_payment(&pool, &unknown2, Some(t2)).await.unwrap().is_none());
        assert_eq!(payment_rows(&pool, &user2).await, 0);

        // Test 9: another currency is unchecked, and
        // its payments do not add to `spent`.
        let mut euro = payment(&user, &space, &bot, "euro-1", 10);
        euro.currency = Some("eur".to_owned());
        let refusal = record_payment(&pool, &euro, Some(t2)).await.unwrap();
        assert_eq!(refusal.unwrap().kind, RefusalKind::Unchecked);
        seed_payment(&pool, &user, &space, &bot, "euro-seed", 70, "eur", t2.naive_utc()).await;
        let status = spending_status(&pool, &user, t2).await.unwrap();
        assert_eq!(status.spent, 45, "{status:?}");

        // Test 10: a broken stored row reads strictest.
        let user3 = format!("u_broken_{}", nonce());
        seed_user(&pool, &user3, "UTC").await;
        sqlx::query(
            r#"INSERT INTO spending_limits ("userId", amount, currency, period, "startsAt", "updatedAt")
               VALUES ($1, 0, 'xxx', 'year', $2, $2)"#,
        )
        .bind(&user3)
        .bind(t1.naive_utc())
        .execute(&pool)
        .await
        .unwrap();
        let stored = load_spending_limit(&pool, &user3).await.unwrap().unwrap();
        assert_eq!(stored.limit.amount, 1);
        assert_eq!(stored.limit.currency, SpendingCurrency::Usd);
        assert_eq!(stored.limit.period, SpendingPeriod::None_);
        let refusal = check_payment(&pool, &user3, Some(2), Some("usd"), t2)
            .await
            .unwrap();
        assert_eq!(refusal.unwrap().kind, RefusalKind::OverLimit);

        let user4 = format!("u_huge_{}", nonce());
        seed_user(&pool, &user4, "UTC").await;
        sqlx::query(
            r#"INSERT INTO spending_limits ("userId", amount, currency, period, "startsAt", "updatedAt")
               VALUES ($1, 200000000, 'eur', 'week', $2, $2)"#,
        )
        .bind(&user4)
        .bind(t1.naive_utc())
        .execute(&pool)
        .await
        .unwrap();
        let stored = load_spending_limit(&pool, &user4).await.unwrap().unwrap();
        assert_eq!(stored.limit.amount, 100_000_000);
        assert_eq!(stored.limit.currency, SpendingCurrency::Eur);
        assert_eq!(stored.limit.period, SpendingPeriod::Week);
    })
    .await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn release_pending_space_payments_cases() {
    let _url = test_url();
    with_database(|pool| async move {
        // Test 11: pending purchases release their
        // payments; approved keep counting; another
        // space is untouched.
        let user = format!("u_space_{}", nonce());
        seed_user(&pool, &user, "UTC").await;
        let (space, bot) = seed_space_member_bot(&pool, "space", &user).await;
        let (space2, _bot2) = seed_space_member_bot(&pool, "other", &user).await;
        save_spending_limit(&pool, &user, Some(limit(1000, SpendingPeriod::Day)))
            .await
            .unwrap();
        let at = Utc::now();
        for (key, status, in_space) in [
            ("pend-1", "pending_approval", &space),
            ("pend-2", "needs_action", &space),
            ("appr-1", "approved", &space),
            ("other-1", "pending_approval", &space2),
        ] {
            sqlx::query(
                r#"INSERT INTO purchases (id, "operationKey", "spaceId", "userId", "botId", "threadId",
                   "threadGeneration", provider, "remoteId", "merchantName", "merchantUrl", amount, currency, status, "updatedAt")
                   VALUES ($1, $2, $3, $4, $5, 'thread-1', 1, 'wallet', $2, 'Shop', 'https://shop.example', 10, 'usd', $6, now())"#,
            )
            .bind(format!("pur_{key}"))
            .bind(key)
            .bind(in_space.as_str())
            .bind(&user)
            .bind(&bot)
            .bind(status)
            .execute(&pool)
            .await
            .unwrap();
            seed_payment(&pool, &user, in_space, &bot, key, 10, "usd", at.naive_utc()).await;
        }
        let before = spending_status(&pool, &user, at).await.unwrap();
        assert_eq!(before.spent, 40, "{before:?}");

        let mut tx = pool.begin().await.unwrap();
        release_pending_space_payments(&mut tx, &space).await.unwrap();
        tx.commit().await.unwrap();

        let released = |key: &str| {
            let pool = pool.clone();
            let key = key.to_owned();
            async move {
                sqlx::query_scalar::<_, Option<NaiveDateTime>>(
                    r#"SELECT "releasedAt" FROM payments WHERE "operationKey" = $1"#,
                )
                .bind(key)
                .fetch_one(&pool)
                .await
                .unwrap()
            }
        };
        assert!(released("pend-1").await.is_some());
        assert!(released("pend-2").await.is_some());
        assert!(released("appr-1").await.is_none());
        assert!(released("other-1").await.is_none());
        let after = spending_status(&pool, &user, at).await.unwrap();
        assert_eq!(after.spent, 20, "{after:?}"); // approved + other space
    })
    .await;
}
