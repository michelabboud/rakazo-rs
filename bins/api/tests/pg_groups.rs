//! ORG-9 gated PG acceptance: group list, open, create,
//! duplicate and update over Postgres (plan tests 1-10).
//! The router is mounted with a static-map guard; each
//! test runs in its own template database copy.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use serde_json::{Value, json};
use sqlx::PgPool;
use tower::ServiceExt;

use rakazo_api::artifact_storage::LocalArtifactStorage;
use rakazo_api::auth_guard::{ActorContext, ActorResolver, SignedInGuard};
use rakazo_api::rpc_computer2::{ComputerSupervisor, FakeSupervisor};
use rakazo_api::rpc_groups_pg::{GroupsPgState, router_with_guard};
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
            .map(|d| (d.as_nanos() % 1_000_000_000) as u64)
            .unwrap_or(0)
    )
}

fn actor(user: &str, space: &str) -> Actor {
    Actor {
        user_id: rakazo_contracts::ids::Id::new(user.to_owned()).unwrap(),
        space_id: rakazo_contracts::ids::Id::new(space.to_owned()).unwrap(),
        email: format!("{user}@example.test"),
        is_deployment_owner: false,
    }
}

fn mount(
    pool: &PgPool,
    supervisor: Arc<dyn ComputerSupervisor>,
    storage: LocalArtifactStorage,
    actors: Vec<(&str, Actor)>,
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
        GroupsPgState::new(pool.clone(), supervisor, storage),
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

fn temp_storage(tag: &str) -> LocalArtifactStorage {
    let root: PathBuf = std::env::temp_dir().join(format!("rakazo-groups-{tag}-{}", nonce()));
    std::fs::create_dir_all(&root).unwrap();
    LocalArtifactStorage::new(root)
}

struct Fixture {
    space: String,
    user: String,
    other_user: String,
}

async fn add_user(pool: &PgPool, user: &str) {
    sqlx::query(
        r#"INSERT INTO "user" ("id", "name", "email", "emailVerified", timezone, "createdAt", "updatedAt")
           VALUES ($1, 'User', $2, true, 'UTC', now(), now())
           ON CONFLICT (id) DO NOTHING"#,
    )
    .bind(user)
    .bind(format!("{user}@example.test"))
    .execute(pool)
    .await
    .unwrap();
}

async fn base(pool: &PgPool, tag: &str) -> Fixture {
    let run = nonce();
    let user = format!("user-{tag}-{run}");
    let other_user = format!("other-{tag}-{run}");
    add_user(pool, &user).await;
    add_user(pool, &other_user).await;
    let org = format!("org-{tag}-{run}");
    sqlx::query(
        r#"INSERT INTO organization (id, slug, name, "createdAt") VALUES ($1, $2, $3, now())"#,
    )
    .bind(&org)
    .bind(format!("slug-{tag}-{run}"))
    .bind("Org")
    .execute(pool)
    .await
    .unwrap();
    let space = org.clone();
    sqlx::query(
        r#"INSERT INTO spaces (id, "organizationId", name, "isDefault", "createdAt")
           VALUES ($1, $1, 'Default', true, now())"#,
    )
    .bind(&space)
    .execute(pool)
    .await
    .unwrap();
    for (index, member) in [&user, &other_user].iter().enumerate() {
        let member_id = format!("member-{org}-{member}");
        sqlx::query(
            r#"INSERT INTO member ("id", "organizationId", "userId", role, "createdAt")
               VALUES ($1, $2, $3, 'member', now())"#,
        )
        .bind(&member_id)
        .bind(&org)
        .bind(member)
        .execute(pool)
        .await
        .unwrap();
        // The member insert trigger writes a default-space
        // row; replace it with this suite's explicit row.
        sqlx::query(r#"DELETE FROM space_members WHERE id = 'default-space-member:' || $1"#)
            .bind(&member_id)
            .execute(pool)
            .await
            .unwrap();
        sqlx::query(
            r#"INSERT INTO space_members (id, "spaceId", "organizationId", "userId", role, "createdAt")
               VALUES ($1, $2, $3, $4, 'member', now() + ($5 || ' seconds')::interval)"#,
        )
        .bind(format!("spacemember-{tag}-{index}-{run}"))
        .bind(&space)
        .bind(&org)
        .bind(member)
        .bind(index.to_string())
        .execute(pool)
        .await
        .unwrap();
    }
    Fixture {
        space,
        user,
        other_user,
    }
}

async fn add_bot(
    pool: &PgPool,
    fx: &Fixture,
    tag: &str,
    name: &str,
    archived: bool,
) -> String {
    let bot = format!("bot-{tag}-{name}-{}", nonce());
    sqlx::query(
        r#"INSERT INTO bots (id, "spaceId", "userId", name, color, "conversationMode", "archivedAt", "createdAt", "updatedAt")
           VALUES ($1, $2, $3, $4, 'blue', 'shared', $5::timestamp, now(), now())"#,
    )
    .bind(&bot)
    .bind(&fx.space)
    .bind(&fx.user)
    .bind(name)
    .bind(if archived {
        Some("2026-01-01 00:00:00")
    } else {
        None
    })
    .execute(pool)
    .await
    .unwrap();
    bot
}

/// A bot row in someone else's space (G2's foreign bot).
async fn add_foreign_bot(pool: &PgPool, fx: &Fixture, tag: &str) -> String {
    let run = nonce();
    let org = format!("org-foreign-{tag}-{run}");
    sqlx::query(
        r#"INSERT INTO organization (id, slug, name, "createdAt") VALUES ($1, $2, 'F', now())"#,
    )
    .bind(&org)
    .bind(format!("slug-foreign-{tag}-{run}"))
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        r#"INSERT INTO spaces (id, "organizationId", name, "isDefault", "createdAt")
           VALUES ($1, $1, 'Foreign', true, now())"#,
    )
    .bind(&org)
    .execute(pool)
    .await
    .unwrap();
    let bot = format!("bot-foreign-{tag}-{run}");
    sqlx::query(
        r#"INSERT INTO bots (id, "spaceId", "userId", name, color, "conversationMode", "createdAt", "updatedAt")
           VALUES ($1, $2, $3, 'Foreign', 'red', 'shared', now(), now())"#,
    )
    .bind(&bot)
    .bind(&org)
    .bind(&fx.user)
    .execute(pool)
    .await
    .unwrap();
    bot
}

async fn add_message(
    pool: &PgPool,
    fx: &Fixture,
    thread: &str,
    seq: i32,
    blocks: Value,
) -> String {
    let id = format!("msg-{}-{seq}", nonce());
    sqlx::query(
        r#"INSERT INTO messages (id, "threadId", seq, role, blocks, "authorUserId")
           VALUES ($1, $2, $3, 'user', $4::jsonb, $5)"#,
    )
    .bind(&id)
    .bind(thread)
    .bind(seq)
    .bind(blocks.to_string())
    .bind(&fx.user)
    .execute(pool)
    .await
    .unwrap();
    id
}

/// One canonical run + task + mirror (attempt while
/// running) with its queued job row, as the lifecycle
/// suite does.
async fn add_run(
    pool: &PgPool,
    fx: &Fixture,
    thread: &str,
    bot: &str,
    status: &str,
    trigger: &str,
) -> String {
    let run_id = format!("run-{}", nonce());
    let task_id = format!("task-{run_id}");
    sqlx::query(
        r#"INSERT INTO tasks (id, "spaceId", "botId", "threadId", "userId", prompt, status, "createdAt", "updatedAt")
           VALUES ($1, $2, $3, $4, $5, 'work', 'queued', now(), now())"#,
    )
    .bind(&task_id)
    .bind(&fx.space)
    .bind(bot)
    .bind(thread)
    .bind(&fx.user)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        r#"INSERT INTO runs (id, "spaceId", "botId", "threadId", "taskId", "userId", status, trigger,
             "modelProvider", "modelId", "thinkingLevel", "createdAt", "updatedAt")
           VALUES ($1, $2, $3, $4, $5, $6, $7, $8, 'test', 'test-model', 'medium', now(), now())"#,
    )
    .bind(&run_id)
    .bind(&fx.space)
    .bind(bot)
    .bind(thread)
    .bind(&task_id)
    .bind(&fx.user)
    .bind(status)
    .bind(trigger)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        r#"INSERT INTO public.rakazo_runs
             (run_id, bot_id, thread_id, prompt, model_provider, model_id, status, status_history,
              task_id, space_id, user_id, created_at, updated_at, trigger)
           VALUES ($1, $2, $3, 'work', 'test', 'test-model', $4, '["queued"]'::jsonb,
                   $5, $6, $7, now(), now(), $8)"#,
    )
    .bind(&run_id)
    .bind(bot)
    .bind(thread)
    .bind(status)
    .bind(&task_id)
    .bind(&fx.space)
    .bind(&fx.user)
    .bind(trigger)
    .execute(pool)
    .await
    .unwrap();
    if status == "running" || status == "leased" {
        sqlx::query(
            r#"INSERT INTO attempts (id, "runId", fence, status)
               VALUES ($1, $2, 1, 'running')"#,
        )
        .bind(format!("attempt-{run_id}"))
        .bind(&run_id)
        .execute(pool)
        .await
        .unwrap();
    }
    sqlx::query("INSERT INTO rakazo_jobs (task, key) VALUES ('run', $1)")
        .bind(format!("run:{run_id}"))
        .execute(pool)
        .await
        .unwrap();
    run_id
}

async fn count_where(pool: &PgPool, sql: &'static str, bind: &str) -> i64 {
    sqlx::query_scalar::<_, i64>(sql)
        .bind(bind)
        .fetch_one(pool)
        .await
        .unwrap()
}

fn member_ids(group: &Value) -> Vec<String> {
    group["members"]
        .as_array()
        .expect("members array")
        .iter()
        .map(|m| m["botId"].as_str().expect("botId").to_owned())
        .collect()
}

fn create_body(name: &str, bot_ids: &[String]) -> Value {
    json!({"json": {"name": name, "botIds": bot_ids}})
}

fn group_body(group: &str) -> Value {
    json!({"json": {"groupId": group}})
}

/// Plan test 1 (G4, G5, G8, G10): create with bots in the
/// order C, A, B — the exact answer shape, the same order
/// in list and get (also after a remount), one thread,
/// the preview from the newest message, and the get page
/// ascending.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_create_order_and_get() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = base(&pool, "create").await;
        let a = add_bot(&pool, &fx, "create", "A", false).await;
        let b = add_bot(&pool, &fx, "create", "B", false).await;
        let c = add_bot(&pool, &fx, "create", "C", false).await;

        let fake = Arc::new(FakeSupervisor::new());
        let supervisor: Arc<dyn ComputerSupervisor> = fake;
        let app = mount(
            &pool,
            supervisor.clone(),
            temp_storage("create"),
            vec![("tok-owner", actor(&fx.user, &fx.space))],
        );
        let (status, body) = post(
            &app,
            "tok-owner",
            &fx.space,
            "/rpc/groups/create",
            create_body("  Team Chat  ", &[c.clone(), a.clone(), b.clone()]),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let group = body["json"].clone();
        let group_id = group["id"].as_str().expect("id").to_owned();
        let thread_id = group["threadId"].as_str().expect("threadId").to_owned();
        assert_eq!(group["spaceId"], fx.space);
        assert_eq!(group["name"], "Team Chat");
        assert_eq!(group["pinned"], false);
        assert_eq!(group["sectionId"], Value::Null);
        assert_eq!(group["archivedAt"], Value::Null);
        assert_eq!(group["preview"], "");
        assert_eq!(group["unread"], false);
        assert_eq!(group["snoozedUntil"], Value::Null);
        assert_eq!(member_ids(&group), vec![c.clone(), a.clone(), b.clone()]);
        assert_eq!(
            count_where(
                &pool,
                "SELECT count(*) FROM threads WHERE \"groupId\" = $1",
                &group_id,
            )
            .await,
            1
        );

        // Preview: newest message's first text block, plain.
        add_message(
            &pool,
            &fx,
            &thread_id,
            1,
            json!([{"kind":"text","text":"first"}]),
        )
        .await;
        add_message(
            &pool,
            &fx,
            &thread_id,
            2,
            json!([{"kind":"text","text":"**Second** line\nnext"}]),
        )
        .await;
        let (status, body) = post(
            &app,
            "tok-owner",
            &fx.space,
            "/rpc/groups/list",
            json!({"json": {}}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let listed = &body["json"][0];
        assert_eq!(listed["id"], group_id);
        assert_eq!(listed["preview"], "Second line next", "{listed}");
        assert_eq!(member_ids(listed), vec![c.clone(), a.clone(), b.clone()]);

        // A fresh mount over the same pool sees the same group.
        let app2 = mount(
            &pool,
            supervisor,
            temp_storage("create2"),
            vec![("tok-owner", actor(&fx.user, &fx.space))],
        );
        let (status, body) = post(
            &app2,
            "tok-owner",
            &fx.space,
            "/rpc/groups/get",
            group_body(&group_id),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let detail = &body["json"];
        assert_eq!(detail["id"], group_id);
        assert_eq!(member_ids(detail), vec![c.clone(), a.clone(), b.clone()]);
        let messages = detail["messages"].as_array().expect("messages");
        assert_eq!(messages.len(), 2, "{detail}");
        assert_eq!(messages[0]["seq"], 1);
        assert_eq!(messages[1]["seq"], 2);
    })
    .await;
}

/// Plan test 2 (G1-G3): the validation matrix — name
/// length, bot count and duplicates are the generic 400;
/// an archived or foreign bot is the 404; a paused space
/// the 403 and a deleting space the 409.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_create_validation_matrix() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = base(&pool, "valid").await;
        let mut bots: Vec<String> = Vec::new();
        for i in 0..11 {
            bots.push(
                add_bot(&pool, &fx, &format!("valid{i}"), &format!("B{i}"), false).await,
            );
        }
        let archived = add_bot(&pool, &fx, "validarch", "Arch", true).await;
        let foreign = add_foreign_bot(&pool, &fx, "valid").await;

        let fake = Arc::new(FakeSupervisor::new());
        let supervisor: Arc<dyn ComputerSupervisor> = fake;
        let app = mount(
            &pool,
            supervisor,
            temp_storage("valid"),
            vec![("tok-owner", actor(&fx.user, &fx.space))],
        );
        let two = &bots[..2];
        let ten = &bots[..10];
        let eleven = &bots[..11];

        // Name length at the boundary (UTF-16 units after trim).
        let (status, body) = post(
            &app,
            "tok-owner",
            &fx.space,
            "/rpc/groups/create",
            create_body(&"n".repeat(80), two),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let (status, _body) = post(
            &app,
            "tok-owner",
            &fx.space,
            "/rpc/groups/create",
            create_body(&"n".repeat(81), two),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        let (status, _body) = post(
            &app,
            "tok-owner",
            &fx.space,
            "/rpc/groups/create",
            create_body("   ", two),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);

        // Bot counts: 1 and 11 refused, 2 and 10 fine.
        let (status, _body) = post(
            &app,
            "tok-owner",
            &fx.space,
            "/rpc/groups/create",
            create_body("Solo", &bots[..1]),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        let (status, _body) = post(
            &app,
            "tok-owner",
            &fx.space,
            "/rpc/groups/create",
            create_body("Eleven", eleven),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        let (status, body) = post(
            &app,
            "tok-owner",
            &fx.space,
            "/rpc/groups/create",
            create_body("Ten", ten),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");

        // A bot twice.
        let dup = vec![bots[0].clone(), bots[0].clone()];
        let (status, _body) = post(
            &app,
            "tok-owner",
            &fx.space,
            "/rpc/groups/create",
            create_body("Dup", &dup),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);

        // Archived and foreign bots: the 404.
        for bad in [&archived, &foreign] {
            let pair = vec![bots[0].clone(), bad.clone()];
            let (status, body) = post(
                &app,
                "tok-owner",
                &fx.space,
                "/rpc/groups/create",
                create_body("Bad bot", &pair),
            )
            .await;
            assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
            assert_eq!(body["message"], "Resource not found", "{body}");
        }

        // Paused space: 403 SPACE_PAUSED. Deleting: 409.
        sqlx::query(r#"UPDATE spaces SET "pausedAt" = now() WHERE id = $1"#)
            .bind(&fx.space)
            .execute(&pool)
            .await
            .unwrap();
        let (status, body) = post(
            &app,
            "tok-owner",
            &fx.space,
            "/rpc/groups/create",
            create_body("Paused", two),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
        assert_eq!(body["code"], "SPACE_PAUSED", "{body}");

        sqlx::query(r#"UPDATE spaces SET "pausedAt" = NULL, "deletingAt" = now() WHERE id = $1"#)
            .bind(&fx.space)
            .execute(&pool)
            .await
            .unwrap();
        let (status, body) = post(
            &app,
            "tok-owner",
            &fx.space,
            "/rpc/groups/create",
            create_body("Deleting", two),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        assert_eq!(
            body["message"],
            "Space deletion is already in progress",
            "{body}"
        );
    })
    .await;
}

/// Plan test 3 (G6): member status — a queued plus a
/// waiting run reads `waiting_input`; a background
/// (tickets) run does not count.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_member_status() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = base(&pool, "status").await;
        let busy = add_bot(&pool, &fx, "status", "Busy", false).await;
        let ticket = add_bot(&pool, &fx, "status", "Ticket", false).await;
        let idle = add_bot(&pool, &fx, "status", "Idle", false).await;

        let fake = Arc::new(FakeSupervisor::new());
        let supervisor: Arc<dyn ComputerSupervisor> = fake;
        let app = mount(
            &pool,
            supervisor,
            temp_storage("status"),
            vec![("tok-owner", actor(&fx.user, &fx.space))],
        );
        let (status, body) = post(
            &app,
            "tok-owner",
            &fx.space,
            "/rpc/groups/create",
            create_body("Statuses", &[busy.clone(), ticket.clone(), idle.clone()]),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let thread_id = body["json"]["threadId"].as_str().unwrap().to_owned();

        add_run(&pool, &fx, &thread_id, &busy, "queued", "user").await;
        add_run(&pool, &fx, &thread_id, &busy, "waiting_input", "user").await;
        add_run(&pool, &fx, &thread_id, &ticket, "running", "tickets").await;

        let (status, body) = post(
            &app,
            "tok-owner",
            &fx.space,
            "/rpc/groups/list",
            json!({"json": {}}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let members = &body["json"][0]["members"];
        let by_bot = |id: &str| {
            members
                .as_array()
                .unwrap()
                .iter()
                .find(|m| m["botId"] == id)
                .unwrap()["status"]
                .as_str()
                .unwrap()
                .to_owned()
        };
        assert_eq!(by_bot(&busy), "waiting_input", "{members}");
        assert_eq!(by_bot(&ticket), "idle", "{members}");
        assert_eq!(by_bot(&idle), "idle", "{members}");
    })
    .await;
}

/// Plan test 4 (G7): two members with different read
/// state see different `unread` (and their own snooze).
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_read_state_per_member() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = base(&pool, "reads").await;
        let b1 = add_bot(&pool, &fx, "reads", "B1", false).await;
        let b2 = add_bot(&pool, &fx, "reads", "B2", false).await;

        let fake = Arc::new(FakeSupervisor::new());
        let supervisor: Arc<dyn ComputerSupervisor> = fake;
        let app = mount(
            &pool,
            supervisor,
            temp_storage("reads"),
            vec![
                ("tok-owner", actor(&fx.user, &fx.space)),
                ("tok-other", actor(&fx.other_user, &fx.space)),
            ],
        );
        let (status, body) = post(
            &app,
            "tok-owner",
            &fx.space,
            "/rpc/groups/create",
            create_body("Reads", &[b1, b2]),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let thread_id = body["json"]["threadId"].as_str().unwrap().to_owned();

        // Only the owner's read row says unread.
        sqlx::query(
            r#"INSERT INTO thread_reads ("threadId", "userId", "spaceId", unread, "lastReadSeq", "snoozedUntil")
               VALUES ($1, $2, $3, true, 3, now() + interval '1 hour')"#,
        )
        .bind(&thread_id)
        .bind(&fx.user)
        .bind(&fx.space)
        .execute(&pool)
        .await
        .unwrap();

        let (status, body) = post(
            &app,
            "tok-owner",
            &fx.space,
            "/rpc/groups/list",
            json!({"json": {}}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["json"][0]["unread"], true, "{body}");
        assert!(body["json"][0]["snoozedUntil"].is_string(), "{body}");

        let (status, body) = post(
            &app,
            "tok-other",
            &fx.space,
            "/rpc/groups/list",
            json!({"json": {}}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["json"][0]["unread"], false, "{body}");
        assert_eq!(body["json"][0]["snoozedUntil"], Value::Null, "{body}");
    })
    .await;
}

/// Plan test 5 (G8-G10): archiving bots until one is
/// active moves the group from list to listArchived with
/// all members shown, and get gives 404.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_group_moves_to_archived_list() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = base(&pool, "move").await;
        let b1 = add_bot(&pool, &fx, "move", "B1", false).await;
        let b2 = add_bot(&pool, &fx, "move", "B2", false).await;

        let fake = Arc::new(FakeSupervisor::new());
        let supervisor: Arc<dyn ComputerSupervisor> = fake;
        let app = mount(
            &pool,
            supervisor,
            temp_storage("move"),
            vec![("tok-owner", actor(&fx.user, &fx.space))],
        );
        let (status, body) = post(
            &app,
            "tok-owner",
            &fx.space,
            "/rpc/groups/create",
            create_body("Mover", &[b1.clone(), b2.clone()]),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let group_id = body["json"]["id"].as_str().unwrap().to_owned();

        // Archive one of the two bots.
        sqlx::query(r#"UPDATE bots SET "archivedAt" = now() WHERE id = $1"#)
            .bind(&b2)
            .execute(&pool)
            .await
            .unwrap();

        let (status, body) = post(
            &app,
            "tok-owner",
            &fx.space,
            "/rpc/groups/list",
            json!({"json": {}}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["json"].as_array().unwrap().len(), 0, "{body}");

        let (status, body) = post(
            &app,
            "tok-owner",
            &fx.space,
            "/rpc/groups/listArchived",
            json!({"json": {}}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["json"].as_array().unwrap().len(), 1, "{body}");
        assert_eq!(body["json"][0]["id"], group_id);
        assert_eq!(
            member_ids(&body["json"][0]),
            vec![b1.clone(), b2.clone()],
            "{body}"
        );
        // The group itself is not archived, only short of bots.
        assert_eq!(body["json"][0]["archivedAt"], Value::Null, "{body}");

        let (status, body) = post(
            &app,
            "tok-owner",
            &fx.space,
            "/rpc/groups/get",
            group_body(&group_id),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    })
    .await;
}

/// Plan test 6 (G11): duplicate cuts the name at 75 UTF-16
/// units without splitting the emoji, copies only the
/// active bots, and copies no messages, pin or section.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_duplicate_group() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = base(&pool, "dup").await;
        let b1 = add_bot(&pool, &fx, "dup", "B1", false).await;
        let b2 = add_bot(&pool, &fx, "dup", "B2", false).await;
        let b3 = add_bot(&pool, &fx, "dup", "B3", false).await;

        let fake = Arc::new(FakeSupervisor::new());
        let supervisor: Arc<dyn ComputerSupervisor> = fake;
        let app = mount(
            &pool,
            supervisor,
            temp_storage("dup"),
            vec![("tok-owner", actor(&fx.user, &fx.space))],
        );
        // 74 units of 'a' + one 2-unit emoji + tail: the cut
        // at 75 must drop the emoji whole.
        let name = format!("{}😀bbbb", "a".repeat(74));
        let (status, body) = post(
            &app,
            "tok-owner",
            &fx.space,
            "/rpc/groups/create",
            create_body(&name, &[b1.clone(), b2.clone(), b3.clone()]),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let group_id = body["json"]["id"].as_str().unwrap().to_owned();
        let thread_id = body["json"]["threadId"].as_str().unwrap().to_owned();
        add_message(
            &pool,
            &fx,
            &thread_id,
            1,
            json!([{"kind":"text","text":"hello"}]),
        )
        .await;
        // Pin the source and archive one bot; duplicate
        // keeps the two active bots, unpinned, messageless.
        sqlx::query(r#"UPDATE chat_groups SET pinned = true WHERE id = $1"#)
            .bind(&group_id)
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query(r#"UPDATE bots SET "archivedAt" = now() WHERE id = $1"#)
            .bind(&b3)
            .execute(&pool)
            .await
            .unwrap();

        let (status, body) = post(
            &app,
            "tok-owner",
            &fx.space,
            "/rpc/groups/duplicate",
            group_body(&group_id),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let copy = &body["json"];
        assert_eq!(copy["name"], format!("{} copy", "a".repeat(74)), "{copy}");
        assert_eq!(copy["pinned"], false, "{copy}");
        assert_eq!(member_ids(copy), vec![b1.clone(), b2.clone()], "{copy}");
        let copy_id = copy["id"].as_str().unwrap().to_owned();
        assert_ne!(copy_id, group_id);

        let (status, body) = post(
            &app,
            "tok-owner",
            &fx.space,
            "/rpc/groups/get",
            group_body(&copy_id),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(
            body["json"]["messages"].as_array().unwrap().len(),
            0,
            "{body}"
        );
    })
    .await;
}

/// Plan test 7 (G12-G15, G17): update matrix — rename only,
/// pin only (updatedAt moves), section set and removed,
/// foreign section 404, members replaced in a new order,
/// wrong expectedBotIds 404 with its message; unnamed
/// fields stay.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_update_matrix() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = base(&pool, "upd").await;
        let b1 = add_bot(&pool, &fx, "upd", "B1", false).await;
        let b2 = add_bot(&pool, &fx, "upd", "B2", false).await;
        let b3 = add_bot(&pool, &fx, "upd", "B3", false).await;

        let fake = Arc::new(FakeSupervisor::new());
        let supervisor: Arc<dyn ComputerSupervisor> = fake;
        let app = mount(
            &pool,
            supervisor,
            temp_storage("upd"),
            vec![("tok-owner", actor(&fx.user, &fx.space))],
        );
        let (status, body) = post(
            &app,
            "tok-owner",
            &fx.space,
            "/rpc/groups/create",
            create_body("Original", &[b1.clone(), b2.clone()]),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let group_id = body["json"]["id"].as_str().unwrap().to_owned();
        // Age the row so an updatedAt move is observable.
        sqlx::query(
            r#"UPDATE chat_groups SET "updatedAt" = '2020-01-01 00:00:00'::timestamp WHERE id = $1"#,
        )
        .bind(&group_id)
        .execute(&pool)
        .await
        .unwrap();

        let upd = |extra: Value| {
            let mut inner = json!({"groupId": group_id.clone()});
            inner
                .as_object_mut()
                .unwrap()
                .extend(extra.as_object().unwrap().clone());
            json!({"json": inner})
        };

        // Rename only: members and pin stay.
        let (status, body) = post(
            &app,
            "tok-owner",
            &fx.space,
            "/rpc/groups/update",
            upd(json!({"name": "Renamed"})),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["json"]["name"], "Renamed", "{body}");
        assert_eq!(body["json"]["pinned"], false, "{body}");
        assert_eq!(member_ids(&body["json"]), vec![b1.clone(), b2.clone()]);
        assert_ne!(body["json"]["updatedAt"], "2020-01-01T00:00:00.000Z", "{body}");

        // Pin only: the name stays.
        let (status, body) = post(
            &app,
            "tok-owner",
            &fx.space,
            "/rpc/groups/update",
            upd(json!({"pinned": true})),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["json"]["pinned"], true, "{body}");
        assert_eq!(body["json"]["name"], "Renamed", "{body}");

        // Section set, then removed with null.
        let section = format!("section-{}", nonce());
        sqlx::query(
            r#"INSERT INTO bot_sections (id, "spaceId", "userId", name, position, "createdAt", "updatedAt")
               VALUES ($1, $2, $3, 'Sec', 0, now(), now())"#,
        )
        .bind(&section)
        .bind(&fx.space)
        .bind(&fx.user)
        .execute(&pool)
        .await
        .unwrap();
        let (status, body) = post(
            &app,
            "tok-owner",
            &fx.space,
            "/rpc/groups/update",
            upd(json!({"sectionId": section})),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["json"]["sectionId"], section, "{body}");
        let (status, body) = post(
            &app,
            "tok-owner",
            &fx.space,
            "/rpc/groups/update",
            upd(json!({"sectionId": null})),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["json"]["sectionId"], Value::Null, "{body}");

        // A section of another space: 404.
        let foreign_org = format!("org-foreign-sec-{}", nonce());
        sqlx::query(
            r#"INSERT INTO organization (id, slug, name, "createdAt") VALUES ($1, $2, 'F', now())"#,
        )
        .bind(&foreign_org)
        .bind(format!("slug-foreign-sec-{foreign_org}"))
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            r#"INSERT INTO spaces (id, "organizationId", name, "isDefault", "createdAt")
               VALUES ($1, $1, 'Foreign', true, now())"#,
        )
        .bind(&foreign_org)
        .execute(&pool)
        .await
        .unwrap();
        let foreign_section = format!("section-foreign-{}", nonce());
        sqlx::query(
            r#"INSERT INTO bot_sections (id, "spaceId", "userId", name, position, "createdAt", "updatedAt")
               VALUES ($1, $2, $3, 'Foreign', 0, now(), now())"#,
        )
        .bind(&foreign_section)
        .bind(&foreign_org)
        .bind(&fx.user)
        .execute(&pool)
        .await
        .unwrap();
        let (status, body) = post(
            &app,
            "tok-owner",
            &fx.space,
            "/rpc/groups/update",
            upd(json!({"sectionId": foreign_section})),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");

        // Members replaced in a new order.
        let (status, body) = post(
            &app,
            "tok-owner",
            &fx.space,
            "/rpc/groups/update",
            upd(json!({"botIds": [b3.clone(), b1.clone()]})),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(member_ids(&body["json"]), vec![b3.clone(), b1.clone()], "{body}");
        assert_eq!(body["json"]["name"], "Renamed", "{body}");

        // Wrong expectedBotIds: the G14 answer.
        let (status, body) = post(
            &app,
            "tok-owner",
            &fx.space,
            "/rpc/groups/update",
            upd(json!({"expectedBotIds": [b1.clone(), b2.clone()]})),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
        assert_eq!(
            body["message"],
            "Group members changed. Refresh and try again.",
            "{body}"
        );
    })
    .await;
}

/// Plan test 8 (G16, G18): replacing a member cancels its
/// queued and running runs in this conversation (both
/// tables, jobs gone) while the staying member's run goes on.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_update_replacing_member_cancels_runs() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = base(&pool, "replace").await;
        let stay = add_bot(&pool, &fx, "replace", "Stay", false).await;
        let leave = add_bot(&pool, &fx, "replace", "Leave", false).await;
        let fresh = add_bot(&pool, &fx, "replace", "Fresh", false).await;

        let fake = Arc::new(FakeSupervisor::new());
        let supervisor: Arc<dyn ComputerSupervisor> = fake;
        let app = mount(
            &pool,
            supervisor,
            temp_storage("replace"),
            vec![("tok-owner", actor(&fx.user, &fx.space))],
        );
        let (status, body) = post(
            &app,
            "tok-owner",
            &fx.space,
            "/rpc/groups/create",
            create_body("Replace", &[stay.clone(), leave.clone()]),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let group_id = body["json"]["id"].as_str().unwrap().to_owned();
        let thread_id = body["json"]["threadId"].as_str().unwrap().to_owned();

        let leave_queued = add_run(&pool, &fx, &thread_id, &leave, "queued", "user").await;
        let leave_running = add_run(&pool, &fx, &thread_id, &leave, "running", "user").await;
        let stay_running = add_run(&pool, &fx, &thread_id, &stay, "running", "user").await;

        let (status, body) = post(
            &app,
            "tok-owner",
            &fx.space,
            "/rpc/groups/update",
            json!({"json": {"groupId": group_id, "botIds": [stay.clone(), fresh.clone()]}}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(
            member_ids(&body["json"]),
            vec![stay.clone(), fresh.clone()],
            "{body}"
        );

        for run in [&leave_queued, &leave_running] {
            let status: String = sqlx::query_scalar(r#"SELECT status FROM runs WHERE id = $1"#)
                .bind(run)
                .fetch_one(&pool)
                .await
                .unwrap();
            assert_eq!(status, "cancelled", "{run}");
            let mirror: String =
                sqlx::query_scalar(r#"SELECT status FROM rakazo_runs WHERE run_id = $1"#)
                    .bind(run)
                    .fetch_one(&pool)
                    .await
                    .unwrap();
            assert_eq!(mirror, "cancelled", "{run}");
            assert_eq!(
                count_where(
                    &pool,
                    "SELECT count(*) FROM rakazo_jobs WHERE key = $1",
                    &format!("run:{run}"),
                )
                .await,
                0,
                "{run}"
            );
        }
        let stay_status: String = sqlx::query_scalar(r#"SELECT status FROM runs WHERE id = $1"#)
            .bind(&stay_running)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(stay_status, "running");
    })
    .await;
}

/// Plan test 9 (G14): two member-list updates racing with
/// the same expectedBotIds — exactly one lands, the other
/// gets the members-changed answer.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_update_race_expected_bot_ids() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = base(&pool, "race").await;
        let b1 = add_bot(&pool, &fx, "race", "B1", false).await;
        let b2 = add_bot(&pool, &fx, "race", "B2", false).await;
        let b3 = add_bot(&pool, &fx, "race", "B3", false).await;
        let b4 = add_bot(&pool, &fx, "race", "B4", false).await;

        let fake = Arc::new(FakeSupervisor::new());
        let supervisor: Arc<dyn ComputerSupervisor> = fake;
        let app = mount(
            &pool,
            supervisor,
            temp_storage("race"),
            vec![("tok-owner", actor(&fx.user, &fx.space))],
        );
        let (status, body) = post(
            &app,
            "tok-owner",
            &fx.space,
            "/rpc/groups/create",
            create_body("Race", &[b1.clone(), b2.clone()]),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let group_id = body["json"]["id"].as_str().unwrap().to_owned();

        let first = json!({"json": {"groupId": group_id, "expectedBotIds": [b1, b2], "botIds": [b1.clone(), b3.clone()]}});
        let second = json!({"json": {"groupId": group_id, "expectedBotIds": [b1.clone(), b2.clone()], "botIds": [b1, b4]}});
        let (one, two) = tokio::join!(
            post(&app, "tok-owner", &fx.space, "/rpc/groups/update", first),
            post(&app, "tok-owner", &fx.space, "/rpc/groups/update", second),
        );
        let statuses = [one.0, two.0];
        assert!(statuses.contains(&StatusCode::OK), "{statuses:?}");
        assert!(statuses.contains(&StatusCode::NOT_FOUND), "{statuses:?}");
        let loser = if one.0 == StatusCode::NOT_FOUND { one.1 } else { two.1 };
        assert_eq!(
            loser["message"],
            "Group members changed. Refresh and try again.",
            "{loser}"
        );
    })
    .await;
}

/// Plan test 10 (Access): outsider and signed-out callers
/// get 404 and 401. TS-corrected sketch: list and
/// listArchived answer the caller's own space (empty
/// here, 200) — the 404s are the procedures that name a
/// group or bots of this space.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_groups_access_all_six() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = base(&pool, "access").await;
        let b1 = add_bot(&pool, &fx, "access", "B1", false).await;
        let b2 = add_bot(&pool, &fx, "access", "B2", false).await;

        let fake = Arc::new(FakeSupervisor::new());
        let supervisor: Arc<dyn ComputerSupervisor> = fake;
        let app = mount(
            &pool,
            supervisor,
            temp_storage("access"),
            vec![
                ("tok-owner", actor(&fx.user, &fx.space)),
                (
                    "tok-outsider",
                    actor(&fx.other_user, "space-elsewhere"),
                ),
            ],
        );
        let (status, body) = post(
            &app,
            "tok-owner",
            &fx.space,
            "/rpc/groups/create",
            create_body("Access", &[b1.clone(), b2.clone()]),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let group_id = body["json"]["id"].as_str().unwrap().to_owned();

        let calls: Vec<(&str, Value)> = vec![
            ("/rpc/groups/list", json!({"json": {}})),
            ("/rpc/groups/listArchived", json!({"json": {}})),
            ("/rpc/groups/get", group_body(&group_id)),
            (
                "/rpc/groups/create",
                create_body("Nope", &[b1.clone(), b2.clone()]),
            ),
            ("/rpc/groups/duplicate", group_body(&group_id)),
            (
                "/rpc/groups/update",
                json!({"json": {"groupId": group_id, "pinned": true}}),
            ),
        ];
        for (path, payload) in &calls {
            let (status, body) = post(
                &app,
                "tok-outsider",
                "space-elsewhere",
                path,
                payload.clone(),
            )
            .await;
            if *path == "/rpc/groups/list" || *path == "/rpc/groups/listArchived" {
                assert_eq!(status, StatusCode::OK, "{path}: {body}");
                assert_eq!(body["json"].as_array().unwrap().len(), 0, "{path}: {body}");
            } else {
                assert_eq!(status, StatusCode::NOT_FOUND, "{path}: {body}");
            }
            let (status, body) = post(&app, "bogus-token", &fx.space, path, payload.clone()).await;
            assert_eq!(status, StatusCode::UNAUTHORIZED, "{path}: {body}");
        }
    })
    .await;
}
