//! ACC-23 account tools: feedback and preferences
//! through the executor (the approval-rule cases land
//! with the tool), plus offering gates.

use std::collections::{BTreeSet, HashSet};
use std::sync::Arc;

use serde_json::{Value, json};
use sqlx::PgPool;

use rakazo_adapters::types::AbortSignal;
use rakazo_worker::run_tools::context::{
    RunLease, RunScope, RunSource, RunToolContext, RunToolScope, ToolDeps,
};
use rakazo_db::approval_settings::{
    AutoReviewPreference, AutoReviewUpdate, MemberScope, save_preference,
};
use rakazo_worker::run_tools::execute::RunToolExecutor;
use rakazo_worker::run_tools::gate::decide::PersonGate;
use rakazo_worker::run_tools::occurrence::Occurrences;
use rakazo_worker::run_tools::registry::{Registry, ToolRegistrar};
use rakazo_worker::run_tools::reply::{Finish, ToolCall};
use rakazo_worker::run_tools::register_areas;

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
    bot: String,
    thread: String,
    task: String,
    run_id: String,
    attempt_id: String,
}

async fn seed(pool: &PgPool, tag: &str) -> Fx {
    let run = nonce();
    let fx = Fx {
        org: format!("org_{tag}_{run}"),
        user: format!("user_{tag}_{run}"),
        space: format!("space_{tag}_{run}"),
        bot: format!("bot_{tag}_{run}"),
        thread: format!("thread_{tag}_{run}"),
        task: format!("task_{tag}_{run}"),
        run_id: format!("run_{tag}_{run}"),
        attempt_id: format!("attempt_{tag}_{run}"),
    };
    sqlx::query(r#"INSERT INTO "organization" (id, slug, name, "createdAt") VALUES ($1, $1, $1, now())"#)
        .bind(&fx.org).execute(pool).await.unwrap();
    sqlx::query(r#"INSERT INTO "user" (id, email, name, "createdAt", "updatedAt") VALUES ($1, $2, $1, now(), now())"#)
        .bind(&fx.user).bind(format!("{}@example.test", fx.user)).execute(pool).await.unwrap();
    sqlx::query(r#"INSERT INTO spaces (id, "organizationId", name) VALUES ($1, $2, 'S')"#)
        .bind(&fx.space).bind(&fx.org).execute(pool).await.unwrap();
    sqlx::query(r#"INSERT INTO "member" (id, "organizationId", "userId", role, "createdAt") VALUES ($1, $2, $3, 'owner', now())"#)
        .bind(format!("member_{}", fx.user)).bind(&fx.org).bind(&fx.user).execute(pool).await.unwrap();
    sqlx::query(r#"INSERT INTO space_members (id, "spaceId", "organizationId", "userId", "createdAt") VALUES ($1, $2, $3, $4, now())"#)
        .bind(format!("sm_{}", fx.user)).bind(&fx.space).bind(&fx.org).bind(&fx.user).execute(pool).await.unwrap();
    sqlx::query(r#"INSERT INTO bots (id, "spaceId", "userId", name, color, "conversationMode", "createdAt", "updatedAt") VALUES ($1, $2, $3, 'B', 'blue', 'shared', now(), now())"#)
        .bind(&fx.bot).bind(&fx.space).bind(&fx.user).execute(pool).await.unwrap();
    sqlx::query(r#"INSERT INTO threads (id, "spaceId", "userId", "botId", "createdAt") VALUES ($1, $2, $3, $4, now())"#)
        .bind(&fx.thread).bind(&fx.space).bind(&fx.user).bind(&fx.bot).execute(pool).await.unwrap();
    sqlx::query(r#"INSERT INTO tasks (id, "spaceId", "botId", "threadId", "userId", prompt, status, "createdAt", "updatedAt") VALUES ($1, $2, $3, $4, $5, 'work', 'running', now(), now())"#)
        .bind(&fx.task).bind(&fx.space).bind(&fx.bot).bind(&fx.thread).bind(&fx.user).execute(pool).await.unwrap();
    sqlx::query(r#"INSERT INTO runs (id, "spaceId", "botId", "threadId", "taskId", "userId", status, trigger, "leaseOwner", "leaseFence", "createdAt", "updatedAt") VALUES ($1, $2, $3, $4, $5, $6, 'running', 'user', 'worker-test', 7, now(), now())"#)
        .bind(&fx.run_id).bind(&fx.space).bind(&fx.bot).bind(&fx.thread).bind(&fx.task).bind(&fx.user)
        .execute(pool).await.unwrap();
    sqlx::query(r#"INSERT INTO attempts (id, "runId", fence, status, "startedAt") VALUES ($1, $2, 7, 'running', now())"#)
        .bind(&fx.attempt_id).bind(&fx.run_id).execute(pool).await.unwrap();
    fx
}

fn scope(fx: &Fx, trigger: &str, source: RunSource, fence: i32) -> RunToolScope {
    RunToolScope {
        run: RunScope {
            run_id: fx.run_id.clone(),
            task_id: Some(fx.task.clone()),
            attempt_id: Some(fx.attempt_id.clone()),
            space_id: fx.space.clone(),
            organization_id: fx.org.clone(),
            bot_id: fx.bot.clone(),
            bot_name: "B".to_owned(),
            bot_owner_id: fx.user.clone(),
            user_id: fx.user.clone(),
            thread_id: fx.thread.clone(),
            group_id: None,
            private_member_id: None,
            trigger: trigger.to_owned(),
            routine_id: None,
            source_message_id: None,
            client_nonce: None,
            timezone: None,
        },
        source,
        lease: Some(RunLease {
            owner: "worker-test".to_owned(),
            fence,
            copy_fence: 1,
        }),
        disabled_tools: HashSet::new(),
        canonical: true,
    }
}

async fn make_executor(
    pool: &PgPool,
    fx: &Fx,
    trigger: &str,
    source: RunSource,
    fence: i32,
) -> (Arc<RunToolExecutor>, Arc<RunToolContext>) {
    // Never mode: the gate lets the account tools run
    // (`feedback` is approval-required in Ask mode).
    {
        let mut tx = pool.begin().await.unwrap();
        save_preference(
            &mut tx,
            &MemberScope { user_id: &fx.user, space_id: &fx.space },
            AutoReviewUpdate { enabled: None, skip_approvals: Some(true) },
            AutoReviewPreference { enabled: true, skip_approvals: false },
            None,
            None,
        )
        .await
        .unwrap();
        tx.commit().await.unwrap();
    }
    let deps = ToolDeps::from_pool(pool.clone(), None);
    let mut registrar = ToolRegistrar::default();
    register_areas(&mut registrar, &deps);
    let ctx = Arc::new(RunToolContext::new(
        deps,
        scope(fx, trigger, source, fence),
        AbortSignal::new(),
        BTreeSet::new(),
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

async fn feedback_count(pool: &PgPool, fx: &Fx) -> i64 {
    sqlx::query_scalar(r#"SELECT count(*) FROM feedback_reports WHERE "userId" = $1"#)
        .bind(&fx.user)
        .fetch_one(pool)
        .await
        .unwrap()
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_feedback_files_report_and_receipt() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "fbok").await;
        let (executor, _ctx) = make_executor(&pool, &fx, "user", RunSource::OwnerStarted, 7).await;
        let outcome = executor
            .execute(call("feedback", json!({ "kind": "bug", "description": "It broke." })))
            .await
            .unwrap();
        assert_eq!(outcome.value["sent"], json!(true));
        let id = outcome.value["id"].as_str().unwrap().to_owned();
        let (kind, description, run_id): (String, String, String) = sqlx::query_as(
            r#"SELECT kind, description, "runId" FROM feedback_reports WHERE id = $1"#,
        )
        .bind(&id)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(kind, "bug");
        assert_eq!(description, "It broke.");
        assert_eq!(run_id, fx.run_id);
        let blocks: Value = sqlx::query_scalar(
            r#"SELECT blocks FROM messages WHERE "threadId" = $1 AND role = 'bot' ORDER BY seq DESC LIMIT 1"#,
        )
        .bind(&fx.thread)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(blocks[0]["kind"], json!("feedback_receipt"));
        assert_eq!(blocks[0]["reportId"], json!(id));
        assert_eq!(blocks[0]["reportKind"], json!("bug"));
        assert_eq!(blocks[0]["description"], json!("It broke."));
    })
    .await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_feedback_fifth_passes_sixth_is_refused() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "fblimit").await;
        let (executor, _ctx) =
            make_executor(&pool, &fx, "user", RunSource::OwnerStarted, 7).await;
        for _ in 0..5 {
            let outcome = executor
                .execute(call("feedback", json!({ "kind": "feedback", "description": "More" })))
                .await
                .unwrap();
            assert_eq!(outcome.value["sent"], json!(true), "{}", outcome.value);
        }
        let outcome = executor
            .execute(call("feedback", json!({ "kind": "feedback", "description": "More" })))
            .await
            .unwrap();
        assert_eq!(
            outcome.value["error"],
            json!("Too many reports in the last hour. Try again later.")
        );
        assert_eq!(feedback_count(&pool, &fx).await, 5);
    })
    .await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_feedback_redacts_the_runs_secrets() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "fbsecret").await;
        let (executor, ctx) =
            make_executor(&pool, &fx, "user", RunSource::OwnerStarted, 7).await;
        ctx.add_secrets(vec!["hunter2-secret".to_owned()]);
        let outcome = executor
            .execute(call(
                "feedback",
                json!({ "kind": "bug", "description": "token hunter2-secret leaked" }),
            ))
            .await
            .unwrap();
        assert_eq!(outcome.value["sent"], json!(true), "{}", outcome.value);
        let id = outcome.value["id"].as_str().unwrap();
        let description: String =
            sqlx::query_scalar(r#"SELECT description FROM feedback_reports WHERE id = $1"#)
                .bind(id)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert!(!description.contains("hunter2-secret"), "{description}");
        let blocks: Value = sqlx::query_scalar(
            r#"SELECT blocks FROM messages WHERE "threadId" = $1 AND role = 'bot' ORDER BY seq DESC LIMIT 1"#,
        )
        .bind(&fx.thread)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(blocks[0]["description"], json!(description));
    })
    .await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_feedback_tickets_run_files_no_message() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "fbticket").await;
        let (executor, _ctx) =
            make_executor(&pool, &fx, "tickets", RunSource::OwnerStarted, 7).await;
        let outcome = executor
            .execute(call("feedback", json!({ "kind": "bug", "description": "Broken" })))
            .await
            .unwrap();
        assert_eq!(outcome.value["sent"], json!(true), "{}", outcome.value);
        assert_eq!(feedback_count(&pool, &fx).await, 1);
        let messages: i64 = sqlx::query_scalar(
            r#"SELECT count(*) FROM messages WHERE "threadId" = $1 AND role = 'bot'"#,
        )
        .bind(&fx.thread)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(messages, 0);
    })
    .await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_feedback_lease_lost_files_nothing() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "fblease").await;
        let (executor, _ctx) =
            make_executor(&pool, &fx, "user", RunSource::OwnerStarted, 99).await;
        let result = executor
            .execute(call("feedback", json!({ "kind": "bug", "description": "Broken" })))
            .await;
        let failed = match &result {
            Err(_) => true,
            Ok(outcome) => outcome.value.get("error").is_some(),
        };
        assert!(failed, "lease loss must fail the call");
        assert_eq!(feedback_count(&pool, &fx).await, 0);
    })
    .await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_preferences_reads_null_values_and_toggles_marketing() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "prefread").await;
        let (executor, _ctx) =
            make_executor(&pool, &fx, "user", RunSource::OwnerStarted, 7).await;
        let outcome = executor.execute(call("update_preferences", json!({}))).await.unwrap();
        assert_eq!(outcome.value["timezone"], Value::Null);
        assert_eq!(outcome.value["marketingEmails"], json!(true));
        assert_eq!(outcome.value["composerModelPicker"], Value::Null);
        assert_eq!(outcome.value["streamReplies"], Value::Null);

        let outcome = executor
            .execute(call("update_preferences", json!({ "marketingEmails": false })))
            .await
            .unwrap();
        assert_eq!(outcome.value["marketingEmails"], json!(false));
        let opt_out: Option<chrono::NaiveDateTime> = sqlx::query_scalar(
            r#"SELECT "marketingEmailOptOutAt" FROM "user" WHERE id = $1"#,
        )
        .bind(&fx.user)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert!(opt_out.is_some());

        let outcome = executor
            .execute(call("update_preferences", json!({ "marketingEmails": true })))
            .await
            .unwrap();
        assert_eq!(outcome.value["marketingEmails"], json!(true));
        let opt_out: Option<chrono::NaiveDateTime> = sqlx::query_scalar(
            r#"SELECT "marketingEmailOptOutAt" FROM "user" WHERE id = $1"#,
        )
        .bind(&fx.user)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert!(opt_out.is_none());
    })
    .await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_preferences_timezone_moves_routine_with_the_save() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "prefzone").await;
        sqlx::query(r#"UPDATE "user" SET timezone = 'Pacific/Auckland' WHERE id = $1"#)
            .bind(&fx.user)
            .execute(&pool)
            .await
            .unwrap();
        let routine = format!("routine_{}", nonce());
        sqlx::query(
            r#"INSERT INTO routines (id, "spaceId", "botId", "userId", "threadId", name, prompt, crons, active, timezone, "nextRunAt", "updatedAt")
               VALUES ($1, $2, $3, $4, $5, 'Daily', 'Check', ARRAY['0 9 * * *'], true, 'Pacific/Auckland', now(), now())"#,
        )
        .bind(&routine)
        .bind(&fx.space)
        .bind(&fx.bot)
        .bind(&fx.user)
        .bind(&fx.thread)
        .execute(&pool)
        .await
        .unwrap();
        let (executor, _ctx) =
            make_executor(&pool, &fx, "user", RunSource::OwnerStarted, 7).await;
        let outcome = executor
            .execute(call(
                "update_preferences",
                json!({ "timezone": "Asia/Tokyo", "streamReplies": true }),
            ))
            .await
            .unwrap();
        assert_eq!(outcome.value["timezone"], json!("Asia/Tokyo"), "{}", outcome.value);
        assert_eq!(outcome.value["streamReplies"], json!(true));
        let routine_zone: Option<String> =
            sqlx::query_scalar(r#"SELECT timezone FROM routines WHERE id = $1"#)
                .bind(&routine)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(routine_zone.as_deref(), Some("Asia/Tokyo"));
    })
    .await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_preferences_rejects_unknown_key_bad_zone_and_helper_writes() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "prefbad").await;
        let (executor, _ctx) =
            make_executor(&pool, &fx, "user", RunSource::OwnerStarted, 7).await;
        // The executor's schema step refuses the unknown
        // key before the handler runs (TS pi does the
        // same); the handler's own sentence is unit-tested.
        let error = executor
            .execute(call(
                "update_preferences",
                json!({ "email": "a@b.c", "timezone": "Asia/Tokyo" }),
            ))
            .await
            .unwrap_err();
        assert!(error.to_string().contains("email"), "{error}");
        let zone: Option<String> = sqlx::query_scalar(r#"SELECT timezone FROM "user" WHERE id = $1"#)
            .bind(&fx.user)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert!(zone.is_none(), "nothing saved: {zone:?}");

        let outcome = executor
            .execute(call("update_preferences", json!({ "timezone": "Mars/Olympus" })))
            .await
            .unwrap();
        assert_eq!(outcome.value["error"], json!("timezone: Unknown timezone"));

        // A helper execution may read but not write (P3).
        let mut helper_call = call("update_preferences", json!({ "streamReplies": true }));
        helper_call.execution_id = r#"["pi-tool","helper-1","call-1"]"#.to_owned();
        let outcome = executor.execute(helper_call).await.unwrap();
        assert_eq!(
            outcome.value["error"],
            json!("Helpers cannot change account preferences.")
        );
        let mut helper_read = call("update_preferences", json!({}));
        helper_read.execution_id = r#"["pi-tool","helper-1","call-2"]"#.to_owned();
        let outcome = executor.execute(helper_read).await.unwrap();
        assert_eq!(outcome.value["streamReplies"], Value::Null);
        assert_eq!(outcome.finish, Finish::Continue);
    })
    .await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_account_tools_not_offered_outside_owner_started_runs() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "prefroutine").await;
        let (executor, _ctx) = make_executor(
            &pool,
            &fx,
            "routine",
            RunSource::BackgroundHelper,
            7,
        )
        .await;
        for name in ["update_preferences", "feedback"] {
            let args = if name == "feedback" {
                json!({ "kind": "bug", "description": "Broken" })
            } else {
                json!({})
            };
            let error = executor.execute(call(name, args)).await.unwrap_err();
            assert!(
                error.to_string().contains("not available"),
                "{name}: {error}"
            );
        }
        assert_eq!(feedback_count(&pool, &fx).await, 0);
    })
    .await;
}
