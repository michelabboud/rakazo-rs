//! Live tests for session ending (ACC-13 E1/E2/E6): the replaced
//! move and the ended collection, against real rows. The HTTP
//! acceptance suite covers the routes and the sign-out/reset
//! paths; password change has no endpoint yet, so E2 is exercised
//! through session_end directly here.

use sqlx::PgPool;

use rakazo_db::security_events::Caller;

use crate::auth_store_pg::PgAuthStore;
use crate::paired_devices::NoLiveDevices;
use crate::pg_test_schema::with_schema;
use crate::session_end::{SessionChange, after_commit, in_tx};

fn test_url() -> String {
    std::env::var("TEST_DATABASE_URL")
        .ok()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
        .expect("TEST_DATABASE_URL must be set and non-empty to run this test")
}

async fn seed_user(pool: &PgPool, id: &str) {
    sqlx::query(
        r#"INSERT INTO "user" (id, name, email, "updatedAt")
           VALUES ($1, 'Tied User', $2, now())"#,
    )
    .bind(id)
    .bind(format!("{id}@example.com"))
    .execute(pool)
    .await
    .unwrap();
}

async fn seed_session(pool: &PgPool, id: &str, user_id: &str, expires_in_days: i32) {
    sqlx::query(
        r#"INSERT INTO "session" (id, token, "userId", "expiresAt", "createdAt", "updatedAt")
           VALUES ($1, $2, $3, clock_timestamp() + make_interval(days => $4), now(), now())"#,
    )
    .bind(id)
    .bind(format!("token-{id}"))
    .bind(user_id)
    .bind(expires_in_days)
    .execute(pool)
    .await
    .unwrap();
}

async fn seed_device(pool: &PgPool, id: &str, user_id: &str, session_id: Option<&str>) {
    sqlx::query(
        r#"INSERT INTO user_devices (id, "userId", name, platform, "tokenHash", "sessionId", kind)
           VALUES ($1, $2, 'Mac', 'darwin', $3, $4, 'computer')"#,
    )
    .bind(id)
    .bind(user_id)
    .bind(format!("hash-{id}"))
    .bind(session_id)
    .execute(pool)
    .await
    .unwrap();
}

async fn seed_page_app(pool: &PgPool, id: &str, user_id: &str, session_id: &str, space: &str) {
    let org = format!("org-{space}");
    sqlx::query(
        r#"INSERT INTO organization (id, name, slug, "createdAt") VALUES ($1, 'O', $2, now())
           ON CONFLICT DO NOTHING"#,
    )
    .bind(&org)
    .bind(format!("slug-{space}"))
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        r#"INSERT INTO spaces (id, "organizationId", name, "createdByUserId")
           VALUES ($1, $2, 'S', $3) ON CONFLICT DO NOTHING"#,
    )
    .bind(space)
    .bind(&org)
    .bind(user_id)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        r#"INSERT INTO pages (id, "spaceId", "userId", title) VALUES ($1, $2, $3, 'P')
           ON CONFLICT DO NOTHING"#,
    )
    .bind(format!("page-{id}"))
    .bind(space)
    .bind(user_id)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        r#"INSERT INTO page_apps (id, "pageId", "userId", "spaceId", "sessionId", "tokenHash")
           VALUES ($1, $2, $3, $4, $5, $6)"#,
    )
    .bind(id)
    .bind(format!("page-{id}"))
    .bind(user_id)
    .bind(space)
    .bind(session_id)
    .bind(format!("phash-{id}"))
    .execute(pool)
    .await
    .unwrap();
}

async fn device_state(pool: &PgPool, id: &str) -> (Option<String>, bool, Option<String>) {
    sqlx::query_as(
        r#"SELECT "sessionId", "revokedAt" IS NOT NULL, "revokedBy" FROM user_devices WHERE id = $1"#,
    )
    .bind(id)
    .fetch_one(pool)
    .await
    .unwrap()
}

async fn user_events(pool: &PgPool, user_id: &str, kind: &str) -> i64 {
    sqlx::query_scalar(r#"SELECT COUNT(*) FROM security_events WHERE "userId" = $1 AND type = $2"#)
        .bind(user_id)
        .bind(kind)
        .fetch_one(pool)
        .await
        .unwrap()
}

/// E2 (acceptance 7): a replaced sign-in moves its devices and
/// page apps to the new session; nothing is revoked.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn replaced_moves_devices_and_page_apps() {
    let _ = test_url();
    with_schema(async |pool| {
        seed_user(&pool, "user-e2").await;
        seed_session(&pool, "sess-old", "user-e2", 30).await;
        seed_session(&pool, "sess-new", "user-e2", 30).await;
        seed_device(&pool, "dev-1", "user-e2", Some("sess-old")).await;
        seed_device(&pool, "dev-2", "user-e2", Some("sess-new")).await;
        seed_page_app(&pool, "app-1", "user-e2", "sess-old", "space-e2").await;

        let mut tx = pool.begin().await.unwrap();
        let devices = in_tx(
            &mut tx,
            &SessionChange::Replaced {
                user_id: "user-e2",
                old_id: "sess-old",
                new_id: "sess-new",
            },
        )
        .await
        .unwrap();
        assert!(devices.is_empty());
        tx.commit().await.unwrap();
        after_commit(
            &pool,
            &NoLiveDevices,
            &Caller::default(),
            &SessionChange::Replaced {
                user_id: "user-e2",
                old_id: "sess-old",
                new_id: "sess-new",
            },
            devices,
        )
        .await
        .unwrap();

        assert_eq!(
            device_state(&pool, "dev-1").await,
            (Some("sess-new".into()), false, None)
        );
        assert_eq!(
            device_state(&pool, "dev-2").await,
            (Some("sess-new".into()), false, None)
        );
        let app_session: String =
            sqlx::query_scalar(r#"SELECT "sessionId" FROM page_apps WHERE id = 'app-1'"#)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(app_session, "sess-new");
        assert_eq!(user_events(&pool, "user-e2", "device.revoked").await, 0);
    })
    .await;
}

/// E1: ending one of two sign-ins revokes only its devices; the
/// untied device ends with the last one.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn ended_collects_by_session_and_last() {
    let _ = test_url();
    with_schema(async |pool| {
        seed_user(&pool, "user-e1").await;
        seed_session(&pool, "sess-1", "user-e1", 30).await;
        seed_session(&pool, "sess-2", "user-e1", 30).await;
        seed_device(&pool, "dev-1", "user-e1", Some("sess-1")).await;
        seed_device(&pool, "dev-2", "user-e1", Some("sess-2")).await;
        seed_device(&pool, "dev-3", "user-e1", None).await;
        seed_page_app(&pool, "app-1", "user-e1", "sess-1", "space-e1").await;

        let mut tx = pool.begin().await.unwrap();
        let devices = in_tx(
            &mut tx,
            &SessionChange::Ended {
                user_id: "user-e1",
                ids: &["sess-1".to_string()],
            },
        )
        .await
        .unwrap();
        let ids: Vec<&str> = devices.iter().map(|d| d.id.as_str()).collect();
        assert_eq!(ids, ["dev-1"], "only the ended session's device");
        sqlx::query(r#"DELETE FROM "session" WHERE id = 'sess-1'"#)
            .execute(&mut *tx)
            .await
            .unwrap();
        tx.commit().await.unwrap();
        after_commit(
            &pool,
            &NoLiveDevices,
            &Caller::default(),
            &SessionChange::Ended {
                user_id: "user-e1",
                ids: &["sess-1".to_string()],
            },
            devices,
        )
        .await
        .unwrap();

        assert!(device_state(&pool, "dev-1").await.1);
        assert_eq!(
            device_state(&pool, "dev-1").await.2.as_deref(),
            Some("session")
        );
        assert!(!device_state(&pool, "dev-2").await.1);
        assert!(!device_state(&pool, "dev-3").await.1);
        let apps: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM page_apps WHERE \"userId\" = 'user-e1'")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(apps, 0, "page apps ended with their session");

        // The last sign-in ending takes the untied device too.
        let mut tx = pool.begin().await.unwrap();
        let devices = in_tx(
            &mut tx,
            &SessionChange::Ended {
                user_id: "user-e1",
                ids: &["sess-2".to_string()],
            },
        )
        .await
        .unwrap();
        let mut ids: Vec<&str> = devices.iter().map(|d| d.id.as_str()).collect();
        ids.sort_unstable();
        assert_eq!(ids, ["dev-2", "dev-3"]);
        sqlx::query(r#"DELETE FROM "session" WHERE id = 'sess-2'"#)
            .execute(&mut *tx)
            .await
            .unwrap();
        tx.commit().await.unwrap();
        after_commit(
            &pool,
            &NoLiveDevices,
            &Caller::default(),
            &SessionChange::Ended {
                user_id: "user-e1",
                ids: &["sess-2".to_string()],
            },
            devices,
        )
        .await
        .unwrap();
        assert!(device_state(&pool, "dev-2").await.1);
        assert!(device_state(&pool, "dev-3").await.1);
        assert_eq!(user_events(&pool, "user-e1", "device.revoked").await, 3);
    })
    .await;
}

/// E6 AllEnded through the store: every session and device ends,
/// page apps end in the deleting transaction.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn all_ended_through_delete_user_sessions() {
    let _ = test_url();
    with_schema(async |pool| {
        seed_user(&pool, "user-all").await;
        seed_session(&pool, "sess-a", "user-all", 30).await;
        seed_session(&pool, "sess-b", "user-all", 30).await;
        seed_device(&pool, "dev-a", "user-all", Some("sess-a")).await;
        seed_device(&pool, "dev-b", "user-all", None).await;
        seed_page_app(&pool, "app-a", "user-all", "sess-a", "space-all").await;

        let store = PgAuthStore::new(pool.clone());
        let deleted = store.delete_user_sessions("user-all").await.unwrap();
        assert_eq!(deleted, 2);
        let sessions: i64 =
            sqlx::query_scalar(r#"SELECT COUNT(*) FROM "session" WHERE "userId" = 'user-all'"#)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(sessions, 0);
        assert!(device_state(&pool, "dev-a").await.1);
        assert!(device_state(&pool, "dev-b").await.1);
        let apps: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM page_apps WHERE \"userId\" = 'user-all'")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(apps, 0);
        assert_eq!(user_events(&pool, "user-all", "device.revoked").await, 2);
    })
    .await;
}
