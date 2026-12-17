use rakazo_auth::content_crypto::ContentLocation;
use rakazo_auth::content_rows::ContentKeyRing;
use rakazo_db::home_rows::home_memory_key;

use super::*;
use crate::{auth_store_pg::PgAuthStore, pg_test_schema::with_schema};

const PASSWORD: &str = "workspace fixture password";
const FIXTURE_KEY: &str = "workspace fixture key material";

fn encrypted_env(name: &str) -> Option<OsString> {
    (name == "ENCRYPTION_KEY").then(|| FIXTURE_KEY.into())
}

async fn home_memory(pool: &PgPool, user_id: &str) -> (String, String) {
    sqlx::query_as(r#"SELECT "id", "content" FROM "memory_documents"
        WHERE "spaceId" = $1 AND "userId" = $2 AND "scope" = 'user'
            AND "botId" IS NULL AND "path" = 'MEMORY.md'"#)
        .bind(home_space_id(user_id))
        .bind(user_id)
        .fetch_one(pool)
        .await
        .unwrap()
}

async fn legacy_user(pool: &PgPool, id: &str, email: &str) {
    sqlx::query(r#"INSERT INTO "user" ("id", "name", "email", "updatedAt")
        VALUES ($1, 'Fixture', $2, now())"#)
        .bind(id)
        .bind(email)
        .execute(pool)
        .await
        .unwrap();
}

async fn add_space(
    pool: &PgPool,
    user_id: &str,
    organization: &str,
    slug: &str,
    with_membership: bool,
) {
    sqlx::query(r#"INSERT INTO "organization" ("id", "name", "slug", "createdAt")
        VALUES ($1, 'Fixture', $2, now())"#)
        .bind(organization)
        .bind(slug)
        .execute(pool)
        .await
        .unwrap();
    sqlx::query(r#"INSERT INTO "member" ("id", "organizationId", "userId", "role", "createdAt")
        VALUES ($1, $1, $2, 'owner', now())"#)
        .bind(organization)
        .bind(user_id)
        .execute(pool)
        .await
        .unwrap();
    sqlx::query(r#"INSERT INTO "spaces" ("id", "organizationId", "name", "isDefault", "createdByUserId")
        VALUES ($1, $1, 'Fixture', TRUE, $2)"#)
        .bind(organization)
        .bind(user_id)
        .execute(pool)
        .await
        .unwrap();
    if with_membership {
        sqlx::query(r#"INSERT INTO "space_members"
            ("id", "spaceId", "organizationId", "userId", "role", "createdAt")
            VALUES ($1, $1, $1, $2, 'owner', now())"#)
            .bind(organization)
            .bind(user_id)
            .execute(pool)
            .await
            .unwrap();
    }
}

async fn membership(pool: &PgPool, user_id: &str) -> Vec<String> {
    sqlx::query_scalar(r#"SELECT "spaceId" FROM "space_members" WHERE "userId" = $1 ORDER BY "spaceId""#)
        .bind(user_id)
        .fetch_all(pool)
        .await
        .unwrap()
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_home_backfill_converges_and_preserves_existing_spaces() {
    with_schema(async |pool| {
        legacy_user(&pool, "legacy-account", "legacy@example.test").await;
        legacy_user(&pool, "ts-account", "typescript@example.test").await;
        add_space(&pool, "ts-account", "ts-personal", "user-ts-account", true).await;
        legacy_user(&pool, "revoked-ts-account", "revoked-ts@example.test").await;
        add_space(&pool, "revoked-ts-account", "ts-revoked", "user-revoked-ts-a", false).await;

        let legacy_home = home_space_id("legacy-account");

        let backfill = || backfill_homes_with_env(&pool, encrypted_env);
        let (first, second) = tokio::join!(backfill(), backfill());
        let (first, second) = (first.unwrap(), second.unwrap());
        assert_eq!(first.created + second.created, 1);
        assert_eq!(first.skipped + second.skipped, 0);

        // The real schema's foreign keys require the home space to exist
        // before its bot/thread/key rows, so they are seeded after the
        // backfill that creates the space.
        sqlx::query(r#"INSERT INTO "bots" ("id", "spaceId", "userId", "name", "color", "updatedAt")
            VALUES ('legacy-bot', $1, 'legacy-account', 'Fixture bot', '#2563eb', now())"#)
            .bind(&legacy_home)
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query(r#"INSERT INTO "threads" ("id", "spaceId", "botId", "userId")
            VALUES ('legacy-thread', $1, 'legacy-bot', 'legacy-account')"#)
            .bind(&legacy_home)
            .execute(&pool)
            .await
            .unwrap();
        let version = 1;
        let key_id = format!("key_{legacy_home}_{version}");
        let ring = ContentKeyRing::new(home_master_keys(encrypted_env).unwrap().unwrap());
        let (_, master, wrapped) = ring.mint_space_key(&key_id, &legacy_home, version);
        sqlx::query(r#"INSERT INTO "space_keys" ("id", "spaceId", "version", "masterKeyId", "wrappedKey")
            VALUES ($1, $2, $3, $4, $5) ON CONFLICT DO NOTHING"#)
            .bind(&key_id)
            .bind(&legacy_home)
            .bind(version as i32)
            .bind(&master)
            .bind(&wrapped)
            .execute(&pool)
            .await
            .unwrap();
        let attached: (String, String, String) = sqlx::query_as(r#"SELECT b."id", t."id", k."id"
            FROM "spaces" s JOIN "bots" b ON b."spaceId" = s."id"
            JOIN "threads" t ON t."spaceId" = s."id" AND t."botId" = b."id"
            JOIN "space_keys" k ON k."spaceId" = s."id" WHERE s."id" = $1"#)
            .bind(&legacy_home)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(attached, ("legacy-bot".into(), "legacy-thread".into(), key_id.clone()));
        let (row_id, sealed) = home_memory(&pool, "legacy-account").await;
        let reader = ContentKeyRing::new(home_master_keys(encrypted_env).unwrap().unwrap());
        let key = home_memory_key(&mut pool.acquire().await.unwrap(), &reader, &legacy_home)
            .await.unwrap();
        assert_eq!(rakazo_auth::content_crypto::ciphertext_key_id(&sealed), Some(key_id.as_str()));
        let location = ContentLocation {
            table: "memory_documents".into(),
            column: "content".into(),
            row_id,
            owner: "legacy-account".into(),
        };
        let opened = rakazo_auth::content_crypto::open_text(&key, &location, &sealed).unwrap();
        assert!(opened == HOME_MEMORY);
        assert_eq!(membership(&pool, "legacy-account").await, [legacy_home]);
        assert_eq!(membership(&pool, "ts-account").await, ["ts-personal"]);
        assert!(membership(&pool, "revoked-ts-account").await.is_empty());
        assert_eq!(backfill_homes(&pool).await.unwrap(), BackfillReport::default());

        let count: i64 = sqlx::query_scalar(r#"SELECT count(*) FROM "spaces""#)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(count, 3);
    }).await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_home_backfill_pages_through_accounts_with_colliding_short_slugs() {
    with_schema(async |pool| {
        let accounts = BACKFILL_PAGE_SIZE + 1;
        sqlx::query(r#"INSERT INTO "user" ("id", "name", "email", "updatedAt")
            SELECT 'legacy-page-' || i, 'Fixture', 'page-' || i || '@example.test', now()
            FROM generate_series(1, $1::bigint) AS i"#)
            .bind(accounts)
            .execute(&pool)
            .await
            .unwrap();

        let backfill = || backfill_homes_with_env(&pool, |_| None);
        assert_eq!(backfill().await.unwrap(), BackfillReport { created: accounts as usize, skipped: 0 });
        let (_, content) = home_memory(&pool, "legacy-page-1").await;
        assert!(content == HOME_MEMORY);
        let count: i64 = sqlx::query_scalar(r#"SELECT count(*) FROM "space_members" m
            JOIN "organization" o ON o."id" = m."organizationId"
            WHERE m."spaceId" = 'space_' || m."userId" AND m."role" = 'owner'"#)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(count, accounts);
        assert_eq!(backfill_homes(&pool).await.unwrap(), BackfillReport::default());
    }).await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_home_backfill_skips_one_account_and_can_resume() {
    with_schema(async |pool| {
        legacy_user(&pool, "legacy-account", "legacy@example.test").await;
        legacy_user(&pool, "before-account", "before@example.test").await;
        legacy_user(&pool, "other-account", "other@example.test").await;
        sqlx::query(r#"ALTER TABLE "space_members" ADD CONSTRAINT fixture_member
            CHECK ("userId" <> 'legacy-account')"#)
            .execute(&pool)
            .await
            .unwrap();
        crate::app::prepare_postgres(&pool).await.unwrap();
        let count: i64 = sqlx::query_scalar(r#"SELECT count(*) FROM "organization""#)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(count, 2);
        assert_eq!(membership(&pool, "before-account").await, [home_space_id("before-account")]);
        assert_eq!(membership(&pool, "other-account").await, [home_space_id("other-account")]);
        assert!(membership(&pool, "legacy-account").await.is_empty());

        sqlx::query(r#"ALTER TABLE "space_members" DROP CONSTRAINT fixture_member"#)
            .execute(&pool)
            .await
            .unwrap();
        assert_eq!(backfill_homes(&pool).await.unwrap(), BackfillReport { created: 1, skipped: 0 });
    }).await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_home_backfill_skips_an_unreadable_space_key() {
    with_schema(async |pool| {
        for user in ["first-account", "middle-account", "third-account"] {
            legacy_user(&pool, user, &format!("{user}@example.test")).await;
        }
        sqlx::query(r#"INSERT INTO "space_keys"
            ("id", "spaceId", "version", "masterKeyId", "wrappedKey")
            VALUES ('fixture-key', $1, 1, 'retired-fixture', 'fixture')"#)
            .bind(home_space_id("middle-account"))
            .execute(&pool)
            .await
            .unwrap();

        let report = backfill_homes_with_env(&pool, encrypted_env).await.unwrap();
        assert_eq!(report, BackfillReport { created: 2, skipped: 1 });
        assert_eq!(membership(&pool, "first-account").await, [home_space_id("first-account")]);
        assert!(membership(&pool, "middle-account").await.is_empty());
        assert_eq!(membership(&pool, "third-account").await, [home_space_id("third-account")]);
    }).await;
}

async fn blocked_attempt(pool: &PgPool, blocker: i32, previous: Option<&str>) -> String {
    const PROBE_INTERVAL: Duration = Duration::from_millis(25);
    const PROBE_TIMEOUT: Duration = Duration::from_secs(20);
    tokio::time::timeout(PROBE_TIMEOUT, async {
        loop {
            let waiting: Option<String> = sqlx::query_scalar(
                "SELECT locks.virtualtransaction FROM pg_stat_activity activity
                 JOIN pg_locks locks ON locks.pid = activity.pid
                    AND locks.locktype = 'virtualxid' AND locks.granted
                 WHERE activity.wait_event_type = 'Lock' AND $1 = ANY(pg_blocking_pids(activity.pid))
                    AND locks.virtualtransaction IS DISTINCT FROM $2 LIMIT 1",
            )
            .bind(blocker)
            .bind(previous)
            .fetch_optional(pool)
            .await
            .unwrap();
            if let Some(waiting) = waiting {
                return waiting;
            }
            tokio::time::sleep(PROBE_INTERVAL).await;
        }
    }).await.expect("backfill attempt is waiting for the account lock")
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_home_backfill_retries_a_locked_account() {
    with_schema(async |pool| {
        let user_id = "locked-account";
        legacy_user(&pool, user_id, "locked@example.test").await;
        let mut lock = pool.begin().await.unwrap();
        sqlx::query(r#"SELECT "id" FROM "user" WHERE "id" = $1 FOR UPDATE"#)
            .bind(user_id)
            .fetch_one(&mut *lock)
            .await
            .unwrap();
        let blocker: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
            .fetch_one(&mut *lock)
            .await
            .unwrap();

        let (report, ()) = tokio::join!(backfill_homes_with_env(&pool, |_| None), async {
            let first = blocked_attempt(&pool, blocker, None).await;
            blocked_attempt(&pool, blocker, Some(&first)).await;
            lock.commit().await.unwrap();
        });
        assert_eq!(report.unwrap(), BackfillReport { created: 1, skipped: 0 });
        assert_eq!(membership(&pool, user_id).await, [home_space_id(user_id)]);
    }).await;
}

#[tokio::test]
async fn invalid_home_encryption_config_fails_before_database_access() {
    let pool = sqlx::postgres::PgPoolOptions::new()
        .connect_lazy_with(sqlx::postgres::PgConnectOptions::new());
    pool.close().await;
    let result = backfill_homes_with_env(&pool, |name| {
        if name == "ENCRYPTION_MASTER_KEYS" {
            Some("malformed fixture configuration".into())
        } else {
            encrypted_env(name)
        }
    }).await;
    assert!(matches!(result, Err(sqlx::Error::Configuration(_))));
}

#[tokio::test]
async fn startup_retries_connection_errors_with_a_bounded_budget() {
    let connection_refused = || HomeError::Database(sqlx::Error::Io(
        std::io::Error::from(std::io::ErrorKind::ConnectionRefused),
    ));
    let mut attempts = 0;
    let recovered = retry_startup(false, async || {
        attempts += 1;
        if attempts == 1 { Err(connection_refused()) } else { Ok(()) }
    }).await;
    assert!(recovered.is_ok());
    assert_eq!(attempts, 2);

    attempts = 0;
    let unavailable = retry_startup(true, async || {
        attempts += 1;
        Err::<(), _>(connection_refused())
    }).await;
    assert!(matches!(unavailable, Err(HomeError::Database(sqlx::Error::Io(_)))));
    assert_eq!(attempts, DATABASE_TRIES);
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_removed_home_membership_stays_removed_after_sign_in_and_backfill() {
    with_schema(async |pool| {
        let store = PgAuthStore::new(pool.clone());
        let now = Utc::now().timestamp();
        let email = "home-removal@example.test";
        let (user, _, first) = store.sign_up(email, PASSWORD, None, now).await.unwrap();
        let home = home_space_id(&user.id);
        assert_eq!(
            store.session_space(&user.id, &first.id, None).await.unwrap(),
            Some((home.clone(), false))
        );
        let passkey = rakazo_auth::CredentialRecord {
            id: "fixture-passkey".into(),
            name: None,
            user_id: user.id.clone(),
            credential_id: "fixture-credential".into(),
            public_key: vec![1, 2, 3],
            counter: 0,
            device_type: "singleDevice".into(),
            backed_up: false,
            transports: String::new(),
            aaguid: None,
            created_at_unix: now,
            updated_at_unix: now,
            native: None,
        };
        let (_, registered) = store.register_session_passkey(&passkey, &first.id, true, now)
            .await
            .unwrap()
            .expect("passkey registration opens a session for the existing user");
        assert_eq!(registered.user_id, user.id);
        assert_eq!(membership(&pool, &user.id).await, std::slice::from_ref(&home));

        sqlx::query(r#"DELETE FROM "space_members" WHERE "spaceId" = $1 AND "userId" = $2"#)
            .bind(&home)
            .bind(&user.id)
            .execute(&pool)
            .await
            .unwrap();

        assert_eq!(backfill_homes(&pool).await.unwrap(), BackfillReport::default());
        let (_, _, next) = store.sign_in(email, PASSWORD, now).await.unwrap();
        assert!(store.session_space(&user.id, &first.id, Some(&home)).await.unwrap().is_none());
        assert!(store.session_space(&user.id, &next.id, None).await.unwrap().is_none());
        let (_, _, passkey_session) = store.sign_in_with_passkey(&passkey, 1, now).await.unwrap();
        assert!(store.session_space(&user.id, &passkey_session.id, None).await.unwrap().is_none());
        assert!(store.sign_in_with_passkey(&passkey, 1, now).await.is_err());
        assert!(membership(&pool, &user.id).await.is_empty());
    }).await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_development_seed_is_atomic_and_repeatable() {
    with_schema(async |pool| {
        let user_id = "seed-account";
        let email = "seed@example.test";
        let seed = || seed_development_identity(&pool, user_id, email, "Chief");
        sqlx::query(r#"ALTER TABLE "bots" ADD CONSTRAINT fixture_name CHECK ("name" <> 'Chief')"#)
            .execute(&pool)
            .await
            .unwrap();
        assert!(seed().await.is_err());
        let store = PgAuthStore::new(pool.clone());
        assert!(store.user_by_email(email).await.unwrap().is_none());
        let homes: i64 = sqlx::query_scalar(r#"SELECT count(*) FROM "spaces""#)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(homes, 0);
        sqlx::query(r#"ALTER TABLE "bots" DROP CONSTRAINT fixture_name"#)
            .execute(&pool)
            .await
            .unwrap();

        let (first, second) = tokio::join!(seed(), seed());
        first.unwrap();
        second.unwrap();
        let home = home_space_id(user_id);
        assert_eq!(membership(&pool, user_id).await, std::slice::from_ref(&home));
        let count: i64 = sqlx::query_scalar(r#"SELECT count(*) FROM "bots" b
            JOIN "threads" t ON t."botId" = b."id" AND t."spaceId" = b."spaceId"
            WHERE b."spaceId" = $1 AND b."userId" = $2 AND b."name" = 'Chief'"#)
            .bind(&home)
            .bind(user_id)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(count, 1);
        assert!(seed_development_identity(&pool, user_id, "other@example.test", "Chief").await.is_err());
    }).await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_typescript_session_pins_the_organization_and_skips_paused_siblings() {
    with_schema(async |pool| {
        sqlx::raw_sql(r#"
            DROP TRIGGER IF EXISTS bots_computer_change_signal ON bots;
            ALTER TABLE "user"
                ALTER "createdAt" TYPE timestamp(3) USING "createdAt" AT TIME ZONE 'UTC',
                ALTER "updatedAt" TYPE timestamp(3) USING "updatedAt" AT TIME ZONE 'UTC',
                ALTER "deactivatedAt" TYPE timestamp(3) USING "deactivatedAt" AT TIME ZONE 'UTC';
            ALTER TABLE "session"
                ALTER "createdAt" TYPE timestamp(3) USING "createdAt" AT TIME ZONE 'UTC',
                ALTER "updatedAt" TYPE timestamp(3) USING "updatedAt" AT TIME ZONE 'UTC',
                ALTER "expiresAt" TYPE timestamp(3) USING "expiresAt" AT TIME ZONE 'UTC';
            ALTER TABLE "spaces"
                ALTER "createdAt" TYPE timestamp(3) USING "createdAt" AT TIME ZONE 'UTC',
                ALTER "pausedAt" TYPE timestamp(3) USING "pausedAt" AT TIME ZONE 'UTC',
                ALTER "deletingAt" TYPE timestamp(3) USING "deletingAt" AT TIME ZONE 'UTC';
            ALTER TABLE "space_members"
                ALTER "createdAt" TYPE timestamp(3) USING "createdAt" AT TIME ZONE 'UTC';
            ALTER TABLE "billing_accounts"
                ALTER "paidAt" TYPE timestamp(3) USING "paidAt" AT TIME ZONE 'UTC';
            ALTER TABLE "runs"
                ALTER "completedAt" TYPE timestamp(3) USING "completedAt" AT TIME ZONE 'UTC';
            ALTER TABLE "verification"
                ALTER "expiresAt" TYPE timestamp(3) USING "expiresAt" AT TIME ZONE 'UTC',
                ALTER "createdAt" TYPE timestamp(3) USING "createdAt" AT TIME ZONE 'UTC',
                ALTER "updatedAt" TYPE timestamp(3) USING "updatedAt" AT TIME ZONE 'UTC';
            ALTER TABLE "passkey"
                ALTER "createdAt" TYPE timestamp(3) USING "createdAt" AT TIME ZONE 'UTC';
            ALTER TABLE "bots"
                ALTER "createdAt" TYPE timestamp(3) USING "createdAt" AT TIME ZONE 'UTC',
                ALTER "updatedAt" TYPE timestamp(3) USING "updatedAt" AT TIME ZONE 'UTC',
                ALTER "archivedAt" TYPE timestamp(3) USING "archivedAt" AT TIME ZONE 'UTC';
            ALTER TABLE "thread_reads"
                ALTER "snoozedUntil" TYPE timestamp(3) USING "snoozedUntil" AT TIME ZONE 'UTC';"#)
            .execute(&pool)
            .await
            .unwrap();
        let user_id = "ts-account";
        let email = "typescript@example.test";
        legacy_user(&pool, user_id, email).await;
        add_space(&pool, user_id, "ts-personal", "user-ts-account", true).await;
        let store = PgAuthStore::new(pool.clone());
        let now = Utc::now().timestamp();
        let (token, personal) = store.create_session(user_id, now).await.unwrap();
        let (resolved, session) = store.resolve_session_token(&token, now).await.unwrap().unwrap();
        assert_eq!(resolved.id, user_id);
        assert_eq!(session.id, personal.id);
        assert_eq!(store.session_space(user_id, &personal.id, None).await.unwrap(),
            Some(("ts-personal".into(), false)));

        add_space(&pool, user_id, "team-default", "fixture-team", true).await;
        sqlx::query(r#"INSERT INTO "spaces" ("id", "organizationId", "name", "createdByUserId")
            VALUES ('team-sibling', 'team-default', 'Sibling', $1)"#)
            .bind(user_id)
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query(r#"INSERT INTO "space_members"
            ("id", "spaceId", "organizationId", "userId", "role", "createdAt")
            VALUES ('team-sibling-member', 'team-sibling', 'team-default', $1, 'owner', now())"#)
            .bind(user_id)
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query(r#"UPDATE "spaces" SET "pausedAt" = now() WHERE "id" = 'team-default'"#)
            .execute(&pool)
            .await
            .unwrap();

        let (_, team) = store.create_session(user_id, Utc::now().timestamp()).await.unwrap();
        assert_eq!(store.session_space(user_id, &team.id, None).await.unwrap(),
            Some(("team-sibling".into(), false)));
        assert_eq!(store.session_space(user_id, &personal.id, None).await.unwrap(),
            Some(("ts-personal".into(), false)));
        assert_eq!(store.session_space(user_id, &team.id, Some("team-default")).await.unwrap(),
            Some(("team-default".into(), true)));

        sqlx::query(r#"UPDATE "spaces" SET "deletingAt" = now() WHERE "id" = 'team-sibling'"#)
            .execute(&pool)
            .await
            .unwrap();
        assert_eq!(store.session_space(user_id, &team.id, None).await.unwrap(),
            Some(("team-default".into(), true)));

        exercise_typescript_routes(&pool, user_id, email).await;

        let now = Utc::now().timestamp();
        let reset = store.request_password_reset(email, now).await.unwrap().unwrap();
        store.reset_password(&reset, "replacement password", now).await.unwrap();
        assert!(store.reset_password(&reset, "replacement password", now).await.is_err());
    }).await;
}

async fn exercise_typescript_routes(pool: &PgPool, user_id: &str, email: &str) {
    use crate::{
        app::session_actor_resolver,
        auth_guard::SignedInGuard,
        auth_routes::{AuthStore, auth_router_with_mailer},
        rpc_bots2::PgBots2Store,
        store::InMemoryStore,
        store_pg::PgStore,
    };
    use axum::{Router, body::Body, http::{Request, StatusCode, header}};
    use rakazo_adapters::mailer::EmulatorEmail;
    use serde_json::json;
    use std::sync::Arc;
    use tower::ServiceExt;

    sqlx::query(r#"UPDATE "user" SET "emailVerified" = TRUE WHERE "id" = $1"#)
        .bind(user_id)
        .execute(pool)
        .await
        .unwrap();
    sqlx::query(r#"INSERT INTO "passkey"
        ("id", "userId", "publicKey", "credentialID", "counter", "deviceType", "backedUp", "createdAt")
        VALUES ('fixture-passkey', $1, 'AQID', 'fixture-credential', 0, 'singleDevice', FALSE,
            timestamp '2025-01-02 03:04:05')"#)
        .bind(user_id)
        .execute(pool)
        .await
        .unwrap();
    sqlx::query(r#"INSERT INTO "bots"
        ("id", "spaceId", "userId", "name", "color", "createdAt", "updatedAt", "archivedAt")
        VALUES ('active-bot', 'ts-personal', $1, 'Active', '#2563eb',
                timestamp '2025-01-02 03:04:05', timestamp '2025-01-02 03:04:05', NULL),
               ('archived-bot', 'ts-personal', $1, 'Archived', '#2563eb',
                timestamp '2025-01-02 03:04:05', timestamp '2025-01-02 03:04:05',
                timestamp '2025-01-02 03:04:05')"#)
        .bind(user_id)
        .execute(pool)
        .await
        .unwrap();
    sqlx::raw_sql(r#"
        INSERT INTO "threads" ("id", "spaceId", "botId", "userId")
            VALUES ('active-thread', 'ts-personal', 'active-bot', 'ts-account'),
                   ('bot-thread', 'ts-personal', 'archived-bot', 'ts-account');
        INSERT INTO "thread_reads" ("threadId", "userId", "spaceId", "snoozedUntil")
            VALUES ('bot-thread', 'ts-account', 'ts-personal', timestamp '2025-01-02 03:04:05');"#)
        .execute(pool)
        .await
        .unwrap();

    const MAIL_TIMEOUT: Duration = Duration::from_secs(10);
    let (sent, mut messages) = tokio::sync::mpsc::unbounded_channel();
    let mailer = Arc::new(EmulatorEmail::with_on_send(move |message| {
        let code = message.text.lines().find(|line| {
            line.len() == 6 && line.bytes().all(|byte| byte.is_ascii_digit())
        }).expect("email has a code");
        sent.send(code.to_owned()).expect("test mail receiver is open");
    }));
    let auth = AuthStore::new_in_memory()
        .with_signup_policy(true, vec![])
        .with_pg_backend(Arc::new(PgAuthStore::new(pool.clone())))
        .with_email_enabled(true);
    let guard = SignedInGuard::new(session_actor_resolver(auth.clone(), Arc::new(InMemoryStore::new())));
    let pg = Arc::new(PgStore::new(pool.clone()));
    let archived = Arc::new(PgBots2Store::new(pg.clone()));
    let router = Router::new()
        .nest("/api/auth", auth_router_with_mailer(auth.clone(), mailer))
        .merge(crate::rpc_bts::router_with_guard_pg(pg, guard.clone()))
        .merge(crate::rpc_bots2::router_with_guard_pg(archived, guard, auth));
    let cookie = std::cell::OnceCell::<String>::new();
    let call = |method, path, body: serde_json::Value| {
        let mut request = Request::builder().method(method).uri(path)
            .header(header::CONTENT_TYPE, "application/json")
            .header(crate::auth_guard::SPACE_ID_HEADER, "ts-personal");
        if let Some(cookie) = cookie.get() {
            request = request.header(header::COOKIE, cookie);
        }
        router.clone().oneshot(request.body(Body::from(body.to_string())).unwrap())
    };

    let issued = call("POST", "/api/auth/email-otp/send-verification-otp",
        json!({ "email": email, "type": "sign-in" })).await.unwrap();
    assert_eq!(issued.status(), StatusCode::OK);
    let otp = tokio::time::timeout(MAIL_TIMEOUT, messages.recv())
        .await.expect("sign-in email delivery").expect("sign-in code");
    let signed_in = call("POST", "/api/auth/sign-in/email-otp",
        json!({ "email": email, "otp": otp })).await.unwrap();
    assert_eq!(signed_in.status(), StatusCode::OK);
    cookie.set(signed_in.headers()[header::SET_COOKIE].to_str().unwrap()
        .split(';').next().unwrap().to_owned()).unwrap_or_else(|_| panic!("cookie already set"));

    let passkeys = call("GET", "/api/auth/passkey/list-user-passkeys", json!(null)).await.unwrap();
    assert_eq!(passkeys.status(), StatusCode::OK);
    let body: serde_json::Value = serde_json::from_slice(
        &axum::body::to_bytes(passkeys.into_body(), 4096).await.unwrap()
    ).unwrap();
    assert_eq!(body[0]["id"], "fixture-passkey");
    assert_eq!(body[0]["createdAt"], "2025-01-02T03:04:05+00:00");

    let issued = call("POST", "/api/auth/request-identity-code", json!({})).await.unwrap();
    assert_eq!(issued.status(), StatusCode::OK);
    let code = tokio::time::timeout(MAIL_TIMEOUT, messages.recv())
        .await.expect("identity email delivery").expect("identity code");
    let confirmed = call("POST", "/api/auth/confirm-identity", json!({ "code": code })).await.unwrap();
    assert_eq!(confirmed.status(), StatusCode::OK);
    let repeated = call("POST", "/api/auth/confirm-identity", json!({ "code": code })).await.unwrap();
    assert_eq!(repeated.status(), StatusCode::BAD_REQUEST);

    let bots = call("POST", "/rpc/bots/list", json!({ "json": null })).await.unwrap();
    assert_eq!(bots.status(), StatusCode::OK);
    let body: serde_json::Value = serde_json::from_slice(
        &axum::body::to_bytes(bots.into_body(), 8192).await.unwrap()
    ).unwrap();
    assert_eq!(body["json"][0]["id"], "active-bot");
    let archived = call("POST", "/rpc/bots/listArchived", json!({ "json": null })).await.unwrap();
    assert_eq!(archived.status(), StatusCode::OK);
    let body: serde_json::Value = serde_json::from_slice(
        &axum::body::to_bytes(archived.into_body(), 8192).await.unwrap()
    ).unwrap();
    assert_eq!(body["json"][0]["id"], "archived-bot");
    assert_eq!(body["json"][0]["archivedAt"], "2025-01-02T03:04:05.000Z");
    assert_eq!(body["json"][0]["snoozedUntil"], "2025-01-02T03:04:05.000Z");
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_verification_decode_failure_preserves_the_code() {
    with_schema(async |pool| {
        sqlx::query(r#"INSERT INTO "verification" ("id", "identifier", "value", "expiresAt")
            VALUES ('fixture-code', 'identity-code-fixture', 'fixture', 'infinity')"#)
            .execute(&pool)
            .await
            .unwrap();
        let store = PgAuthStore::new(pool.clone());
        assert!(store.consume_verification("identity-code-fixture").await.is_err());
        let retained: bool = sqlx::query_scalar(
            r#"SELECT EXISTS (SELECT 1 FROM "verification" WHERE "id" = 'fixture-code')"#,
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert!(retained);
    }).await;
}
