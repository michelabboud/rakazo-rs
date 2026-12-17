use std::process::Command;

use axum::response::IntoResponse;
use axum::{Extension, Router, body::Body, http::Request, routing::post};
use serde_json::{Value, json};
use tower::ServiceExt;

use crate::{
    app::{AppState, try_live_router},
    auth_guard::ActorContext,
    rpc::{RpcError, error_response},
};

const LAB_PATH: &str = "/rpc/test/lab";
const LAB_TEST_PROCESS: &str = "RAKAZO_PG_LABS_TEST_PROCESS";

pub(in crate::app) fn probe_router() -> Router {
    Router::new().route(
        LAB_PATH,
        post(async |Extension(ctx): Extension<ActorContext>| {
            if ctx.lab_enabled("board") {
                axum::Json(json!({"json": {"ok": true}})).into_response()
            } else {
                error_response(RpcError {
                    status: 404,
                    code: "NOT_FOUND",
                    message: "Not Found".into(),
                })
            }
        }),
    )
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn postgres_labs_reach_the_served_router() {
    let url = std::env::var("TEST_DATABASE_URL").expect("requires TEST_DATABASE_URL");
    assert!(!url.trim().is_empty(), "requires TEST_DATABASE_URL");
    if std::env::var(LAB_TEST_PROCESS).is_err() {
        let thread = std::thread::current();
        let status = Command::new(std::env::current_exe().expect("test executable"))
            .args(["--ignored", "--exact", thread.name().expect("test name")])
            .env(LAB_TEST_PROCESS, "1")
            .env("RAKAZO_STORE", "postgres")
            .env("NODE_ENV", "test")
            .env("SIGNUPS_ENABLED", "true")
            .env("TICKET_BOARD_ENABLED", "false")
            .env_remove("SIGNUP_ALLOWLIST")
            .env_remove("BETTER_AUTH_SECRET")
            .status()
            .expect("run isolated labs test");
        assert!(status.success(), "served labs test failed");
        return;
    }

    crate::pg_test_schema::with_schema(async |pool| {
        let app = try_live_router(AppState {
            database_url: Some(url.trim().to_owned()),
            pool: Some(pool.clone()),
        })
        .expect("build served PostgreSQL router");
        let path = "/api/auth/sign-up/email";
        let signup = post_json(
            &app,
            path,
            None,
            json!({"name": "Lab member", "email": "lab@example.com", "password": "correct horse battery"}),
            200,
        )
        .await;
        let no_lab = post_json(
            &app,
            path,
            None,
            json!({"name": "Regular member", "email": "regular@example.com", "password": "correct horse battery"}),
            200,
        )
        .await;
        let user_id = signup["user"]["id"].as_str().expect("account id");
        sqlx::query(r#"UPDATE "user" SET labs = ARRAY[NULL, 'unknown', 'board']::text[] WHERE id = $1"#)
            .bind(user_id)
            .execute(&pool)
            .await
            .expect("give one account the board lab");

        let token = signup["token"].as_str().expect("lab member session");
        let cookie = format!("better-auth.session_token={token}");
        let bearer = format!("Bearer {token}");
        let no_lab_token = no_lab["token"].as_str().expect("regular member session");
        let no_lab_cookie = format!("better-auth.session_token={no_lab_token}");
        let no_lab_bearer = format!("Bearer {no_lab_token}");
        for (name, value, status) in [
            ("cookie", &cookie, 200),
            ("authorization", &bearer, 200),
            ("cookie", &no_lab_cookie, 404),
            ("authorization", &no_lab_bearer, 404),
        ] {
            post_json(&app, LAB_PATH, Some((name, value)), Value::Null, status).await;
        }

        let issued = post_json(
            &app,
            "/rpc/apiKeys/create",
            Some(("cookie", &cookie)),
            json!({"json": {"name": "Lab check"}}),
            200,
        )
        .await;
        let key = issued["json"]["key"].as_str().expect("issued key");
        let key_bearer = format!("Bearer {key}");
        let public = app
            .clone()
            .oneshot(Request::get("/api/v1/models").header("x-api-key", key).body(Body::empty()).unwrap())
            .await
            .expect("authenticate public API key");
        assert_eq!(public.status(), 200);
        post_json(&app, LAB_PATH, Some(("authorization", &key_bearer)), Value::Null, 401).await;

        sqlx::query(r#"UPDATE "user" SET labs = ARRAY['unknown']::text[] WHERE id = $1"#)
            .bind(user_id)
            .execute(&pool)
            .await
            .expect("revoke the lab on the same session");
        post_json(&app, LAB_PATH, Some(("cookie", &cookie)), Value::Null, 404).await;
    })
    .await;
}

async fn post_json(
    app: &Router,
    path: &str,
    header: Option<(&str, &str)>,
    input: Value,
    status: u16,
) -> Value {
    let mut request = Request::post(path).header("content-type", "application/json");
    if let Some((name, value)) = header {
        request = request.header(name, value);
    }
    let response = app
        .clone()
        .oneshot(
            request
                .body(Body::from(input.to_string()))
                .expect("test request"),
        )
        .await
        .expect("served response");
    assert_eq!(response.status().as_u16(), status, "{path}");
    let body = axum::body::to_bytes(response.into_body(), 64 * 1024)
        .await
        .expect("response body");
    serde_json::from_slice(&body).expect("JSON response")
}
