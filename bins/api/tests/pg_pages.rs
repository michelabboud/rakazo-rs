#![allow(dead_code, clippy::too_many_arguments)]

//! PAG-1 acceptance: the five connected `pages.*`
//! procedures over Postgres — list ordering, cursor and
//! query; get's version, images, abilities, and link URLs;
//! rename folding; the pin pair under its cap; removal
//! with its leftovers; and a not-connected neighbour.

use std::collections::HashMap;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use serde_json::{Value, json};
use sqlx::PgPool;
use tower::ServiceExt;

use rakazo_api::artifact_storage::LocalArtifactStorage;
use rakazo_api::auth_guard::{ActorContext, ActorResolver, SignedInGuard};
use rakazo_api::pages_pg::PagesPgState;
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
    pinned: String,
    second: String,
    third: String,
    others: String,
    link_page: String,
    image_key: String,
    artifact_root: String,
}

async fn add_user(pool: &PgPool, user: &str, name: &str) {
    sqlx::query(
        r#"INSERT INTO "user" (id, email, name, "emailVerified", image, "createdAt", "updatedAt")
           VALUES ($1, $2, $3, true, NULL, now(), now())"#,
    )
    .bind(user)
    .bind(format!("{user}@example.test"))
    .bind(name)
    .execute(pool)
    .await
    .unwrap();
}

#[allow(clippy::too_many_arguments)]
async fn add_page(
    pool: &PgPool,
    fx: &Fx,
    page: &str,
    owner: &str,
    title: &str,
    visibility: &str,
    pinned_at: Option<&str>,
    updated_at: &str,
    secret_id: Option<&str>,
) {
    sqlx::query(
        r#"INSERT INTO pages (id, "spaceId", "userId", title, visibility, "shareSecretId",
                              "pinnedAt", "currentVersion", "createdAt", "updatedAt", icon, "iconColor")
           VALUES ($1, $2, $3, $4, $5, $6, $7::timestamp, 1, $8::timestamp, $8::timestamp, NULL, 'teal')"#,
    )
    .bind(page)
    .bind(&fx.space)
    .bind(owner)
    .bind(title)
    .bind(visibility)
    .bind(secret_id)
    .bind(pinned_at)
    .bind(updated_at)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        r#"INSERT INTO page_versions (id, "pageId", version, title, source, code, images, abilities)
           VALUES ($1, $2, 1, $3, $4, $4, '{"hero":"img_hero"}'::jsonb, ARRAY['ask','bogus','notify'])"#,
    )
    .bind(format!("ver_{page}"))
    .bind(page)
    .bind(title)
    .bind(format!("// {title}\n"))
    .execute(pool)
    .await
    .unwrap();
}

async fn seed(pool: &PgPool, tag: &str) -> Fx {
    let run = nonce();
    let artifact_root = std::env::temp_dir()
        .join(format!("rakazo_pg_pages_{tag}_{run}"))
        .to_string_lossy()
        .into_owned();
    let fx = Fx {
        user: format!("user_{tag}_{run}"),
        other: format!("other_{tag}_{run}"),
        space: format!("space_{tag}_{run}"),
        pinned: format!("page_pinned_{tag}_{run}"),
        second: format!("page_second_{tag}_{run}"),
        third: format!("page_third_{tag}_{run}"),
        others: format!("page_others_{tag}_{run}"),
        link_page: format!("page_link_{tag}_{run}"),
        image_key: format!("img_{tag}_{run}"),
        artifact_root,
    };
    sqlx::query(r#"INSERT INTO "organization" (id, slug, name, "createdAt") VALUES ($1, $1, $1, now())"#)
        .bind(format!("org_{tag}_{run}"))
        .execute(pool)
        .await
        .unwrap();
    sqlx::query(r#"INSERT INTO spaces (id, "organizationId", name) VALUES ($1, $2, 'S')"#)
        .bind(&fx.space)
        .bind(format!("org_{tag}_{run}"))
        .execute(pool)
        .await
        .unwrap();
    add_user(pool, &fx.user, "Olivia Owner").await;
    add_user(pool, &fx.other, "Otto Other").await;
    add_page(
        pool,
        &fx,
        &fx.pinned,
        &fx.user,
        "Pinned Report",
        "private",
        Some("2026-01-03 10:00:00"),
        "2026-01-03 10:00:00",
        None,
    )
    .await;
    add_page(
        pool,
        &fx,
        &fx.second,
        &fx.user,
        "Second Report 100% Done",
        "private",
        None,
        "2026-01-02 10:00:00",
        None,
    )
    .await;
    add_page(
        pool,
        &fx,
        &fx.third,
        &fx.user,
        "Third Notes",
        "private",
        None,
        "2026-01-01 10:00:00",
        None,
    )
    .await;
    add_page(
        pool,
        &fx,
        &fx.others,
        &fx.other,
        "Someone Elses Report",
        "private",
        None,
        "2026-01-04 10:00:00",
        None,
    )
    .await;
    let secret_id = format!("secret_{tag}_{run}");
    let ciphertext = rakazo_auth::secret_seal::seal_secret(AUTH_SECRET, &secret_id, "token-abc-123");
    sqlx::query(
        r#"INSERT INTO secrets (id, "userId", "spaceId", kind, ciphertext, "createdAt")
           VALUES ($1, $2, $3, 'page_share', $4, now())"#,
    )
    .bind(&secret_id)
    .bind(&fx.user)
    .bind(&fx.space)
    .bind(&ciphertext)
    .execute(pool)
    .await
    .unwrap();
    add_page(
        pool,
        &fx,
        &fx.link_page,
        &fx.user,
        "Shared Roadmap",
        "link",
        None,
        "2026-01-05 10:00:00",
        Some(&secret_id),
    )
    .await;
    sqlx::query(
        r#"INSERT INTO page_images (id, "pageId", "spaceId", hash, "mimeType", width, height, size, "storageKey", "createdAt")
           VALUES ($1, $2, $3, 'hash1', 'image/png', 10, 10, 3, $4, now())"#,
    )
    .bind(format!("imgrow_{tag}_{run}"))
    .bind(&fx.link_page)
    .bind(&fx.space)
    .bind(&fx.image_key)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        r#"INSERT INTO page_grants (id, "pageId", "recipientEmail", "userId", bound, "firstVersion")
           VALUES ($1, $2, $3, $4, true, 1)"#,
    )
    .bind(format!("grant_{tag}_{run}"))
    .bind(&fx.link_page)
    .bind(format!("{}@example.test", fx.other))
    .bind(&fx.other)
    .execute(pool)
    .await
    .unwrap();
    // The picture bytes removal must sweep from storage.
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

fn mount(pool: &PgPool, fx: &Fx) -> axum::Router {
    let mut tokens = HashMap::new();
    for (token, who) in [
        (
            OWNER_TOKEN,
            actor(&fx.user, &fx.space, "owner@example.test"),
        ),
        (
            OTHER_TOKEN,
            actor(&fx.other, &fx.space, "other@example.test"),
        ),
    ] {
        tokens.insert(
            token.to_owned(),
            ActorContext {
                actor: who,
                session_id: Some("session_1".into()),
                space_paused: Some(false),
                user_labs: vec![],
                browser_session_cookie: None,
                native_session_id: None,
            },
        );
    }
    let guard = SignedInGuard::new(ActorResolver::static_map(tokens));
    let mut state = PagesPgState::new(
        pool.clone(),
        Some(AUTH_SECRET.to_owned()),
        WEB_ORIGIN.to_owned(),
    );
    state.artifacts = LocalArtifactStorage::new(std::path::PathBuf::from(&fx.artifact_root));
    router_with_guard(state, guard)
}

async fn post(
    app: &axum::Router,
    token: &str,
    uri: &str,
    body: Value,
) -> (StatusCode, Value) {
    let request = Request::builder()
        .method("POST")
        .uri(uri)
        .header("content-type", "application/json")
        .header("authorization", format!("Bearer {token}"))
        .body(Body::from(json!({ "json": body }).to_string()))
        .expect("request builds");
    let response = app.clone().oneshot(request).await.expect("router responds");
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("read body");
    let value: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    (status, value)
}

fn page_ids(list: &Value) -> Vec<String> {
    list["json"]["items"]
        .as_array()
        .map(|items| {
            items
                .iter()
                .filter_map(|item| item["id"].as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default()
}

/// List order (pinned first, then newest update), cursor
/// pagination, the title query, owner scoping, and the
/// invalid cursor/limit refusals.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_pages_list_cases() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "list").await;
        let app = mount(&pool, &fx);

        let (status, first) = post(&app, OWNER_TOKEN, "/rpc/pages/list", json!({ "limit": 2 })).await;
        assert_eq!(status, StatusCode::OK, "{first}");
        assert_eq!(page_ids(&first), vec![fx.pinned.clone(), fx.link_page.clone()]);
        assert_eq!(first["json"]["items"][0]["pinned"], true);
        assert_eq!(first["json"]["items"][0]["iconColor"], "teal");
        assert_eq!(first["json"]["items"][0]["visibility"], "private");
        let cursor = first["json"]["nextCursor"].as_str().expect("next cursor").to_owned();

        let (status, second) =
            post(&app, OWNER_TOKEN, "/rpc/pages/list", json!({ "limit": 2, "cursor": cursor })).await;
        assert_eq!(status, StatusCode::OK, "{second}");
        assert_eq!(page_ids(&second), vec![fx.second.clone(), fx.third.clone()]);
        assert!(second["json"]["nextCursor"].is_null());

        // The query is a case-insensitive title contains and
        // its percent sign is literal, not a wildcard.
        let (status, found) =
            post(&app, OWNER_TOKEN, "/rpc/pages/list", json!({ "query": "report" })).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(page_ids(&found), vec![fx.pinned.clone(), fx.second.clone()]);
        let (status, literal) =
            post(&app, OWNER_TOKEN, "/rpc/pages/list", json!({ "query": "100%" })).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(page_ids(&literal), vec![fx.second.clone()]);

        // Another owner's pages never list here.
        let (status, theirs) = post(&app, OTHER_TOKEN, "/rpc/pages/list", json!({})).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(page_ids(&theirs), vec![fx.others.clone()]);

        let (status, body) =
            post(&app, OWNER_TOKEN, "/rpc/pages/list", json!({ "cursor": "not-a-cursor" })).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(body["message"], "Invalid page list cursor");
        let (status, body) = post(&app, OWNER_TOKEN, "/rpc/pages/list", json!({ "limit": 61 })).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(body["message"], "Invalid page list limit");
    })
    .await;
}

/// Get's stored version, images, known abilities, and the
/// link URLs; a stranger's page reads as gone.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_pages_get_cases() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "get").await;
        let app = mount(&pool, &fx);

        let (status, body) =
            post(&app, OWNER_TOKEN, "/rpc/pages/get", json!({ "pageId": fx.pinned })).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let page = &body["json"];
        assert_eq!(page["id"], fx.pinned);
        assert_eq!(page["version"], 1);
        assert_eq!(page["currentVersion"], 1);
        assert!(page["code"].as_str().is_some_and(|code| code.contains("Pinned Report")));
        assert_eq!(page["images"], json!({ "hero": "img_hero" }));
        assert_eq!(page["abilities"], json!(["ask", "notify"]));
        assert_eq!(page["owner"]["name"], "Olivia Owner");
        assert!(page["shareUrl"].is_null());
        assert!(page.get("printUrl").is_none());

        let (status, body) = post(
            &app,
            OWNER_TOKEN,
            "/rpc/pages/get",
            json!({ "pageId": fx.link_page, "link": true }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let page = &body["json"];
        assert_eq!(page["visibility"], "link");
        assert_eq!(
            page["shareUrl"],
            format!("{WEB_ORIGIN}/p/shared-roadmap-token-abc-123")
        );
        assert_eq!(
            page["printUrl"],
            format!("{WEB_ORIGIN}/page/{}/print?space={}", fx.link_page, fx.space)
        );
        assert_eq!(
            page["appUrl"],
            format!("{WEB_ORIGIN}/page/{}?space={}", fx.link_page, fx.space)
        );

        let (status, body) =
            post(&app, OTHER_TOKEN, "/rpc/pages/get", json!({ "pageId": fx.pinned })).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
        assert_eq!(body["message"], "Resource not found");

        let (status, body) = post(
            &app,
            OWNER_TOKEN,
            "/rpc/pages/get",
            json!({ "pageId": fx.pinned, "version": 9 }),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    })
    .await;
}

/// Rename folds its title, pin toggles the page stamp and
/// the sidebar row under the cap, and removal sweeps the
/// page, its versions, its picture file, and its secret.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_pages_write_cases() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "write").await;
        let app = mount(&pool, &fx);

        let (status, body) = post(
            &app,
            OWNER_TOKEN,
            "/rpc/pages/rename",
            json!({ "pageId": fx.third, "title": "  Fresh\t Title  With   Space " }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["json"]["title"], "Fresh Title With Space");
        let stamped = body["json"]["updatedAt"].as_str().expect("updatedAt");
        assert_ne!(stamped, "2026-01-01T10:00:00.000Z");
        assert!(stamped.ends_with('Z'));
        let (status, body) = post(
            &app,
            OTHER_TOKEN,
            "/rpc/pages/rename",
            json!({ "pageId": fx.third, "title": "Nope" }),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");

        // Pin on: page stamp and a sidebar row one step out.
        let (status, body) = post(
            &app,
            OWNER_TOKEN,
            "/rpc/pages/pin",
            json!({ "pageId": fx.third, "pinned": true }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["json"]["pinned"], true);
        let position: f64 = sqlx::query_scalar(
            "SELECT \"position\" FROM sidebar_pins WHERE \"userId\" = $1 AND \"pageId\" = $2",
        )
        .bind(&fx.user)
        .bind(&fx.third)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(position, 1024.0);
        // Pin off again.
        let (status, body) = post(
            &app,
            OWNER_TOKEN,
            "/rpc/pages/pin",
            json!({ "pageId": fx.third, "pinned": false }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["json"]["pinned"], false);
        let remaining: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM sidebar_pins WHERE \"userId\" = $1 AND \"pageId\" = $2")
                .bind(&fx.user)
                .bind(&fx.third)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(remaining, 0);

        // The cap refuses the 201st pin.
        for index in 0..200 {
            sqlx::query(
                r#"INSERT INTO pages (id, "spaceId", "userId", title, "createdAt", "updatedAt")
                   VALUES ($1, $2, $3, 'Cap Filler', now(), now())"#,
            )
            .bind(format!("page_cap_{index}"))
            .bind(&fx.space)
            .bind(&fx.user)
            .execute(&pool)
            .await
            .unwrap();
            sqlx::query(
                "INSERT INTO sidebar_pins (id, \"spaceId\", \"userId\", \"pageId\", \"position\") VALUES ($1, $2, $3, $4, $5)",
            )
            .bind(format!("cap_{index}"))
            .bind(&fx.space)
            .bind(&fx.user)
            .bind(format!("page_cap_{index}"))
            .bind(f64::from(index))
            .execute(&pool)
            .await
            .unwrap();
        }
        let (status, body) = post(
            &app,
            OWNER_TOKEN,
            "/rpc/pages/pin",
            json!({ "pageId": fx.second, "pinned": true }),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(body["message"], "At most 200 sidebar pins are allowed");

        // Removal: page, versions, picture file, and the
        // share secret all go.
        let picture = std::path::Path::new(&fx.artifact_root)
            .join("artifacts")
            .join(&fx.space)
            .join(&fx.image_key);
        assert!(picture.exists());
        let (status, body) =
            post(&app, OWNER_TOKEN, "/rpc/pages/remove", json!({ "pageId": fx.link_page })).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["json"]["ok"], true);
        assert!(!picture.exists(), "picture file swept");
        let pages_left: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM pages WHERE id = $1")
            .bind(&fx.link_page)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(pages_left, 0);
        let versions_left: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM page_versions WHERE \"pageId\" = $1")
                .bind(&fx.link_page)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(versions_left, 0);
        let secrets_left: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM secrets WHERE \"userId\" = $1")
            .bind(&fx.user)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(secrets_left, 0);
        let (status, _) =
            post(&app, OWNER_TOKEN, "/rpc/pages/get", json!({ "pageId": fx.link_page })).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    })
    .await;
}

/// A neighbour the library does not connect yet answers
/// not-connected, in the shared envelope.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_pages_not_connected_case() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "nc").await;
        let app = mount(&pool, &fx);
        let (status, body) = post(
            &app,
            OWNER_TOKEN,
            "/rpc/pages/setVisibility",
            json!({ "pageId": fx.pinned, "visibility": "link" }),
        )
        .await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{body}");
        assert_eq!(body["code"], "SERVICE_UNAVAILABLE");
        assert_eq!(body["message"], "This procedure is not connected yet");
    })
    .await;
}
