//! Runtime role provisioning tests (OPS-2 R1-R11, acceptance items
//! 8, 10, 11, 12): the runtime login cannot update the audit tables,
//! a password change takes effect on the next provision and rotates
//! the stored bypass digest, a login an administrator created keeps
//! working, and a superuser login is reported and left alone.
//!
//! Gated on TEST_DATABASE_URL; each test migrates a fresh throwaway
//! database and drops it after. Logins are cluster-global, so every
//! test uses a unique login name and drops the role at the end.

use rakazo_db::error::DbError;
use rakazo_db::row_security::rls_bypass_key;
use rakazo_db::runtime_role::provision_runtime_role;
use sqlx::postgres::{PgConnectOptions, PgPoolOptions};
use sqlx::{AssertSqlSafe, PgPool};

fn test_options() -> PgConnectOptions {
    std::env::var("TEST_DATABASE_URL")
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
        .expect("TEST_DATABASE_URL must be set and non-empty to run this test")
        .parse()
        .expect("parse TEST_DATABASE_URL")
}

fn nonce() -> String {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos() % 1_000_000_000)
        .unwrap_or(0);
    format!("{}-{}", std::process::id(), nanos)
}

fn login_name(prefix: &str) -> String {
    format!("{}_{}", prefix, nonce().replace('-', "_"))
}

fn runtime_url(login: &str, password: &str, dbname: &str) -> String {
    use sqlx::ConnectOptions as _;
    test_options()
        .username(login)
        .password(password)
        .database(dbname)
        .to_url_lossy()
        .to_string()
}

async fn login_connects(url: &str) -> bool {
    let options: PgConnectOptions = match url.parse() {
        Ok(options) => options,
        Err(_) => return false,
    };
    let pool = PgPoolOptions::new()
        .max_connections(1)
        .connect_lazy_with(options);
    let connected = tokio::time::timeout(std::time::Duration::from_secs(10), pool.acquire())
        .await
        .map(|acquired| acquired.is_ok())
        .unwrap_or(false);
    pool.close().await;
    connected
}

async fn with_fresh_db<F, Fut>(exercise: F)
where
    F: FnOnce(PgPool, String) -> Fut + Send + 'static,
    Fut: std::future::Future<Output = ()> + Send + 'static,
{
    let admin = PgPoolOptions::new()
        .max_connections(2)
        .connect_with(test_options())
        .await
        .unwrap();
    let dbname = format!("runtime_role_{}", nonce().replace('-', "_"));
    sqlx::query(AssertSqlSafe(format!("CREATE DATABASE \"{dbname}\"")))
        .execute(&admin)
        .await
        .unwrap();
    let pool = PgPoolOptions::new()
        .max_connections(4)
        .connect_lazy_with(test_options().database(&dbname));
    let check = tokio::spawn({
        let pool = pool.clone();
        let dbname = dbname.clone();
        async move {
            rakazo_db::migrate_all(&pool).await.unwrap();
            exercise(pool, dbname).await;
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

async fn drop_login(admin: &PgPool, login: &str) {
    let _ = sqlx::query(AssertSqlSafe(format!("DROP OWNED BY \"{login}\"")))
        .execute(admin)
        .await;
    let _ = sqlx::query(AssertSqlSafe(format!("DROP ROLE IF EXISTS \"{login}\"")))
        .execute(admin)
        .await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn runtime_login_cannot_update_audit_tables() {
    with_fresh_db(|owner, dbname| async move {
        let login = login_name("rt_audit");
        let url = runtime_url(&login, "audit pw one", &dbname);
        let outcome = provision_runtime_role(&owner, &url).await.unwrap();
        assert_eq!(outcome.warning, None);
        assert!(login_connects(&url).await, "runtime login can connect");

        let options: PgConnectOptions = url.parse().unwrap();
        let runtime = PgPoolOptions::new()
            .max_connections(1)
            .connect_with(options)
            .await
            .unwrap();
        for table in ["audit_events", "security_events"] {
            let denied = sqlx::query(AssertSqlSafe(format!(
                "UPDATE {table} SET \"createdAt\" = now() WHERE false"
            )))
            .execute(&runtime)
            .await;
            let code = denied
                .expect_err("runtime login must not UPDATE audit tables")
                .as_database_error()
                .and_then(|db| db.code())
                .map(|c| c.into_owned())
                .unwrap_or_default();
            assert_eq!(code, "42501", "{table} UPDATE denied: {code}");
        }
        runtime.close().await;
        let admin = PgPoolOptions::new()
            .connect_with(test_options())
            .await
            .unwrap();
        drop_login(&admin, &login).await;
    })
    .await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn password_change_takes_effect_and_rotates_the_digest() {
    with_fresh_db(|owner, dbname| async move {
        let login = login_name("rt_rotate");
        let url_one = runtime_url(&login, "first password", &dbname);
        let outcome = provision_runtime_role(&owner, &url_one).await.unwrap();
        assert_eq!(outcome.warning, None);
        assert!(login_connects(&url_one).await);

        let digest_matches = |key: String| {
            let owner = owner.clone();
            async move {
                sqlx::query_scalar::<_, bool>(
                    "SELECT sha256(convert_to($1, 'UTF8')) = \
                     (SELECT digest FROM rakazo_private.rls_bypass_keys LIMIT 1)",
                )
                .bind(key)
                .fetch_one(&owner)
                .await
                .unwrap()
            }
        };
        assert!(digest_matches(rls_bypass_key(Some(&url_one))).await);
        let rows: i64 = sqlx::query_scalar(
            "SELECT count(*)::bigint FROM rakazo_private.rls_bypass_keys",
        )
        .fetch_one(&owner)
        .await
        .unwrap();
        assert_eq!(rows, 1, "exactly one digest stored");

        let url_two = runtime_url(&login, "second password", &dbname);
        let outcome = provision_runtime_role(&owner, &url_two).await.unwrap();
        assert_eq!(outcome.warning, None);
        assert!(!login_connects(&url_one).await, "old password stops working");
        assert!(login_connects(&url_two).await, "new password works");
        assert!(digest_matches(rls_bypass_key(Some(&url_two))).await, "digest rotated");
        assert!(
            !digest_matches(rls_bypass_key(Some(&url_one))).await,
            "old key no longer stored"
        );

        let admin = PgPoolOptions::new()
            .connect_with(test_options())
            .await
            .unwrap();
        drop_login(&admin, &login).await;
    })
    .await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn precreated_member_login_keeps_working() {
    with_fresh_db(|owner, dbname| async move {
        let login = login_name("rt_pre");
        sqlx::query(AssertSqlSafe(format!(
            "CREATE ROLE \"{login}\" LOGIN PASSWORD 'admin set pw' NOBYPASSRLS"
        )))
        .execute(&owner)
        .await
        .unwrap();
        sqlx::query(AssertSqlSafe(format!(
            "GRANT rakazo_app TO \"{login}\""
        )))
        .execute(&owner)
        .await
        .unwrap();

        let url = runtime_url(&login, "deploy password", &dbname);
        let outcome = provision_runtime_role(&owner, &url).await.unwrap();
        assert_eq!(outcome.warning, None);
        assert!(login_connects(&url).await, "url password now works");

        let admin = PgPoolOptions::new()
            .connect_with(test_options())
            .await
            .unwrap();
        drop_login(&admin, &login).await;
    })
    .await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn superuser_login_warns_and_leaves_the_key_alone() {
    with_fresh_db(|owner, dbname| async move {
        sqlx::query(
            "INSERT INTO rakazo_private.rls_bypass_keys (digest) \
             VALUES (sha256(convert_to('sentinel', 'UTF8')))",
        )
        .execute(&owner)
        .await
        .unwrap();
        let url = runtime_url("postgres", "postgres", &dbname);
        let outcome = provision_runtime_role(&owner, &url).await.unwrap();
        let warning = outcome.warning.expect("superuser login warns");
        assert!(warning.contains("is a superuser"), "warning: {warning}");
        let sentinel: bool = sqlx::query_scalar(
            "SELECT sha256(convert_to('sentinel', 'UTF8')) = \
             (SELECT digest FROM rakazo_private.rls_bypass_keys LIMIT 1)",
        )
        .fetch_one(&owner)
        .await
        .unwrap();
        assert!(sentinel, "stored key untouched");
    })
    .await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn url_without_a_login_is_refused() {
    with_fresh_db(|owner, dbname| async move {
        let url = format!(
            "postgres://127.0.0.1:55489/{dbname}"
        );
        match provision_runtime_role(&owner, &url).await {
            Err(DbError::Message(message)) => {
                assert_eq!(message, "DATABASE_URL must name the runtime login")
            }
            other => panic!("expected the no-login refusal, got {other:?}"),
        }
    })
    .await;
}
