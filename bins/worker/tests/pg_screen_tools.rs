//! TOOL-18 screen tools over PostgreSQL with a fake
//! sandbox provider: offering gates, observe and the
//! unchanged-picture guard, person control, teaching,
//! the payment count, open_path URL rules, takeover,
//! and lease contention between runs. All `#[ignore]`d:
//! run with `TEST_DATABASE_URL` set and
//! `--ignored --test-threads=1`.

use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use serde_json::{Value, json};
use sqlx::PgPool;

use rakazo_adapters::types::AbortSignal;
use rakazo_computers::home::{HomeStore, LocalHomeStore};
use rakazo_computers::provider_core::ProviderCore;
use rakazo_computers::router::RoutedProvider;
use rakazo_computers::start::{AllowAllLimits, ComputerDeps};
use rakazo_computers::stub_provider::StubProvider;
use rakazo_db::approval_settings::{
    AutoReviewPreference, AutoReviewUpdate, MemberScope, save_preference,
};
use rakazo_db::artifact_files::ArtifactFiles;
use rakazo_db::queue::PgJobQueue;
use rakazo_worker::run_store::RunStore;
use rakazo_worker::run_tools::context::{
    RunLease, RunScope, RunSource, RunToolContext, RunToolScope, ToolDeps,
};
use rakazo_worker::run_tools::execute::RunToolExecutor;
use rakazo_worker::run_tools::gate::decide::PersonGate;
use rakazo_worker::run_tools::occurrence::{Occurrences, effect_key};
use rakazo_worker::run_tools::registry::{Registry, ToolRegistrar};
use rakazo_worker::run_tools::reply::{Finish, ToolCall};
use rakazo_worker::run_tools::screen::PaymentCheck;
use rakazo_worker::run_tools::{register_areas, screen};

#[path = "../../api/src/pg_test_schema.rs"]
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

struct Fx {
    org: String,
    user: String,
    space: String,
    bot1: String,
    thread1: String,
    team: String,
    dedicated: String,
    task: String,
    run_id: String,
    run2_id: String,
    attempt_id: String,
    home_root: PathBuf,
    artifacts_root: PathBuf,
}

async fn seed(pool: &PgPool, tag: &str) -> Fx {
    let run = nonce();
    let fx = Fx {
        org: format!("org_{tag}_{run}"),
        user: format!("user_{tag}_{run}"),
        space: format!("space_{tag}_{run}"),
        bot1: format!("bot_{tag}_{run}"),
        thread1: format!("thread_{tag}_{run}"),
        team: format!("computer_team_{tag}_{run}"),
        dedicated: format!("computer_ded_{tag}_{run}"),
        task: format!("task_{tag}_{run}"),
        run_id: format!("run_{tag}_{run}"),
        run2_id: format!("run2_{tag}_{run}"),
        attempt_id: format!("attempt_{tag}_{run}"),
        home_root: std::env::temp_dir().join(format!("rakazo-st-home-{tag}-{run}")),
        artifacts_root: std::env::temp_dir().join(format!("rakazo-st-art-{tag}-{run}")),
    };
    let team_home = format!("team-{}", fx.space);
    sqlx::query(
        r#"INSERT INTO "organization" (id, slug, name, "createdAt") VALUES ($1, $1, $1, now())"#,
    )
    .bind(&fx.org)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        r#"INSERT INTO "user" (id, email, name, "createdAt", "updatedAt") VALUES ($1, $2, $1, now(), now())"#,
    )
    .bind(&fx.user)
    .bind(format!("{}@example.test", fx.user))
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(r#"INSERT INTO spaces (id, "organizationId", name) VALUES ($1, $2, 'S')"#)
        .bind(&fx.space)
        .bind(&fx.org)
        .execute(pool)
        .await
        .unwrap();
    sqlx::query(
        r#"INSERT INTO "member" (id, "organizationId", "userId", role, "createdAt") VALUES ($1, $2, $3, 'owner', now())"#,
    )
    .bind(format!("member_{}", fx.user))
    .bind(&fx.org)
    .bind(&fx.user)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        r#"INSERT INTO space_members (id, "spaceId", "organizationId", "userId", "createdAt") VALUES ($1, $2, $3, $4, now())"#,
    )
    .bind(format!("sm_{}", fx.user))
    .bind(&fx.space)
    .bind(&fx.org)
    .bind(&fx.user)
    .execute(pool)
    .await
    .unwrap();
    for (id, scope, home_key) in [
        (&fx.team, "team", &team_home),
        (&fx.dedicated, "dedicated", &fx.bot1),
    ] {
        sqlx::query(
            r#"INSERT INTO computers (id, "spaceId", "userId", scope, "scopeKey", "homeKey", kind, state,
               "homeRevision", "createdAt", "updatedAt")
               VALUES ($1, $2, $3, $4, $5, $5, 'fake', 'stopped', 'rev1', now(), now())"#,
        )
        .bind(id)
        .bind(&fx.space)
        .bind(&fx.user)
        .bind(scope)
        .bind(home_key)
        .execute(pool)
        .await
        .unwrap();
    }
    sqlx::query(
        r#"INSERT INTO bots (id, "spaceId", "userId", name, color, "conversationMode", "computerId", "createdAt", "updatedAt")
           VALUES ($1, $2, $3, 'B', 'blue', 'shared', $4, now(), now())"#,
    )
    .bind(&fx.bot1)
    .bind(&fx.space)
    .bind(&fx.user)
    .bind(&fx.team)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        r#"INSERT INTO threads (id, "spaceId", "userId", "botId", "createdAt") VALUES ($1, $2, $3, $4, now())"#,
    )
    .bind(&fx.thread1)
    .bind(&fx.space)
    .bind(&fx.user)
    .bind(&fx.bot1)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        r#"INSERT INTO tasks (id, "spaceId", "botId", "threadId", "userId", prompt, status, "createdAt", "updatedAt") VALUES ($1, $2, $3, $4, $5, 'work', 'running', now(), now())"#,
    )
    .bind(&fx.task)
    .bind(&fx.space)
    .bind(&fx.bot1)
    .bind(&fx.thread1)
    .bind(&fx.user)
    .execute(pool)
    .await
    .unwrap();
    for run_id in [&fx.run_id, &fx.run2_id] {
        sqlx::query(
            r#"INSERT INTO runs (id, "spaceId", "botId", "threadId", "taskId", "userId", status, trigger, "leaseOwner", "leaseFence", "leaseExpiresAt", "createdAt", "updatedAt")
               VALUES ($1, $2, $3, $4, $5, $6, 'running', 'user', 'worker-test', 7, now() + interval '1 hour', now(), now())"#,
        )
        .bind(run_id)
        .bind(&fx.space)
        .bind(&fx.bot1)
        .bind(&fx.thread1)
        .bind(&fx.task)
        .bind(&fx.user)
        .execute(pool)
        .await
        .unwrap();
        sqlx::query(
            r#"INSERT INTO rakazo_runs (run_id, bot_id, thread_id, prompt, status, status_history, task_id, space_id, user_id, created_at, updated_at, trigger) VALUES ($1, $2, $3, 'work', 'running', '["running"]'::jsonb, $4, $5, $6, now(), now(), 'user')"#,
        )
        .bind(run_id)
        .bind(&fx.bot1)
        .bind(&fx.thread1)
        .bind(&fx.task)
        .bind(&fx.space)
        .bind(&fx.user)
        .execute(pool)
        .await
        .unwrap();
    }
    sqlx::query(
        r#"INSERT INTO attempts (id, "runId", fence, status, "startedAt") VALUES ($1, $2, 7, 'running', now())"#,
    )
    .bind(&fx.attempt_id)
    .bind(&fx.run_id)
    .execute(pool)
    .await
    .unwrap();
    fx
}

#[derive(Clone)]
struct Knobs {
    run_id: String,
    graphical: bool,
    in_computer: bool,
}

fn knobs(fx: &Fx) -> Knobs {
    Knobs {
        run_id: fx.run_id.clone(),
        graphical: true,
        in_computer: false,
    }
}

fn scope(fx: &Fx, knobs: &Knobs) -> RunToolScope {
    RunToolScope {
        run: RunScope {
            run_id: knobs.run_id.clone(),
            task_id: Some(fx.task.clone()),
            attempt_id: Some(fx.attempt_id.clone()),
            space_id: fx.space.clone(),
            organization_id: fx.org.clone(),
            bot_id: fx.bot1.clone(),
            bot_name: "B".to_owned(),
            bot_owner_id: fx.user.clone(),
            user_id: fx.user.clone(),
            thread_id: fx.thread1.clone(),
            group_id: None,
            private_member_id: None,
            trigger: "user".to_owned(),
            routine_id: None,
            source_message_id: None,
            client_nonce: None,
            timezone: None,
        },
        source: RunSource::OwnerStarted,
        lease: Some(RunLease {
            owner: "worker-test".to_owned(),
            fence: 7,
            copy_fence: 1,
        }),
        disabled_tools: HashSet::new(),
        canonical: true,
        user_computer_owner: None,
        user_computer: Default::default(),
        user_computer_connected: false,
        phone_app_usage: false,
        owner_computer_routine: false,
        user_computer_shell: false,
        user_computer_screen: false,
        media_images_enabled: false,
        media_video_enabled: false,
        has_teammates: false,
        agent_connections_enabled: false,
        payment_wallet_connected: false,
        has_groups: false,
        group_reply_optional: false,
        cloud_agent_configured: false,
        cloud_agent_cleanup: false,
        phone_read_enabled: false,
        phone_place_enabled: false,
        computer_off: false,
        model_sees_images: true,
        graphical_tools_allowed: knobs.graphical,
        in_computer_mode: knobs.in_computer,
        page_browser_allowed: false,
        team_chat_broadcast: false,
        team_chat_links: false,
        team_chat_delete: false,
        email_inbox: false, email_send: false, email_claim: false,
    }
}

struct TestPayment {
    refusal: Option<String>,
    calls: Arc<Mutex<usize>>,
}

#[async_trait::async_trait]
impl PaymentCheck for TestPayment {
    async fn count_payment(&self, _ctx: &RunToolContext, _call: &ToolCall) -> Option<String> {
        *self.calls.lock().unwrap() += 1;
        self.refusal.clone()
    }
}

async fn make_executor(
    pool: &PgPool,
    fx: &Fx,
    knobs: &Knobs,
    stub: Arc<StubProvider>,
    payment: Option<Arc<dyn PaymentCheck>>,
) -> (Arc<RunToolExecutor>, Arc<RunToolContext>) {
    let mut tx = pool.begin().await.unwrap();
    save_preference(
        &mut tx,
        &MemberScope {
            user_id: &fx.user,
            space_id: &fx.space,
        },
        AutoReviewUpdate {
            enabled: None,
            skip_approvals: Some(true),
        },
        AutoReviewPreference {
            enabled: true,
            skip_approvals: false,
        },
        None,
        None,
    )
    .await
    .unwrap();
    tx.commit().await.unwrap();
    let provider = Arc::new(RoutedProvider::from(ProviderCore::Stub(stub)));
    let home: Arc<dyn HomeStore> = Arc::new(LocalHomeStore::new(fx.home_root.clone()));
    let lifecycle = Arc::new(ComputerDeps {
        pool: pool.clone(),
        sandbox: provider,
        home,
        limits: Arc::new(AllowAllLimits),
        jobs: Arc::new(PgJobQueue::new(pool.clone())),
        ring: None,
    });
    let mut deps = ToolDeps::from_pool(pool.clone(), None).with_computer_lifecycle(Some(lifecycle));
    deps.files = ArtifactFiles::new(fx.artifacts_root.clone());
    if let Some(payment) = payment {
        deps.payment_gate = payment;
    }
    let mut registrar = ToolRegistrar::default();
    register_areas(&mut registrar, &deps);
    let ctx = Arc::new(RunToolContext::new(
        deps,
        scope(fx, knobs),
        AbortSignal::new(),
        Default::default(),
    ));
    let registry = Registry::build(registrar, Arc::clone(&ctx))
        .await
        .expect("registry builds");
    ctx.set_offered(registry.offered.clone());
    let executor = Arc::new(RunToolExecutor::new(
        Arc::clone(&ctx),
        Arc::new(registry),
        Arc::new(Occurrences::new()),
        Arc::new(PersonGate::new(None)),
    ));
    (executor, ctx)
}

fn call(name: &str, args: Value) -> ToolCall {
    ToolCall {
        name: name.to_owned(),
        args,
        execution_id: format!("exec-{}", nonce()),
        effect_id: None,
        effect_key: String::new(),
        observer: None,
        previously_started: false,
    }
}

fn batches(stub: &StubProvider) -> usize {
    stub.act_batches.lock().unwrap().len()
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn offering_follows_graphical_and_mode() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "offer").await;
        let stub = Arc::new(StubProvider::new("fake"));
        // No graphical tools: screen tools hidden, both modes hidden.
        let mut off = knobs(&fx);
        off.graphical = false;
        let (_e, ctx) = make_executor(&pool, &fx, &off, stub.clone(), None).await;
        for name in [
            "computer_observe",
            "computer_act",
            "open_path",
            "launch_app",
            "request_takeover",
            "enter_computer_mode",
            "leave_computer_mode",
        ] {
            assert!(!ctx.is_offered(name), "{name} offered without graphical");
        }
        // Main mode: enter offered, leave hidden.
        let (_e, ctx) = make_executor(&pool, &fx, &knobs(&fx), stub.clone(), None).await;
        for name in [
            "computer_observe",
            "computer_act",
            "open_path",
            "launch_app",
            "request_takeover",
            "enter_computer_mode",
        ] {
            assert!(ctx.is_offered(name), "{name} not offered");
        }
        assert!(!ctx.is_offered("leave_computer_mode"));
        // Computer mode: the reverse.
        let mut inside = knobs(&fx);
        inside.in_computer = true;
        let (_e, ctx) = make_executor(&pool, &fx, &inside, stub.clone(), None).await;
        assert!(ctx.is_offered("leave_computer_mode"));
        assert!(!ctx.is_offered("enter_computer_mode"));
        // The transition tools answer with the goal/summary.
        let reply = screen::mode::enter_computer_mode(
            ctx.clone(),
            call("enter_computer_mode", json!({ "goal": "book the flight" })),
        )
        .await
        .unwrap();
        assert_eq!(reply.value, json!("book the flight"));
        assert_eq!(reply.stored, Some(json!({})));
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires TEST_DATABASE_URL"]
async fn observe_keeps_picture_then_omits_unchanged() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "observe").await;
        let stub = Arc::new(StubProvider::new("fake"));
        let (_e, ctx) = make_executor(&pool, &fx, &knobs(&fx), stub.clone(), None).await;
        let first = screen::observe::computer_observe(
            ctx.clone(),
            call("computer_observe", json!({})),
        )
        .await
        .unwrap();
        assert_eq!(first.images.len(), 1);
        let text = first.value.as_str().unwrap();
        assert!(text.starts_with("computer observed\n"), "{text}");
        assert_eq!(first.stored.as_ref().unwrap()["width"], json!(1));
        // The picture is kept as a step screenshot.
        let kept: i64 = sqlx::query_scalar(
            r#"SELECT count(*) FROM artifacts WHERE "spaceId" = $1 AND "mimeType" LIKE 'image/png;profile=step-screenshot'"#,
        )
        .bind(&fx.space)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(kept, 1);
        let second = screen::observe::computer_observe(
            ctx.clone(),
            call("computer_observe", json!({})),
        )
        .await
        .unwrap();
        assert_eq!(second.images.len(), 0);
        let text = second.value.as_str().unwrap();
        assert!(text.contains("(screen unchanged)"), "{text}");
        assert!(text.contains("previous screenshot remains valid"), "{text}");
        assert_eq!(*stub.observe_calls.lock().unwrap(), 2);
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires TEST_DATABASE_URL"]
async fn act_batches_limits_and_unchanged_streak() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "streak").await;
        let stub = Arc::new(StubProvider::new("fake"));
        let (executor, _ctx) = make_executor(&pool, &fx, &knobs(&fx), stub.clone(), None).await;
        let scroll = json!([{ "kind": "scroll", "direction": "down", "amount": 3 }]);
        // 25 actions: refused before anything runs.
        let many: Vec<Value> = (0..25)
            .map(|_| json!({"kind": "click", "x": 1, "y": 1}))
            .collect();
        let out = executor
            .execute(call("computer_act", json!({ "actions": many })))
            .await
            .unwrap();
        let error = out.value["error"].as_str().unwrap_or_default();
        assert!(
            error.contains("accepts at most 24 actions but got 25"),
            "{error}"
        );
        assert_eq!(batches(&stub), 0);
        // Observe, then three identical scrolls run; the
        // third response carries the loop guidance.
        executor
            .execute(call("computer_observe", json!({})))
            .await
            .unwrap();
        for index in 0..3 {
            let out = executor
                .execute(call("computer_act", json!({ "actions": scroll.clone() })))
                .await
                .unwrap();
            let text = out.value.as_str().unwrap_or_default();
            assert!(
                text.contains("completed 1 computer action"),
                "call {index}: {text}"
            );
            if index == 2 {
                assert!(text.contains("Stop repeating it"), "{text}");
            }
        }
        assert_eq!(batches(&stub), 3);
        // The fourth identical batch is refused without
        // reaching the provider.
        let out = executor
            .execute(call("computer_act", json!({ "actions": scroll.clone() })))
            .await
            .unwrap();
        let text = out.value.as_str().unwrap_or_default();
        assert!(
            text.starts_with("The same visual action left the screen unchanged 3 times"),
            "{text}"
        );
        assert_eq!(batches(&stub), 3);
        // Typing escapes the guard and runs.
        let out = executor
            .execute(call(
                "computer_act",
                json!({ "actions": [{ "kind": "type", "text": "hello" }] }),
            ))
            .await
            .unwrap();
        let text = out.value.as_str().unwrap_or_default();
        assert!(text.contains("completed 1 computer action"), "{text}");
        assert_eq!(batches(&stub), 4);
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires TEST_DATABASE_URL"]
async fn person_hands_back_owes_a_fresh_look() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "handback").await;
        let stub = Arc::new(StubProvider::new("fake"));
        let (executor, _ctx) = make_executor(&pool, &fx, &knobs(&fx), stub.clone(), None).await;
        executor
            .execute(call("computer_observe", json!({})))
            .await
            .unwrap();
        // The person uses the screen between the bot's calls.
        sqlx::query(r#"UPDATE computers SET "controlFence" = "controlFence" + 1 WHERE id = $1"#)
            .bind(&fx.team)
            .execute(&pool)
            .await
            .unwrap();
        let out = executor
            .execute(call(
                "computer_act",
                json!({ "actions": [{ "kind": "scroll", "direction": "down" }] }),
            ))
            .await
            .unwrap();
        assert_eq!(
            out.value["error"],
            json!("A person used the screen and handed it back, so this was not performed. Take a fresh screenshot before continuing."),
            "{}",
            out.value
        );
        assert_eq!(batches(&stub), 0);
        // A fresh look clears the debt; the next act runs.
        executor
            .execute(call("computer_observe", json!({})))
            .await
            .unwrap();
        let out = executor
            .execute(call(
                "computer_act",
                json!({ "actions": [{ "kind": "scroll", "direction": "down" }] }),
            ))
            .await
            .unwrap();
        assert!(out.value.as_str().unwrap_or_default().contains("completed 1 computer action"));
        assert_eq!(batches(&stub), 1);
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires TEST_DATABASE_URL"]
async fn teaching_blocks_the_screen() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "teach").await;
        sqlx::query(
            r#"INSERT INTO taught_skills (id, "spaceId", "botId", "userId", goal, status, "updatedAt")
               VALUES ($1, $2, $3, $4, 'teach it', 'recording', now())"#,
        )
        .bind(format!("skill_{}", fx.bot1))
        .bind(&fx.space)
        .bind(&fx.bot1)
        .bind(&fx.user)
        .execute(&pool)
        .await
        .unwrap();
        let stub = Arc::new(StubProvider::new("fake"));
        let (_e, ctx) = make_executor(&pool, &fx, &knobs(&fx), stub.clone(), None).await;
        let reply = screen::observe::computer_observe(ctx, call("computer_observe", json!({})))
            .await
            .unwrap();
        assert_eq!(
            reply.value["error"],
            json!("Teaching is in progress. Stop teaching before using the computer.")
        );
        assert_eq!(*stub.observe_calls.lock().unwrap(), 0);
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires TEST_DATABASE_URL"]
async fn payment_is_counted_before_the_press() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "pay").await;
        let stub = Arc::new(StubProvider::new("fake"));
        let calls = Arc::new(Mutex::new(0usize));
        let payment: Arc<dyn PaymentCheck> = Arc::new(TestPayment {
            refusal: Some("A purchase needs the owner's approval first".to_owned()),
            calls: Arc::clone(&calls),
        });
        let (executor, _ctx) =
            make_executor(&pool, &fx, &knobs(&fx), stub.clone(), Some(payment)).await;
        let out = executor
            .execute(call(
                "computer_act",
                json!({ "actions": [{ "kind": "click", "x": 10, "y": 10 }] }),
            ))
            .await
            .unwrap();
        assert_eq!(
            out.value["error"],
            json!("A purchase needs the owner's approval first"),
            "{}",
            out.value
        );
        assert_eq!(*calls.lock().unwrap(), 1);
        assert_eq!(batches(&stub), 0, "the press ran despite the refusal");
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires TEST_DATABASE_URL"]
async fn open_path_url_rules() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "open").await;
        let stub = Arc::new(StubProvider::new("fake"));
        let (executor, _ctx) = make_executor(&pool, &fx, &knobs(&fx), stub.clone(), None).await;
        for (path, expected) in [
            (
                "https://example.com/page",
                "https://example.com/page".to_owned(),
            ),
            ("HTTP://EXAMPLE.COM/x", "HTTP://EXAMPLE.COM/x".to_owned()),
            ("notes/a.txt", format!("bots/{}/notes/a.txt", fx.bot1)),
            (
                "file:///etc/passwd",
                format!("bots/{}/file:/etc/passwd", fx.bot1),
            ),
            (
                "javascript:alert(1)",
                format!("bots/{}/javascript:alert(1)", fx.bot1),
            ),
        ] {
            let before = batches(&stub);
            let out = executor
                .execute(call("open_path", json!({ "path": path })))
                .await
                .unwrap();
            assert!(out.value.as_str().is_some(), "{path}: {}", out.value);
            let recorded = stub.act_batches.lock().unwrap();
            assert_eq!(recorded.len(), before + 1, "{path}");
            let action = &recorded[before][0];
            assert_eq!(
                serde_json::to_value(action).unwrap()["path"],
                json!(expected),
                "{path}"
            );
        }
        // launch_app focuses with its URI.
        let out = executor
            .execute(call(
                "launch_app",
                json!({ "application": "firefox", "uri": "https://example.com" }),
            ))
            .await
            .unwrap();
        assert!(out.value.as_str().is_some(), "{}", out.value);
        let recorded = stub.act_batches.lock().unwrap();
        let action = &recorded[recorded.len() - 1][0];
        let value = serde_json::to_value(action).unwrap();
        assert_eq!(value["kind"], json!("focus"));
        assert_eq!(value["application"], json!("firefox"));
        assert_eq!(value["uri"], json!("https://example.com"));
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires TEST_DATABASE_URL"]
async fn takeover_holds_the_lease_and_posts_the_card() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "takeover").await;
        let stub = Arc::new(StubProvider::new("fake"));
        let (executor, ctx) = make_executor(&pool, &fx, &knobs(&fx), stub.clone(), None).await;
        let reply = screen::takeover::request_takeover(
            ctx.clone(),
            call(
                "request_takeover",
                json!({ "reason": "Please complete the sign-in" }),
            ),
        )
        .await
        .unwrap();
        assert_eq!(reply.finish, Finish::Pause);
        let info = rakazo_adapters::tools_executor::takeover_info_from_result(&reply.value)
            .expect("pause sentinel");
        assert_eq!(info.reason, "Please complete the sign-in");
        let store = RunStore::pg(pool.clone());
        let registry = store.get(&fx.run_id).await.unwrap().unwrap();
        let waited = screen::takeover::pause_for_takeover_event(
            &executor,
            &store,
            &fx.run_id,
            registry.fence,
            &info.reason,
        )
        .await
        .unwrap();
        assert!(waited);
        let status: String = sqlx::query_scalar("SELECT status FROM runs WHERE id = $1")
            .bind(&fx.run_id)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(status, "waiting_takeover");
        // The lease is held a day, not the ordinary expiry.
        let lease_live: bool = sqlx::query_scalar(
            r#"SELECT "expiresAt" > now() + interval '23 hours'
               FROM computer_execution_leases
               WHERE "computerId" = $1 AND "botId" = $2"#,
        )
        .bind(&fx.team)
        .bind(&fx.bot1)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert!(lease_live, "takeover lease not held a day");
        // The card posted for the person.
        let card: Option<String> = sqlx::query_scalar(
            r#"SELECT blocks::text FROM messages WHERE "threadId" = $1 AND role = 'bot'"#,
        )
        .bind(&fx.thread1)
        .fetch_optional(&pool)
        .await
        .unwrap();
        let card = card.unwrap_or_default();
        assert!(card.contains("Needs you"), "{card}");
        assert!(card.contains("Please complete the sign-in"), "{card}");
        // While held, the screen answers with the held text.
        let reply =
            screen::observe::computer_observe(ctx.clone(), call("computer_observe", json!({})))
                .await
                .unwrap();
        assert_eq!(
            reply.value["error"],
            json!("The user has the screen. File and shell tools still work.")
        );
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires TEST_DATABASE_URL"]
async fn worker_killed_mid_act_settles_uncertain() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "died").await;
        let stub = Arc::new(StubProvider::new("fake"));
        let args = json!({ "actions": [{ "kind": "click", "x": 5, "y": 5 }] });
        let (_digest, base) =
            effect_key(&fx.run_id, "computer_act", &args).unwrap();
        sqlx::query(
            r#"INSERT INTO external_effects (id, "spaceId", "runId", kind, "idempotencyKey", status, request, result, "updatedAt")
               VALUES ('effect_stale_act', $1, $2, 'computer_act', $3, 'executing', $4::jsonb, NULL, now())"#,
        )
        .bind(&fx.space)
        .bind(&fx.run_id)
        .bind(&base)
        .bind(args.to_string())
        .execute(&pool)
        .await
        .unwrap();
        let (executor, _ctx) = make_executor(&pool, &fx, &knobs(&fx), stub.clone(), None).await;
        let out = executor
            .execute(call("computer_act", args.clone()))
            .await
            .unwrap();
        assert_eq!(out.value["uncertain"], true, "{}", out.value);
        assert_eq!(batches(&stub), 0, "the press ran on a settled-uncertain call");
        let status: String =
            sqlx::query_scalar(r#"SELECT status FROM external_effects WHERE "idempotencyKey" = $1"#)
                .bind(&base)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(status, "uncertain");
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires TEST_DATABASE_URL"]
async fn two_runs_of_one_bot_wait_for_the_screen() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "contention").await;
        sqlx::query(r#"UPDATE bots SET "computerId" = $1 WHERE id = $2"#)
            .bind(&fx.dedicated)
            .bind(&fx.bot1)
            .execute(&pool)
            .await
            .unwrap();
        let stub = Arc::new(StubProvider::new("fake"));
        let (_e1, ctx1) = make_executor(&pool, &fx, &knobs(&fx), stub.clone(), None).await;
        screen::observe::computer_observe(ctx1.clone(), call("computer_observe", json!({})))
            .await
            .unwrap();
        assert!(ctx1.computer.as_ref().unwrap().started().is_some());
        let mut second = knobs(&fx);
        second.run_id = fx.run2_id.clone();
        let (executor2, _ctx2) = make_executor(&pool, &fx, &second, stub.clone(), None).await;
        let waiting = executor2.execute(call("computer_observe", json!({})));
        tokio::pin!(waiting);
        let timed_out =
            tokio::time::timeout(std::time::Duration::from_millis(900), &mut waiting).await;
        assert!(timed_out.is_err(), "second run took the screen while held");
        ctx1.computer.as_ref().unwrap().release().await;
        let out = tokio::time::timeout(std::time::Duration::from_secs(20), waiting)
            .await
            .expect("second run never got the screen");
        assert!(out.is_ok());
    })
    .await;
}
