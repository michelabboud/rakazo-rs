#![allow(dead_code, clippy::too_many_arguments)]

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use serde_json::{Value, json};
use sqlx::{PgPool, Row};
use tower::ServiceExt;

use rakazo_api::auth_guard::{ActorContext, ActorResolver, SignedInGuard};
use rakazo_api::rpc_computer2::{
    ComputerSupervisor, FakeSupervisor, PreviewImage, ScreenSession, SupervisorCall,
    SupervisorError,
};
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
        "{}_{}",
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

fn mount_with(
    pool: &PgPool,
    actors: Vec<(&str, Actor)>,
    supervisor: Arc<dyn ComputerSupervisor>,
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
            rakazo_api::auth_routes::AuthMailQueue::from_process(),
            "test-secret".to_string(),
            false,
        )
        .with_supervisor(supervisor),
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
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

async fn add_user(pool: &PgPool, user: &str, name: &str) {
    sqlx::query(
        r#"INSERT INTO "user" ("id", "name", "email", "emailVerified", timezone, "createdAt", "updatedAt")
           VALUES ($1, $2, $3, true, 'UTC', now(), now())
           ON CONFLICT (id) DO NOTHING"#,
    )
    .bind(user)
    .bind(name)
    .bind(format!("{user}@example.test"))
    .execute(pool)
    .await
    .unwrap();
}

async fn add_org(pool: &PgPool, tag: &str) -> String {
    let run = nonce();
    let org = format!("org_{tag}_{run}");
    sqlx::query(
        r#"INSERT INTO organization (id, slug, name, "createdAt") VALUES ($1, $2, $3, now())"#,
    )
    .bind(&org)
    .bind(format!("slug_{tag}_{run}"))
    .bind("Org")
    .execute(pool)
    .await
    .unwrap();
    org
}

async fn add_member_row(pool: &PgPool, org: &str, user: &str, role: &str) {
    sqlx::query(
        r#"INSERT INTO member (id, "organizationId", "userId", role, "createdAt")
           VALUES ($1, $2, $3, $4, now())
           ON CONFLICT ("organizationId", "userId") DO UPDATE SET role = EXCLUDED.role"#,
    )
    .bind(format!("member_{org}_{user}"))
    .bind(org)
    .bind(user)
    .bind(role)
    .execute(pool)
    .await
    .unwrap();
}

async fn add_space(pool: &PgPool, org: &str, tag: &str, is_default: bool, by: &str) -> String {
    let space = format!("space_{tag}_{}", nonce());
    sqlx::query(
        r#"INSERT INTO spaces (id, "organizationId", name, "isDefault", "createdByUserId", "createdAt")
           VALUES ($1, $2, $3, $4, $5, now())"#,
    )
    .bind(&space)
    .bind(org)
    .bind(format!("Space {tag}"))
    .bind(is_default)
    .bind(by)
    .execute(pool)
    .await
    .unwrap();
    space
}

async fn add_space_member(
    pool: &PgPool,
    space: &str,
    org: &str,
    user: &str,
    role: &str,
    offset_secs: i64,
) {
    sqlx::query(r#"DELETE FROM space_members WHERE id = 'default-space-member:' || $1"#)
        .bind(format!("member_{org}_{user}"))
        .execute(pool)
        .await
        .unwrap();
    sqlx::query(
        r#"INSERT INTO space_members (id, "spaceId", "organizationId", "userId", role, "createdAt")
           VALUES ($1, $2, $3, $4, $5, now() + ($6 || ' seconds')::interval)
           ON CONFLICT ("spaceId", "userId") DO UPDATE SET role = EXCLUDED.role"#,
    )
    .bind(format!("spacemember_{space}_{user}"))
    .bind(space)
    .bind(org)
    .bind(user)
    .bind(role)
    .bind(offset_secs.to_string())
    .execute(pool)
    .await
    .unwrap();
}

async fn add_bot(pool: &PgPool, space: &str, owner: &str, name: &str) -> String {
    let bot = format!("bot_{name}_{}", nonce());
    sqlx::query(
        r#"INSERT INTO bots (id, "spaceId", "userId", name, color, "conversationMode", "createdAt", "updatedAt")
           VALUES ($1, $2, $3, $4, '#101010', 'shared', now(), now())"#,
    )
    .bind(&bot)
    .bind(space)
    .bind(owner)
    .bind(name)
    .execute(pool)
    .await
    .unwrap();
    bot
}

async fn add_thread(
    pool: &PgPool,
    space: &str,
    user: &str,
    bot: Option<&str>,
    group: Option<&str>,
) -> String {
    let thread = format!("thread_{}", nonce());
    sqlx::query(
        r#"INSERT INTO threads (id, "spaceId", "userId", "botId", "groupId", "createdAt")
           VALUES ($1, $2, $3, $4, $5, now())"#,
    )
    .bind(&thread)
    .bind(space)
    .bind(user)
    .bind(bot)
    .bind(group)
    .execute(pool)
    .await
    .unwrap();
    thread
}

async fn add_run(
    pool: &PgPool,
    space: &str,
    user: &str,
    bot: &str,
    thread: &str,
    status: &str,
) -> String {
    let task_id = format!("task_{}", nonce());
    sqlx::query(
        r#"INSERT INTO tasks (id, "spaceId", "botId", "threadId", "userId", prompt, status, "createdAt", "updatedAt")
           VALUES ($1, $2, $3, $4, $5, 'work', 'running', now(), now())"#,
    )
    .bind(&task_id)
    .bind(space)
    .bind(bot)
    .bind(thread)
    .bind(user)
    .execute(pool)
    .await
    .unwrap();
    let run_id = format!("run_{}", nonce());
    sqlx::query(
        r#"INSERT INTO runs (id, "spaceId", "botId", "threadId", "taskId", "userId", status, trigger, "createdAt", "updatedAt")
           VALUES ($1, $2, $3, $4, $5, $6, $7, 'user_message', now(), now())"#,
    )
    .bind(&run_id)
    .bind(space)
    .bind(bot)
    .bind(thread)
    .bind(&task_id)
    .bind(user)
    .bind(status)
    .execute(pool)
    .await
    .unwrap();
    run_id
}

async fn count_where(pool: &PgPool, sql: &str, bind: &str) -> i64 {
    sqlx::query_scalar::<_, i64>(sqlx::AssertSqlSafe(sql.to_owned()))
        .bind(bind)
        .fetch_one(pool)
        .await
        .unwrap()
}

struct Fixture {
    org: String,
    owner: String,
    member: String,
    guest: String,
    space_default: String,
    space_target: String,
    bot_a: String,
    bot_b: String,
    group: String,
    run_a: String,
    computer_team: String,
    computer_dedicated: String,
    page: String,
    secret: String,
}

/// The rich fixture of plan test 1 (calendar only when
/// asked): two members plus a guest-only user, bots of
/// both members, a group, runs, files, a page with a
/// link, team and dedicated computers, sealed keys.
async fn rich_fixture(pool: &PgPool, tag: &str, with_calendar: bool) -> Fixture {
    let run = nonce();
    let owner = format!("owner_{tag}_{run}");
    let member = format!("member_{tag}_{run}");
    let guest = format!("guest_{tag}_{run}");
    for (user, name) in [(&owner, "Owner"), (&member, "Member"), (&guest, "Guest")] {
        add_user(pool, user, name).await;
    }
    let org = add_org(pool, tag).await;
    add_member_row(pool, &org, &owner, "owner").await;
    add_member_row(pool, &org, &member, "member").await;
    add_member_row(pool, &org, &guest, "guest").await;

    let space_default = add_space(pool, &org, &format!("{tag}default"), true, &owner).await;
    let space_target = add_space(pool, &org, &format!("{tag}target"), false, &owner).await;
    add_space_member(pool, &space_default, &org, &owner, "owner", -100).await;
    add_space_member(pool, &space_target, &org, &owner, "owner", -10).await;
    add_space_member(pool, &space_target, &org, &member, "member", 0).await;
    add_space_member(pool, &space_target, &org, &guest, "member", 5).await;

    let bot_a = add_bot(pool, &space_target, &owner, "alpha").await;
    let bot_b = add_bot(pool, &space_target, &member, "beta").await;
    let bot_keep = add_bot(pool, &space_default, &owner, "keeper").await;
    let _ = bot_keep;

    let group = format!("group_{tag}_{run}");
    sqlx::query(
        r#"INSERT INTO chat_groups (id, "spaceId", "userId", name, "createdAt", "updatedAt")
           VALUES ($1, $2, $3, 'Group', now(), now())"#,
    )
    .bind(&group)
    .bind(&space_target)
    .bind(&owner)
    .execute(pool)
    .await
    .unwrap();
    for bot in [&bot_a, &bot_b] {
        sqlx::query(
            r#"INSERT INTO chat_group_members (id, "groupId", "botId", "createdAt")
               VALUES ($1, $2, $3, now())"#,
        )
        .bind(format!("gm_{bot}"))
        .bind(&group)
        .bind(bot)
        .execute(pool)
        .await
        .unwrap();
    }
    let group_thread = add_thread(pool, &space_target, &owner, None, Some(&group)).await;
    let _group_run = add_run(pool, &space_target, &owner, &bot_a, &group_thread, "running").await;

    let thread_a = add_thread(pool, &space_target, &owner, Some(&bot_a), None).await;
    let run_a = add_run(pool, &space_target, &owner, &bot_a, &thread_a, "running").await;
    sqlx::query(
        r#"INSERT INTO rakazo_runs (run_id, bot_id, thread_id, prompt, status, space_id, user_id)
           VALUES ($1, $2, $3, 'work', 'running', $4, $5)"#,
    )
    .bind(&run_a)
    .bind(&bot_a)
    .bind(&thread_a)
    .bind(&space_target)
    .bind(&owner)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        r#"INSERT INTO rakazo_jobs (task, payload, key) VALUES ('run.start', '{}'::jsonb, $1)"#,
    )
    .bind(format!("run:{run_a}"))
    .execute(pool)
    .await
    .unwrap();

    sqlx::query(
        r#"INSERT INTO artifacts (id, "spaceId", "botId", "userId", name, "mimeType", size, hash, "storageKey")
           VALUES ($1, $2, $3, $4, 'file.txt', 'text/plain', 3, 'h', $5)"#,
    )
    .bind(format!("artifact_{run}"))
    .bind(&space_target)
    .bind(&bot_a)
    .bind(&owner)
    .bind(format!("{space_target}/file.txt"))
    .execute(pool)
    .await
    .unwrap();

    let secret = format!("secret_{run}");
    sqlx::query(
        r#"INSERT INTO secrets (id, "userId", "spaceId", kind, ciphertext)
           VALUES ($1, $2, $3, 'page-share', 'sealed-token')"#,
    )
    .bind(&secret)
    .bind(&owner)
    .bind(&space_target)
    .execute(pool)
    .await
    .unwrap();
    let page = format!("page_{run}");
    sqlx::query(
        r#"INSERT INTO pages (id, "spaceId", "userId", "botId", title, visibility, "shareTokenHash", "shareSecretId")
           VALUES ($1, $2, $3, $4, 'Doc', 'shared', 'hash', $5)"#,
    )
    .bind(&page)
    .bind(&space_target)
    .bind(&owner)
    .bind(&bot_a)
    .bind(&secret)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        r#"INSERT INTO page_images (id, "pageId", "spaceId", hash, "mimeType", width, height, size, "storageKey")
           VALUES ($1, $2, $3, 'ih', 'image/png', 1, 1, 1, $4)"#,
    )
    .bind(format!("pageimg_{run}"))
    .bind(&page)
    .bind(&space_target)
    .bind(format!("{space_target}/img.png"))
    .execute(pool)
    .await
    .unwrap();

    let computer_team = format!("computerteam_{run}");
    sqlx::query(
        r#"INSERT INTO computers (id, "spaceId", "userId", kind, "providerRef", scope, "scopeKey", "homeKey", "createdAt", "updatedAt")
           VALUES ($1, $2, $3, 'standard', 'machine-team', 'team', $4, 'home-team', now(), now())"#,
    )
    .bind(&computer_team)
    .bind(&space_target)
    .bind(&owner)
    .bind(format!("team:{space_target}:{owner}"))
    .execute(pool)
    .await
    .unwrap();
    let computer_dedicated = format!("computerded_{run}");
    sqlx::query(
        r#"INSERT INTO computers (id, "spaceId", "userId", kind, "providerRef", scope, "scopeKey", "homeKey", "createdAt", "updatedAt")
           VALUES ($1, $2, $3, 'standard', 'machine-ded', 'dedicated', $4, 'home-ded', now(), now())"#,
    )
    .bind(&computer_dedicated)
    .bind(&space_target)
    .bind(&owner)
    .bind(format!("bot:{bot_a}"))
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(r#"UPDATE bots SET "computerId" = $2 WHERE id = $1"#)
        .bind(&bot_a)
        .bind(&computer_dedicated)
        .execute(pool)
        .await
        .unwrap();

    for key_space in [&space_target, &format!("vault:{space_target}")] {
        sqlx::query(
            r#"INSERT INTO space_keys (id, "spaceId", version, "masterKeyId", "wrappedKey")
               VALUES ($1, $2, 1, 'mk', 'wrapped')"#,
        )
        .bind(format!("key_{}_{}", key_space.replace(':', "_"), run))
        .bind(key_space)
        .execute(pool)
        .await
        .unwrap();
    }

    if with_calendar {
        sqlx::query(
            r#"INSERT INTO meeting_calendar_connections (id, "spaceId", "userId", provider)
               VALUES ($1, $2, $3, 'google')"#,
        )
        .bind(format!("mcc_{run}"))
        .bind(&space_target)
        .bind(&owner)
        .execute(pool)
        .await
        .unwrap();
    }

    Fixture {
        org,
        owner,
        member,
        guest,
        space_default,
        space_target,
        bot_a,
        bot_b,
        group,
        run_a,
        computer_team,
        computer_dedicated,
        page,
        secret,
    }
}

async fn deleting_at(pool: &PgPool, space: &str) -> Option<String> {
    sqlx::query_scalar(r#"SELECT "deletingAt"::text FROM spaces WHERE id = $1"#)
        .bind(space)
        .fetch_optional(pool)
        .await
        .unwrap()
        .flatten()
}

fn remove_body(space: &str) -> Value {
    json!({ "spaceId": space })
}

/// Plan tests 1, 2, 9 (other space), 12: the full
/// deletion — cascade empties the space, the guest who
/// only belonged here leaves the organization, the
/// second space is untouched, the audit row stands.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_space_delete_full() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = rich_fixture(&pool, "full", false).await;
        let fake = Arc::new(FakeSupervisor::new());
        let app = mount_with(
            &pool,
            vec![
                ("tok-owner", actor(&fx.owner, &fx.space_default)),
                ("tok-member", actor(&fx.member, &fx.space_target)),
            ],
            fake.clone(),
        );
        let (status, body) = post(
            &app,
            "tok-owner",
            &fx.space_default,
            "/rpc/spaces/remove",
            remove_body(&fx.space_target),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "body: {body}");
        assert_eq!(body["json"]["ok"], json!(true), "body: {body}");
        assert_eq!(
            body["json"]["activeSpaceId"],
            json!(fx.space_default),
            "body: {body}"
        );

        let t = &fx.space_target;
        assert_eq!(count_where(&pool, r#"SELECT count(*) FROM spaces WHERE id = $1"#, t).await, 0);
        assert_eq!(count_where(&pool, r#"SELECT count(*) FROM bots WHERE "spaceId" = $1"#, t).await, 0);
        assert_eq!(count_where(&pool, r#"SELECT count(*) FROM threads WHERE "spaceId" = $1"#, t).await, 0);
        assert_eq!(count_where(&pool, r#"SELECT count(*) FROM runs WHERE "spaceId" = $1"#, t).await, 0);
        assert_eq!(count_where(&pool, r#"SELECT count(*) FROM rakazo_runs WHERE space_id = $1"#, t).await, 0);
        assert_eq!(
            count_where(&pool, r#"SELECT count(*) FROM rakazo_jobs WHERE key = $1"#, &format!("run:{}", fx.run_a)).await,
            0
        );
        assert_eq!(count_where(&pool, r#"SELECT count(*) FROM artifacts WHERE "spaceId" = $1"#, t).await, 0);
        assert_eq!(count_where(&pool, r#"SELECT count(*) FROM pages WHERE "spaceId" = $1"#, t).await, 0);
        assert_eq!(count_where(&pool, r#"SELECT count(*) FROM secrets WHERE id = $1"#, &fx.secret).await, 0);
        assert_eq!(count_where(&pool, r#"SELECT count(*) FROM computers WHERE "spaceId" = $1"#, t).await, 0);
        assert_eq!(count_where(&pool, r#"SELECT count(*) FROM chat_groups WHERE "spaceId" = $1"#, t).await, 0);
        assert_eq!(count_where(&pool, r#"SELECT count(*) FROM space_keys WHERE "spaceId" = $1"#, t).await, 0);
        assert_eq!(
            count_where(&pool, r#"SELECT count(*) FROM space_keys WHERE "spaceId" = $1"#, &format!("vault:{t}")).await,
            0
        );
        assert_eq!(count_where(&pool, r#"SELECT count(*) FROM space_members WHERE "spaceId" = $1"#, t).await, 0);
        // Tombstones were recorded per bot, then went
        // with the space (bot_deletions.spaceId cascades).
        assert_eq!(count_where(&pool, r#"SELECT count(*) FROM bot_deletions WHERE id = $1"#, &fx.bot_a).await, 0);
        assert_eq!(count_where(&pool, r#"SELECT count(*) FROM bot_deletions WHERE id = $1"#, &fx.bot_b).await, 0);
        // The second space and its bot are untouched.
        assert_eq!(
            count_where(&pool, r#"SELECT count(*) FROM spaces WHERE id = $1"#, &fx.space_default).await,
            1
        );
        assert_eq!(
            count_where(&pool, r#"SELECT count(*) FROM bots WHERE "spaceId" = $1"#, &fx.space_default).await,
            1
        );
        // Test 2: the guest who only belonged here is
        // gone from the organization; the full member
        // stays.
        let guest_rows: i64 = sqlx::query_scalar(
            r#"SELECT count(*) FROM member WHERE "organizationId" = $1 AND "userId" = $2"#,
        )
        .bind(&fx.org)
        .bind(&fx.guest)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(guest_rows, 0);
        let member_rows: i64 = sqlx::query_scalar(
            r#"SELECT count(*) FROM member WHERE "organizationId" = $1 AND "userId" = $2"#,
        )
        .bind(&fx.org)
        .bind(&fx.member)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(member_rows, 1);
        // Test 12: audit row with organization and name.
        let audit: i64 = sqlx::query_scalar(
            r#"SELECT count(*) FROM audit_events
                WHERE action = 'space.deleted' AND "organizationId" = $1"#,
        )
        .bind(&fx.org)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(audit, 1);
        // Strict teardown destroyed both provisioned
        // machines through the supervisor.
        let calls = fake.calls();
        assert!(
            calls.iter().any(|c| c.contains(&fx.computer_dedicated)),
            "dedicated destroy missing: {calls:?}"
        );
        assert!(
            calls.iter().any(|c| c.contains(&fx.computer_team)),
            "team destroy missing: {calls:?}"
        );
    })
    .await;
}

/// Plan step 3: after a deletion, no table with a
/// `spaceId` (or `space_id`) column keeps a row for the
/// space unless the schema's foreign keys do not reach
/// `spaces` by cascade and the table is in `KEPT` (rows
/// that outlive a space by design, as in TS), plus the
/// worker tables the row cascade empties by hand.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_space_delete_cascade_inventory() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        const KEPT: &[(&str, &str)] = &[
            ("audit_events", "the audit trail outlives the space"),
            ("security_events", "security records outlive the space"),
            ("billing_audit_events", "the billing audit outlives the space"),
        ];
        let fx = rich_fixture(&pool, "inv", false).await;
        let app = mount_with(
            &pool,
            vec![("tok-owner", actor(&fx.owner, &fx.space_default))],
            Arc::new(FakeSupervisor::new()),
        );
        let (status, body) = post(
            &app,
            "tok-owner",
            &fx.space_default,
            "/rpc/spaces/remove",
            remove_body(&fx.space_target),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "body: {body}");

        // Every table carrying a spaceId/space_id column.
        let cols = sqlx::query(
            r#"SELECT table_name, column_name FROM information_schema.columns
                WHERE table_schema = 'public'
                  AND column_name IN ('spaceId', 'space_id')"#,
        )
        .fetch_all(&pool)
        .await
        .unwrap();
        let mut tables: Vec<(String, String)> = Vec::new();
        for row in &cols {
            tables.push((row.try_get("table_name").unwrap(), row.try_get("column_name").unwrap()));
        }
        // Tables cascade-reachable from spaces (transitively).
        let edges = sqlx::query(
            r#"SELECT child.relname AS child, parent.relname AS parent
               FROM pg_constraint con
               JOIN pg_class child ON child.oid = con.conrelid
               JOIN pg_class parent ON parent.oid = con.confrelid
               WHERE con.contype = 'f' AND con.confdeltype = 'c'"#,
        )
        .fetch_all(&pool)
        .await
        .unwrap();
        let mut children_of: HashMap<String, Vec<String>> = HashMap::new();
        for row in &edges {
            let child: String = row.try_get("child").unwrap();
            let parent: String = row.try_get("parent").unwrap();
            children_of.entry(parent).or_default().push(child);
        }
        let mut reachable: HashSet<String> = HashSet::new();
        let mut frontier = vec!["spaces".to_owned()];
        while let Some(table) = frontier.pop() {
            for child in children_of.get(&table).cloned().unwrap_or_default() {
                if reachable.insert(child.clone()) {
                    frontier.push(child);
                }
            }
        }
        let kept_names: HashSet<&str> = KEPT.iter().map(|(name, _)| *name).collect();
        // The worker tables the row cascade empties by
        // hand (no FK to spaces) must be empty too.
        let handled: HashSet<&str> = ["rakazo_runs", "rakazo_jobs", "space_keys"]
            .into_iter()
            .collect();
        let mut offenders: Vec<String> = Vec::new();
        for (table, column) in &tables {
            if kept_names.contains(table.as_str()) {
                continue;
            }
            let sql = format!(
                "SELECT count(*) FROM \"{table}\" WHERE \"{column}\" = $1"
            );
            let remaining: i64 = sqlx::query_scalar(sqlx::AssertSqlSafe(sql))
                .bind(&fx.space_target)
                .fetch_one(&pool)
                .await
                .unwrap_or(-1);
            if remaining != 0 {
                let why = if reachable.contains(table) {
                    "cascade-reachable but rows remain"
                } else if handled.contains(table.as_str()) {
                    "worker table but rows remain"
                } else {
                    "not cascade-reachable, not handled, not KEPT"
                };
                offenders.push(format!("{table}.{column}: {remaining} rows ({why})"));
            }
        }
        assert!(
            offenders.is_empty(),
            "space rows left behind:\n{}",
            offenders.join("\n")
        );
    })
    .await;
}

/// A supervisor whose destroy fails for one computer
/// (test 6) or sleeps past the bound (test 8).
struct StubSupervisor {
    inner: FakeSupervisor,
    fail_computer: Option<String>,
    sleep: Option<std::time::Duration>,
}

#[async_trait::async_trait]
impl ComputerSupervisor for StubSupervisor {
    async fn boot(&self, call: &SupervisorCall) -> Result<Option<String>, SupervisorError> {
        self.inner.boot(call).await
    }
    async fn stop(&self, call: &SupervisorCall) -> Result<(), SupervisorError> {
        self.inner.stop(call).await
    }
    async fn connect_screen(
        &self,
        call: &SupervisorCall,
        interactive: bool,
    ) -> Result<ScreenSession, SupervisorError> {
        self.inner.connect_screen(call, interactive).await
    }
    async fn connect_terminal(
        &self,
        call: &SupervisorCall,
    ) -> Result<Option<String>, SupervisorError> {
        self.inner.connect_terminal(call).await
    }
    async fn observe(
        &self,
        call: &SupervisorCall,
    ) -> Result<Option<PreviewImage>, SupervisorError> {
        self.inner.observe(call).await
    }
    async fn apply_input(
        &self,
        call: &SupervisorCall,
        mapped: &Value,
    ) -> Result<(), SupervisorError> {
        self.inner.apply_input(call, mapped).await
    }
    async fn cancel_run_work(
        &self,
        call: &SupervisorCall,
        computer_id: &str,
        run_id: &str,
    ) -> Result<(), SupervisorError> {
        self.inner.cancel_run_work(call, computer_id, run_id).await
    }
    async fn release_screen(
        &self,
        call: &SupervisorCall,
        cancel: bool,
    ) -> Result<(), SupervisorError> {
        self.inner.release_screen(call, cancel).await
    }
    async fn verify_provider(
        &self,
        provider: &str,
        values: &std::collections::BTreeMap<String, String>,
    ) -> Result<(), SupervisorError> {
        self.inner.verify_provider(provider, values).await
    }
    fn sign_in_url(&self, provider: &str, user_id: &str) -> Result<String, SupervisorError> {
        self.inner.sign_in_url(provider, user_id)
    }
    fn exchange_sign_in(
        &self,
        provider: &str,
        code: &str,
    ) -> Result<(), SupervisorError> {
        self.inner.exchange_sign_in(provider, code)
    }
    async fn destroy(&self, call: &SupervisorCall) -> Result<(), SupervisorError> {
        if let Some(sleep) = self.sleep {
            tokio::time::sleep(sleep).await;
        }
        if self.fail_computer.as_deref() == Some(call.computer_id.as_str()) {
            return Err(SupervisorError::Unavailable(
                "machine destroy failed".to_owned(),
            ));
        }
        self.inner.destroy(call).await
    }
}

/// Plan test 3: the D1 refusals, exact answers, nothing
/// claimed.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_space_delete_refusals() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = rich_fixture(&pool, "ref", false).await;
        let app = mount_with(
            &pool,
            vec![
                ("tok-owner", actor(&fx.owner, &fx.space_default)),
                ("tok-owner-target", actor(&fx.owner, &fx.space_target)),
                ("tok-member", actor(&fx.member, &fx.space_target)),
            ],
            Arc::new(FakeSupervisor::new()),
        );
        // Default space.
        let (status, body) = post(
            &app,
            "tok-owner",
            &fx.space_default,
            "/rpc/spaces/remove",
            remove_body(&fx.space_default),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "body: {body}");
        assert_eq!(body["message"], "The default space cannot be deleted");
        assert_eq!(deleting_at(&pool, &fx.space_default).await, None);
        // Member, not owner.
        let (status, body) = post(
            &app,
            "tok-member",
            &fx.space_target,
            "/rpc/spaces/remove",
            remove_body(&fx.space_target),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "body: {body}");
        assert_eq!(body["message"], "Only the space owner can delete it");
        assert_eq!(deleting_at(&pool, &fx.space_target).await, None);
        // Outsider: member of the default space only.
        let outsider = format!("outsider_{}", nonce());
        add_user(&pool, &outsider, "Outsider").await;
        add_member_row(&pool, &fx.org, &outsider, "member").await;
        add_space_member(&pool, &fx.space_default, &fx.org, &outsider, "member", 50).await;
        let app2 = mount_with(
            &pool,
            vec![("tok-out", actor(&outsider, &fx.space_default))],
            Arc::new(FakeSupervisor::new()),
        );
        let (status, body) = post(
            &app2,
            "tok-out",
            &fx.space_default,
            "/rpc/spaces/remove",
            remove_body(&fx.space_target),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "body: {body}");
        assert_eq!(body["message"], "Space not found");
        assert_eq!(deleting_at(&pool, &fx.space_target).await, None);
        // Space of another organization the caller also
        // belongs to: org mismatch is the same 404.
        let org2 = add_org(&pool, "other").await;
        add_member_row(&pool, &org2, &fx.owner, "owner").await;
        let other_space = add_space(&pool, &org2, "otherspace", false, &fx.owner).await;
        add_space_member(&pool, &other_space, &org2, &fx.owner, "owner", 0).await;
        let (status, body) = post(
            &app,
            "tok-owner",
            &fx.space_default,
            "/rpc/spaces/remove",
            remove_body(&other_space),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "body: {body}");
        assert_eq!(body["message"], "Space not found");
        assert_eq!(deleting_at(&pool, &other_space).await, None);
        // Paused space: the scope answers 403 first.
        sqlx::query(r#"UPDATE spaces SET "pausedAt" = now() WHERE id = $1"#)
            .bind(&fx.space_target)
            .execute(&pool)
            .await
            .unwrap();
        let (status, body) = post(
            &app,
            "tok-owner",
            &fx.space_default,
            "/rpc/spaces/remove",
            remove_body(&fx.space_target),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "body: {body}");
        assert_eq!(body["code"], "SPACE_PAUSED");
        assert_eq!(deleting_at(&pool, &fx.space_target).await, None);
        sqlx::query(r#"UPDATE spaces SET "pausedAt" = NULL WHERE id = $1"#)
            .bind(&fx.space_target)
            .execute(&pool)
            .await
            .unwrap();
        // Last space: a fresh org with one space.
        let org3 = add_org(&pool, "solo").await;
        let solo_user = format!("solo_{}", nonce());
        add_user(&pool, &solo_user, "Solo").await;
        add_member_row(&pool, &org3, &solo_user, "owner").await;
        let only = add_space(&pool, &org3, "only", false, &solo_user).await;
        add_space_member(&pool, &only, &org3, &solo_user, "owner", 0).await;
        let app3 = mount_with(
            &pool,
            vec![("tok-solo", actor(&solo_user, &only))],
            Arc::new(FakeSupervisor::new()),
        );
        let (status, body) = post(
            &app3,
            "tok-solo",
            &only,
            "/rpc/spaces/remove",
            remove_body(&only),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "body: {body}");
        assert_eq!(body["message"], "The last remaining space cannot be deleted");
        assert_eq!(deleting_at(&pool, &only).await, None);
    })
    .await;
}

/// Plan test 4: two calls at once — one works, one
/// gets 409, and no second teardown starts.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_space_delete_concurrent() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = rich_fixture(&pool, "conc", false).await;
        // Nothing provisioned: destroys are the bots',
        // so a second teardown would show in the log.
        sqlx::query(
            r#"UPDATE computers SET "providerRef" = NULL WHERE "spaceId" = $1"#,
        )
        .bind(&fx.space_target)
        .execute(&pool)
        .await
        .unwrap();
        let fake = Arc::new(FakeSupervisor::new());
        let app = mount_with(
            &pool,
            vec![("tok-owner", actor(&fx.owner, &fx.space_default))],
            fake.clone(),
        );
        let call = |app: axum::Router, pool_space: String, target: String| async move {
            post(
                &app,
                "tok-owner",
                &pool_space,
                "/rpc/spaces/remove",
                remove_body(&target),
            )
            .await
        };
        let (one, two) = tokio::join!(
            call(app.clone(), fx.space_default.clone(), fx.space_target.clone()),
            call(app.clone(), fx.space_default.clone(), fx.space_target.clone()),
        );
        let statuses = [one.0, two.0];
        assert!(statuses.contains(&StatusCode::OK), "statuses: {statuses:?} {one:?} {two:?}");
        assert!(
            statuses.contains(&StatusCode::CONFLICT),
            "statuses: {statuses:?} {one:?} {two:?}"
        );
        let destroys = fake
            .calls()
            .into_iter()
            .filter(|c| c.starts_with("destroy:"))
            .count();
        assert_eq!(destroys, 0, "no machine was provisioned");
        assert_eq!(
            count_where(
                &pool,
                r#"SELECT count(*) FROM bots WHERE id = $1"#,
                &fx.bot_a,
            )
            .await,
            0
        );
    })
    .await;
}

/// Plan test 5: a calendar connection standing blocks
/// with 503 before any teardown; the claim goes back.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_space_delete_calendar_blocks() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = rich_fixture(&pool, "cal", true).await;
        let fake = Arc::new(FakeSupervisor::new());
        let app = mount_with(
            &pool,
            vec![("tok-owner", actor(&fx.owner, &fx.space_default))],
            fake.clone(),
        );
        let (status, body) = post(
            &app,
            "tok-owner",
            &fx.space_default,
            "/rpc/spaces/remove",
            remove_body(&fx.space_target),
        )
        .await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "body: {body}");
        assert_eq!(body["code"], "SERVICE_UNAVAILABLE");
        assert_eq!(
            body["message"],
            "Disconnect meeting calendars before deleting."
        );
        assert_eq!(deleting_at(&pool, &fx.space_target).await, None);
        assert_eq!(
            count_where(&pool, r#"SELECT count(*) FROM bots WHERE id = $1"#, &fx.bot_a).await,
            1
        );
        assert!(
            fake.calls().iter().all(|c| !c.starts_with("destroy:")),
            "teardown started: {:?}",
            fake.calls()
        );
    })
    .await;
}

/// Plan test 6: a machine fails on the second bot —
/// the first bot is gone, the space stays claimed, and
/// a retry after the claim lapses finishes.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_space_delete_resume_after_failure() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = rich_fixture(&pool, "resume", false).await;
        // bot_b gets its own provisioned dedicated
        // machine so the failure lands on its teardown.
        let bot_b_computer = format!("computerded_b_{}", nonce());
        sqlx::query(
            r#"INSERT INTO computers (id, "spaceId", "userId", kind, "providerRef", scope, "scopeKey", "homeKey", "createdAt", "updatedAt")
               VALUES ($1, $2, $3, 'standard', 'machine-ded-b', 'dedicated', $4, 'home-ded-b', now(), now())"#,
        )
        .bind(&bot_b_computer)
        .bind(&fx.space_target)
        .bind(&fx.member)
        .bind(format!("bot:{}", fx.bot_b))
        .execute(&pool)
        .await
        .unwrap();
        let failing = Arc::new(StubSupervisor {
            inner: FakeSupervisor::new(),
            fail_computer: Some(bot_b_computer.clone()),
            sleep: None,
        });
        let app = mount_with(
            &pool,
            vec![("tok-owner", actor(&fx.owner, &fx.space_default))],
            failing,
        );
        let (status, body) = post(
            &app,
            "tok-owner",
            &fx.space_default,
            "/rpc/spaces/remove",
            remove_body(&fx.space_target),
        )
        .await;
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "body: {body}");
        // The first bot (oldest) is gone; the second stands.
        assert_eq!(
            count_where(&pool, r#"SELECT count(*) FROM bots WHERE id = $1"#, &fx.bot_a).await,
            0
        );
        assert_eq!(
            count_where(&pool, r#"SELECT count(*) FROM bots WHERE id = $1"#, &fx.bot_b).await,
            1
        );
        // The space stays claimed; the claim is not given back.
        assert!(deleting_at(&pool, &fx.space_target).await.is_some());
        // A fresh attempt is refused while the claim stands.
        let app_ok = mount_with(
            &pool,
            vec![("tok-owner", actor(&fx.owner, &fx.space_default))],
            Arc::new(FakeSupervisor::new()),
        );
        let (status, body) = post(
            &app_ok,
            "tok-owner",
            &fx.space_default,
            "/rpc/spaces/remove",
            remove_body(&fx.space_target),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "body: {body}");
        // After the claim's five minutes, a second call finishes.
        sqlx::query(
            r#"UPDATE spaces SET "deletingAt" = now() - interval '6 minutes' WHERE id = $1"#,
        )
        .bind(&fx.space_target)
        .execute(&pool)
        .await
        .unwrap();
        let (status, body) = post(
            &app_ok,
            "tok-owner",
            &fx.space_default,
            "/rpc/spaces/remove",
            remove_body(&fx.space_target),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "body: {body}");
        assert_eq!(
            count_where(&pool, r#"SELECT count(*) FROM spaces WHERE id = $1"#, &fx.space_target).await,
            0
        );
        assert_eq!(
            count_where(&pool, r#"SELECT count(*) FROM bots WHERE id = $1"#, &fx.bot_b).await,
            0
        );
    })
    .await;
}

/// Plan test 7 (state form): while a fresh claim
/// stands, a new attempt is refused and tears nothing
/// down; once the claim is stale the same call takes
/// the space over and finishes.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_space_delete_claimed_refuses_second() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = rich_fixture(&pool, "claimed", false).await;
        sqlx::query(
            r#"UPDATE spaces SET "deletingAt" = now(), "deletionClaimId" = 'claim-held'
               WHERE id = $1"#,
        )
        .bind(&fx.space_target)
        .execute(&pool)
        .await
        .unwrap();
        let fake = Arc::new(FakeSupervisor::new());
        let app = mount_with(
            &pool,
            vec![("tok-owner", actor(&fx.owner, &fx.space_default))],
            fake.clone(),
        );
        let (status, body) = post(
            &app,
            "tok-owner",
            &fx.space_default,
            "/rpc/spaces/remove",
            remove_body(&fx.space_target),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "body: {body}");
        assert_eq!(
            count_where(&pool, r#"SELECT count(*) FROM bots WHERE id = $1"#, &fx.bot_a).await,
            1
        );
        assert!(
            fake.calls().iter().all(|c| !c.starts_with("destroy:")),
            "teardown started under a held claim: {:?}",
            fake.calls()
        );
        sqlx::query(
            r#"UPDATE spaces SET "deletingAt" = now() - interval '6 minutes' WHERE id = $1"#,
        )
        .bind(&fx.space_target)
        .execute(&pool)
        .await
        .unwrap();
        let (status, body) = post(
            &app,
            "tok-owner",
            &fx.space_default,
            "/rpc/spaces/remove",
            remove_body(&fx.space_target),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "body: {body}");
        assert_eq!(
            count_where(&pool, r#"SELECT count(*) FROM bots WHERE id = $1"#, &fx.bot_a).await,
            0
        );
    })
    .await;
}

/// Plan test 8: a teardown over the bound ends the
/// attempt; no later step runs, the bot stands, and
/// the claim is left to lapse.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_space_delete_teardown_timeout() {
    let _url = test_url();
    unsafe { std::env::set_var("SPACE_TEARDOWN_TIMEOUT_MS", "1000") };
    let outcome = pg_test_schema::with_schema(async |pool| {
        let fx = rich_fixture(&pool, "slow", false).await;
        let slow = Arc::new(StubSupervisor {
            inner: FakeSupervisor::new(),
            fail_computer: None,
            sleep: Some(std::time::Duration::from_secs(10)),
        });
        let app = mount_with(
            &pool,
            vec![("tok-owner", actor(&fx.owner, &fx.space_default))],
            slow,
        );
        let started = std::time::Instant::now();
        let (status, body) = post(
            &app,
            "tok-owner",
            &fx.space_default,
            "/rpc/spaces/remove",
            remove_body(&fx.space_target),
        )
        .await;
        let elapsed = started.elapsed();
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "body: {body}");
        assert!(
            elapsed < std::time::Duration::from_secs(5),
            "attempt outlived its bound: {elapsed:?}"
        );
        // No later step ran: the bot and its rows stand.
        assert_eq!(
            count_where(&pool, r#"SELECT count(*) FROM bots WHERE id = $1"#, &fx.bot_a).await,
            1
        );
        assert_eq!(
            count_where(&pool, r#"SELECT count(*) FROM spaces WHERE id = $1"#, &fx.space_target).await,
            1
        );
        // The claim was not given back after teardown began.
        assert!(deleting_at(&pool, &fx.space_target).await.is_some());
    })
    .await;
    unsafe { std::env::remove_var("SPACE_TEARDOWN_TIMEOUT_MS") };
    outcome
}

/// Plan test 9: deleting the actor's own space lands
/// them on the default space.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_space_delete_active_fallback() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = rich_fixture(&pool, "fallback", false).await;
        let app = mount_with(
            &pool,
            vec![("tok-owner", actor(&fx.owner, &fx.space_target))],
            Arc::new(FakeSupervisor::new()),
        );
        let (status, body) = post(
            &app,
            "tok-owner",
            &fx.space_target,
            "/rpc/spaces/remove",
            remove_body(&fx.space_target),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "body: {body}");
        assert_eq!(
            body["json"]["activeSpaceId"],
            json!(fx.space_default),
            "body: {body}"
        );
    })
    .await;
}

/// Plan test 10: a member's plugin homed in the deleted
/// space but available in their other space moves
/// there; an everywhere server of the owner moves to
/// the owner's oldest other space.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_space_delete_plugin_rehome() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = rich_fixture(&pool, "rehome", false).await;
        add_space_member(&pool, &fx.space_default, &fx.org, &fx.member, "member", 60).await;
        let member_server = format!("server_member_{}", nonce());
        sqlx::query(
            r#"INSERT INTO mcp_servers (id, "spaceId", "userId", slug, name, transport, endpoint, "createdAt", "updatedAt")
               VALUES ($1, $2, $3, 'member-plugin', 'Member Plugin', 'http', 'https://example.test/mcp', now(), now())"#,
        )
        .bind(&member_server)
        .bind(&fx.space_target)
        .bind(&fx.member)
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            r#"INSERT INTO mcp_server_spaces ("serverId", "spaceId", "userId")
               VALUES ($1, $2, $3)"#,
        )
        .bind(&member_server)
        .bind(&fx.space_default)
        .bind(&fx.member)
        .execute(&pool)
        .await
        .unwrap();
        let owner_server = format!("server_owner_{}", nonce());
        sqlx::query(
            r#"INSERT INTO mcp_servers (id, "spaceId", "userId", slug, name, transport, endpoint, "allSpaces", "createdAt", "updatedAt")
               VALUES ($1, $2, $3, 'owner-plugin', 'Owner Plugin', 'http', 'https://example.test/mcp', true, now(), now())"#,
        )
        .bind(&owner_server)
        .bind(&fx.space_target)
        .bind(&fx.owner)
        .execute(&pool)
        .await
        .unwrap();

        let app = mount_with(
            &pool,
            vec![("tok-owner", actor(&fx.owner, &fx.space_default))],
            Arc::new(FakeSupervisor::new()),
        );
        let (status, body) = post(
            &app,
            "tok-owner",
            &fx.space_default,
            "/rpc/spaces/remove",
            remove_body(&fx.space_target),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "body: {body}");
        for server in [&member_server, &owner_server] {
            let home: Option<String> = sqlx::query_scalar(
                r#"SELECT "spaceId" FROM mcp_servers WHERE id = $1"#,
            )
            .bind(server)
            .fetch_optional(&pool)
            .await
            .unwrap();
            assert_eq!(home.as_deref(), Some(fx.space_default.as_str()), "server {server}");
        }
    })
    .await;
}

/// Plan test 11: a waiting purchase's payment is
/// released; an approved one's still counts.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_space_delete_payments_released() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = rich_fixture(&pool, "pay", false).await;
        let run = nonce();
        let (pending_op, approved_op) = (format!("op_pending_{run}"), format!("op_approved_{run}"));
        for (op, status) in [
            (&pending_op, "pending_approval"),
            (&approved_op, "approved"),
        ] {
            sqlx::query(
                r#"INSERT INTO purchases (id, "operationKey", "spaceId", "userId", "botId", "threadId", "threadGeneration", provider, "remoteId", "merchantName", "merchantUrl", amount, currency, status, "createdAt", "updatedAt")
                   VALUES ($1, $2, $3, $4, $5, $6, 1, 'card', $7, 'Shop', 'https://example.test', 100, 'USD', $8, now(), now())"#,
            )
            .bind(format!("purchase_{op}"))
            .bind(op)
            .bind(&fx.space_target)
            .bind(&fx.owner)
            .bind(&fx.bot_a)
            .bind(format!("thread_pay_{run}"))
            .bind(format!("remote_{op}"))
            .bind(status)
            .execute(&pool)
            .await
            .unwrap();
            sqlx::query(
                r#"INSERT INTO payments (id, "operationKey", "userId", "spaceId", "botId", "threadId", site, amount, currency)
                   VALUES ($1, $2, $3, $4, $5, $6, 'example.test', 100, 'USD')"#,
            )
            .bind(format!("payment_{op}"))
            .bind(op)
            .bind(&fx.owner)
            .bind(&fx.space_target)
            .bind(&fx.bot_a)
            .bind(format!("thread_pay_{run}"))
            .execute(&pool)
            .await
            .unwrap();
        }
        let app = mount_with(
            &pool,
            vec![("tok-owner", actor(&fx.owner, &fx.space_default))],
            Arc::new(FakeSupervisor::new()),
        );
        let (status, body) = post(
            &app,
            "tok-owner",
            &fx.space_default,
            "/rpc/spaces/remove",
            remove_body(&fx.space_target),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "body: {body}");
        let pending_released: bool = sqlx::query_scalar(
            r#"SELECT "releasedAt" IS NOT NULL FROM payments WHERE "operationKey" = $1"#,
        )
        .bind(&pending_op)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert!(pending_released, "pending payment must be released");
        let approved_released: bool = sqlx::query_scalar(
            r#"SELECT "releasedAt" IS NOT NULL FROM payments WHERE "operationKey" = $1"#,
        )
        .bind(&approved_op)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert!(!approved_released, "approved payment must keep counting");
    })
    .await;
}

/// Plan test 13: the shared body for account deletion —
/// sole non-guest deletes; a non-guest who joined after
/// the claim releases it and keeps the space.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_delete_claimed_account() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        use rakazo_db::space_deletion::{DeleteFor, claim_in, delete_claimed_in};
        use rakazo_db::system_tx::{Isolation, begin};

        async fn sole_fixture(pool: &PgPool, tag: &str) -> (String, String, String) {
            let run = nonce();
            let owner = format!("accowner_{tag}_{run}");
            let guest = format!("accguest_{tag}_{run}");
            add_user(pool, &owner, "Acc Owner").await;
            add_user(pool, &guest, "Acc Guest").await;
            let org = add_org(pool, tag).await;
            add_member_row(pool, &org, &owner, "owner").await;
            add_member_row(pool, &org, &guest, "guest").await;
            let space = add_space(pool, &org, &format!("{tag}space"), false, &owner).await;
            add_space_member(pool, &space, &org, &owner, "owner", 0).await;
            add_space_member(pool, &space, &org, &guest, "member", 5).await;
            (org, owner, space)
        }

        // Only guests beside the owner: deletes.
        let (_org, owner, space) = sole_fixture(&pool, "acc").await;
        {
            let mut tx = begin(&pool, "claim for account deletion", Isolation::ReadCommitted)
                .await
                .unwrap();
            let outcome = claim_in(&mut tx, &space, "claim-acc-a", Some(&owner), false, None)
                .await
                .unwrap();
            assert!(outcome.claimed);
            tx.commit().await.unwrap();
        }
        let deleted = delete_claimed_in(
            &pool,
            &space,
            "claim-acc-a",
            DeleteFor::Account { user_id: &owner },
            None,
        )
        .await
        .unwrap();
        assert!(deleted.is_some());
        assert_eq!(
            count_where(&pool, r#"SELECT count(*) FROM spaces WHERE id = $1"#, &space).await,
            0
        );

        // A non-guest joined after the claim: released,
        // space intact, None.
        let (org2, owner2, space2) = sole_fixture(&pool, "acc2").await;
        {
            let mut tx = begin(&pool, "claim for account deletion", Isolation::ReadCommitted)
                .await
                .unwrap();
            let outcome = claim_in(&mut tx, &space2, "claim-acc-b", Some(&owner2), false, None)
                .await
                .unwrap();
            assert!(outcome.claimed);
            tx.commit().await.unwrap();
        }
        let joiner = format!("joiner_{}", nonce());
        add_user(&pool, &joiner, "Joiner").await;
        add_member_row(&pool, &org2, &joiner, "member").await;
        add_space_member(&pool, &space2, &org2, &joiner, "member", 9).await;
        let deleted = delete_claimed_in(
            &pool,
            &space2,
            "claim-acc-b",
            DeleteFor::Account { user_id: &owner2 },
            None,
        )
        .await
        .unwrap();
        assert!(deleted.is_none());
        assert_eq!(
            count_where(&pool, r#"SELECT count(*) FROM spaces WHERE id = $1"#, &space2).await,
            1
        );
        assert_eq!(deleting_at(&pool, &space2).await, None);
        let claim_left: Option<String> = sqlx::query_scalar(
            r#"SELECT "deletionClaimId" FROM spaces WHERE id = $1"#,
        )
        .bind(&space2)
        .fetch_optional(&pool)
        .await
        .unwrap()
        .flatten();
        assert_eq!(claim_left, None);
    })
    .await;
}
