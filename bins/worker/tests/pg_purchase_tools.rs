#![allow(clippy::too_many_arguments)]

//! BIL-17 acceptance (tool half): the purchase tools'
//! offers (B2), validation texts (B1), secret-free
//! results (V2), and the paused-space job hold (J2).

use std::collections::{BTreeSet, HashSet};
use std::sync::Arc;

use chrono::Utc;
use serde_json::{Value, json};
use sqlx::PgPool;
use sqlx::postgres::{PgConnectOptions, PgPoolOptions};
use tokio::sync::Mutex as TokioMutex;

use rakazo_adapters::types::{AbortSignal, BoxFuture};
use rakazo_core::payment_wallet::WalletProvider;
use rakazo_db::payment_wallets::{PaymentWalletService, WalletActor};
use rakazo_db::purchases::{PurchaseRun, PurchaseService};
use rakazo_db::queue::PgJobQueue;
use rakazo_db::secrets::SecretStore;
use rakazo_worker::dispatch::{HandlerOutcome, JobContext};
use rakazo_worker::jobs::purchase_poll::{PurchasePollDeps, purchase_poll_handler};
use rakazo_worker::queue::WorkerQueue;
use rakazo_worker::run_tools::context::{
    RunLease, RunScope, RunSource, RunToolContext, RunToolScope, ToolDeps,
};
use rakazo_worker::run_tools::execute::{CallGate, Decision, RunToolExecutor};
use rakazo_worker::run_tools::occurrence::Occurrences;
use rakazo_worker::run_tools::purchases;
use rakazo_worker::run_tools::registry::{Registry, ToolRegistrar};
use rakazo_worker::run_tools::reply::{PreparedCall, ToolCall};

const KEY: &str = "bil17-tools-test-encryption-key-0123";

fn test_url() -> String {
    std::env::var("TEST_DATABASE_URL")
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
        .expect("TEST_DATABASE_URL must be set and non-empty to run this test")
}

async fn with_database<F, Fut>(exercise: F)
where
    F: FnOnce(PgPool) -> Fut + Send + 'static,
    Fut: std::future::Future<Output = ()> + Send + 'static,
{
    let options: PgConnectOptions = test_url().parse().expect("parse TEST_DATABASE_URL");
    let admin = PgPoolOptions::new().connect_with(options.clone()).await.unwrap();
    let dbname: String =
        sqlx::query_scalar("SELECT 'purchase_tools_' || replace(gen_random_uuid()::text, '-', '')")
            .fetch_one(&admin)
            .await
            .unwrap();
    sqlx::query(sqlx::AssertSqlSafe(format!("CREATE DATABASE \"{dbname}\"")))
        .execute(&admin)
        .await
        .unwrap();
    let pool = PgPoolOptions::new()
        .max_connections(8)
        .connect_lazy_with(options.database(&dbname).options([("TimeZone", "UTC")]));
    let check = tokio::spawn({
        let pool = pool.clone();
        async move {
            rakazo_db::migrate_all(&pool).await.unwrap();
            PgJobQueue::new(pool.clone()).migrate().await.unwrap();
            rakazo_db::public_tasks::ensure_run_schema(&pool)
                .await
                .unwrap();
            exercise(pool).await;
        }
    })
    .await;
    pool.close().await;
    sqlx::query(
        "SELECT pg_terminate_backend(pid) FROM pg_stat_activity \
         WHERE datname = $1 AND pid <> pg_backend_pid()",
    )
    .bind(&dbname)
    .execute(&admin)
    .await
    .unwrap();
    sqlx::query(sqlx::AssertSqlSafe(format!("DROP DATABASE \"{dbname}\"")))
        .execute(&admin)
        .await
        .unwrap();
    check.unwrap();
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

fn set_env() {
    // Tests in this binary run one at a time
    // (`--test-threads=1`), so no reader races the set.
    unsafe {
        std::env::set_var("PAYMENT_WALLET_PROVIDER", "emulator");
        std::env::set_var("ENCRYPTION_KEY", KEY);
    }
}

struct Fx {
    org: String,
    user: String,
    space: String,
    bot: String,
    thread: String,
    run_id: String,
    attempt_id: String,
}

async fn seed(pool: &PgPool, tag: &str) -> Fx {
    let n = nonce();
    let fx = Fx {
        org: format!("org_{tag}_{n}"),
        user: format!("u_{tag}_{n}"),
        space: format!("space_{tag}_{n}"),
        bot: format!("bot_{tag}_{n}"),
        thread: format!("thread_{tag}_{n}"),
        run_id: format!("run_{tag}_{n}"),
        attempt_id: format!("att_{tag}_{n}"),
    };
    sqlx::query(
        r#"INSERT INTO organization (id, name, slug, "createdAt") VALUES ($1, 'Org', $1, now())"#,
    )
    .bind(&fx.org)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        r#"INSERT INTO "user" (id, name, email, "emailVerified", timezone, "updatedAt")
           VALUES ($1, 'Buyer', $2, true, 'UTC', now())"#,
    )
    .bind(&fx.user)
    .bind(format!("{}@example.test", fx.user))
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        r#"INSERT INTO spaces (id, "organizationId", name, "createdAt", "isDefault")
           VALUES ($1, $2, 'Space', now(), false)"#,
    )
    .bind(&fx.space)
    .bind(&fx.org)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        r#"INSERT INTO member (id, "organizationId", "userId", role, "createdAt")
           VALUES ($1, $2, $3, 'member', now())"#,
    )
    .bind(format!("mem-{}", fx.user))
    .bind(&fx.org)
    .bind(&fx.user)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        r#"INSERT INTO space_members (id, "spaceId", "organizationId", "userId", role, "createdAt")
           VALUES ($1, $2, $3, $4, 'member', now())"#,
    )
    .bind(format!("sm-{}", fx.user))
    .bind(&fx.space)
    .bind(&fx.org)
    .bind(&fx.user)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        r#"INSERT INTO bots (id, "spaceId", "userId", name, color, "createdAt", "updatedAt")
           VALUES ($1, $2, $3, 'Botty', 'blue', now(), now())"#,
    )
    .bind(&fx.bot)
    .bind(&fx.space)
    .bind(&fx.user)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        r#"INSERT INTO threads (id, "spaceId", "userId", "botId", "createdAt")
           VALUES ($1, $2, $3, $4, now())"#,
    )
    .bind(&fx.thread)
    .bind(&fx.space)
    .bind(&fx.user)
    .bind(&fx.bot)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        r#"INSERT INTO tasks (id, "spaceId", "botId", "threadId", "userId", prompt, status, "createdAt", "updatedAt")
           VALUES ($1, $2, $3, $4, $5, 'work', 'running', now(), now())"#,
    )
    .bind(format!("task-{}", fx.run_id))
    .bind(&fx.space)
    .bind(&fx.bot)
    .bind(&fx.thread)
    .bind(&fx.user)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        r#"INSERT INTO runs (id, "spaceId", "botId", "threadId", "taskId", "userId", status, trigger, "leaseOwner", "leaseFence", "createdAt", "updatedAt")
           VALUES ($1, $2, $3, $4, $5, $6, 'running', 'user', 'worker-test', 7, now(), now())"#,
    )
    .bind(&fx.run_id)
    .bind(&fx.space)
    .bind(&fx.bot)
    .bind(&fx.thread)
    .bind(format!("task-{}", fx.run_id))
    .bind(&fx.user)
    .execute(pool)
    .await
    .unwrap();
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

async fn connect_wallet(pool: &PgPool, fx: &Fx) {
    let provider: Arc<dyn WalletProvider> =
        Arc::new(rakazo_adapters::payment_wallet::EmulatorWalletProvider::new());
    let wallet = PaymentWalletService::new(
        pool.clone(),
        Arc::new(SecretStore::with_key(KEY.to_owned())),
        Some(provider),
    );
    let actor = WalletActor {
        user_id: fx.user.clone(),
        space_id: fx.space.clone(),
    };
    wallet.connect(&actor).await.expect("connect wallet");
    sqlx::query(r#"UPDATE payment_wallets SET "nextPollAt" = now() - interval '1 second' WHERE "userId" = $1"#)
        .bind(&fx.user)
        .execute(pool)
        .await
        .unwrap();
    wallet.status(&actor).await.expect("wallet status");
}

fn scope(fx: &Fx, connected: bool) -> RunToolScope {
    RunToolScope {
        run: RunScope {
            run_id: fx.run_id.clone(),
            task_id: Some(format!("task-{}", fx.run_id)),
            attempt_id: Some(fx.attempt_id.clone()),
            space_id: fx.space.clone(),
            organization_id: fx.org.clone(),
            bot_id: fx.bot.clone(),
            bot_name: "Botty".to_owned(),
            bot_owner_id: fx.user.clone(),
            user_id: fx.user.clone(),
            thread_id: fx.thread.clone(),
            group_id: None,
            private_member_id: Some(fx.user.clone()),
            trigger: "user".to_owned(),
            routine_id: None,
            source_message_id: None,
            client_nonce: None,
            timezone: None,
        },
        source: RunSource::PrivateChat,
        lease: Some(RunLease {
            owner: "worker-test".to_owned(),
            fence: 7,
            copy_fence: 1,
        }),
        disabled_tools: HashSet::new(),
        canonical: true,
        user_computer_owner: None,
        user_computer: rakazo_worker::run_tools::facts::UserComputerState::None,
        user_computer_connected: false,
        phone_app_usage: false,
        owner_computer_routine: false,
        user_computer_shell: false,
        user_computer_screen: false,
        media_images_enabled: false,
        media_video_enabled: false,
        has_teammates: false,
        agent_connections_enabled: false,
        payment_wallet_connected: connected,
        has_groups: false,
        group_reply_optional: false,
        cloud_agent_configured: false,
        cloud_agent_cleanup: false,
        phone_read_enabled: false,
        phone_place_enabled: false,
        computer_off: false,
        model_sees_images: false,
        graphical_tools_allowed: false,
        in_computer_mode: false,
        page_browser_allowed: false,
        team_chat_broadcast: false,
        team_chat_links: false,
        team_chat_delete: false,
        email_inbox: false,
        email_send: false,
        email_claim: false,
    }
}

struct AllowGate;

impl CallGate for AllowGate {
    fn decide<'a>(
        &'a self,
        _ctx: Arc<RunToolContext>,
        _prepared: &'a PreparedCall,
        _row: Option<&'a rakazo_db::external_effects::EffectRow>,
        _execution_id: &'a str,
    ) -> BoxFuture<'a, Decision> {
        Box::pin(async { Decision::Run { reviewed: false } })
    }

    fn needs_person(
        &self,
        _ctx: &RunToolContext,
        _prepared: &PreparedCall,
        _spec: &rakazo_worker::run_tools::registry::ToolSpec,
        _execution_id: &str,
    ) -> bool {
        false
    }
}

fn call(name: &str, args: Value) -> ToolCall {
    ToolCall {
        name: name.to_owned(),
        args,
        execution_id: format!("exec-{}", nonce()),
        effect_id: None,
        effect_key: format!("effect-{}", nonce()),
        observer: None,
        previously_started: false,
    }
}

async fn make_executor(
    pool: &PgPool,
    fx: &Fx,
    connected: bool,
) -> (Arc<RunToolExecutor>, Arc<Registry>) {
    let deps = ToolDeps::from_pool(pool.clone(), None);
    let mut registrar = ToolRegistrar::default();
    purchases::register(&mut registrar, &deps);
    let ctx = Arc::new(RunToolContext::new(
        deps,
        scope(fx, connected),
        AbortSignal::new(),
        BTreeSet::new(),
    ));
    let registry = Registry::build(registrar, Arc::clone(&ctx))
        .await
        .expect("registry builds");
    ctx.set_offered(registry.offered.clone());
    let registry = Arc::new(registry);
    let executor = Arc::new(RunToolExecutor::new(
        Arc::clone(&ctx),
        Arc::clone(&registry),
        Arc::new(Occurrences::new()),
        Arc::new(AllowGate),
    ));
    (executor, registry)
}

static ENV_LOCK: TokioMutex<()> = TokioMutex::const_new(());

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn offers_and_validation_texts() {
    let _url = test_url();
    set_env();
    with_database(|pool| async move {
        let fx = seed(&pool, "tools").await;
        connect_wallet(&pool, &fx).await;

        // Test 22: offers follow the connected fact.
        let (_exec, registry) = make_executor(&pool, &fx, false).await;
        assert!(!registry.is_offered("request_purchase"));
        assert!(!registry.is_offered("purchase_status"));
        let (exec, registry) = make_executor(&pool, &fx, true).await;
        assert!(registry.is_offered("request_purchase"));
        assert!(registry.is_offered("purchase_status"));

        // Test 24: validation texts reach the model.
        let good = json!({
            "merchantName": "Shop",
            "merchantUrl": "https://shop.example/checkout",
            "amount": 500,
            "currency": "usd",
            "reason": "x".repeat(120)
        });
        let cases: Vec<(Value, &str)> = vec![
            (
                {
                    let mut v = good.clone();
                    v["reason"] = json!("too short");
                    v
                },
                "reason:",
            ),
            (
                {
                    let mut v = good.clone();
                    v["amount"] = json!(0);
                    v
                },
                "amount:",
            ),
            (
                {
                    let mut v = good.clone();
                    v["merchantName"] = json!("");
                    v
                },
                "merchantName:",
            ),
            (
                {
                    let mut v = good.clone();
                    v["bogus"] = json!(1);
                    v
                },
                "Unrecognized",
            ),
        ];
        for (args, needle) in cases {
            let outcome = exec.execute(call("request_purchase", args.clone())).await;
            match outcome {
                Ok(out) => {
                    let text = out.value["error"].as_str().unwrap_or_default().to_owned();
                    assert!(text.contains(needle), "{args}: {text}");
                }
                Err(error) => panic!("validation refused by gate instead of handler for {args}: {error:?}"),
            }
        }
        let _ = Utc::now();
    })
    .await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn results_carry_no_secrets() {
    let _url = test_url();
    set_env();
    with_database(|pool| async move {
        let fx = seed(&pool, "secret").await;
        connect_wallet(&pool, &fx).await;
        let (exec, _registry) = make_executor(&pool, &fx, true).await;

        let requested = exec
            .execute(call(
                "request_purchase",
                json!({
                    "merchantName": "Shop",
                    "merchantUrl": "https://shop.example/checkout",
                    "amount": 500,
                    "currency": "usd",
                    "reason": "x".repeat(120)
                }),
            ))
            .await
            .expect("request offered");
        let value = requested.value;
        assert_eq!(value["status"], "pending_approval", "{value}");
        let purchase_id = value["id"].as_str().expect("id").to_owned();
        let serialized = value.to_string();
        assert!(!serialized.contains("4242424242424242"), "{serialized}");

        // Approve through the poll, then read status
        // through the tool: the summary may show, the
        // number and security code never do.
        let db_service = PurchaseService::new(
            pool.clone(),
            Arc::new(SecretStore::with_key(KEY.to_owned())),
            Some(Arc::new(
                rakazo_adapters::payment_wallet::EmulatorWalletProvider::new(),
            )),
            Arc::new(PgJobQueue::new(pool.clone())),
            None,
        );
        db_service.poll_purchase(&purchase_id).await.expect("poll");
        let status = exec
            .execute(call("purchase_status", json!({ "id": purchase_id })))
            .await
            .expect("status offered");
        let value = status.value;
        assert_eq!(value["status"], "approved", "{value}");
        let serialized = value.to_string();
        assert!(!serialized.contains("4242424242424242"), "{serialized}");
        assert!(!serialized.contains("\"cvc\""), "{serialized}");
        let _guard = ENV_LOCK.lock().await;
    })
    .await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn paused_space_holds_the_poll_job() {
    let _url = test_url();
    set_env();
    with_database(|pool| async move {
        let fx = seed(&pool, "paused").await;
        connect_wallet(&pool, &fx).await;
        let run = PurchaseRun {
            space_id: fx.space.clone(),
            user_id: fx.user.clone(),
            bot_id: fx.bot.clone(),
            thread_id: fx.thread.clone(),
        };
        let db_service = PurchaseService::new(
            pool.clone(),
            Arc::new(SecretStore::with_key(KEY.to_owned())),
            Some(Arc::new(
                rakazo_adapters::payment_wallet::EmulatorWalletProvider::new(),
            )),
            Arc::new(PgJobQueue::new(pool.clone())),
            None,
        );
        let answer = db_service
            .request_purchase(
                &run,
                "op-paused",
                &json!({
                    "merchantName": "Shop",
                    "merchantUrl": "https://shop.example/checkout",
                    "amount": 500,
                    "currency": "usd",
                    "reason": "x".repeat(120)
                }),
            )
            .await
            .expect("request");
        let purchase_id = answer.into_value()["id"].as_str().expect("id").to_owned();

        sqlx::query(r#"UPDATE spaces SET "pausedAt" = now() WHERE id = $1"#)
            .bind(&fx.space)
            .execute(&pool)
            .await
            .unwrap();
        let deps = Arc::new(PurchasePollDeps::new(
            pool.clone(),
            Arc::new(PgJobQueue::new(pool.clone())),
        ));
        let handler = purchase_poll_handler(deps);
        let ctx = JobContext {
            worker_id: "test-worker".to_owned(),
            stopping: AbortSignal::new(),
            drain: AbortSignal::new(),
            queue: Arc::new(WorkerQueue::memory()),
        };
        let job = rakazo_db::ClaimedJob {
            id: 7,
            name: "purchase.poll".to_owned(),
            payload: json!({ "purchaseId": purchase_id }),
            queue_name: None,
            attempts: 1,
            max_attempts: 25,
            replace_key: Some(format!("purchase.poll:{purchase_id}")),
            locked_by: "test-worker".to_owned(),
        };
        let outcome = handler(ctx.clone(), job.clone()).await.expect("handler");
        assert!(matches!(outcome, HandlerOutcome::Hold { delay_secs: 600 }), "{outcome:?}");
        let stored: String = sqlx::query_scalar("SELECT status FROM purchases WHERE id = $1")
            .bind(&purchase_id)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(stored, "pending_approval", "wallet not asked while paused");

        // Unpaused, the same job settles the purchase.
        sqlx::query(r#"UPDATE spaces SET "pausedAt" = NULL WHERE id = $1"#)
            .bind(&fx.space)
            .execute(&pool)
            .await
            .unwrap();
        let outcome = handler(ctx, job).await.expect("handler after unpause");
        assert!(matches!(outcome, HandlerOutcome::Ack), "{outcome:?}");
        let stored: String = sqlx::query_scalar("SELECT status FROM purchases WHERE id = $1")
            .bind(&purchase_id)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(stored, "approved");
    })
    .await;
}
