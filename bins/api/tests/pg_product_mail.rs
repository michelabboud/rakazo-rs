//! ACC-21 gated PG acceptance: the signed unsubscribe routes
//! (U1-U3) and the welcome claim gates (W1-W2). The token
//! vector itself is a unit test in `product_mail.rs` (plan
//! test 1); the list-format, locale-header and copy-validation
//! tables are unit tests in the adapters email modules (plan
//! tests 6-8 there).

use std::sync::Arc;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use sqlx::{PgPool, Row};
use tower::ServiceExt;

use rakazo_adapters::EmulatorEmail;
use rakazo_api::auth_routes::AuthMailQueue;
use rakazo_api::product_mail::{WelcomeMail, routes_from, unsubscribe_token};

#[path = "../src/pg_test_schema.rs"]
mod pg_test_schema;

const SECRET: &str = "pg-product-mail-secret!";

fn test_url() -> String {
    std::env::var("TEST_DATABASE_URL")
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
        .expect("TEST_DATABASE_URL must be set and non-empty to run this test")
}

fn nonce() -> String {
    format!(
        "{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos() % 1_000_000_000)
            .unwrap_or(0)
    )
}

/// One account row. `age_hours` shifts `createdAt` into the
/// past for the 24-hour welcome gate.
async fn add_user(pool: &PgPool, tag: &str, age_hours: i64) -> String {
    let user = format!("user-{tag}-{}", nonce());
    sqlx::query(
        r#"INSERT INTO "user" ("id", "name", "email", timezone, "createdAt", "updatedAt")
           VALUES ($1, $2, $3, 'UTC', now() - make_interval(hours => $4), now())"#,
    )
    .bind(&user)
    .bind(format!("User {tag}"))
    .bind(format!("{user}@example.test"))
    .bind(age_hours as i32)
    .execute(pool)
    .await
    .unwrap();
    user
}

async fn opt_out_stamp(pool: &PgPool, user: &str) -> Option<chrono::NaiveDateTime> {
    sqlx::query(r#"SELECT "marketingEmailOptOutAt" FROM "user" WHERE id = $1"#)
        .bind(user)
        .fetch_one(pool)
        .await
        .unwrap()
        .try_get("marketingEmailOptOutAt")
        .unwrap()
}

async fn send_rows(pool: &PgPool, user: &str) -> i64 {
    sqlx::query(r#"SELECT count(*) AS n FROM email_sends WHERE "userId" = $1"#)
        .bind(user)
        .fetch_one(pool)
        .await
        .unwrap()
        .try_get::<i64, _>("n")
        .unwrap()
}

async fn call(app: &axum::Router, method: &str, uri: String) -> StatusCode {
    app.clone()
        .oneshot(
            Request::builder()
                .method(method)
                .uri(uri)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap()
        .status()
}

/// Plan test 2 (U2, U3): GET never stamps, POST stamps once
/// and keeps the first stamp, every bad link is a 400 with
/// the database unchanged, and a link for a missing account
/// still confirms.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_unsubscribe_routes() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let user = add_user(&pool, "unsub", 0).await;
        let other = add_user(&pool, "unsub-other", 0).await;
        let app = routes_from(Some(pool.clone()), Some(SECRET.to_string()));
        let token = unsubscribe_token(SECRET, &user);
        let link = format!("/api/v1/email/unsubscribe?user={user}&token={token}");

        // GET with a good link: 200, database unchanged.
        assert_eq!(call(&app, "GET", link.clone()).await, StatusCode::OK);
        assert_eq!(opt_out_stamp(&pool, &user).await, None);

        // POST stamps; a second POST keeps the first time.
        assert_eq!(call(&app, "POST", link.clone()).await, StatusCode::OK);
        let first = opt_out_stamp(&pool, &user).await;
        assert!(first.is_some());
        assert_eq!(call(&app, "POST", link.clone()).await, StatusCode::OK);
        assert_eq!(opt_out_stamp(&pool, &user).await, first);

        // Another person's token, a token one character
        // short, and no token at all: 400, unchanged.
        let foreign = unsubscribe_token(SECRET, &other);
        let bad = format!("/api/v1/email/unsubscribe?user={user}&token={foreign}");
        assert_eq!(call(&app, "POST", bad).await, StatusCode::BAD_REQUEST);
        let short = format!(
            "/api/v1/email/unsubscribe?user={user}&token={}",
            &token[..token.len() - 1]
        );
        assert_eq!(call(&app, "POST", short).await, StatusCode::BAD_REQUEST);
        let none = format!("/api/v1/email/unsubscribe?user={user}");
        assert_eq!(call(&app, "POST", none.clone()).await, StatusCode::BAD_REQUEST);
        assert_eq!(call(&app, "GET", none).await, StatusCode::BAD_REQUEST);
        assert_eq!(opt_out_stamp(&pool, &user).await, first);
        assert_eq!(opt_out_stamp(&pool, &other).await, None);

        // A valid link for an account that no longer exists
        // still confirms (U2).
        let ghost = format!("user-ghost-{}", nonce());
        let ghost_token = unsubscribe_token(SECRET, &ghost);
        let ghost_link = format!("/api/v1/email/unsubscribe?user={ghost}&token={ghost_token}");
        assert_eq!(call(&app, "POST", ghost_link).await, StatusCode::OK);
    })
    .await;
}

/// Plan test 3 (W1, W2) at the claim layer: two sign-ins of
/// a new account at once claim exactly one welcome; an
/// account of 25 hours is no candidate; with no provider or
/// no deployment copy the welcome mailer writes no row.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_welcome_claim_gates() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        // SAFETY: this gated binary owns its env; keep the
        // deployment copy absent for the no-copy case below.
        unsafe { std::env::remove_var("EMAIL_COPY_DIR") };

        let fresh = add_user(&pool, "welcome-fresh", 0).await;
        let candidate = rakazo_db::product_emails::welcome_candidate(&pool, &fresh)
            .await
            .unwrap();
        assert!(candidate.is_some());

        let old = add_user(&pool, "welcome-old", 25).await;
        let stale = rakazo_db::product_emails::welcome_candidate(&pool, &old)
            .await
            .unwrap();
        assert!(stale.is_none());
        let missing = rakazo_db::product_emails::welcome_candidate(&pool, "user-absent")
            .await
            .unwrap();
        assert!(missing.is_none());

        // Two claims at once: exactly one lands.
        let (a, b) = tokio::join!(
            rakazo_db::product_emails::claim_welcome(&pool, &fresh),
            rakazo_db::product_emails::claim_welcome(&pool, &fresh),
        );
        assert_ne!(a.unwrap(), b.unwrap());
        assert_eq!(send_rows(&pool, &fresh).await, 1);
        let again = rakazo_db::product_emails::claim_welcome(&pool, &fresh)
            .await
            .unwrap();
        assert!(!again);

        // No provider configured: no row, however fresh.
        let queue = AuthMailQueue::new(Arc::new(EmulatorEmail::new()));
        let no_provider = WelcomeMail::new(
            pool.clone(),
            queue.clone(),
            "https://example.test".to_string(),
            SECRET.to_string(),
            false,
        );
        let unmailed = add_user(&pool, "welcome-noprovider", 0).await;
        no_provider.sent_for(&unmailed, None).await;
        assert_eq!(send_rows(&pool, &unmailed).await, 0);

        // Provider configured but no deployment copy: no row.
        let no_copy = WelcomeMail::new(
            pool.clone(),
            queue,
            "https://example.test".to_string(),
            SECRET.to_string(),
            true,
        );
        let uncopied = add_user(&pool, "welcome-nocopy", 0).await;
        no_copy.sent_for(&uncopied, None).await;
        assert_eq!(send_rows(&pool, &uncopied).await, 0);
    })
    .await;
}
