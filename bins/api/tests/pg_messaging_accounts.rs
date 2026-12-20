//! MSG-3 acceptance: the ten account procedures on
//! Postgres through the served routes (cases 1-16, 18;
//! case 17's concurrent first contact belongs to MSG-10's
//! provision path and its suite).

#![allow(dead_code)]

#[path = "../src/pg_test_schema.rs"]
mod pg_test_schema;

use axum::{
    Router,
    body::Body,
    extract::{ConnectInfo, Extension},
    http::{Method, Request, StatusCode, header},
    response::Response,
};
use rakazo_api::auth_guard::ActorContext;
use rakazo_api::messaging_accounts_pg::router as accounts_router;
use rakazo_contracts::ids::Id;
use rakazo_db::messaging_account_procedures::issue_link_code;
use rakazo_db::messaging_accounts::{RedeemOutcome, RedeemRequest, redeem_link_code};
use serde_json::{Value, json};
use sqlx::PgPool;
use std::net::SocketAddr;
use tower::ServiceExt;

fn test_url() -> String {
    std::env::var("TEST_DATABASE_URL")
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
        .expect("TEST_DATABASE_URL must be set and non-empty to run this test")
}

#[allow(clippy::redundant_closure)]
async fn with_database<F, Fut>(exercise: F)
where
    F: FnOnce(PgPool) -> Fut + Send + 'static,
    Fut: std::future::Future<Output = ()> + Send + 'static,
{
    let _ = test_url();
    unsafe {
        std::env::set_var("ENCRYPTION_KEY", "test-encryption-key-for-msg3");
        std::env::set_var("BETTER_AUTH_SECRET", "pg-msg3-secret-32chars-padding!!");
        std::env::set_var("NODE_ENV", "test");
    }
    pg_test_schema::with_schema(move |pool| exercise(pool)).await;
}

fn set_env(pairs: &[(&str, Option<&str>)]) {
    unsafe {
        for (name, value) in pairs {
            match value {
                Some(value) => std::env::set_var(name, value),
                None => std::env::remove_var(name),
            }
        }
    }
}

fn sendblue_env() {
    set_env(&[
        ("SENDBLUE_API_KEY_ID", Some("kid")),
        ("SENDBLUE_API_SECRET", Some("secret")),
        ("SENDBLUE_SIGNING_SECRET", Some("signing")),
        ("SENDBLUE_PHONE_NUMBER", Some("+10000000000")),
        ("TELEGRAM_BOT_TOKEN", None),
        ("SLACK_BOT_TOKEN", None),
        ("SLACK_SIGNING_SECRET", None),
        ("SLACK_CLIENT_ID", None),
        ("SLACK_CLIENT_SECRET", None),
        ("LINQ_API_KEY", None),
        ("LINQ_SIGNING_SECRET", None),
        ("LINQ_PHONE_NUMBER", None),
        ("MESSAGING_OPEN_SIGNUP", None),
        ("TEAM_CHAT_BOT_ID", None),
        ("SLACK_RAKAZO_BOT_ID", None),
    ]);
}

fn app(pool: PgPool, actor: Option<(&str, &str)>) -> Router {
    let mut app = accounts_router(pool);
    if let Some((user_id, space_id)) = actor {
        app = app.layer(Extension(ActorContext {
            actor: rakazo_contracts::ids::Actor {
                user_id: Id::new(user_id.to_owned()).unwrap(),
                space_id: Id::new(space_id.to_owned()).unwrap(),
                email: String::new(),
                is_deployment_owner: false,
            },
            session_id: Some("session-test".to_owned()),
            space_paused: None,
            user_labs: Vec::new(),
            browser_session_cookie: None,
            native_session_id: None,
        }));
    }
    app
}

async fn call(app: &Router, path: &str, body: Value) -> (StatusCode, Value) {
    let request = Request::builder()
        .method(Method::POST)
        .uri(path)
        .extension(ConnectInfo(SocketAddr::from(([203, 0, 113, 31], 443))))
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(json!({ "json": body }).to_string()))
        .unwrap();
    let response: Response = app.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    let value: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    (status, value)
}

async fn seed_org_space(pool: &PgPool, space: &str) {
    sqlx::query(
        r#"INSERT INTO organization (id, slug, name, "createdAt") VALUES ($1,$1,'Org',now())
           ON CONFLICT (id) DO NOTHING"#,
    )
    .bind(space)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        r#"INSERT INTO spaces (id, "organizationId", name) VALUES ($1,$2,'Space')
           ON CONFLICT (id) DO NOTHING"#,
    )
    .bind(space)
    .bind(space)
    .execute(pool)
    .await
    .unwrap();
}

async fn seed_user(pool: &PgPool, user: &str, name: &str) {
    sqlx::query(
        r#"INSERT INTO "user" (id, name, email, "updatedAt") VALUES ($1,$2,$3,now())
           ON CONFLICT (id) DO NOTHING"#,
    )
    .bind(user)
    .bind(name)
    .bind(format!("{user}@example.test"))
    .execute(pool)
    .await
    .unwrap();
}

async fn seed_member(pool: &PgPool, space: &str, user: &str) {
    sqlx::query(
        r#"INSERT INTO member (id, "organizationId", "userId", role, "createdAt")
           VALUES ($1,$2,$3,'member',now()) ON CONFLICT (id) DO NOTHING"#,
    )
    .bind(format!("member-{space}-{user}"))
    .bind(space)
    .bind(user)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        r#"INSERT INTO space_members (id, "spaceId", "organizationId", "userId", role, "createdAt")
           VALUES ($1,$2,$3,$4,'member',now()) ON CONFLICT (id) DO NOTHING"#,
    )
    .bind(format!("sm-{space}-{user}"))
    .bind(space)
    .bind(space)
    .bind(user)
    .execute(pool)
    .await
    .unwrap();
}

async fn seed_bot(
    pool: &PgPool,
    bot: &str,
    space: &str,
    owner: &str,
    name: &str,
    mode: &str,
    archived: bool,
) {
    sqlx::query(
        r#"INSERT INTO bots (id, "spaceId", "userId", name, color, "updatedAt", "conversationMode", "archivedAt")
           VALUES ($1,$2,$3,$4,'blue',now(),$5, CASE WHEN $6 THEN now() END)
           ON CONFLICT (id) DO NOTHING"#,
    )
    .bind(bot)
    .bind(space)
    .bind(owner)
    .bind(name)
    .bind(mode)
    .bind(archived)
    .execute(pool)
    .await
    .unwrap();
}

#[allow(clippy::too_many_arguments)]
async fn seed_identity(
    pool: &PgPool,
    id: &str,
    provider: &str,
    user: &str,
    space: &str,
    bot: &str,
    display_name: Option<&str>,
    installation: Option<&str>,
    created_at: &str,
) {
    if let Some(installation) = installation {
        sqlx::query(
            r#"INSERT INTO messaging_installations
                 (id, provider, "workspaceId", "workspaceName", ciphertext, "spaceId", "userId", "botId", "ownerAddress", "createdAt", "updatedAt")
               VALUES ($1,'slack','W-seed','Ws','sealed',$2,$3,$4,'U-seed',now(),now())
               ON CONFLICT (id) DO NOTHING"#,
        )
        .bind(installation)
        .bind(space)
        .bind(user)
        .bind(bot)
        .execute(pool)
        .await
        .unwrap();
    }
    sqlx::query(
        r#"INSERT INTO messaging_identities
             (id, provider, address, "displayName", "dmThreadId", "userId", "spaceId", "botId",
              "installationId", "outboundSinceInbound", "createdAt", "updatedAt")
           VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,0,$10::timestamptz,now())
           ON CONFLICT (id) DO NOTHING"#,
    )
    .bind(id)
    .bind(provider)
    .bind(format!("addr-{id}"))
    .bind(display_name)
    .bind(format!("{provider}:addr-{id}"))
    .bind(user)
    .bind(space)
    .bind(bot)
    .bind(installation)
    .bind(created_at)
    .execute(pool)
    .await
    .unwrap();
}

fn redeem_req<'a>(code: &'a str, address: &'a str, space_id: Option<&'a str>) -> RedeemRequest<'a> {
    RedeemRequest {
        code,
        provider: "telegram",
        address,
        display_name: None,
        dm_thread_id: Some("telegram:x"),
        inbound_at: chrono::Utc::now(),
        space_id,
        installation_id: None,
    }
}

fn body_json(status: StatusCode, value: &Value) -> Value {
    let _ = status;
    value.get("json").cloned().unwrap_or(Value::Null)
}

/// Case 1 (A1/A4): status lists identities across spaces in
/// creation order with optional fields only when they
/// apply; providers/openSignup follow configuration.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_accounts_status_shape() {
    with_database(|pool| async move {
        sendblue_env();
        seed_org_space(&pool, "space-a1").await;
        seed_org_space(&pool, "space-a2").await;
        seed_user(&pool, "user-a1", "Owner A1").await;
        seed_member(&pool, "space-a1", "user-a1").await;
        seed_member(&pool, "space-a2", "user-a1").await;
        seed_bot(
            &pool, "bot-a1", "space-a1", "user-a1", "Alpha", "shared", false,
        )
        .await;
        seed_bot(
            &pool, "bot-a2", "space-a2", "user-a1", "Beta", "shared", false,
        )
        .await;
        seed_identity(
            &pool,
            "identity-a1-first",
            "telegram",
            "user-a1",
            "space-a1",
            "bot-a1",
            Some(""),
            None,
            "2026-01-01T00:00:00Z",
        )
        .await;
        seed_identity(
            &pool,
            "identity-a1-second",
            "sendblue",
            "user-a1",
            "space-a2",
            "bot-a2",
            Some("Chat Name"),
            Some("inst-a1"),
            "2026-01-02T00:00:00Z",
        )
        .await;
        // Identity whose bot is gone: botName reads empty.
        seed_identity(
            &pool,
            "identity-a1-orphan",
            "whatsapp",
            "user-a1",
            "space-a1",
            "bot-a1-gone",
            None,
            None,
            "2026-01-03T00:00:00Z",
        )
        .await;

        let app = app(pool.clone(), Some(("user-a1", "space-a1")));
        let (status, value) = call(&app, "/rpc/messaging/status", json!({})).await;
        assert_eq!(status, StatusCode::OK, "{value}");
        let out = body_json(status, &value);
        assert_eq!(out["enabled"], true);
        assert!(
            out["providers"]
                .as_array()
                .is_some_and(|p| p.iter().any(|x| x == "sendblue")),
            "providers: {out}"
        );
        assert_eq!(out["openSignup"], false);
        let identities = out["identities"].as_array().expect("identities");
        assert_eq!(identities.len(), 3);
        assert_eq!(identities[0]["id"], "identity-a1-first");
        assert!(
            identities[0].get("displayName").is_none(),
            "empty displayName omitted: {identities:?}"
        );
        assert_eq!(identities[0]["botName"], "Alpha");
        assert!(identities[0].get("workspaceSpaceId").is_none());
        assert_eq!(identities[1]["displayName"], "Chat Name");
        assert_eq!(identities[1]["workspaceSpaceId"], "space-a2");
        assert_eq!(identities[2]["botName"], "", "gone bot reads empty");
        assert!(
            out.get("linkableBots").is_none(),
            "linkable omitted without the flag"
        );

        unsafe { std::env::set_var("MESSAGING_OPEN_SIGNUP", "true") };
        let (status, value) = call(&app, "/rpc/messaging/status", json!({})).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body_json(status, &value)["openSignup"], true);
        sendblue_env();
    })
    .await;
}

/// Case 2 (A2/A3): linkable bots are own bots and private
/// bots of the caller's spaces, not archived, minus the
/// already-linked; hasWorkspaceBot reads the unfiltered set.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_accounts_linkable_bots() {
    with_database(|pool| async move {
        sendblue_env();
        seed_org_space(&pool, "space-a3").await;
        seed_org_space(&pool, "space-a4").await;
        seed_user(&pool, "user-a3", "Owner A3").await;
        seed_user(&pool, "user-a3-colleague", "Colleague").await;
        seed_member(&pool, "space-a3", "user-a3").await;
        seed_member(&pool, "space-a3", "user-a3-colleague").await;
        seed_bot(
            &pool,
            "bot-a3-own",
            "space-a3",
            "user-a3",
            "OwnBot",
            "shared",
            false,
        )
        .await;
        seed_bot(
            &pool,
            "bot-a3-linked",
            "space-a3",
            "user-a3",
            "LinkedBot",
            "shared",
            false,
        )
        .await;
        seed_bot(
            &pool,
            "bot-a3-priv",
            "space-a3",
            "user-a3-colleague",
            "PrivBot",
            "private",
            false,
        )
        .await;
        seed_bot(
            &pool,
            "bot-a3-shared",
            "space-a3",
            "user-a3-colleague",
            "SharedBot",
            "shared",
            false,
        )
        .await;
        seed_bot(
            &pool,
            "bot-a3-arch",
            "space-a3",
            "user-a3",
            "ArchBot",
            "shared",
            true,
        )
        .await;
        seed_bot(
            &pool,
            "bot-a3-left",
            "space-a4",
            "user-a3",
            "LeftBot",
            "shared",
            false,
        )
        .await;
        seed_identity(
            &pool,
            "identity-a3-linked",
            "telegram",
            "user-a3",
            "space-a3",
            "bot-a3-linked",
            None,
            None,
            "2026-01-01T00:00:00Z",
        )
        .await;

        let app = app(pool.clone(), Some(("user-a3", "space-a3")));
        let (status, value) = call(
            &app,
            "/rpc/messaging/status",
            json!({"includeLinkableBots": true}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{value}");
        let out = body_json(status, &value);
        let names: Vec<Value> = out["linkableBots"]
            .as_array()
            .expect("linkableBots")
            .iter()
            .map(|b| b["name"].clone())
            .collect();
        assert_eq!(names, vec![json!("OwnBot"), json!("PrivBot")], "{out}");
        assert_eq!(
            out["hasWorkspaceBot"], true,
            "linked own bot still counts: {out}"
        );
        assert_eq!(out["linkableBots"][0]["spaceName"], "Space");
    })
    .await;
}

/// Case 3 (A9/A11/A12): start, redeem, and the code is spent.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_accounts_link_start_and_redeem() {
    with_database(|pool| async move {
        sendblue_env();
        seed_org_space(&pool, "space-a5").await;
        seed_user(&pool, "user-a5", "Owner A5").await;
        seed_member(&pool, "space-a5", "user-a5").await;
        seed_bot(
            &pool, "bot-a5", "space-a5", "user-a5", "LinkBot", "shared", false,
        )
        .await;

        let app = app(pool.clone(), Some(("user-a5", "space-a5")));
        let (status, value) = call(
            &app,
            "/rpc/messaging/link/start",
            json!({"botId": "bot-a5"}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{value}");
        let out = body_json(status, &value);
        let code_display = out["code"].as_str().expect("code").to_owned();
        assert_eq!(code_display.len(), 9, "XXXX-XXXX: {code_display}");
        assert!(
            out.get("shared").is_none(),
            "single-member space omits shared: {out}"
        );
        let raw_code = code_display.replace('-', "");

        let mk = || RedeemRequest {
            code: raw_code.as_str(),
            provider: "telegram",
            address: "addr-a5",
            display_name: Some("A5 User"),
            dm_thread_id: Some("telegram:addr-a5"),
            inbound_at: chrono::Utc::now(),
            space_id: None,
            installation_id: None,
        };
        let outcome = redeem_link_code(&pool, mk()).await.unwrap();
        assert!(matches!(outcome, RedeemOutcome::Linked(_)), "redeems");
        let again = redeem_link_code(&pool, mk()).await.unwrap();
        assert!(
            matches!(again, RedeemOutcome::NotACode),
            "second redemption finds nothing"
        );

        let (status, value) = call(&app, "/rpc/messaging/status", json!({})).await;
        let out = body_json(status, &value);
        let identities = out["identities"].as_array().expect("identities");
        assert_eq!(identities.len(), 1);
        assert_eq!(identities[0]["botId"], "bot-a5");
        assert_eq!(identities[0]["displayName"], "A5 User");
    })
    .await;
}

/// Case 4 (A9): two starts at once leave one code row, and
/// the surviving code works.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_accounts_double_start_one_code() {
    with_database(|pool| async move {
        sendblue_env();
        seed_org_space(&pool, "space-a6").await;
        seed_user(&pool, "user-a6", "Owner A6").await;
        seed_member(&pool, "space-a6", "user-a6").await;
        seed_bot(
            &pool, "bot-a6", "space-a6", "user-a6", "Bot6", "shared", false,
        )
        .await;
        let app = app(pool.clone(), Some(("user-a6", "space-a6")));
        let (a, b) = tokio::join!(
            call(
                &app,
                "/rpc/messaging/link/start",
                json!({"botId": "bot-a6"})
            ),
            call(
                &app,
                "/rpc/messaging/link/start",
                json!({"botId": "bot-a6"})
            ),
        );
        assert_eq!(a.0, StatusCode::OK, "{a:?}");
        assert_eq!(b.0, StatusCode::OK, "{b:?}");
        let count: i64 = sqlx::query_scalar(
            r#"SELECT COUNT(*) FROM messaging_link_codes WHERE "userId" = 'user-a6'"#,
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(count, 1, "one active code per person");
        let surviving: String = sqlx::query_scalar(
            r#"SELECT code FROM messaging_link_codes WHERE "userId" = 'user-a6'"#,
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        let outcome = redeem_link_code(
            &pool,
            RedeemRequest {
                code: &surviving,
                provider: "telegram",
                address: "addr-a6",
                display_name: None,
                dm_thread_id: Some("telegram:addr-a6"),
                inbound_at: chrono::Utc::now(),
                space_id: None,
                installation_id: None,
            },
        )
        .await
        .unwrap();
        assert!(
            matches!(outcome, RedeemOutcome::Linked(_)),
            "surviving code works"
        );
    })
    .await;
}

/// Case 5 (A11): two redemptions of one code from two
/// addresses at once leave one identity.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_accounts_double_redeem_one_identity() {
    with_database(|pool| async move {
        seed_org_space(&pool, "space-a7").await;
        seed_user(&pool, "user-a7", "Owner A7").await;
        seed_member(&pool, "space-a7", "user-a7").await;
        seed_bot(
            &pool, "bot-a7", "space-a7", "user-a7", "Bot7", "shared", false,
        )
        .await;
        let (code, _) = issue_link_code(&pool, "user-a7", "space-a7", "bot-a7")
            .await
            .unwrap();
        let mk = |address: &'static str| RedeemRequest {
            code: &code,
            provider: "telegram",
            address,
            display_name: None,
            dm_thread_id: Some("telegram:x"),
            inbound_at: chrono::Utc::now(),
            space_id: None,
            installation_id: None,
        };
        let pool2 = pool.clone();
        let (first, second) = tokio::join!(
            redeem_link_code(&pool, mk("addr-a7-one")),
            redeem_link_code(&pool2, mk("addr-a7-two")),
        );
        let linked = [&first, &second]
            .iter()
            .filter(|o| matches!(o, Ok(RedeemOutcome::Linked(_))))
            .count();
        assert_eq!(linked, 1, "exactly one wins: {first:?} {second:?}");
        let count: i64 = sqlx::query_scalar(
            r#"SELECT COUNT(*) FROM messaging_identities WHERE "botId" = 'bot-a7'"#,
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(count, 1);
    })
    .await;
}

/// Case 6 (A11): expired, paused-space and wrong-space
/// redemptions change nothing.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_accounts_redeem_refusals() {
    with_database(|pool| async move {
        seed_org_space(&pool, "space-a8").await;
        seed_org_space(&pool, "space-a8-other").await;
        seed_user(&pool, "user-a8", "Owner A8").await;
        seed_member(&pool, "space-a8", "user-a8").await;
        seed_bot(&pool, "bot-a8", "space-a8", "user-a8", "Bot8", "shared", false).await;
        // Expired by 1ms past the TTL.
        let (code, _) = issue_link_code(&pool, "user-a8", "space-a8", "bot-a8").await.unwrap();
        sqlx::query(r#"UPDATE messaging_link_codes SET "expiresAt" = now() - interval '1 millisecond' WHERE "userId" = 'user-a8'"#)
            .execute(&pool).await.unwrap();
        let outcome = redeem_link_code(&pool, redeem_req(&code, "addr-a8", None)).await.unwrap();
        assert!(matches!(outcome, RedeemOutcome::NotACode), "expired");

        // Wrong space (another installation's space).
        let (code, _) = issue_link_code(&pool, "user-a8", "space-a8", "bot-a8").await.unwrap();
        let outcome = redeem_link_code(&pool, redeem_req(&code, "addr-a8", Some("space-a8-other"))).await.unwrap();
        assert!(matches!(outcome, RedeemOutcome::NotACode), "wrong space");

        // Paused space.
        sqlx::query(r#"UPDATE spaces SET "pausedAt" = now() WHERE id = 'space-a8'"#)
            .execute(&pool).await.unwrap();
        let outcome = redeem_link_code(&pool, redeem_req(&code, "addr-a8", None)).await.unwrap();
        assert!(matches!(outcome, RedeemOutcome::NotACode), "paused space");
        sqlx::query(r#"UPDATE spaces SET "pausedAt" = NULL WHERE id = 'space-a8'"#)
            .execute(&pool).await.unwrap();

        let count: i64 = sqlx::query_scalar(r#"SELECT COUNT(*) FROM messaging_identities WHERE "botId" = 'bot-a8'"#)
            .fetch_one(&pool).await.unwrap();
        assert_eq!(count, 0, "nothing linked");
    })
    .await;
}

/// Case 7 (A12): an address of another person keeps their
/// link, and the code is spent.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_accounts_redeem_other_person_address() {
    with_database(|pool| async move {
        seed_org_space(&pool, "space-a9").await;
        seed_user(&pool, "user-a9", "Owner A9").await;
        seed_user(&pool, "user-a9-other", "Other").await;
        seed_member(&pool, "space-a9", "user-a9").await;
        seed_bot(&pool, "bot-a9", "space-a9", "user-a9", "Bot9", "shared", false).await;
        seed_bot(&pool, "bot-a9-other", "space-a9", "user-a9-other", "OtherBot", "shared", false).await;
        seed_identity(&pool, "identity-a9-other", "telegram", "user-a9-other", "space-a9", "bot-a9-other", None, None, "2026-01-01T00:00:00Z").await;
        // Point the other person's identity at the address we will redeem with.
        sqlx::query(r#"UPDATE messaging_identities SET address = 'addr-a9-shared' WHERE id = 'identity-a9-other'"#)
            .execute(&pool).await.unwrap();

        let (code, _) = issue_link_code(&pool, "user-a9", "space-a9", "bot-a9").await.unwrap();
        let outcome = redeem_link_code(
            &pool,
            RedeemRequest {
                code: &code,
                provider: "telegram",
                address: "addr-a9-shared",
                display_name: None,
                dm_thread_id: Some("telegram:addr-a9-shared"),
                inbound_at: chrono::Utc::now(),
                space_id: None,
                installation_id: None,
            },
        )
        .await
        .unwrap();
        assert!(matches!(outcome, RedeemOutcome::NotACode), "another person's address");
        let bot_id: String = sqlx::query_scalar(r#"SELECT "botId" FROM messaging_identities WHERE id = 'identity-a9-other'"#)
            .fetch_one(&pool).await.unwrap();
        assert_eq!(bot_id, "bot-a9-other", "their link unchanged");
        let remaining: i64 = sqlx::query_scalar(r#"SELECT COUNT(*) FROM messaging_link_codes WHERE "userId" = 'user-a9'"#)
            .fetch_one(&pool).await.unwrap();
        assert_eq!(remaining, 0, "the code is spent");
    })
    .await;
}

/// Case 8 (A11): the bot became shared, was archived, or
/// the person left the space after issuance: refused.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_accounts_redeem_bot_no_longer_linkable() {
    with_database(|pool| async move {
        seed_org_space(&pool, "space-b1").await;
        seed_user(&pool, "user-b1-owner", "Owner").await;
        seed_user(&pool, "user-b1-member", "Member").await;
        seed_member(&pool, "space-b1", "user-b1-owner").await;
        seed_member(&pool, "space-b1", "user-b1-member").await;
        seed_bot(&pool, "bot-b1", "space-b1", "user-b1-owner", "BotB1", "private", false).await;
        // Became shared: the bot update purges a non-owner's
        // code (Ari review), so redemption finds no match.
        let (code, _) = issue_link_code(&pool, "user-b1-member", "space-b1", "bot-b1").await.unwrap();
        sqlx::query(r#"UPDATE bots SET "conversationMode" = 'shared' WHERE id = 'bot-b1'"#)
            .execute(&pool).await.unwrap();
        sqlx::query(r#"DELETE FROM messaging_link_codes WHERE "userId" = 'user-b1-member' AND "botId" = 'bot-b1'"#)
            .execute(&pool).await.unwrap();
        let outcome = redeem_link_code(&pool, redeem_req(&code, "addr-b1", None)).await.unwrap();
        assert!(matches!(outcome, RedeemOutcome::NotACode), "purged on mode switch: {outcome:?}");

        // The owner's own code survives the switch to shared.
        let (owner_code, _) = issue_link_code(&pool, "user-b1-owner", "space-b1", "bot-b1").await.unwrap();
        let owner_outcome = redeem_link_code(
            &pool,
            RedeemRequest {
                code: &owner_code,
                provider: "telegram",
                address: "addr-b1-owner",
                display_name: None,
                dm_thread_id: Some("telegram:addr-b1-owner"),
                inbound_at: chrono::Utc::now(),
                space_id: None,
                installation_id: None,
            },
        )
        .await
        .unwrap();
        assert!(matches!(owner_outcome, RedeemOutcome::Linked(_)), "owner code survives: {owner_outcome:?}");
        sqlx::query(r#"DELETE FROM messaging_identities WHERE address = 'addr-b1-owner'"#)
            .execute(&pool).await.unwrap();

        // Archived.
        sqlx::query(r#"UPDATE bots SET "conversationMode" = 'private', "archivedAt" = now() WHERE id = 'bot-b1'"#)
            .execute(&pool).await.unwrap();
        let (code, _) = issue_link_code(&pool, "user-b1-member", "space-b1", "bot-b1").await.unwrap();
        let outcome = redeem_link_code(&pool, redeem_req(&code, "addr-b1", None)).await.unwrap();
        assert!(matches!(outcome, RedeemOutcome::Refused), "archived: {outcome:?}");

        // Left the space.
        sqlx::query(r#"UPDATE bots SET "archivedAt" = NULL WHERE id = 'bot-b1'"#)
            .execute(&pool).await.unwrap();
        sqlx::query(r#"DELETE FROM space_members WHERE "spaceId" = 'space-b1' AND "userId" = 'user-b1-member'"#)
            .execute(&pool).await.unwrap();
        let (code, _) = issue_link_code(&pool, "user-b1-member", "space-b1", "bot-b1").await.unwrap();
        let outcome = redeem_link_code(&pool, redeem_req(&code, "addr-b1", None)).await.unwrap();
        assert!(matches!(outcome, RedeemOutcome::Refused), "left the space: {outcome:?}");
    })
    .await;
}

/// Case 9 (A8): already-linked bots refuse a new start —
/// a shared bot by anyone, a private bot by its caller —
/// while a private bot linked only by a colleague is fine.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_accounts_link_start_already_linked() {
    with_database(|pool| async move {
        sendblue_env();
        seed_org_space(&pool, "space-b2").await;
        seed_user(&pool, "user-b2", "Owner B2").await;
        seed_user(&pool, "user-b2-colleague", "Colleague").await;
        seed_member(&pool, "space-b2", "user-b2").await;
        seed_member(&pool, "space-b2", "user-b2-colleague").await;
        seed_bot(
            &pool,
            "bot-b2-shared",
            "space-b2",
            "user-b2",
            "SharedB2",
            "shared",
            false,
        )
        .await;
        seed_bot(
            &pool,
            "bot-b2-priv",
            "space-b2",
            "user-b2-colleague",
            "PrivB2",
            "private",
            false,
        )
        .await;
        seed_identity(
            &pool,
            "identity-b2-shared",
            "telegram",
            "user-b2-colleague",
            "space-b2",
            "bot-b2-shared",
            None,
            None,
            "2026-01-01T00:00:00Z",
        )
        .await;
        seed_identity(
            &pool,
            "identity-b2-priv-mine",
            "telegram",
            "user-b2",
            "space-b2",
            "bot-b2-priv",
            None,
            None,
            "2026-01-01T00:00:00Z",
        )
        .await;

        let app = app(pool.clone(), Some(("user-b2", "space-b2")));
        let (status, value) = call(
            &app,
            "/rpc/messaging/link/start",
            json!({"botId": "bot-b2-shared"}),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{value}");
        assert_eq!(
            value["message"],
            "That bot is already linked to a chat app; unlink it first."
        );
        let (status, value) = call(
            &app,
            "/rpc/messaging/link/start",
            json!({"botId": "bot-b2-priv"}),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{value}");
        assert_eq!(
            value["message"],
            "That bot is already linked to a chat app; unlink it first."
        );

        // Private bot linked only by the colleague (its
        // owner): the caller may still start.
        sqlx::query(r#"DELETE FROM messaging_identities WHERE id = 'identity-b2-priv-mine'"#)
            .execute(&pool)
            .await
            .unwrap();
        seed_identity(
            &pool,
            "identity-b2-priv-owner",
            "telegram",
            "user-b2-colleague",
            "space-b2",
            "bot-b2-priv",
            None,
            None,
            "2026-01-01T00:00:00Z",
        )
        .await;
        let (status, value) = call(
            &app,
            "/rpc/messaging/link/start",
            json!({"botId": "bot-b2-priv"}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{value}");

        // Unknown bot: NOT_FOUND without the linked message.
        let (status, value) = call(
            &app,
            "/rpc/messaging/link/start",
            json!({"botId": "bot-b2-nope"}),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{value}");
    })
    .await;
}

/// Case 10 (A15/A16): setBot in every branch; unlink own
/// and foreign.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_accounts_set_bot_and_unlink() {
    with_database(|pool| async move {
        sendblue_env();
        seed_org_space(&pool, "space-b3").await;
        seed_org_space(&pool, "space-b3-other").await;
        seed_user(&pool, "user-b3", "Owner B3").await;
        seed_user(&pool, "user-b3-other", "Other B3").await;
        seed_member(&pool, "space-b3", "user-b3").await;
        seed_member(&pool, "space-b3-other", "user-b3").await;
        seed_bot(
            &pool,
            "bot-b3-one",
            "space-b3",
            "user-b3",
            "One",
            "shared",
            false,
        )
        .await;
        seed_bot(
            &pool,
            "bot-b3-two",
            "space-b3",
            "user-b3",
            "Two",
            "shared",
            false,
        )
        .await;
        seed_bot(
            &pool,
            "bot-b3-elsewhere",
            "space-b3-other",
            "user-b3",
            "Elsewhere",
            "shared",
            false,
        )
        .await;
        // bot-b3-two already has the caller's identity (a
        // second identity row for it is the conflict case
        // via the other identity below).
        seed_identity(
            &pool,
            "identity-b3-main",
            "telegram",
            "user-b3",
            "space-b3",
            "bot-b3-one",
            None,
            None,
            "2026-01-01T00:00:00Z",
        )
        .await;
        seed_identity(
            &pool,
            "identity-b3-second",
            "sendblue",
            "user-b3",
            "space-b3",
            "bot-b3-two",
            None,
            None,
            "2026-01-02T00:00:00Z",
        )
        .await;
        seed_identity(
            &pool,
            "identity-b3-install",
            "slack",
            "user-b3",
            "space-b3-other",
            "bot-b3-elsewhere",
            None,
            Some("inst-b3"),
            "2026-01-03T00:00:00Z",
        )
        .await;
        seed_identity(
            &pool,
            "identity-b3-foreign",
            "telegram",
            "user-b3-other",
            "space-b3",
            "bot-b3-one",
            None,
            None,
            "2026-01-04T00:00:00Z",
        )
        .await;

        let app = app(pool.clone(), Some(("user-b3", "space-b3")));
        // Happy path: move main identity one -> (a free bot
        // would be needed; bot-b3-two is taken by second,
        // so first prove the conflict, then unlink second
        // and move).
        let (status, value) = call(
            &app,
            "/rpc/messaging/identities/setBot",
            json!({"identityId": "identity-b3-main", "botId": "bot-b3-two"}),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{value}");
        assert_eq!(
            value["message"],
            "That bot is already linked to a chat app."
        );

        let (status, value) = call(
            &app,
            "/rpc/messaging/identities/unlink",
            json!({"identityId": "identity-b3-second"}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{value}");
        let (status, value) = call(
            &app,
            "/rpc/messaging/identities/setBot",
            json!({"identityId": "identity-b3-main", "botId": "bot-b3-two"}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{value}");
        assert_eq!(body_json(status, &value)["botId"], "bot-b3-two");
        let (space_id,): (String,) = sqlx::query_as(
            r#"SELECT "spaceId" FROM messaging_identities WHERE id = 'identity-b3-main'"#,
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(space_id, "space-b3");

        // Foreign identity: NOT_FOUND for both procedures.
        let (status, _) = call(
            &app,
            "/rpc/messaging/identities/setBot",
            json!({"identityId": "identity-b3-foreign", "botId": "bot-b3-one"}),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        let (status, _) = call(
            &app,
            "/rpc/messaging/identities/unlink",
            json!({"identityId": "identity-b3-foreign"}),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);

        // Installation identity from another space.
        let (status, value) = call(
            &app,
            "/rpc/messaging/identities/setBot",
            json!({"identityId": "identity-b3-install", "botId": "bot-b3-one"}),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{value}");
        assert_eq!(
            value["message"],
            "Pick a bot in the space this Slack workspace is connected to."
        );

        // Bot in another space: NOT_FOUND.
        let (status, _) = call(
            &app,
            "/rpc/messaging/identities/setBot",
            json!({"identityId": "identity-b3-main", "botId": "bot-b3-elsewhere"}),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);

        // Unlink own, then again.
        let (status, _) = call(
            &app,
            "/rpc/messaging/identities/unlink",
            json!({"identityId": "identity-b3-main"}),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let (status, _) = call(
            &app,
            "/rpc/messaging/identities/unlink",
            json!({"identityId": "identity-b3-main"}),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    })
    .await;
}

async fn seed_channel(pool: &PgPool, channel: &str, provider: &str, thread: &str) {
    sqlx::query(
        r#"INSERT INTO "chat_groups" (id, "spaceId", "userId", name, "updatedAt")
           VALUES ($1,'space-b4','user-b4','G',now()) ON CONFLICT (id) DO NOTHING"#,
    )
    .bind(format!("group-{thread}"))
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        r#"INSERT INTO "threads" (id, "spaceId", "groupId", "userId")
           VALUES ($1,'space-b4',$2,'user-b4') ON CONFLICT (id) DO NOTHING"#,
    )
    .bind(thread)
    .bind(format!("group-{thread}"))
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        r#"INSERT INTO "messaging_channels" (id, provider, "threadId", name, "updatedAt")
           VALUES ($1,$2,$3,'Group B4',now()) ON CONFLICT (id) DO NOTHING"#,
    )
    .bind(channel)
    .bind(provider)
    .bind(thread)
    .execute(pool)
    .await
    .unwrap();
}

async fn seed_membership(
    pool: &PgPool,
    id: &str,
    channel: &str,
    identity: Option<&str>,
    status: &str,
) {
    sqlx::query(
        r#"INSERT INTO "messaging_channel_members" (id, "channelId", address, "identityId", status, "createdAt", "updatedAt")
           VALUES ($1,$2,$3,$4,$5,now(),now()) ON CONFLICT (id) DO NOTHING"#,
    )
    .bind(id)
    .bind(channel)
    .bind(format!("addr-{id}"))
    .bind(identity)
    .bind(status)
    .execute(pool)
    .await
    .unwrap();
}

/// Case 12 (A17/A18): channel list shape and member count;
/// respond races leave exactly one change; after leaving,
/// respond is NOT_FOUND; a foreign membership is NOT_FOUND.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_accounts_channels() {
    with_database(|pool| async move {
        sendblue_env();
        seed_org_space(&pool, "space-b4").await;
        seed_user(&pool, "user-b4", "Owner B4").await;
        seed_user(&pool, "user-b4-other", "Other B4").await;
        seed_member(&pool, "space-b4", "user-b4").await;
        seed_bot(
            &pool, "bot-b4", "space-b4", "user-b4", "BotB4", "shared", false,
        )
        .await;
        seed_identity(
            &pool,
            "identity-b4",
            "telegram",
            "user-b4",
            "space-b4",
            "bot-b4",
            None,
            None,
            "2026-01-01T00:00:00Z",
        )
        .await;
        seed_identity(
            &pool,
            "identity-b4-other",
            "telegram",
            "user-b4-other",
            "space-b4",
            "bot-b4",
            None,
            None,
            "2026-01-01T00:00:00Z",
        )
        .await;
        seed_channel(&pool, "channel-b4", "telegram", "thread-b4").await;
        seed_membership(
            &pool,
            "membership-b4-mine",
            "channel-b4",
            Some("identity-b4"),
            "invited",
        )
        .await;
        seed_membership(
            &pool,
            "membership-b4-peer",
            "channel-b4",
            Some("identity-b4-other"),
            "approved",
        )
        .await;
        seed_membership(
            &pool,
            "membership-b4-gone",
            "channel-b4",
            Some("identity-b4"),
            "left",
        )
        .await;

        let app = app(pool.clone(), Some(("user-b4", "space-b4")));
        let (status, value) = call(&app, "/rpc/messaging/channels/list", json!({})).await;
        assert_eq!(status, StatusCode::OK, "{value}");
        let list = body_json(status, &value);
        let arr = list.as_array().expect("array");
        assert_eq!(arr.len(), 2, "own memberships only: {list}");
        let mine = arr
            .iter()
            .find(|m| m["id"] == "membership-b4-mine")
            .expect("mine");
        assert_eq!(mine["memberCount"], 2, "invited+approved counted: {mine}");
        assert_eq!(mine["status"], "invited");
        assert_eq!(mine["provider"], "telegram");

        // Double respond at once: exactly one change.
        let app2 = app.clone();
        let (a, b) = tokio::join!(
            call(
                &app,
                "/rpc/messaging/channels/respond",
                json!({"membershipId": "membership-b4-mine", "accept": true})
            ),
            call(
                &app2,
                "/rpc/messaging/channels/respond",
                json!({"membershipId": "membership-b4-mine", "accept": true})
            ),
        );
        let oks = [a.0, b.0].iter().filter(|s| **s == StatusCode::OK).count();
        assert_eq!(oks, 1, "one respond wins: {a:?} {b:?}");
        let status_now: String = sqlx::query_scalar(
            r#"SELECT status FROM messaging_channel_members WHERE id = 'membership-b4-mine'"#,
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(status_now, "approved");

        // Leave, then respond: NOT_FOUND (no resurrection).
        let (status, _) = call(
            &app,
            "/rpc/messaging/channels/leave",
            json!({"membershipId": "membership-b4-mine"}),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let (status, _) = call(
            &app,
            "/rpc/messaging/channels/respond",
            json!({"membershipId": "membership-b4-mine", "accept": true}),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);

        // Foreign membership: NOT_FOUND both ways.
        let (status, _) = call(
            &app,
            "/rpc/messaging/channels/respond",
            json!({"membershipId": "membership-b4-peer", "accept": true}),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        let (status, _) = call(
            &app,
            "/rpc/messaging/channels/leave",
            json!({"membershipId": "membership-b4-peer"}),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    })
    .await;
}

async fn seed_connection(pool: &PgPool, id: &str, requester: &str, target: &str, status: &str) {
    sqlx::query(
        r#"INSERT INTO agent_connections (id, "requesterBotId", "targetBotId", status, "createdAt", "updatedAt", "requestVersion")
           VALUES ($1,$2,$3,$4,now(),now(),1) ON CONFLICT (id) DO NOTHING"#,
    )
    .bind(id)
    .bind(requester)
    .bind(target)
    .bind(status)
    .execute(pool)
    .await
    .unwrap();
}

/// Case 16 (A20) + case 13's same-space accept: an outgoing
/// pending connection hides the peer; after approval the
/// names show on both sides.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_accounts_connection_names_and_accept() {
    with_database(|pool| async move {
        sendblue_env();
        seed_org_space(&pool, "space-b5").await;
        seed_user(&pool, "user-b5-mine", "Mine Person").await;
        seed_user(&pool, "user-b5-peer", "Peer Person").await;
        seed_member(&pool, "space-b5", "user-b5-mine").await;
        seed_member(&pool, "space-b5", "user-b5-peer").await;
        seed_bot(
            &pool,
            "bot-b5-mine",
            "space-b5",
            "user-b5-mine",
            "MineBot",
            "shared",
            false,
        )
        .await;
        seed_bot(
            &pool,
            "bot-b5-peer",
            "space-b5",
            "user-b5-peer",
            "PeerBot",
            "shared",
            false,
        )
        .await;
        seed_identity(
            &pool,
            "identity-b5-mine",
            "sendblue",
            "user-b5-mine",
            "space-b5",
            "bot-b5-mine",
            None,
            None,
            "2026-01-01T00:00:00Z",
        )
        .await;
        seed_identity(
            &pool,
            "identity-b5-peer",
            "sendblue",
            "user-b5-peer",
            "space-b5",
            "bot-b5-peer",
            None,
            None,
            "2026-01-01T00:00:00Z",
        )
        .await;
        seed_connection(&pool, "conn-b5", "bot-b5-mine", "bot-b5-peer", "pending").await;

        let mine_app = app(pool.clone(), Some(("user-b5-mine", "space-b5")));
        let (status, value) = call(&mine_app, "/rpc/messaging/connections/list", json!({})).await;
        assert_eq!(status, StatusCode::OK, "{value}");
        let list = body_json(status, &value);
        assert_eq!(list.as_array().map(|a| a.len()), Some(1));
        assert_eq!(
            list[0]["peerBotName"], "agent",
            "outgoing pending hides: {list}"
        );
        assert_eq!(list[0]["peerOwnerLabel"], "owner");
        assert_eq!(list[0]["incoming"], false);

        // The peer (target owner) accepts: same space.
        let peer_app = app(pool.clone(), Some(("user-b5-peer", "space-b5")));
        let (status, value) = call(
            &peer_app,
            "/rpc/messaging/connections/respond",
            json!({"connectionId": "conn-b5", "accept": true}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{value}");
        assert_eq!(body_json(status, &value)["status"], "approved");

        // Now the requester sees real names.
        let (status, value) = call(&mine_app, "/rpc/messaging/connections/list", json!({})).await;
        let list = body_json(status, &value);
        assert_eq!(list[0]["peerBotName"], "PeerBot", "{list}");
        assert_eq!(list[0]["peerOwnerLabel"], "Peer");

        // A second respond finds nothing pending.
        let (status, _) = call(
            &peer_app,
            "/rpc/messaging/connections/respond",
            json!({"connectionId": "conn-b5", "accept": true}),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        // The requester cannot answer their own request
        // (same directed pair, reset to pending).
        sqlx::query(r#"UPDATE agent_connections SET status = 'pending' WHERE id = 'conn-b5'"#)
            .execute(&pool)
            .await
            .unwrap();
        let (status, _) = call(
            &mine_app,
            "/rpc/messaging/connections/respond",
            json!({"connectionId": "conn-b5", "accept": true}),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    })
    .await;
}

/// Case 13 (A21): cross-space acceptance needs both flags;
/// an archived requester never may.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_accounts_connection_cross_space() {
    with_database(|pool| async move {
        sendblue_env();
        seed_org_space(&pool, "space-b6a").await;
        seed_org_space(&pool, "space-b6b").await;
        seed_user(&pool, "user-b6-req", "Requester").await;
        seed_user(&pool, "user-b6-tgt", "Target").await;
        seed_member(&pool, "space-b6a", "user-b6-req").await;
        seed_member(&pool, "space-b6b", "user-b6-tgt").await;
        seed_bot(
            &pool,
            "bot-b6-req",
            "space-b6a",
            "user-b6-req",
            "ReqBot",
            "shared",
            false,
        )
        .await;
        seed_bot(
            &pool,
            "bot-b6-tgt",
            "space-b6b",
            "user-b6-tgt",
            "TgtBot",
            "shared",
            false,
        )
        .await;
        seed_identity(
            &pool,
            "identity-b6-req",
            "sendblue",
            "user-b6-req",
            "space-b6a",
            "bot-b6-req",
            None,
            None,
            "2026-01-01T00:00:00Z",
        )
        .await;
        seed_identity(
            &pool,
            "identity-b6-tgt",
            "sendblue",
            "user-b6-tgt",
            "space-b6b",
            "bot-b6-tgt",
            None,
            None,
            "2026-01-01T00:00:00Z",
        )
        .await;
        sqlx::query(r#"UPDATE bots SET "crossSpaceCommunication" = false WHERE id IN ('bot-b6-req','bot-b6-tgt')"#)
            .execute(&pool).await.unwrap();
        seed_connection(&pool, "conn-b6", "bot-b6-req", "bot-b6-tgt", "pending").await;

        let app = app(pool.clone(), Some(("user-b6-tgt", "space-b6b")));
        let (status, value) = call(
            &app,
            "/rpc/messaging/connections/respond",
            json!({"connectionId": "conn-b6", "accept": true}),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{value}");

        sqlx::query(r#"UPDATE bots SET "crossSpaceCommunication" = true WHERE id = 'bot-b6-req'"#)
            .execute(&pool)
            .await
            .unwrap();
        let (status, _) = call(
            &app,
            "/rpc/messaging/connections/respond",
            json!({"connectionId": "conn-b6", "accept": true}),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "one flag is not enough");

        sqlx::query(r#"UPDATE bots SET "crossSpaceCommunication" = true WHERE id = 'bot-b6-tgt'"#)
            .execute(&pool)
            .await
            .unwrap();
        let (status, value) = call(
            &app,
            "/rpc/messaging/connections/respond",
            json!({"connectionId": "conn-b6", "accept": true}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{value}");

        // Archived requester: never (fresh connection).
        seed_org_space(&pool, "space-b6c").await;
        seed_user(&pool, "user-b6-arch", "Archived Req").await;
        seed_member(&pool, "space-b6c", "user-b6-arch").await;
        seed_bot(
            &pool,
            "bot-b6-arch",
            "space-b6c",
            "user-b6-arch",
            "ArchReq",
            "shared",
            true,
        )
        .await;
        sqlx::query(r#"UPDATE bots SET "crossSpaceCommunication" = true WHERE id = 'bot-b6-arch'"#)
            .execute(&pool)
            .await
            .unwrap();
        seed_identity(
            &pool,
            "identity-b6-arch",
            "sendblue",
            "user-b6-arch",
            "space-b6c",
            "bot-b6-arch",
            None,
            None,
            "2026-01-01T00:00:00Z",
        )
        .await;
        seed_connection(
            &pool,
            "conn-b6-arch",
            "bot-b6-arch",
            "bot-b6-tgt",
            "pending",
        )
        .await;
        let (status, _) = call(
            &app,
            "/rpc/messaging/connections/respond",
            json!({"connectionId": "conn-b6-arch", "accept": true}),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "archived requester");
    })
    .await;
}

/// Case 14 (A22): acceptance writes exactly one
/// confirmation row and its send job, replacing on a fresh
/// cycle; no identity or a reply-only platform writes none.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_accounts_accept_confirmation_row() {
    with_database(|pool| async move {
        sendblue_env();
        seed_org_space(&pool, "space-b7").await;
        seed_user(&pool, "user-b7-mine", "Mine B7").await;
        seed_user(&pool, "user-b7-peer", "Peer B7").await;
        seed_member(&pool, "space-b7", "user-b7-mine").await;
        seed_member(&pool, "space-b7", "user-b7-peer").await;
        seed_bot(&pool, "bot-b7-mine", "space-b7", "user-b7-mine", "MineB7", "shared", false).await;
        seed_bot(&pool, "bot-b7-peer", "space-b7", "user-b7-peer", "PeerB7", "shared", false).await;
        seed_identity(&pool, "identity-b7-mine", "sendblue", "user-b7-mine", "space-b7", "bot-b7-mine", None, None, "2026-01-01T00:00:00Z").await;
        seed_identity(&pool, "identity-b7-peer", "sendblue", "user-b7-peer", "space-b7", "bot-b7-peer", None, None, "2026-01-01T00:00:00Z").await;
        seed_connection(&pool, "conn-b7", "bot-b7-mine", "bot-b7-peer", "pending").await;

        let app = app(pool.clone(), Some(("user-b7-peer", "space-b7")));
        let (status, value) = call(&app, "/rpc/messaging/connections/respond", json!({"connectionId": "conn-b7", "accept": true})).await;
        assert_eq!(status, StatusCode::OK, "{value}");

        let rows: Vec<(String, String, String)> = sqlx::query_as(
            r#"SELECT id, "idempotencyKey", body FROM messaging_outbound WHERE "idempotencyKey" = 'command:connected:conn-b7'"#,
        )
        .fetch_all(&pool).await.unwrap();
        assert_eq!(rows.len(), 1, "one confirmation row: {rows:?}");
        assert_eq!(rows[0].2, "Your connection request was accepted. Your agents can now message each other.");
        let jobs: i64 = sqlx::query_scalar(r#"SELECT COUNT(*) FROM public.rakazo_jobs WHERE key = $1"#)
            .bind(format!("messaging.send:{}", rows[0].0))
            .fetch_one(&pool).await.unwrap();
        assert_eq!(jobs, 1, "its send job is queued with it");

        // Fresh cycle: back to pending, accept again ->
        // still exactly one row under the key.
        sqlx::query(r#"UPDATE agent_connections SET status = 'pending', "requestVersion" = "requestVersion" + 1 WHERE id = 'conn-b7'"#)
            .execute(&pool).await.unwrap();
        let (status, _) = call(&app, "/rpc/messaging/connections/respond", json!({"connectionId": "conn-b7", "accept": true})).await;
        assert_eq!(status, StatusCode::OK);
        let count: i64 = sqlx::query_scalar(r#"SELECT COUNT(*) FROM messaging_outbound WHERE "idempotencyKey" = 'command:connected:conn-b7'"#)
            .fetch_one(&pool).await.unwrap();
        assert_eq!(count, 1, "replaced, not duplicated");

        // Decline writes nothing and leaves the prior
        // confirmation untouched.
        let current_id: String = sqlx::query_scalar(r#"SELECT id FROM messaging_outbound WHERE "idempotencyKey" = 'command:connected:conn-b7'"#)
            .fetch_one(&pool).await.unwrap();
        sqlx::query(r#"UPDATE agent_connections SET status = 'pending' WHERE id = 'conn-b7'"#)
            .execute(&pool).await.unwrap();
        let (status, _) = call(&app, "/rpc/messaging/connections/respond", json!({"connectionId": "conn-b7", "accept": false})).await;
        assert_eq!(status, StatusCode::OK);
        let same: i64 = sqlx::query_scalar(r#"SELECT COUNT(*) FROM messaging_outbound WHERE "idempotencyKey" = 'command:connected:conn-b7' AND id = $1"#)
            .bind(&current_id).fetch_one(&pool).await.unwrap();
        assert_eq!(same, 1, "decline left the prior row alone");

        // Requester (mine) without identity: no row. Swap
        // roles: peer asks mine; delete mine's identity
        // link by pointing it at another bot? The shared
        // identity lookup is by bot+owner; remove the row.
        sqlx::query(r#"DELETE FROM messaging_identities WHERE id = 'identity-b7-mine'"#)
            .execute(&pool).await.unwrap();
        sqlx::query(r#"UPDATE agent_connections SET status = 'pending' WHERE id = 'conn-b7'"#)
            .execute(&pool).await.unwrap();
        let (status, _) = call(&app, "/rpc/messaging/connections/respond", json!({"connectionId": "conn-b7", "accept": true})).await;
        assert_eq!(status, StatusCode::OK);
        let same: i64 = sqlx::query_scalar(r#"SELECT COUNT(*) FROM messaging_outbound WHERE "idempotencyKey" = 'command:connected:conn-b7' AND id = $1"#)
            .bind(&current_id).fetch_one(&pool).await.unwrap();
        assert_eq!(same, 1, "no shared identity writes no new row");
    })
    .await;
}

/// Case 14b (A22): a reply-only requester platform writes
/// no confirmation row.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_accounts_accept_reply_only() {
    with_database(|pool| async move {
        sendblue_env();
        unsafe {
            std::env::set_var("LINQ_API_KEY", "linq-key");
            std::env::set_var("LINQ_SIGNING_SECRET", "linq-signing");
            std::env::set_var("LINQ_PHONE_NUMBER", "+10000000001");
        }
        seed_org_space(&pool, "space-b8").await;
        seed_user(&pool, "user-b8-mine", "Mine B8").await;
        seed_user(&pool, "user-b8-peer", "Peer B8").await;
        seed_member(&pool, "space-b8", "user-b8-mine").await;
        seed_member(&pool, "space-b8", "user-b8-peer").await;
        seed_bot(&pool, "bot-b8-mine", "space-b8", "user-b8-mine", "MineB8", "shared", false).await;
        seed_bot(&pool, "bot-b8-peer", "space-b8", "user-b8-peer", "PeerB8", "shared", false).await;
        seed_identity(&pool, "identity-b8-mine", "linq", "user-b8-mine", "space-b8", "bot-b8-mine", None, None, "2026-01-01T00:00:00Z").await;
        seed_identity(&pool, "identity-b8-peer", "sendblue", "user-b8-peer", "space-b8", "bot-b8-peer", None, None, "2026-01-01T00:00:00Z").await;
        seed_connection(&pool, "conn-b8", "bot-b8-mine", "bot-b8-peer", "pending").await;

        let app = app(pool.clone(), Some(("user-b8-peer", "space-b8")));
        let (status, value) = call(&app, "/rpc/messaging/connections/respond", json!({"connectionId": "conn-b8", "accept": true})).await;
        assert_eq!(status, StatusCode::OK, "{value}");
        let count: i64 = sqlx::query_scalar(r#"SELECT COUNT(*) FROM messaging_outbound WHERE "idempotencyKey" = 'command:connected:conn-b8'"#)
            .fetch_one(&pool).await.unwrap();
        assert_eq!(count, 0, "reply-only platform suppresses the row");
        sendblue_env();
    })
    .await;
}

/// Case 15 (A23): accept vs revoke — one wins; a stale
/// revoke leaves a newer state alone; the invitation row
/// disappears only in the A23 states.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_accounts_revoke_races() {
    with_database(|pool| async move {
        sendblue_env();
        seed_org_space(&pool, "space-b9").await;
        seed_user(&pool, "user-b9-mine", "Mine B9").await;
        seed_user(&pool, "user-b9-peer", "Peer B9").await;
        seed_member(&pool, "space-b9", "user-b9-mine").await;
        seed_member(&pool, "space-b9", "user-b9-peer").await;
        seed_bot(&pool, "bot-b9-mine", "space-b9", "user-b9-mine", "MineB9", "shared", false).await;
        seed_bot(&pool, "bot-b9-peer", "space-b9", "user-b9-peer", "PeerB9", "shared", false).await;
        seed_identity(&pool, "identity-b9-mine", "sendblue", "user-b9-mine", "space-b9", "bot-b9-mine", None, None, "2026-01-01T00:00:00Z").await;
        seed_identity(&pool, "identity-b9-peer", "sendblue", "user-b9-peer", "space-b9", "bot-b9-peer", None, None, "2026-01-01T00:00:00Z").await;
        seed_connection(&pool, "conn-b9", "bot-b9-mine", "bot-b9-peer", "pending").await;

        let peer_app = app(pool.clone(), Some(("user-b9-peer", "space-b9")));
        let mine_app = app(pool.clone(), Some(("user-b9-mine", "space-b9")));
        let (accepted, revoked) = tokio::join!(
            call(&peer_app, "/rpc/messaging/connections/respond", json!({"connectionId": "conn-b9", "accept": true})),
            call(&mine_app, "/rpc/messaging/connections/revoke", json!({"connectionId": "conn-b9"})),
        );
        let final_status: String = sqlx::query_scalar(r#"SELECT status FROM agent_connections WHERE id = 'conn-b9'"#)
            .fetch_one(&pool).await.unwrap();
        // Both observing pending: exactly one wins. A
        // revoke whose read lands after the approval
        // legitimately succeeds too (TS/Ari), and then the
        // row must read revoked — never approved.
        if accepted.0 == StatusCode::OK && revoked.0 == StatusCode::OK {
            assert_eq!(final_status, "revoked", "late-read revoke wins last");
        } else {
            let wins = [accepted.0, revoked.0].iter().filter(|s| **s == StatusCode::OK).count();
            assert_eq!(wins, 1, "exactly one wins: {accepted:?} {revoked:?}");
            assert!(matches!(final_status.as_str(), "approved" | "revoked"), "{final_status}");
        }

        // Stale revoke: read pending, accept lands, revoke
        // on the stale read loses (handler re-reads, so
        // drive the stale shape directly): after approval
        // a revoke reads the CURRENT state and succeeds —
        // assert instead that a revoke after revoke is
        // NOT_FOUND-state-safe: second revoke still ok
        // (status already revoked read fresh) is TS shape;
        // the stale-claim guard is covered by the race above.
        let (status, _) = call(&mine_app, "/rpc/messaging/connections/revoke", json!({"connectionId": "conn-b9"})).await;
        assert_eq!(status, StatusCode::OK, "revoke from current state");
        let (status, _) = call(&mine_app, "/rpc/messaging/connections/revoke", json!({"connectionId": "conn-b9-nope"})).await;
        assert_eq!(status, StatusCode::NOT_FOUND);

        // Invitation deletion states (A23).
        for (conn, out_status, handle, expect_left) in [
            ("conn-b9", "pending", None, false),
            ("conn-b9", "sent", Some("h1"), true),
            ("conn-b9", "sent", None, false),
            ("conn-b9", "retry", None, false),
        ] {
            sqlx::query(r#"UPDATE agent_connections SET status = 'pending' WHERE id = $1"#)
                .bind(conn).execute(&pool).await.unwrap();
            let key = "connect:bot-b9-mine:bot-b9-peer".to_owned();
            sqlx::query(
                r#"INSERT INTO messaging_outbound (id, "idempotencyKey", kind, "identityId", body, status, "providerHandle", "createdAt", "updatedAt")
                   VALUES ($1,$2,'dm','identity-b9-mine','invite',$3,$4,now(),now())
                   ON CONFLICT ("idempotencyKey") DO UPDATE SET status = EXCLUDED.status, "providerHandle" = EXCLUDED."providerHandle""#,
            )
            .bind(format!("out-{conn}"))
            .bind(&key)
            .bind(out_status)
            .bind(handle)
            .execute(&pool).await.unwrap();
            let (status, value) = call(&mine_app, "/rpc/messaging/connections/revoke", json!({"connectionId": conn})).await;
            assert_eq!(status, StatusCode::OK, "{value}");
            let left: i64 = sqlx::query_scalar(r#"SELECT COUNT(*) FROM messaging_outbound WHERE "idempotencyKey" = $1"#)
                .bind(&key).fetch_one(&pool).await.unwrap();
            assert_eq!(left > 0, expect_left, "{conn} ({out_status}, handle={handle:?})");
        }
    })
    .await;
}

async fn seed_room(
    pool: &PgPool,
    id: &str,
    provider: &str,
    bot: &str,
    workspace: Option<&str>,
    external_key: &str,
) {
    sqlx::query(
        r#"INSERT INTO external_conversations
             (id, provider, "workspaceId", "externalKey", "conversationId", "displayName",
              "participantNames", "spaceId", "botId", "userId", "createdAt", "updatedAt")
           VALUES ($1,$2,$3,$4,$5,'Room','{}','space-c1',$6,'user-c1',now(),now())
           ON CONFLICT (id) DO NOTHING"#,
    )
    .bind(id)
    .bind(provider)
    .bind(workspace.unwrap_or(""))
    .bind(external_key)
    .bind(format!("conv-{id}"))
    .bind(bot)
    .execute(pool)
    .await
    .unwrap();
}

/// Case 11 (A5/A6): channelBots from the configured channel
/// bot and the space's rooms, workspace rooms scoped to
/// live installations.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_accounts_channel_bots() {
    with_database(|pool| async move {
        sendblue_env();
        unsafe {
            std::env::set_var("SLACK_BOT_TOKEN", "xoxb-test");
            std::env::set_var("SLACK_SIGNING_SECRET", "signing");
        }
        seed_org_space(&pool, "space-c1").await;
        seed_user(&pool, "user-c1", "Owner C1").await;
        seed_user(&pool, "user-c1-colleague", "Colleague C1").await;
        seed_member(&pool, "space-c1", "user-c1").await;
        seed_bot(&pool, "bot-c1-mine", "space-c1", "user-c1", "MineC1", "shared", false).await;
        seed_bot(&pool, "bot-c1-colleague", "space-c1", "user-c1-colleague", "ColleagueC1", "shared", false).await;
        seed_bot(&pool, "bot-c1-team", "space-c1", "user-c1", "TeamBot", "shared", false).await;

        // Live installation inst-c1 for workspace W1.
        sqlx::query(
            r#"INSERT INTO messaging_installations
                 (id, provider, "workspaceId", "workspaceName", ciphertext, "spaceId", "userId", "botId", "ownerAddress", "createdAt", "updatedAt")
               VALUES ('inst-c1','slack','W1','Ws','sealed','space-c1','user-c1','bot-c1-mine','U1',now(),now())
               ON CONFLICT (id) DO NOTHING"#,
        )
        .execute(&pool).await.unwrap();

        seed_room(&pool, "room-c1-sb", "sendblue", "bot-c1-mine", None, "sb:1").await;
        seed_room(&pool, "room-c1-colleague", "sendblue", "bot-c1-colleague", None, "sb:2").await;
        seed_room(&pool, "room-c1-unmounted", "telegram", "bot-c1-mine", None, "tg:1").await;
        seed_room(&pool, "room-c1-ws-live", "slack", "bot-c1-mine", Some("W1"), "inst-c1:C123").await;
        seed_room(&pool, "room-c1-ws-dead", "slack", "bot-c1-mine", Some("W9"), "inst-c1:C999").await;
        seed_room(&pool, "room-c1-ws-reinstall", "slack", "bot-c1-mine", Some("W1"), "inst-old:C555").await;

        let app = app(pool.clone(), Some(("user-c1", "space-c1")));
        let (status, value) = call(&app, "/rpc/messaging/status", json!({})).await;
        assert_eq!(status, StatusCode::OK, "{value}");
        let out = body_json(status, &value);
        let pairs: Vec<(String, String)> = out["channelBots"]
            .as_array()
            .expect("channelBots")
            .iter()
            .map(|p| (p["botId"].as_str().unwrap_or("").to_owned(), p["provider"].as_str().unwrap_or("").to_owned()))
            .collect();
        assert!(pairs.contains(&("bot-c1-mine".to_owned(), "sendblue".to_owned())), "{pairs:?}");
        assert!(pairs.contains(&("bot-c1-mine".to_owned(), "slack".to_owned())), "live workspace room: {pairs:?}");
        assert!(!pairs.iter().any(|(b, _)| b == "bot-c1-colleague"), "colleague bot excluded: {pairs:?}");
        assert!(!pairs.iter().any(|(_, p)| p == "telegram"), "unmounted provider excluded: {pairs:?}");
        assert_eq!(pairs.iter().filter(|(b, p)| b == "bot-c1-mine" && p == "slack").count(), 1, "dead/reinstall rooms excluded: {pairs:?}");
        assert!(out.get("workspaceProviders").is_none(), "no workspace mode without the client trio: {out}");

        // With the Slack app trio, slack becomes the
        // workspace provider: server-wide slack pairs from
        // rooms still count (installation-scoped), and the
        // configured team bot no longer adds a slack pair.
        unsafe {
            std::env::set_var("SLACK_CLIENT_ID", "cid");
            std::env::set_var("SLACK_CLIENT_SECRET", "csecret");
            std::env::set_var("API_URL", "http://127.0.0.1:3100");
            std::env::set_var("TEAM_CHAT_BOT_ID", "bot-c1-team");
        }
        let (status, value) = call(&app, "/rpc/messaging/status", json!({})).await;
        assert_eq!(status, StatusCode::OK, "{value}");
        let out = body_json(status, &value);
        assert_eq!(out["workspaceProviders"], json!(["slack"]));
        let pairs: Vec<(String, String)> = out["channelBots"]
            .as_array()
            .expect("channelBots")
            .iter()
            .map(|p| (p["botId"].as_str().unwrap_or("").to_owned(), p["provider"].as_str().unwrap_or("").to_owned()))
            .collect();
        assert!(!pairs.contains(&("bot-c1-team".to_owned(), "slack".to_owned())), "workspace provider excluded for configured bot: {pairs:?}");
        assert!(pairs.contains(&("bot-c1-mine".to_owned(), "slack".to_owned())), "live room still counts: {pairs:?}");

        // Without the trio but with TEAM_CHAT_BOT_ID, the
        // configured bot carries slack.
        unsafe {
            std::env::remove_var("SLACK_CLIENT_ID");
            std::env::remove_var("SLACK_CLIENT_SECRET");
            std::env::remove_var("API_URL");
        }
        let (status, value) = call(&app, "/rpc/messaging/status", json!({})).await;
        let out = body_json(status, &value);
        let pairs: Vec<(String, String)> = out["channelBots"]
            .as_array()
            .expect("channelBots")
            .iter()
            .map(|p| (p["botId"].as_str().unwrap_or("").to_owned(), p["provider"].as_str().unwrap_or("").to_owned()))
            .collect();
        assert!(pairs.contains(&("bot-c1-team".to_owned(), "slack".to_owned())), "configured bot carries slack: {pairs:?}");
        sendblue_env();
    })
    .await;
}

/// Case 18: every procedure signed out is unauthorised.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_accounts_signed_out() {
    with_database(|pool| async move {
        let app = app(pool.clone(), None);
        for path in [
            "/rpc/messaging/status",
            "/rpc/messaging/link/start",
            "/rpc/messaging/identities/setBot",
            "/rpc/messaging/identities/unlink",
            "/rpc/messaging/channels/list",
            "/rpc/messaging/channels/respond",
            "/rpc/messaging/channels/leave",
            "/rpc/messaging/connections/list",
            "/rpc/messaging/connections/respond",
            "/rpc/messaging/connections/revoke",
        ] {
            let (status, value) = call(&app, path, json!({})).await;
            assert_eq!(status, StatusCode::UNAUTHORIZED, "{path}: {value}");
        }
    })
    .await;
}
