#![allow(dead_code, clippy::too_many_arguments)]

//! PAG-9 acceptance: installed page apps over Postgres —
//! install (approval, cap incl. concurrent installs, the
//! unused job), the token guard (forms, deactivation,
//! membership, pause, both rate limits, last-used stamp),
//! the view/picture/state/abilities routes, the changes
//! stream, the unused-job delete, and the session-ending
//! functions (X1).

use std::collections::HashMap;
use std::time::Duration;

use axum::body::Body;
use axum::http::{HeaderMap, HeaderValue, Request, StatusCode};
use futures_util::{StreamExt, future::join_all};
use serde_json::{Value, json};
use sqlx::PgPool;
use tower::ServiceExt;

use rakazo_api::artifact_storage::LocalArtifactStorage;
use rakazo_api::auth_guard::{ActorContext, ActorResolver, SignedInGuard};
use rakazo_api::pages_pg::PagesPgState;
use rakazo_api::pages_pg::app_routes;
use rakazo_api::rpc_pages_pg::router_with_guard;
use rakazo_contracts::ids::Actor;

#[path = "../src/pg_test_schema.rs"]
mod pg_test_schema;

const OWNER_TOKEN: &str = "owner-token";
const OTHER_TOKEN: &str = "other-token";
const AUTH_SECRET: &str = "test-secret-for-pg-tests-only-0123456789";
const WEB_ORIGIN: &str = "https://app.example.test";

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
            .map(|d| (d.as_nanos() % 1_000_000_000) as u64)
            .unwrap_or(0)
    )
}

struct Fx {
    user: String,
    other: String,
    space: String,
    space2: String,
    org: String,
    page: String,
    page2: String,
    foreign_page: String,
    other_space_page: String,
    image_id: String,
    image_key: String,
    artifact_root: String,
}

async fn add_user(pool: &PgPool, user: &str) {
    sqlx::query(
        r#"INSERT INTO "user" (id, email, name, "emailVerified", "createdAt", "updatedAt")
           VALUES ($1, $2, $1, true, now(), now())"#,
    )
    .bind(user)
    .bind(format!("{user}@example.test"))
    .execute(pool)
    .await
    .unwrap();
}

async fn seed(pool: &PgPool, tag: &str) -> Fx {
    let run = nonce();
    let fx = Fx {
        user: format!("user_{tag}_{run}"),
        other: format!("other_{tag}_{run}"),
        space: format!("space_{tag}_{run}"),
        space2: format!("space2_{tag}_{run}"),
        org: format!("org_{tag}_{run}"),
        page: format!("page_{tag}_{run}"),
        page2: format!("page2_{tag}_{run}"),
        foreign_page: format!("fpage_{tag}_{run}"),
        other_space_page: format!("ospace_{tag}_{run}"),
        image_id: format!("img_{tag}_{run}"),
        image_key: format!("imgkey_{tag}_{run}"),
        artifact_root: std::env::temp_dir()
            .join(format!("rakazo_pg_page_apps_{tag}_{run}"))
            .to_string_lossy()
            .into_owned(),
    };
    sqlx::query(r#"INSERT INTO "organization" (id, slug, name, "createdAt") VALUES ($1, $1, $1, now())"#)
        .bind(&fx.org)
        .execute(pool)
        .await
        .unwrap();
    for space in [&fx.space, &fx.space2] {
        sqlx::query(r#"INSERT INTO spaces (id, "organizationId", name) VALUES ($1, $2, 'S')"#)
            .bind(space)
            .bind(&fx.org)
            .execute(pool)
            .await
            .unwrap();
    }
    add_user(pool, &fx.user).await;
    add_user(pool, &fx.other).await;
    for user in [&fx.user, &fx.other] {
        sqlx::query(r#"INSERT INTO "member" (id, "organizationId", "userId", role, "createdAt") VALUES ($1, $2, $3, 'member', now())"#)
            .bind(format!("member_{user}"))
            .bind(&fx.org)
            .bind(user)
            .execute(pool)
            .await
            .unwrap();
        sqlx::query(
            r#"INSERT INTO space_members (id, "spaceId", "organizationId", "userId", role, "createdAt")
               VALUES ($1, $2, $3, $4, 'member', now())"#,
        )
        .bind(format!("sm_{user}"))
        .bind(&fx.space)
        .bind(&fx.org)
        .bind(user)
        .execute(pool)
        .await
        .unwrap();
    }
    // The owned page uses only `notify`; its version's
    // images map names the seeded picture.
    sqlx::query(
        r#"INSERT INTO pages (id, "spaceId", "userId", title, "currentVersion", "createdAt", "updatedAt")
           VALUES ($1, $2, $3, 'App Page', 1, now(), now())"#,
    )
    .bind(&fx.page)
    .bind(&fx.space)
    .bind(&fx.user)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        r#"INSERT INTO page_versions (id, "pageId", version, title, source, code, images, abilities)
           VALUES ($1, $2, 1, 'App Page', 'code', 'code', $3::jsonb, ARRAY['notify'])"#,
    )
    .bind(format!("ver_{}", fx.page))
    .bind(&fx.page)
    .bind(json!({ "hero": fx.image_id }).to_string())
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        r#"INSERT INTO pages (id, "spaceId", "userId", title, "currentVersion", "createdAt", "updatedAt")
           VALUES ($1, $2, $3, 'Second Page', 1, now(), now())"#,
    )
    .bind(&fx.page2)
    .bind(&fx.space)
    .bind(&fx.user)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        r#"INSERT INTO page_versions (id, "pageId", version, title, source, code, images, abilities)
           VALUES ($1, $2, 1, 'Second Page', 'code', 'code', '{}'::jsonb, ARRAY['ask','notify'])"#,
    )
    .bind(format!("ver_{}", fx.page2))
    .bind(&fx.page2)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        r#"INSERT INTO pages (id, "spaceId", "userId", title, "currentVersion", "createdAt", "updatedAt")
           VALUES ($1, $2, $3, 'Foreign Page', 1, now(), now())"#,
    )
    .bind(&fx.foreign_page)
    .bind(&fx.space)
    .bind(&fx.other)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        r#"INSERT INTO pages (id, "spaceId", "userId", title, "currentVersion", "createdAt", "updatedAt")
           VALUES ($1, $2, $3, 'Elsewhere Page', 1, now(), now())"#,
    )
    .bind(&fx.other_space_page)
    .bind(&fx.space2)
    .bind(&fx.user)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        r#"INSERT INTO page_images (id, "pageId", "spaceId", hash, "mimeType", width, height, size, "storageKey", "createdAt")
           VALUES ($1, $2, $3, 'hash1', 'image/png', 2, 2, 3, $4, now())"#,
    )
    .bind(&fx.image_id)
    .bind(&fx.page)
    .bind(&fx.space)
    .bind(&fx.image_key)
    .execute(pool)
    .await
    .unwrap();
    let dir = std::path::Path::new(&fx.artifact_root)
        .join("artifacts")
        .join(&fx.space);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join(&fx.image_key), b"png").unwrap();
    fx
}

fn actor(user: &str, space: &str, email: &str) -> Actor {
    Actor {
        user_id: rakazo_contracts::ids::Id::new(user.to_owned()).unwrap(),
        space_id: rakazo_contracts::ids::Id::new(space.to_owned()).unwrap(),
        email: email.to_owned(),
        is_deployment_owner: false,
    }
}

fn state(pool: &PgPool, fx: &Fx) -> PagesPgState {
    let mut state = PagesPgState::new(pool.clone(), Some(AUTH_SECRET.to_owned()), WEB_ORIGIN.to_owned());
    state.artifacts = LocalArtifactStorage::new(std::path::PathBuf::from(&fx.artifact_root));
    state.keyring = None;
    state.heartbeat = Duration::from_millis(60);
    state
}

fn mount(pool: &PgPool, fx: &Fx) -> axum::Router {
    let mut tokens = HashMap::new();
    for (token, who, session) in [
        (OWNER_TOKEN, actor(&fx.user, &fx.space, "owner@example.test"), "session_1"),
        (OTHER_TOKEN, actor(&fx.other, &fx.space, "other@example.test"), "session_other"),
    ] {
        tokens.insert(
            token.to_owned(),
            ActorContext {
                actor: who,
                session_id: Some(session.into()),
                space_paused: Some(false),
                user_labs: vec![],
                browser_session_cookie: None,
                native_session_id: None,
            },
        );
    }
    let guard = SignedInGuard::new(ActorResolver::static_map(tokens));
    router_with_guard(state(pool, fx), guard).merge(app_routes::router(state(pool, fx)))
}

async fn call(
    app: &axum::Router,
    method: &str,
    uri: &str,
    headers: &HeaderMap,
    body: Option<Value>,
) -> (StatusCode, HeaderMap, Value) {
    let mut request = Request::builder().method(method).uri(uri);
    for (name, value) in headers {
        request = request.header(name, value);
    }
    let request = request
        .body(Body::from(body.map(|value| value.to_string()).unwrap_or_default()))
        .expect("request builds");
    let response = app.clone().oneshot(request).await.expect("router responds");
    let status = response.status();
    let response_headers = response.headers().clone();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("read body");
    let value: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    (status, response_headers, value)
}

fn auth(token: &str) -> HeaderMap {
    let mut headers = HeaderMap::new();
    headers.insert(
        "authorization",
        HeaderValue::from_str(&format!("Bearer {token}")).unwrap(),
    );
    headers
}

fn session_auth(token: &str) -> HeaderMap {
    let mut headers = HeaderMap::new();
    headers.insert(
        "authorization",
        HeaderValue::from_str(&format!("Bearer {token}")).unwrap(),
    );
    headers.insert("content-type", HeaderValue::from_static("application/json"));
    headers
}

/// Install through the procedure; returns (status, body).
async fn install(app: &axum::Router, page: &str, abilities: Value) -> (StatusCode, Value) {
    let (status, _, body) = call(
        app,
        "POST",
        "/rpc/pageApps/install",
        &session_auth(OWNER_TOKEN),
        Some(json!({ "json": { "pageId": page, "abilities": abilities } })),
    )
    .await;
    (status, body)
}

/// Install and hand back the token.
async fn install_token(app: &axum::Router, page: &str, abilities: Value) -> String {
    let (status, body) = install(app, page, abilities).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    body["json"]["token"].as_str().expect("token").to_owned()
}

/// Install, restart (fresh mount), and view; the row holds
/// only the hash, the job is queued, approval drops the
/// unused ability, and a stranger's or cross-space page
/// installs nothing.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_page_apps_install_cases() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "inst").await;
        let app = mount(&pool, &fx);

        let (status, headers, body) = call(
            &app,
            "POST",
            "/rpc/pageApps/install",
            &session_auth(OWNER_TOKEN),
            Some(json!({ "json": { "pageId": fx.page, "abilities": ["ask", "notify"] } })),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(headers["cache-control"], "no-store");
        let token = body["json"]["token"].as_str().expect("token").to_owned();
        assert!(token.starts_with("rkpa_"), "{token}");
        assert_eq!(token.len(), 48);
        let app_id = body["json"]["appId"].as_str().expect("appId").to_owned();
        assert_eq!(body["json"]["title"], "App Page");

        let (hash, stored_abilities, session_id): (String, Vec<String>, Option<String>) =
            sqlx::query_as(
                "SELECT \"tokenHash\", abilities, \"sessionId\" FROM page_apps WHERE id = $1",
            )
            .bind(&app_id)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(hash, rakazo_auth::hash_session_token(&token));
        assert_ne!(hash, token);
        assert_eq!(stored_abilities, vec!["notify".to_owned()]);
        assert_eq!(session_id.as_deref(), Some("session_1"));

        let (job_name, payload_app, replace_key, delay_secs): (String, String, String, f64) =
            sqlx::query_as(
                "SELECT task, (payload->>'appId'), key, \
                        EXTRACT(EPOCH FROM (run_at - created_at))::float8 \
                 FROM rakazo_jobs WHERE key = $1",
            )
            .bind(format!("page-app-unused:{app_id}"))
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(job_name, "page.app-unused");
        assert_eq!(payload_app, app_id);
        assert_eq!(replace_key, format!("page-app-unused:{app_id}"));
        assert!(delay_secs > 3500.0 && delay_secs <= 3601.0, "{delay_secs}");

        // Restart: a fresh mount views with the same token.
        let app2 = mount(&pool, &fx);
        let (status, headers, body) =
            call(&app2, "GET", "/api/v1/page-app", &auth(&token), None).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(headers["cache-control"], "no-store");
        assert_eq!(headers["referrer-policy"], "no-referrer");
        assert_eq!(body["appId"], app_id);
        assert_eq!(body["approved"], json!(["notify"]));
        assert_eq!(body["page"]["id"], fx.page);
        assert_eq!(body["page"]["title"], "App Page");

        // Refusals install nothing and queue nothing.
        let before: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM page_apps")
            .fetch_one(&pool)
            .await
            .unwrap();
        for page in [&fx.foreign_page, &fx.other_space_page] {
            let (status, body) = install(&app, page, json!(["ask"])).await;
            assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
        }
        let (status, _, body) =
            call(&app, "POST", "/rpc/pageApps/install", &session_auth(OTHER_TOKEN), Some(json!({ "json": { "pageId": fx.page, "abilities": ["ask"] } }))).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
        let after: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM page_apps")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(after, before);
    })
    .await;
}

/// The cap: a 51st install conflicts, and ten installs at
/// once from 45 present land exactly at 50 (the user-row
/// lock serializes them).
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_page_apps_cap_cases() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "cap").await;
        let app = mount(&pool, &fx);
        let seed_app = |pool: PgPool, user: String, space: String, i: i32| async move {
            sqlx::query(
                r#"INSERT INTO page_apps (id, "pageId", "userId", "spaceId", "tokenHash", abilities)
                   VALUES ($1, $2, $3, $4, $5, ARRAY[]::text[])"#,
            )
            .bind(format!("seed_{i}_{user}"))
            .bind(format!("seedpage_{i}"))
            .bind(&user)
            .bind(&space)
            .bind(format!("hash_{i}"))
            .execute(&pool)
            .await
            .unwrap();
        };
        // pageId carries a FK to pages, so the filler apps
        // point at real filler pages; only the count matters.
        for i in 0..45 {
            sqlx::query(
                r#"INSERT INTO pages (id, "spaceId", "userId", title, "createdAt", "updatedAt")
                   VALUES ($1, $2, $3, 'Cap Filler', now(), now())"#,
            )
            .bind(format!("seedpage_{i}"))
            .bind(&fx.space)
            .bind(&fx.user)
            .execute(&pool)
            .await
            .unwrap();
            seed_app(pool.clone(), fx.user.clone(), fx.space.clone(), i).await;
        }
        let owned = mount(&pool, &fx);
        let _ = owned;
        let calls: Vec<_> = (0..10)
            .map(|_| {
                let app = app.clone();
                let page = fx.page.clone();
                async move { install(&app, &page, json!(["notify"])).await }
            })
            .collect();
        let results = join_all(calls).await;
        let oks = results.iter().filter(|(status, _)| *status == StatusCode::OK).count();
        let conflicts = results
            .iter()
            .filter(|(status, body)| {
                *status == StatusCode::CONFLICT && body["code"] == "TOO_MANY_PAGE_APPS"
            })
            .count();
        assert_eq!(oks + conflicts, 10, "{results:?}");
        assert_eq!(oks, 5, "{results:?}");
        let total: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM page_apps WHERE \"userId\" = $1")
                .bind(&fx.user)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(total, 50);
        let (status, body) = install(&app, &fx.page, json!(["notify"])).await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        assert_eq!(body["message"], "You can install up to 50 page apps");
    })
    .await;
}

/// The token guard's refusals: forms, deactivation,
/// membership, and pause — one 401 body for every token
/// failure.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_page_apps_guard_cases() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "guard").await;
        let app = mount(&pool, &fx);
        let token = install_token(&app, &fx.page, json!(["notify"])).await;

        let unauthorized = json!({ "error": "Unauthorized" });
        let cases: Vec<HeaderMap> = vec![
            HeaderMap::new(),
            {
                let mut h = HeaderMap::new();
                h.insert("cookie", HeaderValue::from_str(&format!("session={token}")).unwrap());
                h
            },
            auth(&format!("bearer {token}")), // scheme is case-sensitive here: rebuild below
            {
                let mut h = HeaderMap::new();
                h.insert(
                    "authorization",
                    HeaderValue::from_str(&format!("Bearer {token} extra")).unwrap(),
                );
                h
            },
            auth(&format!("rkpa_{}", "a".repeat(37))), // 42 chars total
            auth(&format!("rkpa_{}", "a".repeat(43))), // right form, unknown
        ];
        // Case 3 is the lowercase scheme; auth() adds "Bearer ", so fix it.
        let mut cases = cases;
        cases[2] = {
            let mut h = HeaderMap::new();
            h.insert(
                "authorization",
                HeaderValue::from_str(&format!("bearer {token}")).unwrap(),
            );
            h
        };
        for headers in &cases {
            let (status, _, body) = call(&app, "GET", "/api/v1/page-app", headers, None).await;
            assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");
            assert_eq!(body, unauthorized);
        }

        // Deactivated owner.
        sqlx::query("UPDATE \"user\" SET \"deactivatedAt\" = now() WHERE id = $1")
            .bind(&fx.user)
            .execute(&pool)
            .await
            .unwrap();
        let (status, _, body) = call(&app, "GET", "/api/v1/page-app", &auth(&token), None).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");
        sqlx::query("UPDATE \"user\" SET \"deactivatedAt\" = NULL WHERE id = $1")
            .bind(&fx.user)
            .execute(&pool)
            .await
            .unwrap();

        // Owner no longer a member of the app's space.
        sqlx::query("DELETE FROM space_members WHERE \"userId\" = $1 AND \"spaceId\" = $2")
            .bind(&fx.user)
            .bind(&fx.space)
            .execute(&pool)
            .await
            .unwrap();
        let (status, _, body) = call(&app, "GET", "/api/v1/page-app", &auth(&token), None).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");
        sqlx::query(
            r#"INSERT INTO space_members (id, "spaceId", "organizationId", "userId", role, "createdAt")
               VALUES ($1, $2, $3, $4, 'member', now())"#,
        )
        .bind(format!("sm_restore_{}", fx.user))
        .bind(&fx.space)
        .bind(&fx.org)
        .bind(&fx.user)
        .execute(&pool)
        .await
        .unwrap();

        // Paused space answers the pause, not the handler.
        sqlx::query("UPDATE spaces SET \"pausedAt\" = now() WHERE id = $1")
            .bind(&fx.space)
            .execute(&pool)
            .await
            .unwrap();
        let (status, _, body) = call(&app, "GET", "/api/v1/page-app", &auth(&token), None).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
        assert_eq!(body, json!({ "error": "This space is paused", "code": "SPACE_PAUSED" }));

        // The token opens nothing else: the guarded mount
        // refuses it as a session.
        let (status, _, _) = call(
            &app,
            "POST",
            "/rpc/pages/list",
            &session_auth(&token),
            Some(json!({ "json": {} })),
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);

        // Remove: own app goes, the answer is ok either way.
        let (status, _, body) = call(
            &app,
            "POST",
            "/rpc/pageApps/remove",
            &session_auth(OWNER_TOKEN),
            Some(json!({ "json": { "appId": "app_nope" } })),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["json"]["ok"], true);
        let app_id: String =
            sqlx::query_scalar("SELECT id FROM page_apps WHERE \"userId\" = $1")
                .bind(&fx.user)
                .fetch_one(&pool)
                .await
                .unwrap();
        let (status, _, body) = call(
            &app,
            "POST",
            "/rpc/pageApps/remove",
            &session_auth(OWNER_TOKEN),
            Some(json!({ "json": { "appId": app_id } })),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let (status, _, body) = call(&app, "GET", "/api/v1/page-app", &auth(&token), None).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");
    })
    .await;
}

/// The rate limits and the last-used stamp: 601st app
/// request and 1,201st address request (with wrong tokens)
/// answer 429; the stamp moves on first use and again
/// after an hour, not between.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_page_apps_limit_cases() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "limit").await;
        let app = mount(&pool, &fx);
        let token = install_token(&app, &fx.page, json!(["notify"])).await;
        let app_id: String =
            sqlx::query_scalar("SELECT id FROM page_apps WHERE \"userId\" = $1")
                .bind(&fx.user)
                .fetch_one(&pool)
                .await
                .unwrap();

        let (status, _, _) = call(&app, "GET", "/api/v1/page-app", &auth(&token), None).await;
        assert_eq!(status, StatusCode::OK);
        let first_stamp: Option<chrono::NaiveDateTime> =
            sqlx::query_scalar("SELECT \"lastUsedAt\" FROM page_apps WHERE id = $1")
                .bind(&app_id)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert!(first_stamp.is_some());
        let (status, _, _) = call(&app, "GET", "/api/v1/page-app", &auth(&token), None).await;
        assert_eq!(status, StatusCode::OK);
        let second_stamp: Option<chrono::NaiveDateTime> =
            sqlx::query_scalar("SELECT \"lastUsedAt\" FROM page_apps WHERE id = $1")
                .bind(&app_id)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(first_stamp, second_stamp, "stamp holds inside the hour");

        sqlx::query("UPDATE page_apps SET \"lastUsedAt\" = now() - interval '61 minutes' WHERE id = $1")
            .bind(&app_id)
            .execute(&pool)
            .await
            .unwrap();
        let (status, _, _) = call(&app, "GET", "/api/v1/page-app", &auth(&token), None).await;
        assert_eq!(status, StatusCode::OK);
        let bumped: Option<chrono::NaiveDateTime> =
            sqlx::query_scalar("SELECT \"lastUsedAt\" FROM page_apps WHERE id = $1")
                .bind(&app_id)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert!(bumped > first_stamp, "stamp moves after the hour");

        // App limit: 600 pass in the window, the 601st 429s.
        // (Two views already spent in this mount's window.)
        let mut last = StatusCode::OK;
        for _ in 0..600 {
            let (status, headers, _) = call(&app, "GET", "/api/v1/page-app", &auth(&token), None).await;
            last = status;
            if status == StatusCode::TOO_MANY_REQUESTS {
                assert_eq!(headers["retry-after"], "60");
                break;
            }
        }
        assert_eq!(last, StatusCode::TOO_MANY_REQUESTS);

        // Address limit on a fresh mount (fresh counters):
        // wrong tokens never reach the database answer.
        let fresh = mount(&pool, &fx);
        let bogus = auth(&format!("rkpa_{}", "b".repeat(43)));
        let mut last = StatusCode::UNAUTHORIZED;
        for _ in 0..1201 {
            let (status, headers, body) = call(&fresh, "GET", "/api/v1/page-app", &bogus, None).await;
            last = status;
            if status == StatusCode::TOO_MANY_REQUESTS {
                assert_eq!(headers["retry-after"], "60");
                assert_eq!(body, json!({ "error": "Too many requests" }));
                break;
            }
        }
        assert_eq!(last, StatusCode::TOO_MANY_REQUESTS);
    })
    .await;
}

/// The picture and state routes: current and old versions,
/// a non-numeric version falling back to current, foreign
/// and missing pictures 404; state saves merge and read
/// back through the owner's row, bad bodies 400.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_page_apps_media_state_cases() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "media").await;
        let app = mount(&pool, &fx);
        let token = install_token(&app, &fx.page, json!(["notify"])).await;

        let uri = format!("/api/v1/page-app/images/{}", fx.image_id);
        let (status, _, body) =
            call(&app, "GET", &uri, &auth(&token), None).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["src"], "data:image/png;base64,cG5n");
        let (status, _, _) = call(&app, "GET", &format!("{uri}?version=1"), &auth(&token), None).await;
        assert_eq!(status, StatusCode::OK);
        let (status, _, _) = call(&app, "GET", &format!("{uri}?version=abc"), &auth(&token), None).await;
        assert_eq!(status, StatusCode::OK);
        let (status, _, body) =
            call(&app, "GET", &format!("{uri}?version=99"), &auth(&token), None).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
        let (status, _, _) =
            call(&app, "GET", "/api/v1/page-app/images/img_nope", &auth(&token), None).await;
        assert_eq!(status, StatusCode::NOT_FOUND);

        // State: save, merge, read back from the row.
        let (status, _, body) = call(
            &app,
            "PUT",
            "/api/v1/page-app/state",
            &auth(&token),
            Some(json!({ "values": { "tab": "one", "n": 1 } })),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["ok"], true);
        let (status, _, body) = call(
            &app,
            "PUT",
            "/api/v1/page-app/state",
            &auth(&token),
            Some(json!({ "values": { "n": 2, "deep": { "a": [1, 2] } } })),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let saved = rakazo_db::pages::state::read_reader_state(&pool, &fx.page, &fx.user)
            .await
            .unwrap();
        assert_eq!(saved["tab"], "one");
        assert_eq!(saved["n"], 2);
        assert_eq!(saved["deep"], json!({ "a": [1, 2] }));

        // Bad bodies: extra key, wrong shape, too many keys.
        let (status, _, body) = call(
            &app,
            "PUT",
            "/api/v1/page-app/state",
            &auth(&token),
            Some(json!({ "values": { "x": 1 }, "extra": true })),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(body["error"], "Invalid values");
        let many: serde_json::Map<String, Value> = (0..101)
            .map(|i| (format!("k{i}"), json!(i)))
            .collect();
        let (status, _, body) = call(
            &app,
            "PUT",
            "/api/v1/page-app/state",
            &auth(&token),
            Some(json!({ "values": many })),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(body["error"], "Invalid values");
        let (status, _, body) = call(
            &app,
            "PUT",
            "/api/v1/page-app/state",
            &auth(&token),
            Some(json!({ "values": { "__proto__": 1 } })),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        // Oversized body.
        let big = "x".repeat(70_000);
        let (status, _, body) = call(
            &app,
            "PUT",
            "/api/v1/page-app/state",
            &auth(&token),
            Some(json!({ "values": { "blob": big } })),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(body["error"], "Invalid values");
    })
    .await;
}

/// Abilities re-approval follows the current version and
/// waits for a publisher holding the page lock; bad bodies
/// 400, a vanished app 404s in the coded shape.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_page_apps_abilities_cases() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "abil").await;
        let app = mount(&pool, &fx);
        // page2 uses ask+notify.
        let token = install_token(&app, &fx.page2, json!(["ask", "notify"])).await;

        let (status, _, body) = call(
            &app,
            "PUT",
            "/api/v1/page-app/abilities",
            &auth(&token),
            Some(json!({ "abilities": ["ask", "ask"] })),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(body["error"], "Invalid abilities");
        let (status, _, body) = call(
            &app,
            "PUT",
            "/api/v1/page-app/abilities",
            &auth(&token),
            Some(json!({ "abilities": ["bogus"] })),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");

        // A publish stops using ask; approval follows.
        sqlx::query("UPDATE page_versions SET abilities = ARRAY['notify'] WHERE \"pageId\" = $1")
            .bind(&fx.page2)
            .execute(&pool)
            .await
            .unwrap();
        let (status, _, body) = call(
            &app,
            "PUT",
            "/api/v1/page-app/abilities",
            &auth(&token),
            Some(json!({ "abilities": ["ask", "notify"] })),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["approved"], json!(["notify"]));

        // While a publish holds the page lock, approval waits.
        let mut lock_tx = pool.begin().await.unwrap();
        sqlx::query("SELECT id FROM pages WHERE id = $1 FOR NO KEY UPDATE")
            .bind(&fx.page2)
            .execute(&mut *lock_tx)
            .await
            .unwrap();
        let pending = tokio::time::timeout(
            Duration::from_millis(300),
            call(
                &app,
                "PUT",
                "/api/v1/page-app/abilities",
                &auth(&token),
                Some(json!({ "abilities": ["notify"] })),
            ),
        )
        .await;
        assert!(pending.is_err(), "approval waits behind the page lock");
        lock_tx.commit().await.unwrap();
        let (status, _, body) = call(
            &app,
            "PUT",
            "/api/v1/page-app/abilities",
            &auth(&token),
            Some(json!({ "abilities": ["notify"] })),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["approved"], json!(["notify"]));

        // A vanished app's token no longer resolves.
        sqlx::query("DELETE FROM page_apps WHERE \"userId\" = $1")
            .bind(&fx.user)
            .execute(&pool)
            .await
            .unwrap();
        let (status, _, body) = call(
            &app,
            "PUT",
            "/api/v1/page-app/abilities",
            &auth(&token),
            Some(json!({ "abilities": ["notify"] })),
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");
        let _ = body;
    })
    .await;
}

/// Read one SSE frame (through the blank line) or none
/// within the timeout.
async fn read_frame<S>(
    stream: &mut S,
    buffer: &mut String,
    timeout: Duration,
) -> Option<String>
where
    S: futures_util::Stream<Item = Result<axum::body::Bytes, axum::Error>> + Unpin,
{
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        if let Some(end) = buffer.find("\n\n") {
            let frame = buffer[..end + 2].to_string();
            buffer.drain(..end + 2);
            return Some(frame);
        }
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            return None;
        }
        match tokio::time::timeout(remaining, stream.next()).await {
            Ok(Some(Ok(bytes))) => buffer.push_str(&String::from_utf8_lossy(&bytes)),
            Ok(Some(Err(_))) | Ok(None) | Err(_) => return None,
        }
    }
}

/// The changes stream: opening signal, a rename and a
/// saved-values change signal, another page's change does
/// not, heartbeats arrive, and removal ends the stream.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_page_apps_changes_cases() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "chg").await;
        let app = mount(&pool, &fx);
        let token = install_token(&app, &fx.page, json!(["notify"])).await;

        let request = Request::builder()
            .method("GET")
            .uri("/api/v1/page-app/changes")
            .header("authorization", format!("Bearer {token}"))
            .body(Body::empty())
            .expect("request builds");
        let response = app.clone().oneshot(request).await.expect("router responds");
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers()["content-type"], "text/event-stream; charset=utf-8");
        let mut stream = response.into_body().into_data_stream();
        let mut buffer = String::new();

        // The opening signal.
        let frame = read_frame(&mut stream, &mut buffer, Duration::from_secs(2))
            .await
            .expect("opening frame");
        assert_eq!(frame, "data: changed\n\n");

        // Another page of the owner changing gives nothing
        // (a heartbeat may pass; a changed must not).
        let (status, _, _) = call(
            &app,
            "POST",
            "/rpc/pages/rename",
            &session_auth(OWNER_TOKEN),
            Some(json!({ "json": { "pageId": fx.page2, "title": "Renamed Sibling" } })),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let silent = read_frame(&mut stream, &mut buffer, Duration::from_millis(250)).await;
        assert!(
            silent.is_none() || silent.as_deref() == Some(": heartbeat\n\n"),
            "sibling change must not signal: {silent:?}"
        );

        // This page's rename signals.
        let (status, _, _) = call(
            &app,
            "POST",
            "/rpc/pages/rename",
            &session_auth(OWNER_TOKEN),
            Some(json!({ "json": { "pageId": fx.page, "title": "Renamed App Page" } })),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let mut frame = read_frame(&mut stream, &mut buffer, Duration::from_secs(2)).await;
        let mut beats = 0;
        while frame.as_deref() == Some(": heartbeat\n\n") && beats < 40 {
            beats += 1;
            frame = read_frame(&mut stream, &mut buffer, Duration::from_secs(2)).await;
        }
        assert_eq!(frame.as_deref(), Some("data: changed\n\n"));

        // Saved values ride the version value but signal
        // nothing on their own (TS savePageReaderState does
        // not publish); the next owner-scope signal — this
        // rename — carries the change out.
        let (status, _, _) = call(
            &app,
            "PUT",
            "/api/v1/page-app/state",
            &auth(&token),
            Some(json!({ "values": { "tab": "two" } })),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let (status, _, _) = call(
            &app,
            "POST",
            "/rpc/pages/rename",
            &session_auth(OWNER_TOKEN),
            Some(json!({ "json": { "pageId": fx.page, "title": "Renamed Again" } })),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let mut frame = read_frame(&mut stream, &mut buffer, Duration::from_secs(2)).await;
        let mut beats = 0;
        while frame.as_deref() == Some(": heartbeat\n\n") && beats < 40 {
            beats += 1;
            frame = read_frame(&mut stream, &mut buffer, Duration::from_secs(2)).await;
        }
        assert_eq!(frame.as_deref(), Some("data: changed\n\n"));

        // Removal ends the stream within a heartbeat.
        let (status, _, _) = call(&app, "DELETE", "/api/v1/page-app", &auth(&token), None).await;
        assert_eq!(status, StatusCode::OK);
        let mut saw_end = false;
        for _ in 0..6 {
            match read_frame(&mut stream, &mut buffer, Duration::from_millis(300)).await {
                None => {
                    saw_end = true;
                    break;
                }
                Some(frame) => assert_eq!(frame, ": heartbeat\n\n"),
            }
        }
        assert!(saw_end, "stream ends after removal");
    })
    .await;
}

/// The unused job and X1's session functions at the db
/// layer: an unused app is deleted once, a used app
/// stays; ending a session takes only its apps, moving
/// keeps them, ending all leaves other people alone.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_page_apps_job_session_cases() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "job").await;
        let app = mount(&pool, &fx);
        let token = install_token(&app, &fx.page, json!(["notify"])).await;
        let unused_id: String =
            sqlx::query_scalar("SELECT id FROM page_apps WHERE \"userId\" = $1")
                .bind(&fx.user)
                .fetch_one(&pool)
                .await
                .unwrap();

        // The job deletes the unused app, once; a repeat is
        // harmless.
        rakazo_db::pages::apps::delete_unused_app(&pool, &unused_id)
            .await
            .unwrap();
        rakazo_db::pages::apps::delete_unused_app(&pool, &unused_id)
            .await
            .unwrap();
        let left: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM page_apps WHERE id = $1")
            .bind(&unused_id)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(left, 0);

        // A used app stays.
        let used_token = install_token(&app, &fx.page, json!(["notify"])).await;
        let used_id: String = sqlx::query_scalar("SELECT id FROM page_apps WHERE \"userId\" = $1")
            .bind(&fx.user)
            .fetch_one(&pool)
            .await
            .unwrap();
        let (status, _, _) = call(&app, "GET", "/api/v1/page-app", &auth(&used_token), None).await;
        assert_eq!(status, StatusCode::OK);
        rakazo_db::pages::apps::delete_unused_app(&pool, &used_id)
            .await
            .unwrap();
        let left: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM page_apps WHERE id = $1")
            .bind(&used_id)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(left, 1);
        let _ = token;

        // X1: session end, move, end-all.
        let other_app_id = {
            let (status, _, body) = call(
                &app,
                "POST",
                "/rpc/pageApps/install",
                &session_auth(OTHER_TOKEN),
                Some(json!({ "json": { "pageId": fx.foreign_page, "abilities": ["notify"] } })),
            )
            .await;
            assert_eq!(status, StatusCode::OK, "{body}");
            body["json"]["appId"].as_str().unwrap().to_owned()
        };
        let mut tx = pool.begin().await.unwrap();
        rakazo_db::pages::apps::move_session_apps(&mut tx, "session_1", "session_2")
            .await
            .unwrap();
        tx.commit().await.unwrap();
        let moved_to: Option<String> =
            sqlx::query_scalar("SELECT \"sessionId\" FROM page_apps WHERE id = $1")
                .bind(&used_id)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(moved_to.as_deref(), Some("session_2"));
        let mut tx = pool.begin().await.unwrap();
        rakazo_db::pages::apps::end_session_apps(&mut tx, "session_1")
            .await
            .unwrap();
        tx.commit().await.unwrap();
        let left: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM page_apps WHERE id = $1")
            .bind(&used_id)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(left, 1, "moved apps survive the old session ending");
        let mut tx = pool.begin().await.unwrap();
        rakazo_db::pages::apps::end_session_apps(&mut tx, "session_2")
            .await
            .unwrap();
        tx.commit().await.unwrap();
        let left: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM page_apps WHERE id = $1")
            .bind(&used_id)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(left, 0);
        let left: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM page_apps WHERE id = $1")
            .bind(&other_app_id)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(left, 1, "another person's apps stay");
        let mut tx = pool.begin().await.unwrap();
        rakazo_db::pages::apps::end_all_apps(&mut tx, &fx.other).await.unwrap();
        tx.commit().await.unwrap();
        let left: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM page_apps")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(left, 0);
    })
    .await;
}
