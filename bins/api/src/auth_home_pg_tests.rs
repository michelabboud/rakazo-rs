use super::*;
use crate::{auth_store_pg::PgAuthStore, pg_test_schema::with_schema};

const PASSWORD: &str = "workspace fixture password";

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
        let existing_key = ContentKeyRing::from_process_env().map(|ring| {
            let (_, master, wrapped) = ring.mint_space_key(&key_id, &legacy_home, version);
            (master, wrapped)
        });
        let (master, wrapped) = existing_key.unwrap_or_else(|| ("fixture".into(), "fixture".into()));
        sqlx::query(r#"INSERT INTO "space_keys" ("id", "spaceId", "version", "masterKeyId", "wrappedKey")
            VALUES ($1, $2, $3, $4, $5)"#)
            .bind(&key_id)
            .bind(&legacy_home)
            .bind(version as i32)
            .bind(&master)
            .bind(&wrapped)
            .execute(&pool)
            .await
            .unwrap();

        let (first, second) = tokio::join!(backfill_homes(&pool), backfill_homes(&pool));
        assert_eq!(first.unwrap() + second.unwrap(), 1);
        let attached: (String, String, String) = sqlx::query_as(r#"SELECT b."id", t."id", k."id"
            FROM "spaces" s JOIN "bots" b ON b."spaceId" = s."id"
            JOIN "threads" t ON t."spaceId" = s."id" AND t."botId" = b."id"
            JOIN "space_keys" k ON k."spaceId" = s."id" WHERE s."id" = $1"#)
            .bind(&legacy_home)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert!(attached == ("legacy-bot".into(), "legacy-thread".into(), key_id));
        assert_eq!(membership(&pool, "legacy-account").await, [legacy_home]);
        assert_eq!(membership(&pool, "ts-account").await, ["ts-personal"]);
        assert!(membership(&pool, "revoked-ts-account").await.is_empty());
        assert_eq!(backfill_homes(&pool).await.unwrap(), 0);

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

        assert_eq!(backfill_homes(&pool).await.unwrap(), accounts as usize);
        let count: i64 = sqlx::query_scalar(r#"SELECT count(*) FROM "space_members" m
            JOIN "organization" o ON o."id" = m."organizationId"
            WHERE m."spaceId" = 'space_' || m."userId" AND m."role" = 'owner'"#)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(count, accounts);
        assert_eq!(backfill_homes(&pool).await.unwrap(), 0);
    }).await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_home_backfill_reports_failure_and_can_resume() {
    with_schema(async |pool| {
        legacy_user(&pool, "legacy-account", "legacy@example.test").await;
        sqlx::query(r#"ALTER TABLE "space_members" ADD CONSTRAINT fixture_role CHECK ("role" <> 'owner')"#)
            .execute(&pool)
            .await
            .unwrap();
        assert!(crate::app::prepare_postgres(&pool).await.unwrap_err().to_string()
            .contains("personal space backfill"));
        let count: i64 = sqlx::query_scalar(r#"SELECT count(*) FROM "organization""#)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(count, 0);
        assert!(membership(&pool, "legacy-account").await.is_empty());

        sqlx::query(r#"ALTER TABLE "space_members" DROP CONSTRAINT fixture_role"#)
            .execute(&pool)
            .await
            .unwrap();
        assert_eq!(backfill_homes(&pool).await.unwrap(), 1);
    }).await;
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

        assert_eq!(backfill_homes(&pool).await.unwrap(), 0);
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
            ALTER TABLE "user"
                ALTER "createdAt" TYPE timestamp USING "createdAt" AT TIME ZONE 'UTC',
                ALTER "updatedAt" TYPE timestamp USING "updatedAt" AT TIME ZONE 'UTC',
                ALTER "deactivatedAt" TYPE timestamp USING "deactivatedAt" AT TIME ZONE 'UTC';
            ALTER TABLE "session"
                ALTER "createdAt" TYPE timestamp USING "createdAt" AT TIME ZONE 'UTC',
                ALTER "updatedAt" TYPE timestamp USING "updatedAt" AT TIME ZONE 'UTC',
                ALTER "expiresAt" TYPE timestamp USING "expiresAt" AT TIME ZONE 'UTC';"#)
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
    }).await;
}
