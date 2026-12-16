//! Tenant transaction tests (00-common.md tenant entry point): the
//! REPEATABLE READ READ ONLY snapshot, FOR SHARE membership locks,
//! paused/deleting refusals, and audit `record_in` inside a tenant
//! transaction. Gated on TEST_DATABASE_URL like the other PG suites;
//! each test migrates a fresh throwaway database and drops it after.

use std::time::Duration;

use rakazo_db::audit_events::{AuditActor, AuditEvent, record_in};
use rakazo_db::row_security::rls_bypass_key;
use rakazo_db::system_tx::Isolation;
use rakazo_db::tenant::{Tenant, TenantError};
use sqlx::postgres::{PgConnectOptions, PgPoolOptions};
use sqlx::{AssertSqlSafe, ConnectOptions as _, PgPool};

fn bypass_key(pool: &PgPool) -> String {
    rls_bypass_key(Some(pool.connect_options().to_url_lossy().as_str()))
}

async fn with_database<F, Fut>(exercise: F)
where
    F: FnOnce(PgPool) -> Fut + Send + 'static,
    Fut: std::future::Future<Output = ()> + Send + 'static,
{
    let url = std::env::var("TEST_DATABASE_URL")
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
        .expect("TEST_DATABASE_URL must be set and non-empty to run this test");
    let options: PgConnectOptions = url.parse().expect("parse TEST_DATABASE_URL");
    let admin = PgPoolOptions::new()
        .max_connections(2)
        .connect_with(options.clone())
        .await
        .unwrap();
    let dbname: String =
        sqlx::query_scalar("SELECT 'tenant_' || replace(gen_random_uuid()::text, '-', '')")
            .fetch_one(&admin)
            .await
            .unwrap();
    sqlx::query(AssertSqlSafe(format!("CREATE DATABASE \"{dbname}\"")))
        .execute(&admin)
        .await
        .unwrap();
    let pool = PgPoolOptions::new().max_connections(4).connect_lazy_with(
        options.database(&dbname).options([("TimeZone", "UTC")]),
    );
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
    sqlx::query(AssertSqlSafe(format!("DROP DATABASE \"{dbname}\"")))
        .execute(&admin)
        .await
        .unwrap();
    check.unwrap();
}

struct Seed {
    org: String,
    user: String,
    space: String,
}

async fn seed(pool: &PgPool, tag: &str, role: &str) -> Seed {
    let seed = Seed {
        org: format!("org-{tag}"),
        user: format!("user-{tag}"),
        space: format!("space-{tag}"),
    };
    sqlx::query(
        r#"INSERT INTO organization (id, slug, name, "createdAt")
           VALUES ($1, $1, 'Tenant Org', now())"#,
    )
    .bind(&seed.org)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(r#"INSERT INTO "user" (id, email, name, "updatedAt") VALUES ($1, $2, 'Tenant User', now())"#)
        .bind(&seed.user)
        .bind(format!("{}@example.test", seed.user))
        .execute(pool)
        .await
        .unwrap();
    sqlx::query(
        r#"INSERT INTO member (id, "organizationId", "userId", role, "createdAt")
           VALUES ($1, $2, $3, $4, now())"#,
    )
    .bind(format!("member-{}", seed.user))
    .bind(&seed.org)
    .bind(&seed.user)
    .bind(role)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(r#"INSERT INTO spaces (id, "organizationId", name) VALUES ($1, $2, 'Tenant Space')"#)
        .bind(&seed.space)
        .bind(&seed.org)
        .execute(pool)
        .await
        .unwrap();
    sqlx::query(
        r#"INSERT INTO space_members (id, "spaceId", "organizationId", "userId", role, "createdAt")
           VALUES ($1, $2, $3, $4, $5, now())"#,
    )
    .bind(format!("sm-{}", seed.user))
    .bind(&seed.space)
    .bind(&seed.org)
    .bind(&seed.user)
    .bind(role)
    .execute(pool)
    .await
    .unwrap();
    seed
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn read_takes_a_read_only_snapshot() {
    with_database(|pool| async move {
        let seed = seed(&pool, "snap", "member").await;
        let tenant = Tenant {
            space_id: &seed.space,
            user_id: &seed.user,
        };
        let (mut tx, membership) = tenant.read(&pool).await.unwrap();
        assert!(!membership.is_owner && !membership.paused && !membership.deleting);
        let zone: String = sqlx::query_scalar("SHOW TIME ZONE")
            .fetch_one(&mut *tx)
            .await
            .unwrap();
        assert_eq!(zone, "UTC");
        let name0: String = sqlx::query_scalar(
            r#"SELECT name FROM spaces WHERE id = $1"#,
        )
        .bind(&seed.space)
        .fetch_one(&mut *tx)
        .await
        .unwrap();
        sqlx::query(r#"UPDATE spaces SET name = 'Renamed' WHERE id = $1"#)
            .bind(&seed.space)
            .execute(&pool)
            .await
            .unwrap();
        let name1: String = sqlx::query_scalar(
            r#"SELECT name FROM spaces WHERE id = $1"#,
        )
        .bind(&seed.space)
        .fetch_one(&mut *tx)
        .await
        .unwrap();
        assert_eq!(name0, "Tenant Space");
        assert_eq!(name1, name0, "snapshot still sees the old name");
        let write = sqlx::query(r#"UPDATE spaces SET name = 'Nope' WHERE id = $1"#)
            .bind(&seed.space)
            .execute(&mut *tx)
            .await;
        let code = match write {
            Ok(_) => panic!("read-only transaction rejects writes"),
            Err(error) => error
                .as_database_error()
                .and_then(|db| db.code())
                .map(|c| c.into_owned())
                .unwrap_or_default(),
        };
        assert_eq!(code, "25006", "read_only_sql_transaction");
        tx.rollback().await.unwrap();
    })
    .await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn begin_shares_locks_until_commit() {
    with_database(|pool| async move {
        let seed = seed(&pool, "lock", "owner").await;
        let tenant = Tenant {
            space_id: &seed.space,
            user_id: &seed.user,
        };
        let (tx, membership) = tenant.begin(&pool, Isolation::ReadCommitted).await.unwrap();
        assert!(membership.is_owner);

        let space = seed.space.clone();
        let blocked = tokio::spawn({
            let pool = pool.clone();
            async move {
                let mut other = pool.acquire().await.unwrap();
                sqlx::query("SET lock_timeout = '10s'")
                    .execute(&mut *other)
                    .await
                    .unwrap();
                sqlx::query(r#"UPDATE spaces SET "pausedAt" = now() WHERE id = $1"#)
                    .bind(&space)
                    .execute(&mut *other)
                    .await
            }
        });
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(!blocked.is_finished(), "pause update waits on the FOR SHARE lock");
        tx.commit().await.unwrap();
        let paused_now = tokio::time::timeout(Duration::from_secs(15), blocked)
            .await
            .expect("update completes after commit")
            .unwrap()
            .unwrap();
        assert_eq!(paused_now.rows_affected(), 1);
    })
    .await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn paused_deleting_and_nonmember_are_distinct_refusals() {
    with_database(|pool| async move {
        let seed = seed(&pool, "refuse", "member").await;
        let tenant = Tenant {
            space_id: &seed.space,
            user_id: &seed.user,
        };

        sqlx::query(r#"UPDATE spaces SET "pausedAt" = now() WHERE id = $1"#)
            .bind(&seed.space)
            .execute(&pool)
            .await
            .unwrap();
        match tenant.read(&pool).await {
            Err(TenantError::Paused) => {}
            Err(other) => panic!("paused space must refuse with Paused, got {other:?}"),
            Ok(_) => panic!("paused space must refuse with Paused"),
        }

        sqlx::query(r#"UPDATE spaces SET "pausedAt" = NULL, "deletingAt" = now() WHERE id = $1"#)
            .bind(&seed.space)
            .execute(&pool)
            .await
            .unwrap();
        match tenant.begin(&pool, Isolation::ReadCommitted).await {
            Err(TenantError::Deleting) => {}
            Err(other) => panic!("deleting space must refuse with Deleting, got {other:?}"),
            Ok(_) => panic!("deleting space must refuse with Deleting"),
        }

        let outsider = Tenant {
            space_id: &seed.space,
            user_id: "nobody",
        };
        match outsider.read(&pool).await {
            Err(TenantError::NoMembership) => {}
            Err(other) => panic!("non-member must refuse with NoMembership, got {other:?}"),
            Ok(_) => panic!("non-member must refuse with NoMembership"),
        }
    })
    .await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn run_insert_in_paused_space_raises_rkz01() {
    with_database(|pool| async move {
        let seed = seed(&pool, "rkz", "member").await;
        let bot = format!("bot-{}", seed.space);
        let thread = format!("thread-{}", seed.space);
        for insert in [
            (
                r#"INSERT INTO bots (id, "spaceId", "userId", name, color, "conversationMode", "updatedAt")
                   VALUES ($1, $2, $3, 'Bot', 'blue', 'shared', now())"#,
                vec![bot.clone(), seed.space.clone(), seed.user.clone()],
            ),
            (
                r#"INSERT INTO threads (id, "spaceId", "userId", "botId")
                   VALUES ($1, $2, $3, $4)"#,
                vec![thread.clone(), seed.space.clone(), seed.user.clone(), bot.clone()],
            ),
            (
                r#"INSERT INTO tasks (id, "spaceId", "threadId", "botId", "userId", status, prompt, "updatedAt")
                   VALUES ('task-rkz', $1, $2, $3, $4, 'queued', 'fixture', now())"#,
                vec![seed.space.clone(), thread.clone(), bot.clone(), seed.user.clone()],
            ),
        ] {
            let mut query = sqlx::query(insert.0);
            for value in &insert.1 {
                query = query.bind(value);
            }
            query.execute(&pool).await.unwrap();
        }
        sqlx::query(r#"UPDATE spaces SET "pausedAt" = now() WHERE id = $1"#)
            .bind(&seed.space)
            .execute(&pool)
            .await
            .unwrap();
        let refused = sqlx::query(
            r#"INSERT INTO runs (id, "spaceId", "botId", "threadId", "taskId", "userId", status, trigger, "updatedAt")
               VALUES ('run-rkz', $1, $2, $3, 'task-rkz', $4, 'queued', 'manual', now())"#,
        )
        .bind(&seed.space)
        .bind(&bot)
        .bind(&thread)
        .bind(&seed.user)
        .execute(&pool)
        .await;
        let error = refused.expect_err("paused space refuses the run");
        assert!(
            rakazo_db::error::is_space_paused(&error),
            "expected RKZ01, got {error:?}"
        );
    })
    .await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn record_in_inside_tenant_tx_switches_and_restores() {
    with_database(|pool| async move {
        let seed = seed(&pool, "rec", "owner").await;
        let tenant = Tenant {
            space_id: &seed.space,
            user_id: &seed.user,
        };
        let (mut tx, _) = tenant.begin(&pool, Isolation::ReadCommitted).await.unwrap();
        let mut event = AuditEvent::new("tenant.probe", AuditActor::user(&seed.user));
        event.space_id = Some(seed.space.clone());
        record_in(&mut tx, &bypass_key(&pool), &event).await.unwrap();
        let space_setting: String =
            sqlx::query_scalar("SELECT current_setting('app.space_id', true)")
                .fetch_one(&mut *tx)
                .await
                .unwrap();
        assert_eq!(space_setting, seed.space, "tenant context restored after record_in");
        tx.commit().await.unwrap();

        let count: i64 = sqlx::query_scalar(
            r#"SELECT count(*)::bigint FROM audit_events WHERE action = 'tenant.probe' AND "spaceId" = $1"#,
        )
        .bind(&seed.space)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(count, 1);

        let (mut tx, _) = tenant.begin(&pool, Isolation::ReadCommitted).await.unwrap();
        record_in(&mut tx, &bypass_key(&pool), &event).await.unwrap();
        tx.rollback().await.unwrap();
        let count: i64 = sqlx::query_scalar(
            r#"SELECT count(*)::bigint FROM audit_events WHERE action = 'tenant.probe' AND "spaceId" = $1"#,
        )
        .bind(&seed.space)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(count, 1, "rolled-back record_in leaves no row");
    })
    .await;
}
