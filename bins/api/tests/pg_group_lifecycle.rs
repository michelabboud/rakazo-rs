//! ORG-10 gated PG acceptance: group archive, restore and
//! remove over Postgres (plan tests 1-8). The router is
//! mounted with a static-map guard; each test runs in its
//! own template database copy.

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
use rakazo_api::rpc_computer2::{
    ComputerSupervisor, FakeSupervisor, PreviewImage, ScreenSession, SupervisorCall,
    SupervisorError,
};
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

/// One signed-in caller per token, as in the organizations
/// router's own tests. `storage` root is the test's temp dir.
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

fn group_body(group: &str) -> Value {
    json!({"json": {"groupId": group}})
}

fn temp_storage(tag: &str) -> (LocalArtifactStorage, PathBuf) {
    let root = std::env::temp_dir().join(format!("rakazo-group-{tag}-{}", nonce()));
    std::fs::create_dir_all(&root).unwrap();
    (LocalArtifactStorage::new(root.clone()), root)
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
    computer: Option<&str>,
    archived: bool,
) -> String {
    let bot = format!("bot-{tag}-{}", nonce());
    sqlx::query(
        r#"INSERT INTO bots (id, "spaceId", "userId", name, color, "conversationMode", "computerId", "archivedAt", "createdAt", "updatedAt")
           VALUES ($1, $2, $3, 'Bot', 'blue', 'shared', $4, $5::timestamp, now(), now())"#,
    )
    .bind(&bot)
    .bind(&fx.space)
    .bind(&fx.user)
    .bind(computer)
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

async fn add_computer(pool: &PgPool, fx: &Fixture, tag: &str, owner: &str) -> String {
    let computer = format!("computer-{tag}-{}", nonce());
    sqlx::query(
        r#"INSERT INTO computers (id, "spaceId", "userId", kind, "providerRef", "scopeKey", "homeKey", "updatedAt")
           VALUES ($1, $2, $3, 'docker', 'ref-1', $4, $5, now())"#,
    )
    .bind(&computer)
    .bind(&fx.space)
    .bind(owner)
    .bind(format!("scope-{computer}"))
    .bind(format!("home-{computer}"))
    .execute(pool)
    .await
    .unwrap();
    computer
}

/// A group, its thread and member rows in the given bot
/// order (createdAt staggered by position).
async fn add_group(
    pool: &PgPool,
    fx: &Fixture,
    tag: &str,
    bots: &[String],
    archived: bool,
) -> (String, String) {
    let group = format!("group-{tag}-{}", nonce());
    sqlx::query(
        r#"INSERT INTO chat_groups (id, "spaceId", "userId", name, pinned, "archivedAt", "createdAt", "updatedAt")
           VALUES ($1, $2, $3, 'Team', true, $4::timestamp, now(), now())"#,
    )
    .bind(&group)
    .bind(&fx.space)
    .bind(&fx.user)
    .bind(if archived {
        Some("2026-01-01 00:00:00")
    } else {
        None
    })
    .execute(pool)
    .await
    .unwrap();
    let thread = format!("thread-{tag}-{}", nonce());
    sqlx::query(
        r#"INSERT INTO threads (id, "spaceId", "userId", "groupId", "createdAt")
           VALUES ($1, $2, $3, $4, now())"#,
    )
    .bind(&thread)
    .bind(&fx.space)
    .bind(&fx.user)
    .bind(&group)
    .execute(pool)
    .await
    .unwrap();
    for (index, bot) in bots.iter().enumerate() {
        sqlx::query(
            r#"INSERT INTO chat_group_members (id, "groupId", "botId", "createdAt")
               VALUES ($1, $2, $3, now() + ($4 || ' seconds')::interval)"#,
        )
        .bind(format!("member-{group}-{index}"))
        .bind(&group)
        .bind(bot)
        .bind(index.to_string())
        .execute(pool)
        .await
        .unwrap();
    }
    (group, thread)
}

/// One canonical run + task + mirror (and an attempt while
/// leased/running), with its queued job row.
#[allow(clippy::too_many_arguments)]
async fn add_run(
    pool: &PgPool,
    fx: &Fixture,
    thread: &str,
    bot: &str,
    status: &str,
    trigger: &str,
    source_message_id: Option<&str>,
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
             "modelProvider", "modelId", "thinkingLevel", "sourceMessageId", "createdAt", "updatedAt")
           VALUES ($1, $2, $3, $4, $5, $6, $7, $8, 'test', 'test-model', 'medium', $9, now(), now())"#,
    )
    .bind(&run_id)
    .bind(&fx.space)
    .bind(bot)
    .bind(thread)
    .bind(&task_id)
    .bind(&fx.user)
    .bind(status)
    .bind(trigger)
    .bind(source_message_id)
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

async fn add_lease(
    pool: &PgPool,
    run_id: &str,
    bot: &str,
    computer: &str,
    fence: i64,
) -> String {
    let lease = format!("lease-{run_id}");
    sqlx::query(
        r#"INSERT INTO computer_execution_leases (id, "computerId", "botId", "runId", fence, "expiresAt", "updatedAt")
           VALUES ($1, $2, $3, $4, $5, now() + interval '1 hour', now())"#,
    )
    .bind(&lease)
    .bind(computer)
    .bind(bot)
    .bind(run_id)
    .bind(fence as i32)
    .execute(pool)
    .await
    .unwrap();
    lease
}

#[allow(clippy::too_many_arguments)]
async fn add_message(
    pool: &PgPool,
    fx: &Fixture,
    thread: &str,
    seq: i32,
    role: &str,
    bot: Option<&str>,
    run_id: Option<&str>,
    blocks: Value,
) -> String {
    let id = format!("msg-{}-{seq}", nonce());
    sqlx::query(
        r#"INSERT INTO messages (id, "threadId", seq, role, blocks, "runId", "botId", "authorUserId")
           VALUES ($1, $2, $3, $4, $5::jsonb, $6, $7, $8)"#,
    )
    .bind(&id)
    .bind(thread)
    .bind(seq)
    .bind(role)
    .bind(blocks.to_string())
    .bind(run_id)
    .bind(bot)
    .bind(if role == "user" {
        Some(fx.user.as_str())
    } else {
        None
    })
    .execute(pool)
    .await
    .unwrap();
    id
}

#[allow(clippy::too_many_arguments)]
async fn add_event(
    pool: &PgPool,
    fx: &Fixture,
    thread: &str,
    bot: &str,
    seq: i32,
    ty: &str,
    payload: Value,
    run_id: Option<&str>,
) {
    sqlx::query(
        r#"INSERT INTO events (id, "spaceId", "threadId", "botId", seq, type, payload, "runId")
           VALUES ('evt-' || gen_random_uuid(), $1, $2, $3, $4, $5, $6::jsonb, $7)"#,
    )
    .bind(&fx.space)
    .bind(thread)
    .bind(bot)
    .bind(seq)
    .bind(ty)
    .bind(payload.to_string())
    .bind(run_id)
    .execute(pool)
    .await
    .unwrap();
}

#[allow(clippy::too_many_arguments)]
async fn add_routine(
    pool: &PgPool,
    fx: &Fixture,
    bot: &str,
    user: &str,
    crons: &[&str],
    active: bool,
    resume_on_restore: bool,
    thread_id: Option<&str>,
) -> String {
    let routine = format!("routine-{}", nonce());
    sqlx::query(
        r#"INSERT INTO routines (id, "spaceId", "botId", "userId", "threadId", name, prompt, crons, timezone, active,
               "resumeOnRestore", "inChat", "rememberItems", "webhookEnabled", "githubEnabled", "messageProvider",
               "emailSenders", "eventFilters", "modelProvider", "modelId", "thinkingLevel", watch, "updatedAt")
           VALUES ($1, $2, $3, $4, $5, 'R', 'p', $6, 'UTC', $7, $8, true, false, false, false, 'none',
               ARRAY[]::text[], '[]'::jsonb, 'test', 'm', 'medium', NULL, now())"#,
    )
    .bind(&routine)
    .bind(&fx.space)
    .bind(bot)
    .bind(user)
    .bind(thread_id)
    .bind(crons)
    .bind(active)
    .bind(resume_on_restore)
    .execute(pool)
    .await
    .unwrap();
    routine
}

async fn count_where(pool: &PgPool, sql: &'static str, bind: &str) -> i64 {
    sqlx::query_scalar::<_, i64>(sql)
        .bind(bind)
        .fetch_one(pool)
        .await
        .unwrap()
}

async fn run_status(pool: &PgPool, run_id: &str) -> String {
    sqlx::query_scalar(r#"SELECT status FROM runs WHERE id = $1"#)
        .bind(run_id)
        .fetch_one(pool)
        .await
        .unwrap()
}

async fn mirror_status(pool: &PgPool, run_id: &str) -> String {
    sqlx::query_scalar(r#"SELECT status FROM rakazo_runs WHERE run_id = $1"#)
        .bind(run_id)
        .fetch_one(pool)
        .await
        .unwrap()
}

/// A supervisor whose computer teardown always fails (plan
/// test 7): everything else delegates to the fake.
struct FailingSupervisor {
    inner: FakeSupervisor,
}

#[async_trait::async_trait]
impl ComputerSupervisor for FailingSupervisor {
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
    async fn observe(&self, call: &SupervisorCall) -> Result<Option<PreviewImage>, SupervisorError> {
        self.inner.observe(call).await
    }
    async fn apply_input(&self, call: &SupervisorCall, mapped: &Value) -> Result<(), SupervisorError> {
        self.inner.apply_input(call, mapped).await
    }
    async fn cancel_run_work(
        &self,
        _call: &SupervisorCall,
        _computer_id: &str,
        _run_id: &str,
    ) -> Result<(), SupervisorError> {
        Err(SupervisorError::Unavailable("boom".to_owned()))
    }
    async fn release_screen(
        &self,
        _call: &SupervisorCall,
        _cancel_run_work: bool,
    ) -> Result<(), SupervisorError> {
        Err(SupervisorError::Unavailable("boom".to_owned()))
    }
    async fn destroy(&self, call: &SupervisorCall) -> Result<(), SupervisorError> {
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

/// Plan tests 1 and 3 (A1): a group with queued, running
/// (on a computer) and waiting runs, a helper run hanging
/// from a group message, and the same bot's own-chat run.
/// Archiving cancels the conversation's world in both
/// tables, deletes the transient events and the jobs,
/// closes the approval and checkpoint, tears the computer
/// work down through the supervisor, and expires the
/// lease at the epoch with its fence kept.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_archive_cancels_conversation_world() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = base(&pool, "archive").await;
        let computer = add_computer(&pool, &fx, "archive", &fx.user).await;
        let bot1 = add_bot(&pool, &fx, "a1", Some(&computer), false).await;
        let bot2 = add_bot(&pool, &fx, "a2", None, false).await;
        let (group, thread) = add_group(&pool, &fx, "archive", &[bot1.clone(), bot2.clone()], false)
            .await;

        // The bot's own chat (its own thread carries botId).
        let own_thread = format!("thread-own-{}", nonce());
        sqlx::query(
            r#"INSERT INTO threads (id, "spaceId", "userId", "botId", "createdAt")
               VALUES ($1, $2, $3, $4, now())"#,
        )
        .bind(&own_thread)
        .bind(&fx.space)
        .bind(&fx.user)
        .bind(&bot1)
        .execute(&pool)
        .await
        .unwrap();
        let outsider = add_run(
            &pool,
            &fx,
            &own_thread,
            &bot1,
            "running",
            "user",
            None,
        )
        .await;

        // A helper thread for bot2, hung from a group message.
        let helper_thread = format!("thread-helper-{}", nonce());
        sqlx::query(
            r#"INSERT INTO threads (id, "spaceId", "userId", "helperBotId", "createdAt")
               VALUES ($1, $2, $3, $4, now())"#,
        )
        .bind(&helper_thread)
        .bind(&fx.space)
        .bind(&fx.user)
        .bind(&bot2)
        .execute(&pool)
        .await
        .unwrap();
        let source_msg = add_message(
            &pool,
            &fx,
            &thread,
            1,
            "user",
            None,
            None,
            json!([{"kind":"text","text":"look into it"}]),
        )
        .await;

        let queued = add_run(&pool, &fx, &thread, &bot1, "queued", "user", None).await;
        let running = add_run(&pool, &fx, &thread, &bot1, "running", "user", None).await;
        let waiting = add_run(&pool, &fx, &thread, &bot2, "waiting_input", "user", None).await;
        let helper = add_run(
            &pool,
            &fx,
            &helper_thread,
            &bot2,
            "running",
            "helper",
            Some(&source_msg),
        )
        .await;
        let lease = add_lease(&pool, &running, &bot1, &computer, 7).await;

        // The waiting run's open approval card + checkpoint.
        let effect_id = format!("effect-{}", nonce());
        sqlx::query(
            r#"INSERT INTO external_effects (id, "spaceId", "runId", kind, "idempotencyKey", status, request, "updatedAt")
               VALUES ($1, $2, $3, 'tool', $4, 'intended', '{}'::jsonb, now())"#,
        )
        .bind(&effect_id)
        .bind(&fx.space)
        .bind(&waiting)
        .bind(format!("idem-{effect_id}"))
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            r#"INSERT INTO external_effects (id, "spaceId", "runId", kind, "idempotencyKey", status, request, "updatedAt")
               VALUES ($1, $2, $3, 'runtime_checkpoint', $4, 'runtime_checkpoint', '{}'::jsonb, now())"#,
        )
        .bind(format!("ckpt-{effect_id}"))
        .bind(&fx.space)
        .bind(&waiting)
        .bind(format!("idem-ckpt-{effect_id}"))
        .execute(&pool)
        .await
        .unwrap();
        add_message(
            &pool,
            &fx,
            &thread,
            2,
            "bot",
            Some(&bot2),
            Some(&waiting),
            json!([{"kind":"ask","approvalEffectId":effect_id,"status":"pending"}]),
        )
        .await;

        // Transient events of the running run, plus keepers.
        add_event(
            &pool,
            &fx,
            &thread,
            &bot1,
            1,
            "thread.progress",
            json!({"text":"working"}),
            Some(&running),
        )
        .await;
        add_event(
            &pool,
            &fx,
            &thread,
            &bot1,
            2,
            "thread.meta",
            json!({"activity":{"thinking":true}}),
            Some(&running),
        )
        .await;
        add_event(
            &pool,
            &fx,
            &thread,
            &bot1,
            3,
            "thread.meta",
            json!({"unrelated":true}),
            Some(&running),
        )
        .await;

        let fake = Arc::new(FakeSupervisor::new());
        let supervisor: Arc<dyn ComputerSupervisor> = fake.clone();
        let (storage, _root) = temp_storage("archive");
        let app = mount(
            &pool,
            supervisor,
            storage,
            vec![("tok-owner", actor(&fx.user, &fx.space))],
        );
        let (status, body) = post(
            &app,
            "tok-owner",
            &fx.space,
            "/rpc/groups/archive",
            group_body(&group),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["json"]["ok"], true, "{body}");

        for run in [&queued, &running, &waiting, &helper] {
            assert_eq!(run_status(&pool, run).await, "cancelled", "{run}");
            assert_eq!(mirror_status(&pool, run).await, "cancelled", "{run}");
            assert_eq!(
                count_where(
                    &pool,
                    "SELECT count(*) FROM rakazo_jobs WHERE key = $1",
                    &format!("run:{run}"),
                )
                .await,
                0,
                "job row for {run}"
            );
        }
        assert_eq!(run_status(&pool, &outsider).await, "running");
        assert_eq!(mirror_status(&pool, &outsider).await, "running");

        // Group archived and unpinned.
        let (archived_at, pinned): (Option<String>, bool) = sqlx::query_as(
            r#"SELECT "archivedAt"::text, pinned FROM chat_groups WHERE id = $1"#,
        )
        .bind(&group)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert!(archived_at.is_some());
        assert!(!pinned);

        // Lease expired to the epoch, fence kept.
        let (expires, fence): (String, i32) = sqlx::query_as(
            r#"SELECT "expiresAt"::text, fence FROM computer_execution_leases WHERE id = $1"#,
        )
        .bind(&lease)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert!(expires.starts_with("1970-01-01"), "{expires}");
        assert_eq!(fence, 7);

        // Supervisor saw cancel + release for the running run.
        let calls = fake.calls();
        assert!(
            calls.iter().any(|c| c.contains(&format!("cancel-run-work:{bot1}"))
                && c.contains(&running)),
            "{calls:?}"
        );
        assert!(
            calls
                .iter()
                .any(|c| c.contains("release-screen") && c.contains(&running)),
            "{calls:?}"
        );

        // Transient events gone, the unrelated meta kept.
        assert_eq!(
            count_where(
                &pool,
                "SELECT count(*) FROM events WHERE \"runId\" = $1 AND type = 'thread.progress'",
                &running,
            )
            .await,
            0
        );
        assert_eq!(
            count_where(
                &pool,
                "SELECT count(*) FROM events WHERE \"runId\" = $1 AND payload = '{\"activity\":{\"thinking\":true}}'::jsonb",
                &running,
            )
            .await,
            0
        );
        assert_eq!(
            count_where(
                &pool,
                "SELECT count(*) FROM events WHERE \"runId\" = $1 AND payload = '{\"unrelated\":true}'::jsonb",
                &running,
            )
            .await,
            1
        );

        // Approval denied, checkpoint gone.
        let effect_status: String = sqlx::query_scalar(
            r#"SELECT status FROM external_effects WHERE id = $1"#,
        )
        .bind(&effect_id)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_ne!(effect_status, "intended", "{effect_status}");
        assert_eq!(
            count_where(
                &pool,
                "SELECT count(*) FROM external_effects WHERE \"runId\" = $1 AND kind = 'runtime_checkpoint'",
                &waiting,
            )
            .await,
            0
        );
    })
    .await;
}

/// Plan test 2 (A2): archiving an already-archived group
/// resumes the teardown when a cancelled run still holds
/// a live lease (stopped again, lease expired), and
/// answers 404 once no lease is left.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_archive_again_resumes_then_404() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = base(&pool, "again").await;
        let computer = add_computer(&pool, &fx, "again", &fx.user).await;
        let bot1 = add_bot(&pool, &fx, "g1", Some(&computer), false).await;
        let bot2 = add_bot(&pool, &fx, "g2", None, false).await;
        let (group, thread) =
            add_group(&pool, &fx, "again", &[bot1.clone(), bot2], true).await;
        let cancelled = add_run(&pool, &fx, &thread, &bot1, "cancelled", "user", None).await;
        let lease = add_lease(&pool, &cancelled, &bot1, &computer, 3).await;

        let fake = Arc::new(FakeSupervisor::new());
        let supervisor: Arc<dyn ComputerSupervisor> = fake.clone();
        let (storage, _root) = temp_storage("again");
        let app = mount(
            &pool,
            supervisor,
            storage,
            vec![("tok-owner", actor(&fx.user, &fx.space))],
        );

        let (status, body) = post(
            &app,
            "tok-owner",
            &fx.space,
            "/rpc/groups/archive",
            group_body(&group),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let calls = fake.calls();
        assert!(
            calls
                .iter()
                .any(|c| c.contains("cancel-run-work") && c.contains(&cancelled)),
            "{calls:?}"
        );
        assert_eq!(
            count_where(
                &pool,
                "SELECT count(*) FROM rakazo_jobs WHERE key = $1",
                &format!("run:{cancelled}"),
            )
            .await,
            0
        );
        let expires: String =
            sqlx::query_scalar(r#"SELECT "expiresAt"::text FROM computer_execution_leases WHERE id = $1"#)
                .bind(&lease)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert!(expires.starts_with("1970-01-01"), "{expires}");
        assert_eq!(run_status(&pool, &cancelled).await, "cancelled");

        // No live lease left: 404, nothing changes.
        let (status, body) = post(
            &app,
            "tok-owner",
            &fx.space,
            "/rpc/groups/archive",
            group_body(&group),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    })
    .await;
}

/// Plan tests 4 and 5 (A3, A4): restoring brings every
/// archived member bot back, all or nothing — over the
/// computer owner's limit nothing comes back and the
/// limit answer stands. The caller's own marked routines
/// go on with a wakeup job; another member's stay off;
/// a one-time routine stays off.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_restore_quota_and_routines() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = base(&pool, "restore").await;
        // The owner already counts one computer in use.
        let busy = add_computer(&pool, &fx, "busy", &fx.user).await;
        let _busy_bot = add_bot(&pool, &fx, "busy", Some(&busy), false).await;
        // The archived member bot's dedicated computer counts none.
        let dedicated = add_computer(&pool, &fx, "dedicated", &fx.user).await;
        let bot1 = add_bot(&pool, &fx, "r1", Some(&dedicated), true).await;
        let bot2 = add_bot(&pool, &fx, "r2", None, true).await;
        let (group, _thread) =
            add_group(&pool, &fx, "restore", &[bot1.clone(), bot2.clone()], true).await;

        let mine = add_routine(
            &pool,
            &fx,
            &bot1,
            &fx.user,
            &["0 9 * * *"],
            false,
            true,
            None,
        )
        .await;
        let theirs = add_routine(
            &pool,
            &fx,
            &bot1,
            &fx.other_user,
            &["0 9 * * *"],
            false,
            true,
            None,
        )
        .await;
        let once = add_routine(
            &pool,
            &fx,
            &bot2,
            &fx.user,
            &["@once"],
            false,
            true,
            None,
        )
        .await;

        let fake = Arc::new(FakeSupervisor::new());
        let supervisor: Arc<dyn ComputerSupervisor> = fake;
        let (storage, _root) = temp_storage("restore");
        let app = mount(
            &pool,
            supervisor,
            storage,
            vec![("tok-owner", actor(&fx.user, &fx.space))],
        );

        // Over the limit: 400 with the limit text, nothing restored.
        unsafe { std::env::set_var("SANDBOX_MAX_COMPUTERS_PER_USER", "1") };
        let (status, body) = post(
            &app,
            "tok-owner",
            &fx.space,
            "/rpc/groups/restore",
            group_body(&group),
        )
        .await;
        unsafe { std::env::remove_var("SANDBOX_MAX_COMPUTERS_PER_USER") };
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert!(
            body.to_string().contains("User computer limit (1) reached"),
            "{body}"
        );
        for bot in [&bot1, &bot2] {
            assert_eq!(
                count_where(
                    &pool,
                    "SELECT count(*) FROM bots WHERE id = $1 AND \"archivedAt\" IS NOT NULL",
                    bot,
                )
                .await,
                1,
                "{bot}"
            );
        }
        assert_eq!(
            count_where(
                &pool,
                "SELECT count(*) FROM chat_groups WHERE id = $1 AND \"archivedAt\" IS NOT NULL",
                &group,
            )
            .await,
            1
        );

        // Within no limit: everyone back, caller's routines on.
        let (status, body) = post(
            &app,
            "tok-owner",
            &fx.space,
            "/rpc/groups/restore",
            group_body(&group),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        for bot in [&bot1, &bot2] {
            assert_eq!(
                count_where(
                    &pool,
                    "SELECT count(*) FROM bots WHERE id = $1 AND \"archivedAt\" IS NULL",
                    bot,
                )
                .await,
                1,
                "{bot}"
            );
        }

        let (active, next_run, marked): (bool, Option<String>, bool) = sqlx::query_as(
            r#"SELECT active, "nextRunAt"::text, "resumeOnRestore" FROM routines WHERE id = $1"#,
        )
        .bind(&mine)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert!(active);
        assert!(next_run.is_some());
        assert!(!marked);
        assert_eq!(
            count_where(
                &pool,
                "SELECT count(*) FROM rakazo_jobs WHERE key = $1 AND task = 'routine.wakeup'",
                &format!("routine:{mine}"),
            )
            .await,
            1
        );

        let (active, marked): (bool, bool) = sqlx::query_as(
            r#"SELECT active, "resumeOnRestore" FROM routines WHERE id = $1"#,
        )
        .bind(&theirs)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert!(!active);
        assert!(marked);

        let (active, marked): (bool, bool) = sqlx::query_as(
            r#"SELECT active, "resumeOnRestore" FROM routines WHERE id = $1"#,
        )
        .bind(&once)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert!(!active);
        assert!(!marked);
    })
    .await;
}

/// Plan test 6 (R1-R3): removing a group leaves no row of
/// it or its thread anywhere — members, thread, messages,
/// events, both run tables, tasks, jobs, artifacts, pages
/// and the share secret — while another group with the
/// same bots stays complete and a routine that pointed
/// here keeps existing with a null thread.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_remove_leaves_no_rows() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = base(&pool, "remove").await;
        let computer = add_computer(&pool, &fx, "remove", &fx.user).await;
        let bot1 = add_bot(&pool, &fx, "x1", Some(&computer), false).await;
        let bot2 = add_bot(&pool, &fx, "x2", None, false).await;
        let (group, thread) =
            add_group(&pool, &fx, "remove", &[bot1.clone(), bot2.clone()], false).await;
        let (group2, thread2) =
            add_group(&pool, &fx, "keep", &[bot1.clone(), bot2.clone()], false).await;

        let active_run = add_run(&pool, &fx, &thread, &bot1, "running", "user", None).await;
        let done_run = add_run(&pool, &fx, &thread, &bot2, "succeeded", "user", None).await;
        let _lease = add_lease(&pool, &active_run, &bot1, &computer, 1).await;
        let source_msg = add_message(
            &pool,
            &fx,
            &thread,
            1,
            "user",
            None,
            None,
            json!([{"kind":"text","text":"hi"}]),
        )
        .await;
        add_event(
            &pool,
            &fx,
            &thread,
            &bot1,
            1,
            "thread.meta",
            json!({"unrelated":true}),
            None,
        )
        .await;

        // A helper run hanging from the group message.
        let helper_thread = format!("thread-helper-{}", nonce());
        sqlx::query(
            r#"INSERT INTO threads (id, "spaceId", "userId", "helperBotId", "createdAt")
               VALUES ($1, $2, $3, $4, now())"#,
        )
        .bind(&helper_thread)
        .bind(&fx.space)
        .bind(&fx.user)
        .bind(&bot2)
        .execute(&pool)
        .await
        .unwrap();
        let helper_run = add_run(
            &pool,
            &fx,
            &helper_thread,
            &bot2,
            "running",
            "helper",
            Some(&source_msg),
        )
        .await;

        // Artifact, page with share link + image, routine.
        sqlx::query(
            r#"INSERT INTO artifacts (id, "spaceId", "botId", "groupId", "userId", name, "mimeType", size, hash, "storageKey", "createdAt")
               VALUES ($1, $2, $3, $4, $5, 'f.txt', 'text/plain', 3, 'h', 'file-a', now())"#,
        )
        .bind(format!("artifact-{group}"))
        .bind(&fx.space)
        .bind(&bot1)
        .bind(&group)
        .bind(&fx.user)
        .execute(&pool)
        .await
        .unwrap();
        let secret = format!("secret-{group}");
        sqlx::query(
            r#"INSERT INTO secrets (id, "userId", "spaceId", kind, ciphertext)
               VALUES ($1, $2, $3, 'page-share', 'ct')"#,
        )
        .bind(&secret)
        .bind(&fx.user)
        .bind(&fx.space)
        .execute(&pool)
        .await
        .unwrap();
        let page = format!("page-{group}");
        sqlx::query(
            r#"INSERT INTO pages (id, "spaceId", "userId", "groupId", title, visibility, "shareTokenHash", "shareSecretId", "createdAt", "updatedAt")
               VALUES ($1, $2, $3, $4, 'Doc', 'public', 'tokhash', $5, now(), now())"#,
        )
        .bind(&page)
        .bind(&fx.space)
        .bind(&fx.user)
        .bind(&group)
        .bind(&secret)
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            r#"INSERT INTO page_images (id, "pageId", "spaceId", hash, "mimeType", width, height, size, "storageKey", "createdAt")
               VALUES ($1, $2, $3, 'ih', 'image/png', 1, 1, 3, 'pageimg-a', now())"#,
        )
        .bind(format!("pageimg-{group}"))
        .bind(&page)
        .bind(&fx.space)
        .execute(&pool)
        .await
        .unwrap();
        let routine = add_routine(
            &pool,
            &fx,
            &bot1,
            &fx.user,
            &["0 9 * * *"],
            true,
            false,
            Some(&thread),
        )
        .await;

        let fake = Arc::new(FakeSupervisor::new());
        let supervisor: Arc<dyn ComputerSupervisor> = fake;
        let (storage, _root) = temp_storage("remove");
        let app = mount(
            &pool,
            supervisor,
            storage,
            vec![("tok-owner", actor(&fx.user, &fx.space))],
        );
        let (status, body) = post(
            &app,
            "tok-owner",
            &fx.space,
            "/rpc/groups/remove",
            group_body(&group),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");

        assert_eq!(
            count_where(
                &pool,
                "SELECT count(*) FROM chat_group_members WHERE \"groupId\" = $1",
                &group,
            )
            .await,
            0
        );
        assert_eq!(
            count_where(&pool, "SELECT count(*) FROM threads WHERE id = $1", &thread).await,
            0
        );
        assert_eq!(
            count_where(
                &pool,
                "SELECT count(*) FROM messages WHERE \"threadId\" = $1",
                &thread,
            )
            .await,
            0
        );
        assert_eq!(
            count_where(
                &pool,
                "SELECT count(*) FROM events WHERE \"threadId\" = $1",
                &thread,
            )
            .await,
            0
        );
        assert_eq!(
            count_where(
                &pool,
                "SELECT count(*) FROM runs WHERE \"threadId\" = $1",
                &thread,
            )
            .await,
            0
        );
        assert_eq!(
            count_where(
                &pool,
                "SELECT count(*) FROM tasks WHERE \"threadId\" = $1",
                &thread,
            )
            .await,
            0
        );
        assert_eq!(
            count_where(
                &pool,
                "SELECT count(*) FROM rakazo_runs WHERE thread_id = $1",
                &thread,
            )
            .await,
            0
        );
        assert_eq!(
            count_where(
                &pool,
                "SELECT count(*) FROM rakazo_runs WHERE run_id = $1",
                &helper_run,
            )
            .await,
            0
        );
        for run in [&active_run, &done_run, &helper_run] {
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
        assert_eq!(
            count_where(
                &pool,
                "SELECT count(*) FROM artifacts WHERE \"groupId\" = $1",
                &group,
            )
            .await,
            0
        );
        assert_eq!(
            count_where(
                &pool,
                "SELECT count(*) FROM pages WHERE \"groupId\" = $1",
                &group,
            )
            .await,
            0
        );
        assert_eq!(
            count_where(&pool, "SELECT count(*) FROM secrets WHERE id = $1", &secret).await,
            0
        );

        // The other group is complete; the routine lives on.
        assert_eq!(
            count_where(
                &pool,
                "SELECT count(*) FROM chat_group_members WHERE \"groupId\" = $1",
                &group2,
            )
            .await,
            2
        );
        assert_eq!(
            count_where(&pool, "SELECT count(*) FROM threads WHERE id = $1", &thread2).await,
            1
        );
        assert_eq!(
            count_where(
                &pool,
                "SELECT count(*) FROM routines WHERE id = $1 AND \"threadId\" IS NULL",
                &routine,
            )
            .await,
            1
        );
    })
    .await;
}

/// Plan test 7 (R2, R4): removing a group with an artifact
/// file, a page image and a share link deletes the files
/// from disk and the link's rows — even when the
/// supervisor teardown fails, the answer is still ok.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_remove_files_survive_supervisor_failure() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = base(&pool, "files").await;
        let computer = add_computer(&pool, &fx, "files", &fx.user).await;
        let bot1 = add_bot(&pool, &fx, "f1", Some(&computer), false).await;
        let bot2 = add_bot(&pool, &fx, "f2", None, false).await;
        let (group, thread) =
            add_group(&pool, &fx, "files", &[bot1.clone(), bot2], false).await;
        let running = add_run(&pool, &fx, &thread, &bot1, "running", "user", None).await;
        let _lease = add_lease(&pool, &running, &bot1, &computer, 1).await;

        sqlx::query(
            r#"INSERT INTO artifacts (id, "spaceId", "botId", "groupId", "userId", name, "mimeType", size, hash, "storageKey", "createdAt")
               VALUES ($1, $2, $3, $4, $5, 'f.txt', 'text/plain', 3, 'h', 'file-b', now())"#,
        )
        .bind(format!("artifact-{group}"))
        .bind(&fx.space)
        .bind(&bot1)
        .bind(&group)
        .bind(&fx.user)
        .execute(&pool)
        .await
        .unwrap();
        let secret = format!("secret-{group}");
        sqlx::query(
            r#"INSERT INTO secrets (id, "userId", "spaceId", kind, ciphertext)
               VALUES ($1, $2, $3, 'page-share', 'ct')"#,
        )
        .bind(&secret)
        .bind(&fx.user)
        .bind(&fx.space)
        .execute(&pool)
        .await
        .unwrap();
        let page = format!("page-{group}");
        sqlx::query(
            r#"INSERT INTO pages (id, "spaceId", "userId", "groupId", title, visibility, "shareTokenHash", "shareSecretId", "createdAt", "updatedAt")
               VALUES ($1, $2, $3, $4, 'Doc', 'public', 'tokhash', $5, now(), now())"#,
        )
        .bind(&page)
        .bind(&fx.space)
        .bind(&fx.user)
        .bind(&group)
        .bind(&secret)
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            r#"INSERT INTO page_images (id, "pageId", "spaceId", hash, "mimeType", width, height, size, "storageKey", "createdAt")
               VALUES ($1, $2, $3, 'ih', 'image/png', 1, 1, 3, 'pageimg-b', now())"#,
        )
        .bind(format!("pageimg-{group}"))
        .bind(&page)
        .bind(&fx.space)
        .execute(&pool)
        .await
        .unwrap();

        let (storage, root) = temp_storage("files");
        let dir = root.join("artifacts").join(&fx.space);
        std::fs::create_dir_all(&dir).unwrap();
        let artifact_file = dir.join("file-b");
        let image_file = dir.join("pageimg-b");
        std::fs::write(&artifact_file, b"bytes").unwrap();
        std::fs::write(&image_file, b"img").unwrap();

        let supervisor: Arc<dyn ComputerSupervisor> = Arc::new(FailingSupervisor {
            inner: FakeSupervisor::new(),
        });
        let app = mount(
            &pool,
            supervisor,
            storage,
            vec![("tok-owner", actor(&fx.user, &fx.space))],
        );
        let (status, body) = post(
            &app,
            "tok-owner",
            &fx.space,
            "/rpc/groups/remove",
            group_body(&group),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["json"]["ok"], true, "{body}");
        assert!(!artifact_file.exists());
        assert!(!image_file.exists());
        // The share link's page and secret are gone, so the
        // link can no longer resolve.
        assert_eq!(
            count_where(
                &pool,
                "SELECT count(*) FROM pages WHERE \"shareTokenHash\" = 'tokhash'",
                &page,
            )
            .await,
            0
        );
        assert_eq!(
            count_where(&pool, "SELECT count(*) FROM secrets WHERE id = $1", &secret).await,
            0
        );
    })
    .await;
}

/// Plan test 8 (Access): another space's member and a
/// signed-out caller get 404 and 401 with nothing changed;
/// any member of the space may archive.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_group_access_scope() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = base(&pool, "access").await;
        let bot1 = add_bot(&pool, &fx, "s1", None, false).await;
        let bot2 = add_bot(&pool, &fx, "s2", None, false).await;
        let (group, _thread) =
            add_group(&pool, &fx, "access", &[bot1, bot2], false).await;

        let fake = Arc::new(FakeSupervisor::new());
        let supervisor: Arc<dyn ComputerSupervisor> = fake;
        let (storage, _root) = temp_storage("access");
        let app = mount(
            &pool,
            supervisor,
            storage,
            vec![
                ("tok-member", actor(&fx.other_user, &fx.space)),
                (
                    "tok-outsider",
                    actor(&fx.other_user, "space-elsewhere"),
                ),
            ],
        );

        for path in ["/rpc/groups/archive", "/rpc/groups/remove"] {
            let (status, _body) = post(
                &app,
                "tok-outsider",
                "space-elsewhere",
                path,
                group_body(&group),
            )
            .await;
            assert_eq!(status, StatusCode::NOT_FOUND, "{path}");
            let (status, _body) = post(
                &app,
                "bogus-token",
                &fx.space,
                path,
                group_body(&group),
            )
            .await;
            assert_eq!(status, StatusCode::UNAUTHORIZED, "{path}");
        }
        assert_eq!(
            count_where(
                &pool,
                "SELECT count(*) FROM chat_groups WHERE id = $1 AND \"archivedAt\" IS NULL",
                &group,
            )
            .await,
            1
        );

        // A plain member of the space archives fine.
        let (status, body) = post(
            &app,
            "tok-member",
            &fx.space,
            "/rpc/groups/archive",
            group_body(&group),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
    })
    .await;
}
