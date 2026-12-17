//! ORG-5 gated PG acceptance: space invite links over
//! Postgres (plan tests 1-10). Create and cancel ride
//! the rpc_orgs_pg mount with the ORG-4 scope check;
//! preview and accept find everything through the
//! token hash. Each test runs in its own template
//! database copy.

use std::collections::HashMap;
use std::sync::Arc;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use sqlx::PgPool;
use tower::ServiceExt;

use rakazo_adapters::{EmulatorEmail, SharedMailer};
use rakazo_api::auth_guard::{ActorContext, ActorResolver, SignedInGuard};
use rakazo_api::auth_routes::AuthMailQueue;
use rakazo_api::rpc_bts;
use rakazo_api::rpc_orgs_pg::{OrgsPgState, router_with_guard};
use rakazo_api::store_pg::PgStore;
use rakazo_contracts::ids::Actor;

#[path = "../src/pg_test_schema.rs"]
mod pg_test_schema;

/// HMAC recipient key for secret "test-secret" and
/// "person@example.test" (openssl-computed, as ORG-3).
const RECIPIENT_PERSON: &str =
    "1450f77781a1cb8dcb693a2d404a7028c79dcb10677c895fb395290b1b8fa8f2";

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

fn actor(user: &str, space: &str, email: &str) -> Actor {
    Actor {
        user_id: rakazo_contracts::ids::Id::new(user.to_owned()).unwrap(),
        space_id: rakazo_contracts::ids::Id::new(space.to_owned()).unwrap(),
        email: email.into(),
        is_deployment_owner: false,
    }
}

fn mount_orgs(
    pool: &PgPool,
    actors: Vec<(&str, Actor)>,
    mail: AuthMailQueue,
    sends_email: bool,
) -> axum::Router {
    let mut tokens = HashMap::new();
    for (token, actor) in actors {
        let ctx = ActorContext {
            actor,
            session_id: Some("session_1".into()),
            space_paused: Some(false),
            user_labs: vec![],
            browser_session_cookie: None,
            native_session_id: None,
        };
        tokens.insert(token.to_owned(), ctx);
    }
    let guard = SignedInGuard::new(ActorResolver::static_map(tokens));
    router_with_guard(
        OrgsPgState::new(
            pool.clone(),
            "https://example.test".to_string(),
            mail,
            "test-secret".to_string(),
            sends_email,
        ),
        guard,
    )
}

fn no_mail_mount(pool: &PgPool, actors: Vec<(&str, Actor)>) -> axum::Router {
    mount_orgs(pool, actors, AuthMailQueue::from_process(), false)
}

fn emulator_queue() -> (Arc<EmulatorEmail>, AuthMailQueue) {
    let emu = Arc::new(EmulatorEmail::new());
    let shared: SharedMailer = emu.clone();
    (emu, AuthMailQueue::new(shared))
}

fn mount_bts(pool: &PgPool, actors: Vec<(&str, Actor)>) -> axum::Router {
    let mut tokens = HashMap::new();
    for (token, actor) in actors {
        let ctx = ActorContext {
            actor,
            session_id: Some("session_1".into()),
            space_paused: Some(false),
            user_labs: vec![],
            browser_session_cookie: None,
            native_session_id: None,
        };
        tokens.insert(token.to_owned(), ctx);
    }
    let guard = SignedInGuard::new(ActorResolver::static_map(tokens));
    rpc_bts::router_with_guard_pg(Arc::new(PgStore::new(pool.clone())), guard)
}

async fn post(
    app: &axum::Router,
    token: &str,
    space: &str,
    path: &str,
    body: Value,
) -> (StatusCode, Value) {
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(path)
                .header("content-type", "application/json")
                .header("x-rakazo-space-id", space)
                .header("authorization", format!("Bearer {token}"))
                .body(Body::from(body.to_string()))
                .expect("request builds"),
        )
        .await
        .expect("router responds");
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("read body");
    (
        status,
        serde_json::from_slice(&bytes).expect("body is JSON"),
    )
}

async fn post_anon(app: &axum::Router, path: &str, body: Value) -> StatusCode {
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(path)
                .header("content-type", "application/json")
                .body(Body::from(body.to_string()))
                .expect("request builds"),
        )
        .await
        .expect("router responds");
    response.status()
}

async fn add_user(pool: &PgPool, user: &str, name: &str, email: &str, verified: bool) {
    sqlx::query(
        r#"INSERT INTO "user" ("id", "name", "email", "emailVerified", timezone, "createdAt", "updatedAt")
           VALUES ($1, $2, $3, $4, 'UTC', now(), now())
           ON CONFLICT (id) DO NOTHING"#,
    )
    .bind(user)
    .bind(name)
    .bind(email)
    .bind(verified)
    .execute(pool)
    .await
    .unwrap();
}

/// An organization whose default space has the
/// organization id, with the owner's rows.
async fn add_org(pool: &PgPool, tag: &str, owner: &str, org_name: &str) -> String {
    let run = nonce();
    let org = format!("org-{tag}-{run}");
    sqlx::query(
        r#"INSERT INTO organization (id, slug, name, "createdAt")
           VALUES ($1, $2, $3, now())"#,
    )
    .bind(&org)
    .bind(format!("slug-{tag}-{run}"))
    .bind(org_name)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        r#"INSERT INTO member ("id", "organizationId", "userId", role, "createdAt")
           VALUES ($1, $2, $3, 'owner', now())"#,
    )
    .bind(format!("member-{org}"))
    .bind(&org)
    .bind(owner)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        r#"INSERT INTO spaces (id, "organizationId", name, "isDefault", "createdAt")
           VALUES ($1, $1, 'Default', true, now())"#,
    )
    .bind(&org)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        r#"INSERT INTO space_members ("id", "spaceId", "organizationId", "userId", role, "createdAt")
           VALUES ($1, $2, $2, $3, 'owner', now())"#,
    )
    .bind(format!("sm-{org}"))
    .bind(&org)
    .bind(owner)
    .execute(pool)
    .await
    .unwrap();
    org
}

async fn add_member(pool: &PgPool, org: &str, user: &str, role: &str) {
    let member_id = format!("member-{org}-{user}");
    sqlx::query(
        r#"INSERT INTO member ("id", "organizationId", "userId", role, "createdAt")
           VALUES ($1, $2, $3, $4, now())"#,
    )
    .bind(&member_id)
    .bind(org)
    .bind(user)
    .bind(role)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(r#"DELETE FROM space_members WHERE id = 'default-space-member:' || $1"#)
        .bind(&member_id)
        .execute(pool)
        .await
        .unwrap();
}

async fn add_space(pool: &PgPool, org: &str, name: &str) -> String {
    let space = format!("space-{}-{name}", nonce());
    sqlx::query(
        r#"INSERT INTO spaces (id, "organizationId", name, "createdAt")
           VALUES ($1, $2, $3, now())"#,
    )
    .bind(&space)
    .bind(org)
    .bind(name)
    .execute(pool)
    .await
    .unwrap();
    space
}

async fn add_space_member(pool: &PgPool, org: &str, space: &str, user: &str, role: &str) {
    sqlx::query(
        r#"INSERT INTO space_members ("id", "spaceId", "organizationId", "userId", role, "createdAt")
           VALUES ($1, $2, $3, $4, $5, now())
           ON CONFLICT ("spaceId", "userId") DO NOTHING"#,
    )
    .bind(format!("sm-{space}-{user}"))
    .bind(space)
    .bind(org)
    .bind(user)
    .bind(role)
    .execute(pool)
    .await
    .unwrap();
}

async fn create_link(
    app: &axum::Router,
    token: &str,
    space_header: &str,
    space: &str,
    email: Option<&str>,
) -> (StatusCode, Value) {
    let mut input = json!({ "spaceId": space });
    if let Some(email) = email {
        input["email"] = json!(email);
    }
    post(app, token, space_header, "/rpc/spaces/invites/create", input).await
}

fn token_of(body: &Value) -> String {
    body["json"]["url"]
        .as_str()
        .unwrap()
        .rsplit('/')
        .next()
        .unwrap()
        .to_string()
}

fn sha256_hex(text: &str) -> String {
    Sha256::digest(text.as_bytes())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// Plan test 1 (V1, V7, V10, V12-V18): the owner creates
/// a link into a non-default space; an outsider previews
/// and accepts, becoming a guest member of the
/// organization in that space alone, visible in their
/// space list after a remount.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_space_invite_happy_path() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let owner = format!("owner-{}", nonce());
        add_user(&pool, &owner, "Olivia Owner", "owner@example.test", true).await;
        let org = add_org(&pool, "happy", &owner, "Happy Org").await;
        let space = add_space(&pool, &org, "Clubhouse").await;
        add_space_member(&pool, &org, &space, &owner, "owner").await;
        let outsider = format!("outsider-{}", nonce());
        add_user(&pool, &outsider, "Ollie Outsider", "ollie@example.test", true).await;
        let home = add_org(&pool, "outhome", &outsider, "Ollie Home").await;

        let app = no_mail_mount(
            &pool,
            vec![
                ("owner-tok", actor(&owner, &org, "owner@example.test")),
                ("outsider-tok", actor(&outsider, &home, "ollie@example.test")),
            ],
        );
        let (status, created) = create_link(&app, "owner-tok", &org, &space, None).await;
        assert_eq!(status, StatusCode::OK, "{created}");
        assert!(created["json"]["url"].as_str().unwrap().starts_with("https://example.test/invite/"));
        assert!(created["json"]["expiresAt"].as_str().is_some());
        assert!(created["json"].get("emailed").is_none(), "no address, no emailed key: {created}");
        let token = token_of(&created);

        let (status, preview) = post(
            &app,
            "outsider-tok",
            &home,
            "/rpc/spaces/invites/preview",
            json!({ "token": token }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{preview}");
        assert_eq!(preview["json"]["spaceId"], space);
        assert_eq!(preview["json"]["spaceName"], "Clubhouse");
        assert_eq!(preview["json"]["inviterName"], "Olivia Owner");
        assert_eq!(preview["json"]["alreadyMember"], false);

        let (status, accepted) = post(
            &app,
            "outsider-tok",
            &home,
            "/rpc/spaces/invites/accept",
            json!({ "token": token }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{accepted}");
        assert_eq!(accepted["json"]["spaceId"], space);

        // Guest member row, one space row, no default row.
        let role: String = sqlx::query_scalar(
            r#"SELECT role FROM member WHERE "organizationId" = $1 AND "userId" = $2"#,
        )
        .bind(&org)
        .bind(&outsider)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(role, "guest");
        let memberships: Vec<String> = sqlx::query_scalar(
            r#"SELECT "spaceId" FROM space_members
               WHERE "organizationId" = $1 AND "userId" = $2"#,
        )
        .bind(&org)
        .bind(&outsider)
        .fetch_all(&pool)
        .await
        .unwrap();
        assert_eq!(memberships, vec![space.clone()]);
        let link: (Option<String>, Option<String>) = sqlx::query_as(
            r#"SELECT "acceptedByUserId", "tokenHash" FROM space_invites
               WHERE "spaceId" = $1"#,
        )
        .bind(&space)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(link.0.as_deref(), Some(outsider.as_str()));
        assert_eq!(link.1.as_deref(), Some(sha256_hex(&token).as_str()));
        let audits: i64 = sqlx::query_scalar(
            r#"SELECT count(*) FROM audit_events WHERE action = 'space.member.joined'
               AND "spaceId" = $1 AND "actorId" = $2"#,
        )
        .bind(&space)
        .bind(&outsider)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(audits, 1);

        // Their space list shows the joined space after a
        // remount (the rpc_bts PG list, ORG-8's predecessor).
        let bts = mount_bts(
            &pool,
            vec![("outsider-tok", actor(&outsider, &space, "ollie@example.test"))],
        );
        let (status, body) = post(&bts, "outsider-tok", &space, "/rpc/spaces/list", json!({})).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let ids: Vec<&str> = body["json"]["spaces"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|s| s["id"].as_str())
            .collect();
        assert!(ids.contains(&space.as_str()), "listed: {ids:?}");
    })
    .await;
}

/// Plan test 3 (V10, V13): a second person gets 404, the
/// first person reopens their used link, and loses it
/// once removed from the space. An expired link is 404.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_space_invite_reuse_rules() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let owner = format!("owner-{}", nonce());
        add_user(&pool, &owner, "Olivia Owner", "owner@example.test", true).await;
        let org = add_org(&pool, "reuse", &owner, "Reuse Org").await;
        let space = add_space(&pool, &org, "Clubhouse").await;
        add_space_member(&pool, &org, &space, &owner, "owner").await;
        let first = format!("first-{}", nonce());
        add_user(&pool, &first, "Fiona First", "fiona@example.test", true).await;
        let first_home = add_org(&pool, "firsthome", &first, "Fiona Home").await;
        let second = format!("second-{}", nonce());
        add_user(&pool, &second, "Sam Second", "sam@example.test", true).await;
        let second_home = add_org(&pool, "secondhome", &second, "Sam Home").await;

        let app = no_mail_mount(
            &pool,
            vec![
                ("owner-tok", actor(&owner, &org, "owner@example.test")),
                ("first-tok", actor(&first, &first_home, "fiona@example.test")),
                ("second-tok", actor(&second, &second_home, "sam@example.test")),
            ],
        );
        let (status, created) = create_link(&app, "owner-tok", &org, &space, None).await;
        assert_eq!(status, StatusCode::OK, "{created}");
        let token = token_of(&created);
        let (status, accepted) = post(
            &app,
            "first-tok",
            &first_home,
            "/rpc/spaces/invites/accept",
            json!({ "token": token }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{accepted}");

        // Second person: the one not-found answer.
        let (status, body) = post(
            &app,
            "second-tok",
            &second_home,
            "/rpc/spaces/invites/accept",
            json!({ "token": token }),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
        assert_eq!(body["message"], "This invite link is invalid or has expired");

        // The first person reopens it and re-accepts: the
        // space id, no second join.
        let (status, preview) = post(
            &app,
            "first-tok",
            &first_home,
            "/rpc/spaces/invites/preview",
            json!({ "token": token }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{preview}");
        assert_eq!(preview["json"]["alreadyMember"], true);
        let (status, again) = post(
            &app,
            "first-tok",
            &first_home,
            "/rpc/spaces/invites/accept",
            json!({ "token": token }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{again}");
        assert_eq!(again["json"]["spaceId"], space);

        // Removed from the space, the used link is dead.
        sqlx::query(
            r#"DELETE FROM space_members WHERE "spaceId" = $1 AND "userId" = $2"#,
        )
        .bind(&space)
        .bind(&first)
        .execute(&pool)
        .await
        .unwrap();
        let (status, body) = post(
            &app,
            "first-tok",
            &first_home,
            "/rpc/spaces/invites/preview",
            json!({ "token": token }),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");

        // An expired link is the same answer.
        let (status, created2) = create_link(&app, "owner-tok", &org, &space, None).await;
        assert_eq!(status, StatusCode::OK, "{created2}");
        let token2 = token_of(&created2);
        sqlx::query(r#"UPDATE space_invites SET "expiresAt" = now() - interval '1 hour' WHERE "tokenHash" = $1"#)
            .bind(sha256_hex(&token2))
            .execute(&pool)
            .await
            .unwrap();
        let (status, body) = post(
            &app,
            "second-tok",
            &second_home,
            "/rpc/spaces/invites/preview",
            json!({ "token": token2 }),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    })
    .await;
}

/// Plan test 4 (V3, V9): twenty open links cap the next;
/// cancel frees the space again and used links stay.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_space_invite_open_limit_and_cancel() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let owner = format!("owner-{}", nonce());
        add_user(&pool, &owner, "Olivia Owner", "owner@example.test", true).await;
        let org = add_org(&pool, "caporg", &owner, "Cap Org").await;
        let space = add_space(&pool, &org, "Clubhouse").await;
        add_space_member(&pool, &org, &space, &owner, "owner").await;
        let app = no_mail_mount(
            &pool,
            vec![("owner-tok", actor(&owner, &org, "owner@example.test"))],
        );
        let mut first_token = String::new();
        for i in 0..20 {
            let (status, body) = create_link(&app, "owner-tok", &org, &space, None).await;
            assert_eq!(status, StatusCode::OK, "link {i}: {body}");
            if i == 0 {
                first_token = token_of(&body);
            }
        }
        let (status, body) = create_link(&app, "owner-tok", &org, &space, None).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(
            body["message"],
            "Too many open invite links; wait for some to be used or expire"
        );

        // Cancel frees the space; a fresh link fits.
        let (status, body) = post(
            &app,
            "owner-tok",
            &org,
            "/rpc/spaces/invites/cancel",
            json!({ "spaceId": space }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["json"]["ok"], true);
        let (status, body) = create_link(&app, "owner-tok", &org, &space, None).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let kept_token = token_of(&body);

        // Use the kept link, cancel again: the used row stays.
        let joiner = format!("joiner-{}", nonce());
        add_user(&pool, &joiner, "Jo Joiner", "jo@example.test", true).await;
        let joiner_home = add_org(&pool, "joinerhome", &joiner, "Jo Home").await;
        let app2 = no_mail_mount(
            &pool,
            vec![
                ("owner-tok", actor(&owner, &org, "owner@example.test")),
                ("joiner-tok", actor(&joiner, &joiner_home, "jo@example.test")),
            ],
        );
        let (status, body) = post(
            &app2,
            "joiner-tok",
            &joiner_home,
            "/rpc/spaces/invites/accept",
            json!({ "token": kept_token }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let (status, body) = post(
            &app2,
            "owner-tok",
            &org,
            "/rpc/spaces/invites/cancel",
            json!({ "spaceId": space }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let rows: Vec<(String, Option<String>)> = sqlx::query_as(
            r#"SELECT "tokenHash", "acceptedByUserId" FROM space_invites
               WHERE "spaceId" = $1 ORDER BY "createdAt""#,
        )
        .bind(&space)
        .fetch_all(&pool)
        .await
        .unwrap();
        assert_eq!(rows.len(), 1, "only the used link stays: {rows:?}");
        assert_eq!(rows[0].0, sha256_hex(&kept_token));
        assert_eq!(rows[0].1.as_deref(), Some(joiner.as_str()));
        let _ = first_token;
        // Cancel audits even when nothing was deleted.
        let audits: i64 = sqlx::query_scalar(
            r#"SELECT count(*) FROM audit_events WHERE action = 'space.invites.cancelled'
               AND "spaceId" = $1"#,
        )
        .bind(&space)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(audits, 2);
    })
    .await;
}

/// Plan test 5 (V16, V17): a link into the default space
/// lands the joiner with role `member`, not the role
/// the trigger copied from their guest member row.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_space_invite_into_default_space() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let owner = format!("owner-{}", nonce());
        add_user(&pool, &owner, "Olivia Owner", "owner@example.test", true).await;
        let org = add_org(&pool, "deforg", &owner, "Default Org").await;
        let joiner = format!("joiner-{}", nonce());
        add_user(&pool, &joiner, "Jo Joiner", "jo@example.test", true).await;
        let home = add_org(&pool, "defhome", &joiner, "Jo Home").await;
        let app = no_mail_mount(
            &pool,
            vec![
                ("owner-tok", actor(&owner, &org, "owner@example.test")),
                ("joiner-tok", actor(&joiner, &home, "jo@example.test")),
            ],
        );
        // The invite is into the default space (id == org).
        let (status, created) = create_link(&app, "owner-tok", &org, &org, None).await;
        assert_eq!(status, StatusCode::OK, "{created}");
        let (status, accepted) = post(
            &app,
            "joiner-tok",
            &home,
            "/rpc/spaces/invites/accept",
            json!({ "token": token_of(&created) }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{accepted}");
        assert_eq!(accepted["json"]["spaceId"], org);
        let rows: Vec<String> = sqlx::query_scalar(
            r#"SELECT role FROM space_members
               WHERE "organizationId" = $1 AND "userId" = $2"#,
        )
        .bind(&org)
        .bind(&joiner)
        .fetch_all(&pool)
        .await
        .unwrap();
        assert_eq!(rows, vec!["member".to_string()]);
        let member_role: String = sqlx::query_scalar(
            r#"SELECT role FROM member WHERE "organizationId" = $1 AND "userId" = $2"#,
        )
        .bind(&org)
        .bind(&joiner)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(member_role, "guest");
    })
    .await;
}

/// Plan test 6 (V4, V11): allowed domains at create and
/// at join; a full member passes from any domain; a
/// domain added between preview and accept applies.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_space_invite_domains() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let owner = format!("owner-{}", nonce());
        add_user(&pool, &owner, "Olivia Owner", "owner@example.test", true).await;
        let org = add_org(&pool, "domorg", &owner, "Domain Org").await;
        let space = add_space(&pool, &org, "Clubhouse").await;
        add_space_member(&pool, &org, &space, &owner, "owner").await;
        sqlx::query(
            r#"UPDATE organization SET "allowedDomains" = ARRAY['good.test'] WHERE id = $1"#,
        )
        .bind(&org)
        .execute(&pool)
        .await
        .unwrap();

        // A full member whose address is off-domain.
        let member = format!("member-{}", nonce());
        add_user(&pool, &member, "Mia Member", "mia@bad.test", true).await;
        add_member(&pool, &org, &member, "member").await;
        let member_home = add_org(&pool, "memberhome", &member, "Mia Home").await;

        let outsider = format!("outsider-{}", nonce());
        add_user(&pool, &outsider, "Ollie Outsider", "ollie@bad.test", false).await;
        let out_home = add_org(&pool, "outhome2", &outsider, "Ollie Home").await;

        let unverified_good = format!("ugood-{}", nonce());
        add_user(&pool, &unverified_good, "Uma Unverified", "uma@good.test", false).await;
        let ug_home = add_org(&pool, "ughome", &unverified_good, "Uma Home").await;

        let (_emu, queue) = emulator_queue();
        let app_off = mount_orgs(
            &pool,
            vec![
                ("owner-tok", actor(&owner, &org, "owner@example.test")),
                ("member-tok", actor(&member, &member_home, "mia@bad.test")),
                ("outsider-tok", actor(&outsider, &out_home, "ollie@bad.test")),
                ("ugood-tok", actor(&unverified_good, &ug_home, "uma@good.test")),
            ],
            queue,
            false,
        );
        // Create to an off-domain stranger: refused before
        // any limit is touched.
        let (status, body) =
            create_link(&app_off, "owner-tok", &org, &space, Some("ollie@bad.test")).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
        assert_eq!(body["code"], "EMAIL_DOMAIN_NOT_ALLOWED");
        assert_eq!(
            body["message"],
            "Only email addresses on this organization's allowed domains can be invited"
        );
        // Create to the off-domain full member: allowed.
        let (status, body) =
            create_link(&app_off, "owner-tok", &org, &space, Some("mia@bad.test")).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["json"]["emailed"], false);
        let member_token = token_of(&body);

        // A plain link for the join checks.
        let (status, created) = create_link(&app_off, "owner-tok", &org, &space, None).await;
        assert_eq!(status, StatusCode::OK, "{created}");
        let token = token_of(&created);

        // Off-domain outsider: preview refused (invitee words).
        let (status, body) = post(
            &app_off,
            "outsider-tok",
            &out_home,
            "/rpc/spaces/invites/preview",
            json!({ "token": token }),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
        assert_eq!(body["code"], "EMAIL_DOMAIN_NOT_ALLOWED");
        assert_eq!(
            body["message"],
            "Your email domain is not allowed to join this organization"
        );

        // Off-domain full member: previews and joins.
        let (status, body) = post(
            &app_off,
            "member-tok",
            &member_home,
            "/rpc/spaces/invites/preview",
            json!({ "token": member_token }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let (status, body) = post(
            &app_off,
            "member-tok",
            &member_home,
            "/rpc/spaces/invites/accept",
            json!({ "token": member_token }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");

        // On-domain but unverified, server sends mail:
        // the verified check applies.
        let (_emu2, queue2) = emulator_queue();
        let app_on = mount_orgs(
            &pool,
            vec![("ugood-tok", actor(&unverified_good, &ug_home, "uma@good.test"))],
            queue2,
            true,
        );
        let (status, body) = post(
            &app_on,
            "ugood-tok",
            &ug_home,
            "/rpc/spaces/invites/preview",
            json!({ "token": token }),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
        assert_eq!(body["code"], "EMAIL_NOT_VERIFIED");

        // Domains added between preview and accept apply:
        // a fresh open org, preview passes, then the
        // domain lands and the accept is refused.
        let org2_owner = format!("owner2-{}", nonce());
        add_user(&pool, &org2_owner, "Omar Owner", "omar@example.test", true).await;
        let org2 = add_org(&pool, "domorg2", &org2_owner, "Open Org").await;
        let space2 = add_space(&pool, &org2, "Open Bar").await;
        add_space_member(&pool, &org2, &space2, &org2_owner, "owner").await;
        let app2 = no_mail_mount(
            &pool,
            vec![
                ("owner2-tok", actor(&org2_owner, &org2, "omar@example.test")),
                ("outsider-tok", actor(&outsider, &out_home, "ollie@bad.test")),
            ],
        );
        let (status, created2) = create_link(&app2, "owner2-tok", &org2, &space2, None).await;
        assert_eq!(status, StatusCode::OK, "{created2}");
        let token2 = token_of(&created2);
        let (status, body) = post(
            &app2,
            "outsider-tok",
            &out_home,
            "/rpc/spaces/invites/preview",
            json!({ "token": token2 }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        sqlx::query(
            r#"UPDATE organization SET "allowedDomains" = ARRAY['good.test'] WHERE id = $1"#,
        )
        .bind(&org2)
        .execute(&pool)
        .await
        .unwrap();
        let (status, body) = post(
            &app2,
            "outsider-tok",
            &out_home,
            "/rpc/spaces/invites/accept",
            json!({ "token": token2 }),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
        assert_eq!(body["code"], "EMAIL_DOMAIN_NOT_ALLOWED");
        // The link was not used up by the refusal.
        let used: i64 = sqlx::query_scalar(
            r#"SELECT count(*) FROM space_invites
               WHERE "tokenHash" = $1 AND "acceptedAt" IS NOT NULL"#,
        )
        .bind(sha256_hex(&token2))
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(used, 0);
    })
    .await;
}

/// Plan test 7 (V5-V7): the daily limits count together
/// with organization invitations; without an address
/// there is no `emailed` key.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_space_invite_shared_limits() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let owner = format!("owner-{}", nonce());
        add_user(&pool, &owner, "Olivia Owner", "owner@example.test", true).await;
        let org = add_org(&pool, "shareorg", &owner, "Share Org").await;
        let space = add_space(&pool, &org, "Clubhouse").await;
        add_space_member(&pool, &org, &space, &owner, "owner").await;
        let (emu, queue) = emulator_queue();
        let app = mount_orgs(
            &pool,
            vec![("owner-tok", actor(&owner, &org, "owner@example.test"))],
            queue,
            true,
        );
        // Two organization invitation mails to one address.
        for _ in 0..2 {
            let (status, body) = post(
                &app,
                "owner-tok",
                &org,
                "/rpc/organizations/invitations/create",
                json!({ "organizationId": org, "email": "person@example.test" }),
            )
            .await;
            assert_eq!(status, StatusCode::OK, "{body}");
            assert_eq!(body["json"]["emailed"], true);
        }
        // One space invite mail: the third and last.
        let (status, body) = create_link(
            &app,
            "owner-tok",
            &org,
            &space,
            Some("person@example.test"),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["json"]["emailed"], true);
        assert_eq!(emu.sent_count(), 3);
        // The next organization mail is past the address
        // limit: the pending invitation returns unsent.
        let (status, body) = post(
            &app,
            "owner-tok",
            &org,
            "/rpc/organizations/invitations/create",
            json!({ "organizationId": org, "email": "person@example.test" }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["json"]["emailed"], false);
        let sent_rows: i64 = sqlx::query_scalar(
            r#"SELECT count(*) FROM security_events
               WHERE type = 'organization.invitation.sent'
                 AND metadata ->> 'recipient' = $1"#,
        )
        .bind(RECIPIENT_PERSON)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(sent_rows, 3);
        // The space mail counted with a spaceId key.
        let space_keyed: i64 = sqlx::query_scalar(
            r#"SELECT count(*) FROM security_events
               WHERE type = 'organization.invitation.sent'
                 AND metadata ->> 'spaceId' = $1"#,
        )
        .bind(&space)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(space_keyed, 1);

        // No address: no emailed key (covered in test 1,
        // restated here beside the mail).
        let (status, body) = create_link(&app, "owner-tok", &org, &space, None).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert!(body["json"].get("emailed").is_none(), "{body}");
    })
    .await;
}

/// Plan test 8 (V14, V17): two people accept one link at
/// once — one joins. The same person twice at once —
/// one row, and no refusal worse than the not-found.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_space_invite_concurrent_accepts() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let owner = format!("owner-{}", nonce());
        add_user(&pool, &owner, "Olivia Owner", "owner@example.test", true).await;
        let org = add_org(&pool, "raceorg", &owner, "Race Org").await;
        let space = add_space(&pool, &org, "Clubhouse").await;
        add_space_member(&pool, &org, &space, &owner, "owner").await;
        let ann = format!("ann-{}", nonce());
        add_user(&pool, &ann, "Ann A", "ann@example.test", true).await;
        let ann_home = add_org(&pool, "annhome", &ann, "Ann Home").await;
        let bob = format!("bob-{}", nonce());
        add_user(&pool, &bob, "Bob B", "bob@example.test", true).await;
        let bob_home = add_org(&pool, "bobhome", &bob, "Bob Home").await;

        let app = no_mail_mount(
            &pool,
            vec![
                ("owner-tok", actor(&owner, &org, "owner@example.test")),
                ("ann-tok", actor(&ann, &ann_home, "ann@example.test")),
                ("bob-tok", actor(&bob, &bob_home, "bob@example.test")),
            ],
        );
        let (status, created) = create_link(&app, "owner-tok", &org, &space, None).await;
        assert_eq!(status, StatusCode::OK, "{created}");
        let token = token_of(&created);

        // Two people at once.
        let app_a = app.clone();
        let ann_home_a = ann_home.clone();
        let token_a = token.clone();
        let first = tokio::spawn(async move {
            post(&app_a, "ann-tok", &ann_home_a, "/rpc/spaces/invites/accept", json!({ "token": token_a })).await
        });
        let (status_b, _body_b) = post(
            &app,
            "bob-tok",
            &bob_home,
            "/rpc/spaces/invites/accept",
            json!({ "token": token }),
        )
        .await;
        let (status_a, _body_a) = first.await.unwrap();
        let statuses = [status_a, status_b];
        assert_eq!(
            statuses.iter().filter(|s| **s == StatusCode::OK).count(),
            1,
            "exactly one person joins: {statuses:?}"
        );
        let joiners: i64 = sqlx::query_scalar(
            r#"SELECT count(*) FROM space_members
               WHERE "spaceId" = $1 AND "userId" IN ($2, $3)"#,
        )
        .bind(&space)
        .bind(&ann)
        .bind(&bob)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(joiners, 1);

        // The same person twice at once on a fresh link.
        let (status, created2) = create_link(&app, "owner-tok", &org, &space, None).await;
        assert_eq!(status, StatusCode::OK, "{created2}");
        let token2 = token_of(&created2);
        let app_b = app.clone();
        let ann_home_b = ann_home.clone();
        let token_b = token2.clone();
        let first = tokio::spawn(async move {
            post(&app_b, "ann-tok", &ann_home_b, "/rpc/spaces/invites/accept", json!({ "token": token_b })).await
        });
        let (status_b2, _body_b2) = post(
            &app,
            "ann-tok",
            &ann_home,
            "/rpc/spaces/invites/accept",
            json!({ "token": token2 }),
        )
        .await;
        let (status_a2, _body_a2) = first.await.unwrap();
        let statuses2 = [status_a2, status_b2];
        assert!(
            statuses2.contains(&StatusCode::OK),
            "the same person gets in: {statuses2:?}"
        );
        assert!(
            statuses2
                .iter()
                .all(|s| *s == StatusCode::OK || *s == StatusCode::NOT_FOUND),
            "no worse refusal: {statuses2:?}"
        );
        let rows: i64 = sqlx::query_scalar(
            r#"SELECT count(*) FROM space_members
               WHERE "spaceId" = $1 AND "userId" = $2"#,
        )
        .bind(&space)
        .bind(&ann)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(rows, 1);
    })
    .await;
}

/// Plan test 9 (V10, V14): a deleting space reads as the
/// not-found answer; a paused space refuses the accept
/// with the paused answer and the claim rolls back.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_space_invite_deleting_and_paused() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let owner = format!("owner-{}", nonce());
        add_user(&pool, &owner, "Olivia Owner", "owner@example.test", true).await;
        let org = add_org(&pool, "dporg", &owner, "DP Org").await;
        let joiner = format!("joiner-{}", nonce());
        add_user(&pool, &joiner, "Jo Joiner", "jo@example.test", true).await;
        let home = add_org(&pool, "dphome", &joiner, "Jo Home").await;
        let app = no_mail_mount(
            &pool,
            vec![
                ("owner-tok", actor(&owner, &org, "owner@example.test")),
                ("joiner-tok", actor(&joiner, &home, "jo@example.test")),
            ],
        );

        // Deleting space.
        let doomed = add_space(&pool, &org, "Doomed").await;
        add_space_member(&pool, &org, &doomed, &owner, "owner").await;
        let (status, created) = create_link(&app, "owner-tok", &org, &doomed, None).await;
        assert_eq!(status, StatusCode::OK, "{created}");
        let doomed_token = token_of(&created);
        sqlx::query(r#"UPDATE spaces SET "deletingAt" = now() WHERE id = $1"#)
            .bind(&doomed)
            .execute(&pool)
            .await
            .unwrap();
        for path in ["/rpc/spaces/invites/preview", "/rpc/spaces/invites/accept"] {
            let (status, body) =
                post(&app, "joiner-tok", &home, path, json!({ "token": doomed_token })).await;
            assert_eq!(status, StatusCode::NOT_FOUND, "{path}: {body}");
            assert_eq!(body["message"], "This invite link is invalid or has expired");
        }

        // Paused space: preview still reads, accept is the
        // paused answer, and the link stays open.
        let paused = add_space(&pool, &org, "Paused").await;
        add_space_member(&pool, &org, &paused, &owner, "owner").await;
        let (status, created) = create_link(&app, "owner-tok", &org, &paused, None).await;
        assert_eq!(status, StatusCode::OK, "{created}");
        let paused_token = token_of(&created);
        sqlx::query(r#"UPDATE spaces SET "pausedAt" = now() WHERE id = $1"#)
            .bind(&paused)
            .execute(&pool)
            .await
            .unwrap();
        let (status, body) = post(
            &app,
            "joiner-tok",
            &home,
            "/rpc/spaces/invites/preview",
            json!({ "token": paused_token }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let (status, body) = post(
            &app,
            "joiner-tok",
            &home,
            "/rpc/spaces/invites/accept",
            json!({ "token": paused_token }),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
        assert_eq!(body["code"], "SPACE_PAUSED");
        let open_rows: i64 = sqlx::query_scalar(
            r#"SELECT count(*) FROM space_invites
               WHERE "tokenHash" = $1 AND "acceptedAt" IS NULL"#,
        )
        .bind(sha256_hex(&paused_token))
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(open_rows, 1, "the claim rolled back");
        // Unpaused, the same link joins.
        sqlx::query(r#"UPDATE spaces SET "pausedAt" = NULL WHERE id = $1"#)
            .bind(&paused)
            .execute(&pool)
            .await
            .unwrap();
        let (status, body) = post(
            &app,
            "joiner-tok",
            &home,
            "/rpc/spaces/invites/accept",
            json!({ "token": paused_token }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
    })
    .await;
}

/// Plan test 10 (V2, V9): create and cancel as member,
/// guest, guest-owner, outsider and signed out.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_space_invite_permissions() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let owner = format!("owner-{}", nonce());
        add_user(&pool, &owner, "Olivia Owner", "owner@example.test", true).await;
        let org = add_org(&pool, "permorg", &owner, "Perm Org").await;
        let space = add_space(&pool, &org, "Clubhouse").await;
        add_space_member(&pool, &org, &space, &owner, "owner").await;

        let member = format!("member-{}", nonce());
        add_user(&pool, &member, "Mia Member", "mia@example.test", true).await;
        add_member(&pool, &org, &member, "member").await;
        add_space_member(&pool, &org, &space, &member, "member").await;
        add_space_member(&pool, &org, &org, &member, "member").await;

        let guest = format!("guest-{}", nonce());
        add_user(&pool, &guest, "Gina Guest", "gina@example.test", true).await;
        add_member(&pool, &org, &guest, "guest").await;
        add_space_member(&pool, &org, &space, &guest, "member").await;
        add_space_member(&pool, &org, &org, &guest, "member").await;

        let gowner = format!("gowner-{}", nonce());
        add_user(&pool, &gowner, "Gary Guestowner", "gary@example.test", true).await;
        add_member(&pool, &org, &gowner, "guest").await;
        add_space_member(&pool, &org, &space, &gowner, "owner").await;
        add_space_member(&pool, &org, &org, &gowner, "member").await;

        let outsider = format!("outsider-{}", nonce());
        add_user(&pool, &outsider, "Ollie Outsider", "ollie@example.test", true).await;
        let out_home = add_org(&pool, "permhome", &outsider, "Ollie Home").await;

        let app = no_mail_mount(
            &pool,
            vec![
                ("owner-tok", actor(&owner, &org, "owner@example.test")),
                ("member-tok", actor(&member, &org, "mia@example.test")),
                ("guest-tok", actor(&guest, &org, "gina@example.test")),
                ("gowner-tok", actor(&gowner, &org, "gary@example.test")),
                ("outsider-tok", actor(&outsider, &out_home, "ollie@example.test")),
            ],
        );
        // Member and guest: the owner answer for create
        // and cancel. The guest-owner is refused at
        // create (its guest check is create-only in TS)
        // but may still cancel, as TS `cancelSpaceInvites`
        // only requires the space owner.
        for token in ["member-tok", "guest-tok"] {
            let (status, body) = create_link(&app, token, &org, &space, None).await;
            assert_eq!(status, StatusCode::FORBIDDEN, "{token}: {body}");
            assert_eq!(body["message"], "Only the space owner can do that");
            let (status, body) = post(
                &app,
                token,
                &org,
                "/rpc/spaces/invites/cancel",
                json!({ "spaceId": space }),
            )
            .await;
            assert_eq!(status, StatusCode::FORBIDDEN, "{token}: {body}");
            assert_eq!(body["message"], "Only the space owner can do that");
        }
        let (status, body) = create_link(&app, "gowner-tok", &org, &space, None).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
        assert_eq!(body["message"], "Only the space owner can do that");
        let (status, body) = post(
            &app,
            "gowner-tok",
            &org,
            "/rpc/spaces/invites/cancel",
            json!({ "spaceId": space }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        // Outsider: space not found, for both.
        let (status, body) = create_link(&app, "outsider-tok", &out_home, &space, None).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
        assert_eq!(body["message"], "Space not found");
        let (status, body) = post(
            &app,
            "outsider-tok",
            &out_home,
            "/rpc/spaces/invites/cancel",
            json!({ "spaceId": space }),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
        assert_eq!(body["message"], "Space not found");

        // Signed out: 401 for all four procedures.
        assert_eq!(
            post_anon(&app, "/rpc/spaces/invites/create", json!({ "spaceId": space })).await,
            StatusCode::UNAUTHORIZED
        );
        assert_eq!(
            post_anon(&app, "/rpc/spaces/invites/cancel", json!({ "spaceId": space })).await,
            StatusCode::UNAUTHORIZED
        );
        assert_eq!(
            post_anon(&app, "/rpc/spaces/invites/preview", json!({ "token": "x" })).await,
            StatusCode::UNAUTHORIZED
        );
        assert_eq!(
            post_anon(&app, "/rpc/spaces/invites/accept", json!({ "token": "x" })).await,
            StatusCode::UNAUTHORIZED
        );
    })
    .await;
}
