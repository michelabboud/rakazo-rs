#![allow(dead_code, clippy::too_many_arguments, clippy::redundant_closure)]

//! TOOL-60 gated PG acceptance: the desktop host-choice route and
//! the old `/api/desktop-settings/rpc/*` refusal (ports of
//! `local-settings.test.ts` and `local-settings.postgres.test.ts`).

use axum::body::Body;
use axum::http::{HeaderValue, Method, Request, StatusCode};
use serde_json::{Value, json};
use sqlx::PgPool;
use tower::ServiceExt;

use rakazo_api::local_computer_host::{
    LOCAL_COMPUTER_HOST_PATH, LOCAL_SETTINGS_TOKEN_HEADER, LocalComputerHostState,
    clear_unavailable_host_choice, refusal_router, router_with_state,
    valid_local_settings_token,
};

#[path = "../src/pg_test_schema.rs"]
mod pg_test_schema;

const TOKEN: &str = "abababababababababababababababababababababababababababababababab";

async fn with_database<F, Fut>(exercise: F)
where
    F: FnOnce(PgPool) -> Fut + Send + 'static,
    Fut: std::future::Future<Output = ()> + Send + 'static,
{
    let _ = std::env::var("TEST_DATABASE_URL")
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
        .expect("TEST_DATABASE_URL must be set and non-empty to run this test");
    pg_test_schema::with_schema(move |pool| exercise(pool)).await;
}

fn host_app(pool: &PgPool, token: Option<String>, provider: &str) -> axum::Router {
    router_with_state(LocalComputerHostState::with(
        pool.clone(),
        token,
        provider,
    ))
    .merge(refusal_router())
}

async fn request(
    app: &axum::Router,
    method: Method,
    uri: &str,
    supplied_token: Option<&str>,
    body: &str,
) -> (StatusCode, Value, Option<HeaderValue>) {
    let mut builder = Request::builder()
        .method(method)
        .uri(uri)
        .header("content-type", "application/json")
        .header("cookie", "session=fake");
    if let Some(token) = supplied_token {
        builder = builder.header(LOCAL_SETTINGS_TOKEN_HEADER, token);
    }
    let response = app
        .clone()
        .oneshot(
            builder
                .body(Body::from(body.to_owned()))
                .expect("request builds"),
        )
        .await
        .expect("router responds");
    let status = response.status();
    let cache_control = response.headers().get("cache-control").cloned();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("read body");
    let value: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    (status, value, cache_control)
}

async fn saved_host(pool: &PgPool) -> Option<Option<String>> {
    sqlx::query("SELECT \"computerHost\" FROM \"deployment_settings\" WHERE \"id\" = 'default'")
        .fetch_optional(pool)
        .await
        .expect("read host choice")
        .map(|row| {
            use sqlx::Row;
            row.try_get("computerHost").expect("computerHost column")
        })
}

async fn set_host(pool: &PgPool, host: Option<&str>) {
    sqlx::query(
        r#"INSERT INTO "deployment_settings" ("id", "computerHost", "createdAt", "updatedAt")
           VALUES ('default', $1, now(), now())
           ON CONFLICT ("id") DO UPDATE SET "computerHost" = EXCLUDED."computerHost", "updatedAt" = now()"#,
    )
    .bind(host)
    .execute(pool)
    .await
    .expect("seed host choice");
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn host_choice_route_and_refusal() {
    // TS `validLocalSettingsToken` pins.
    assert!(!valid_local_settings_token(None, Some(TOKEN)));
    assert!(!valid_local_settings_token(Some(TOKEN), None));
    assert!(valid_local_settings_token(Some(TOKEN), Some(TOKEN)));
    assert!(!valid_local_settings_token(
        Some(TOKEN),
        Some(&"cd".repeat(32))
    ));
    assert!(!valid_local_settings_token(
        Some(TOKEN),
        Some(&TOKEN.to_uppercase())
    ));

    with_database(|pool| async move {
        let app = host_app(&pool, Some(TOKEN.to_owned()), "docker");

        // Session cookies never authorize the route; without the
        // private native token everything is 401 (plan trap: no
        // configured token answers 401, never 200).
        let refused_tokens: Vec<Option<String>> = vec![
            None,
            Some(String::new()),
            Some("cd".repeat(32)),
            Some(format!("{TOKEN}x")),
        ];
        for supplied in refused_tokens.iter().map(|t| t.as_deref()) {
            let (status, body, cache) = request(
                &app,
                Method::POST,
                LOCAL_COMPUTER_HOST_PATH,
                supplied,
                "{\"computerHost\":\"this-mac\"}",
            )
            .await;
            let label = supplied.unwrap_or("<none>");
            assert_eq!(status, StatusCode::UNAUTHORIZED, "token: {label}");
            assert_eq!(
                body,
                json!({ "error": "Local settings are unavailable" }),
                "token: {label}"
            );
            assert_eq!(
                cache.as_ref().and_then(|v| v.to_str().ok()),
                Some("no-store"),
                "token: {label}"
            );
        }
        assert_eq!(saved_host(&pool).await.flatten(), None);

        // No token configured at all: still 401.
        let no_token = host_app(&pool, None, "docker");
        let (status, _, _) = request(
            &no_token,
            Method::POST,
            LOCAL_COMPUTER_HOST_PATH,
            Some(TOKEN),
            "{\"computerHost\":\"this-mac\"}",
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);

        // The native token saves the bounded choice.
        let (status, body, cache) = request(
            &app,
            Method::POST,
            LOCAL_COMPUTER_HOST_PATH,
            Some(TOKEN),
            "{\"computerHost\":\"this-mac\"}",
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body, json!({ "ok": true }));
        assert_eq!(cache.as_ref().and_then(|v| v.to_str().ok()), Some("no-store"));
        assert_eq!(
            saved_host(&pool).await.flatten().as_deref(),
            Some("this-mac")
        );

        // Only docker / this-mac, only parseable JSON.
        for body_text in ["null", "{", "{}", "{\"computerHost\":\"remote\"}"] {
            let (status, body, _) = request(
                &app,
                Method::POST,
                LOCAL_COMPUTER_HOST_PATH,
                Some(TOKEN),
                body_text,
            )
            .await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "body: {body_text}");
            assert_eq!(body, json!({ "error": "Invalid computer host" }));
        }

        // Over 1,024 bytes is 413 before parsing.
        let (status, body, _) = request(
            &app,
            Method::POST,
            LOCAL_COMPUTER_HOST_PATH,
            Some(TOKEN),
            &"x".repeat(1025),
        )
        .await;
        assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE);
        assert_eq!(body, json!({ "error": "Request too large" }));

        // A provider that offers no host computer refuses (403);
        // local-vm offers one.
        let e2b = host_app(&pool, Some(TOKEN.to_owned()), "e2b");
        let (status, body, _) = request(
            &e2b,
            Method::POST,
            LOCAL_COMPUTER_HOST_PATH,
            Some(TOKEN),
            "{\"computerHost\":\"this-mac\"}",
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert_eq!(body, json!({ "error": "Unavailable" }));

        let local_vm = host_app(&pool, Some(TOKEN.to_owned()), "local-vm");
        let (status, _, _) = request(
            &local_vm,
            Method::POST,
            LOCAL_COMPUTER_HOST_PATH,
            Some(TOKEN),
            "{\"computerHost\":\"docker\"}",
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(saved_host(&pool).await.flatten().as_deref(), Some("docker"));

        // Old native clients fail closed on every rpc procedure,
        // even with the native token.
        for procedure in ["me", "models/list", "models/connect", "updater/apply"] {
            for method in [Method::POST, Method::GET] {
                let (status, body, _) = request(
                    &app,
                    method.clone(),
                    &format!("/api/desktop-settings/rpc/{procedure}"),
                    Some(TOKEN),
                    "{}",
                )
                .await;
                assert_eq!(status, StatusCode::FORBIDDEN, "{method} {procedure}");
                assert_eq!(body, json!({ "error": "Unavailable" }));
            }
        }
        assert_eq!(saved_host(&pool).await.flatten().as_deref(), Some("docker"));

        // Startup clear: only under a provider that cannot offer.
        set_host(&pool, Some("this-mac")).await;
        clear_unavailable_host_choice(&pool, "docker")
            .await
            .expect("clear under docker");
        assert_eq!(
            saved_host(&pool).await.flatten().as_deref(),
            Some("this-mac"),
            "docker offers a host computer: the saved choice stays"
        );
        clear_unavailable_host_choice(&pool, "e2b")
            .await
            .expect("clear under e2b");
        assert_eq!(saved_host(&pool).await.flatten(), None);
    })
    .await;
}
