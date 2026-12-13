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
use sqlx::{PgPool, postgres::PgPoolOptions};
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

async fn seed_paused_space(
    pool: &PgPool,
    org_id: &str,
    space_id: &str,
    user_id: &str,
) -> Result<(), sqlx::Error> {
    let mut tx = pool.begin().await?;
    sqlx::query(
        r#"INSERT INTO "organization" ("id", "name", "slug", "createdAt")
           VALUES ($1, 'Guard Test', $1, now())"#,
    )
    .bind(org_id)
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        r#"INSERT INTO "spaces" ("id", "organizationId", "name", "isDefault", "createdByUserId", "pausedAt")
           VALUES ($1, $2, 'Paused Space', TRUE, $3, now())"#,
    )
    .bind(space_id)
    .bind(org_id)
    .bind(user_id)
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        r#"INSERT INTO "space_members" ("id", "spaceId", "organizationId", "userId", "role", "createdAt")
           VALUES ($1, $1, $2, $3, 'owner', now())"#,
    )
    .bind(space_id)
    .bind(org_id)
    .bind(user_id)
    .execute(&mut *tx)
    .await?;
    tx.commit().await
}

async fn cleanup(
    pool: &PgPool,
    org_id: &str,
    space_id: &str,
    user_id: &str,
) -> Result<(), sqlx::Error> {
    let mut tx = pool.begin().await?;
    for (sql, id) in [
        (
            r#"DELETE FROM "space_members" WHERE "spaceId" = $1"#,
            space_id,
        ),
        (r#"DELETE FROM "spaces" WHERE "id" = $1"#, space_id),
        (r#"DELETE FROM "organization" WHERE "id" = $1"#, org_id),
        (r#"DELETE FROM "session" WHERE "userId" = $1"#, user_id),
        (r#"DELETE FROM "account" WHERE "userId" = $1"#, user_id),
        (r#"DELETE FROM "user" WHERE "id" = $1"#, user_id),
    ] {
        sqlx::query(sql).bind(id).execute(&mut *tx).await?;
    }
    tx.commit().await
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
    unsafe { std::env::set_var("RAKAZO_STORE", "postgres") };
    let pool = PgPoolOptions::new()
        .connect(&database_url)
        .await
        .expect("connect test database");
    rakazo_db::migrate::migrate_all(&pool)
        .await
        .expect("migrate test database");
    let app = live_router(AppState::new(Some(database_url)));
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
    let org_id = format!("pg-guard-{run}");
    let space_id = format!("space_{user_id}");

    let result = async {
        seed_paused_space(&pool, &org_id, &space_id, user_id).await?;
        let session = Some((cookie.as_str(), space_id.as_str()));
        let blocked = post(&app, "/rpc/memory/list", session, "{".to_owned()).await;
        let navigation = post(
            &app,
            "/rpc/spaces/list",
            session,
            r#"{"json":{}}"#.to_owned(),
        )
        .await;
        Ok::<_, sqlx::Error>((blocked, navigation))
    }
    .await;
    cleanup(&pool, &org_id, &space_id, user_id)
        .await
        .expect("remove guard test rows");
    let (blocked, navigation) = result.expect("seed paused test space");
    assert_eq!(blocked.status(), StatusCode::FORBIDDEN);
    let error: Value =
        serde_json::from_slice(&to_bytes(blocked.into_body(), 4096).await.unwrap()).unwrap();
    assert_eq!(error["json"]["code"], "SPACE_PAUSED");
    assert_eq!(error["json"]["status"], 403);
    assert_eq!(navigation.status(), StatusCode::OK);
}
