use chrono::{DateTime, TimeDelta, Utc};
use rakazo_auth::api_keys::{
    SlidingWindowRateLimiter, VerifiedApiKey, hash_api_key, verify_api_key_record,
};
use rakazo_auth::content_rows::{ContentKeyRing, MasterKey};
use rakazo_db::messaging_outbound::{
    ClaimOutcome, Lane, MessagingOutboundRepository, NewOutboundRow,
};
use rakazo_db::pg_timestamp::utc_timestamp;
use rakazo_db::public_tasks::{TaskRead, ensure_run_schema, read_public_task};
use rakazo_db::{
    ApiKeyRepository, ContentMigrationMode, PgJobQueue, RoutineRepository, migrate_all,
    migrate_content,
};
use sqlx::{
    AssertSqlSafe, PgPool,
    postgres::{PgConnectOptions, PgPoolOptions},
};

async fn with_database<F, Fut>(exercise: F)
where
    F: FnOnce(PgPool, String) -> Fut + Send + 'static,
    Fut: std::future::Future<Output = ()> + Send + 'static,
{
    let options: PgConnectOptions = std::env::var("TEST_DATABASE_URL")
        .expect("requires TEST_DATABASE_URL")
        .parse()
        .expect("parse TEST_DATABASE_URL");
    let admin = PgPoolOptions::new()
        .connect_with(options.clone())
        .await
        .unwrap();
    let dbname: String =
        sqlx::query_scalar("SELECT 'row_decoding_' || replace(gen_random_uuid()::text, '-', '')")
            .fetch_one(&admin)
            .await
            .unwrap();
    sqlx::query(AssertSqlSafe(format!("CREATE DATABASE \"{dbname}\"")))
        .execute(&admin)
        .await
        .unwrap();
    let pool = PgPoolOptions::new().max_connections(4).connect_lazy_with(
        options.database(&dbname).options([("TimeZone", NON_UTC)]),
    );
    let check = tokio::spawn({
        let pool = pool.clone();
        let dbname = dbname.clone();
        async move {
            let zone: String = sqlx::query_scalar("SHOW TimeZone")
                .fetch_one(&pool)
                .await
                .unwrap();
            // SQL that mixes both column types relies on the driver selecting UTC.
            assert_eq!(zone, "UTC");
            migrate_all(&pool).await.unwrap();
            exercise(pool, dbname).await;
        }
    })
    .await;
    pool.close().await;
    cleanup_public_rows(&admin, &dbname).await;
    sqlx::query(
        "SELECT pg_terminate_backend(pid) FROM pg_stat_activity \
         WHERE datname = $1 AND pid <> pg_backend_pid()",
    )
    .bind(&dbname)
    .execute(&admin)
    .await
    .unwrap();
    sqlx::query(AssertSqlSafe(format!("DROP DATABASE \"{dbname}\"")))
        .execute(&admin)
        .await
        .unwrap();
    check.unwrap();
}

const NON_UTC: &str = "Pacific/Auckland";

async fn read_non_utc(pool: &PgPool) -> PgPool {
    let reading = PgPoolOptions::new()
        .max_connections(2)
        .after_connect(|conn, _| Box::pin(async move {
            sqlx::query(AssertSqlSafe(format!("SET TIME ZONE '{NON_UTC}'"))).execute(conn).await?;
            Ok(())
        }))
        .connect_with((*pool.connect_options()).clone())
        .await
        .unwrap();
    let zone: String = sqlx::query_scalar("SHOW TimeZone")
        .fetch_one(&reading)
        .await
        .unwrap();
    assert_eq!(zone, NON_UTC);
    reading
}

async fn cleanup_public_rows(admin: &PgPool, prefix: &str) {
    let (runs, jobs): (bool, bool) = sqlx::query_as(
        "SELECT to_regclass('public.rakazo_runs') IS NOT NULL, to_regclass('public.rakazo_jobs') IS NOT NULL",
    ).fetch_one(admin).await.unwrap();
    if jobs {
        sqlx::query(
            "DELETE FROM public.rakazo_jobs WHERE starts_with(payload->>'runId', $1)
                OR starts_with(payload->>'outboundId', $2)",
        )
        .bind(format!("run-routine-{prefix}"))
        .bind(prefix)
        .execute(admin)
        .await
        .unwrap();
    }
    if runs {
        sqlx::query("DELETE FROM public.rakazo_runs WHERE starts_with(run_id, $1) OR starts_with(run_id, $2)")
            .bind(prefix).bind(format!("run-routine-{prefix}")).execute(admin).await.unwrap();
    }
}

async fn sql(pool: &PgPool, statement: &'static str) {
    sqlx::raw_sql(statement).execute(pool).await.unwrap();
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_api_key_reads_both_timestamp_types_and_enforces_expiry() {
    for prisma in [false, true] {
        with_database(async move |pool, _| {
            if prisma {
                sql(&pool, r#"ALTER TABLE api_keys
                    ALTER "createdAt" TYPE timestamp(3) USING "createdAt" AT TIME ZONE 'UTC',
                    ALTER "updatedAt" TYPE timestamp(3) USING "updatedAt" AT TIME ZONE 'UTC',
                    ALTER "lastRequest" TYPE timestamp(3) USING "lastRequest" AT TIME ZONE 'UTC',
                    ALTER "expiresAt" TYPE timestamp(3) USING "expiresAt" AT TIME ZONE 'UTC'"#).await;
            }

            sql(&pool, r#"INSERT INTO "user" (id, email, name, "updatedAt") VALUES ('owner', 'owner@example.invalid', 'Owner', now())"#).await;
            let reading = read_non_utc(&pool).await;
            let repo = ApiKeyRepository::new(reading.clone());
            let now = DateTime::from_timestamp_millis(Utc::now().timestamp_millis()).unwrap();
            for (id, expiry, valid) in [
                ("past", now - TimeDelta::minutes(2), false),
                ("future", now + TimeDelta::hours(2), true),
            ] {
                let presented = format!("fixture_{id}");
                let hash = hash_api_key(&presented);
                sqlx::query(r#"INSERT INTO api_keys (id, "referenceId", key, "createdAt", "updatedAt", "expiresAt")
                               VALUES ($1, 'owner', $2, $3, $3, $4)"#)
                    .bind(id).bind(&hash).bind(now).bind(expiry).execute(&pool).await.unwrap();
                let row = repo.find_by_hashes(&[hash]).await.unwrap().expect("matching row");
                assert_eq!(row.created_at_ms, now.timestamp_millis());
                assert_eq!(row.updated_at_ms, now.timestamp_millis());
                assert_eq!(row.expires_at_ms, Some(expiry.timestamp_millis()));
                assert_eq!(row.last_request_ms, None);
                assert_eq!(row.name, None);
                let result = verify_api_key_record(
                    &presented, &[row], &mut SlidingWindowRateLimiter::new(), Utc::now().timestamp_millis(),
                );
                assert_eq!(matches!(result, VerifiedApiKey::Ok { .. }), valid);
            }
            let write_repo = ApiKeyRepository::new(pool.clone());
            let mut fresh = repo.find_by_hashes(&[hash_api_key("fixture_future")]).await.unwrap().unwrap();
            fresh.id = "new".to_owned();
            fresh.key = hash_api_key("fixture_new");
            let inserted = write_repo.create(&fresh).await.unwrap();
            assert_eq!(inserted.expires_at_ms, fresh.expires_at_ms);
            write_repo.touch("new", 1, now.timestamp_millis(), now.timestamp_millis()).await.unwrap();
            let read_back = repo.find_by_hashes(&[fresh.key]).await.unwrap().unwrap();
            assert_eq!(read_back.last_request_ms, Some(now.timestamp_millis()));
            assert_eq!(read_back.request_count, Some(1));

            sql(&pool, r#"ALTER TABLE api_keys ALTER "createdAt" DROP NOT NULL;
                          UPDATE api_keys SET "createdAt" = NULL WHERE id = 'future';"#).await;
            assert!(repo.find_by_hashes(&[hash_api_key("fixture_future")]).await.is_err());
            assert!(repo.list_for_reference("owner").await.is_err());

            sql(&pool, r#"ALTER TABLE api_keys ALTER "expiresAt" TYPE integer USING NULL"#).await;
            assert!(repo.find_by_hashes(&[hash_api_key("fixture_past")]).await.is_err());
            reading.close().await;
        }).await;
    }
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_content_migration_stops_at_an_unreadable_row_and_resumes() {
    for table in ["messages", "events", "tasks"] {
        with_database(async move |pool, _| {
            seed_parents(&pool).await;
            sql(&pool, r#"
                INSERT INTO threads (id, "spaceId", "userId", "botId") VALUES ('thread', 'space', 'owner', 'bot');
                INSERT INTO messages (id, "threadId", seq, role, "searchTokens", blocks)
                VALUES ('a', 'thread', 1, 'user', '{}', '[{"kind":"text","text":"first message"}]'),
                       ('b', 'thread', 2, 'user', '{}', '[{"kind":"text","text":"second message"}]'),
                       ('c', 'thread', 3, 'user', '{}', '[{"kind":"text","text":"third message"}]');
                INSERT INTO events (id, "spaceId", "threadId", "botId", seq, type, payload)
                VALUES ('a', 'space', 'thread', 'bot', 1, 'test', '{"text":"first event"}'),
                       ('b', 'space', 'thread', 'bot', 2, 'test', '{"text":"second event"}'),
                       ('c', 'space', 'thread', 'bot', 3, 'test', '{"text":"third event"}');
                INSERT INTO tasks (id, "spaceId", "threadId", "botId", "userId", status, prompt, "updatedAt")
                VALUES ('a', 'space', 'thread', 'bot', 'owner', 'queued', 'rkz1: first task', now()),
                       ('b', 'space', 'thread', 'bot', 'owner', 'queued', 'second task', now()),
                       ('c', 'space', 'thread', 'bot', 'owner', 'queued', 'third task', now());
            "#).await;
            let ring = ContentKeyRing::new(vec![MasterKey { id: "fixture".into(), key: vec![7; 32] }]);
            let column = match table {
                "messages" => "blocks",
                "events" => "payload",
                "tasks" => "prompt",
                _ => unreachable!(),
            };
            let rows_sql = format!("SELECT to_jsonb({column}) FROM {table} ORDER BY id");
            let rows = || async {
                sqlx::query_scalar::<_, Option<serde_json::Value>>(AssertSqlSafe(rows_sql.as_str()))
                    .fetch_all(&pool).await.unwrap()
            };
            let original = rows().await;
            let damage = format!("ALTER TABLE {table} ALTER {column} DROP NOT NULL; UPDATE {table} SET {column} = NULL WHERE id = 'b'");
            sqlx::raw_sql(AssertSqlSafe(damage)).execute(&pool).await.unwrap();

            let error = migrate_content(&pool, &ring, ContentMigrationMode::Encrypt, 3)
                .await.expect_err("unreadable content stops the table");
            let message = error.to_string();
            assert!(message.contains(table) && message.contains("'b'"));
            assert!(!message.contains("second"));
            let failed = rows().await;
            assert_ne!(failed[0], original[0], "earlier row was migrated");
            assert_eq!(failed[1], None);
            assert_eq!(failed[2], original[2], "later row was left alone");

            let repaired = match table {
                "messages" => r#"UPDATE messages SET blocks = '[{"kind":"text","text":"second message"}]' WHERE id = 'b'"#,
                "events" => r#"UPDATE events SET payload = '{"text":"second event"}' WHERE id = 'b'"#,
                "tasks" => r#"UPDATE tasks SET prompt = 'second task' WHERE id = 'b'"#,
                _ => unreachable!(),
            };
            sql(&pool, repaired).await;
            let report = migrate_content(&pool, &ring, ContentMigrationMode::Encrypt, 3).await.unwrap();
            assert_eq!(report.iter().find(|progress| progress.table == table).unwrap().updated, 2);
            let sealed = rows().await;
            assert_eq!(sealed[0], failed[0], "earlier row was not rewritten");
            assert_ne!(sealed[1], original[1]);
            assert_ne!(sealed[2], original[2]);
            migrate_content(&pool, &ring, ContentMigrationMode::Decrypt, 3).await.unwrap();
            assert_eq!(rows().await, original);
        }).await;
    }
}

async fn seed_conversation(pool: &PgPool) {
    sql(
        pool,
        r#"
        INSERT INTO organization (id, slug, name, "createdAt")
            VALUES ('org', 'org', 'Org', now());
        INSERT INTO "user" (id, email, name, "updatedAt")
            VALUES ('owner', 'owner@example.invalid', 'Owner', now());
        INSERT INTO spaces (id, "organizationId", name) VALUES ('space', 'org', 'Space');
        INSERT INTO member (id, "organizationId", "userId", role, "createdAt")
            VALUES ('member-owner', 'org', 'owner', 'admin', now());
        INSERT INTO space_members (id, "spaceId", "organizationId", "userId", "createdAt")
            VALUES ('member', 'space', 'org', 'owner', now());
        INSERT INTO bots (id, "spaceId", "userId", name, color, "conversationMode", "updatedAt")
            VALUES ('bot', 'space', 'owner', 'Bot', 'blue', 'shared', now());
        INSERT INTO threads (id, "spaceId", "userId", "botId")
            VALUES ('thread', 'space', 'owner', 'bot');
        INSERT INTO tasks (id, "spaceId", "threadId", "botId", "userId", status, prompt, "updatedAt")
            VALUES ('task', 'space', 'thread', 'bot', 'owner', 'queued', 'fixture task', now());
    "#,
    )
    .await;
}

/// Parent rows the FK-bearing seed inserts reference: the organization,
/// the owner user, the space, and the bot. Tests that insert their own
/// threads/tasks/messages seed only these and keep their own rows.
async fn seed_parents(pool: &PgPool) {
    sql(
        pool,
        r#"
        INSERT INTO organization (id, slug, name, "createdAt")
            VALUES ('org', 'org', 'Org', now());
        INSERT INTO "user" (id, email, name, "updatedAt")
            VALUES ('owner', 'owner@example.invalid', 'Owner', now());
        INSERT INTO spaces (id, "organizationId", name) VALUES ('space', 'org', 'Space');
        INSERT INTO bots (id, "spaceId", "userId", name, color, "conversationMode", "updatedAt")
            VALUES ('bot', 'space', 'owner', 'Bot', 'blue', 'shared', now());
    "#,
    )
    .await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_routines_read_both_timestamp_types_and_skip_an_unreadable_due_row() {
    for prisma in [false, true] {
        with_database(async move |pool, prefix| {
            PgJobQueue::new(pool.clone()).migrate().await.unwrap();
            ensure_run_schema(&pool).await.unwrap();
            if prisma {
                sql(&pool, r#"
                    ALTER TABLE routines
                        ALTER "createdAt" TYPE timestamp(3) USING "createdAt" AT TIME ZONE 'UTC',
                        ALTER "updatedAt" TYPE timestamp(3) USING "updatedAt" AT TIME ZONE 'UTC',
                        ALTER "nextRunAt" TYPE timestamp(3) USING "nextRunAt" AT TIME ZONE 'UTC',
                        ALTER "lastRunAt" TYPE timestamp(3) USING "lastRunAt" AT TIME ZONE 'UTC',
                        ALTER "endsAt" TYPE timestamp(3) USING "endsAt" AT TIME ZONE 'UTC',
                        ALTER "failurePausedAt" TYPE timestamp(3) USING "failurePausedAt" AT TIME ZONE 'UTC';
                    ALTER TABLE runs
                        ALTER "createdAt" TYPE timestamp(3) USING "createdAt" AT TIME ZONE 'UTC',
                        ALTER "updatedAt" TYPE timestamp(3) USING "updatedAt" AT TIME ZONE 'UTC',
                        ALTER "startedAt" TYPE timestamp(3) USING "startedAt" AT TIME ZONE 'UTC',
                        ALTER "completedAt" TYPE timestamp(3) USING "completedAt" AT TIME ZONE 'UTC',
                        ALTER "lateSince" TYPE timestamp(3) USING "lateSince" AT TIME ZONE 'UTC';
                    ALTER TABLE tasks
                        ALTER "createdAt" TYPE timestamp(3) USING "createdAt" AT TIME ZONE 'UTC',
                        ALTER "updatedAt" TYPE timestamp(3) USING "updatedAt" AT TIME ZONE 'UTC';
                "#).await;
            }
            seed_conversation(&pool).await;
            let now = DateTime::UNIX_EPOCH + TimeDelta::hours(1);
            let bad = format!("{prefix}-bad");
            let due = format!("{prefix}-due");
            let later = format!("{prefix}-later");
            for (id, at) in [
                (&bad, now - TimeDelta::minutes(2)),
                (&due, now - TimeDelta::minutes(1) + TimeDelta::microseconds(321)),
                (&later, now + TimeDelta::minutes(1)),
            ] {
                sqlx::query(r#"INSERT INTO routines
                    (id, "spaceId", "botId", "userId", name, prompt, crons, active, "nextRunAt", "createdAt", "updatedAt")
                    VALUES ($1, 'space', 'bot', 'owner', 'Routine', 'Run routine', ARRAY['@once'], true, $2, $3, $3)"#)
                    .bind(id).bind(at).bind(now).execute(&pool).await.unwrap();
            }
            let reading = read_non_utc(&pool).await;
            let reader = RoutineRepository::new(reading.clone());
            let routines = reader.list_visible("space", "owner", Some("bot")).await.unwrap();
            assert_eq!(routines.len(), 3);
            assert!(routines.iter().all(|routine| routine.created_at_ms == now.timestamp_millis()));
            assert!(routines.iter().all(|routine| routine.last_run_at_ms.is_none() && routine.ends_at_ms.is_none()));
            sql(&pool, r#"ALTER TABLE routines ALTER "name" DROP NOT NULL"#).await;
            sqlx::query("UPDATE routines SET name = NULL WHERE id = $1").bind(&bad).execute(&pool).await.unwrap();
            assert!(reader.get_visible("space", &bad, "owner").await.is_err());
            let readable = reader.list_visible("space", "owner", None).await.unwrap();
            assert!(readable.len() == 2 && readable.iter().all(|routine| routine.id != bad));

            let repo = RoutineRepository::new(pool.clone());
            let outcome = repo.claim_due(now.timestamp_millis(), 1).await.unwrap();
            assert_eq!(outcome.fires.len(), 1);
            assert_eq!(outcome.fires[0].routine_id, due);
            for id in [&bad, &later] {
                let (active, untouched): (bool, bool) =
                    sqlx::query_as(r#"SELECT active, "lastRunAt" IS NULL FROM routines WHERE id = $1"#)
                        .bind(id).fetch_one(&pool).await.unwrap();
                assert!(active && untouched);
            }
            let advanced = reader.get_visible("space", &due, "owner").await.unwrap().unwrap();
            assert_eq!(advanced.last_run_at_ms, Some(now.timestamp_millis()));
            assert_eq!(advanced.next_run_at_ms, None);
            let runs = reader.list_routine_runs("space", &due, 2).await.unwrap();
            assert_eq!(runs.len(), 1);
            assert_eq!(runs[0].created_at, now);
            assert_eq!(runs[0].started_at_ms, None);
            assert_eq!(runs[0].late_since_ms, None);

            let older = now - TimeDelta::minutes(1);
            for (id, at) in [
                ("older-a", older + TimeDelta::microseconds(100)),
                ("older-b", older + TimeDelta::microseconds(400)),
            ] {
                sqlx::query(r#"INSERT INTO runs
                    (id, "spaceId", "botId", "threadId", "taskId", "userId", status, trigger, "routineId", "createdAt", "updatedAt")
                    VALUES ($1, 'space', 'bot', 'thread', 'task', 'owner', 'completed', 'routine', $2, $3, $3)"#)
                    .bind(id).bind(&due).bind(at).execute(&pool).await.unwrap();
            }
            let page = repo.list_routine_runs("space", &due, 2).await.unwrap();
            assert_eq!(page[1].id, "older-b");
            let next = repo.list_routine_runs_before(
                "space", &due, Some((page[1].created_at, &page[1].id)), 2,
            ).await.unwrap();
            assert_eq!(next.len(), 1);
            assert_eq!(next[0].id, "older-a");

            sql(&pool, r#"ALTER TABLE runs ALTER "createdAt" DROP NOT NULL; UPDATE runs SET "createdAt" = NULL"#).await;
            assert!(reader.list_routine_runs("space", &due, 2).await.is_err());
            reading.close().await;
        }).await;
    }
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_outbound_reads_both_types_and_settles_a_readable_row_after_a_skip() {
    for prisma in [false, true] {
        with_database(async move |pool, prefix| {
            PgJobQueue::new(pool.clone()).migrate().await.unwrap();
            if prisma {
                sql(&pool, r#"
                    ALTER TABLE messaging_outbound
                        ALTER "createdAt" TYPE timestamp(3) USING "createdAt" AT TIME ZONE 'UTC',
                        ALTER "updatedAt" TYPE timestamp(3) USING "updatedAt" AT TIME ZONE 'UTC',
                        ALTER "claimedAt" TYPE timestamp(3) USING "claimedAt" AT TIME ZONE 'UTC',
                        ALTER "deliveredAt" TYPE timestamp(3) USING "deliveredAt" AT TIME ZONE 'UTC';
                    ALTER TABLE messaging_identities
                        ALTER "lastInboundAt" TYPE timestamp(3) USING "lastInboundAt" AT TIME ZONE 'UTC';
                    ALTER TABLE messaging_delivery_receipts
                        ALTER "occurredAt" TYPE timestamp(3) USING "occurredAt" AT TIME ZONE 'UTC';
                "#).await;
            }
            let prior = DateTime::from_timestamp_millis((Utc::now() + TimeDelta::hours(1)).timestamp_millis()).unwrap();
            seed_parents(&pool).await;
            sqlx::query(r#"INSERT INTO messaging_identities
                (id, provider, address, "userId", "spaceId", "botId", "lastInboundAt", "updatedAt")
                VALUES ('linked', 'fixture', 'recipient', 'owner', 'space', 'bot', $1, $1)"#)
                .bind(prior).execute(&pool).await.unwrap();
            let repo = MessagingOutboundRepository::new(pool.clone());
            let raw = read_non_utc(&pool).await;
            let reader = MessagingOutboundRepository::new(raw.clone());
            for identity in [
                reader.load_identity("linked").await.unwrap().unwrap(),
                reader.load_identity_by_bot_user("bot", "owner").await.unwrap().unwrap(),
            ] {
                assert_eq!(identity.last_inbound_at, Some(prior));
            }
            sql(&pool, r#"ALTER TABLE messaging_identities ALTER "lastInboundAt" TYPE integer USING NULL"#).await;
            assert!(reader.load_identity("linked").await.is_err());
            assert!(reader.load_identity_by_bot_user("bot", "owner").await.is_err());

            let lane = Lane::Dm("linked".into());
            let broken = format!("{prefix}-broken");
            let healthy = format!("{prefix}-healthy");
            sqlx::query(r#"INSERT INTO messaging_outbound
                (id, "idempotencyKey", kind, "identityId", body, "createdAt", "updatedAt")
                VALUES ($1, $1, 'dm', 'linked', 'older', $2, $2)"#)
                .bind(&broken).bind(prior).execute(&pool).await.unwrap();
            sql(&pool, r#"ALTER TABLE messaging_outbound ALTER body DROP NOT NULL; UPDATE messaging_outbound SET body = NULL;"#).await;
            assert!(reader.load_row(&broken).await.is_err());

            let mut tx = pool.begin().await.unwrap();
            let created = repo.record_in(&mut tx, &lane, &[NewOutboundRow {
                id: healthy.clone(),
                idempotency_key: healthy.clone(),
                kind: "dm".to_owned(),
                identity_id: Some("linked".to_owned()),
                thread_id: None,
                body: "healthy".to_owned(),
                source_message_id: None,
            }], false).await.unwrap();
            assert_eq!(created.as_slice(), std::slice::from_ref(&healthy));
            tx.commit().await.unwrap();
            let before = reader.load_row(&healthy).await.unwrap().unwrap();
            assert_eq!(before.created_at, prior + TimeDelta::milliseconds(1));

            let ClaimOutcome::Claimed { row, claimed_at } = repo.claim_head(&lane, Some(&healthy)).await.unwrap() else {
                panic!("healthy row should be claimed after unreadable row");
            };
            assert_eq!(row.id, healthy);
            assert_eq!(reader.load_row(&healthy).await.unwrap().unwrap().updated_at, claimed_at);
            assert!(matches!(repo.claim_head(&lane, None).await.unwrap(), ClaimOutcome::Blocked { .. }));
            let unchanged: (String, bool, bool) = sqlx::query_as(
                r#"SELECT status, "claimedAt" IS NULL, body IS NULL FROM messaging_outbound WHERE id = $1"#,
            ).bind(&broken).fetch_one(&pool).await.unwrap();
            assert_eq!(unchanged, ("pending".into(), true, true));

            sql(&pool, r#"
                ALTER TABLE messaging_delivery_receipts ALTER "occurredAt" DROP NOT NULL;
                INSERT INTO messaging_delivery_receipts (id, provider, handle, status, "occurredAt", "updatedAt")
                    VALUES ('receipt', 'fixture', 'handle', 'delivered', NULL, now());
            "#).await;
            assert!(repo.finish_sent(&row, claimed_at, Some("fixture"), "handle", None).await.is_err());
            sqlx::query(r#"UPDATE messaging_delivery_receipts SET "occurredAt" = $1 WHERE id = 'receipt'"#)
                .bind(prior).execute(&pool).await.unwrap();
            assert!(repo.finish_sent(&row, claimed_at, Some("fixture"), "handle", None).await.unwrap());
            let settled = sqlx::query(r#"SELECT "deliveredAt" FROM messaging_outbound WHERE id = $1"#)
                .bind(&healthy).fetch_one(&raw).await.unwrap();
            assert_eq!(utc_timestamp(&settled, "deliveredAt").unwrap(), prior);
            raw.close().await;
        }).await;
    }
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_public_task_grant_uses_api_key_expiry_and_rejects_an_unreadable_snapshot() {
    for prisma in [false, true] {
        with_database(async move |pool, prefix| {
            seed_conversation(&pool).await;
            ensure_run_schema(&pool).await.unwrap();
            if prisma {
                sql(&pool, r#"ALTER TABLE api_keys
                    ALTER "expiresAt" TYPE timestamp(3) USING "expiresAt" AT TIME ZONE 'UTC'"#).await;
            }
            let now = Utc::now();
            for (id, expiry) in [("past", now - TimeDelta::minutes(2)), ("future", now + TimeDelta::hours(2))] {
                sqlx::query(r#"INSERT INTO api_keys (id, "referenceId", key, "createdAt", "updatedAt", "expiresAt")
                    VALUES ($1, 'owner', $1, $2, $2, $3)"#)
                    .bind(id).bind(now).bind(expiry).execute(&pool).await.unwrap();
            }
            sqlx::query(r#"INSERT INTO public.rakazo_runs
                (run_id, bot_id, thread_id, prompt, status, space_id, user_id, created_at, updated_at)
                VALUES ($1, 'bot', 'thread', 'fixture', 'completed', 'space', 'owner', $2, $2)"#)
                .bind(&prefix).bind(now).execute(&pool).await.unwrap();
            assert!(matches!(read_public_task(&pool, &prefix, "owner", Some("past")).await.unwrap(), TaskRead::Revoked));
            let TaskRead::Found(snapshot) = read_public_task(&pool, &prefix, "owner", Some("future")).await.unwrap() else {
                panic!("unexpired key can read the task");
            };
            assert_eq!(snapshot.created_at.timestamp_millis(), now.timestamp_millis());
            sqlx::query("UPDATE public.rakazo_runs SET updated_at = 'infinity' WHERE run_id = $1")
                .bind(&prefix).execute(&pool).await.unwrap();
            assert!(read_public_task(&pool, &prefix, "owner", Some("future")).await.is_err());
        }).await;
    }
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_content_reencryption_uses_the_current_key_after_opening_an_old_row() {
    with_database(async |pool, _| {
        seed_parents(&pool).await;
        sql(
            &pool,
            r#"
            INSERT INTO threads (id, "spaceId", "userId", "botId") VALUES ('thread', 'space', 'owner', 'bot');
            INSERT INTO messages (id, "threadId", seq, role, "searchTokens", blocks)
                VALUES ('message', 'thread', 1, 'user', '{}', '[{"kind":"text","text":"first message"}]');
        "#,
        )
        .await;
        let masters = vec![MasterKey {
            id: "fixture".into(),
            key: vec![7; 32],
        }];
        let first_ring = ContentKeyRing::new(masters.clone());
        migrate_content(&pool, &first_ring, ContentMigrationMode::Encrypt, 2)
            .await
            .unwrap();
        let new_id = "fixture-next-key";
        let (_, master, wrapped) = first_ring.mint_space_key(new_id, "space", 2);
        sqlx::query(
            r#"INSERT INTO space_keys ("id", "spaceId", "version", "masterKeyId", "wrappedKey")
                       VALUES ($1, 'space', 2, $2, $3)"#,
        )
        .bind(new_id)
        .bind(master)
        .bind(wrapped)
        .execute(&pool)
        .await
        .unwrap();

        let fresh_ring = ContentKeyRing::new(masters);
        let progress = migrate_content(&pool, &fresh_ring, ContentMigrationMode::Reencrypt, 2)
            .await
            .unwrap();
        assert_eq!(progress[0].updated, 1);
        let blocks: serde_json::Value =
            sqlx::query_scalar("SELECT blocks FROM messages WHERE id = 'message'")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(rakazo_auth::content_crypto::json_key_ids(&blocks), [new_id]);
        let progress = migrate_content(&pool, &fresh_ring, ContentMigrationMode::Reencrypt, 2)
            .await
            .unwrap();
        assert_eq!(progress[0].updated, 0);
    })
    .await;
}
