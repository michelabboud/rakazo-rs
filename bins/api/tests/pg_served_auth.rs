use axum::{
    Router,
    body::{Body, to_bytes},
    http::{Request, StatusCode, header},
    response::Response,
};
use rakazo_api::{
    app::{AppState, live_router},
    auth_guard::SPACE_ID_HEADER,
};
use serde_json::{Value, json};
#[path = "../src/pg_test_schema.rs"]
mod pg_test_schema;
use tower::ServiceExt;

async fn post(app: &Router, path: &str, session: Option<(&str, &str)>, body: String) -> Response {
    let mut request = Request::builder()
        .method("POST")
        .uri(path)
        .header(header::CONTENT_TYPE, "application/json");
    if let Some((cookie, space_id)) = session {
        request = request
            .header(header::COOKIE, cookie)
            .header(SPACE_ID_HEADER, space_id);
    }
    app.clone()
        .oneshot(request.body(Body::from(body)).unwrap())
        .await
        .unwrap()
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn postgres_live_router_honors_space_pause_before_validation() {
    let database_url =
        std::env::var("TEST_DATABASE_URL").expect("TEST_DATABASE_URL is required for this test");
    assert!(
        !database_url.trim().is_empty(),
        "TEST_DATABASE_URL is empty"
    );
    // SAFETY: this test is the only test in this binary and uses a current-thread runtime.
    unsafe {
        std::env::set_var("RAKAZO_STORE", "postgres");
        std::env::set_var("NODE_ENV", "test");
    }
    pg_test_schema::with_schema(async |pool| {
        let app = live_router(AppState { database_url: Some(database_url), pool: Some(pool.clone()), device_hub: None, paired_computers: None });
        let run = format!(
            "{}-{}",
            std::process::id(),
            chrono::Utc::now().timestamp_nanos_opt().unwrap()
        );
        let sign_up = post(
            &app,
            "/api/auth/sign-up/email",
            None,
            json!({
                "email": format!("pg-guard-{run}@example.com"),
                "password": "test-account-password"
            })
            .to_string(),
        )
        .await;
        assert_eq!(sign_up.status(), StatusCode::OK);
        let cookie = sign_up.headers()[header::SET_COOKIE]
            .to_str()
            .unwrap()
            .split(';')
            .next()
            .unwrap()
            .to_owned();
        let payload: Value =
            serde_json::from_slice(&to_bytes(sign_up.into_body(), 4096).await.unwrap()).unwrap();
        let user_id = payload["user"]["id"].as_str().expect("sign-up user id");
        let space_id = format!("space_{user_id}");
        let paused = sqlx::query(r#"UPDATE "spaces" SET "pausedAt" = now()
            WHERE "id" = $1 AND "createdByUserId" = $2"#)
            .bind(&space_id)
            .bind(user_id)
            .execute(&pool)
            .await
            .unwrap();
        assert_eq!(paused.rows_affected(), 1);
        let session = Some((cookie.as_str(), space_id.as_str()));
        let blocked = post(&app, "/rpc/memory/list", session, "{".to_owned()).await;
        let navigation = post(
            &app,
            "/rpc/spaces/list",
            session,
            r#"{"json":{}}"#.to_owned(),
        )
        .await;
        assert_eq!(blocked.status(), StatusCode::FORBIDDEN);
        let error: Value =
            serde_json::from_slice(&to_bytes(blocked.into_body(), 4096).await.unwrap()).unwrap();
        assert_eq!(error["json"]["code"], "SPACE_PAUSED");
        assert_eq!(error["json"]["status"], 403);
        assert_eq!(navigation.status(), StatusCode::OK);
    }).await;
}
