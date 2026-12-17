//! ORG-2 gated PG acceptance: organizations and roles
//! over Postgres (plan tests 1-6). The router is mounted
//! with a static-map guard; each test runs in its own
//! template database copy.

use std::collections::HashMap;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use serde_json::{Value, json};
use sqlx::PgPool;
use tower::ServiceExt;

use rakazo_api::auth_guard::{ActorContext, ActorResolver, SignedInGuard};
use rakazo_api::rpc_orgs_pg::{OrgsPgState, router_with_guard};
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

/// One signed-in caller per token, as in the memory
/// router's own tests.
fn mount(pool: &PgPool, actors: Vec<(&str, Actor)>) -> axum::Router {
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
            rakazo_api::auth_routes::AuthMailQueue::from_process(),
            "test-secret".to_string(),
            false,
        ),
        guard,
    )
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

struct Fixture {
    org: String,
}

async fn add_user(pool: &PgPool, user: &str) {
    sqlx::query(
        r#"INSERT INTO "user" ("id", "name", "email", "emailVerified", timezone, "createdAt", "updatedAt")
           VALUES ($1, $2, $3, true, 'UTC', now(), now())
           ON CONFLICT (id) DO NOTHING"#,
    )
    .bind(user)
    .bind("Org User")
    .bind(format!("{user}@example.test"))
    .execute(pool)
    .await
    .unwrap();
}

/// One organization with its default space and one
/// membership. `space_deleting` ages the default space.
async fn add_org(
    pool: &PgPool,
    tag: &str,
    user: &str,
    role: &str,
    age_hours: i64,
    space_deleting: bool,
) -> Fixture {
    let run = nonce();
    let org = format!("org-{tag}-{run}");
    sqlx::query(
        r#"INSERT INTO organization (id, slug, name, "createdAt")
           VALUES ($1, $2, $3, now() - make_interval(hours => $4))"#,
    )
    .bind(&org)
    .bind(format!("slug-{tag}-{run}"))
    .bind(format!("Org {tag}"))
    .bind(age_hours as i32)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        r#"INSERT INTO member ("id", "organizationId", "userId", role, "createdAt")
           VALUES ($1, $2, $3, $4, now() - make_interval(hours => $5))"#,
    )
    .bind(format!("member-{org}"))
    .bind(&org)
    .bind(user)
    .bind(role)
    .bind(age_hours as i32)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        r#"INSERT INTO spaces (id, "organizationId", name, "isDefault", "deletingAt", "createdAt")
           VALUES ($1, $1, 'Default', true,
                   CASE WHEN $2 THEN now() END,
                   now() - make_interval(hours => $3))"#,
    )
    .bind(&org)
    .bind(space_deleting)
    .bind(age_hours as i32)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        r#"INSERT INTO space_members ("id", "spaceId", "organizationId", "userId", role, "createdAt")
           VALUES ($1, $2, $2, $3, 'owner', now() - make_interval(hours => $4))"#,
    )
    .bind(format!("sm-{org}"))
    .bind(&org)
    .bind(user)
    .bind(age_hours as i32)
    .execute(pool)
    .await
    .unwrap();
    Fixture {
        org,
    }
}

async fn add_space(pool: &PgPool, org: &str, space: &str, user: &str, role: &str, age_hours: i64) {
    sqlx::query(
        r#"INSERT INTO spaces (id, "organizationId", name, "createdAt")
           VALUES ($1, $2, $3, now() - make_interval(hours => $4))"#,
    )
    .bind(space)
    .bind(org)
    .bind(space)
    .bind(age_hours as i32)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        r#"INSERT INTO space_members ("id", "spaceId", "organizationId", "userId", role, "createdAt")
           VALUES ($1, $2, $3, $4, $5, now() - make_interval(hours => $6))"#,
    )
    .bind(format!("sm-{space}"))
    .bind(space)
    .bind(org)
    .bind(user)
    .bind(role)
    .bind(age_hours as i32)
    .execute(pool)
    .await
    .unwrap();
}

/// Plan test 1: create equals the personal shape — the
/// organization and its default space share one id, the
/// sealed memory document exists, and a remount sees the
/// same list.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_org_create_equals_personal_shape() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let user = format!("user-create-{}", nonce());
        add_user(&pool, &user).await;
        let email = format!("{user}@example.test");
        let app = mount(
            &pool,
            vec![("tok", actor(&user, "space-pre", &email))],
        );
        // No membership yet: the list cannot name a home.
        let (status, body) = post(
            &app,
            "tok",
            "space-pre",
            "/rpc/organizations/list",
            json!({}),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");

        let (status, created) = post(
            &app,
            "tok",
            "space-pre",
            "/rpc/organizations/create",
            json!({ "name": "Studio" }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{created}");
        let org_id = created["json"]["id"].as_str().unwrap().to_string();
        assert_eq!(created["json"]["name"], "Studio");
        let app = mount(&pool, vec![("tok", actor(&user, &org_id, &email))]);

        let (status, list) = post(&app, "tok", &org_id, "/rpc/organizations/list", json!({})).await;
        assert_eq!(status, StatusCode::OK, "{list}");
        assert_eq!(list["json"]["activeOrganizationId"], org_id);
        let entries = list["json"]["organizations"].as_array().unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0]["defaultSpaceId"], org_id);
        assert_eq!(entries[0]["name"], "Studio");

        // The home rows: member, default space, space
        // member, sealed memory document.
        let (member_role,): (String,) = sqlx::query_as(
            r#"SELECT role FROM member WHERE "organizationId" = $1 AND "userId" = $2"#,
        )
        .bind(&org_id)
        .bind(&user)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(member_role, "owner");
        let memory: i64 = sqlx::query_scalar(
            r#"SELECT count(*) FROM memory_documents
               WHERE "spaceId" = $1 AND "userId" = $2 AND path = 'MEMORY.md'"#,
        )
        .bind(&org_id)
        .bind(&user)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(memory, 1);

        // A fresh mount over the same database sees the
        // same list (the restart).
        let app2 = mount(&pool, vec![("tok", actor(&user, &org_id, &email))]);
        let (status, list2) =
            post(&app2, "tok", &org_id, "/rpc/organizations/list", json!({})).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(list2["json"], list["json"]);
    })
    .await;
}

/// Plan test 2: ordering, the hidden personal
/// organization, touched personal visibility, guest
/// spaces, and the unread flags.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_org_list_order_hidden_and_unread() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let user = format!("user-list-{}", nonce());
        add_user(&pool, &user).await;
        let email = format!("{user}@example.test");

        // The untouched personal organization (slug form).
        let personal = format!("org-personal-{}", nonce());
        sqlx::query(
            r#"INSERT INTO organization (id, slug, name, "createdAt")
               VALUES ($1, $2, 'Personal', now() - interval '30 hours')"#,
        )
        .bind(&personal)
        .bind(format!("user-{}", &user[..12]))
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            r#"INSERT INTO member ("id", "organizationId", "userId", role, "createdAt")
               VALUES ($1, $2, $3, 'owner', now() - interval '30 hours')"#,
        )
        .bind(format!("member-{personal}"))
        .bind(&personal)
        .bind(&user)
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            r#"INSERT INTO spaces (id, "organizationId", name, "isDefault", "createdAt")
               VALUES ($1, $1, 'Personal', true, now() - interval '30 hours')"#,
        )
        .bind(&personal)
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            r#"INSERT INTO space_members ("id", "spaceId", "organizationId", "userId", role, "createdAt")
               VALUES ($1, $2, $2, $3, 'owner', now() - interval '30 hours')"#,
        )
        .bind(format!("sm-{personal}"))
        .bind(&personal)
        .bind(&user)
        .execute(&pool)
        .await
        .unwrap();

        // A newer second organization: the personal one
        // hides while untouched.
        let second = add_org(&pool, "second", &user, "owner", 10, false).await;
        let app = mount(&pool, vec![("tok", actor(&user, &second.org, &email))]);
        let (status, list) = post(&app, "tok", &second.org, "/rpc/organizations/list", json!({})).await;
        assert_eq!(status, StatusCode::OK, "{list}");
        let ids: Vec<&str> = list["json"]["organizations"]
            .as_array()
            .unwrap()
            .iter()
            .map(|e| e["id"].as_str().unwrap())
            .collect();
        assert_eq!(ids, vec![second.org.as_str()]);

        // Touching the personal space (a bot) unhides it;
        // the active organization still leads.
        let bot = format!("bot-{}", nonce());
        sqlx::query(
            r#"INSERT INTO bots (id, "spaceId", "userId", name, color, "updatedAt")
               VALUES ($1, $2, $3, 'Bot', '#888888', now())"#,
        )
        .bind(&bot)
        .bind(&personal)
        .bind(&user)
        .execute(&pool)
        .await
        .unwrap();
        let (_status, list) = post(&app, "tok", &second.org, "/rpc/organizations/list", json!({})).await;
        let ids: Vec<&str> = list["json"]["organizations"]
            .as_array()
            .unwrap()
            .iter()
            .map(|e| e["id"].as_str().unwrap())
            .collect();
        assert_eq!(ids, vec![second.org.as_str(), personal.as_str()]);

        // Guest spaces keep join order; the active (via
        // the newer guest space) leads.
        let guest_org = add_org(&pool, "guestorg", &user, "guest", 5, false).await;
        let extra_space = format!("space-extra-{}", nonce());
        add_space(&pool, &guest_org.org, &extra_space, &user, "member", 4).await;
        let app = mount(&pool, vec![("tok", actor(&user, &extra_space, &email))]);
        let (_status, list) = post(&app, "tok", &extra_space, "/rpc/organizations/list", json!({})).await;
        // A guest's home is the oldest organization they
        // own (B2): the personal one, not the guest one.
        assert_eq!(list["json"]["activeOrganizationId"], personal);
        assert_eq!(list["json"]["organizations"][0]["id"], personal);
        // A pure-guest organization is not listed at all;
        // its shared spaces ride in the active entry.
        let entries = list["json"]["organizations"].as_array().unwrap();
        assert!(
            !entries.iter().any(|entry| entry["id"] == guest_org.org),
            "guest org stays out: {entries:?}"
        );
        let personal_entry = &entries[0];
        assert_eq!(
            personal_entry["spaceIds"],
            json!([personal, guest_org.org, extra_space]),
            "guest spaces beside the active organization's: {personal_entry}"
        );
    })
    .await;
}

async fn add_bot(pool: &PgPool, space: &str, user: &str, mode: &str) -> String {
    let bot = format!("bot-{}", nonce());
    sqlx::query(
        r#"INSERT INTO bots (id, "spaceId", "userId", name, color, "conversationMode", "updatedAt")
           VALUES ($1, $2, $3, 'Bot', '#888888', $4, now())"#,
    )
    .bind(&bot)
    .bind(space)
    .bind(user)
    .bind(mode)
    .execute(pool)
    .await
    .unwrap();
    bot
}

async fn add_unread_thread(
    pool: &PgPool,
    space: &str,
    user: &str,
    bot_id: Option<&str>,
    group_id: Option<&str>,
    external: Option<&str>,
) {
    add_thread(pool, space, user, bot_id, group_id, external, None, None, None).await;
}

#[allow(clippy::too_many_arguments)]
async fn add_thread(
    pool: &PgPool,
    space: &str,
    user: &str,
    bot_id: Option<&str>,
    group_id: Option<&str>,
    external: Option<&str>,
    member_bot_id: Option<&str>,
    member_user_id: Option<&str>,
    snoozed_until: Option<chrono::NaiveDateTime>,
) {
    if let Some(external_id) = external {
        let owner_bot = add_bot(pool, space, user, "shared").await;
        sqlx::query(
            r#"INSERT INTO external_conversations
                 (id, provider, "workspaceId", "externalKey", "conversationId", "spaceId", "botId", "userId", "updatedAt")
               VALUES ($1, 'test', $2, $3, $1, $2, $4, $5, now())"#,
        )
        .bind(external_id)
        .bind(space)
        .bind(format!("key-{external_id}"))
        .bind(&owner_bot)
        .bind(user)
        .execute(pool)
        .await
        .unwrap();
    }
    let thread = format!("thread-{}", nonce());
    sqlx::query(
        r#"INSERT INTO threads
             (id, "spaceId", "userId", "botId", "groupId", "externalConversationId", "memberBotId", "memberUserId")
           VALUES ($1, $2, $3, $4, $5, $6, $7, $8)"#,
    )
    .bind(&thread)
    .bind(space)
    .bind(user)
    .bind(bot_id)
    .bind(group_id)
    .bind(external)
    .bind(member_bot_id)
    .bind(member_user_id)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        r#"INSERT INTO thread_reads ("threadId", "userId", "spaceId", unread, "snoozedUntil")
           VALUES ($1, $2, $3, true, $4)"#,
    )
    .bind(&thread)
    .bind(user)
    .bind(space)
    .bind(snoozed_until)
    .execute(pool)
    .await
    .unwrap();
}

async fn unread_flag(pool: &PgPool, org: &str, space: &str, user: &str) -> bool {
    let email = format!("{user}@example.test");
    let app = mount(pool, vec![("tok", actor(user, space, &email))]);
    let (status, list) = post(&app, "tok", space, "/rpc/organizations/list", json!({})).await;
    assert_eq!(status, StatusCode::OK, "{list}");
    list["json"]["organizations"]
        .as_array()
        .unwrap()
        .iter()
        .find(|entry| entry["id"] == org)
        .expect("org listed")["hasUnread"]
        .as_bool()
        .unwrap_or(false)
}

/// Plan test 2 (unread half, B8-B9) as TS `unreadInboxChat`
/// actually reads: shared-bot threads count, private bots
/// count only on member threads, groups count at two
/// member bots, external threads never count, and a
/// snoozed chat does not count until it wakes.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_org_unread_flags() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let user = format!("user-unread-{}", nonce());
        add_user(&pool, &user).await;

        // Home organization: an external thread never counts.
        let home = add_org(&pool, "home", &user, "owner", 3, false).await;
        add_unread_thread(&pool, &home.org, &user, None, None, Some("ext-1")).await;
        assert!(!unread_flag(&pool, &home.org, &home.org, &user).await);

        // A shared bot's thread counts.
        let shared_org = add_org(&pool, "shared", &user, "owner", 4, false).await;
        let shared_bot = add_bot(&pool, &shared_org.org, &user, "shared").await;
        add_unread_thread(&pool, &shared_org.org, &user, Some(&shared_bot), None, None).await;
        assert!(unread_flag(&pool, &shared_org.org, &home.org, &user).await);

        // A private bot counts only on a member thread
        // addressed to this person.
        let priv_org = add_org(&pool, "priv", &user, "owner", 5, false).await;
        let priv_bot = add_bot(&pool, &priv_org.org, &user, "private").await;
        add_unread_thread(&pool, &priv_org.org, &user, Some(&priv_bot), None, None).await;
        assert!(!unread_flag(&pool, &priv_org.org, &home.org, &user).await);
        add_thread(
            &pool,
            &priv_org.org,
            &user,
            None,
            None,
            None,
            Some(&priv_bot),
            Some(&user),
            None,
        )
        .await;
        assert!(unread_flag(&pool, &priv_org.org, &home.org, &user).await);

        // A snoozed shared thread does not count yet.
        let snooze_org = add_org(&pool, "snooze", &user, "owner", 6, false).await;
        let snooze_bot = add_bot(&pool, &snooze_org.org, &user, "shared").await;
        add_thread(
            &pool,
            &snooze_org.org,
            &user,
            Some(&snooze_bot),
            None,
            None,
            None,
            None,
            Some(chrono::Utc::now().naive_utc() + chrono::Duration::hours(2)),
        )
        .await;
        assert!(!unread_flag(&pool, &snooze_org.org, &home.org, &user).await);

        // Group: one member bot does not count, two do.
        let group_org = add_org(&pool, "group", &user, "owner", 7, false).await;
        let gbot = add_bot(&pool, &group_org.org, &user, "shared").await;
        let group = format!("group-{}", nonce());
        sqlx::query(
            r#"INSERT INTO chat_groups (id, "spaceId", "userId", name, "updatedAt")
               VALUES ($1, $2, $3, 'G', now())"#,
        )
        .bind(&group)
        .bind(&group_org.org)
        .bind(&user)
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            r#"INSERT INTO chat_group_members (id, "groupId", "botId") VALUES ($1, $2, $3)"#,
        )
        .bind(format!("gm-{}", nonce()))
        .bind(&group)
        .bind(&gbot)
        .execute(&pool)
        .await
        .unwrap();
        add_unread_thread(&pool, &group_org.org, &user, None, Some(&group), None).await;
        assert!(!unread_flag(&pool, &group_org.org, &home.org, &user).await);
        let bot2 = add_bot(&pool, &group_org.org, &user, "shared").await;
        sqlx::query(
            r#"INSERT INTO chat_group_members (id, "groupId", "botId") VALUES ($1, $2, $3)"#,
        )
        .bind(format!("gm-{}", nonce()))
        .bind(&group)
        .bind(&bot2)
        .execute(&pool)
        .await
        .unwrap();
        assert!(unread_flag(&pool, &group_org.org, &home.org, &user).await);
    })
    .await;
}

/// Plan test 3 (B9-B10): the name rules and the ten limit.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_org_create_names_and_limit() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let user = format!("user-names-{}", nonce());
        add_user(&pool, &user).await;
        let email = format!("{user}@example.test");
        let app = mount(&pool, vec![("tok", actor(&user, "space-pre", &email))]);
        let create = |name: String| {
            let app = app.clone();
            async move {
                post(
                    &app,
                    "tok",
                    "space-pre",
                    "/rpc/organizations/create",
                    json!({ "name": name }),
                )
                .await
            }
        };
        // 60 units pass (and trim).
        let (status, body) = create(format!("  {}  ", "a".repeat(60))).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["json"]["name"].as_str().unwrap().len(), 60);
        // 61 units, blank, punctuation-only, and a UUID are
        // the readable-name refusal.
        for name in [
            "a".repeat(61),
            "   ".to_string(),
            "---".to_string(),
            "3f8a2c1e-9b4d-4e5f-a6b7-c8d9e0f1a2b3".to_string(),
        ] {
            let (status, body) = create(name.clone()).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{name}: {body}");
            assert_eq!(
                body["message"],
                "Organization name must be readable and between 1 and 60 characters",
                "{name}"
            );
        }

        // The limit: one already created above, nine more,
        // the eleventh refused.
        for index in 0..9 {
            let (status, body) = create(format!("Org number {index}")).await;
            assert_eq!(status, StatusCode::OK, "{body}");
        }
        let (status, body) = create("One too many".to_string()).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(body["message"], "You can have up to 10 organizations.");
    })
    .await;
}

/// Plan test 4 (B13): rename is the owner's, on a live
/// organization, exact owner role.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_org_rename_rules() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let run = nonce();
        let owner = format!("user-owner-{run}");
        let admin = format!("user-admin-{run}");
        let member = format!("user-member-{run}");
        let outsider = format!("user-outside-{run}");
        let almost = format!("user-almost-{run}");
        for user in [&owner, &admin, &member, &outsider, &almost] {
            add_user(&pool, user).await;
        }
        let fx = add_org(&pool, "rename", &owner, "owner", 2, false).await;
        for (user, role) in [
            (&admin, "admin"),
            (&member, "member"),
            (&almost, "not-owner"),
        ] {
            sqlx::query(
                r#"INSERT INTO member ("id", "organizationId", "userId", role, "createdAt")
                   VALUES ($1, $2, $3, $4, now())"#,
            )
            .bind(format!("member-{user}"))
            .bind(&fx.org)
            .bind(user)
            .bind(role)
            .execute(&pool)
            .await
            .unwrap();
        }
        let app = mount(
            &pool,
            vec![
                (
                    "owner-tok",
                    actor(&owner, &fx.org, &format!("{owner}@example.test")),
                ),
                (
                    "admin-tok",
                    actor(&admin, &fx.org, &format!("{admin}@example.test")),
                ),
                (
                    "member-tok",
                    actor(&member, &fx.org, &format!("{member}@example.test")),
                ),
                (
                    "outside-tok",
                    actor(
                        &outsider,
                        &fx.org,
                        &format!("{outsider}@example.test"),
                    ),
                ),
                (
                    "almost-tok",
                    actor(&almost, &fx.org, &format!("{almost}@example.test")),
                ),
            ],
        );
        let rename = |token: &str, name: &str| {
            let app = app.clone();
            let org = fx.org.clone();
            let token = token.to_owned();
            let name = name.to_owned();
            async move {
                post(
                    &app,
                    &token,
                    &org,
                    "/rpc/organizations/rename",
                    json!({ "organizationId": org, "name": name }),
                )
                .await
            }
        };
        let (status, body) = rename("owner-tok", "  Renamed Studio  ").await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["json"]["name"], "Renamed Studio");
        // almost-tok's role contains "owner" as a substring,
        // which is what TS rename checks (OWNER = contains):
        // it renames. The others do not.
        let (status, body) = rename("almost-tok", "Almost Renamed").await;
        assert_eq!(status, StatusCode::OK, "{body}");
        for token in ["admin-tok", "member-tok", "outside-tok"] {
            let (status, body) = rename(token, "Nope").await;
            assert_eq!(status, StatusCode::NOT_FOUND, "{token}: {body}");
            assert_eq!(body["code"], "NOT_FOUND");
            assert_eq!(body["message"], "Resource not found");
        }
        let (status, body) = rename("owner-tok", "---").await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");

        // A deleting organization is gone for renaming.
        let dying = add_org(&pool, "dying", &owner, "owner", 3, true).await;
        let app = mount(
            &pool,
            vec![(
                "owner-tok",
                actor(&owner, &dying.org, &format!("{owner}@example.test")),
            )],
        );
        let (status, body) = post(
            &app,
            "owner-tok",
            &dying.org,
            "/rpc/organizations/rename",
            json!({ "organizationId": dying.org, "name": "Late" }),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    })
    .await;
}

/// Plan test 5 (B14-B21): the members list order and
/// flags, invitations for managers only, setRole rules
/// and the invitation cascade.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_org_members_and_roles() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let run = nonce();
        let owner = format!("user-m-owner-{run}");
        let admin = format!("user-m-admin-{run}");
        let member = format!("user-m-member-{run}");
        let guest_owner = format!("user-m-guest-{run}");
        let guest_plain = format!("user-m-gplain-{run}");
        for user in [&owner, &admin, &member, &guest_owner, &guest_plain] {
            add_user(&pool, user).await;
        }
        let fx = add_org(&pool, "members", &owner, "owner", 9, false).await;
        let add_member = |user: &str, role: &str, age_hours: i64| {
            let pool = pool.clone();
            let org = fx.org.clone();
            let user = user.to_string();
            let role = role.to_string();
            async move {
                sqlx::query(
                    r#"INSERT INTO member ("id", "organizationId", "userId", role, "createdAt")
                       VALUES ($1, $2, $3, $4, now() - make_interval(hours => $5))"#,
                )
                .bind(format!("member-{user}"))
                .bind(&org)
                .bind(&user)
                .bind(&role)
                .bind(age_hours as i32)
                .execute(&pool)
                .await
                .unwrap();
            }
        };
        add_member(&admin, "admin", 8).await;
        add_member(&member, "member", 7).await;
        add_member(&guest_owner, "guest", 6).await;
        add_member(&guest_plain, "guest", 5).await;
        // The part-way removal: guest still owning a space.
        sqlx::query(
            r#"INSERT INTO space_members ("id", "spaceId", "organizationId", "userId", role, "createdAt")
               VALUES ($1, $2, $3, $4, 'owner', now())
               ON CONFLICT ("spaceId", "userId") DO UPDATE SET role = 'owner'"#,
        )
        .bind(format!("sm-guest-{run}"))
        .bind(&fx.org)
        .bind(&fx.org)
        .bind(&guest_owner)
        .execute(&pool)
        .await
        .unwrap();
        // One open invitation from the admin, one expired.
        let invite = format!("invite-{run}");
        sqlx::query(
            r#"INSERT INTO invitation ("id", "organizationId", "inviterId", email, status, "expiresAt", "createdAt")
               VALUES ($1, $2, $3, 'new@example.test', 'pending', now() + interval '7 days', now())"#,
        )
        .bind(&invite)
        .bind(&fx.org)
        .bind(&admin)
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            r#"INSERT INTO invitation ("id", "organizationId", "inviterId", email, status, "expiresAt", "createdAt")
               VALUES ($1, $2, $3, 'old@example.test', 'pending', now() - interval '1 day', now() - interval '8 days')"#,
        )
        .bind(format!("invite-old-{run}"))
        .bind(&fx.org)
        .bind(&admin)
        .execute(&pool)
        .await
        .unwrap();

        let app = mount(
            &pool,
            vec![
                ("admin-tok", actor(&admin, &fx.org, &format!("{admin}@example.test"))),
                ("member-tok", actor(&member, &fx.org, &format!("{member}@example.test"))),
                (
                    "guest-tok",
                    actor(&guest_plain, &fx.org, &format!("{guest_plain}@example.test")),
                ),
            ],
        );
        let list = |token: &str| {
            let app = app.clone();
            let org = fx.org.clone();
            let token = token.to_owned();
            async move {
                post(
                    &app,
                    &token,
                    &org,
                    "/rpc/organizations/members/list",
                    json!({ "organizationId": org }),
                )
                .await
            }
        };
        let (status, body) = list("admin-tok").await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let members = body["json"]["members"].as_array().unwrap();
        let ids: Vec<&str> = members
            .iter()
            .map(|m| m["userId"].as_str().unwrap())
            .collect();
        assert_eq!(
            ids,
            vec![
                owner.as_str(),
                admin.as_str(),
                member.as_str(),
                guest_owner.as_str()
            ],
            "order: {members:?}"
        );
        assert_eq!(body["json"]["canManage"], true);
        assert_eq!(members[0]["manageable"], false, "owner not manageable");
        assert_eq!(members[1]["manageable"], false, "self not manageable");
        assert_eq!(members[2]["manageable"], true);
        assert_eq!(members[3]["roleChangeable"], false, "guest role fixed");
        let invitations = body["json"]["invitations"].as_array().unwrap();
        assert_eq!(invitations.len(), 1);
        assert_eq!(
            invitations[0]["url"],
            format!("https://example.test/join/{invite}")
        );

        let (status, body) = list("member-tok").await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["json"]["canManage"], false);
        assert_eq!(body["json"]["invitations"].as_array().unwrap().len(), 0);

        let (status, body) = list("guest-tok").await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");

        // setRole: admin demotes the member's inviter...
        // (here: owner demotes admin; admin's invitation
        // is canceled, the expired one untouched.)
        let app_owner = mount(
            &pool,
            vec![("owner-tok", actor(&owner, &fx.org, &format!("{owner}@example.test")))],
        );
        let (status, body) = post(
            &app_owner,
            "owner-tok",
            &fx.org,
            "/rpc/organizations/members/setRole",
            json!({ "organizationId": fx.org, "userId": admin, "role": "member" }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let invite_status: String = sqlx::query_scalar(
            r#"SELECT status FROM invitation WHERE id = $1"#,
        )
        .bind(&invite)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(invite_status, "canceled");

        // Member caller: 403. Outsider target: 404. Owner
        // target: 400.
        let (status, body) = post(
            &app,
            "member-tok",
            &fx.org,
            "/rpc/organizations/members/setRole",
            json!({ "organizationId": fx.org, "userId": owner, "role": "member" }),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
        let (status, body) = post(
            &app_owner,
            "owner-tok",
            &fx.org,
            "/rpc/organizations/members/setRole",
            json!({ "organizationId": fx.org, "userId": "user-absent", "role": "member" }),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
        let (status, body) = post(
            &app_owner,
            "owner-tok",
            &fx.org,
            "/rpc/organizations/members/setRole",
            json!({ "organizationId": fx.org, "userId": owner, "role": "member" }),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(
            body["message"],
            "The organization's owner cannot be removed or given another role"
        );
    })
    .await;
}

/// Plan test 6 (B22-B25): domain normalization, the
/// twenty cap, manager-only changes, and one audit row
/// per real change.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_org_allowed_domains() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let run = nonce();
        let owner = format!("user-d-owner-{run}");
        let member = format!("user-d-member-{run}");
        add_user(&pool, &owner).await;
        add_user(&pool, &member).await;
        let fx = add_org(&pool, "domains", &owner, "owner", 2, false).await;
        sqlx::query(
            r#"INSERT INTO member ("id", "organizationId", "userId", role, "createdAt")
               VALUES ($1, $2, $3, 'member', now())"#,
        )
        .bind(format!("member-{member}"))
        .bind(&fx.org)
        .bind(&member)
        .execute(&pool)
        .await
        .unwrap();
        let app = mount(
            &pool,
            vec![
                (
                    "owner-tok",
                    actor(&owner, &fx.org, &format!("{owner}@example.test")),
                ),
                (
                    "member-tok",
                    actor(&member, &fx.org, &format!("{member}@example.test")),
                ),
            ],
        );
        let change = |token: &str, path: &str, domain: String| {
            let app = app.clone();
            let org = fx.org.clone();
            let token = token.to_owned();
            let path = path.to_owned();
            async move {
                post(
                    &app,
                    &token,
                    &org,
                    &path,
                    json!({ "organizationId": org, "domain": domain }),
                )
                .await
            }
        };
        let add = |token: &str, domain: String| {
            change(token, "/rpc/organizations/members/addAllowedDomain", domain)
        };
        let remove = |token: &str, domain: String| {
            change(
                token,
                "/rpc/organizations/members/removeAllowedDomain",
                domain,
            )
        };

        let (status, body) = add("owner-tok", "Example.COM".to_string()).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["json"]["allowedDomains"], json!(["example.com"]));
        // The same domain again: unchanged, still one entry.
        let (status, body) = add("owner-tok", "@example.com".to_string()).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["json"]["allowedDomains"], json!(["example.com"]));
        // Not a plain host name.
        for bad in ["bad_domain", "localhost", "messaging.invalid", "-bad.com"] {
            let (status, body) = add("owner-tok", bad.to_string()).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{bad}: {body}");
            assert_eq!(body["code"], "INVALID_ALLOWED_DOMAIN");
            assert_eq!(body["message"], "Enter a domain such as example.com");
        }
        // Managers only.
        let (status, body) = add("member-tok", "other.com".to_string()).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");

        // Fill to twenty; the twenty-first is refused.
        for index in 0..19 {
            let (status, body) = add("owner-tok", format!("d{index}.example.com")).await;
            assert_eq!(status, StatusCode::OK, "{body}");
        }
        let (status, body) = add("owner-tok", "overflow.example.com".to_string()).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(body["message"], "Add at most 20 allowed domains");

        // Removal by differently-cased input.
        let (status, body) = remove("owner-tok", "EXAMPLE.com".to_string()).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let domains = body["json"]["allowedDomains"].as_array().unwrap();
        assert_eq!(domains.len(), 19);
        assert!(!domains.iter().any(|d| d == "example.com"));

        // One audit row per real change: 1 add + 19 fills +
        // 1 removal = 21; the duplicate add wrote none.
        let audits: i64 = sqlx::query_scalar(
            r#"SELECT count(*) FROM "audit_events"
               WHERE "organizationId" = $1
                 AND action = 'organization.allowed_domains.updated'"#,
        )
        .bind(&fx.org)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(audits, 21);
    })
    .await;
}
