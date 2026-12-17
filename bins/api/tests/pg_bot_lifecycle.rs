#![allow(dead_code, clippy::too_many_arguments)]

use std::collections::HashMap;
use std::sync::Arc;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use serde_json::{Value, json};
use sqlx::{PgPool, Row};
use tower::ServiceExt;

use rakazo_api::auth_guard::{ActorContext, ActorResolver, SignedInGuard};
use rakazo_api::auth_routes::AuthStore;
use rakazo_api::rpc_bots2::{PgBots2Store, router_with_guard_pg as bots2_router_with_guard_pg};
use rakazo_api::rpc_bts::router_with_guard_pg as bts_router_with_guard_pg;
use rakazo_api::rpc_computer2::{
    ComputerSupervisor, FakeSupervisor, PreviewImage, ScreenSession, SupervisorCall,
    SupervisorError,
};
use rakazo_api::store_pg::PgStore;
use rakazo_contracts::ids::Actor;
use rakazo_db::ClaimedJob;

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

fn guard(actors: Vec<(&str, Actor)>) -> SignedInGuard {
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

fn mount(
    pool: &PgPool,
    actors: Vec<(&str, Actor)>,
    supervisor: Arc<dyn ComputerSupervisor>,
) -> axum::Router {
    let pg_store = Arc::new(PgStore::new(pool.clone()).with_supervisor(supervisor));
    let guard = guard(actors);
    bots2_router_with_guard_pg(
        Arc::new(PgBots2Store::new(pg_store.clone())),
        guard.clone(),
        AuthStore::new_in_memory(),
    )
    .merge(bts_router_with_guard_pg(pg_store, guard))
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
                .expect("builds"),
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

/// A supervisor failing stop/destroy for one computer.
struct StubSupervisor {
    inner: FakeSupervisor,
    fail_computer: String,
    destroy_sleep_ms: u64,
}

#[async_trait::async_trait]
impl ComputerSupervisor for StubSupervisor {
    async fn boot(&self, call: &SupervisorCall) -> Result<Option<String>, SupervisorError> {
        self.inner.boot(call).await
    }
    async fn stop(&self, call: &SupervisorCall) -> Result<(), SupervisorError> {
        if call.computer_id == self.fail_computer {
            return Err(SupervisorError::Unavailable("stop failed".to_owned()));
        }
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
    async fn destroy(&self, call: &SupervisorCall) -> Result<(), SupervisorError> {
        if self.destroy_sleep_ms > 0 {
            tokio::time::sleep(std::time::Duration::from_millis(self.destroy_sleep_ms)).await;
        }
        if call.computer_id == self.fail_computer {
            return Err(SupervisorError::Unavailable(
                "machine destroy failed".to_owned(),
            ));
        }
        self.inner.destroy(call).await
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
    fn exchange_sign_in(&self, provider: &str, code: &str) -> Result<(), SupervisorError> {
        self.inner.exchange_sign_in(provider, code)
    }
}

async fn add_user(pool: &PgPool, user: &str, name: &str) {
    sqlx::query(
        r#"INSERT INTO "user" ("id", "name", "email", "emailVerified", timezone, "createdAt", "updatedAt")
           VALUES ($1, $2, $3, true, 'UTC', now(), now()) ON CONFLICT (id) DO NOTHING"#,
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
    sqlx::query(r#"INSERT INTO organization (id, slug, name, "createdAt") VALUES ($1, $2, $3, now())"#)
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

async fn add_space_member(pool: &PgPool, space: &str, org: &str, user: &str, role: &str, off: i64) {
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
    .bind(off.to_string())
    .execute(pool)
    .await
    .unwrap();
}

async fn add_bot(pool: &PgPool, space: &str, owner: &str, name: &str) -> String {
    let bot = format!("bot_{}_{}", name.replace('/', "_"), nonce());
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
    member_bot: Option<&str>,
) -> String {
    let thread = format!("thread_{}", nonce());
    sqlx::query(
        r#"INSERT INTO threads (id, "spaceId", "userId", "botId", "groupId", "memberUserId", "memberBotId", "createdAt")
           VALUES ($1, $2, $3, $4, $5, $6, $7, now())"#,
    )
    .bind(&thread)
    .bind(space)
    .bind(user)
    .bind(bot)
    .bind(group)
    .bind(if member_bot.is_some() { Some(user) } else { None })
    .bind(member_bot)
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
    let task = format!("task_{}", nonce());
    sqlx::query(
        r#"INSERT INTO tasks (id, "spaceId", "botId", "threadId", "userId", prompt, status, "createdAt", "updatedAt")
           VALUES ($1, $2, $3, $4, $5, 'work', 'running', now(), now())"#,
    )
    .bind(&task)
    .bind(space)
    .bind(bot)
    .bind(thread)
    .bind(user)
    .execute(pool)
    .await
    .unwrap();
    let run = format!("run_{}", nonce());
    sqlx::query(
        r#"INSERT INTO runs (id, "spaceId", "botId", "threadId", "taskId", "userId", status, trigger, "createdAt", "updatedAt")
           VALUES ($1, $2, $3, $4, $5, $6, $7, 'user', now(), now())"#,
    )
    .bind(&run)
    .bind(space)
    .bind(bot)
    .bind(thread)
    .bind(&task)
    .bind(user)
    .bind(status)
    .execute(pool)
    .await
    .unwrap();
    run
}

async fn add_routine(pool: &PgPool, space: &str, user: &str, bot: &str) -> String {
    let routine = format!("routine_{}", nonce());
    sqlx::query(
        r#"INSERT INTO routines (id, "spaceId", "userId", "botId", name, prompt, crons, timezone, active, "createdAt", "updatedAt")
           VALUES ($1, $2, $3, $4, 'Routine', 'do it', ARRAY['0 9 * * *'], 'UTC', true, now(), now())"#,
    )
    .bind(&routine)
    .bind(space)
    .bind(user)
    .bind(bot)
    .execute(pool)
    .await
    .unwrap();
    routine
}

async fn add_computer(
    pool: &PgPool,
    space: &str,
    user: &str,
    scope: &str,
    scope_key: &str,
    provider_ref: Option<&str>,
    state: &str,
    member_bot: Option<&str>,
) -> String {
    let computer = format!("computer_{}", nonce());
    sqlx::query(
        r#"INSERT INTO computers (id, "spaceId", "userId", kind, "providerRef", state, scope, "scopeKey", "homeKey", "memberBotId", "createdAt", "updatedAt")
           VALUES ($1, $2, $3, 'standard', $4, $5, $6, $7, $8, $9, now(), now())"#,
    )
    .bind(&computer)
    .bind(space)
    .bind(user)
    .bind(provider_ref)
    .bind(state)
    .bind(scope)
    .bind(scope_key)
    .bind(format!("home_{computer}"))
    .bind(member_bot)
    .execute(pool)
    .await
    .unwrap();
    computer
}

async fn count(pool: &PgPool, sql: &str, bind: &str) -> i64 {
    sqlx::query_scalar::<_, i64>(sqlx::AssertSqlSafe(sql.to_owned()))
        .bind(bind)
        .fetch_one(pool)
        .await
        .unwrap()
}

struct Base {
    org: String,
    owner: String,
    member: String,
    space: String,
    alpha: String,
}

async fn base(pool: &PgPool, tag: &str) -> Base {
    let run = nonce();
    let owner = format!("owner_{tag}_{run}");
    let member = format!("member_{tag}_{run}");
    add_user(pool, &owner, "Owner").await;
    add_user(pool, &member, "Member").await;
    let org = add_org(pool, tag).await;
    add_member_row(pool, &org, &owner, "owner").await;
    add_member_row(pool, &org, &member, "member").await;
    let space = format!("space_{tag}_{run}");
    sqlx::query(
        r#"INSERT INTO spaces (id, "organizationId", name, "isDefault", "createdByUserId", "createdAt")
           VALUES ($1, $2, 'Space', true, $3, now())"#,
    )
    .bind(&space)
    .bind(&org)
    .bind(&owner)
    .execute(pool)
    .await
    .unwrap();
    add_space_member(pool, &space, &org, &owner, "owner", -10).await;
    add_space_member(pool, &space, &org, &member, "member", 0).await;
    let alpha = add_bot(pool, &space, &owner, "alpha").await;
    Base {
        org,
        owner,
        member,
        space,
        alpha,
    }
}

async fn add_group(pool: &PgPool, b: &Base, bots: &[&str]) -> (String, String) {
    let group = format!("group_{}", nonce());
    sqlx::query(
        r#"INSERT INTO chat_groups (id, "spaceId", "userId", name, "createdAt", "updatedAt")
           VALUES ($1, $2, $3, 'Group', now(), now())"#,
    )
    .bind(&group)
    .bind(&b.space)
    .bind(&b.owner)
    .execute(pool)
    .await
    .unwrap();
    for bot in bots {
        sqlx::query(
            r#"INSERT INTO chat_group_members (id, "groupId", "botId", "createdAt") VALUES ($1, $2, $3, now())"#,
        )
        .bind(format!("gm_{group}_{bot}"))
        .bind(&group)
        .bind(bot)
        .execute(pool)
        .await
        .unwrap();
    }
    let thread = add_thread(pool, &b.space, &b.owner, None, Some(&group), None).await;
    (group, thread)
}


fn job_ctx() -> rakazo_worker::dispatch::JobContext {
    rakazo_worker::dispatch::JobContext {
        worker_id: "test".to_owned(),
        stopping: rakazo_adapters::AbortSignal::new(),
        drain: rakazo_adapters::AbortSignal::new(),
        queue: Arc::new(rakazo_worker::queue::WorkerQueue::memory()),
    }
}

async fn run_status(pool: &PgPool, run: &str) -> Option<String> {
    sqlx::query_scalar(r#"SELECT status FROM runs WHERE id = $1"#)
        .bind(run)
        .fetch_optional(pool)
        .await
        .unwrap()
}

/// Plan test 1: archive cancels the bot's runs in its
/// own chat, a group and another member's private chat;
/// routines pause marked; jobs go; the recording
/// drafts; the dedicated machine stops (B1, B2).
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_bot_archive_cancels_everywhere() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let b = base(&pool, "arch").await;
        let beta = add_bot(&pool, &b.space, &b.member, "beta").await;
        let own_thread = add_thread(&pool, &b.space, &b.owner, Some(&b.alpha), None, None).await;
        let run_own = add_run(&pool, &b.space, &b.owner, &b.alpha, &own_thread, "running").await;
        let (_group, group_thread) = add_group(&pool, &b, &[&b.alpha, &beta]).await;
        let run_group = add_run(&pool, &b.space, &b.owner, &b.alpha, &group_thread, "queued").await;
        let member_thread =
            add_thread(&pool, &b.space, &b.member, None, None, Some(&b.alpha)).await;
        let run_member =
            add_run(&pool, &b.space, &b.member, &b.alpha, &member_thread, "waiting_input").await;
        let routine_own = add_routine(&pool, &b.space, &b.owner, &b.alpha).await;
        let routine_member = add_routine(&pool, &b.space, &b.member, &b.alpha).await;
        for (key, task) in [
            (format!("run:{run_own}"), "run.continue"),
            (format!("routine:{routine_own}"), "routine.wakeup"),
        ] {
            sqlx::query(r#"INSERT INTO rakazo_jobs (task, payload, key) VALUES ($1, '{}'::jsonb, $2)"#)
                .bind(task)
                .bind(key)
                .execute(&pool)
                .await
                .unwrap();
        }
        // Screen control held through alpha, with a
        // recording bound to that lease.
        let team = add_computer(&pool, &b.space, &b.owner, "team", &format!("team:{}:{}", b.space, b.owner), Some("machine-team"), "running", None).await;
        sqlx::query(
            r#"UPDATE computers SET "controlHolder" = 'bot', "controlLeaseId" = 'lease-1', "controlBotId" = $2 WHERE id = $1"#,
        )
        .bind(&team)
        .bind(&b.alpha)
        .execute(&pool)
        .await
        .unwrap();
        let generation_before: i32 =
            sqlx::query_scalar(r#"SELECT "screenGeneration" FROM bots WHERE id = $1"#)
                .bind(&b.alpha)
                .fetch_one(&pool)
                .await
                .unwrap();
        sqlx::query(
            r#"INSERT INTO taught_skills (id, "spaceId", "userId", "botId", name, goal, status, recording, "createdAt", "updatedAt")
               VALUES ($1, $2, $3, $4, 'Lesson', 'learn it', 'recording', '{"controlLeaseId":"lease-1"}'::jsonb, now(), now())"#,
        )
        .bind(format!("skill_{}", nonce()))
        .bind(&b.space)
        .bind(&b.member)
        .bind(&b.alpha)
        .execute(&pool)
        .await
        .unwrap();
        let dedicated = add_computer(&pool, &b.space, &b.owner, "dedicated", &format!("bot:{}", b.alpha), Some("machine-ded"), "running", None).await;

        let dedicated_generation_before: i32 = sqlx::query_scalar(
            r#"SELECT "screenGeneration" FROM computers WHERE id = $1"#,
        )
        .bind(&dedicated)
        .fetch_one(&pool)
        .await
        .unwrap();
        let fake = Arc::new(FakeSupervisor::new());
        let app = mount(
            &pool,
            vec![("tok-owner", actor(&b.owner, &b.space))],
            fake.clone(),
        );
        let (status, body) = post(
            &app,
            "tok-owner",
            &b.space,
            "/rpc/bots/archive",
            json!({ "botId": b.alpha }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "body: {body}");
        for run in [&run_own, &run_group, &run_member] {
            assert_eq!(run_status(&pool, run).await.as_deref(), Some("cancelled"), "run {run}");
        }
        for routine in [&routine_own, &routine_member] {
            let row = sqlx::query(
                r#"SELECT active, "resumeOnRestore", "nextRunAt" IS NULL AS no_next FROM routines WHERE id = $1"#,
            )
            .bind(routine)
            .fetch_one(&pool)
            .await
            .unwrap();
            assert!(!row.try_get::<bool, _>("active").unwrap(), "routine {routine}");
            assert!(row.try_get::<bool, _>("resumeOnRestore").unwrap());
            assert!(row.try_get::<bool, _>("no_next").unwrap());
        }
        assert_eq!(
            count(&pool, r#"SELECT count(*) FROM rakazo_jobs WHERE key = $1"#, &format!("run:{run_own}")).await,
            0
        );
        assert_eq!(
            count(&pool, r#"SELECT count(*) FROM rakazo_jobs WHERE key = $1"#, &format!("routine:{routine_own}")).await,
            0
        );
        let draft: i64 = sqlx::query_scalar(
            r#"SELECT count(*) FROM taught_skills WHERE status = 'draft' AND recording->>'controlLeaseId' = 'lease-1'"#,
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(draft, 1);
        let control: Option<String> =
            sqlx::query_scalar(r#"SELECT "controlBotId" FROM computers WHERE id = $1"#)
                .bind(&team)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(control, None);
        let (archived, pinned): (Option<String>, bool) = sqlx::query_as(
            r#"SELECT "archivedAt"::text, pinned FROM bots WHERE id = $1"#,
        )
        .bind(&b.alpha)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert!(archived.is_some());
        assert!(!pinned);
        // The archive moved the bot's screen generation
        // (bots trigger) and stopping the dedicated
        // machine moved its own (computers trigger).
        let generation_after: i32 =
            sqlx::query_scalar(r#"SELECT "screenGeneration" FROM bots WHERE id = $1"#)
                .bind(&b.alpha)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert!(generation_after > generation_before);
        let dedicated_generation_after: i32 = sqlx::query_scalar(
            r#"SELECT "screenGeneration" FROM computers WHERE id = $1"#,
        )
        .bind(&dedicated)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert!(dedicated_generation_after > dedicated_generation_before);
        // The dedicated machine was stopped through the supervisor.
        let calls = fake.calls();
        assert!(
            calls.iter().any(|c| c.starts_with("stop:") && c.contains(&dedicated)),
            "dedicated stop missing: {calls:?}"
        );
        let dedicated_state: String =
            sqlx::query_scalar(r#"SELECT state FROM computers WHERE id = $1"#)
                .bind(&dedicated)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(dedicated_state, "stopped");
    })
    .await;
}

/// Plan test 2: restore turns the caller's marked
/// routines back on (with wakeup jobs) and not another
/// member's (B4).
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_bot_restore_resumes_own_routines() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let b = base(&pool, "restore").await;
        let routine_own = add_routine(&pool, &b.space, &b.owner, &b.alpha).await;
        let routine_member = add_routine(&pool, &b.space, &b.member, &b.alpha).await;
        let app = mount(
            &pool,
            vec![("tok-owner", actor(&b.owner, &b.space))],
            Arc::new(FakeSupervisor::new()),
        );
        let (status, body) = post(
            &app,
            "tok-owner",
            &b.space,
            "/rpc/bots/archive",
            json!({ "botId": b.alpha }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "body: {body}");
        let (status, body) = post(
            &app,
            "tok-owner",
            &b.space,
            "/rpc/bots/restore",
            json!({ "botId": b.alpha }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "body: {body}");
        let archived: Option<String> =
            sqlx::query_scalar(r#"SELECT "archivedAt"::text FROM bots WHERE id = $1"#)
                .bind(&b.alpha)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(archived, None);
        let own_active: bool =
            sqlx::query_scalar(r#"SELECT active FROM routines WHERE id = $1"#)
                .bind(&routine_own)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert!(own_active);
        let member_active: bool =
            sqlx::query_scalar(r#"SELECT active FROM routines WHERE id = $1"#)
                .bind(&routine_member)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert!(!member_active);
        let wakeups: i64 = sqlx::query_scalar(
            r#"SELECT count(*) FROM rakazo_jobs WHERE task = 'routine.wakeup' AND payload->>'routineId' = $1"#,
        )
        .bind(&routine_own)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(wakeups, 1);
    })
    .await;
}

/// Plan test 3: archiving again completes an archive
/// whose machine stop failed the first time (B3).
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_bot_archive_twice_completes() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let b = base(&pool, "arch2").await;
        let dedicated = add_computer(&pool, &b.space, &b.owner, "dedicated", &format!("bot:{}", b.alpha), Some("machine-ded"), "running", None).await;
        let failing = Arc::new(StubSupervisor {
            inner: FakeSupervisor::new(),
            fail_computer: dedicated.clone(),
            destroy_sleep_ms: 0,
        });
        let app = mount(
            &pool,
            vec![("tok-owner", actor(&b.owner, &b.space))],
            failing,
        );
        let (status, body) = post(
            &app,
            "tok-owner",
            &b.space,
            "/rpc/bots/archive",
            json!({ "botId": b.alpha }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "body: {body}");
        let state: String = sqlx::query_scalar(r#"SELECT state FROM computers WHERE id = $1"#)
            .bind(&dedicated)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(state, "running", "failed stop leaves it running");

        let app = mount(
            &pool,
            vec![("tok-owner", actor(&b.owner, &b.space))],
            Arc::new(FakeSupervisor::new()),
        );
        let (status, body) = post(
            &app,
            "tok-owner",
            &b.space,
            "/rpc/bots/archive",
            json!({ "botId": b.alpha }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "body: {body}");
        let state: String = sqlx::query_scalar(r#"SELECT state FROM computers WHERE id = $1"#)
            .bind(&dedicated)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(state, "stopped");
    })
    .await;
}

/// A bot with rows of every kind D6 names, plus a
/// second bot and a group page/file that must survive.
async fn removable_fixture(pool: &PgPool, b: &Base) -> (String, String, String) {
    let beta = add_bot(pool, &b.space, &b.member, "beta").await;
    let gamma = add_bot(pool, &b.space, &b.member, "gamma").await;
    let (group, group_thread) = add_group(pool, b, &[&b.alpha, &beta, &gamma]).await;
    let own_thread = add_thread(pool, &b.space, &b.owner, Some(&b.alpha), None, None).await;
    let _run = add_run(pool, &b.space, &b.owner, &b.alpha, &own_thread, "running").await;
    let _routine = add_routine(pool, &b.space, &b.owner, &b.alpha).await;
    // Webhook secret.
    let webhook = format!("whsec_{}", nonce());
    sqlx::query(
        r#"INSERT INTO secrets (id, "userId", "spaceId", kind, ciphertext)
           VALUES ($1, $2, $3, 'webhook', 'sealed')"#,
    )
    .bind(&webhook)
    .bind(&b.owner)
    .bind(&b.space)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(r#"UPDATE bots SET "webhookSecretId" = $2 WHERE id = $1"#)
        .bind(&b.alpha)
        .bind(&webhook)
        .execute(pool)
        .await
        .unwrap();
    // Own artifact and page; group artifact and page.
    sqlx::query(
        r#"INSERT INTO artifacts (id, "spaceId", "botId", "userId", "groupId", name, "mimeType", size, hash, "storageKey")
           VALUES ($1, $2, $3, $4, NULL, 'own.txt', 'text/plain', 1, 'h', 'own-key'),
                  ($5, $2, $3, $4, $6, 'grp.txt', 'text/plain', 1, 'h', 'grp-key')"#,
    )
    .bind(format!("art_own_{}", nonce()))
    .bind(&b.space)
    .bind(&b.alpha)
    .bind(&b.owner)
    .bind(format!("art_grp_{}", nonce()))
    .bind(&group)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        r#"INSERT INTO pages (id, "spaceId", "userId", "botId", "groupId", title, visibility)
           VALUES ($1, $2, $3, $4, NULL, 'Own', 'private'),
                  ($5, $2, $3, $4, $6, 'Group page', 'private')"#,
    )
    .bind(format!("page_own_{}", nonce()))
    .bind(&b.space)
    .bind(&b.owner)
    .bind(&b.alpha)
    .bind(format!("page_grp_{}", nonce()))
    .bind(&group)
    .execute(pool)
    .await
    .unwrap();
    let _ = group_thread;
    // Memory document of the bot.
    sqlx::query(
        r#"INSERT INTO memory_documents (id, "spaceId", "userId", "botId", scope, path, content, "updatedAt")
           VALUES ($1, $2, $3, $4, 'bot', 'notes/x.md', 'remembered', now())"#,
    )
    .bind(format!("memdoc_{}", nonce()))
    .bind(&b.space)
    .bind(&b.owner)
    .bind(&b.alpha)
    .execute(pool)
    .await
    .unwrap();
    (beta, gamma, group)
}

/// Plan test 4: removal takes every kind of row with
/// it; group page/file stay without a bot; tombstone
/// stands; the second bot is complete (D4-D7).
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_bot_remove_complete() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let b = base(&pool, "rmfull").await;
        let (beta, _gamma, group) = removable_fixture(&pool, &b).await;
        let dedicated = add_computer(&pool, &b.space, &b.owner, "dedicated", &format!("bot:{}", b.alpha), Some("machine-ded"), "stopped", None).await;
        let member_computer = add_computer(&pool, &b.space, &b.member, "member", &format!("member:{}:{}", b.alpha, b.member), Some("machine-mem"), "stopped", Some(&b.alpha)).await;
        sqlx::query(r#"UPDATE bots SET "computerId" = $2 WHERE id = $1"#)
            .bind(&b.alpha)
            .bind(&dedicated)
            .execute(&pool)
            .await
            .unwrap();

        let app = mount(
            &pool,
            vec![("tok-owner", actor(&b.owner, &b.space))],
            Arc::new(FakeSupervisor::new()),
        );
        let (status, body) = post(
            &app,
            "tok-owner",
            &b.space,
            "/rpc/bots/remove",
            json!({ "botId": b.alpha, "deleteMemories": false }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "body: {body}");
        assert_eq!(body["json"]["ok"], json!(true), "body: {body}");
        assert_eq!(
            count(&pool, r#"SELECT count(*) FROM bots WHERE id = $1"#, &b.alpha).await,
            0
        );
        let alpha_threads: i64 = sqlx::query_scalar(
            r#"SELECT count(*) FROM threads WHERE "spaceId" = $1 AND ("botId" = $2 OR "memberBotId" = $2)"#,
        )
        .bind(&b.space)
        .bind(&b.alpha)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(alpha_threads, 0);
        assert_eq!(
            count(&pool, r#"SELECT count(*) FROM runs WHERE "botId" = $1"#, &b.alpha).await,
            0
        );
        assert_eq!(
            count(&pool, r#"SELECT count(*) FROM routines WHERE "botId" = $1"#, &b.alpha).await,
            0
        );
        assert_eq!(
            count(&pool, r#"SELECT count(*) FROM artifacts WHERE "botId" = $1"#, &b.alpha).await,
            0
        );
        assert_eq!(
            count(&pool, r#"SELECT count(*) FROM pages WHERE "botId" = $1"#, &b.alpha).await,
            0
        );
        assert_eq!(
            count(&pool, r#"SELECT count(*) FROM secrets WHERE kind = 'webhook' AND "spaceId" = $1"#, &b.space).await,
            0
        );
        assert_eq!(
            count(&pool, r#"SELECT count(*) FROM computers WHERE id = $1"#, &dedicated).await,
            0
        );
        assert_eq!(
            count(&pool, r#"SELECT count(*) FROM computers WHERE id = $1"#, &member_computer).await,
            0,
            "retired member computer deleted after commit"
        );
        assert_eq!(
            count(&pool, r#"SELECT count(*) FROM rakazo_jobs WHERE key = $1"#, &format!("computer.member-cleanup:{member_computer}")).await,
            0
        );
        // Group remains with the other two bots; its
        // page and file stay, without a bot.
        assert_eq!(
            count(&pool, r#"SELECT count(*) FROM chat_groups WHERE id = $1"#, &group).await,
            1
        );
        assert_eq!(
            count(&pool, r#"SELECT count(*) FROM chat_group_members WHERE "groupId" = $1"#, &group).await,
            2
        );
        let (grp_bot, grp_page_bot): (Option<String>, Option<String>) = sqlx::query_as(
            r#"SELECT (SELECT "botId" FROM artifacts WHERE "groupId" = $1),
                      (SELECT "botId" FROM pages WHERE "groupId" = $1)"#,
        )
        .bind(&group)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(grp_bot, None);
        assert_eq!(grp_page_bot, None);
        // Memory rehomed under Archived bots (D5).
        let (mem_bot, mem_scope, mem_path): (Option<String>, String, String) = sqlx::query_as(
            r#"SELECT "botId", scope, path FROM memory_documents WHERE "spaceId" = $1 AND "userId" = $2"#,
        )
        .bind(&b.space)
        .bind(&b.owner)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(mem_bot, None);
        assert_eq!(mem_scope, "user");
        assert_eq!(mem_path, format!("Archived bots/alpha ({}) /notes/x.md", b.alpha).replace(") /", ")/"));
        // Tombstone stands.
        let (tomb_name, preserved): (String, bool) = sqlx::query_as(
            r#"SELECT name, "memoriesPreserved" FROM bot_deletions WHERE id = $1"#,
        )
        .bind(&b.alpha)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(tomb_name, "alpha");
        assert!(preserved);
        // The second bot is complete.
        assert_eq!(
            count(&pool, r#"SELECT count(*) FROM bots WHERE id = $1"#, &beta).await,
            1
        );
    })
    .await;
}

/// Plan test 5: a bot named `a/b` rehomes its memory
/// under `Archived bots/a-b (...)` (D5).
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_bot_remove_memories_rehomed_name() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let b = base(&pool, "rmname").await;
        let slashy = add_bot(&pool, &b.space, &b.owner, "a/b").await;
        sqlx::query(
            r#"INSERT INTO memory_documents (id, "spaceId", "userId", "botId", scope, path, content, "updatedAt")
               VALUES ($1, $2, $3, $4, 'bot', 'deep/doc.md', 'x', now())"#,
        )
        .bind(format!("memdoc_{}", nonce()))
        .bind(&b.space)
        .bind(&b.owner)
        .bind(&slashy)
        .execute(&pool)
        .await
        .unwrap();
        let app = mount(
            &pool,
            vec![("tok-owner", actor(&b.owner, &b.space))],
            Arc::new(FakeSupervisor::new()),
        );
        let (status, body) = post(
            &app,
            "tok-owner",
            &b.space,
            "/rpc/bots/remove",
            json!({ "botId": slashy, "deleteMemories": false }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "body: {body}");
        let path: String = sqlx::query_scalar(
            r#"SELECT path FROM memory_documents WHERE "spaceId" = $1"#,
        )
        .bind(&b.space)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(path, format!("Archived bots/a-b ({slashy})/deep/doc.md"));
    })
    .await;
}

/// Plan test 6: two removals at once — one answers the
/// group ids, one alreadyRemoved (D4).
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_bot_remove_twice_concurrent() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let b = base(&pool, "rmtwice").await;
        let beta = add_bot(&pool, &b.space, &b.member, "beta").await;
        let (group, _t) = add_group(&pool, &b, &[&b.alpha, &beta]).await;
        // A provisioned dedicated machine whose destroy
        // takes a moment, so both removals load the bot
        // before either transaction deletes it.
        let _dedicated = add_computer(&pool, &b.space, &b.owner, "dedicated", &format!("bot:{}", b.alpha), Some("machine-ded"), "stopped", None).await;
        let slow = Arc::new(StubSupervisor {
            inner: FakeSupervisor::new(),
            fail_computer: String::new(),
            destroy_sleep_ms: 500,
        });
        let app = mount(
            &pool,
            vec![("tok-owner", actor(&b.owner, &b.space))],
            slow,
        );
        let call = |app: axum::Router, space: String, bot: String| async move {
            post(
                &app,
                "tok-owner",
                &space,
                "/rpc/bots/remove",
                json!({ "botId": bot, "deleteMemories": true }),
            )
            .await
        };
        let (one, two) = tokio::join!(
            call(app.clone(), b.space.clone(), b.alpha.clone()),
            call(app.clone(), b.space.clone(), b.alpha.clone()),
        );
        let bodies = [&one.1, &two.1];
        let already = bodies
            .iter()
            .filter(|body| body["json"]["alreadyRemoved"] == json!(true))
            .count();
        let removed = bodies
            .iter()
            .filter(|body| {
                body["json"]["removedGroupIds"]
                    .as_array()
                    .map(|ids| ids.iter().any(|id| id == &json!(group)))
                    .unwrap_or(false)
            })
            .count();
        assert_eq!(already, 1, "bodies: {bodies:?}");
        assert_eq!(removed, 1, "bodies: {bodies:?}");
        assert_eq!(
            count(&pool, r#"SELECT count(*) FROM bots WHERE id = $1"#, &b.alpha).await,
            0
        );
    })
    .await;
}

/// Plan test 7: a group of two goes with its files; a
/// group of three stays with two members (D6).
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_bot_remove_groups() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let b = base(&pool, "rmgrp").await;
        let beta = add_bot(&pool, &b.space, &b.member, "beta").await;
        let gamma = add_bot(&pool, &b.space, &b.member, "gamma").await;
        let (group2, _t2) = add_group(&pool, &b, &[&b.alpha, &beta]).await;
        let (group3, _t3) = add_group(&pool, &b, &[&b.alpha, &beta, &gamma]).await;
        for group in [&group2, &group3] {
            sqlx::query(
                r#"INSERT INTO artifacts (id, "spaceId", "botId", "userId", "groupId", name, "mimeType", size, hash, "storageKey")
                   VALUES ($1, $2, $3, $4, $5, 'g.txt', 'text/plain', 1, 'h', 'gkey')"#,
            )
            .bind(format!("art_{}", nonce()))
            .bind(&b.space)
            .bind(&b.alpha)
            .bind(&b.owner)
            .bind(group)
            .execute(&pool)
            .await
            .unwrap();
        }
        let app = mount(
            &pool,
            vec![("tok-owner", actor(&b.owner, &b.space))],
            Arc::new(FakeSupervisor::new()),
        );
        let (status, body) = post(
            &app,
            "tok-owner",
            &b.space,
            "/rpc/bots/remove",
            json!({ "botId": b.alpha, "deleteMemories": true }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "body: {body}");
        let removed_ids = body["json"]["removedGroupIds"]
            .as_array()
            .expect("removedGroupIds")
            .iter()
            .filter_map(|v| v.as_str().map(str::to_owned))
            .collect::<Vec<_>>();
        assert!(removed_ids.contains(&group2), "body: {body}");
        assert!(!removed_ids.contains(&group3), "body: {body}");
        assert_eq!(
            count(&pool, r#"SELECT count(*) FROM chat_groups WHERE id = $1"#, &group2).await,
            0
        );
        assert_eq!(
            count(&pool, r#"SELECT count(*) FROM artifacts WHERE "groupId" = $1"#, &group2).await,
            0
        );
        assert_eq!(
            count(&pool, r#"SELECT count(*) FROM chat_groups WHERE id = $1"#, &group3).await,
            1
        );
        assert_eq!(
            count(&pool, r#"SELECT count(*) FROM chat_group_members WHERE "groupId" = $1"#, &group3).await,
            2
        );
        assert_eq!(
            count(&pool, r#"SELECT count(*) FROM artifacts WHERE "groupId" = $1"#, &group3).await,
            1
        );
    })
    .await;
}

/// Plan test 8 (lenient half): a machine that will not
/// die does not stop `bots/remove`; the bot goes and a
/// retry answers alreadyRemoved. Strict teardown is
/// the space-deletion path (ORG-7's suite covers it).
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_bot_remove_lenient_machine_failure() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let b = base(&pool, "rmlenient").await;
        let dedicated = add_computer(&pool, &b.space, &b.owner, "dedicated", &format!("bot:{}", b.alpha), Some("machine-ded"), "stopped", None).await;
        let failing = Arc::new(StubSupervisor {
            inner: FakeSupervisor::new(),
            fail_computer: dedicated.clone(),
            destroy_sleep_ms: 0,
        });
        let app = mount(
            &pool,
            vec![("tok-owner", actor(&b.owner, &b.space))],
            failing,
        );
        let (status, body) = post(
            &app,
            "tok-owner",
            &b.space,
            "/rpc/bots/remove",
            json!({ "botId": b.alpha, "deleteMemories": true }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "body: {body}");
        assert_eq!(
            count(&pool, r#"SELECT count(*) FROM bots WHERE id = $1"#, &b.alpha).await,
            0
        );
        let (status, body) = post(
            &app,
            "tok-owner",
            &b.space,
            "/rpc/bots/remove",
            json!({ "botId": b.alpha, "deleteMemories": true }),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "body: {body}");
    })
    .await;
}

/// Plan test 9: the worker finishes a retired member
/// computer (D10/D11); a live member row is untouched.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_bot_member_cleanup_worker() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        use rakazo_worker::dispatch::HandlerOutcome;
        use rakazo_worker::member_computer_cleanup::member_computer_cleanup_handler;

        let b = base(&pool, "cleanup").await;
        let data_dir = std::env::temp_dir().join(format!("rakazo-cleanup-{}", nonce()));
        let home_dir = data_dir.join("homes").join("home-retired");
        std::fs::create_dir_all(&home_dir).unwrap();
        std::fs::write(home_dir.join("file.txt"), b"saved").unwrap();
        unsafe { std::env::set_var("DATA_DIR", &data_dir) };

        let retired = add_computer(&pool, &b.space, &b.member, "member", "placeholder", None, "stopped", Some(&b.alpha)).await;
        sqlx::query(r#"UPDATE computers SET "scopeKey" = $2, "homeKey" = 'home-retired' WHERE id = $1"#)
            .bind(&retired)
            .bind(format!("retired:{retired}"))
            .execute(&pool)
            .await
            .unwrap();
        let live = add_computer(&pool, &b.space, &b.member, "member", &format!("member:{}:{}", b.alpha, b.member), None, "stopped", Some(&b.alpha)).await;

        let handler = member_computer_cleanup_handler(pool.clone());
        let job = ClaimedJob {
            id: 1,
            name: "computer.member-cleanup".to_owned(),
            payload: json!({ "spaceId": b.space, "userId": b.member, "computerId": retired }),
            queue_name: None,
            attempts: 0,
            max_attempts: 20,
            replace_key: Some(format!("computer.member-cleanup:{retired}")),
            locked_by: "test".to_owned(),
        };
        let outcome = handler(
            job_ctx(),
            job,
        )
        .await
        .expect("handler runs");
        assert_eq!(outcome, HandlerOutcome::Ack);
        assert_eq!(
            count(&pool, r#"SELECT count(*) FROM computers WHERE id = $1"#, &retired).await,
            0
        );
        assert!(!home_dir.exists(), "home removed");
        // The live member computer is untouched.
        assert_eq!(
            count(&pool, r#"SELECT count(*) FROM computers WHERE id = $1"#, &live).await,
            1
        );
        let job = ClaimedJob {
            payload: json!({ "spaceId": b.space, "userId": b.member, "computerId": live }),
            ..ClaimedJob {
                id: 2,
                name: "computer.member-cleanup".to_owned(),
                payload: json!({}),
                queue_name: None,
                attempts: 0,
                max_attempts: 20,
                replace_key: None,
                locked_by: "test".to_owned(),
            }
        };
        let outcome = handler(
            job_ctx(),
            job,
        )
        .await
        .expect("handler runs");
        assert_eq!(outcome, HandlerOutcome::Ack);
        assert_eq!(
            count(&pool, r#"SELECT count(*) FROM computers WHERE id = $1"#, &live).await,
            1
        );
        unsafe { std::env::remove_var("DATA_DIR") };
        let _ = std::fs::remove_dir_all(&data_dir);
    })
    .await;
}
