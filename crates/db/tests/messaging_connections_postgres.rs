//! MSG-1 cases 8–10 (plan `MSG-1-platform-registry.md`), with
//! cases 9 and 10 written to Ari's pass conditions: rotation with
//! `updatedAt` held equal across two warm registries, corrupt and
//! remote-reference rows, and the installation lifecycle under
//! independent R13/R15 mutations. Gated like the other `pg_*`
//! suites: each test migrates a fresh throwaway database.

use std::collections::BTreeMap;
use std::sync::Arc;

use sqlx::PgPool;
use sqlx::postgres::{PgConnectOptions, PgPoolOptions};

use rakazo_adapters::messaging_registry::{MessagingRegistry, RegistryError, ResolvedPlatform};
use rakazo_adapters::messaging_rest::MessagingMountOptions;
use rakazo_auth::secret_seal::seal_secret;
use rakazo_core::messaging_connections::MessagingConnections;
use rakazo_db::messaging_connections::PgMessagingConnections;

const KEY: &str = "msg1-test-encryption-key-0123456789";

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
    let admin = PgPoolOptions::new()
        .connect_with(options.clone())
        .await
        .unwrap();
    let dbname: String =
        sqlx::query_scalar("SELECT 'msg1_' || replace(gen_random_uuid()::text, '-', '')")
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

fn linq_row(enabled: bool, phone: &str) -> String {
    format!(
        r#"{{"provider":"linq","enabled":{enabled},"apiKey":"row-key","signingSecret":"row-signing","phoneNumber":"{phone}"}}"#
    )
}

async fn put_linq_config(pool: &PgPool, plaintext: &str) {
    let sealed = seal_secret(KEY, "integration-provider:messaging-linq", plaintext);
    sqlx::query(
        r#"INSERT INTO integration_provider_configs (id, ciphertext, "updatedAt")
           VALUES ('messaging-linq', $1, now())
           ON CONFLICT (id) DO UPDATE SET ciphertext = EXCLUDED.ciphertext,
             "updatedAt" = EXCLUDED."updatedAt""#,
    )
    .bind(sealed)
    .execute(pool)
    .await
    .unwrap();
}

fn linq_env() -> BTreeMap<String, String> {
    [
        ("LINQ_API_KEY", "env-key"),
        ("LINQ_SIGNING_SECRET", "env-signing"),
        ("LINQ_PHONE_NUMBER", "+15552223333"),
    ]
    .iter()
    .map(|(k, v)| (k.to_string(), v.to_string()))
    .collect()
}

fn registry_for(pool: &PgPool, source: &BTreeMap<String, String>) -> MessagingRegistry {
    let store: Arc<dyn MessagingConnections> =
        Arc::new(PgMessagingConnections::new(pool.clone(), KEY.to_string()));
    MessagingRegistry::new(source, MessagingMountOptions::default(), store).unwrap()
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn db_row_replaces_pauses_and_restores_env_mount() {
    with_database(|pool| async move {
        let reg = registry_for(&pool, &linq_env());
        assert_eq!(
            reg.addresses().await.get("linq").map(String::as_str),
            Some("+15552223333"),
            "env line before any row exists"
        );

        put_linq_config(&pool, &linq_row(true, "+15551000001")).await;
        assert_eq!(
            reg.addresses().await.get("linq").map(String::as_str),
            Some("+15551000001"),
            "enabled row line replaces env line, same registry"
        );

        put_linq_config(&pool, &linq_row(false, "+15551000001")).await;
        assert!(
            matches!(
                reg.platform("linq").await.unwrap(),
                ResolvedPlatform::Paused(_)
            ),
            "disabled row reports paused by name"
        );
        assert!(
            !reg.platforms().await.iter().any(|p| p.provider == "linq"),
            "paused provider must not be listed"
        );
        assert!(
            !reg.addresses().await.contains_key("linq"),
            "paused provider must have no address"
        );

        sqlx::query("DELETE FROM integration_provider_configs WHERE id = 'messaging-linq'")
            .execute(&pool)
            .await
            .unwrap();
        assert_eq!(
            reg.addresses().await.get("linq").map(String::as_str),
            Some("+15552223333"),
            "env line again after row deletion, still same registry"
        );
    })
    .await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn rotation_is_seen_with_updated_at_held_equal_and_bad_rows() {
    with_database(|pool| async move {
        put_linq_config(&pool, &linq_row(true, "+15551000001")).await;
        let warm_a = registry_for(&pool, &BTreeMap::new());
        let warm_b = registry_for(&pool, &BTreeMap::new());
        for reg in [&warm_a, &warm_b] {
            assert_eq!(
                reg.addresses().await.get("linq").map(String::as_str),
                Some("+15551000001")
            );
        }

        // Rotate the sealed text, pinning updatedAt to the old value:
        // freshness must come from the ciphertext, never the clock.
        let sealed = seal_secret(
            KEY,
            "integration-provider:messaging-linq",
            &linq_row(true, "+15551000009"),
        );
        sqlx::query(
            r#"UPDATE integration_provider_configs
               SET ciphertext = $1
               WHERE id = 'messaging-linq'"#,
        )
        .bind(sealed)
        .execute(&pool)
        .await
        .unwrap();
        for reg in [&warm_a, &warm_b] {
            assert_eq!(
                reg.addresses().await.get("linq").map(String::as_str),
                Some("+15551000009"),
                "first post-rotation lookup must see the new line"
            );
        }

        // Corrupt ciphertext: targeted load errors (sanitized),
        // bulk listing omits the provider.
        sqlx::query(
            "UPDATE integration_provider_configs SET ciphertext = 'not-sealed' \
             WHERE id = 'messaging-linq'",
        )
        .execute(&pool)
        .await
        .unwrap();
        match warm_a.platform("linq").await {
            Err(RegistryError::Unavailable) => {}
            other => panic!("corrupt row targeted load: ok={}", other.is_ok()),
        }
        assert!(
            !warm_a
                .platforms()
                .await
                .iter()
                .any(|p| p.provider == "linq"),
            "corrupt row listed in bulk"
        );

        // Remote reference: same split (cannot be opened here).
        sqlx::query(
            "UPDATE integration_provider_configs SET ciphertext = 'infisical:prod/xyz' \
             WHERE id = 'messaging-linq'",
        )
        .execute(&pool)
        .await
        .unwrap();
        match warm_a.platform("linq").await {
            Err(RegistryError::Unavailable) => {}
            other => panic!("remote row targeted load: ok={}", other.is_ok()),
        }

        // Validly sealed malformed JSON: absent path in both modes;
        // with no env mount the provider is simply unknown.
        put_linq_config(&pool, "{not json").await;
        assert!(matches!(
            warm_a.platform("linq").await.unwrap(),
            ResolvedPlatform::Unknown
        ));
        put_linq_config(
            &pool,
            r#"{"provider":"linq-whatsapp","apiKey":"k","signingSecret":"s","phoneNumber":"+15550000000"}"#,
        )
        .await;
        assert!(matches!(
            warm_a.platform("linq").await.unwrap(),
            ResolvedPlatform::Unknown
        ));

        // With an env mount configured, malformed falls back to it.
        let with_env = registry_for(&pool, &linq_env());
        match with_env.platform("linq").await.unwrap() {
            ResolvedPlatform::Mounted(mount) => {
                assert_eq!(mount.address.as_deref(), Some("+15552223333"));
            }
            _ => panic!("malformed row did not fall back to env"),
        }
    })
    .await;
}

async fn seed_installation_world(pool: &PgPool) {
    sqlx::raw_sql(
        "INSERT INTO organization (id, slug, name, \"createdAt\") \
             VALUES ('org', 'org', 'Org', now()); \
         INSERT INTO \"user\" (id, email, name, \"updatedAt\") \
             VALUES ('user-1', 'u1@example.test', 'User One', now()), \
                    ('user-2', 'u2@example.test', 'User Two', now()); \
         INSERT INTO spaces (id, \"organizationId\", name, \"createdAt\", \"isDefault\") \
             VALUES ('space-1', 'org', 'Space One', now(), true), \
                    ('space-2', 'org', 'Space Two', now(), false); \
         INSERT INTO member (id, \"organizationId\", \"userId\", role, \"createdAt\") \
             VALUES ('m-1', 'org', 'user-1', 'owner', now()); \
         INSERT INTO space_members (id, \"spaceId\", \"organizationId\", \"userId\", role, \"createdAt\") \
             VALUES ('sm-2', 'space-2', 'org', 'user-1', 'owner', now()); \
         INSERT INTO bots (id, \"spaceId\", \"userId\", name, color, \"conversationMode\", \"updatedAt\") \
             VALUES ('bot-1', 'space-1', 'user-1', 'Bot', 'blue', 'shared', now())",
    )
    .execute(pool)
    .await
    .unwrap();
    let sealed = seal_secret(KEY, "inst-1", "xoxb-inst-token");
    sqlx::query(
        r#"INSERT INTO messaging_installations
           (id, provider, "workspaceId", "workspaceName", "spaceId", "userId",
            "botId", ciphertext, "createdAt", "updatedAt")
           VALUES ('inst-1', 'slack', 'T1', 'Workspace', 'space-1', 'user-1',
                   'bot-1', $1, now(), now())"#,
    )
    .bind(sealed)
    .execute(pool)
    .await
    .unwrap();
}

fn workspace_registry(pool: &PgPool) -> MessagingRegistry {
    registry_for(
        pool,
        &[
            ("SLACK_CLIENT_ID", "cid"),
            ("SLACK_CLIENT_SECRET", "csecret"),
            ("SLACK_SIGNING_SECRET", "ssigning"),
            ("API_URL", "https://api.example.test"),
        ]
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect(),
    )
}

async fn expect_workspace_unavailable(reg: &MessagingRegistry, thread: &str, space: Option<&str>) {
    match reg.resolve_thread(thread, space).await {
        Err(RegistryError::WorkspaceUnavailable) => {}
        other => panic!("{thread} space={space:?} resolved: ok={}", other.is_ok()),
    }
}

/// Restore baseline after one mutation, then confirm it resolves.
async fn restore_and_resolve(pool: &PgPool, reg: &MessagingRegistry) {
    sqlx::raw_sql(
        "UPDATE bots SET \"archivedAt\" = NULL, \"userId\" = 'user-1', \"spaceId\" = 'space-1' \
         WHERE id = 'bot-1'",
    )
    .execute(pool)
    .await
    .unwrap();
    // The member-insert trigger created this row; restore re-adds
    // it only when a mutation actually removed it.
    sqlx::query(
        "INSERT INTO space_members (id, \"spaceId\", \"organizationId\", \"userId\", role, \"createdAt\") \
         VALUES ('sm-1', 'space-1', 'org', 'user-1', 'owner', now()) \
         ON CONFLICT (\"spaceId\", \"userId\") DO NOTHING",
    )
    .execute(pool)
    .await
    .unwrap();
    let sealed = seal_secret(KEY, "inst-1", "xoxb-inst-token");
    sqlx::query(
        r#"INSERT INTO messaging_installations
           (id, provider, "workspaceId", "workspaceName", "spaceId", "userId",
            "botId", ciphertext, "createdAt", "updatedAt")
           VALUES ('inst-1', 'slack', 'T1', 'Workspace', 'space-1', 'user-1',
                   'bot-1', $1, now(), now())
           ON CONFLICT (id) DO UPDATE SET ciphertext = EXCLUDED.ciphertext,
             "userId" = EXCLUDED."userId", "botId" = EXCLUDED."botId",
             "spaceId" = EXCLUDED."spaceId""#,
    )
    .bind(sealed)
    .execute(pool)
    .await
    .unwrap();
    let resolved = reg
        .resolve_thread("slack~inst-1:C1", Some("space-1"))
        .await
        .unwrap();
    assert_eq!(resolved.native_thread_id, "slack:C1");
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn installation_eligibility_lifecycle() {
    with_database(|pool| async move {
        seed_installation_world(&pool).await;
        let reg = workspace_registry(&pool);

        // Baseline, scoped and trusted (no caller space) lookups.
        let scoped = reg
            .resolve_thread("slack~inst-1:C1", Some("space-1"))
            .await
            .unwrap();
        assert_eq!(scoped.installation.as_ref().unwrap().id, "inst-1");
        let trusted = reg.resolve_thread("slack~inst-1:C1", None).await.unwrap();
        assert_eq!(trusted.native_thread_id, "slack:C1");

        // Wrong caller space: permanent workspace failure.
        expect_workspace_unavailable(&reg, "slack~inst-1:C1", Some("space-2")).await;

        // Archived bot.
        sqlx::query("UPDATE bots SET \"archivedAt\" = now() WHERE id = 'bot-1'")
            .execute(&pool)
            .await
            .unwrap();
        expect_workspace_unavailable(&reg, "slack~inst-1:C1", Some("space-1")).await;
        restore_and_resolve(&pool, &reg).await;

        // Bot moved to another user.
        sqlx::query("UPDATE bots SET \"userId\" = 'user-2' WHERE id = 'bot-1'")
            .execute(&pool)
            .await
            .unwrap();
        expect_workspace_unavailable(&reg, "slack~inst-1:C1", Some("space-1")).await;
        restore_and_resolve(&pool, &reg).await;

        // Bot moved to another space.
        sqlx::query("UPDATE bots SET \"spaceId\" = 'space-2' WHERE id = 'bot-1'")
            .execute(&pool)
            .await
            .unwrap();
        expect_workspace_unavailable(&reg, "slack~inst-1:C1", Some("space-1")).await;
        restore_and_resolve(&pool, &reg).await;

        // Membership removed.
        sqlx::query(
            "DELETE FROM space_members WHERE \"spaceId\" = 'space-1' AND \"userId\" = 'user-1'",
        )
        .execute(&pool)
        .await
        .unwrap();
        expect_workspace_unavailable(&reg, "slack~inst-1:C1", Some("space-1")).await;
        restore_and_resolve(&pool, &reg).await;

        // Installation deleted.
        sqlx::query("DELETE FROM messaging_installations WHERE id = 'inst-1'")
            .execute(&pool)
            .await
            .unwrap();
        expect_workspace_unavailable(&reg, "slack~inst-1:C1", Some("space-1")).await;
        restore_and_resolve(&pool, &reg).await;

        // Wrong space fails the same way even when the ciphertext is
        // unreadable (scope runs before the open), while the right
        // space surfaces the open failure as unavailable.
        sqlx::query(
            "UPDATE messaging_installations SET ciphertext = 'not-sealed' WHERE id = 'inst-1'",
        )
        .execute(&pool)
        .await
        .unwrap();
        expect_workspace_unavailable(&reg, "slack~inst-1:C1", Some("space-2")).await;
        match reg.resolve_thread("slack~inst-1:C1", Some("space-1")).await {
            Err(RegistryError::Unavailable) => {}
            other => panic!("unreadable credential in right space: ok={}", other.is_ok()),
        }
    })
    .await;
}
