use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode};
use chrono::Utc;
use rakazo_api::auth_routes::{AuthStore, auth_router};
use rakazo_api::auth_store_pg::PgAuthStore;
use serde_json::{Value, json};
use std::sync::Arc;
use tokio::sync::Barrier;
use tower::ServiceExt;

#[path = "../src/pg_test_schema.rs"]
mod pg_test_schema;

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_concurrent_sign_in_code_requests_create_one_session() {
    for prisma in [false, true] {
        pg_test_schema::with_schema(async move |pool| {
            if prisma {
                sqlx::raw_sql(
                    r#"
                    ALTER TABLE "verification"
                        ALTER "createdAt" TYPE timestamp(3) USING "createdAt" AT TIME ZONE 'UTC',
                        ALTER "updatedAt" TYPE timestamp(3) USING "updatedAt" AT TIME ZONE 'UTC',
                        ALTER "expiresAt" TYPE timestamp(3) USING "expiresAt" AT TIME ZONE 'UTC';
                    ALTER TABLE "session"
                        ALTER "createdAt" TYPE timestamp(3) USING "createdAt" AT TIME ZONE 'UTC',
                        ALTER "updatedAt" TYPE timestamp(3) USING "updatedAt" AT TIME ZONE 'UTC',
                        ALTER "expiresAt" TYPE timestamp(3) USING "expiresAt" AT TIME ZONE 'UTC';
                "#,
                )
                .execute(&pool)
                .await
                .unwrap();
            }
            let user_id = "code-owner";
            let email = "code-owner@example.invalid";
            sqlx::query(
                r#"INSERT INTO "user" (id, email, name, "emailVerified", "updatedAt")
               VALUES ($1, $2, 'Code Owner', true, now())"#,
            )
            .bind(user_id)
            .bind(email)
            .execute(&pool)
            .await
            .unwrap();

            let store = AuthStore::new_in_memory()
                .with_pg_backend(Arc::new(PgAuthStore::new(pool.clone())));
            let code = store
                .issue_otp(email, Utc::now().timestamp())
                .await
                .unwrap();
            let router = auth_router(store);
            let start = Barrier::new(2);
            let redeem = || async {
                let request = Request::post("/sign-in/email-otp")
                    .header("content-type", "application/json")
                    .body(Body::from(json!({"email": email, "otp": code}).to_string()))
                    .unwrap();
                start.wait().await;
                router.clone().oneshot(request).await.unwrap()
            };
            let (a, b) = tokio::join!(redeem(), redeem());
            let (success, denied) = if a.status().is_success() {
                (a, b)
            } else {
                (b, a)
            };
            assert_eq!(success.status(), StatusCode::OK);
            assert_eq!(denied.status(), StatusCode::BAD_REQUEST);
            let denied = to_bytes(denied.into_body(), 4096).await.unwrap();
            let denied: Value = serde_json::from_slice(&denied).unwrap();
            assert_eq!(denied["code"], "INVALID_OTP");
            let sessions: i64 =
                sqlx::query_scalar(r#"SELECT count(*) FROM "session" WHERE "userId" = $1"#)
                    .bind(user_id)
                    .fetch_one(&pool)
                    .await
                    .unwrap();
            assert_eq!(sessions, 1);
        })
        .await;
    }
}
