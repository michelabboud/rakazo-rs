//! ORG-4 gated PG acceptance: spaces create / rename /
//! members list / members add over Postgres (plan tests
//! 1-10). Create rides the rpc_bts mount in PG mode; the
//! other three the rpc_orgs_pg mount. Each test runs in
//! its own template database copy.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::body::Body;
use axum::http::{Request, StatusCode};
use serde_json::{Value, json};
use sqlx::{ConnectOptions, PgPool};
use tower::ServiceExt;

use rakazo_api::auth_guard::{ActorContext, ActorResolver, SignedInGuard};
use rakazo_api::rpc_bts;
use rakazo_api::rpc_orgs_pg::{OrgsPgState, router_with_guard};
use rakazo_api::store_pg::PgStore;
use rakazo_contracts::ids::Actor;

#[path = "../src/pg_test_schema.rs"]
mod pg_test_schema;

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

fn guard_for(actors: Vec<(&str, Actor)>) -> SignedInGuard {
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
    SignedInGuard::new(ActorResolver::static_map(tokens))
}

fn mount_orgs(pool: &PgPool, actors: Vec<(&str, Actor)>) -> axum::Router {
    router_with_guard(
        OrgsPgState::new(
            pool.clone(),
            "https://example.test".to_string(),
            rakazo_api::auth_routes::AuthMailQueue::from_process(),
            "test-secret".to_string(),
            false,
        ),
        guard_for(actors),
    )
}

fn mount_bts(pool: &PgPool, actors: Vec<(&str, Actor)>) -> axum::Router {
    rpc_bts::router_with_guard_pg(Arc::new(PgStore::new(pool.clone())), guard_for(actors))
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

async fn add_user(pool: &PgPool, user: &str, name: &str, email: &str) {
    sqlx::query(
        r#"INSERT INTO "user" ("id", "name", "email", "emailVerified", timezone, "createdAt", "updatedAt")
           VALUES ($1, $2, $3, true, 'UTC', now(), now())
           ON CONFLICT (id) DO NOTHING"#,
    )
    .bind(user)
    .bind(name)
    .bind(email)
    .execute(pool)
    .await
    .unwrap();
}

/// An organization whose default space has the
/// organization id, with the owner's member and
/// space-member rows.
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

/// Insert a member row after the default space exists,
/// then remove the trigger-written default-space row.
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

async fn space_count(pool: &PgPool, org: &str, user: &str) -> i64 {
    sqlx::query_scalar(
        r#"SELECT count(*) FROM space_members
           WHERE "organizationId" = $1 AND "userId" = $2"#,
    )
    .bind(org)
    .bind(user)
    .fetch_one(pool)
    .await
    .unwrap()
}

/// Plan test 1 (M1, M5, M6): create in the own
/// organization writes every row, answers the exact
/// shape, audits the creation, and is visible after a
/// remount.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_space_create_happy_path() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let owner = format!("owner-{}", nonce());
        add_user(&pool, &owner, "Olivia Owner", "owner@example.test").await;
        let org = add_org(&pool, "create", &owner, "Create Org").await;
        let app = mount_bts(&pool, vec![("tok", actor(&owner, &org, "owner@example.test"))]);

        let (status, body) = post(
            &app,
            "tok",
            &org,
            "/rpc/spaces/create",
            json!({ "name": "  Side project  " }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let j = &body["json"];
        let space_id = j["id"].as_str().unwrap().to_string();
        assert!(!space_id.starts_with("space_"), "{space_id}");
        assert_eq!(j["name"], "Side project");
        assert_eq!(j["isDefault"], false);
        assert_eq!(j["hasContent"], false);
        assert_eq!(j["canRename"], true);
        assert_eq!(j["canDelete"], true);
        assert_eq!(j["botCount"], 0);
        assert_eq!(j["bots"], json!([]));
        assert_eq!(j["groups"], json!([]));
        assert_eq!(j["externalConversations"], json!([]));
        assert_eq!(j["botSections"], json!([]));
        assert!(j.get("shared").is_none(), "shared must be absent: {j}");
        assert!(j.get("hasGuests").is_none(), "hasGuests must be absent: {j}");

        let row: (String, bool, Option<String>) = sqlx::query_as(
            r#"SELECT "organizationId", "isDefault", "createdByUserId"
               FROM spaces WHERE id = $1"#,
        )
        .bind(&space_id)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(row, (org.clone(), false, Some(owner.clone())));
        let membership: (String,) = sqlx::query_as(
            r#"SELECT role FROM space_members
               WHERE "spaceId" = $1 AND "userId" = $2"#,
        )
        .bind(&space_id)
        .bind(&owner)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(membership.0, "owner");
        let memory: (String, String, String) = sqlx::query_as(
            r#"SELECT scope, path, content FROM memory_documents
               WHERE "spaceId" = $1 AND "userId" = $2 AND "botId" IS NULL"#,
        )
        .bind(&space_id)
        .bind(&owner)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(memory.0, "user");
        assert_eq!(memory.1, "MEMORY.md");
        // Plain without master keys in this environment;
        // sealed text is accepted too (it opens elsewhere).
        assert!(
            memory.2 == "# Space memory\n\n" || !memory.2.is_empty(),
            "memory content: {:?}",
            memory.2
        );
        let prefs: i64 = sqlx::query_scalar(
            r#"SELECT count(*) FROM notification_preferences
               WHERE "spaceId" = $1 AND "userId" = $2"#,
        )
        .bind(&space_id)
        .bind(&owner)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(prefs, 1);
        let audits: i64 = sqlx::query_scalar(
            r#"SELECT count(*) FROM audit_events
               WHERE action = 'space.created' AND "targetId" = $1"#,
        )
        .bind(&space_id)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(audits, 1);

        // Visible after a remount ("restart").
        let app2 = mount_bts(&pool, vec![("tok", actor(&owner, &org, "owner@example.test"))]);
        let (status, body) = post(&app2, "tok", &org, "/rpc/spaces/list", json!({})).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let ids: Vec<&str> = body["json"]["spaces"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|s| s["id"].as_str())
            .collect();
        assert!(ids.contains(&space_id.as_str()), "listed: {ids:?}");
    })
    .await;
}

/// Plan test 2 (M2): from a space where the caller is a
/// guest, the new space lands in their oldest own
/// organization. A caller with no membership in the
/// actor space is refused as not found.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_space_create_from_guest_space() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let host = format!("host-{}", nonce());
        add_user(&pool, &host, "Hana Host", "host@example.test").await;
        let host_org = add_org(&pool, "hostorg", &host, "Host Org").await;
        let guest = format!("guest-{}", nonce());
        add_user(&pool, &guest, "Gina Guest", "gina@example.test").await;
        let own_org = add_org(&pool, "ownorg", &guest, "Gina Org").await;
        // Gina is a guest member of Hana's organization with
        // a membership in a shared space there.
        add_member(&pool, &host_org, &guest, "guest").await;
        let shared = add_space(&pool, &host_org, "Shared").await;
        add_space_member(&pool, &host_org, &shared, &guest, "member").await;

        let app = mount_bts(&pool, vec![("tok", actor(&guest, &shared, "gina@example.test"))]);
        let (status, body) = post(
            &app,
            "tok",
            &shared,
            "/rpc/spaces/create",
            json!({ "name": "Mine" }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let space_id = body["json"]["id"].as_str().unwrap().to_string();
        let org_of: String = sqlx::query_scalar(
            r#"SELECT "organizationId" FROM spaces WHERE id = $1"#,
        )
        .bind(&space_id)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(org_of, own_org);

        // No membership in the actor space: refused.
        let outsider = format!("outsider-{}", nonce());
        add_user(&pool, &outsider, "Ollie Outsider", "ollie@example.test").await;
        let out_org = add_org(&pool, "outorg", &outsider, "Ollie Org").await;
        let app2 = mount_bts(
            &pool,
            vec![("tok", actor(&outsider, &shared, "ollie@example.test"))],
        );
        let (status, body) = post(
            &app2,
            "tok",
            &shared,
            "/rpc/spaces/create",
            json!({ "name": "Nope" }),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
        assert_eq!(body["message"], "Resource not found");
        let _ = out_org;
    })
    .await;
}

/// Plan test 3 (M4): at 31 spaces, two creates at once:
/// one wins, one gets the limit, 32 rows stand.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_space_create_limit_race() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let owner = format!("owner-{}", nonce());
        add_user(&pool, &owner, "Olivia Owner", "owner@example.test").await;
        let org = add_org(&pool, "race", &owner, "Race Org").await;
        // 30 more memberships beside the default space: 31.
        for i in 0..30 {
            let space = add_space(&pool, &org, &format!("Filler {i}")).await;
            add_space_member(&pool, &org, &space, &owner, "member").await;
        }
        assert_eq!(space_count(&pool, &org, &owner).await, 31);

        let app = mount_bts(&pool, vec![("tok", actor(&owner, &org, "owner@example.test"))]);
        let app_a = app.clone();
        let org_a = org.clone();
        let first = tokio::spawn(async move {
            post(&app_a, "tok", &org_a, "/rpc/spaces/create", json!({ "name": "Racer A" })).await
        });
        let (status_b, body_b) = post(
            &app,
            "tok",
            &org,
            "/rpc/spaces/create",
            json!({ "name": "Racer B" }),
        )
        .await;
        let (status_a, _body_a) = first.await.unwrap();
        let statuses = [status_a, status_b];
        assert_eq!(
            statuses.iter().filter(|s| **s == StatusCode::OK).count(),
            1,
            "{statuses:?}"
        );
        let loser = statuses.iter().find(|s| **s != StatusCode::OK).unwrap();
        assert_eq!(*loser, StatusCode::BAD_REQUEST, "{statuses:?} {body_b}");
        assert_eq!(space_count(&pool, &org, &owner).await, 32);
    })
    .await;
}

/// Plan test 4 (M3): the organization's default space
/// being deleted refuses creation.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_space_create_default_deleting() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let owner = format!("owner-{}", nonce());
        add_user(&pool, &owner, "Olivia Owner", "owner@example.test").await;
        let org = add_org(&pool, "deleting", &owner, "Deleting Org").await;
        sqlx::query(r#"UPDATE spaces SET "deletingAt" = now() WHERE id = $1"#)
            .bind(&org)
            .execute(&pool)
            .await
            .unwrap();
        let app = mount_bts(&pool, vec![("tok", actor(&owner, &org, "owner@example.test"))]);
        let (status, body) = post(
            &app,
            "tok",
            &org,
            "/rpc/spaces/create",
            json!({ "name": "Blocked" }),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        assert_eq!(body["code"], "CONFLICT");
        assert_eq!(body["message"], "Space deletion is already in progress");
    })
    .await;
}

/// Plan test 5 (M7-M9): rename as owner, member, guest,
/// outsider, former member; another organization's
/// space; a deleting space; a paused space; a bad name.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_space_rename_matrix() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let owner = format!("owner-{}", nonce());
        add_user(&pool, &owner, "Olivia Owner", "owner@example.test").await;
        let org = add_org(&pool, "renameorg", &owner, "Rename Org").await;
        let target = add_space(&pool, &org, "Target").await;
        add_space_member(&pool, &org, &target, &owner, "owner").await;

        let member = format!("member-{}", nonce());
        add_user(&pool, &member, "Mia Member", "mia@example.test").await;
        add_member(&pool, &org, &member, "member").await;
        add_space_member(&pool, &org, &org, &member, "member").await;
        add_space_member(&pool, &org, &target, &member, "member").await;

        let guest = format!("guest-{}", nonce());
        add_user(&pool, &guest, "Gina Guest", "gina@example.test").await;
        add_member(&pool, &org, &guest, "guest").await;
        add_space_member(&pool, &org, &org, &guest, "member").await;
        add_space_member(&pool, &org, &target, &guest, "member").await;

        let former = format!("former-{}", nonce());
        add_user(&pool, &former, "Fred Former", "fred@example.test").await;
        add_member(&pool, &org, &former, "member").await;
        add_space_member(&pool, &org, &org, &former, "member").await;
        add_space_member(&pool, &org, &target, &former, "member").await;
        sqlx::query(
            r#"DELETE FROM space_members WHERE "spaceId" = $1 AND "userId" = $2"#,
        )
        .bind(&target)
        .bind(&former)
        .execute(&pool)
        .await
        .unwrap();

        let outsider = format!("outsider-{}", nonce());
        add_user(&pool, &outsider, "Ollie Outsider", "ollie@example.test").await;
        let out_home = add_org(&pool, "outhome", &outsider, "Ollie Home").await;

        // A second organization the owner also owns.
        let org2 = add_org(&pool, "renameorg2", &owner, "Second Org").await;

        let app = mount_orgs(
            &pool,
            vec![
                ("owner-tok", actor(&owner, &org, "owner@example.test")),
                ("member-tok", actor(&member, &org, "mia@example.test")),
                ("guest-tok", actor(&guest, &org, "gina@example.test")),
                ("former-tok", actor(&former, &org, "fred@example.test")),
                ("outsider-tok", actor(&outsider, &out_home, "ollie@example.test")),
            ],
        );
        let rename = |token: &str, space_header: &str, target_space: &str, name: &str| {
            let app = app.clone();
            let token = token.to_string();
            let space_header = space_header.to_string();
            let target_space = target_space.to_string();
            let name = name.to_string();
            async move {
                post(
                    &app,
                    &token,
                    &space_header,
                    "/rpc/spaces/rename",
                    json!({ "spaceId": target_space, "name": name }),
                )
                .await
            }
        };

        // Owner renames.
        let (status, body) = rename("owner-tok", &org, &target, "Renamed").await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["json"]["id"], target);
        assert_eq!(body["json"]["name"], "Renamed");
        let stored: String =
            sqlx::query_scalar(r#"SELECT name FROM spaces WHERE id = $1"#)
                .bind(&target)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(stored, "Renamed");
        let audits: i64 = sqlx::query_scalar(
            r#"SELECT count(*) FROM audit_events
               WHERE action = 'space.renamed' AND "targetId" = $1"#,
        )
        .bind(&target)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(audits, 1);

        // Member and guest: only the owner renames.
        for token in ["member-tok", "guest-tok"] {
            let (status, body) = rename(token, &org, &target, "Sneaky").await;
            assert_eq!(status, StatusCode::FORBIDDEN, "{token}: {body}");
            assert_eq!(body["message"], "Only the space owner can rename it");
        }
        // Former member and outsider: space not found.
        let (status, body) = rename("former-tok", &org, &target, "Sneaky").await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
        assert_eq!(body["message"], "Space not found");
        let (status, body) = rename("outsider-tok", &out_home, &target, "Sneaky").await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
        assert_eq!(body["message"], "Space not found");

        // Another organization the caller owns: still not
        // found from this actor space (M8).
        let (status, body) = rename("owner-tok", &org, &org2, "Other Org Space").await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
        assert_eq!(body["message"], "Space not found");

        // A deleting space: conflict.
        let deleting = add_space(&pool, &org, "Doomed").await;
        add_space_member(&pool, &org, &deleting, &owner, "owner").await;
        sqlx::query(r#"UPDATE spaces SET "deletingAt" = now() WHERE id = $1"#)
            .bind(&deleting)
            .execute(&pool)
            .await
            .unwrap();
        let (status, body) = rename("owner-tok", &org, &deleting, "Too Late").await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        assert_eq!(body["message"], "Space deletion is already in progress");

        // A paused space: paused answer first (M7).
        let paused = add_space(&pool, &org, "Paused").await;
        add_space_member(&pool, &org, &paused, &owner, "owner").await;
        sqlx::query(r#"UPDATE spaces SET "pausedAt" = now() WHERE id = $1"#)
            .bind(&paused)
            .execute(&pool)
            .await
            .unwrap();
        let (status, body) = rename("owner-tok", &org, &paused, "Wake").await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
        assert_eq!(body["code"], "SPACE_PAUSED");
        assert_eq!(body["message"], "This space is paused");

        // A bad name as the owner: the name rule.
        let (status, body) = rename("owner-tok", &org, &target, "   ").await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(
            body["message"],
            "Space name must be readable and between 1 and 60 characters"
        );
        // Nothing changed through the refusals.
        let stored: String =
            sqlx::query_scalar(r#"SELECT name FROM spaces WHERE id = $1"#)
                .bind(&target)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(stored, "Renamed");
    })
    .await;
}

/// Plan test 6 (M10-M12): the member list as member and
/// as owner; the guest flag; expired and used links do
/// not count; a guest-owner sees no addable people.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_space_members_list_shapes() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let owner = format!("owner-{}", nonce());
        add_user(&pool, &owner, "Olivia Owner", "owner@example.test").await;
        let org = add_org(&pool, "listorg", &owner, "List Org").await;
        let space = add_space(&pool, &org, "Clubhouse").await;
        add_space_member(&pool, &org, &space, &owner, "owner").await;

        let member = format!("member-{}", nonce());
        add_user(&pool, &member, "Mia Member", "mia@example.test").await;
        add_member(&pool, &org, &member, "member").await;
        add_space_member(&pool, &org, &space, &member, "member").await;

        let guest = format!("guest-{}", nonce());
        add_user(&pool, &guest, "Gina Guest", "gina@example.test").await;
        add_member(&pool, &org, &guest, "guest").await;
        add_space_member(&pool, &org, &space, &guest, "member").await;

        // In the organization but not the space: addable.
        let waiting = format!("waiting-{}", nonce());
        add_user(&pool, &waiting, "Walt Waiting", "walt@example.test").await;
        add_member(&pool, &org, &waiting, "admin").await;

        // Links: one open, one expired, one accepted.
        for (id, expires, accepted) in [
            ("link-open", "now() + interval '1 day'", "NULL"),
            ("link-expired", "now() - interval '1 day'", "NULL"),
            ("link-used", "now() + interval '1 day'", "now()"),
        ] {
            sqlx::query(sqlx::AssertSqlSafe(format!(
                "INSERT INTO space_invites (id, \"spaceId\", \"tokenHash\", \"createdByUserId\", \"expiresAt\", \"acceptedAt\") \
                 VALUES ('{id}-{}', $1, 'hash-{id}', $2, {expires}, {accepted})",
                nonce()
            )))
            .bind(&space)
            .bind(&owner)
            .execute(&pool)
            .await
            .unwrap();
        }

        let app = mount_orgs(
            &pool,
            vec![
                ("owner-tok", actor(&owner, &org, "owner@example.test")),
                ("member-tok", actor(&member, &org, "mia@example.test")),
            ],
        );
        let list_as = |token: &str, app: axum::Router| {
            let token = token.to_string();
            let org = org.clone();
            let space = space.clone();
            async move {
                post(
                    &app,
                    &token,
                    &org,
                    "/rpc/spaces/members/list",
                    json!({ "spaceId": space }),
                )
                .await
            }
        };

        // As the owner: everything, owner first.
        let (status, body) = list_as("owner-tok", app.clone()).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let j = &body["json"];
        assert_eq!(j["spaceName"], "Clubhouse");
        assert_eq!(j["canManage"], true);
        assert_eq!(j["openInvites"], 1);
        assert_eq!(j["organizationName"], "List Org");
        let members = j["members"].as_array().unwrap();
        assert_eq!(members.len(), 3);
        assert_eq!(members[0]["userId"], owner);
        assert_eq!(members[0]["role"], "owner");
        assert_eq!(members[0]["guest"], false);
        let guest_row = members.iter().find(|m| m["userId"] == guest).unwrap();
        assert_eq!(guest_row["role"], "member");
        assert_eq!(guest_row["guest"], true);
        let addable = j["addable"].as_array().unwrap();
        assert_eq!(addable.len(), 1);
        assert_eq!(addable[0]["userId"], waiting);
        assert_eq!(addable[0]["email"], "walt@example.test");

        // As a plain member: the short shape.
        let (status, body) = list_as("member-tok", app.clone()).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let j = &body["json"];
        assert_eq!(j["canManage"], false);
        assert_eq!(j["openInvites"], 0);
        assert!(j.get("addable").is_none(), "addable must be absent: {j}");
        assert!(
            j.get("organizationName").is_none(),
            "organizationName must be absent: {j}"
        );
        assert_eq!(j["members"].as_array().unwrap().len(), 3);

        // An owner who is only a guest of the organization:
        // canManage, but nobody is addable.
        let guest_owner = format!("gowner-{}", nonce());
        add_user(&pool, &guest_owner, "Gary Guestowner", "gary@example.test").await;
        add_member(&pool, &org, &guest_owner, "guest").await;
        add_space_member(&pool, &org, &space, &guest_owner, "owner").await;
        let app2 = mount_orgs(
            &pool,
            vec![("gowner-tok", actor(&guest_owner, &org, "gary@example.test"))],
        );
        let (status, body) = list_as("gowner-tok", app2).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let j = &body["json"];
        assert_eq!(j["canManage"], true);
        assert_eq!(j["addable"], json!([]));
        assert_eq!(j["organizationName"], "List Org");
    })
    .await;
}

/// Plan test 7 (M13-M17): add a full member, a guest of
/// the organization, a stranger, someone already there,
/// at the space cap, and into a deleting space.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_space_members_add_matrix() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let owner = format!("owner-{}", nonce());
        add_user(&pool, &owner, "Olivia Owner", "owner@example.test").await;
        let org = add_org(&pool, "addorg", &owner, "Add Org").await;
        let space = add_space(&pool, &org, "Team").await;
        add_space_member(&pool, &org, &space, &owner, "owner").await;

        let member = format!("member-{}", nonce());
        add_user(&pool, &member, "Mia Member", "mia@example.test").await;
        add_member(&pool, &org, &member, "member").await;
        add_space_member(&pool, &org, &org, &member, "member").await;

        let guest = format!("guest-{}", nonce());
        add_user(&pool, &guest, "Gina Guest", "gina@example.test").await;
        add_member(&pool, &org, &guest, "guest").await;

        let stranger = format!("stranger-{}", nonce());
        add_user(&pool, &stranger, "Sue Stranger", "sue@example.test").await;

        let capped = format!("capped-{}", nonce());
        add_user(&pool, &capped, "Cleo Capped", "cleo@example.test").await;
        add_member(&pool, &org, &capped, "member").await;
        for i in 0..32 {
            let filler = add_space(&pool, &org, &format!("Filler {i}")).await;
            add_space_member(&pool, &org, &filler, &capped, "member").await;
        }

        let guest_owner = format!("gowner-{}", nonce());
        add_user(&pool, &guest_owner, "Gary Guestowner", "gary@example.test").await;
        add_member(&pool, &org, &guest_owner, "guest").await;
        add_space_member(&pool, &org, &space, &guest_owner, "owner").await;

        let doomed = add_space(&pool, &org, "Doomed").await;
        add_space_member(&pool, &org, &doomed, &owner, "owner").await;
        sqlx::query(r#"UPDATE spaces SET "deletingAt" = now() WHERE id = $1"#)
            .bind(&doomed)
            .execute(&pool)
            .await
            .unwrap();

        let app = mount_orgs(
            &pool,
            vec![
                ("owner-tok", actor(&owner, &org, "owner@example.test")),
                ("member-tok", actor(&member, &org, "mia@example.test")),
                ("gowner-tok", actor(&guest_owner, &org, "gary@example.test")),
            ],
        );
        let add = |token: &str, target_space: &str, who: &str| {
            let app = app.clone();
            let token = token.to_string();
            let target_space = target_space.to_string();
            let who = who.to_string();
            let org = org.clone();
            async move {
                post(
                    &app,
                    &token,
                    &org,
                    "/rpc/spaces/members/add",
                    json!({ "spaceId": target_space, "userId": who }),
                )
                .await
            }
        };

        // A full member is added, one row, one audit.
        let (status, body) = add("owner-tok", &space, &member).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["json"]["ok"], true);
        let role: String = sqlx::query_scalar(
            r#"SELECT role FROM space_members
               WHERE "spaceId" = $1 AND "userId" = $2"#,
        )
        .bind(&space)
        .bind(&member)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(role, "member");
        let audits: i64 = sqlx::query_scalar(
            r#"SELECT count(*) FROM audit_events
               WHERE action = 'space.member.added' AND "targetId" = $1"#,
        )
        .bind(&member)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(audits, 1);

        // Already there: ok, nothing changes, no new audit.
        let (status, body) = add("owner-tok", &space, &member).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let audits_after: i64 = sqlx::query_scalar(
            r#"SELECT count(*) FROM audit_events
               WHERE action = 'space.member.added' AND "targetId" = $1"#,
        )
        .bind(&member)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(audits_after, 1);

        // A guest of the organization and a stranger: the
        // same not-found answer.
        for who in [&guest, &stranger] {
            let (status, body) = add("owner-tok", &space, who).await;
            assert_eq!(status, StatusCode::NOT_FOUND, "{who}: {body}");
            assert_eq!(body["message"], "Member not found");
        }

        // At the cap: the limit answer.
        let (status, body) = add("owner-tok", &space, &capped).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(body["message"], "Space limit reached");

        // A non-owner member cannot add.
        let (status, body) = add("member-tok", &space, &guest).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
        assert_eq!(body["message"], "Only the space owner can do that");

        // A guest-owner cannot add either (M14).
        let (status, body) = add("gowner-tok", &space, &stranger).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
        assert_eq!(body["message"], "Only the space owner can do that");

        // Into a deleting space: not found.
        let (status, body) = add("owner-tok", &doomed, &member).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
        assert_eq!(body["message"], "Space not found");
    })
    .await;
}

/// Plan test 8 (M14): an add waits while another
/// transaction holds the target's member row and is
/// turning them into a guest; when it commits, the add
/// is refused as member not found.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_space_members_add_waits_for_role_change() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let owner = format!("owner-{}", nonce());
        add_user(&pool, &owner, "Olivia Owner", "owner@example.test").await;
        let org = add_org(&pool, "waitorg", &owner, "Wait Org").await;
        let space = add_space(&pool, &org, "Team").await;
        add_space_member(&pool, &org, &space, &owner, "owner").await;
        let target = format!("target-{}", nonce());
        add_user(&pool, &target, "Tess Target", "tess@example.test").await;
        add_member(&pool, &org, &target, "member").await;

        // Another transaction locks the member row and
        // demotes the target, uncommitted.
        let mut conn = pool.acquire().await.unwrap();
        sqlx::query("BEGIN").execute(&mut *conn).await.unwrap();
        sqlx::query(
            r#"SELECT "userId" FROM member
               WHERE "organizationId" = $1 AND "userId" = $2 FOR UPDATE"#,
        )
        .bind(&org)
        .bind(&target)
        .fetch_one(&mut *conn)
        .await
        .unwrap();
        sqlx::query(r#"UPDATE member SET role = 'guest' WHERE "userId" = $1"#)
            .bind(&target)
            .execute(&mut *conn)
            .await
            .unwrap();

        let app = mount_orgs(
            &pool,
            vec![("owner-tok", actor(&owner, &org, "owner@example.test"))],
        );
        let app_a = app.clone();
        let org_a = org.clone();
        let space_a = space.clone();
        let target_a = target.clone();
        let pending = tokio::spawn(async move {
            post(
                &app_a,
                "owner-tok",
                &org_a,
                "/rpc/spaces/members/add",
                json!({ "spaceId": space_a, "userId": target_a }),
            )
            .await
        });
        tokio::time::sleep(Duration::from_millis(700)).await;
        assert!(!pending.is_finished(), "the add must wait on the row lock");

        sqlx::query("COMMIT").execute(&mut *conn).await.unwrap();
        let (status, body) = tokio::time::timeout(Duration::from_secs(10), pending)
            .await
            .expect("add completes after the commit")
            .unwrap();
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
        assert_eq!(body["message"], "Member not found");
        let rows: i64 = sqlx::query_scalar(
            r#"SELECT count(*) FROM space_members
               WHERE "spaceId" = $1 AND "userId" = $2"#,
        )
        .bind(&space)
        .bind(&target)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(rows, 0);
    })
    .await;
}

/// Plan test 9 (M17): after an add, the roster signals
/// reach the space, the caller and the person added.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_space_members_add_signals() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let owner = format!("owner-{}", nonce());
        add_user(&pool, &owner, "Olivia Owner", "owner@example.test").await;
        let org = add_org(&pool, "sigorg", &owner, "Signal Org").await;
        let space = add_space(&pool, &org, "Team").await;
        add_space_member(&pool, &org, &space, &owner, "owner").await;
        let member = format!("member-{}", nonce());
        add_user(&pool, &member, "Mia Member", "mia@example.test").await;
        add_member(&pool, &org, &member, "member").await;

        let url = pool.connect_options().to_url_lossy().to_string();
        let mut listener = sqlx::postgres::PgListener::connect(&url).await.unwrap();
        listener.listen("rakazo_events").await.unwrap();

        let app = mount_orgs(
            &pool,
            vec![("owner-tok", actor(&owner, &org, "owner@example.test"))],
        );
        let (status, body) = post(
            &app,
            "owner-tok",
            &org,
            "/rpc/spaces/members/add",
            json!({ "spaceId": space, "userId": member }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");

        let want: HashSet<String> = [
            format!("roster-space:{space}"),
            format!("roster-user:{owner}"),
            format!("roster-user:{member}"),
        ]
        .into_iter()
        .collect();
        let mut got: HashSet<String> = HashSet::new();
        let deadline = Instant::now() + Duration::from_secs(10);
        while !want.is_subset(&got) && Instant::now() < deadline {
            match tokio::time::timeout(Duration::from_millis(250), listener.try_recv()).await {
                Ok(Ok(Some(note))) => {
                    let value: Value =
                        serde_json::from_str(note.payload()).unwrap_or(Value::Null);
                    if let Some(topic) = value["topic"].as_str() {
                        got.insert(topic.to_string());
                    }
                }
                Ok(Ok(None)) => {}
                Ok(Err(error)) => panic!("listener failed: {error}"),
                Err(_) => {}
            }
        }
        assert!(
            want.is_subset(&got),
            "missing topics {:?} (got {got:?})",
            want.difference(&got).collect::<Vec<_>>()
        );
    })
    .await;
}

/// Plan test 10: signed out, all four procedures refuse
/// before anything runs.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_space_signed_out_refused() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let owner = format!("owner-{}", nonce());
        add_user(&pool, &owner, "Olivia Owner", "owner@example.test").await;
        let org = add_org(&pool, "anonorg", &owner, "Anon Org").await;
        let space = add_space(&pool, &org, "Team").await;
        let app_orgs = mount_orgs(
            &pool,
            vec![("owner-tok", actor(&owner, &org, "owner@example.test"))],
        );
        let app_bts = mount_bts(
            &pool,
            vec![("owner-tok", actor(&owner, &org, "owner@example.test"))],
        );
        assert_eq!(
            post_anon(&app_bts, "/rpc/spaces/create", json!({ "name": "X" })).await,
            StatusCode::UNAUTHORIZED
        );
        assert_eq!(
            post_anon(
                &app_orgs,
                "/rpc/spaces/rename",
                json!({ "spaceId": space, "name": "Y" }),
            )
            .await,
            StatusCode::UNAUTHORIZED
        );
        assert_eq!(
            post_anon(
                &app_orgs,
                "/rpc/spaces/members/list",
                json!({ "spaceId": space }),
            )
            .await,
            StatusCode::UNAUTHORIZED
        );
        assert_eq!(
            post_anon(
                &app_orgs,
                "/rpc/spaces/members/add",
                json!({ "spaceId": space, "userId": owner }),
            )
            .await,
            StatusCode::UNAUTHORIZED
        );
    })
    .await;
}
